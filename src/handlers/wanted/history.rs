//! Read-only projections of acquisition events. These run on demand. Opening
//! Wanted or inspecting a history never starts a search, probe or disk scan.
mod decisions;
#[cfg(test)]
mod tests;

use super::{
    AppState, DateTime, HxBoosted, HxRequest, Query, State, StatusCode, Template, Utc, config,
    naming, recovery_episode_label, series, tab_name,
};
use crate::services::{recent_episodes, upgrade::outcomes};
use axum::response::Html;
use std::collections::{BTreeMap, BTreeSet, HashMap};

const OVERVIEW: usize = 5000;
const PAGE: usize = 60;
const INLINE: usize = 6;

#[derive(Default, serde::Deserialize)]
pub struct HistoryQuery {
    tab: Option<String>,
    series_id: Option<i64>,
    provider_id: Option<i64>,
    days: Option<u32>,
    before: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct Record {
    id: i64,
    series_id: i64,
    provider_id: i64,
    occurred_at: String,
    action: String,
    reason: String,
    detail: String,
}

struct Entry {
    at: DateTime<Utc>,
    stage: &'static str,
    status: &'static str,
    blocker: Option<&'static str>,
    episodes: Vec<i32>,
    explanation: String,
    metrics: Vec<String>,
    packs: Vec<crate::services::auto_search::pack_decisions::Decision>,
    retry_at: Option<DateTime<Utc>>,
}

impl Entry {
    fn new(at: DateTime<Utc>, mut episodes: Vec<i32>) -> Self {
        episodes.sort_unstable();
        episodes.dedup();
        Self {
            at,
            stage: "",
            status: "",
            blocker: None,
            episodes,
            explanation: String::new(),
            metrics: vec![],
            packs: vec![],
            retry_at: None,
        }
    }

    fn label(&self) -> String {
        recovery_episode_label(&self.episodes)
    }
}

#[derive(Clone)]
struct Release {
    id: i64,
    provider: i64,
    title: String,
}

#[derive(Default)]
struct Affected {
    events: usize,
    episodes: BTreeSet<i32>,
    later_imports: Vec<i32>,
    latest: Option<DateTime<Utc>>,
}

impl Affected {
    fn recovered(&self) -> String {
        recovery_episode_label(&self.later_imports)
    }

    fn label(&self) -> String {
        recovery_episode_label(&self.episodes.iter().copied().collect::<Vec<_>>())
    }
}

struct Blocker {
    label: &'static str,
    stage: &'static str,
    occurrences: usize,
    releases: Vec<(Release, Affected)>,
}

impl Blocker {
    fn guidance(&self) -> &'static str {
        match self.label {
            "No eligible release" => {
                "Check the latest search for indexer errors and excluded results. A listing can appear in interactive search without qualifying for automatic selection."
            }
            "Unverified episode numbering" | "Unverified source or selection" => {
                "Check the source and episode mapping before using a pack. Uncertain matches stay on hold."
            }
            "Stalled download"
            | "Pack already in client"
            | "Source already in client"
            | "Waiting for pack metadata" => {
                "Check Downloads for a pending file selection, a stalled transfer or a metadata retry."
            }
            "Selectable subtitle check failed"
            | "Required audio missing"
            | "Below minimum resolution"
            | "Target audio check failed"
            | "File requirements unmet" => {
                "Check the release’s effective requirements. These results come from file inspection, so the listing alone cannot confirm a match."
            }
            "Unverified title match" => {
                "Compare the release’s alternate titles with the search results. Check for a different season or side story before adding an alias."
            }
            "Download client failure" | "No download client" => {
                "Check the configured download client and its connection in Settings."
            }
            "Seeding policy exclusions" => {
                "The recorded source checks ruled out these torrents under the seeding policy. Check the history for a later alternative."
            }
            "Previous attempt needs review" | "Protected episode or pending review" => {
                "Check the Review queue before starting another download. A previous attempt may already have the right file."
            }
            _ => "Open a release to see the events before and after the hold.",
        }
    }
}

struct Report {
    rows: Vec<Blocker>,
    releases: Vec<Release>,
    repeated: usize,
    unclassified: usize,
}

