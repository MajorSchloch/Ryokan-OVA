//! Read-only library groups. Provider IDs connect the graph. Library row IDs
//! identify folders and links, and never double as provider IDs.
pub(crate) mod companion;
pub mod follow;
mod main_release;
pub(super) mod playback_storylines;
pub mod preview;
mod sequence;
pub(super) mod storylines;
pub(super) mod suggested;
pub(super) mod titles;

#[derive(Default)]
pub(crate) struct FutureFollowView {
    pub fields: Vec<(String, String)>,
    pub enabled: bool,
    pub tv: bool,
    pub movies: bool,
    pub ovas: bool,
    pub alternatives: bool,
}

/// Reuse the reviewed follow transaction while keeping current release choices
/// fixed. This form only edits future discovery, never selects an outside title.
pub(crate) async fn future_controls(
    db: &SqlitePool,
    page_id: &str,
    seed: i64,
) -> Result<FutureFollowView, sqlx::Error> {
    let (folder, owner): (String, i64) =
        sqlx::query_as("SELECT folder,owner_provider_id FROM library_franchises WHERE page_id=?")
            .bind(page_id)
            .fetch_one(db)
            .await?;
    let mut fields = vec![
        (
            "owner".into(),
            if owner > 0 { owner } else { seed }.to_string(),
        ),
        ("name".into(), folder),
        ("return_to".into(), format!("/franchises/{page_id}")),
    ];
    let plan = preview::draft(db, seed, &fields)
        .await
        .map_err(|(_, e)| sqlx::Error::Protocol(e.into()))?;
    fields.extend([
        ("selection".into(), "1".into()),
        ("version".into(), plan.version.clone()),
        ("future_controls".into(), "1".into()),
    ]);
    for row in &plan.rows {
        if row.entry.series_id.is_some() && row.selected {
            fields.push(("release".into(), row.entry.provider_id.to_string()));
        }
    }
    Ok(FutureFollowView {
        fields,
        enabled: !plan.follows.is_empty()
            && (plan.policy.tv || plan.policy.movies || plan.policy.ovas),
        tv: plan.policy.tv || (!plan.policy.movies && !plan.policy.ovas),
        movies: plan.policy.movies,
        ovas: plan.policy.ovas,
        alternatives: plan.policy.alternatives,
    })
}

use crate::{
    models::{config, local_metadata, series},
    services::{
        anilist::{AnimeDetail, AnimeSearchHit, RelatedEntry, detail_rating, valid_rating},
        library_link::pick_title,
    },
};
use askama::Template;
use axum::response::Response;
use futures_util::TryStreamExt;
use sqlx::{Row, SqlitePool};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

#[derive(Template)]
#[template(path = "library_groups.html")]
pub(super) struct GroupsPage {
    pub(super) page: &'static str,
    pub(super) title_language: String,
    pub(super) groups: Vec<Group>,
    pub(super) media_root: String,
}

pub(super) struct Group {
    pub(super) page_id: Option<String>,
    pub(super) owner: Option<i64>,
    /// Ordered display sources only. Storage and follows retain their original identities.
    pub(super) metadata_release_ids: Vec<i64>,
    pub(super) title: String,
    pub(super) tracked: usize,
    pub(super) outside: usize,
    pub(super) entries: Vec<Entry>,
}

impl Group {
    /// Folder and follow names still belong to the storage and acquisition layers.
    pub(super) fn display_title(&self) -> &str {
        let saved = self
            .entries
            .iter()
            .any(|entry| entry.franchise_name.is_some());
        curated_title(&self.entries, saved.then_some(self.title.as_str()))
            .or_else(|| self.television_title())
            .unwrap_or(&self.title)
    }

    fn television_title(&self) -> Option<&str> {
        let owner = self.owner?;
        self.entries
            .iter()
            .find(|e| {
                e.provider_id == owner
                    && e.franchise_page_id == self.page_id
                    && e.franchise_name.as_ref() == Some(&self.title)
            })?
            .television_title
            .as_deref()
    }
}

