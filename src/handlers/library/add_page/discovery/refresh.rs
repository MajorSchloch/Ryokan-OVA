//! Fill a single missing continuation report and, at most, its new neighbor.
//! Keep the evidence in AniList's expiring detail cache. A review rebuilds
//! the same group from current library data without making another request.
use super::super::first_watch;
use super::{
    AnimeDetail, AnimeSearchHit, Entry, Group, HashMap, HashSet, ResolvedFranchise, containing,
    groups, representative,
};
use crate::models::release_follows;
use crate::services::{
    anilist::{self, RelatedEntry},
    shutdown,
};
use sqlx::SqlitePool;
use std::{
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    sync::{Semaphore, mpsc},
    time::timeout,
};

const MAX_DETAILS: usize = 2;
const RETRY_AFTER: Duration = Duration::from_secs(5 * 60);
static ATTEMPTS: LazyLock<Mutex<HashMap<i64, Instant>>> = LazyLock::new(Default::default);
static LOOKUP: Semaphore = Semaphore::const_new(1);

async fn lookup(id: i64, starting: mpsc::Sender<()>) -> Option<AnimeDetail> {
    if let Some(detail) = anilist::cached_anime_detail(id).await {
        return Some(detail);
    }
    // Optional work should never queue behind other discovery requests.
    let _permit = LOOKUP.try_acquire().ok()?;
    if anilist::anilist_cooldown_active() {
        return None;
    }
    {
        let mut recent = ATTEMPTS.lock().ok()?;
        recent.retain(|_, at| at.elapsed() < RETRY_AFTER);
        if recent.len() >= 256 || recent.contains_key(&id) {
            return None;
        }
        recent.insert(id, Instant::now());
    }
    let _ = starting.try_send(());
    anilist::get_anime_detail(id).await.ok()
}

struct Gap {
    stub: RelatedEntry,
    neighbors: Vec<(&'static str, RelatedEntry)>,
}

fn stub<'a>(entry: &'a Entry, hits: &[AnimeSearchHit]) -> Option<&'a RelatedEntry> {
    // Only relation stubs carry a relation type. A detail that actively
    // omits the inverse edge is disagreement, never a cache miss.
    let stub = entry.related.as_ref()?;
    ((1..=i64::from(i32::MAX)).contains(&stub.id)
        && matches!(stub.relation_type.as_str(), "PREQUEL" | "SEQUEL")
        && !hits.iter().any(|hit| hit.entry.id == stub.id))
    .then_some(stub)
}

fn gap(group: &Group, hits: &[AnimeSearchHit]) -> Option<Gap> {
    let mut stubs = group.entries.iter().filter_map(|entry| stub(entry, hits));
    let stub = stubs.next()?;
    if stubs.next().is_some()
        || group
            .entries
            .iter()
            .any(|e| first_watch::editorial(e.provider_id))
        || first_watch::for_entries(&group.entries).is_some()
    {
        return None;
    }
    let chain = groups::watch_sequence(&group.entries)?;
    let pos = chain.iter().position(|&id| id == stub.id)?;
    let mut neighbors = Vec::new();
    for (role, peer) in [
        ("PREQUEL", pos.checked_sub(1).map(|p| &chain[p])),
        ("SEQUEL", chain.get(pos + 1)),
    ] {
        if let Some(&id) = peer {
            let entry = group.entries.iter().find(|e| e.provider_id == id)?;
            let mut known = entry.related.clone()?;
            known.format.clone_from(&entry.format);
            // A missing library MAL ID can arrive as zero. Preserve the
            // provider's ID in that case, and hold conflicting positive IDs.
            if let Some(id) = entry.mal_id.filter(|id| *id > 0) {
                if known.id_mal.is_some_and(|other| other > 0 && other != id) {
                    return None;
                }
                known.id_mal = Some(id);
            }
            known.release_date = Some(entry.date.clone());
            neighbors.push((role, known));
        }
    }
    Some(Gap {
        stub: stub.clone(),
        neighbors,
    })
}

fn agrees(
    known: &RelatedEntry,
    status: &str,
    format: &str,
    mal: Option<i64>,
    date: Option<&str>,
) -> bool {
    (known.status.is_empty() || status.is_empty() || known.status == status)
        && (known.format.is_empty() || format.is_empty() || known.format == format)
        && known.id_mal.zip(mal).is_none_or(|(a, b)| a == b)
        && known
            .release_date
            .as_deref()
            .zip(date)
            .is_none_or(|(a, b)| a.starts_with(b) || b.starts_with(a))
}