// An upgrade scan or pack rejection can affect many slots, but contributes
// only once per cause and release. A retry streak may span unrelated causes.
fn summarize(records: &[Record], library: &HashMap<(i64, i64), Release>) -> Report {
    let mut groups = BTreeMap::<_, BTreeMap<_, Affected>>::new();
    let mut seen = BTreeSet::new();
    let mut releases = vec![];
    let mut unclassified = 0;
    // Records are newest first. Only mark an episode when an import was
    // recorded after its most recent occurrence of this specific blocker.
    let mut imported = BTreeSet::new();
    for record in records {
        let id = (record.series_id, record.provider_id);
        let Some(release) = library.get(&id) else {
            continue;
        };
        if seen.insert(id) {
            releases.push(release.clone());
        }
        let mut counted = BTreeSet::new();
        for entry in record.entries() {
            if matches!(entry.status, "Imported" | "Upgraded") {
                imported.extend(entry.episodes.into_iter().map(|ep| (id, ep)));
                continue;
            }
            let Some(label) = entry.blocker else {
                if matches!(
                    entry.status,
                    "Error" | "Failed" | "Held" | "Result unavailable"
                ) && counted.insert((entry.stage, ""))
                {
                    unclassified += 1;
                }
                continue;
            };
            let key = (entry.stage, label);
            let occurrence = groups.entry(key).or_default().entry(id).or_default();
            if counted.insert(key) {
                occurrence.events += 1;
            }
            for ep in entry.episodes {
                if occurrence.episodes.insert(ep) && imported.contains(&(id, ep)) {
                    occurrence.later_imports.push(ep);
                }
            }
            occurrence.latest = occurrence.latest.max(Some(entry.at));
        }
    }
    let mut rows: Vec<_> = groups
        .into_iter()
        .map(|((stage, label), items)| {
            let occurrences = items.values().map(|item| item.events).sum();
            let mut releases: Vec<_> = items
                .into_iter()
                .map(|(id, mut item)| {
                    item.later_imports.sort_unstable();
                    (library[&id].clone(), item)
                })
                .collect();
            releases.sort_by(|(a, x), (b, y)| {
                y.events.cmp(&x.events).then_with(|| a.title.cmp(&b.title))
            });
            Blocker {
                stage,
                label,
                occurrences,
                releases,
            }
        })
        .collect();
    rows.sort_by_key(|r| std::cmp::Reverse((r.releases.len(), r.occurrences)));
    let repeated = rows.iter().filter(|row| row.occurrences >= 2).count();
    Report {
        rows,
        releases,
        repeated,
        unclassified,
    }
}

async fn records(
    db: &sqlx::SqlitePool,
    release: Option<&Release>,
    days: u32,
    before: i64,
    limit: usize,
) -> Result<Vec<Record>, sqlx::Error> {
    // Require both identities even for legacy events. Select only acquisition
    // actions. Start/finish pairs have one result, and a pack admission alone
    // says nothing about whether a download was started.
    // Several old events store a raw release name in detail. It must not be
    // interpreted as structured evidence, even if it happens to be valid JSON.
    let mut query = sqlx::QueryBuilder::new(
        "SELECT a.id,a.series_id,a.provider_id,a.occurred_at,a.action,a.reason,
            CASE
              WHEN a.action IN ('Queued','Upgrade queued','Already queued','Retry requested') THEN '{}'
              WHEN a.action='Failed' AND a.operation_key NOT LIKE 'verification:%' THEN '{}'
              WHEN a.action='Held' AND a.operation_key NOT LIKE 'subtitle-%'
                AND a.operation_key NOT LIKE 'content-hold:%' THEN '{}'
              WHEN a.action IN ('Imported','Upgraded') AND a.operation_key NOT LIKE 'import:%' THEN '{}'
              ELSE a.detail END AS detail
         FROM library_activity a JOIN series s ON s.id=a.series_id AND s.anilist_id=a.provider_id
         WHERE a.id < ",
    );
    query
        .push_bind(before)
        .push(" AND a.occurred_at BETWEEN datetime('now',")
        .push_bind(format!("-{days} days"))
        .push(") AND datetime('now')");
    if let Some(r) = release {
        query
            .push(" AND a.series_id=")
            .push_bind(r.id)
            .push(" AND a.provider_id=")
            .push_bind(r.provider);
    }
    query.push(" AND a.action IN (");
    // A pack comparison belongs to one release. Keep it out of the
    // library-wide blocker counts and their bounded event window.
    if release.is_some() {
        query
            .push_bind(crate::services::auto_search::pack_decisions::ACTION)
            .push(",");
    }
    query
        .push_bind(recent_episodes::FINISHED)
        .push(",")
        .push_bind(recent_episodes::PACK_CHECK)
        .push(",")
        .push_bind(recent_episodes::COOLDOWN_HELD)
        .push(",")
        .push_bind(crate::services::redownload::REPLACEMENT_FINISHED)
        .push(",")
        .push_bind(outcomes::FINISHED)
        .push(
            ",'Search completed','Search failed','Queued','Upgrade queued','Already queued',
               'Imported','Upgraded','Held','Failed','Download file rejected',
               'Automatic source retry attempted','Retry requested')
          AND CASE WHEN a.action='Download file rejected' AND json_valid(a.detail)
              THEN json_type(a.detail,'$.recovered_from') IS NULL ELSE 1 END
          ORDER BY a.id DESC LIMIT ",
        )
        .push_bind((limit + 1) as i64);
    query.build_query_as().fetch_all(db).await
}