pub(super) fn curated_title(entries: &[Entry], saved: Option<&str>) -> Option<&'static str> {
    let title = super::add_page::curated_guides::display_title(entries)?;
    if let Some(saved) = saved {
        // Older automatic names can be a sanitized release title or its series prefix.
        // A distinct local name takes precedence over an editorial one.
        let matches = |name: &str| {
            let clean = crate::services::media::sanitize_folder_name(name);
            clean.eq_ignore_ascii_case(saved)
                || clean
                    .split_once(" - ")
                    .is_some_and(|(series, _)| series.eq_ignore_ascii_case(saved))
        };
        if !saved.eq_ignore_ascii_case(title)
            && !entries.iter().any(|entry| {
                matches(&entry.title)
                    || entry.related.as_ref().is_some_and(|r| {
                        [&r.title_english, &r.title_romaji, &r.title_native]
                            .into_iter()
                            .any(|s| matches(s))
                    })
            })
        {
            return None;
        }
    }
    Some(title)
}

#[derive(Default)]
pub(super) struct Entry {
    pub(super) provider_id: i64,
    pub(super) folder_name: String,
    pub(super) library_provider_id: Option<i64>,
    pub(super) franchise_name: Option<String>,
    television_title: Option<String>,
    pub(super) franchise_page_id: Option<String>,
    pub(super) franchise_owner: Option<i64>,
    pub(super) related: Option<RelatedEntry>,
    pub(super) mal_id: Option<i64>,
    // Display evidence only. Never promote an ID or group releases with this.
    guide_mal: Option<i64>,
    pub(super) excluded: bool,
    pub(super) choice: Option<bool>,
    pub(super) title: String,
    pub(super) format: String,
    pub(super) episodes: Option<i32>,
    pub(super) rating: Option<i32>,
    pub(super) genres: Vec<String>,
    pub(super) date: String,
    pub(super) season: String,
    pub(super) series_id: Option<i64>,
    upcoming: bool,
    pub(super) files: String,
    pub(super) watch_predecessors: Vec<i64>,
    links: Vec<RelationLabel>,
    sequence: Option<sequence::Evidence>,
    direct: suggested::Direct,
}

struct RelationLabel {
    label: String,
    peer: String,
    peer_id: i64,
    outside: bool,
    within_group: bool,
}

/// Use a single unambiguous chain supported by explicit prequel and sequel edges.
/// Releases outside that chain have no known watch position.
pub(super) fn watch_sequence(entries: &[Entry]) -> Option<Vec<i64>> {
    catalog_sequence(entries).or_else(|| sequence::saved(entries, &storylines::sections(entries)))
}

fn catalog_sequence(entries: &[Entry]) -> Option<Vec<i64>> {
    let members: HashSet<_> = entries.iter().map(|entry| entry.provider_id).collect();
    sequence_within(entries, &members)
}

fn sequence_within(entries: &[Entry], members: &HashSet<i64>) -> Option<Vec<i64>> {
    let mut successors = HashMap::new();
    let mut preceded = HashSet::new();
    for entry in entries.iter().filter(|e| members.contains(&e.provider_id)) {
        for id in entry
            .watch_predecessors
            .iter()
            .copied()
            .filter(|id| members.contains(id))
        {
            if entry.has_conflicting_predecessor(id)
                || successors.insert(id, entry.provider_id).is_some()
                || !preceded.insert(entry.provider_id)
            {
                return None;
            }
        }
    }
    let mut roots = successors
        .keys()
        .copied()
        .filter(|id| !preceded.contains(id));
    let head = roots.next()?;
    if roots.next().is_some() {
        return None;
    }
    let sequence: Vec<_> = std::iter::successors(Some(head), |id| successors.get(id).copied())
        .take(successors.len() + 1)
        .collect();
    (sequence.len() == successors.len() + 1).then_some(sequence)
}

impl Entry {
    pub(super) fn titled(provider_id: i64, title: String) -> Self {
        Self {
            provider_id,
            title,
            ..Self::default()
        }
    }
}

#[derive(Default)]
struct Catalog {
    entries: BTreeMap<i64, Entry>,
    // The label describes the first entry's relationship to its neighbor.
    neighbors: HashMap<i64, BTreeSet<(i64, &'static str)>>,
    // A MAL-only library row can stand for a single known AniList title.
    // Two AniList parts sharing a MAL ID must remain separate.
    by_mal: HashMap<i64, BTreeSet<i64>>,
}

fn date_label(date: Option<&str>, year: Option<i32>) -> String {
    date.filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| year.map(|y| y.to_string()))
        .unwrap_or_default()
}