impl Gap {
    fn confirmed_by(&self, detail: &AnimeDetail) -> bool {
        detail.id == self.stub.id
            && agrees(
                &self.stub,
                &detail.status,
                &detail.format,
                detail.id_mal,
                detail.release_date.as_deref(),
            )
            && self.neighbors.iter().all(|(role, peer)| {
                let mut reports = detail
                    .relations
                    .iter()
                    .filter(|r| r.media_type == "ANIME" && r.id == peer.id)
                    .peekable();
                reports.peek().is_some()
                    && reports.all(|r| {
                        r.relation_type == *role
                            && agrees(
                                peer,
                                &r.status,
                                &r.format,
                                r.id_mal,
                                r.release_date.as_deref(),
                            )
                    })
            })
    }
}

struct Refresh {
    db: SqlitePool,
    seed: i64,
    hits: Vec<AnimeSearchHit>,
    detail: Option<AnimeDetail>,
    page_id: Option<String>,
    members: HashSet<i64>,
}

impl Refresh {
    async fn run<F: Future<Output = Option<AnimeDetail>> + Send>(
        self,
        mut missing: Gap,
        mut get: impl FnMut(i64) -> F + Send,
    ) -> Option<Group> {
        let mut additional = Vec::new();
        while additional.len() < MAX_DETAILS {
            let detail = get(missing.stub.id).await?;
            if !missing.confirmed_by(&detail) {
                return None;
            }
            additional.push(detail);
            // Reapply saved boundaries before following a newly exposed edge.
            let groups = groups::discover_with_details(
                &self.db,
                &self.hits,
                self.detail.as_ref(),
                &additional,
            )
            .await
            .ok()?;
            let group = containing(groups, self.seed)?;
            let current: HashSet<_> = group.entries.iter().map(|e| e.provider_id).collect();
            let added: HashSet<_> = current.difference(&self.members).copied().collect();
            if group.page_id != self.page_id
                || !self.members.is_subset(&current)
                || group
                    .entries
                    .iter()
                    .any(|e| added.contains(&e.provider_id) && e.series_id.is_some())
                || (!added.is_empty()
                    && release_follows::for_known_releases(&self.db, &added)
                        .await
                        .ok()?
                        .is_some())
            {
                return None;
            }
            if let Some(guide) = first_watch::for_entries(&group.entries) {
                return guide.source.is_none().then_some(group);
            }
            missing = gap(&group, &self.hits)?;
            if self.members.contains(&missing.stub.id) {
                return None;
            }
        }
        None
    }
}

/// Returns true while a slow lookup continues in the background. On any
/// failure the original outline and its selection rules remain intact.
pub(super) async fn resolve(
    db: &SqlitePool,
    seed: i64,
    hits: Vec<AnimeSearchHit>,
    resolved: &mut ResolvedFranchise,
    fetch: bool,
) -> bool {
    let missing_overview = stub(representative(&resolved.group), &hits).is_some();
    let Some(missing) = gap(&resolved.group, &hits) else {
        if !fetch && missing_overview {
            resolved.fetch_overview = false;
        }
        return false;
    };
    let request = Refresh {
        db: db.clone(),
        seed,
        hits,
        detail: resolved.detail.clone(),
        page_id: resolved.group.page_id.clone(),
        members: resolved
            .group
            .entries
            .iter()
            .map(|e| e.provider_id)
            .collect(),
    };
    let refreshed = if fetch {
        let (starting, mut started) = mpsc::channel(1);
        let task = shutdown::spawn(async move {
            let work = request.run(missing, move |id| lookup(id, starting.clone()));
            timeout(Duration::from_secs(10), work).await.ok().flatten()
        });
        // Start the short wait only at the first network miss. A warm
        // catalog can take longer to rebuild and drops the sender on exit.
        let _ = started.recv().await;
        match timeout(Duration::from_millis(250), task).await {
            Err(_) => {
                resolved.fetch_overview = false;
                return true;
            }
            Ok(result) => result.ok().flatten(),
        }
    } else {
        request.run(missing, anilist::cached_anime_detail).await
    };
    if let Some(group) = refreshed {
        resolved.follow_group = Some(std::mem::replace(&mut resolved.group, group));
    } else if missing_overview {
        resolved.fetch_overview = false;
    }
    false
}

#[cfg(test)]
mod tests;