struct View {
    tab: String,
    days: u32,
    release: Option<Release>,
    report: Option<Report>,
    timeline: Vec<Entry>,
    more: Option<i64>,
    paged: bool,
    unavailable: bool,
}

impl View {
    fn has_metrics(&self) -> bool {
        self.timeline.iter().any(|entry| !entry.metrics.is_empty())
    }
}

#[derive(Template)]
#[template(path = "wanted_history.html")]
struct HistoryPage {
    page: &'static str,
    title_language: String,
    view: View,
}

#[derive(Template)]
#[template(path = "partials/wanted/timeline.html")]
struct Timeline {
    inline: bool,
    view: View,
}

pub async fn page(
    State(state): State<AppState>,
    HxRequest(htmx): HxRequest,
    HxBoosted(boosted): HxBoosted,
    Query(q): Query<HistoryQuery>,
) -> Result<Html<String>, (StatusCode, &'static str)> {
    let db = &state.db;
    let unavailable = (
        StatusCode::SERVICE_UNAVAILABLE,
        "Cannot open acquisition history. Try again shortly.",
    );
    let language = config::get_config(db)
        .await
        .map_err(|_| unavailable)?
        .unwrap_or_default()
        .title_language;
    let describe = |s: &series::Series| Release {
        id: s.id,
        provider: s.anilist_id,
        title: naming::SeriesNames::from_series(s).preferred_title(&language),
    };
    let release = match (q.series_id, q.provider_id) {
        (Some(id), Some(provider)) => Some(
            series::get_by_id(db, id)
                .await
                .map_err(|_| unavailable)?
                .filter(|s| s.anilist_id == provider)
                .as_ref()
                .map(describe)
                .ok_or((
                    StatusCode::NOT_FOUND,
                    "This release is no longer in the library.",
                ))?,
        ),
        (None, None) => None,
        _ => {
            return Err((
                StatusCode::BAD_REQUEST,
                "Both release identifiers are required.",
            ));
        }
    };
    let inline = release.is_some() && htmx && !boosted;
    let limit = if inline {
        INLINE
    } else if release.is_some() {
        PAGE
    } else {
        OVERVIEW
    };
    let mut view = View {
        tab: tab_name(q.tab.as_deref()),
        days: q.days.filter(|d| matches!(d, 1 | 7 | 30)).unwrap_or(7),
        release,
        report: None,
        timeline: vec![],
        more: None,
        paged: q.before.is_some(),
        unavailable: false,
    };
    match records(
        db,
        view.release.as_ref(),
        view.days,
        q.before.unwrap_or(i64::MAX),
        limit,
    )
    .await
    {
        Ok(mut events) => {
            if events.len() > limit {
                events.truncate(limit);
                view.more = events.last().map(|e| e.id);
            }
            if view.release.is_some() {
                view.timeline = events.iter().flat_map(Record::entries).collect();
            } else {
                let library = series::get_all(db)
                    .await
                    .map_err(|_| unavailable)?
                    .iter()
                    .map(|s| ((s.id, s.anilist_id), describe(s)))
                    .collect();
                view.report = Some(summarize(&events, &library));
            }
        }
        Err(error) => {
            tracing::warn!(%error,"Acquisition history unavailable");
            view.unavailable = true;
        }
    }
    if inline {
        Timeline { view, inline }.render()
    } else {
        HistoryPage {
            page: "wanted",
            title_language: language,
            view,
        }
        .render()
    }
    .map(Html)
    .map_err(|_| unavailable)
}