impl Entry {
    pub(super) fn relationships(&self) -> impl Iterator<Item = (&str, &str, i64)> {
        let rank = |link: &RelationLabel| match link.label.as_str() {
            "Sequel to" => 0,
            "Summary of" => 1,
            "Side story of" | "Spin-off of" => 2,
            "Alternative to" => 3,
            "Related to" => 4,
            _ => 5,
        };
        let links = self.links.iter().filter(|link| {
            link.within_group
                && !link.peer.trim().is_empty()
                && (link.label != "Sequel to" || !self.has_conflicting_predecessor(link.peer_id))
        });
        let best = links.clone().map(rank).min();
        links
            .filter(move |link| Some(rank(link)) == best)
            .map(|link| (link.label.as_str(), link.peer.as_str(), link.peer_id))
    }

    pub(super) fn has_conflicting_predecessor(&self, predecessor: i64) -> bool {
        self.links
            .iter()
            .any(|link| link.peer_id == predecessor && link.label != "Sequel to")
    }

    fn release_key(&self) -> String {
        if self.date.len() == 4 {
            let month = match self.season.as_str() {
                "Winter" => "-01",
                "Spring" => "-04",
                "Summer" => "-07",
                "Fall" => "-10",
                _ => "",
            };
            return format!("{}{month}", self.date);
        }
        self.date.clone()
    }
}

impl Catalog {
    // Record conflicting positive IDs even if a later record replaces a
    // search hit or lacks an ID. Only a one-to-one pair can identify a promo.
    fn note_mal(&mut self, id: i64, mal: Option<i64>) {
        if let Some(mal) = mal.filter(|m| *m > 0 && id > 0) {
            self.by_mal.entry(mal).or_default().insert(id);
            let e = self.entries.entry(id).or_default();
            if e.guide_mal.replace(mal).is_some_and(|old| old != mal) {
                e.direct.hint_conflict = true;
            }
        }
    }

    fn remember(&mut self, id: i64, mal: Option<i64>, entry: Entry) {
        self.note_mal(id, mal);
        let old = self.entries.entry(id).or_default();
        old.mal_id = mal.or(old.mal_id);
        if old.date.len() < entry.date.len() {
            old.date = entry.date;
        }
        if !entry.season.is_empty() {
            old.season = entry.season;
        }
        if !entry.title.is_empty() {
            old.title = entry.title;
        }
        if !entry.format.is_empty() {
            old.format = entry.format;
        }
        old.episodes = entry.episodes.or(old.episodes);
        old.rating = entry.rating.or(old.rating);
        if !entry.genres.is_empty() {
            old.genres = entry.genres;
        }
    }

    fn relation(&mut self, owner: i64, rel: &RelatedEntry, lang: &str) {
        // Preserve the actual reports before adding inverse labels for browsing.
        if rel.media_type == "ANIME"
            && let Some(entry) = self.entries.get_mut(&owner)
        {
            entry.direct.record(owner, rel);
        }
        if owner <= 0 || rel.id <= 0 || owner == rel.id || rel.media_type != "ANIME" {
            return;
        }
        self.remember(
            rel.id,
            rel.id_mal,
            Entry {
                title: pick_title(
                    lang,
                    &rel.title_english,
                    &rel.title_romaji,
                    &rel.title_native,
                )
                .into(),
                format: rel.format.clone(),
                episodes: rel.episodes,
                date: date_label(rel.release_date.as_deref(), rel.season_year),
                ..Entry::default()
            },
        );
        self.entries
            .get_mut(&rel.id)
            .unwrap()
            .related
            .get_or_insert_with(|| rel.clone());
        let (target_label, owner_label) = match rel.relation_type.as_str() {
            "PREQUEL" => ("Prequel to", "Sequel to"),
            "SEQUEL" => ("Sequel to", "Prequel to"),
            "ALTERNATIVE" => ("Alternative to", "Alternative to"),
            "SIDE_STORY" => ("Side story of", "Parent of"),
            "SPIN_OFF" => ("Spin-off of", "Parent of"),
            "PARENT" | "PARENT_STORY" => ("Parent of", "Related to"),
            "SUMMARY" => ("Summary of", "Full story of"),
            "FULL_STORY" => ("Full story of", "Summary of"),
            _ => return,
        };
        self.neighbors
            .entry(owner)
            .or_default()
            .insert((rel.id, owner_label));
        self.neighbors
            .entry(rel.id)
            .or_default()
            .insert((owner, target_label));
    }

    fn remember_detail(&mut self, detail: &AnimeDetail, lang: &str) {
        self.remember(
            detail.id,
            detail.id_mal,
            Entry {
                title: pick_title(
                    lang,
                    &detail.title_english,
                    &detail.title_romaji,
                    &detail.title_native,
                )
                .into(),
                format: detail.format.clone(),
                episodes: detail.episodes,
                rating: detail_rating(detail),
                genres: detail.genres.clone(),
                date: date_label(detail.release_date.as_deref(), detail.season_year),
                season: match detail.season.as_str() {
                    "WINTER" => "Winter",
                    "SPRING" => "Spring",
                    "SUMMER" => "Summer",
                    "FALL" => "Fall",
                    _ => "",
                }
                .into(),
                ..Entry::default()
            },
        );
        self.entries.get_mut(&detail.id).unwrap().related = Some(RelatedEntry {
            id: detail.id,
            id_mal: detail.id_mal,
            title_romaji: detail.title_romaji.clone(),
            title_english: detail.title_english.clone(),
            title_native: detail.title_native.clone(),
            cover_url: detail.cover_url.clone(),
            format: detail.format.clone(),
            status: detail.status.clone(),
            status_display: detail.status_display.clone(),
            episodes: detail.episodes,
            season_year: detail.season_year,
            release_date: detail.release_date.clone(),
            start_date: None,
            relation_type: String::new(),
            media_type: "ANIME".into(),
        });
    }

    fn remember_search_hit(&mut self, hit: &AnimeSearchHit, lang: &str) {
        let e = &hit.entry;
        let display_title = pick_title(lang, &e.title_english, &e.title_romaji, &e.title_native);
        self.note_mal(e.id, e.id_mal);
        let own = self.entries.entry(e.id).or_default();
        own.direct.check_metadata(
            own.related.as_ref(),
            &e.status,
            &e.format,
            hit.release_date.as_deref(),
        );
        // Library names and metadata already attached to a library release win.
        if own.title.is_empty() {
            own.title = display_title.into();
        }
        if own.date.is_empty() {
            own.date = date_label(hit.release_date.as_deref(), e.season_year);
        }
        if own.format.is_empty() {
            own.format.clone_from(&e.format);
        }
        own.episodes = own.episodes.or(e.episodes);
        own.rating = own.rating.or(valid_rating(e.average_score));
        if own.genres.is_empty() {
            own.genres.clone_from(&hit.genres);
        }
        own.related.get_or_insert_with(|| RelatedEntry {
            id: e.id,
            id_mal: e.id_mal,
            title_romaji: e.title_romaji.clone(),
            title_english: e.title_english.clone(),
            title_native: e.title_native.clone(),
            cover_url: e.cover_url.clone(),
            format: e.format.clone(),
            status: e.status.clone(),
            status_display: e.status_display.clone(),
            episodes: e.episodes,
            season_year: e.season_year,
            release_date: hit.release_date.clone(),
            start_date: None,
            relation_type: String::new(),
            media_type: "ANIME".into(),
        });
        for rel in &hit.relations {
            self.relation(e.id, rel, lang);
        }
    }

    fn group(self, follow_seed: Option<i64>) -> Vec<Group> {
        self.group_with_seeds(&follow_seed.into_iter().collect())
    }

    fn group_with_seeds(mut self, discovery_seeds: &HashSet<i64>) -> Vec<Group> {
        // An outside relation reachable from two saved parents is ambiguous.
        // Leave it discoverable on its own detail page rather than assigning
        // a crossover or shared extra to whichever parent sorts first.
        let mut discovery_roots = HashMap::<i64, BTreeSet<String>>::new();
        let mut inspected = HashSet::new();
        for (&id, entry) in &self.entries {
            if entry.franchise_page_id.is_some() || !inspected.insert(id) {
                continue;
            }
            let mut pending = vec![id];
            let mut component = Vec::new();
            let mut roots = BTreeSet::new();
            while let Some(current) = pending.pop() {
                component.push(current);
                for &(other, _) in self.neighbors.get(&current).into_iter().flatten() {
                    let Some(entry) = self.entries.get(&other) else {
                        continue;
                    };
                    if let Some(root) = &entry.franchise_page_id {
                        roots.insert(root.clone());
                    } else if inspected.insert(other) {
                        pending.push(other);
                    }
                }
            }
            for member in component {
                discovery_roots.insert(member, roots.clone());
            }
        }
        let mut groups = Vec::new();
        let mut seen = HashSet::new();
        // Start at tracked entries and explicit seeds. Provider caches can contain unrelated titles.
        let mut seeds: Vec<_> = self
            .entries
            .iter()
            .filter(|(id, e)| e.series_id.is_some() || discovery_seeds.contains(id))
            .map(|(&id, _)| id)
            .collect();
        seeds.sort_by_key(|id| (self.entries[id].franchise_page_id.is_none(), *id));
        for seed in seeds {
            if !seen.insert(seed) {
                continue;
            }
            let page_id = self.entries[&seed].franchise_page_id.clone();
            let mut pending = vec![seed];
            let mut members = Vec::new();
            while let Some(id) = pending.pop() {
                members.push(id);
                for &(other, _) in self.neighbors.get(&id).into_iter().flatten() {
                    // A provider relation is discovery, not permission to merge
                    // separately saved franchises, even through a shared extra.
                    let allowed = self.entries.get(&other).is_some_and(|entry| {
                        entry.franchise_page_id == page_id
                            || (entry.franchise_page_id.is_none()
                                && page_id.as_ref().is_none_or(|root| {
                                    discovery_roots.get(&other).is_some_and(|roots| {
                                        roots.len() == 1 && roots.contains(root)
                                    })
                                }))
                    });
                    if allowed && seen.insert(other) {
                        pending.push(other);
                    }
                }
            }
            // Never use input order or provider ID as a release date.
            members.sort_by_cached_key(|id| {
                let e = &self.entries[id];
                (
                    e.date.is_empty(),
                    e.release_key(),
                    e.title.to_lowercase(),
                    *id,
                )
            });
            let member_ids: HashSet<_> = members.iter().copied().collect();
            for &id in &members {
                let mut links: Vec<_> = self
                    .neighbors
                    .get(&id)
                    .into_iter()
                    .flatten()
                    .filter_map(|(peer, label)| {
                        if label.is_empty() {
                            return None;
                        }
                        let other = self.entries.get(peer)?;
                        Some(RelationLabel {
                            label: (*label).into(),
                            peer: other.title.clone(),
                            peer_id: *peer,
                            outside: other.series_id.is_none(),
                            within_group: member_ids.contains(peer),
                        })
                    })
                    .collect();
                links.sort_by(|a, b| (&a.label, &a.peer).cmp(&(&b.label, &b.peer)));
                let entry = self.entries.get_mut(&id).unwrap();
                entry.provider_id = id;
                entry.guide_mal = entry.guide_mal.filter(|m| {
                    entry.related.as_ref().and_then(|r| r.id_mal) == Some(*m)
                        && self
                            .by_mal
                            .get(m)
                            .is_some_and(|ids| ids.len() == 1 && ids.contains(&id))
                });
                // Even a peer already assigned to a different saved franchise
                // can contradict this sequence. Check before dropping its link.
                if let Some(neighbors) = self.neighbors.get(&id) {
                    entry.direct.validate(neighbors, &member_ids);
                }
                entry.watch_predecessors = self
                    .neighbors
                    .get(&id)
                    .into_iter()
                    .flatten()
                    .filter_map(|(peer, label)| (*label == "Sequel to").then_some(*peer))
                    .collect();
                entry.links = links;
            }
            let rows: Vec<_> = members
                .into_iter()
                .map(|id| self.entries.remove(&id).unwrap())
                .collect();
            let tracked = rows.iter().filter(|e| e.series_id.is_some()).count();
            let title = rows
                .iter()
                .find_map(|e| e.franchise_name.clone())
                .unwrap_or_else(|| {
                    rows.iter()
                        .find(|e| e.series_id.is_some())
                        .unwrap_or(&rows[0])
                        .title
                        .clone()
                });
            let owner = rows.iter().find_map(|e| e.franchise_owner);
            groups.push(Group {
                page_id,
                owner,
                metadata_release_ids: main_release::candidates(&rows, owner),
                title,
                tracked,
                outside: rows.len() - tracked,
                entries: rows,
            });
        }
        groups.sort_by_cached_key(|g| g.title.to_lowercase());
        groups
    }
}

async fn catalog(db: &SqlitePool, lang: &str) -> Result<Catalog, sqlx::Error> {
    let mut catalog = Catalog::default();
    let mut authoritative = HashSet::new();
    // Prefer the tracked detail, as the details page does. Stream the blobs
    // so the full descriptions and episode lists do not stay in memory.
    let mut details = sqlx::query_as::<_, (i64, String)>(
        "SELECT provider_id, detail_json FROM series_metadata_cache WHERE provider_id > 0
         UNION ALL SELECT provider_id, detail_json FROM provider_metadata_cache WHERE provider_id > 0"
    ).fetch(db);
    while let Some((id, json)) = details.try_next().await? {
        if authoritative.contains(&id) {
            continue;
        }
        let Ok(detail) = serde_json::from_str::<AnimeDetail>(&json) else {
            // A damaged blob should only lose its own extra metadata. The
            // normalized rows and the tracked library entry remain usable.
            tracing::debug!(id, "Skipping unreadable cached detail in library groups");
            continue;
        };
        if detail.id != id {
            continue;
        }
        catalog.remember_detail(&detail, lang);
        // Keep the original directions before synthesizing inverse labels for browsing.
        catalog.entries.get_mut(&id).unwrap().sequence = sequence::Evidence::from_detail(&detail);
        if !detail.relations.is_empty() {
            authoritative.insert(detail.id);
            for rel in &detail.relations {
                catalog.relation(detail.id, rel, lang);
            }
        }
    }
    drop(details);
    // Old or incomplete detail blobs can still have the normalized relation
    // rows used by the details page. Never combine stale and authoritative edges.
    let mut cached = sqlx::query("SELECT provider_id AS owner, r.* FROM provider_relations_cache r
        WHERE provider_id > 0 AND related_provider_id > 0 AND media_type = 'ANIME'
        UNION ALL SELECT s.anilist_id AS owner, r.* FROM series_relations_cache r
        JOIN series s ON s.id = r.series_id WHERE s.anilist_id > 0 AND related_provider_id > 0 AND media_type = 'ANIME'").fetch(db);
    while let Some(row) = cached.try_next().await? {
        let owner = row.get("owner");
        if !authoritative.contains(&owner) {
            catalog.relation(owner, &local_metadata::row_to_related(row), lang);
        }
    }
    drop(cached);
    // Existing caches can date a premiere from the entry's own first episode.
    let premieres = sqlx::query_as::<_, (i64, String)>(
        "SELECT provider_id, date(substr(aired, 1, 10)) FROM provider_episode_metadata
          WHERE episode_number = 1 AND date(substr(aired, 1, 10)) IS NOT NULL
         UNION SELECT s.anilist_id, date(substr(e.aired, 1, 10)) FROM series_episode_metadata e
          JOIN series s ON s.id = e.series_id WHERE episode_number = 1 AND date(substr(e.aired, 1, 10)) IS NOT NULL"
    )
    .fetch_all(db)
    .await?;
    for (id, date) in premieres {
        let entry = catalog.entries.entry(id).or_default();
        if entry.date.len() < 10 && date.starts_with(&entry.date) {
            entry.date = date;
        }
    }
    Ok(catalog)
}

pub(super) fn file_status(facts: &super::inventory::Inventory) -> String {
    let Some(count) = facts.on_disk else {
        return "File status unknown".into();
    };
    let missing = facts.missing.as_deref().unwrap_or_default();
    if let [episode] = missing {
        return format!("Episode {episode} missing on disk");
    }
    if !missing.is_empty() {
        return format!("{} episodes missing on disk", missing.len());
    }
    match count {
        0 => "No episode files on disk".into(),
        1 => "1 episode on disk".into(),
        n => format!("{n} episodes on disk"),
    }
}

#[cfg(test)]
async fn load(db: &SqlitePool) -> Result<GroupsPage, sqlx::Error> {
    load_groups(db, true, None).await
}

pub(super) async fn load_groups(
    db: &SqlitePool,
    include_disk_status: bool,
    seed: Option<(i64, &str)>,
) -> Result<GroupsPage, sqlx::Error> {
    load_catalog(db, include_disk_status, seed, None).await
}

struct Discovery<'a> {
    hits: &'a [AnimeSearchHit],
    detail: Option<&'a AnimeDetail>,
    additional: &'a [AnimeDetail],
}

/// Project provider results against the same franchise boundaries as the Library.
pub(super) async fn discover_groups(
    db: &SqlitePool,
    hits: &[AnimeSearchHit],
    detail: Option<&AnimeDetail>,
) -> Result<Vec<Group>, sqlx::Error> {
    discover_with_details(db, hits, detail, &[]).await
}

/// Additional details can confirm relations without becoming discovery seeds.
pub(super) async fn discover_with_details(
    db: &SqlitePool,
    hits: &[AnimeSearchHit],
    detail: Option<&AnimeDetail>,
    additional: &[AnimeDetail],
) -> Result<Vec<Group>, sqlx::Error> {
    let discovery = Discovery {
        hits,
        detail,
        additional,
    };
    Ok(load_catalog(db, false, None, Some(discovery)).await?.groups)
}

async fn discovery_mal_owners(db: &SqlitePool) -> Result<HashMap<i64, i64>, sqlx::Error> {
    // Only an attached re-identification can turn an AniList release into an
    // Open action for a MAL row. This matches the exact setup redirect.
    let owners: Vec<(i64, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{} SELECT h.series_id,h.anilist_id FROM local_anilist_ids h
         JOIN series s ON s.id=h.series_id
         JOIN series_metadata_cache m ON m.series_id=h.series_id AND m.provider_id=h.anilist_id
         WHERE s.anilist_id<0",
        series::LOCAL_ANILIST_IDS
    )))
    .fetch_all(db)
    .await?;
    Ok(owners.into_iter().collect())
}

async fn load_catalog(
    db: &SqlitePool,
    include_disk_status: bool,
    seed: Option<(i64, &str)>,
    discovery: Option<Discovery<'_>>,
) -> Result<GroupsPage, sqlx::Error> {
    let cfg = config::get_config(db).await?.unwrap_or_default();
    let mut catalog = catalog(db, &cfg.title_language).await?;
    if let Some(discovery) = &discovery {
        for hit in discovery.hits {
            catalog.remember_search_hit(hit, &cfg.title_language);
        }
        for detail in discovery.detail.into_iter().chain(discovery.additional) {
            catalog.remember_detail(detail, &cfg.title_language);
            for rel in &detail.relations {
                catalog.relation(detail.id, rel, &cfg.title_language);
            }
        }
    }
    let library = series::get_all(db).await?;
    let discovered_owners = if discovery.is_some() && library.iter().any(|s| s.anilist_id < 0) {
        discovery_mal_owners(db).await?
    } else {
        HashMap::new()
    };
    let inventory = if include_disk_status {
        super::inventory::load(db, &cfg.media_root, &library).await?
    } else {
        HashMap::new()
    };
    let positive: HashSet<_> = library
        .iter()
        .filter(|s| s.anilist_id > 0)
        .map(|s| s.anilist_id)
        .collect();
    let mut library_ids = HashMap::new();
    for s in library {
        let mut id = s.anilist_id;
        if let Some(&provider) = discovered_owners.get(&s.id) {
            catalog.entries.remove(&id);
            id = provider;
        } else if discovery.is_none()
            && id < 0
            && let Some(mal) = s.mal_id
            && let Some(ids) = catalog.by_mal.get(&mal)
            && ids.len() == 1
            && let Some(&al) = ids.first()
            && !positive.contains(&al)
        {
            id = al;
        }
        library_ids.insert(s.anilist_id, id);
        if discovery.is_some() {
            catalog.note_mal(id, s.mal_id);
        }
        let e = catalog.entries.entry(id).or_default();
        e.mal_id = s.mal_id.or(e.mal_id);
        e.series_id = Some(s.id);
        e.direct
            .check_metadata(e.related.as_ref(), &s.status, &s.format, None);
        e.upcoming = super::availability::upcoming_status(&s.status)
            || (s.status.is_empty()
                && e.related
                    .as_ref()
                    .is_some_and(|r| super::availability::upcoming_status(&r.status)));
        e.library_provider_id = Some(s.anilist_id);
        e.sequence = e.sequence.take().filter(|proof| proof.matches(&s));
        e.folder_name = s.folder_name;
        let title = pick_title(
            &cfg.title_language,
            &s.title_english,
            &s.title_romaji,
            &s.title_native,
        );
        e.title = if title.is_empty() {
            s.title.clone()
        } else {
            title.into()
        };
        if !s.format.is_empty() {
            e.format.clone_from(&s.format);
        }
        e.episodes = s.episodes.or(e.episodes);
        if e.date.is_empty() {
            e.date = date_label(None, s.season_year);
        }
        if let Some(facts) = inventory.get(&s.id) {
            e.files = file_status(facts);
        }
    }
    // Storage membership survives cache changes without creating an acquisition follow.
    let storage: Vec<(String, String, i64, i64)> = sqlx::query_as(
        "SELECT f.folder,f.page_id,f.owner_provider_id,m.provider_id FROM library_franchises f JOIN library_franchise_members m ON m.folder=f.folder"
    ).fetch_all(db).await?;
    let mut television_titles = titles::television_titles(db, None).await?;
    for (name, page_id, root, member) in storage {
        let root = library_ids.get(&root).copied().unwrap_or(root);
        let member = library_ids.get(&member).copied().unwrap_or(member);
        for id in [root, member] {
            let entry = catalog.entries.entry(id).or_default();
            entry.franchise_name = Some(name.clone());
            entry.franchise_page_id = Some(page_id.clone());
            entry.franchise_owner = Some(root);
        }
        if let Some(title) = television_titles.remove(&page_id) {
            catalog.entries.get_mut(&root).unwrap().television_title = Some(title);
        }
        if root != member {
            catalog
                .neighbors
                .entry(root)
                .or_default()
                .insert((member, ""));
            catalog
                .neighbors
                .entry(member)
                .or_default()
                .insert((root, ""));
        }
    }
    // Keep saved members reachable even if AniList later drops a relation.
    let choices: Vec<(i64, String, i64, String, bool)> = sqlx::query_as(
        "SELECT f.anilist_id,f.title,c.anilist_id,c.title,c.selected FROM franchise_choices c
             JOIN release_follows f ON f.id=c.follow_id",
    )
    .fetch_all(db)
    .await?;
    for (root, name, member, title, selected) in choices {
        catalog
            .entries
            .entry(root)
            .or_default()
            .franchise_name
            .get_or_insert(name);
        let entry = catalog.entries.entry(member).or_default();
        entry.choice = Some(selected);
        if entry.title.is_empty() {
            entry.title = title;
        }
        if root != member {
            catalog
                .neighbors
                .entry(root)
                .or_default()
                .insert((member, ""));
            catalog
                .neighbors
                .entry(member)
                .or_default()
                .insert((root, ""));
        }
    }
    if !include_disk_status {
        let exclusions = crate::models::sync_exclusions::load_set(db).await;
        for (id, e) in &mut catalog.entries {
            e.excluded = exclusions.contains(*id, e.mal_id);
        }
    }
    if let Some((id, title)) = seed {
        let entry = catalog.entries.entry(id).or_default();
        if entry.title.is_empty() {
            entry.title = title.to_owned();
        }
    }
    Ok(GroupsPage {
        page: "library",
        title_language: cfg.title_language,
        groups: if let Some(discovery) = discovery {
            let seeds = discovery
                .hits
                .iter()
                .map(|hit| hit.entry.id)
                .chain(discovery.detail.map(|d| d.id))
                .map(|id| library_ids.get(&id).copied().unwrap_or(id))
                .collect();
            catalog.group_with_seeds(&seeds)
        } else {
            catalog.group(seed.map(|(id, _)| id))
        },
        media_root: cfg.media_root,
    })
}

pub async fn page(axum_htmx::HxRequest(htmx): axum_htmx::HxRequest) -> Response {
    crate::handlers::responses::htmx_aware_redirect(htmx, "/?individual=0")
}

#[cfg(test)]
mod tests;
