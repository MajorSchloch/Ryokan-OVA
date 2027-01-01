mod history;
use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

use regex_lite::Regex;

use crate::{
    AppState,
    models::log::LogCategory,
    models::{config, episode_tags, library_activity, monitoring, rss, series},
    services::download_client::AddOutcome,
    services::indexers::cooldown,
    services::source::{self, ClassificationResult, Resolution, Source},
    services::{auto_search, logger, media, monitoring as monitoring_service, quality},
};

pub mod feed;
use feed::{build_item_key, detect_batch, extract_group, extract_resolution, fetch_feeds};

// For open-ended releases, a saved All-mode switch may have originated
// from a calendar slot whose date has since moved. Recheck the date both
// during discovery and immediately before dispatch.
async fn rss_monitored_episodes(
    db: &sqlx::SqlitePool,
    row: &series::Series,
) -> Result<Vec<i32>, sqlx::Error> {
    if row.monitor_mode_enum() == monitoring::MonitorMode::All && row.episodes.unwrap_or(0) == 0 {
        return crate::services::recent_episodes::monitored_aired_episodes(
            db,
            row.id,
            row.anilist_id,
        )
        .await;
    }
    monitoring::get_monitored_episode_numbers(db, row.id).await
}

// For series with a known total, monitoring may include future episodes.
// Check the resolved local slots before ranking and again before dispatch.
// Preserve normal RSS discovery when no episode date is recorded.
async fn check_airing(db: &sqlx::SqlitePool, found: &MatchResult) -> Result<(), String> {
    let id = found.series.id;
    let dates = crate::models::episode_airings::aired_by_episode(db, Some(id))
        .await
        .map_err(|_| "Could not check the episode schedule".to_owned())?;
    if let Some(episode) = found
        .resolved_eps
        .iter()
        .filter(|&&episode| dates.get(&(id, episode)) == Some(&false))
        .min()
    {
        return Err(format!("Episode {episode} has not aired yet"));
    }
    Ok(())
}

/// multi-rss commit F — flatten an `RssSource` to the
/// `(source_str, source_id_opt)` pair `rss_seen.source` +
/// `rss_seen.source_id` actually store. Used at every record_decision
/// callsite + the dedup-key check below.
fn source_dedup_key(s: &RssSource) -> (&'static str, Option<i64>) {
    match s {
        RssSource::Nyaa => ("nyaa", None),
        RssSource::Indexer { id, .. } => ("indexer", Some(*id)),
        RssSource::UserFeed { id, .. } => ("direct", Some(*id)),
    }
}

/// multi-rss commit F — resolve the per-item dispatch client based
/// on the item's source. Each source has its own pin column:
///   * Nyaa → `config.nyaa_download_client_id`
///   * Indexer → `indexers.download_client_id`
///   * UserFeed → `direct_rss_feeds.download_client_id`
///
/// Returns `None` when no client is configured at all (pool empty).
/// The caller treats this as a per-item reject; other items in the
/// same sync tick may still resolve to a client (e.g. if a single
/// indexer's pin points at a deleted client, that indexer's items
/// reject but everything else still flows).
///
/// `direct_feed_pins` is pre-loaded by the caller from the same
/// `list_enabled` query the fan-out used; passing it down avoids
/// an N×SELECT-per-item lookup inside the grab loop. Indexer + Nyaa
/// pins resolve through the in-memory caches already (`state
/// .indexers` / `state.download_clients`); only direct feeds
/// needed this dimension. PR 112 review #5.
async fn resolve_dispatch_for_item(
    state: &AppState,
    cfg: &config::Config,
    item: &RssItem,
    direct_feed_pins: &std::collections::HashMap<i64, Option<i64>>,
) -> Option<(
    std::sync::Arc<dyn crate::services::download_client::DownloadClient>,
    i64,
)> {
    match &item.source {
        RssSource::Nyaa => {
            state
                .client_for_nyaa_with_id(cfg.nyaa_download_client_id)
                .await
        }
        RssSource::Indexer { id, .. } => state.client_for_indexer_with_id(Some(*id)).await,
        RssSource::UserFeed { id, .. } => {
            // Direct-feed pin lookup via the pre-loaded HashMap —
            // no DB round-trip per item.
            let pin = direct_feed_pins.get(id).copied().unwrap_or(None);
            state.client_for_nyaa_with_id(pin).await
        }
    }
}

async fn record_availability_hold(
    state: &AppState,
    item: &RssItem,
    item_key: &str,
    found: &MatchResult,
    reason: &str,
) {
    let (source, source_id) = source_dedup_key(&item.source);
    let _ = rss::record_decision(
        &state.db,
        rss::DecisionRecord {
            item_key,
            title: &item.title,
            link: &item.link,
            series_id: Some(found.series.id),
            series_title: &found.series.title,
            group_name: &item.group,
            is_batch: item.is_batch,
            decision: "rejected",
            reason,
            source,
            source_id,
        },
    )
    .await;
}

pub(crate) static RSS_SYNC_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

// ── Pre-compiled regexes ───────────────────────────────────────────────────
// Core-title normalisation
static RE_CORE_TITLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:season\s*\d+|\d+(?:st|nd|rd|th)\s+season|s\d{1,2}(?:e\d{1,4})?|part\s*\d+|cour\s*\d+|final|end(?:ing)?s?)\b").unwrap()
});

// Season+episode range patterns
static RE_SEASON_EP_RANGE: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
    Regex::new(r"(?i)\bs(\d{1,2})\s*e(\d{1,4})\s*[-~]\s*e?(\d{1,4})(?:v\d+)?\b").unwrap(),
    Regex::new(r"(?i)\b(\d{1,2})(?:st|nd|rd|th)\s+season\b\s*[-:]\s*(\d{1,4})\s*[-~]\s*(\d{1,4})(?:v\d+)?\b").unwrap(),
    Regex::new(r"(?i)\bseason\s*(\d{1,2})\b\s*[-:]\s*(\d{1,4})\s*[-~]\s*(\d{1,4})(?:v\d+)?\b").unwrap(),
]
});

// Season+episode single patterns
static RE_SEASON_EP_SINGLE: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        Regex::new(r"(?i)\bs(\d{1,2})\s*e(\d{1,4})(?:v\d+)?\b").unwrap(),
        Regex::new(r"(?i)\bs(\d{1,2})[ ._-]*ep?(\d{1,4})(?:v\d+)?\b").unwrap(),
    ]
});

// Season+dash+episode patterns
static RE_SEASON_DASH: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
    Regex::new(r"(?i)\bs(\d{1,2})\b\s*[-:]\s*(\d{1,4})(?:v\d+)?(?:\s|\.|\[|\(|$)").unwrap(),
    Regex::new(r"(?i)\b(\d{1,2})(?:st|nd|rd|th)\s+season\b\s*[-:]\s*(\d{1,4})(?:v\d+)?(?:\s|\.|\[|\(|$)").unwrap(),
    Regex::new(r"(?i)\bseason\s*(\d{1,2})\b\s*[-:]\s*(\d{1,4})(?:v\d+)?(?:\s|\.|\[|\(|$)").unwrap(),
]
});

// Range pattern (no season prefix)
static RE_RANGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(\d{1,3})\s*[-~]\s*(\d{1,3})(?:v\d+)?\b").unwrap());

// Season-marker patterns that `parse_release` strips before running
// RE_RANGE and RE_ABSOLUTE against the title. Otherwise the digit in
// "Season 3" / "Part 1" / "S3" / "3rd Season" / "Cour 2" gets a
// second life as an absolute episode number when followed by `(` or
// `[` — e.g. "Season 3 (WEB 1080p ...)" yields episode 3 from the
// lone "3 (" substring even though that 3 is the season. Sonarr's
// parser avoids this by requiring specific anchor tokens (`- N (`,
// `E\d+`, etc.) for absolute-episode extraction; we achieve the same
// effect by masking the season tokens out of the search window.
//
// Masking is safe at this point because the season+episode combined
// patterns (RE_SEASON_EP_RANGE / _SINGLE / _DASH) have already run
// and either captured or returned early. If we reach the absolute-
// episode loop, no season+episode combined pattern matched, so the
// season digit has no episode counterpart to anchor to.
/// Pattern fragments for every season-marker phrasing RSS recognizes.
/// Shared between `RE_SEASON_MARKER_MASK` (this module) and
/// `RE_BATCH_SEASON_BRACKET` (in `feed.rs`) so a new phrasing only
/// needs to be added here — adding "Chapter N" or "Volume N" later
/// updates both the masking pass and the batch-detect anchor in one
/// place.
pub(super) const SEASON_TOKEN_FRAGMENTS: &[&str] = &[
    r"season\s*\d{1,2}",
    r"\d{1,2}(?:st|nd|rd|th)\s+season",
    r"part\s*\d{1,2}",
    r"cour\s*\d{1,2}",
    r"s\d{1,2}",
];

pub(super) static RE_SEASON_MARKER_MASK: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    SEASON_TOKEN_FRAGMENTS
        .iter()
        .map(|frag| Regex::new(&format!(r"(?i)\b{}\b", frag)).unwrap())
        .collect()
});

// Absolute episode patterns (tried in order)
static RE_ABSOLUTE: LazyLock<Vec<(&str, Regex)>> = LazyLock::new(|| {
    vec![
        (
            "absolute_dash",
            Regex::new(r"(?i)(?:^|\s)-\s*(\d{1,4})(?:v\d+)?(?:\s|\.|\[|\(|$)").unwrap(),
        ),
        (
            "absolute",
            Regex::new(r"(?i)\bepisode\s*(\d{1,4})(?:v\d+)?\b").unwrap(),
        ),
        (
            "absolute",
            Regex::new(r"(?i)\be(?:p\.?|pisode)?\s*(\d{1,4})(?:v\d+)?\b").unwrap(),
        ),
        (
            "absolute",
            Regex::new(r"(?i)\b(\d{1,4})(?:v\d+)?\s*(?:\(|\[)").unwrap(),
        ),
        (
            "absolute_dash",
            Regex::new(r"(?i)\b-\s*(\d{1,4})(?:v\d+)?(?:\s+final|\s+end)?(?:\.[a-z0-9]{2,4}|$)")
                .unwrap(),
        ),
        (
            "absolute",
            Regex::new(r"(?i)\b(\d{1,4})(?:v\d+)?\s*(?:final|end)\b").unwrap(),
        ),
    ]
});

/// Multi-RSS — provenance attribution for each item the sync
/// loop sees. Carried alongside the item through dedup, scoring, and
/// grab so logs / grab-row routing can answer "which feed produced
/// this release". Also drives per-source download-client pin
/// resolution: a Nyaa-direct item routes through `config
/// .nyaa_download_client_id`; a `UserFeed` item through the feed's
/// own `download_client_id`; an `Indexer` item through the
/// indexer's `download_client_id`. Cross-feed dedup keeps
/// the highest-priority source when the same release shows up in
/// multiple places.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RssSource {
    /// The historical Nyaa-direct path. Stays out-of-band per
    /// the codebase's "Nyaa is the protected hot path" rule —
    /// never gets a row in `rss_feeds` or `indexers`.
    Nyaa,
    /// User-configured RSS URL from the `rss_feeds` table
    /// (multi-rss Option A). Carries the row id so the grab
    /// path can re-read the row's `download_client_id` if
    /// needed without holding a borrow across the sync.
    UserFeed { id: i64, name: String },
    /// torznab/newznab indexer with `rss_enabled = 1` (multi-rss
    /// Option B). `kind` distinguishes torrent-vs-NZB at grab
    /// time so the protocol guard can route to the right
    /// download client; `id` is the `indexers` row id.
    Indexer { id: i64, name: String, kind: String },
}

impl RssSource {
    /// Short slug for log lines / `rss_seen.source` column. Stable
    /// strings so log-grep / DB queries don't break across releases.
    pub fn label(&self) -> String {
        match self {
            RssSource::Nyaa => "nyaa".to_string(),
            RssSource::UserFeed { name, .. } => format!("feed:{name}"),
            RssSource::Indexer { kind, name, .. } => format!("{kind}:{name}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RssItem {
    /// Known positive publication timestamp from the feed or indexer.
    pub published_at: Option<i64>,
    /// Known torrent seeders. None means the feed omitted the statistic;
    /// Usenet sources do not use this field.
    pub seeders: Option<i32>,
    pub title: String,
    pub link: String,
    pub guid: String,
    pub torrent: String,
    pub magnet: String,
    pub info_hash: String,
    pub group: String,
    pub resolution: String,
    pub is_batch: bool,
    /// Multi-RSS — which feed produced this item. The legacy
    /// Nyaa-only sync writes `RssSource::Nyaa` everywhere; the
    /// multi-source fan-out populates this distinctly per
    /// feed.
    pub source: RssSource,
}

impl RssItem {
    pub(crate) fn grab_url(&self) -> &str {
        if !self.torrent.is_empty() {
            &self.torrent
        } else if !self.magnet.is_empty() {
            &self.magnet
        } else {
            &self.link
        }
    }

    /// Public Nyaa feeds can supply the v1 hash even when the only link is HTTPS.
    /// The download client can use that hash without contacting the indexer.
    fn nyaa_dispatch_magnet(&self) -> Option<String> {
        if self.source != RssSource::Nyaa {
            return None;
        }
        let feed_hash = crate::services::download_client::normalize_info_hash(&self.info_hash)
            .filter(|hash| hash.len() == 40);
        if let Some(hash) = crate::services::torrent_file::magnet_info_hash(&self.magnet)
            && feed_hash.as_ref().is_none_or(|expected| expected == &hash)
        {
            return Some(self.magnet.clone());
        }
        feed_hash.map(|hash| crate::services::nyaa::public_magnet_uri(&hash, &self.title))
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SyncSummary {
    pub items_seen: i32,
    pub matched: i32,
    pub grabbed: i32,
    pub skipped: i32,
    pub detail: String,
}

#[derive(Clone)]
struct ParsedRelease {
    normalized_title: String,
    core_title: String,
    collapsed_title: String,
    collapsed_core_title: String,
    season_hint: Option<i32>,
    season_relative_eps: HashSet<i32>,
    absolute_eps: HashSet<i32>,
    parse_mode: &'static str,
}

#[derive(Clone)]
struct MatchResult {
    series: series::Series,
    parsed: ParsedRelease,
    resolved_eps: HashSet<i32>,
    canonical_abs_eps: HashSet<i32>,
    family_key: String,
    alias_score: f32,
    resolution_mode: &'static str,
}

fn exact_item_hash(item: &RssItem) -> Result<String, String> {
    let declared = crate::services::download_client::normalize_info_hash(&item.info_hash)
        .filter(|hash| hash.len() == 40);
    let url_hash = [item.magnet.as_str(), item.grab_url()]
        .into_iter()
        .map(crate::services::nyaa::extract_hash)
        .find(|hash| hash.len() == 40);
    if declared
        .as_ref()
        .zip(url_hash.as_ref())
        .is_some_and(|(left, right)| left != right)
    {
        return Err("Episode mapping: feed and source URL identify different torrents".into());
    }
    Ok(declared.or(url_hash).unwrap_or_default())
}

/// Exact reviewed content can identify a tracked entry before title/offset
/// heuristics. Multiple reviewed owners remain a hold, not an arbitrary winner.
/// Return the validated hash for the blocklist and client admission as well.
async fn exact_source_match(
    db: &sqlx::SqlitePool,
    item: &RssItem,
    all_meta: &[SeriesMeta],
    automatic_sources: &crate::services::source_numbering::loader::Resolver,
) -> Result<
    (
        String,
        Option<(
            MatchResult,
            crate::services::release_numbering::ReleaseMapping,
        )>,
    ),
    String,
> {
    let hash = exact_item_hash(item)?;
    if hash.is_empty() {
        return Ok((hash, None));
    }
    let migration: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM grabbed_torrents WHERE hash=? COLLATE NOCASE AND library_migration_bridge IS NOT NULL)")
        .bind(&hash).fetch_one(db).await.map_err(|error| error.to_string())?;
    if migration {
        if !crate::models::source_numbering::lookup_hash(db, &hash)
            .await?
            .is_empty()
        {
            return Err(
                "Episode mapping: migration replay conflicts with a source-numbering review".into(),
            );
        }
        return Ok((hash, None));
    }
    let mut saved_sources = crate::models::source_numbering::lookup_hash(db, &hash).await?;
    if saved_sources.iter().any(|saved| {
        saved.proof.origin()
            == Ok(crate::services::source_numbering::ProofOrigin::AutomaticEntryPack)
    }) {
        return Err(
            "Episode mapping: this partial pack requires the single-episode batch fallback".into(),
        );
    }
    if saved_sources.iter().any(|saved| {
        matches!(
            saved.proof.origin(),
            Ok(
                crate::services::source_numbering::ProofOrigin::AutomaticNamedPack
                    | crate::services::source_numbering::ProofOrigin::AutomaticProloguePack
            )
        )
    }) {
        return Err("Episode mapping: this source needs a scoped episode search".into());
    }
    let known_source = !saved_sources.is_empty();
    let automatic_scope = saved_sources.iter().all(|saved| {
        saved.proof.origin() == Ok(crate::services::source_numbering::ProofOrigin::AutomaticUnique)
    });
    if automatic_scope {
        if let Some((interpretation, url)) = automatic_sources
            .interpretation(
                db,
                &item.title,
                &item.link,
                &hash,
                &item.guid,
                item.is_batch,
            )
            .await?
        {
            let owners = all_meta
                .iter()
                .map(|meta| meta.series.anilist_id)
                .filter(|id| *id > 0)
                .collect();
            let previous = saved_sources
                .iter()
                .map(|saved| saved.proof.clone())
                .collect();
            let proofs = crate::services::source_numbering::loader::project(
                interpretation,
                owners,
                previous,
                url,
            )
            .await?;
            if proofs.len() != 1 {
                return Err("Episode mapping: automatic source has zero or multiple tracked owners; source remains on hold".into());
            }
            if let Some(bound) = all_meta
                .iter()
                .find(|meta| meta.series.anilist_id == proofs[0].target_anilist_id)
                .and_then(|meta| meta.premiere_bound)
            {
                bound.check(item.published_at)?;
            }
            saved_sources =
                vec![crate::models::source_numbering::save_automatic(db, &proofs[0]).await?];
        } else if known_source {
            return Err("Episode mapping: saved automatic source cannot be revalidated".into());
        }
    }
    let known_source = !saved_sources.is_empty();
    let mut selected = None;
    for saved in saved_sources {
        let Some(meta) = all_meta
            .iter()
            .find(|meta| meta.series.anilist_id == saved.proof.target_anilist_id)
        else {
            continue;
        };
        if let Some(bound) = meta.premiere_bound {
            bound.check(item.published_at)?;
        }
        if !automatic_scope {
            crate::services::source_numbering::loader::refresh(db, &saved.proof).await?;
        }
        if selected.is_some() {
            return Err("Episode mapping: reviewed torrent has multiple tracked owners; select its release explicitly".into());
        }
        let mapping =
            crate::services::release_numbering::ReleaseMapping::from_bound_source(&saved.proof)?;
        let resolved_eps = mapping.episodes().into_iter().collect();
        let family = related_family(meta, all_meta);
        let found = MatchResult {
            series: meta.series.clone(),
            parsed: parse_release(item),
            canonical_abs_eps: canonical_absolute_numbers(meta, &family, &resolved_eps),
            family_key: canonical_family_key(&family),
            resolved_eps,
            alias_score: 1.0,
            resolution_mode: if saved.proof.origin()
                == Ok(crate::services::source_numbering::ProofOrigin::AutomaticUnique)
            {
                "automatic_source_files"
            } else {
                "bound_source_files"
            },
        };
        selected = Some((found, mapping));
    }
    if known_source && selected.is_none() {
        return Err(
            "Episode mapping: exact source has no tracked owner; source remains on hold".into(),
        );
    }
    Ok((hash, selected))
}

struct CandidateDecision {
    reject_reason: Option<String>,
    new_episode_count: i32,
    is_upgrade: bool,
}

#[derive(Clone)]
struct SeriesMeta {
    series: series::Series,
    original_aliases: Vec<String>,
    /// Full cached provider names only. They never define canonical
    /// season/part numbers or the core aliases used for family mapping.
    provider_aliases: Vec<String>,
    related_identity: Option<auto_search::SiblingRejectPrecompute>,
    season_titles: crate::services::release_numbering::SeasonTitles,
    premiere_bound: Option<crate::services::release_numbering::PremiereBound>,
    aliases: Vec<String>,
    core_aliases: Vec<String>,
    collapsed_aliases: Vec<String>,
    collapsed_core_aliases: Vec<String>,
    season_num: Option<i32>,
    target_parts: HashSet<i32>,
}

#[derive(Clone)]
struct PendingCandidate {
    protocol: crate::services::release_availability::Protocol,
    item: RssItem,
    item_key: String,
    exact_hash: String,
    found: MatchResult,
    score: i32,
    new_episode_count: i32,
    is_upgrade: bool,
    release_mapping: Option<crate::services::release_numbering::ReleaseMapping>,
    /// Full pre-disk classification of this item — filename layer,
    /// group-map, temporal, and description-body-when-ambiguous
    /// combined. Computed once in the upgrade gate and reused by the
    /// grab path so the same item isn't classified twice per cycle.
    classification: ClassificationResult,
}

impl PendingCandidate {
    fn trial_source(&self) -> crate::models::grabbed_torrents::source_replay::SourceRef<'_> {
        crate::models::grabbed_torrents::source_replay::SourceRef {
            url: self.item.grab_url(),
            guid: &self.item.guid,
            indexer_id: match self.item.source {
                RssSource::Indexer { id, .. } => Some(id),
                _ => None,
            },
            ..Default::default()
        }
    }

    fn can_trial(&self, episode: i32) -> bool {
        self.found.resolved_eps.len() == 1
            && self.found.resolved_eps.contains(&episode)
            && (!self.item.is_batch
                || self.release_mapping.as_ref().is_some_and(|mapping| {
                    mapping.bound_source().is_some() && mapping.episodes() == [episode]
                }))
    }
}

async fn precheck_episode_trial(
    db: &sqlx::SqlitePool,
    candidate: &PendingCandidate,
    cooldowns: &crate::services::recent_episodes::FailureCooldowns,
    sources: &mut HashMap<(i64, i32), crate::services::recent_episodes::TrialSources>,
    now: i64,
) -> Result<(), String> {
    use crate::services::recent_episodes::TrialSources;
    if candidate.is_upgrade {
        return Ok(());
    }
    if let Some(hold) = cooldowns.protocols.get(&candidate.found.series.id) {
        hold.check(candidate.protocol)?;
    }
    for &episode in &candidate.found.resolved_eps {
        let sid = candidate.found.series.id;
        // General failures and pending revisions keep their existing final
        // check. Source eligibility must be checked before ranking a trial.
        if let Some(hold) = cooldowns.episodes.get(&(sid, episode)) {
            if hold.retry_at > now {
                return Err(hold.reason.clone());
            }
            if !candidate.can_trial(episode) {
                return Err("The hourly retry needs one verified episode".into());
            }
            let sources = match sources.entry((sid, episode)) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(TrialSources::load(db, sid, episode).await?)
                }
            };
            sources.check(
                &candidate.exact_hash,
                &candidate.item.title,
                candidate.trial_source(),
            )?;
        }
    }
    Ok(())
}

impl SeriesMeta {
    fn from_series(series: &series::Series) -> Self {
        let mut alias_input = vec![
            series.title.clone(),
            series.title_romaji.clone(),
            series.title_english.clone(),
            series.title_native.clone(),
        ];
        alias_input.extend(series.alternate_title_list());
        let aliases = auto_search::dedupe_strings(alias_input);

        let season_num = aliases.iter().find_map(|alias| parse_season_number(alias));
        let target_parts = aliases
            .iter()
            .flat_map(|alias| auto_search::part_cour_numbers(alias))
            .collect();

        let [
            expanded,
            core_aliases,
            collapsed_aliases,
            collapsed_core_aliases,
        ] = series_alias_views(&aliases, season_num);

        Self {
            series: series.clone(),
            original_aliases: aliases,
            provider_aliases: Vec::new(),
            related_identity: None,
            season_titles: Default::default(),
            premiere_bound: crate::services::release_numbering::PremiereBound::from_year(
                series.season_year,
            ),
            aliases: expanded,
            core_aliases,
            collapsed_aliases,
            collapsed_core_aliases,
            season_num,
            target_parts,
        }
    }

    fn with_cached_detail(mut self, detail: &crate::services::anilist::AnimeDetail) -> Self {
        self.premiere_bound =
            crate::services::release_numbering::PremiereBound::from_detail(detail)
                .or(self.premiere_bound);
        self.provider_aliases = auto_search::collect_synonym_aliases(detail)
            .iter()
            .map(|name| auto_search::normalize_title(name))
            .collect();
        let own = [self.original_aliases.clone(), self.provider_aliases.clone()].concat();
        let related = auto_search::collect_related_identity_aliases(detail, &own);
        if !related.is_empty() {
            self.related_identity =
                Some(auto_search::SiblingRejectPrecompute::build(&own, &related));
        }
        self
    }

    fn has_exact_episode_title(&self, title: &str, episode: i32) -> bool {
        let mut aliases = [self.original_aliases.clone(), self.provider_aliases.clone()].concat();
        aliases.extend(auto_search::sequel_variant_aliases(&aliases));
        let without_related;
        let related = match &self.related_identity {
            Some(related) => related,
            None => {
                without_related = auto_search::SiblingRejectPrecompute::build(&aliases, &[]);
                &without_related
            }
        };
        auto_search::classify_match(
            title,
            &aliases,
            related,
            &auto_search::SearchTarget::Episode(episode),
            self.season_num.unwrap_or(1),
            false,
            0,
        )
        .is_some_and(|matched| matched.kind == auto_search::MatchKind::Verbatim)
            && !auto_search::names_more_than_the_series(title, &aliases)
    }
}

/// Read existing metadata once per series at pass construction. Feed-item
/// matching below stays entirely in memory, including when the cache is absent
/// or malformed; this path must never hydrate metadata from a provider.
async fn load_series_meta(db: &sqlx::SqlitePool, tracked: &[series::Series]) -> Vec<SeriesMeta> {
    let mut result = Vec::with_capacity(tracked.len());
    for series in tracked {
        let mut meta = SeriesMeta::from_series(series);
        if crate::services::release_numbering::regular_episode_format(
            &series.format,
            series.episodes,
        ) {
            match crate::services::release_numbering::SeasonTitles::load(db, series.anilist_id)
                .await
            {
                Ok(titles) => meta.season_titles = titles,
                Err(reason) => {
                    tracing::warn!(%reason,"Skipping RSS entry with missing season evidence");
                    continue;
                }
            }
        }
        if let Ok(Some(cached)) =
            crate::models::metadata_cache::get_by_series_id(db, series.id).await
            && cached.provider_id == series.anilist_id
            && cached.detail.id == series.anilist_id
        {
            meta = meta.with_cached_detail(&cached.detail);
        }
        result.push(meta);
    }
    result
}

fn series_alias_views(aliases: &[String], season_num: Option<i32>) -> [Vec<String>; 4] {
    let mut expanded = aliases.to_vec();
    let mut core_aliases = Vec::new();
    let mut collapsed_aliases = Vec::new();
    let mut collapsed_core_aliases = Vec::new();

    for alias in aliases {
        let normalized = auto_search::normalize_title(alias);
        if !normalized.is_empty() {
            expanded.push(normalized.clone());
            collapsed_aliases.push(collapse_alias(&normalized));
        }
        let core = normalize_core_title(&normalized);
        if !core.is_empty() {
            core_aliases.push(core.clone());
            expanded.push(core.clone());
            collapsed_core_aliases.push(collapse_alias(&core));
            if let Some(season) = season_num {
                expanded.push(format!("{} s{}", core, season));
                expanded.push(format!("{} season {}", core, season));
                expanded.push(format!("{} {} season", core, ordinal_suffix(season)));
            }
        }
    }

    [
        expanded,
        core_aliases,
        collapsed_aliases,
        collapsed_core_aliases,
    ]
    .map(auto_search::dedupe_strings)
}

pub async fn sync_once(state: &AppState, trigger: &str) -> Result<SyncSummary, String> {
    let _guard = RSS_SYNC_LOCK
        .try_lock()
        .map_err(|_| "RSS sync is already running".to_string())?;

    // PR 112 review #3 — hoist the master-flag check up to here
    // so an off install doesn't write a `rss_runs` row + two log
    // rows every 60s tick. The cheap config read is a single
    // SELECT; we eat that to honor the kill switch's intent
    // ("don't poll, don't make noise"). Returning the same
    // SyncSummary shape the inner function would for the
    // master-off branch keeps callers' summary parsing stable.
    let cfg_master_off = config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .map(|c| !c.rss_master_enabled)
        .unwrap_or(false);
    if cfg_master_off {
        return Ok(SyncSummary {
            items_seen: 0,
            matched: 0,
            grabbed: 0,
            skipped: 0,
            detail: "RSS master switch is off; no sources polled".to_string(),
        });
    }

    let run_id = rss::start_run(&state.db, trigger)
        .await
        .map_err(|e| e.to_string())?;
    // Each provider/native request retains its own deadline. Cancelling the
    // complete pass after a native add can strand its durable ownership.
    let result = sync_once_inner(state, trigger).await;

    match &result {
        Ok(summary) => {
            let _ = rss::finish_run(
                &state.db,
                run_id,
                rss::RunSummary {
                    status: "ok",
                    items_seen: summary.items_seen,
                    matched: summary.matched,
                    grabbed: summary.grabbed,
                    skipped: summary.skipped,
                    detail: &summary.detail,
                },
            )
            .await;
        }
        Err(err) => {
            let _ = rss::finish_run(
                &state.db,
                run_id,
                rss::RunSummary {
                    status: "error",
                    items_seen: 0,
                    matched: 0,
                    grabbed: 0,
                    skipped: 0,
                    detail: err,
                },
            )
            .await;
        }
    }

    result
}

/// multi-rss commit F — fan out across every enabled source and
/// return the merged `Vec<RssItem>`. Each item carries its own
/// `RssSource` attribution (set by the per-source fetch helper)
/// so the rest of `sync_once_inner` is feed-source-blind on the
/// hot path.
///
/// Per-source error isolation: a failing source logs + writes its
/// `last_poll_error` row but doesn't poison the rest of the
/// fan-out. The success path writes `last_polled_at` +
/// `last_item_count` so the Settings UI's status chips reflect
/// the most recent run.
///
/// Sources fetched (in the order their items land in the merged
/// vec — relevant for the cross-source dedup tiebreak: first
/// occurrence wins):
///   1. Nyaa (when `cfg.rss_enabled` is on),
///   2. each `indexers` row with `enabled=1 AND rss_enabled=1`,
///   3. each `direct_rss_feeds` row with `enabled=1`.
///
/// The order matches the plan's "Nyaa is the protected hot path"
/// invariant — Nyaa's items go in first so a release surfaced on
/// both Nyaa and an indexer attributes to Nyaa for grab routing,
/// matching the v1 behavior.
/// Whether the built-in Nyaa feed is polled: the Nyaa card's RSS toggle
/// (`rss_enabled`, with the older `disable_nyaa_rss` opt-out still
/// honored) and the card's master switch. Indexer and direct feeds
/// have their own per-row flags; `rss_master_enabled` above them all.
pub fn nyaa_rss_enabled(cfg: &config::Config) -> bool {
    cfg.nyaa_enabled && cfg.rss_enabled && !cfg.disable_nyaa_rss
}

async fn fetch_all_sources(
    state: &AppState,
    cfg: &config::Config,
    has_music_series: bool,
    indexer_categories: &[i32],
) -> Vec<RssItem> {
    let mut items: Vec<RssItem> = Vec::new();

    // 1. Nyaa — gate on `cfg.rss_enabled` (legacy v1 flag, plan
    //    decision #8 keeps its semantics) AND `!cfg.disable_nyaa_rss`
    //    (Nyaa-specific opt-out for users who only
    //    want indexer-RSS / direct-RSS feeds polled). Master flag
    //    has already been honored at the sync_once_inner top.
    if nyaa_rss_enabled(cfg) {
        match fetch_feeds(auto_search::allows_non_english(cfg), has_music_series).await {
            Ok(nyaa_items) => items.extend(nyaa_items),
            Err(err) => {
                logger::warn(
                    &state.db,
                    LogCategory::Rss,
                    "Nyaa RSS fetch failed; skipping",
                    &err,
                )
                .await;
            }
        }
    }

    // 2. Indexer-RSS — every torznab/newznab indexer with
    //    `rss_enabled = 1`. Each fetch runs `Indexer::search()`
    //    with empty `q` against `?t=tvsearch&cat=<what the library
    //    needs>` (`indexers::rss_categories`: anime, plus Movies or
    //    XXX when a tracked series would search them), narrowed by
    //    the caps or replaced by the row's override inside the
    //    client, and short-circuits on the existing rate-limit
    //    cooldown state machine in `services/indexers/torznab/client.rs`.
    let indexer_rows = crate::models::indexers::list_rss_enabled(&state.db)
        .await
        .unwrap_or_default();
    let indexer_snapshot = state.indexers.read().await.clone();
    for row in &indexer_rows {
        // Look up the live `Arc<dyn Indexer>` from the in-memory
        // cache so we don't re-instantiate the reqwest client per
        // tick. The cache is rebuilt on every indexer upsert (see
        // commit G's cache-invalidation hook), so a freshly-flipped
        // `rss_enabled` row is reachable on the next tick.
        let live = indexer_snapshot.iter().find(|i| i.id() == row.id).cloned();
        let Some(indexer) = live else {
            // DB has the row but cache is stale — log + skip.
            logger::debug(
                &state.db,
                LogCategory::Rss,
                "Indexer-RSS poll: live indexer cache missing row; will pick up after next rebuild",
                &format!("indexer_id={}", row.id),
            )
            .await;
            continue;
        };
        match crate::services::indexers::fetch_indexer_rss(&*indexer, indexer_categories).await {
            Ok(fetched) => {
                let count = fetched.len() as i32;
                items.extend(fetched);
                let _ =
                    crate::models::indexers::record_rss_poll_metrics(&state.db, row.id, count, "")
                        .await;
            }
            Err(err) if cooldown::is_deferred(&err) => {
                // The cooldown bypasses the request. Keep the last real poll
                // metrics and report the deadline once.
                if logger::first_in_window(
                    &format!("rss-indexer-deferred:{}:{err}", row.id),
                    std::time::Duration::from_secs(cooldown::MAX_WAIT_SECONDS),
                ) {
                    logger::info(
                        &state.db,
                        LogCategory::Rss,
                        &format!("Indexer-RSS poll deferred: {}", row.name),
                        &err,
                    )
                    .await;
                }
            }
            Err(err) => {
                let _ =
                    crate::models::indexers::record_rss_poll_metrics(&state.db, row.id, 0, &err)
                        .await;
                logger::warn(
                    &state.db,
                    LogCategory::Rss,
                    &format!("Indexer-RSS poll failed: {}", row.name),
                    &err,
                )
                .await;
                // Notify only on errors that can indicate an outage.
                if !cooldown::is_rate_limit(&err) {
                    crate::services::notifications::emit_indexer_down(state, row.id, &err).await;
                }
            }
        }
    }

    // 3. Direct feeds — every `direct_rss_feeds` row with
    //    `enabled = 1`. `feed::fetch_user_feed` already stamps
    //    `RssSource::UserFeed { id, name }` per the source we
    //    pass in. Each feed gets its own poll-metrics row write
    //    so the Settings UI's chip is accurate per-feed.
    let direct_rows = crate::models::direct_rss_feeds::list_enabled(&state.db)
        .await
        .unwrap_or_default();
    for row in &direct_rows {
        let source = RssSource::UserFeed {
            id: row.id,
            name: row.name.clone(),
        };
        match feed::fetch_user_feed(&row.url, source).await {
            Ok(fetched) => {
                let count = fetched.len() as i32;
                items.extend(fetched);
                let _ = crate::models::direct_rss_feeds::record_poll_metrics(
                    &state.db, row.id, count, "",
                )
                .await;
            }
            Err(err) => {
                let _ = crate::models::direct_rss_feeds::record_poll_metrics(
                    &state.db, row.id, 0, &err,
                )
                .await;
                logger::warn(
                    &state.db,
                    LogCategory::Rss,
                    &format!("Direct-RSS poll failed: {}", row.name),
                    &err,
                )
                .await;
            }
        }
    }

    items
}

async fn sync_once_inner(state: &AppState, trigger: &str) -> Result<SyncSummary, String> {
    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| e.to_string())?
        .unwrap_or_default();

    // multi-rss commit F — master kill switch. Off short-circuits
    // before any fetch fires; the supervised-task loop stays alive
    // so flipping the master back on takes effect within one tick
    // (no restart needed). Per the plan's truth table, the master
    // overrides every per-source flag.
    //
    // PR 112 review #3 — the outer `sync_once` already
    // short-circuits on the master flag before writing a
    // `rss_runs` row, so this branch is defense-in-depth (covers
    // a future caller that bypasses `sync_once`). The cheap
    // re-read is acceptable for the redundancy.
    if !cfg.rss_master_enabled {
        return Ok(SyncSummary {
            items_seen: 0,
            matched: 0,
            grabbed: 0,
            skipped: 0,
            detail: "RSS master switch is off; no sources polled".to_string(),
        });
    }

    let acquisition_settings = history::Settings::capture(state, &cfg).await?;
    let tracked = series::get_all(&state.db)
        .await
        .map_err(|e| e.to_string())?;
    let effective_configs = crate::services::language_preferences::resolve_snapshot(
        &state.db,
        &cfg,
        &tracked.iter().map(|s| s.id).collect::<Vec<_>>(),
    )
    .await?;
    let mut fetch_cfg = cfg.clone();
    for release in &tracked {
        let Some(Ok(effective_policy)) = effective_configs.get(&release.id) else {
            continue;
        };
        let effective = &effective_policy.config;
        fetch_cfg.allow_non_english |= auto_search::allows_non_english(effective);
    }
    let has_music_series = tracked.iter().any(|s| s.format == "MUSIC");
    let indexer_categories = crate::services::indexers::rss_categories(
        tracked.iter().map(|s| (s.format.as_str(), s.is_adult)),
    );
    let items = fetch_all_sources(state, &fetch_cfg, has_music_series, &indexer_categories).await;
    for row in &tracked {
        let _ = monitoring_service::ensure_series_monitoring_rows(&state.db, row).await;
    }
    // Current durable owners protect every source. Native Nyaa-client jobs
    // without an owner provide an additional conservative queue guard.
    let (nyaa_client, nyaa_client_id) = match state
        .client_for_nyaa_with_id(cfg.nyaa_download_client_id)
        .await
    {
        Some((c, id)) => (Some(c), Some(id)),
        None => (None, None),
    };

    // One compiled-CF snapshot for the whole RSS pass so each item's
    // score reflects the user's CF profile. Without this thread-through
    // the auto-search path applied CFs but the RSS path silently
    // bypassed them — a 10-bit/x265/FLAC release the user explicitly
    // boosted via CF would tie or lose to a plain release on the
    // every-60s auto-grab path while ranking correctly in the manual
    // search UI.
    let cfs = state.custom_formats.read().await.clone();
    // SeaDex, gated as the searches gate it: looked up only when the
    // `seadex_enabled` switch or a SeaDex Custom Format asks for it,
    // and the built-in bonus only when no such CF owns that number.
    // Scoring waits until every item has been through the gates, so
    // the lookup covers only series with an item about to be scored
    // and is one batched request for all of them
    // (`auto_search::seadex_hashes_for_rss`).
    let (seadex_needs_lookup, seadex_boost_enabled) = auto_search::seadex_gates(&cfg, &cfs);
    // The upgrade gate scores both sides without SeaDex, as the sweep
    // does (`upgrade::judge_release_for_episode`): the file on disk
    // carries no hash to look up, so a pick on the incoming side only
    // would tilt every comparison.
    let no_seadex_hashes: HashSet<String> = HashSet::new();

    // PR 112 review #5 — pre-load every direct feed's
    // `download_client_id` pin into a HashMap so the per-item
    // grab dispatcher resolves in-memory rather than firing one
    // SELECT per direct-fed item. The fan-out's `list_enabled`
    // call already pulled these rows from the DB; we re-query
    // here so the snapshot is fresh at grab time (a feed pin
    // edited mid-tick still gets honored). Single SELECT vs
    // N×items.
    let direct_feed_pins: HashMap<i64, Option<i64>> =
        crate::models::direct_rss_feeds::list_all(&state.db)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|row| (row.id, row.download_client_id))
            .collect();

    let whitelist = quality::parse_group_list(&cfg.preferred_groups);
    let blacklist = quality::parse_group_list(&cfg.blocked_groups);
    let all_meta = load_series_meta(&state.db, &tracked).await;
    let mut canonical_history =
        history::load(&state.db, nyaa_client.as_deref(), nyaa_client_id, &all_meta).await?;

    // Cache on-disk episode scans per folder to avoid repeated filesystem walks.
    let mut disk_cache: HashMap<String, Vec<media::EpisodeFile>> = HashMap::new();
    let mut monitored_cache: HashMap<i64, HashSet<i32>> = HashMap::new();
    let mut quality_tags_cache: HashMap<
        i64,
        HashMap<i32, crate::models::episode_tags::EpisodeQualityTag>,
    > = HashMap::new();
    let mut observations: HashMap<
        i64,
        HashMap<i32, crate::services::media_requirements::Observed>,
    > = HashMap::new();

    // Upgrade policy for the on-disk gate: quality cutoff, proper
    // policy, and the Custom Format cutoff / increment, read once per
    // sync. `now_secs` anchors the RSS revision window.
    let policy = source::UpgradePolicy::from_config(&cfg);
    let pt_indexer_ids: HashSet<i64> = state
        .indexers
        .read()
        .await
        .iter()
        .filter(|indexer| indexer.is_private_tracker())
        .map(|indexer| indexer.id())
        .collect();
    let now_secs = chrono::Utc::now().timestamp();

    let mut items_seen = 0;
    let mut matched = 0;
    let mut grabbed = 0;
    let mut skipped = 0;
    let mut pending: Vec<PendingCandidate> = Vec::new();

    logger::info(
        &state.db,
        LogCategory::Rss,
        "RSS sync started",
        &format!("trigger={} items={}", trigger, items.len()),
    )
    .await;

    // One SELECT instead of N: pre-load every previously-grabbed
    // (item_key, source, source_id) triple so the per-item dedup
    // check is an in-memory HashSet lookup rather than a round-
    // trip per feed item. Multi-rss commit F: scoped variant pins
    // per-source so a SubsPlease item with `guid=12345` doesn't
    // collide with an unrelated Nyaa item that happens to share
    // the GUID.
    let already_grabbed = rss::grabbed_item_keys_scoped(&state.db)
        .await
        .map_err(|e| e.to_string())?;

    let availability =
        crate::services::release_availability::Policy::load(&cfg, &state.indexers).await;
    let automatic_sources = crate::services::source_numbering::loader::Resolver::default();
    for mut item in items {
        items_seen += 1;
        let item_key = build_item_key(&item);
        let (src_str, src_id) = source_dedup_key(&item.source);
        if already_grabbed.contains(&(item_key.clone(), src_str.to_string(), src_id)) {
            skipped += 1;
            let _ = rss::record_decision(
                &state.db,
                rss::DecisionRecord {
                    item_key: &item_key,
                    title: &item.title,
                    link: &item.link,
                    series_id: None,
                    series_title: "",
                    group_name: &item.group,
                    is_batch: item.is_batch,
                    decision: "skipped",
                    reason: "Already grabbed earlier; skipping duplicate RSS item",
                    source: src_str,
                    source_id: src_id,
                },
            )
            .await;
            continue;
        }

        let source_match =
            exact_source_match(&state.db, &item, &all_meta, &automatic_sources).await;
        let (exact_hash, exact) = match source_match {
            Ok(value) => value,
            Err(reason) => {
                skipped += 1;
                let _ = rss::record_decision(
                    &state.db,
                    rss::DecisionRecord {
                        item_key: &item_key,
                        title: &item.title,
                        link: &item.link,
                        series_id: None,
                        series_title: "",
                        group_name: &item.group,
                        is_batch: item.is_batch,
                        decision: "rejected",
                        reason: &reason,
                        source: src_str,
                        source_id: src_id,
                    },
                )
                .await;
                continue;
            }
        };
        let (found, bound_mapping) = match exact {
            Some((found, mapping)) => {
                item.is_batch |= mapping
                    .bound_source()
                    .is_some_and(|proof| proof.selected_files.len() > 1);
                (Some(found), Some(mapping))
            }
            None => (best_series_match(&item, &all_meta), None),
        };
        let Some(mut found) = found else {
            skipped += 1;
            let diag = build_match_diag(&item, None, 0);
            let reason = format!("No tracked series match | {}", diag);
            let _ = rss::record_decision(
                &state.db,
                rss::DecisionRecord {
                    item_key: &item_key,
                    title: &item.title,
                    link: &item.link,
                    series_id: None,
                    series_title: "",
                    group_name: &item.group,
                    is_batch: item.is_batch,
                    decision: "skipped",
                    reason: &reason,
                    source: src_str,
                    source_id: src_id,
                },
            )
            .await;
            continue;
        };
        let selected_meta = all_meta
            .iter()
            .find(|meta| meta.series.id == found.series.id);
        let source_checks = crate::services::release_numbering::SourceIdentityChecks {
            premiere_bound: selected_meta.and_then(|meta| meta.premiere_bound),
            regular_episodes: crate::services::release_numbering::regular_episode_format(
                &found.series.format,
                found.series.episodes,
            ),
        };
        if let Err(reason) = source_checks.check(&item.title, item.is_batch, item.published_at) {
            skipped += 1;
            let _ = rss::record_decision(
                &state.db,
                rss::DecisionRecord {
                    item_key: &item_key,
                    title: &item.title,
                    link: &item.link,
                    series_id: Some(found.series.id),
                    series_title: &found.series.title,
                    group_name: &item.group,
                    is_batch: item.is_batch,
                    decision: "rejected",
                    reason: &reason,
                    source: src_str,
                    source_id: src_id,
                },
            )
            .await;
            continue;
        }
        let Some(Ok(effective_policy)) = effective_configs.get(&found.series.id) else {
            continue;
        };
        let cfg = effective_policy.config.clone();
        let requirements = crate::services::media_requirements::Policy::from_config(&cfg);

        // Automatic paths take a release only when its title names the
        // series (a title or alias contained verbatim, or the same words);
        // a token-overlap match is left for interactive search.
        //
        // The check reads the winner `best_series_match` picked by its
        // season- and episode-adjusted score, on purpose. When that
        // winner is inexact and an exact match sits lower, the exact one
        // is the series the release fits worse (a season-less entry for
        // a `S2` release, a wrong episode range); grabbing it there would
        // be the wrong-season misgrab the adjustments exist to prevent.
        // Dropping the item is the safe answer, and the sequel-variant
        // aliases (`SeriesMeta::from_series`) keep the right season exact
        // in the common case.
        if found.alias_score < 1.0 {
            skipped += 1;
            let reason = format!(
                "Title does not name the series exactly | {}",
                build_match_diag(&item, Some(&found), 0)
            );
            let _ = rss::record_decision(
                &state.db,
                rss::DecisionRecord {
                    item_key: &item_key,
                    title: &item.title,
                    link: &item.link,
                    series_id: Some(found.series.id),
                    series_title: &found.series.title,
                    group_name: &item.group,
                    is_batch: item.is_batch,
                    decision: "rejected",
                    reason: &reason,
                    source: src_str,
                    source_id: src_id,
                },
            )
            .await;
            continue;
        }

        let single_entry = found.series.format == "MOVIE"
            || (matches!(found.series.format.as_str(), "SPECIAL" | "OVA" | "ONA")
                && found.series.episodes == Some(1));
        let source_url = if item.source == RssSource::Nyaa {
            item.grab_url()
        } else if !item.magnet.is_empty() {
            &item.magnet
        } else {
            &item.torrent
        };
        let reviewed = crate::models::grabbed_torrents::source_replay::episodes_for_source(
            &state.db,
            crate::models::grabbed_torrents::source_replay::SourceRef {
                url: source_url,
                guid: &item.guid,
                indexer_id: match &item.source {
                    RssSource::Indexer { id, .. } => Some(*id),
                    _ => None,
                },
                client_id: None,
                required_replay: false,
            },
            found.series.anilist_id,
        )
        .await;
        let reviewed = reviewed.and_then(|value| {
            if value.is_some() && bound_mapping.is_some() {
                Err(
                    "Episode mapping: migration replay conflicts with a source-numbering review"
                        .into(),
                )
            } else {
                Ok(value)
            }
        });
        let replay_episodes = match reviewed {
            Ok(value) => value,
            Err(reason) => {
                skipped += 1;
                let _ = rss::record_decision(
                    &state.db,
                    rss::DecisionRecord {
                        item_key: &item_key,
                        title: &item.title,
                        link: &item.link,
                        series_id: Some(found.series.id),
                        series_title: &found.series.title,
                        group_name: &item.group,
                        is_batch: item.is_batch,
                        decision: "rejected",
                        reason: &reason,
                        source: src_str,
                        source_id: src_id,
                    },
                )
                .await;
                continue;
            }
        };
        let mut release_mapping = if let Some(episodes) = replay_episodes {
            found.resolved_eps = episodes.into_iter().collect();
            let meta = SeriesMeta::from_series(&found.series);
            let family = related_family(&meta, &all_meta);
            found.canonical_abs_eps =
                canonical_absolute_numbers(&meta, &family, &found.resolved_eps);
            found.resolution_mode = "reviewed_source_files";
            None
        } else if let Some(mapping) = bound_mapping {
            Some(mapping)
        } else if single_entry {
            None
        } else {
            // The family-count fallback is evidence of ambiguity, never proof
            // of an offset. Use the same gate as automatic episode search.
            let offset = if found.resolution_mode == "absolute_mapped" {
                found.series.cumulative_prior_episodes.max(1)
            } else {
                found.series.cumulative_prior_episodes
            };
            let decision = if found.resolution_mode.ends_with("_miss") {
                Err("Episode mapping: source season/episode does not match the entry".into())
            } else {
                match crate::services::release_numbering::NumberingContext::load(
                    found.series.anilist_id,
                    found.series.mal_id,
                    &found.series.format,
                    found.series.episodes,
                    offset,
                    SeriesMeta::from_series(&found.series)
                        .season_num
                        .unwrap_or(1),
                )
                .await
                {
                    Ok(ctx) => {
                        let episode = found
                            .resolved_eps
                            .iter()
                            .next()
                            .copied()
                            .filter(|_| !item.is_batch && found.resolved_eps.len() == 1);
                        let verified = ctx
                            .verified_airing(&state.db, episode, found.series.mal_id)
                            .await
                            .filter(|_| {
                                selected_meta.zip(episode).is_some_and(|(meta, episode)| {
                                    meta.has_exact_episode_title(&item.title, episode)
                                })
                            });
                        ctx.choose_with_verified_airing(&item.title, item.is_batch, verified)
                    }
                    Err(reason) => Err(reason),
                }
            };
            match decision {
                Ok(mapping) => {
                    found.resolved_eps = mapping.episodes().into_iter().collect();
                    let meta = SeriesMeta::from_series(&found.series);
                    let family = related_family(&meta, &all_meta);
                    found.canonical_abs_eps =
                        canonical_absolute_numbers(&meta, &family, &found.resolved_eps);
                    found.resolution_mode = "saved_release_mapping";
                    Some(mapping)
                }
                Err(reason) => {
                    skipped += 1;
                    let _ = rss::record_decision(
                        &state.db,
                        rss::DecisionRecord {
                            item_key: &item_key,
                            title: &item.title,
                            link: &item.link,
                            series_id: Some(found.series.id),
                            series_title: &found.series.title,
                            group_name: &item.group,
                            is_batch: item.is_batch,
                            decision: "rejected",
                            reason: &reason,
                            source: src_str,
                            source_id: src_id,
                        },
                    )
                    .await;
                    continue;
                }
            }
        };
        matched += 1;

        if group_matches_blacklist(&item.group, &blacklist) {
            skipped += 1;
            let reason = format!(
                "Blocked group: {} | {}",
                item.group,
                build_match_diag(&item, Some(&found), 0)
            );
            let _ = rss::record_decision(
                &state.db,
                rss::DecisionRecord {
                    item_key: &item_key,
                    title: &item.title,
                    link: &item.link,
                    series_id: Some(found.series.id),
                    series_title: &found.series.title,
                    group_name: &item.group,
                    is_batch: item.is_batch,
                    decision: "rejected",
                    reason: &reason,
                    source: src_str,
                    source_id: src_id,
                },
            )
            .await;
            continue;
        }

        if !whitelist.is_empty() && !group_matches_whitelist(&item.group, &whitelist) {
            skipped += 1;
            let reason = if item.group.trim().is_empty() {
                format!(
                    "Release group missing and whitelist is enabled | {}",
                    build_match_diag(&item, Some(&found), 0)
                )
            } else {
                format!(
                    "Group not in whitelist: {} | {}",
                    item.group,
                    build_match_diag(&item, Some(&found), 0)
                )
            };
            let _ = rss::record_decision(
                &state.db,
                rss::DecisionRecord {
                    item_key: &item_key,
                    title: &item.title,
                    link: &item.link,
                    series_id: Some(found.series.id),
                    series_title: &found.series.title,
                    group_name: &item.group,
                    is_batch: item.is_batch,
                    decision: "rejected",
                    reason: &reason,
                    source: src_str,
                    source_id: src_id,
                },
            )
            .await;
            continue;
        }

        // A special (`OVA 01`, `- SP1`) of a TV series is not one of its
        // episodes. The interactive picker is the way to grab one; the
        // import then files it under Specials.
        if media::is_tv_format(&found.series.format) && media::is_special_release(&item.title) {
            skipped += 1;
            let reason = format!(
                "Special release of a TV series | {}",
                build_match_diag(&item, Some(&found), 0)
            );
            let _ = rss::record_decision(
                &state.db,
                rss::DecisionRecord {
                    item_key: &item_key,
                    title: &item.title,
                    link: &item.link,
                    series_id: Some(found.series.id),
                    series_title: &found.series.title,
                    group_name: &item.group,
                    is_batch: item.is_batch,
                    decision: "rejected",
                    reason: &reason,
                    source: src_str,
                    source_id: src_id,
                },
            )
            .await;
            continue;
        }
        let monitored_eps = if let Some(cached) = monitored_cache.get(&found.series.id) {
            cached.clone()
        } else {
            let values: HashSet<i32> = rss_monitored_episodes(&state.db, &found.series)
                .await
                .unwrap_or_default()
                .into_iter()
                .collect();
            monitored_cache.insert(found.series.id, values.clone());
            values
        };

        if let Some(proof) = release_mapping
            .as_ref()
            .and_then(|mapping| mapping.bound_source())
            && proof.origin() == Ok(crate::services::source_numbering::ProofOrigin::AutomaticUnique)
        {
            let names: Vec<_> = proof
                .selected_files
                .iter()
                .filter(|file| {
                    (file.target_first..=file.target_last).all(|ep| monitored_eps.contains(&ep))
                })
                .map(|file| file.name.clone())
                .collect();
            let narrowed = proof.narrow_to(&names).and_then(|proof| {
                crate::services::release_numbering::ReleaseMapping::from_bound_source(&proof)
            });
            let mapping = match narrowed {
                Ok(mapping) => mapping,
                Err(reason) => {
                    skipped += 1;
                    let _ = rss::record_decision(
                        &state.db,
                        rss::DecisionRecord {
                            item_key: &item_key,
                            title: &item.title,
                            link: &item.link,
                            series_id: Some(found.series.id),
                            series_title: &found.series.title,
                            group_name: &item.group,
                            is_batch: item.is_batch,
                            decision: "rejected",
                            reason: &reason,
                            source: src_str,
                            source_id: src_id,
                        },
                    )
                    .await;
                    continue;
                }
            };
            found.resolved_eps = mapping.episodes().into_iter().collect();
            let meta = SeriesMeta::from_series(&found.series);
            let family = related_family(&meta, &all_meta);
            found.canonical_abs_eps =
                canonical_absolute_numbers(&meta, &family, &found.resolved_eps);
            item.is_batch = mapping
                .bound_source()
                .is_some_and(|proof| proof.selected_files.len() > 1);
            release_mapping = Some(mapping);
        }

        if let Err(reason) = crate::models::grabbed_torrents::ensure_automatic_compatibility(
            &state.db,
            &item.info_hash,
            found.series.anilist_id,
            release_mapping.as_ref(),
        )
        .await
        {
            skipped += 1;
            let _ = rss::record_decision(
                &state.db,
                rss::DecisionRecord {
                    item_key: &item_key,
                    title: &item.title,
                    link: &item.link,
                    series_id: Some(found.series.id),
                    series_title: &found.series.title,
                    group_name: &item.group,
                    is_batch: item.is_batch,
                    decision: "rejected",
                    reason: &reason,
                    source: src_str,
                    source_id: src_id,
                },
            )
            .await;
            continue;
        }

        let actionable_eps: HashSet<i32> = found
            .resolved_eps
            .iter()
            .copied()
            .filter(|ep| monitored_eps.contains(ep))
            .collect();

        let disk_files = if let Some(cached) = disk_cache.get(&found.series.folder_name) {
            cached
        } else {
            let files = media::scan_series_folder(&cfg.media_root, &found.series).await;
            disk_cache
                .entry(found.series.folder_name.clone())
                .or_insert(files)
        };
        let qtags = if let Some(cached) = quality_tags_cache.get(&found.series.id) {
            cached
        } else {
            let tags = episode_tags::get_for_series(&state.db, found.series.id)
                .await
                .unwrap_or_default();
            quality_tags_cache.entry(found.series.id).or_insert(tags)
        };
        if requirements.enabled && !observations.contains_key(&found.series.id) {
            let observed = crate::services::media_requirements::observe_files(
                &state.db,
                &cfg,
                &found.series.folder_name,
                disk_files,
            )
            .await;
            observations.insert(found.series.id, observed);
        }
        // Classify the incoming release once per item using the full
        // pre-disk pipeline (filename + group-map + temporal +
        // description-body-when-ambiguous). Stashed on
        // `PendingCandidate` below so the grab path can reuse it for
        // `episode_tags::record_grab` without re-classifying.
        //
        // Description-body fetching inside `classify_release` is
        // already self-gated: clean L1+L3+L4 verdicts skip the HTTP
        // entirely; ambiguous items fetch once and cache via
        // `nyaa_description_cache` so downstream (scoring, grab) hits
        // the cache.
        let incoming_classification = source::classify_release(
            &state.db,
            &item.title,
            Some(&item.resolution),
            Some(source::NyaaContext {
                info_hash: &item.info_hash,
                view_url: &item.link,
                is_batch: item.is_batch,
            }),
            Some(source::SeriesContext {
                status: &found.series.status,
                season_year: found.series.season_year,
                end_year: found.series.end_year,
            }),
        )
        .await;
        // The release's own Custom Format total, compared against the
        // on-disk file's inside the upgrade gate. Same evaluator call
        // `score_candidate` makes; RssItem carries no size, so Size
        // specs stay unmatched on this side too.
        let incoming_cf_score = crate::services::custom_formats::total_cf_score_for_release(
            &cfs,
            &incoming_classification,
            &item.title,
            &item.group,
            0,
            &item.info_hash,
            &no_seadex_hashes,
        );
        let gate = UpgradeGate {
            series_allows_upgrades: found.series.allow_upgrades
                && (!requirements.enabled
                    || found.series.allow_pt_upgrades
                    || !matches!(&item.source, RssSource::Indexer { id, .. } if pt_indexer_ids.contains(id))),
            policy: &policy,
            cfs: &cfs,
            now_secs,
            incoming_revision: media::parse_release_revision(&item.title),
            incoming_group: &item.group,
            incoming_cf_score,
            requirements: Some(&requirements),
            observed: observations.get(&found.series.id),
            incoming_title: &item.title,
        };
        // A pack also carries unmonitored existing episodes. Their targets
        // remain protected even when another covered episode is monitored.
        let evaluated_eps = if requirements.enabled {
            actionable_eps
                .iter()
                .copied()
                .chain(
                    found
                        .resolved_eps
                        .iter()
                        .copied()
                        .filter(|ep| disk_files.iter().any(|file| file.holds(*ep))),
                )
                .collect()
        } else {
            actionable_eps
        };
        let decision = evaluate_candidate(
            &found.series,
            &item,
            &incoming_classification,
            disk_files,
            &evaluated_eps,
            &gate,
            qtags,
        );
        if let Some(reason) = decision.reject_reason {
            skipped += 1;
            let reason = format!("{} | {}", reason, build_match_diag(&item, Some(&found), 0));
            let _ = rss::record_decision(
                &state.db,
                rss::DecisionRecord {
                    item_key: &item_key,
                    title: &item.title,
                    link: &item.link,
                    series_id: Some(found.series.id),
                    series_title: &found.series.title,
                    group_name: &item.group,
                    is_batch: item.is_batch,
                    decision: "rejected",
                    reason: &reason,
                    source: src_str,
                    source_id: src_id,
                },
            )
            .await;
            continue;
        }

        // The exact-revision history check, then Sonarr's queue check:
        // the gate above judged disk files only, and a lower revision
        // of the same item still in history while the episode is not
        // on disk is the `v1` downloading when its `v2` posts. The
        // release would replace it at import, so the rules for a file
        // apply here too (`judge_queued_revision`).
        let incoming_version = media::parse_release_revision(&item.title).version;
        let history_reason = if canonical_history.contains(&found, item.is_batch, incoming_version)
        {
            Some("Logical episode already has a current queued owner".to_string())
        } else if !decision.is_upgrade
            && let Some(queued) =
                canonical_history.lower_revision(&found, item.is_batch, incoming_version)
        {
            judge_queued_revision(&policy, queued, &item.group).err()
        } else {
            None
        };
        if let Some(reason) = history_reason {
            skipped += 1;
            let reason = format!("{} | {}", reason, build_match_diag(&item, Some(&found), 0));
            let _ = rss::record_decision(
                &state.db,
                rss::DecisionRecord {
                    item_key: &item_key,
                    title: &item.title,
                    link: &item.link,
                    series_id: Some(found.series.id),
                    series_title: &found.series.title,
                    group_name: &item.group,
                    is_batch: item.is_batch,
                    decision: "rejected",
                    reason: &reason,
                    source: src_str,
                    source_id: src_id,
                },
            )
            .await;
            continue;
        }

        if let Err(reason) = check_airing(&state.db, &found).await {
            skipped += 1;
            record_availability_hold(state, &item, &item_key, &found, &reason).await;
            continue;
        }

        // Resolve missing peer data only for an otherwise actionable release.
        // This still precedes scoring/bucket selection, so a stalled preferred
        // result cannot hide a healthy torrent or a Usenet alternative.
        let available_client =
            resolve_dispatch_for_item(state, &cfg, &item, &direct_feed_pins).await;
        let client_protocol = available_client
            .as_ref()
            .map(|(client, _)| client.protocol())
            .unwrap_or("unknown");
        if let Err(reason) = availability.check_rss(&mut item, client_protocol).await {
            skipped += 1;
            record_availability_hold(state, &item, &item_key, &found, &reason).await;
            continue;
        }
        pending.push(PendingCandidate {
            protocol: crate::services::release_availability::Policy::rss_protocol(
                &item,
                client_protocol,
            ),
            item,
            item_key,
            exact_hash,
            found,
            // Scored below, once the SeaDex hashes are in.
            score: 0,
            new_episode_count: decision.new_episode_count,
            is_upgrade: decision.is_upgrade,
            release_mapping,
            classification: incoming_classification,
        });
    }

    let pending_anilist_ids: Vec<i64> = pending
        .iter()
        .map(|cand| cand.found.series.anilist_id)
        .collect();
    let seadex_hashes =
        auto_search::seadex_hashes_for_rss(&state.db, seadex_needs_lookup, &pending_anilist_ids)
            .await;
    for cand in &mut pending {
        let Some(Ok(effective_policy)) = effective_configs.get(&cand.found.series.id) else {
            continue;
        };
        let effective_cfg = effective_policy.config.clone();
        let hashes = seadex_hashes
            .get(&cand.found.series.anilist_id)
            .unwrap_or(&no_seadex_hashes);
        cand.score = score_candidate(
            &state.db,
            &effective_cfg,
            &cand.item,
            &cand.found.series,
            &cand.found.resolved_eps,
            cand.found.alias_score,
            cand.found.parsed.parse_mode,
            &cfs,
            SeaDexScoring {
                hashes,
                boost_enabled: seadex_boost_enabled,
            },
        )
        .await;
    }

    // The acquisition floor uses the same complete CF context as scoring,
    // including SeaDex hashes; source/CF upgrade cutoffs remain separate.
    let now = chrono::Utc::now().timestamp();
    let retry_series: Vec<_> = pending
        .iter()
        .filter(|candidate| !candidate.is_upgrade)
        .map(|candidate| candidate.found.series.id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let cooldowns =
        crate::services::recent_episodes::failure_cooldowns(&state.db, &retry_series, now)
            .await
            .map_err(|error| error.to_string())?;
    let mut trial_sources = HashMap::new();
    let duplicates = if pending
        .iter()
        .any(|candidate| matches!(candidate.item.source, RssSource::Indexer { .. }))
    {
        crate::services::upgrade::nzbget_duplicates::Duplicates::recorded(state, None).await?
    } else {
        Default::default()
    };
    let private = crate::services::receive_only::Pending::load(&state.db).await?;
    let mut eligible_pending = Vec::with_capacity(pending.len());
    for candidate in pending {
        if private.uses(&candidate.exact_hash)
            || candidate
                .found
                .resolved_eps
                .iter()
                .any(|ep| private.owns(candidate.found.series.id, *ep))
        {
            skipped += 1;
            record_availability_hold(
                state,
                &candidate.item,
                &candidate.item_key,
                &candidate.found,
                "Receive-only transfer already pending",
            )
            .await;
            continue;
        }
        let hashes = seadex_hashes
            .get(&candidate.found.series.anilist_id)
            .unwrap_or(&no_seadex_hashes);
        let cf_score = crate::services::custom_formats::total_cf_score_for_release(
            &cfs,
            &candidate.classification,
            &candidate.item.title,
            &candidate.item.group,
            0,
            &candidate.item.info_hash,
            hashes,
        );
        if cf_score < cfg.custom_format_minimum_score {
            skipped += 1;
            let (source, source_id) = source_dedup_key(&candidate.item.source);
            let _ = rss::record_decision(
                &state.db,
                rss::DecisionRecord {
                    item_key: &candidate.item_key,
                    title: &candidate.item.title,
                    link: &candidate.item.link,
                    series_id: Some(candidate.found.series.id),
                    series_title: &candidate.found.series.title,
                    group_name: &candidate.item.group,
                    is_batch: candidate.item.is_batch,
                    decision: "rejected",
                    reason: "Release is below the Custom Format minimum score",
                    source,
                    source_id,
                },
            )
            .await;
            continue;
        }
        // Choose the winner from eligible sources. A blocked release must
        // never suppress another candidate for the same episode.
        if crate::models::grabbed_torrents::is_blocklisted_source(
            &state.db,
            candidate.found.series.id,
            &candidate.exact_hash,
            &candidate.item.title,
            candidate.protocol,
        )
        .await
        {
            skipped += 1;
            let reason = format!(
                "Blocklisted release | {}",
                build_match_diag(&candidate.item, Some(&candidate.found), candidate.score)
            );
            record_availability_hold(
                state,
                &candidate.item,
                &candidate.item_key,
                &candidate.found,
                &reason,
            )
            .await;
            continue;
        }
        if candidate.found.resolved_eps.iter().any(|&episode| {
            duplicates.contains_source(candidate.found.series.id, episode, candidate.trial_source())
        }) {
            skipped += 1;
            record_availability_hold(
                state,
                &candidate.item,
                &candidate.item_key,
                &candidate.found,
                "NZBGet already discarded this source. Trying other eligible sources.",
            )
            .await;
            continue;
        }
        if let Err(reason) =
            precheck_episode_trial(&state.db, &candidate, &cooldowns, &mut trial_sources, now).await
        {
            skipped += 1;
            record_availability_hold(
                state,
                &candidate.item,
                &candidate.item_key,
                &candidate.found,
                &reason,
            )
            .await;
            continue;
        }
        eligible_pending.push(candidate);
    }
    let pending = eligible_pending;

    // multi-rss commit F — top-level guard is now "any client at
    // all configured" (default exists). Per-item dispatch routing
    // happens inside the grab loop via `resolve_dispatch_for_item`.
    if state.default_download_client().await.is_none() {
        for cand in pending {
            skipped += 1;
            let reason = format!(
                "Download client is not configured | {}",
                build_match_diag(&cand.item, Some(&cand.found), cand.score)
            );
            let (src_str, src_id) = source_dedup_key(&cand.item.source);
            let _ = rss::record_decision(
                &state.db,
                rss::DecisionRecord {
                    item_key: &cand.item_key,
                    title: &cand.item.title,
                    link: &cand.item.link,
                    series_id: Some(cand.found.series.id),
                    series_title: &cand.found.series.title,
                    group_name: &cand.item.group,
                    is_batch: cand.item.is_batch,
                    decision: "rejected",
                    reason: &reason,
                    source: src_str,
                    source_id: src_id,
                },
            )
            .await;
        }
        let detail = format!(
            "Processed {} items • matched {} • grabbed {} • skipped {}",
            items_seen, matched, grabbed, skipped
        );
        logger::info(&state.db, LogCategory::Rss, "RSS sync finished", &detail).await;
        return Ok(SyncSummary {
            items_seen,
            matched,
            grabbed,
            skipped,
            detail,
        });
    }

    let selections = select_bucket_sources(state, &cfg, &pending, &direct_feed_pins).await?;
    for (mut cand, selection) in pending.into_iter().zip(selections) {
        let (cand_src_str, cand_src_id) = source_dedup_key(&cand.item.source);
        let verified_url = match selection {
            BucketSource::Selected(url) => url,
            BucketSource::Held(reason) => {
                skipped += 1;
                record_availability_hold(state, &cand.item, &cand.item_key, &cand.found, &reason)
                    .await;
                continue;
            }
            BucketSource::LowerRanked => {
                skipped += 1;
                let reason = format!(
                    "Lower score than selected candidate for the same logical episode | {}",
                    build_match_diag(&cand.item, Some(&cand.found), cand.score)
                );
                let _ = rss::record_decision(
                    &state.db,
                    rss::DecisionRecord {
                        item_key: &cand.item_key,
                        title: &cand.item.title,
                        link: &cand.item.link,
                        series_id: Some(cand.found.series.id),
                        series_title: &cand.found.series.title,
                        group_name: &cand.item.group,
                        is_batch: cand.item.is_batch,
                        decision: "rejected",
                        reason: &reason,
                        source: cand_src_str,
                        source_id: cand_src_id,
                    },
                )
                .await;
                continue;
            }
        };

        let available_client =
            resolve_dispatch_for_item(state, &cfg, &cand.item, &direct_feed_pins).await;
        let client_protocol = available_client
            .as_ref()
            .map(|(client, _)| client.protocol())
            .unwrap_or("unknown");
        if let Err(reason) = availability
            .check_rss(&mut cand.item, client_protocol)
            .await
        {
            skipped += 1;
            record_availability_hold(state, &cand.item, &cand.item_key, &cand.found, &reason).await;
            continue;
        }
        let grab_url = cand.item.grab_url();

        // Keep the original source URL for reviewed release mappings.
        let magnet = cand.item.nyaa_dispatch_magnet();
        let client_url = verified_url
            .as_deref()
            .or(magnet.as_deref())
            .unwrap_or(grab_url);
        let info_hash = cand.exact_hash.as_str();
        // multi-rss commit F — resolve the dispatch client per-item
        // based on the source's pin (Nyaa pin / indexer pin /
        // direct-feed pin). A pin pointing at a deleted client
        // returns None — record the per-item rejection without
        // shutting down the whole sync (other items in this tick
        // may have valid pins).
        let Some((client, dispatch_client_id)) =
            resolve_dispatch_for_item(state, &cfg, &cand.item, &direct_feed_pins).await
        else {
            skipped += 1;
            let reason = format!(
                "No download client resolves for source {} | {}",
                cand.item.source.label(),
                build_match_diag(&cand.item, Some(&cand.found), cand.score)
            );
            let (src_str, src_id) = source_dedup_key(&cand.item.source);
            let _ = rss::record_decision(
                &state.db,
                rss::DecisionRecord {
                    item_key: &cand.item_key,
                    title: &cand.item.title,
                    link: &cand.item.link,
                    series_id: Some(cand.found.series.id),
                    series_title: &cand.found.series.title,
                    group_name: &cand.item.group,
                    is_batch: cand.item.is_batch,
                    decision: "rejected",
                    reason: &reason,
                    source: src_str,
                    source_id: src_id,
                },
            )
            .await;
            continue;
        };
        // Coordinate final admission with imports and search retries. The
        // finite RSS pass already holds RSS_SYNC_LOCK; provider work above
        // stays outside the import/configuration locks.
        let _post_processing = crate::services::post_processing::POST_PROC_LOCK
            .lock()
            .await;
        let _config = crate::handlers::settings::CONFIG_WRITE_LOCK.lock().await;
        let stable = if let (Some(Ok(policy)), Some(monitored)) = (
            effective_configs.get(&cand.found.series.id),
            monitored_cache.get(&cand.found.series.id),
        ) {
            acquisition_settings
                .recheck(state, &cand.found.series, &policy.config, monitored)
                .await
        } else {
            Err("Current release policy or monitoring could not be checked".into())
        };
        let current_client =
            resolve_dispatch_for_item(state, &cfg, &cand.item, &direct_feed_pins).await;
        let same_client = current_client.as_ref().is_some_and(|(current, id)| {
            *id == dispatch_client_id && std::sync::Arc::ptr_eq(current, &client)
        });
        if stable.is_err()
            || !same_client
            || (verified_url.is_some() && client.protocol() != "torrent")
        {
            skipped += 1;
            record_availability_hold(
                state,
                &cand.item,
                &cand.item_key,
                &cand.found,
                &stable
                    .err()
                    .unwrap_or_else(|| "Download client changed during RSS discovery".into()),
            )
            .await;
            continue;
        }
        if let Err(reason) = check_airing(&state.db, &cand.found).await {
            skipped += 1;
            record_availability_hold(state, &cand.item, &cand.item_key, &cand.found, &reason).await;
            continue;
        }
        let mut trial_episode = None;
        if !cand.is_upgrade {
            let mut hold = None;
            for &ep in &cand.found.resolved_eps {
                match crate::services::recent_episodes::retry_policy(
                    &state.db,
                    &cfg,
                    cand.found.series.id,
                    ep,
                )
                .await
                .and_then(|p| {
                    p.check_protocol(
                        crate::services::release_availability::Protocol::from_client(
                            client.protocol(),
                        ),
                    )
                }) {
                    Ok(false) => {}
                    Ok(true) if cand.can_trial(ep) => trial_episode = Some(ep),
                    Ok(true) => {
                        hold = Some("The hourly retry needs one verified episode".into());
                        break;
                    }
                    Err(reason) => {
                        hold = Some(reason);
                        break;
                    }
                }
            }
            let slots =
                media::library_slots(cfg.media_root.clone(), vec![(&cand.found.series).into()])
                    .await;
            match slots.get(&cand.found.series.folder_name) {
                None => hold = Some("Library files could not be checked completely".into()),
                Some(have) if cand.found.resolved_eps.iter().any(|ep| have.contains(ep)) => {
                    hold = Some(
                        "A library file arrived after the RSS check; evaluate it on the next pass"
                            .into(),
                    )
                }
                _ => {}
            }
            if let Some(reason) = hold {
                skipped += 1;
                record_availability_hold(state, &cand.item, &cand.item_key, &cand.found, &reason)
                    .await;
                continue;
            }
        }
        if crate::models::grabbed_torrents::is_blocklisted_source(
            &state.db,
            cand.found.series.id,
            info_hash,
            &cand.item.title,
            cand.protocol,
        )
        .await
        {
            skipped += 1;
            record_availability_hold(
                state,
                &cand.item,
                &cand.item_key,
                &cand.found,
                "This exact source was excluded after RSS discovery",
            )
            .await;
            continue;
        }
        if let Some(episode) = trial_episode
            && let Err(reason) = crate::services::recent_episodes::TrialSources::reserve(
                &state.db,
                &cand.found.series,
                episode,
                info_hash,
                &cand.item.title,
                cand.trial_source(),
            )
            .await
        {
            skipped += 1;
            record_availability_hold(state, &cand.item, &cand.item_key, &cand.found, &reason).await;
            continue;
        }
        let mut prepared_bound = None;
        let dispatch = if let Some(mapping) = cand
            .release_mapping
            .as_ref()
            .filter(|mapping| mapping.bound_source().is_some())
        {
            crate::services::source_numbering_grab::add_bound(
                client.as_ref(),
                client_url,
                info_hash,
                mapping,
            )
            .await
            .map(|prepared| {
                let id = prepared.info_hash.clone();
                let outcome = if prepared.newly_added {
                    AddOutcome::Added
                } else {
                    AddOutcome::AlreadyPresent
                };
                prepared_bound = Some(prepared);
                (outcome, id)
            })
        } else {
            client.add_torrent_returning_id(client_url, info_hash).await
        };
        match dispatch {
            Ok((outcome, canonical_id)) => {
                let action = if cand.is_upgrade { "upgrade" } else { "new" };
                let reason = if cand.item.is_batch {
                    format!(
                        "Accepted best batch candidate ({}) for {} episode(s) | {}",
                        action,
                        cand.new_episode_count.max(1),
                        build_match_diag(&cand.item, Some(&cand.found), cand.score)
                    )
                } else {
                    format!(
                        "Accepted best candidate ({}) for {} episode(s) | {}",
                        action,
                        cand.new_episode_count.max(1),
                        build_match_diag(&cand.item, Some(&cand.found), cand.score)
                    )
                };
                // Record for post-processing. Persist the canonical
                // id returned by the client (BT: matches info_hash;
                // SAB: nzo_id) so post-processing's match-by-hash
                // works for both.
                let ep_list: Vec<i32> = cand.found.resolved_eps.iter().copied().collect();
                let recorded = crate::models::grabbed_torrents::source_replay::record(
                    &state.db,
                    &canonical_id,
                    &cand.item.title,
                    cand.found.series.id,
                    &ep_list,
                    cand.item.is_batch,
                    cand.release_mapping.as_ref(),
                    None,
                    crate::models::grabbed_torrents::source_replay::SourceRef {
                        url: grab_url,
                        guid: &cand.item.guid,
                        indexer_id: match &cand.item.source {
                            RssSource::Indexer { id, .. } => Some(*id),
                            _ => None,
                        },
                        client_id: Some(dispatch_client_id),
                        required_replay: cand.found.resolution_mode == "reviewed_source_files",
                    },
                )
                .await;
                let saved = match recorded {
                    Ok(id) => id,
                    Err(error) => {
                        logger::error(
                            &state.db,
                            LogCategory::Grab,
                            "RSS download added, but its episode decision could not be saved",
                            &error.to_string(),
                        )
                        .await;
                        continue;
                    }
                };
                if let Some(prepared) = &prepared_bound {
                    if prepared.newly_added && saved.is_none() {
                        logger::error(
                            &state.db,
                            LogCategory::Grab,
                            "RSS source held: episode decision was not saved",
                            "New torrent remains paused",
                        )
                        .await;
                        continue;
                    }
                    if let Err(reason) = prepared.resume_after_record(client.as_ref()).await {
                        logger::error(
                            &state.db,
                            LogCategory::Grab,
                            "RSS source held after episode decision was saved",
                            &reason,
                        )
                        .await;
                        continue;
                    }
                }
                grabbed += 1;
                canonical_history.insert(&cand.found, cand.item.is_batch, &cand.item.title);
                let _ = rss::record_decision(
                    &state.db,
                    rss::DecisionRecord {
                        item_key: &cand.item_key,
                        title: &cand.item.title,
                        link: &cand.item.link,
                        series_id: Some(cand.found.series.id),
                        series_title: &cand.found.series.title,
                        group_name: &cand.item.group,
                        is_batch: cand.item.is_batch,
                        decision: "grabbed",
                        reason: &reason,
                        source: cand_src_str,
                        source_id: cand_src_id,
                    },
                )
                .await;
                let grab_id = saved.as_ref().map(|s| s.id);
                let replayed = saved.as_ref().is_some_and(|s| s.replayed);
                let ep_list = saved.map(|s| s.episodes).unwrap_or_default();

                if let Some(gid) = grab_id {
                    let _ = crate::models::grabbed_torrents::set_download_client(
                        &state.db,
                        gid,
                        Some(dispatch_client_id),
                    )
                    .await;
                    // Issue #118 — fire `Grabbed`. RSS path doesn't
                    // run a scoring pass (feed → match-by-title is
                    // direct), so `score = None`. Indexer attribution
                    // is the source's name: indexer-RSS rows carry an
                    // indexers-table id we resolve via the cache;
                    // direct user-feed rows surface their feed name
                    // verbatim; Nyaa-direct stays None.
                    let indexer = match &cand.item.source {
                        RssSource::Nyaa => None,
                        RssSource::UserFeed { name, .. } => Some(name.clone()),
                        RssSource::Indexer { id, .. } => {
                            crate::services::notifications::resolve_indexer_name(state, Some(*id))
                                .await
                        }
                    };
                    crate::services::notifications::emit_grabbed(
                        state,
                        cand.found.series.id,
                        ep_list.first().copied().unwrap_or(0),
                        &cand.item.title,
                        indexer,
                        None,
                        Some(client.sonarr_impl_name().to_string()),
                    )
                    .await;
                }
                // Reuse the pre-disk classification computed earlier
                // during the upgrade gate (stashed on the pending
                // candidate). Saves a second DB + potential HTTP round
                // trip per grabbed item.
                let classification = &cand.classification;
                for ep_num in ep_list.iter().filter(|_| !replayed) {
                    // RSS items don't carry size info in the feed — the
                    // grab history row starts at 0 and post-processing
                    // fills it in with the actual imported file size at
                    // import time. For batches, every per-episode row
                    // of the pack carries the same pack-total zero here
                    // until post-processing refines to per-file size.
                    //
                    // `is_batch` is threaded through from the RSS item
                    // so episode_grab_history.is_batch correctly flags
                    // rows that came from a pack. Older comments here
                    // asserted RSS feeds only surface single-episode
                    // releases — that's no longer true: RSS now handles
                    // batches (see the evaluate_candidate batch branch)
                    // and the flag feeds the Needs Review UI and the
                    // post-processing sibling-routing safety net.
                    let history = episode_tags::record_grab(
                        &state.db,
                        cand.found.series.id,
                        *ep_num,
                        classification,
                        &cand.item.title,
                        &cand.item.group,
                        0,
                        cand.item.is_batch,
                    )
                    .await;
                    // The next poll replaces rss_seen, including its decision.
                    // Keep the exact automatic owner and distinguish pre-existing
                    // client jobs from fresh adds, even in a multi-grab pass.
                    if trigger == "auto"
                        && !cand.item.is_batch
                        && ep_list.len() == 1
                        && prepared_bound.is_none()
                        && client.sonarr_impl_name() == "QBittorrent"
                        && let (Some(id), Ok(history_id)) = (grab_id, history)
                        && let Some(hash) =
                            crate::services::download_client::normalize_info_hash(&canonical_id)
                    {
                        let (action, reason) = if outcome == AddOutcome::AlreadyPresent {
                            (
                                "Already queued",
                                "RSS found this torrent in the download client.",
                            )
                        } else if cand.is_upgrade {
                            ("Upgrade queued", "RSS queued an upgrade.")
                        } else {
                            ("Queued", "RSS queued a missing episode.")
                        };
                        let mut event = library_activity::Event::new(
                            format!("rss-episode:{history_id}:{dispatch_client_id}:{hash}"),
                            action,
                            Some(cand.found.series.id),
                            &cand.found.series.title,
                            reason,
                        );
                        event.grab_id = Some(id);
                        event.provider_id = Some(cand.found.series.anilist_id);
                        event.detail = cand.item.title.clone();
                        library_activity::append(&state.db, event).await;
                    }
                }

                // Grab-time sibling detection for batch grabs — without
                // this, a Monogatari-batch that actually contains
                // Owarimonogatari files has its per-sibling grab_history
                // rows transiently attributed to the parent series until
                // post-processing's import-time safety net re-routes
                // them. Files end up in the right folder either way,
                // but the series page reads grab history for progress
                // display so the UI looked wrong in the meantime.
                //
                // Only runs on batch grabs with a positive provider_id
                // (AniList-sourced series). Jikan-fallback series with
                // synthetic negative ids can't walk AL relations to
                // discover siblings, so auto_expand isn't useful there.
                // The `tokio::spawn` is fire-and-forget with a 180s
                // metadata wait inside — the RSS sync cycle finishes
                // long before this completes.
                if cand.item.is_batch
                    && let Some(grab_id) = grab_id
                    && cand.found.series.anilist_id > 0
                {
                    let db_task = state.db.clone();
                    let client_arc = client.clone();
                    let info_hash_task = cand.item.info_hash.clone();
                    let provider_id = cand.found.series.anilist_id;
                    let parent_series_id = cand.found.series.id;
                    let ep_list_task = ep_list.clone();
                    let title_task = cand.item.title.clone();
                    let grab_ctx_task = crate::services::auto_expand::AutoExpandGrabContext {
                        classification: classification.clone(),
                        release_group: cand.item.group.clone(),
                        size_bytes: 0,
                    };
                    tokio::spawn(async move {
                        // Cache-only detail lookup: if metadata hasn't
                        // been cached yet (unusual for a series the
                        // user has added) we fall back to letting
                        // post-processing handle sibling routing at
                        // import time.
                        let detail = match crate::models::metadata_cache::get_by_provider_id(
                            &db_task,
                            provider_id,
                        )
                        .await
                        {
                            Ok(Some(row)) => row.detail,
                            _ => return,
                        };
                        let files = match crate::services::download_client::wait_for_files(
                            &*client_arc,
                            &info_hash_task,
                            std::time::Duration::from_secs(180),
                        )
                        .await
                        {
                            Ok(files) => files,
                            Err(_) => return,
                        };
                        let filenames: Vec<String> = files.into_iter().map(|f| f.name).collect();
                        crate::services::auto_expand::expand_from_files(
                            &db_task,
                            &filenames,
                            &detail,
                            parent_series_id,
                            &ep_list_task,
                            grab_id,
                            &title_task,
                            &grab_ctx_task,
                        )
                        .await;
                    });
                }
            }
            Err(err) => {
                skipped += 1;
                let reason = format!(
                    "{} | {}",
                    err,
                    build_match_diag(&cand.item, Some(&cand.found), cand.score)
                );
                let _ = rss::record_decision(
                    &state.db,
                    rss::DecisionRecord {
                        item_key: &cand.item_key,
                        title: &cand.item.title,
                        link: &cand.item.link,
                        series_id: Some(cand.found.series.id),
                        series_title: &cand.found.series.title,
                        group_name: &cand.item.group,
                        is_batch: cand.item.is_batch,
                        decision: "error",
                        reason: &reason,
                        source: cand_src_str,
                        source_id: cand_src_id,
                    },
                )
                .await;
            }
        }
    }

    let detail = format!(
        "Processed {} items • matched {} • grabbed {} • skipped {}",
        items_seen, matched, grabbed, skipped
    );
    logger::info(&state.db, LogCategory::Rss, "RSS sync finished", &detail).await;
    Ok(SyncSummary {
        items_seen,
        matched,
        grabbed,
        skipped,
        detail,
    })
}

/// Match a release title against every tracked series in the library
/// and return the best match's series id + resolved episode set, or
/// `None` if no series cleared the matcher's confidence threshold.
/// Used by the manual-search grab path (v1.3.0 plan item 6d) to
/// link grabs to existing library entries without re-implementing
/// the RSS matcher.
///
/// `is_batch` comes from the caller (the search UI already knows),
/// so we don't need to re-run `detect_batch` here. Returns the
/// resolved episode numbers so the grab recorder can populate
/// episode_grab_history correctly.
pub async fn match_library_title(
    db: &sqlx::SqlitePool,
    title: &str,
    is_batch: bool,
) -> Option<(series::Series, Vec<i32>)> {
    let all_series = series::get_all(db).await.ok()?;
    if all_series.is_empty() {
        return None;
    }
    let all_meta = load_series_meta(db, &all_series).await;
    // Synthetic RssItem for the matcher — `source` doesn't matter
    // here because this path is title-only matching for the
    // post-grab attribution helper, not a sync-time fetch.
    let pseudo = RssItem {
        published_at: None,
        seeders: None,
        title: title.to_string(),
        link: String::new(),
        guid: String::new(),
        torrent: String::new(),
        magnet: String::new(),
        info_hash: String::new(),
        group: extract_group(title),
        resolution: extract_resolution(title),
        is_batch,
        source: RssSource::Nyaa,
    };
    let found = best_series_match(&pseudo, &all_meta)?;
    let eps: Vec<i32> = found.resolved_eps.iter().copied().collect();
    Some((found.series, eps))
}

/// A release the history holds for a logical item: its revision and
/// group, so a later revision of the same item can be judged against
/// the one already queued or grabbed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HistoryRelease {
    pub revision: u32,
    pub group: String,
}

/// What the sweep already has, keyed by `logical_episode_key`: the
/// grabbed titles and the client's queue, one entry per release. The
/// revision lives on the entry rather than in the key, so a `v2` is
/// not swallowed as "already grabbed" by its `v1` (`contains`) while
/// the `v1` is still there to judge the `v2` against
/// (`lower_revision`, the queue check).
#[derive(Debug, Default)]
struct CanonicalHistory {
    items: HashMap<String, Vec<HistoryRelease>>,
}

impl CanonicalHistory {
    fn insert(&mut self, found: &MatchResult, is_batch: bool, title: &str) {
        let key = logical_episode_key(found, is_batch);
        if key.is_empty() {
            return;
        }
        self.items.entry(key).or_default().push(HistoryRelease {
            revision: media::parse_release_revision(title).version,
            group: extract_group(title),
        });
    }

    /// A title from the grab history or the client's queue, matched
    /// against the library the way the sweep matches a feed item.
    fn insert_title(&mut self, title: &str, all_meta: &[SeriesMeta]) {
        // Same synthetic-item pattern as `find_series_for_title` —
        // matcher inputs only, no real grab.
        let pseudo = RssItem {
            published_at: None,
            seeders: None,
            title: title.to_string(),
            link: String::new(),
            guid: String::new(),
            torrent: String::new(),
            magnet: String::new(),
            info_hash: String::new(),
            group: extract_group(title),
            resolution: extract_resolution(title),
            is_batch: detect_batch(title),
            source: RssSource::Nyaa,
        };
        if let Some(found) = best_series_match(&pseudo, all_meta) {
            self.insert(&found, pseudo.is_batch, title);
        }
    }

    /// True when this revision of the item was queued or grabbed.
    fn contains(&self, found: &MatchResult, is_batch: bool, revision: u32) -> bool {
        let key = logical_episode_key(found, is_batch);
        !key.is_empty()
            && self
                .items
                .get(&key)
                .is_some_and(|held| held.iter().any(|r| r.revision == revision))
    }

    /// The highest revision of the item below `revision` that was
    /// queued or grabbed, if any: what a `v2` would replace before the
    /// `v1` reaches the disk.
    fn lower_revision(
        &self,
        found: &MatchResult,
        is_batch: bool,
        revision: u32,
    ) -> Option<&HistoryRelease> {
        let key = logical_episode_key(found, is_batch);
        if key.is_empty() {
            return None;
        }
        self.items
            .get(&key)?
            .iter()
            .filter(|r| r.revision < revision)
            .max_by_key(|r| r.revision)
    }
}

/// Sonarr's queue check for a revision: what a release has to satisfy
/// to be grabbed while a lower revision of the same item is still
/// downloading, or grabbed and not yet on disk. The file gate
/// (`episode_is_upgradeable`) never sees that release, so the same two
/// rules it applies to a file apply here: the proper policy has to
/// allow revision upgrades, and the release has to come from the
/// queued one's group. `Err` carries the decision-log reason.
fn judge_queued_revision(
    policy: &source::UpgradePolicy,
    queued: &HistoryRelease,
    incoming_group: &str,
) -> Result<(), String> {
    let held = format!(
        "A v{} of this episode is already queued or grabbed",
        queued.revision
    );
    if policy.propers != source::ProperPolicy::PreferAndUpgrade {
        return Err(format!("{held}; revision upgrades are disabled"));
    }
    let queued_group = queued.group.trim();
    let incoming_group = incoming_group.trim();
    if queued_group.is_empty() || incoming_group.is_empty() {
        return Err(format!(
            "{held}; the release group is unknown, and a revision has to come from the group that made it"
        ));
    }
    if !queued_group.eq_ignore_ascii_case(incoming_group) {
        return Err(format!(
            "{held} from {queued_group}; a revision has to come from the same group"
        ));
    }
    Ok(())
}

enum BucketSource {
    LowerRanked,
    Held(String),
    Selected(Option<String>),
}

/// Verify only the highest-ranked remaining candidate for each logical episode.
/// Return decisions in feed order so ownership and history retain their order.
async fn select_bucket_sources(
    state: &AppState,
    cfg: &config::Config,
    pending: &[PendingCandidate],
    direct_feed_pins: &std::collections::HashMap<i64, Option<i64>>,
) -> Result<Vec<BucketSource>, String> {
    use crate::services::download_client::source_guard::{SourceCheckError, SourceChecks};
    let mut checks = SourceChecks::default();
    let mut buckets = std::collections::BTreeMap::<String, Vec<usize>>::new();
    for (i, candidate) in pending.iter().enumerate() {
        buckets
            .entry(logical_bucket_key(candidate))
            .or_default()
            .push(i);
    }
    let mut choices: Vec<_> = (0..pending.len())
        .map(|_| BucketSource::LowerRanked)
        .collect();
    for indices in buckets.values_mut() {
        indices.sort_by(|&a, &b| compare_requirement_candidates(&pending[b], &pending[a], cfg));
        for &i in indices.iter() {
            let candidate = &pending[i];
            let item = &candidate.item;
            let routed = resolve_dispatch_for_item(state, cfg, item, direct_feed_pins).await;
            let bound = candidate
                .release_mapping
                .as_ref()
                .is_some_and(|m| m.bound_source().is_some());
            if bound || routed.is_none_or(|(client, _)| client.protocol() != "torrent") {
                choices[i] = BucketSource::Selected(None);
                break;
            }
            let magnet = item.nyaa_dispatch_magnet();
            let url = magnet.as_deref().unwrap_or_else(|| item.grab_url());
            match checks
                .prepare(
                    &state.db,
                    source_dedup_key(&item.source),
                    url,
                    &candidate.exact_hash,
                    false,
                )
                .await
            {
                Ok((url, _)) => {
                    choices[i] = BucketSource::Selected(Some(url));
                    break;
                }
                Err(SourceCheckError::Unavailable(reason)) => return Err(reason),
                Err(error) => choices[i] = BucketSource::Held(error.to_string()),
            }
        }
    }
    Ok(choices)
}

fn compare_candidates(a: &PendingCandidate, b: &PendingCandidate) -> Ordering {
    // A `v2` and its `v1` share a bucket; at equal score the later
    // revision wins, so one feed window listing both grabs one.
    let revision = |c: &PendingCandidate| media::parse_release_revision(&c.item.title).version;
    a.score
        .cmp(&b.score)
        .then_with(|| revision(a).cmp(&revision(b)))
        .then_with(|| (!a.item.is_batch).cmp(&(!b.item.is_batch)))
        .then_with(|| resolution_rank(&a.item.resolution).cmp(&resolution_rank(&b.item.resolution)))
        .then_with(|| a.item.group.cmp(&b.item.group))
        .then_with(|| a.item.title.cmp(&b.item.title))
}

fn compare_requirement_candidates(
    a: &PendingCandidate,
    b: &PendingCandidate,
    cfg: &config::Config,
) -> Ordering {
    if cfg.media_requirements_enabled {
        let priority = |candidate: &PendingCandidate| {
            auto_search::requirements_resolution_priority(
                cfg,
                candidate.classification.resolution.as_str(),
            )
        };
        priority(b)
            .cmp(&priority(a))
            .then_with(|| compare_candidates(a, b))
    } else {
        compare_candidates(a, b)
    }
}

/// The within-sweep bucket: every release that delivers the same
/// logical item competes for one grab, a `v1` and its `v2` included
/// (`compare_candidates` prefers the higher revision at equal score).
/// The revision is deliberately not part of this key; it belongs to
/// the history (`CanonicalHistory`), where it keeps a later `v2` from
/// being swallowed as "already grabbed".
fn logical_bucket_key(cand: &PendingCandidate) -> String {
    logical_episode_key(&cand.found, cand.item.is_batch)
}

fn logical_key(entry: i64, family: &str, episodes: &HashSet<i32>, is_batch: bool) -> String {
    let episode_key = format_episode_set(episodes);
    if episode_key == "none" {
        return String::new();
    }
    format!(
        "{family}|entry:{entry}|{}|{episode_key}",
        if is_batch { "batch" } else { "single" }
    )
}

/// The logical item a release delivers: tracked entry, family, batch
/// or single, and the episode set. Source-local absolute offsets can
/// overlap across different entries in the same franchise family.
/// Empty when no episode resolved.
fn logical_episode_key(found: &MatchResult, is_batch: bool) -> String {
    logical_key(
        found.series.id,
        &found.family_key,
        if !found.canonical_abs_eps.is_empty() {
            &found.canonical_abs_eps
        } else {
            &found.resolved_eps
        },
        is_batch,
    )
}

/// The series' SeaDex picks for scoring one item: `hashes` feed the
/// SeaDex Custom Format spec, and `boost_enabled` (the second half of
/// `auto_search::seadex_gates`) adds the built-in SeaDex bonus when no
/// such CF owns that number.
struct SeaDexScoring<'a> {
    hashes: &'a HashSet<String>,
    boost_enabled: bool,
}

#[allow(clippy::too_many_arguments)]
async fn score_candidate(
    db: &sqlx::SqlitePool,
    cfg: &config::Config,
    item: &RssItem,
    found: &series::Series,
    parsed_eps: &HashSet<i32>,
    alias_score: f32,
    parse_mode: &str,
    cfs: &[crate::services::custom_formats::CompiledCustomFormat],
    seadex: SeaDexScoring<'_>,
) -> i32 {
    let preferred_source = Source::from_str(&cfg.preferred_source);
    let preferred_resolution = Resolution::from_str(if cfg.media_requirements_enabled {
        &cfg.target_resolution
    } else {
        &cfg.preferred_resolution
    });
    // Scoring uses the coarse Source rank, so collapse any BluRay sub-tier
    // (bluray_remux/bluray_bdmv) back to plain BluRay here. Upgrade-detection
    // and anywhere else that needs the sub-tier already went through
    // `parse_cutoff_source` at their own call sites.
    let (cutoff_source, _, _) = source::parse_cutoff_source(&cfg.cutoff_source);
    let cutoff_resolution = if cfg.media_requirements_enabled {
        preferred_resolution
    } else {
        Resolution::from_str(&cfg.cutoff_resolution)
    };
    let finished_mode = quality::FinishedSeriesMode::from_str(&cfg.finished_series_quality);

    let classification = source::classify_release(
        db,
        &item.title,
        Some(&item.resolution),
        Some(source::NyaaContext {
            info_hash: &item.info_hash,
            view_url: &item.link,
            is_batch: item.is_batch,
        }),
        Some(source::SeriesContext {
            status: &found.status,
            season_year: found.season_year,
            end_year: found.end_year,
        }),
    )
    .await;
    let mut score = source::score_classification(
        &classification,
        preferred_source,
        preferred_resolution,
        cutoff_source,
        cutoff_resolution,
    );

    score += quality::preferred_group_bonus(
        &item.group,
        &quality::parse_group_list(&cfg.preferred_groups),
    );
    score += (alias_score * 50.0) as i32;

    if !item.is_batch {
        score += 25;
    } else if is_finished_status(&found.status)
        || finished_mode != quality::FinishedSeriesMode::SameAsAiring
    {
        score += 5;
    } else {
        score -= 15;
    }

    if item.resolution == cfg.preferred_resolution {
        score += 20;
    }
    if parsed_eps.is_empty() {
        score -= 60;
    } else {
        score += 15;
    }

    match parse_mode {
        "season_episode" | "season_dash_episode" | "season_episode_range" => score += 25,
        "absolute" | "absolute_dash" => score += 15,
        "range" => score += 10,
        _ => score -= 10,
    }
    // Release revision: same bonus the Nyaa scorer gives a `v2` /
    // PROPER / REPACK, off under the `do_not_prefer` proper policy.
    if source::ProperPolicy::from_str(&cfg.proper_policy).prefers_revisions()
        && let Some((delta, _)) =
            crate::services::scoring::revision_bonus(media::parse_release_revision(&item.title))
    {
        score += delta;
    }

    // CF overlay — the auto-search and upgrade paths fold the user's
    // compiled Custom Formats into scoring at the equivalent layer; RSS
    // used to skip this and silently rank candidates by the heuristic
    // pieces above only. `total_cf_score_for_release` saturates the
    // sum across CFs so a 10k-magnitude TRaSH boost can't wrap to a
    // negative on overflow. RssItem doesn't carry size_bytes today, so
    // CFs with a Size spec (rare in TRaSH-anime) won't match — known
    // limitation, separable from this fix.
    score = score.saturating_add(crate::services::custom_formats::total_cf_score_for_release(
        cfs,
        &classification,
        &item.title,
        &item.group,
        0,
        &item.info_hash,
        seadex.hashes,
    ));
    // The searches' SeaDex bonus (`apply_cf_seadex_overlay`), so a
    // curated pick wins its episode's bucket here as it wins a search.
    if seadex.boost_enabled
        && !item.info_hash.is_empty()
        && seadex.hashes.contains(&item.info_hash.to_ascii_lowercase())
    {
        score = score.saturating_add(crate::services::seadex::SEADEX_SCORE_BOOST);
    }

    score.saturating_add(crate::services::language_preferences::audio_hint_bonus(
        cfg,
        &item.title,
    ))
}

fn resolution_rank(value: &str) -> i32 {
    match value.trim() {
        "2160" => 2160,
        "1080" => 1080,
        "720" => 720,
        "480" => 480,
        _ => 0,
    }
}

/// Decide whether an RSS candidate should be grabbed. `incoming` is
/// the pre-disk classification of the release (filename + group-map +
/// temporal + description-when-ambiguous) computed once by the caller
/// — passed in here for the upgrade gate and reused later by the
/// grab path for `episode_tags::record_grab`, so we only classify
/// each item once per cycle even when it reaches the grab stage.
///
/// Synchronous: no DB or HTTP inside this function. All the live
/// lookups happen in the caller before calling this. That also makes
/// the function unit-testable without a pool or mock client.
/// Everything the on-disk upgrade gate needs beyond the item's
/// classification: the user's policy, the compiled Custom Formats
/// (to score the file on disk), and the release's own revision, group
/// and CF total. No SeaDex hashes: both sides are scored without them
/// (`incoming_cf_score` included), as the upgrade sweep scores them.
pub(crate) struct UpgradeGate<'a> {
    /// The series' Upgrades switch. Off, RSS takes only missing
    /// episodes, as the daily upgrade sweep and the series search do.
    pub series_allows_upgrades: bool,
    pub policy: &'a source::UpgradePolicy,
    pub cfs: &'a [crate::services::custom_formats::CompiledCustomFormat],
    /// Unix seconds "now", for the file-age window.
    pub now_secs: i64,
    pub incoming_revision: media::ReleaseRevision,
    pub incoming_group: &'a str,
    pub incoming_cf_score: i32,
    pub requirements: Option<&'a crate::services::media_requirements::Policy>,
    pub observed: Option<&'a HashMap<i32, crate::services::media_requirements::Observed>>,
    pub incoming_title: &'a str,
}

fn evaluate_candidate(
    found: &series::Series,
    item: &RssItem,
    incoming: &ClassificationResult,
    disk_files: &[media::EpisodeFile],
    parsed_eps: &HashSet<i32>,
    gate: &UpgradeGate<'_>,
    quality_tags: &HashMap<i32, crate::models::episode_tags::EpisodeQualityTag>,
) -> CandidateDecision {
    if let Some(policy) = gate.requirements.filter(|policy| policy.enabled)
        && incoming.resolution != Resolution::Unknown
        && incoming.resolution.rank() < policy.minimum_resolution.rank()
    {
        return CandidateDecision {
            reject_reason: Some("Release is below the configured minimum resolution".to_string()),
            new_episode_count: 0,
            is_upgrade: false,
        };
    }
    let existing_ep_numbers: HashSet<i32> = disk_files.iter().flat_map(|f| f.episodes()).collect();

    if item.is_batch
        || (gate.requirements.is_some_and(|policy| policy.enabled) && parsed_eps.len() > 1)
    {
        if !parsed_eps.is_empty() {
            // Pack-level decision: accept only when every episode in
            // the pack's *covered* range is either missing from disk
            // or a genuine upgrade over what's on disk. This matches
            // the behavior we'd want Sonarr-style — per-episode upgrade
            // evaluation — without the complication of selective-file
            // download in RSS, because `do_file_op` in post-processing
            // imports *every* file from the torrent folder and
            // `fs::rename`/`fs::copy`/`fs::hard_link` silently overwrite
            // on conflict. Grabbing a pack where even one covered
            // episode would be a sidegrade or downgrade means that
            // episode gets clobbered at import time — possibly with a
            // worse-quality version from a different group. So the
            // conservative rule is "every covered episode in the pack
            // must be actionable" (missing or upgradeable).
            let new_count = parsed_eps
                .iter()
                .filter(|ep| !existing_ep_numbers.contains(ep))
                .count() as i32;
            let upgrade_count = parsed_eps
                .iter()
                .filter(|ep| {
                    existing_ep_numbers.contains(ep)
                        && episode_is_upgradeable(
                            ep,
                            parsed_eps,
                            disk_files,
                            incoming,
                            gate,
                            quality_tags,
                        )
                        .is_ok()
                })
                .count() as i32;
            let actionable = new_count + upgrade_count;
            let covered = parsed_eps.len() as i32;

            if actionable == 0 {
                return CandidateDecision {
                    reject_reason: Some(
                        "Batch episodes are already on disk at or above cutoff".to_string(),
                    ),
                    new_episode_count: 0,
                    is_upgrade: false,
                };
            }
            if actionable < covered {
                let not_actionable = covered - actionable;
                return CandidateDecision {
                    reject_reason: Some(format!(
                        "Batch would overwrite {} non-upgradeable episode(s) on disk (pack covers {} total, only {} are missing-or-upgradeable). Manual search bypasses this gate if you explicitly want to replace those episodes.",
                        not_actionable, covered, actionable
                    )),
                    new_episode_count: 0,
                    is_upgrade: false,
                };
            }
            return CandidateDecision {
                reject_reason: None,
                new_episode_count: actionable,
                is_upgrade: upgrade_count > 0 && new_count == 0,
            };
        }

        if is_finished_status(&found.status) {
            // Finished-series batch with no parsed range. The convenience
            // path is: user adds an old series, a BD batch shows up,
            // grab it. But we can only grab blindly when nothing is on
            // disk — otherwise `do_file_op` in post-processing would
            // silently overwrite existing episodes with whatever the
            // batch contains, with no per-episode upgrade check
            // possible (the pack's episode range is unknown). Safer to
            // reject and let the user grab intentionally via manual
            // search when they have existing episodes.
            if !existing_ep_numbers.is_empty() {
                return CandidateDecision {
                    reject_reason: Some(format!(
                        "Finished-series batch rejected: series has {} episode(s) on disk and the pack's episode range is unknown — can't verify whether the batch would overwrite them with worse quality. Manual search bypasses this gate if you explicitly want to replace those episodes.",
                        existing_ep_numbers.len()
                    )),
                    new_episode_count: 0,
                    is_upgrade: false,
                };
            }
            return CandidateDecision {
                reject_reason: None,
                new_episode_count: 0,
                is_upgrade: false,
            };
        }

        return CandidateDecision {
            reject_reason: Some("Batch release does not include monitored episodes".to_string()),
            new_episode_count: 0,
            is_upgrade: false,
        };
    }

    if parsed_eps.is_empty() {
        return CandidateDecision {
            reject_reason: Some("Resolved episode is not monitored".to_string()),
            new_episode_count: 0,
            is_upgrade: false,
        };
    }

    let new_count = parsed_eps
        .iter()
        .filter(|ep| !existing_ep_numbers.contains(ep))
        .count() as i32;
    let mut upgrade_count: i32 = 0;
    let mut first_rejection: Option<source::UpgradeRejection> = None;
    let mut on_disk: Vec<i32> = parsed_eps
        .iter()
        .copied()
        .filter(|ep| existing_ep_numbers.contains(ep))
        .collect();
    on_disk.sort_unstable();
    for ep in &on_disk {
        match episode_is_upgradeable(ep, parsed_eps, disk_files, incoming, gate, quality_tags) {
            Ok(_) => upgrade_count += 1,
            Err(rejection) => {
                first_rejection.get_or_insert(rejection);
            }
        }
    }
    let actionable = new_count + upgrade_count;

    if actionable == 0 {
        // The gate's own words for the lowest episode it refused (a
        // `v2` from another group, a file at the cutoff, a span the
        // release does not cover).
        let reason = match first_rejection {
            Some(rejection) => format!("Episode is already on disk: {rejection}"),
            None => "Episode is already on disk at or above cutoff".to_string(),
        };
        return CandidateDecision {
            reject_reason: Some(reason),
            new_episode_count: 0,
            is_upgrade: false,
        };
    }

    CandidateDecision {
        reject_reason: None,
        new_episode_count: actionable,
        is_upgrade: upgrade_count > 0 && new_count == 0,
    }
}

/// Decide whether the release would upgrade the file on disk for
/// `ep`. `Err` carries the gate's reason (`source::judge_upgrade`),
/// `Ok` the kind of upgrade.
///
/// The multi-episode span rule (issue #246) runs first: a file holding
/// several episodes is only replaced by a release that covers every
/// one of them. The existing side is rehydrated from the tag row
/// (structured columns, else its release title), its revision and
/// group from the same row's release title and group, its Custom
/// Format total from the compiled set against that release title,
/// and its age from the file's mtime. A file with no tag row has no
/// known group, so a revision can never replace it (Sonarr's
/// "existing release group is unknown"), while quality and score
/// upgrades still can.
///
/// Caller is responsible for running the incoming classification once
/// per item (it's expensive enough — group-map DB lookup + potentially
/// a description fetch — that re-doing it per covered episode in a
/// batch would be wasteful).
fn episode_is_upgradeable(
    ep: &i32,
    parsed_eps: &HashSet<i32>,
    disk_files: &[media::EpisodeFile],
    incoming: &ClassificationResult,
    gate: &UpgradeGate<'_>,
    quality_tags: &HashMap<i32, crate::models::episode_tags::EpisodeQualityTag>,
) -> Result<source::UpgradeKind, source::UpgradeRejection> {
    let Some(existing) = disk_files.iter().find(|f| f.holds(*ep)) else {
        // Not on disk: a new episode, not an upgrade. Callers never
        // ask about one, so any verdict here is unreachable in
        // practice; "unclassified" is the conservative one.
        return Err(source::UpgradeRejection::ExistingUnclassified);
    };
    if !gate.series_allows_upgrades {
        return Err(source::UpgradeRejection::SeriesUpgradesOff);
    }
    // A multi-episode file (issue #246) is only replaced by a release
    // that covers every episode it holds; the import would otherwise
    // retire the file and lose the rest (Sonarr's "same episodes" rule).
    if existing.is_multi_episode() && !existing.episodes().all(|e| parsed_eps.contains(&e)) {
        return Err(source::UpgradeRejection::SpanNotCovered);
    }
    let tag = quality_tags.get(ep);
    if tag.is_some_and(|t| t.manual_override) {
        return Err(source::UpgradeRejection::Pinned);
    }
    if let Some(requirements) = gate.requirements.filter(|policy| policy.enabled) {
        let existing_classification = auto_search::resolve_existing_classification(existing, tag);
        if incoming.is_bdmv && !existing_classification.is_bdmv {
            return Err(source::UpgradeRejection::BdmvCrossing);
        }
        if tag.is_some_and(|tag| tag.state == "grabbed") {
            return Err(source::UpgradeRejection::RequirementsNoImprovement);
        }
        if tag
            .map(|tag| tag.release_title.as_str())
            .filter(|title| !title.is_empty())
            .unwrap_or(&existing.filename)
            .trim()
            .eq_ignore_ascii_case(gate.incoming_title.trim())
        {
            return Err(source::UpgradeRejection::RequirementsNoImprovement);
        }
        let observed = gate
            .observed
            .and_then(|files| files.get(ep))
            .ok_or(source::UpgradeRejection::RequirementsUnverified)?;
        return requirements.judge_candidate(observed, incoming, gate.incoming_title);
    }
    let existing_classification = auto_search::resolve_existing_classification(existing, tag);
    // A file with no tag row has no release title: no group (so no
    // revision) and no score. The renamed library file is not a
    // release title and is not scored.
    let (release_title, release_group, scorable) = match tag {
        Some(t) if !t.release_title.is_empty() => {
            (t.release_title.as_str(), t.release_group.as_str(), true)
        }
        _ => (existing.filename.as_str(), "", false),
    };
    // Size 0 on both sides: RssItem carries no size, so a Size spec
    // matching only the file on disk would tilt the comparison.
    let existing_cf_score = scorable.then(|| {
        crate::services::custom_formats::total_cf_score_for_release(
            gate.cfs,
            &existing_classification,
            release_title,
            release_group,
            0,
            "",
            &HashSet::new(),
        )
    });
    let existing_file = source::ExistingFile {
        classification: &existing_classification,
        revision: media::parse_release_revision(release_title),
        release_group,
        cf_score: existing_cf_score,
        age_days: existing
            .modified_secs
            .map(|m| (gate.now_secs - m).max(0) / 86_400),
    };
    let candidate = source::UpgradeCandidate {
        classification: incoming,
        revision: gate.incoming_revision,
        release_group: gate.incoming_group,
        cf_score: gate.incoming_cf_score,
    };
    source::judge_upgrade(gate.policy, &existing_file, &candidate, true)
}

fn is_finished_status(status: &str) -> bool {
    matches!(status, "FINISHED" | "FINISHED_AIRING")
}

fn best_series_match(item: &RssItem, all_meta: &[SeriesMeta]) -> Option<MatchResult> {
    let parsed = parse_release(item);
    let item_tokens = auto_search::token_set(&parsed.normalized_title);
    let item_core_tokens = auto_search::token_set(&parsed.core_title);
    let padded_title = format!(" {} ", parsed.normalized_title);

    let mut best: Option<(f32, MatchResult)> = None;
    let title_numbers = auto_search::TitleNumberEvidence::new(&item.title);
    let release_parts = auto_search::part_cour_numbers(&item.title);

    let item_view = ItemView {
        normalized: &parsed.normalized_title,
        tokens: &item_tokens,
        core: &parsed.core_title,
        core_tokens: &item_core_tokens,
        collapsed: &parsed.collapsed_title,
        collapsed_core: &parsed.collapsed_core_title,
    };

    // Parse once per item, independent of how many releases are tracked.
    let heading = (!item.is_batch)
        .then(|| crate::services::release_numbering::source_identity_name(&item.title, true).ok())
        .flatten();
    let edited = crate::services::release_numbering::directors_cut(&item.title);
    for meta in all_meta {
        if meta.season_titles.conflicts_cut(edited)
            || heading
                .as_deref()
                .is_some_and(|s| meta.season_titles.conflicts_heading(s))
        {
            continue;
        }
        if meta.related_identity.as_ref().is_some_and(|related| {
            auto_search::sibling_match_rejects(&parsed.normalized_title, &item_tokens, related)
        }) {
            continue;
        }
        // A Part/Cour is its own release identity, never a TV season.
        // These checks precede alias scoring so a stripped core alias
        // cannot rescue a different season or part.
        if !release_parts.is_empty() && release_parts != meta.target_parts {
            continue;
        }
        if parsed
            .season_hint
            .is_some_and(|season| season != meta.season_num.unwrap_or(1))
        {
            continue;
        }
        let standalone = meta.series.format.eq_ignore_ascii_case("MOVIE")
            || (meta.series.episodes == Some(1)
                && matches!(meta.series.format.as_str(), "OVA" | "ONA" | "SPECIAL"));
        let filter_numbers = !item.is_batch && !standalone;
        // Filter the original owner before deriving core/collapsed aliases.
        // A removed numeric title must not survive through a looser view.
        let eligible = if filter_numbers {
            title_numbers.filter_aliases(&meta.original_aliases)
        } else {
            std::borrow::Cow::Borrowed(meta.original_aliases.as_slice())
        };
        // A provider name without the target's number cannot rescue a
        // canonical title whose number came only from the episode payload.
        if eligible.is_empty() {
            continue;
        }
        let filtered_views = matches!(eligible, std::borrow::Cow::Owned(_))
            .then(|| series_alias_views(&eligible, meta.season_num));
        let alias_set = match &filtered_views {
            Some(
                [
                    aliases,
                    core_aliases,
                    collapsed_aliases,
                    collapsed_core_aliases,
                ],
            ) => AliasSet {
                aliases,
                core_aliases,
                collapsed_aliases,
                collapsed_core_aliases,
            },
            None => AliasSet {
                aliases: &meta.aliases,
                core_aliases: &meta.core_aliases,
                collapsed_aliases: &meta.collapsed_aliases,
                collapsed_core_aliases: &meta.collapsed_core_aliases,
            },
        };
        let provider_aliases = if filter_numbers {
            title_numbers.filter_aliases(&meta.provider_aliases)
        } else {
            std::borrow::Cow::Borrowed(meta.provider_aliases.as_slice())
        };
        // Full provider aliases get exact token-boundary matching only.
        // Do not derive shorter cores or family aliases from them.
        let provider_exact = provider_aliases
            .iter()
            .any(|alias| padded_title.contains(&format!(" {alias} ")));
        let provider_score = if provider_exact {
            let strict_aliases: Vec<_> = eligible
                .iter()
                .chain(provider_aliases.iter())
                .cloned()
                .collect();
            if auto_search::names_more_than_the_series(&item.title, &strict_aliases) {
                0.0
            } else {
                1.0
            }
        } else {
            0.0
        };
        let alias_score = score_alias_overlap(&item_view, &alias_set).max(provider_score);
        if alias_score < 0.82 {
            continue;
        }

        let siblings = related_family(meta, all_meta);
        let omitted_part = !standalone && !meta.target_parts.is_empty() && release_parts.is_empty();
        let (resolved_eps, resolution_mode) = if omitted_part {
            // A plain parent episode cannot stand in for an omitted
            // Part/Cour. A saved absolute offset and a fully fitting
            // absolute slot supply the evidence that the qualifier lacks.
            let offset = meta.series.cumulative_prior_episodes;
            if offset <= 0 || parsed.season_hint.is_some() || parsed.absolute_eps.is_empty() {
                continue;
            }
            let mapped: HashSet<_> = parsed.absolute_eps.iter().map(|ep| ep - offset).collect();
            if !mapped
                .iter()
                .all(|ep| *ep > 0 && meta.series.episodes.is_some_and(|total| *ep <= total))
            {
                continue;
            }
            (mapped, "absolute_part_mapped")
        } else {
            resolve_episode_numbers(&parsed, meta, &siblings)
        };
        let canonical_abs_eps = canonical_absolute_numbers(meta, &siblings, &resolved_eps);
        let family_key = canonical_family_key(&siblings);

        let mut score = alias_score;
        if let Some(item_season) = parsed.season_hint {
            match meta.season_num {
                Some(season) if season == item_season => score += 0.55,
                Some(_) => score -= 0.45,
                None => score -= 0.10,
            }
        }
        if !parsed.season_relative_eps.is_empty() || !parsed.absolute_eps.is_empty() {
            if resolved_eps.is_empty() {
                score -= 0.45;
            } else {
                score += 0.22;
            }
        }
        if !canonical_abs_eps.is_empty() {
            score += 0.08;
        }

        if score < 0.88 {
            continue;
        }

        let result = MatchResult {
            series: meta.series.clone(),
            parsed: parsed.clone(),
            resolved_eps,
            canonical_abs_eps,
            family_key,
            alias_score,
            resolution_mode,
        };
        match &best {
            Some((best_score, _)) if *best_score >= score => {}
            _ => best = Some((score, result)),
        }
    }

    best.map(|(_, result)| result)
}

fn canonical_family_key(family: &[SeriesMeta]) -> String {
    let mut keys: Vec<String> = family
        .iter()
        .flat_map(|meta| meta.collapsed_core_aliases.iter().cloned())
        .filter(|value| !value.is_empty())
        .collect();
    keys.sort();
    keys.dedup();
    keys.into_iter()
        .next()
        .unwrap_or_else(|| "unknownfamily".to_string())
}

fn canonical_absolute_numbers(
    meta: &SeriesMeta,
    family: &[SeriesMeta],
    resolved_eps: &HashSet<i32>,
) -> HashSet<i32> {
    if resolved_eps.is_empty() {
        return HashSet::new();
    }
    let offset = if meta.target_parts.is_empty() {
        family_offset_for(meta, family)
    } else {
        meta.series.cumulative_prior_episodes.max(0)
    };
    resolved_eps.iter().map(|ep| ep + offset).collect()
}

fn family_offset_for(meta: &SeriesMeta, family: &[SeriesMeta]) -> i32 {
    let target_season = meta.season_num.unwrap_or(1);
    let mut offset = 0i32;
    for entry in family {
        let season = entry.season_num.unwrap_or(1);
        if season >= target_season {
            break;
        }
        offset += entry.series.episodes.unwrap_or(0).max(0);
    }
    offset
}

fn related_family<'a>(target: &'a SeriesMeta, all_meta: &'a [SeriesMeta]) -> Vec<SeriesMeta> {
    let mut related: Vec<SeriesMeta> = all_meta
        .iter()
        .filter(|meta| shares_core_alias(target, meta))
        .cloned()
        .collect();
    related.sort_by(compare_series_meta);
    related
}

fn shares_core_alias(a: &SeriesMeta, b: &SeriesMeta) -> bool {
    if a.series.id == b.series.id {
        return true;
    }
    for ac in &a.collapsed_core_aliases {
        for bc in &b.collapsed_core_aliases {
            if !ac.is_empty() && ac == bc {
                return true;
            }
        }
    }
    for ac in &a.core_aliases {
        for bc in &b.core_aliases {
            if ac == bc {
                return true;
            }
            let at = auto_search::token_set(ac);
            let bt = auto_search::token_set(bc);
            if auto_search::token_overlap_ratio(&at, &bt) >= 0.95
                && auto_search::token_overlap_ratio(&bt, &at) >= 0.95
            {
                return true;
            }
        }
    }
    false
}

fn compare_series_meta(a: &SeriesMeta, b: &SeriesMeta) -> Ordering {
    match (a.season_num, b.season_num) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(_), None) => Ordering::Greater,
        (None, Some(_)) => Ordering::Less,
        (None, None) => a.series.id.cmp(&b.series.id),
    }
}

/// Four parallel views of an RSS item title — normalized, core-only,
/// and a collapsed (alphanumeric-only) variant of each — grouped so
/// `score_alias_overlap` can take a single bundle instead of six
/// positional `&str`/`&HashSet` args. Four `&str`s that happen to be
/// next to each other in a signature is exactly the kind of thing the
/// compiler can't protect you from at the call site.
struct ItemView<'a> {
    normalized: &'a str,
    tokens: &'a HashSet<String>,
    core: &'a str,
    core_tokens: &'a HashSet<String>,
    collapsed: &'a str,
    collapsed_core: &'a str,
}

/// The four parallel alias lists on a `SeriesMeta`, bundled together
/// for the same reason as `ItemView`: four `&[String]` args in a row
/// is a positional-swap hazard.
struct AliasSet<'a> {
    aliases: &'a [String],
    core_aliases: &'a [String],
    collapsed_aliases: &'a [String],
    collapsed_core_aliases: &'a [String],
}

fn score_alias_overlap(item: &ItemView<'_>, meta: &AliasSet<'_>) -> f32 {
    let alias_max = meta
        .aliases
        .iter()
        .map(|alias| {
            let normalized_alias = auto_search::normalize_title(alias);
            let alias_tokens = auto_search::token_set(&normalized_alias);
            let mut score = 0.0f32;
            if !normalized_alias.is_empty()
                && (item.normalized.contains(&normalized_alias)
                    || normalized_alias.contains(item.normalized))
            {
                score = score.max(1.0);
            }
            let overlap_ab = auto_search::token_overlap_ratio(item.tokens, &alias_tokens);
            let overlap_ba = auto_search::token_overlap_ratio(&alias_tokens, item.tokens);
            score.max(overlap_ab.min(overlap_ba))
        })
        .fold(0.0f32, f32::max);

    let core_max = meta
        .core_aliases
        .iter()
        .map(|alias_core| {
            let core_tokens = auto_search::token_set(alias_core);
            let mut score = 0.0f32;
            if !alias_core.is_empty()
                && !item.core.is_empty()
                && (item.core.contains(alias_core) || alias_core.contains(item.core))
            {
                score = score.max(1.0);
            }
            let overlap_ab = auto_search::token_overlap_ratio(item.core_tokens, &core_tokens);
            let overlap_ba = auto_search::token_overlap_ratio(&core_tokens, item.core_tokens);
            score.max(overlap_ab.min(overlap_ba))
        })
        .fold(0.0f32, f32::max);

    let collapsed_max = meta
        .collapsed_aliases
        .iter()
        .chain(meta.collapsed_core_aliases.iter())
        .map(|alias| {
            if alias.is_empty() {
                return 0.0;
            }
            if item.collapsed == *alias
                || item.collapsed_core == *alias
                || item.collapsed.contains(alias)
                || alias.contains(item.collapsed_core)
            {
                1.0
            } else {
                0.0
            }
        })
        .fold(0.0f32, f32::max);

    alias_max.max(core_max).max(collapsed_max)
}

fn normalize_core_title(value: &str) -> String {
    RE_CORE_TITLE
        .replace_all(value, " ")
        .split_whitespace()
        .filter(|token| !matches!(*token, "season" | "part" | "cour"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn collapse_alias(value: &str) -> String {
    value.chars().filter(|ch| ch.is_alphanumeric()).collect()
}

fn parse_season_number(value: &str) -> Option<i32> {
    let season = auto_search::parse_release_season(value);
    (season > 0).then_some(season)
}

fn parse_release(item: &RssItem) -> ParsedRelease {
    let normalized_title = auto_search::normalize_title(&item.title);
    let core_title = normalize_core_title(&normalized_title);
    let collapsed_title = collapse_alias(&normalized_title);
    let collapsed_core_title = collapse_alias(&core_title);
    let lower = item.title.to_lowercase();

    let mut season_hint = parse_season_number(&item.title);
    let mut season_relative_eps = HashSet::new();
    let mut absolute_eps = HashSet::new();
    let mut parse_mode = "unknown";

    // Season+episode range patterns
    for re in RE_SEASON_EP_RANGE.iter() {
        if let Some(caps) = re.captures(&lower) {
            season_hint = caps
                .get(1)
                .and_then(|m| m.as_str().parse::<i32>().ok())
                .or(season_hint);
            let start = caps
                .get(2)
                .and_then(|m| m.as_str().parse::<i32>().ok())
                .unwrap_or(0);
            let end = caps
                .get(3)
                .and_then(|m| m.as_str().parse::<i32>().ok())
                .unwrap_or(0);
            if start > 0 && end >= start && end - start <= 200 {
                for ep in start..=end {
                    season_relative_eps.insert(ep);
                }
                parse_mode = "season_episode_range";
                return ParsedRelease {
                    normalized_title,
                    core_title,
                    collapsed_title,
                    collapsed_core_title,
                    season_hint,
                    season_relative_eps,
                    absolute_eps,
                    parse_mode,
                };
            }
        }
    }

    // Season+episode single patterns
    for re in RE_SEASON_EP_SINGLE.iter() {
        if let Some(caps) = re.captures(&lower) {
            season_hint = caps
                .get(1)
                .and_then(|m| m.as_str().parse::<i32>().ok())
                .or(season_hint);
            if let Some(ep) = caps.get(2).and_then(|m| m.as_str().parse::<i32>().ok()) {
                season_relative_eps.insert(ep);
                parse_mode = "season_episode";
                return ParsedRelease {
                    normalized_title,
                    core_title,
                    collapsed_title,
                    collapsed_core_title,
                    season_hint,
                    season_relative_eps,
                    absolute_eps,
                    parse_mode,
                };
            }
        }
    }

    // Season+dash+episode patterns
    for re in RE_SEASON_DASH.iter() {
        if let Some(caps) = re.captures(&lower) {
            season_hint = caps
                .get(1)
                .and_then(|m| m.as_str().parse::<i32>().ok())
                .or(season_hint);
            if let Some(ep) = caps.get(2).and_then(|m| m.as_str().parse::<i32>().ok()) {
                season_relative_eps.insert(ep);
                parse_mode = "season_dash_episode";
                return ParsedRelease {
                    normalized_title,
                    core_title,
                    collapsed_title,
                    collapsed_core_title,
                    season_hint,
                    season_relative_eps,
                    absolute_eps,
                    parse_mode,
                };
            }
        }
    }

    // Mask season markers out of the search window for the absolute-
    // episode and plain-range passes. See RE_SEASON_MARKER_MASK.
    let mut masked = lower.clone();
    for re in RE_SEASON_MARKER_MASK.iter() {
        masked = re.replace_all(&masked, " ").to_string();
    }

    // Plain range (no season prefix)
    if let Some(caps) = RE_RANGE.captures(&masked) {
        let start = caps
            .get(1)
            .and_then(|m| m.as_str().parse::<i32>().ok())
            .unwrap_or(0);
        let end = caps
            .get(2)
            .and_then(|m| m.as_str().parse::<i32>().ok())
            .unwrap_or(0);
        if start > 0 && end >= start && end - start <= 200 {
            for ep in start..=end {
                absolute_eps.insert(ep);
            }
            parse_mode = "range";
        }
    }

    // Absolute episode patterns (run against the season-masked title
    // so e.g. the "3" in "Season 3 (web ..." doesn't get picked up as
    // absolute episode 3 via the digit-before-paren pattern).
    if absolute_eps.is_empty() {
        for (mode, re) in RE_ABSOLUTE.iter() {
            for caps in re.captures_iter(&masked) {
                if let Some(value) = caps.get(1).and_then(|m| m.as_str().parse::<i32>().ok()) {
                    absolute_eps.insert(value);
                }
            }
            if !absolute_eps.is_empty() {
                parse_mode = mode;
                break;
            }
        }
    }

    ParsedRelease {
        normalized_title,
        core_title,
        collapsed_title,
        collapsed_core_title,
        season_hint,
        season_relative_eps,
        absolute_eps,
        parse_mode,
    }
}

fn resolve_episode_numbers(
    parsed: &ParsedRelease,
    meta: &SeriesMeta,
    family: &[SeriesMeta],
) -> (HashSet<i32>, &'static str) {
    if let Some(item_season) = parsed.season_hint {
        match meta.season_num {
            Some(season) if season != item_season => {
                return (HashSet::new(), "season_hint_miss");
            }
            None if item_season > 1 => {
                return (HashSet::new(), "season_hint_miss");
            }
            _ => {}
        }
    }

    if !parsed.season_relative_eps.is_empty() {
        if parsed.season_hint.is_some() {
            return (parsed.season_relative_eps.clone(), "explicit_season");
        }
        let direct_fit = meta
            .series
            .episodes
            .map(|eps| {
                parsed
                    .season_relative_eps
                    .iter()
                    .all(|n| *n >= 1 && *n <= eps)
            })
            .unwrap_or(true);
        if direct_fit {
            return (parsed.season_relative_eps.clone(), "season_relative");
        }
    }

    if !parsed.absolute_eps.is_empty() {
        if parsed.season_hint.is_some() {
            let direct_fit = meta
                .series
                .episodes
                .map(|eps| parsed.absolute_eps.iter().all(|n| *n >= 1 && *n <= eps))
                .unwrap_or(true);
            if direct_fit {
                return (parsed.absolute_eps.clone(), "season_hint_relative");
            }
            return (HashSet::new(), "season_hint_abs_miss");
        }

        if let Some(target_season) = meta.season_num {
            let mut offset = 0i32;
            for entry in family {
                let season = entry.season_num.unwrap_or(1);
                if season >= target_season {
                    break;
                }
                offset += entry.series.episodes.unwrap_or(0).max(0);
            }
            let mut mapped = HashSet::new();
            for number in &parsed.absolute_eps {
                let relative = *number - offset;
                if relative < 1 {
                    return (HashSet::new(), "absolute_miss");
                }
                if let Some(total) = meta.series.episodes
                    && relative > total
                {
                    return (HashSet::new(), "absolute_miss");
                }
                mapped.insert(relative);
            }
            if !mapped.is_empty() {
                return (mapped, "absolute_mapped");
            }
        } else if meta
            .series
            .episodes
            .map(|eps| parsed.absolute_eps.iter().all(|n| *n >= 1 && *n <= eps))
            .unwrap_or(true)
        {
            return (parsed.absolute_eps.clone(), "absolute_direct");
        }
    }

    (HashSet::new(), "unresolved")
}

fn ordinal_suffix(value: i32) -> String {
    let suffix = match value % 100 {
        11..=13 => "th",
        _ => match value % 10 {
            1 => "st",
            2 => "nd",
            3 => "rd",
            _ => "th",
        },
    };
    format!("{}{}", value, suffix)
}

fn format_episode_set(values: &HashSet<i32>) -> String {
    let mut items: Vec<i32> = values.iter().copied().collect();
    items.sort_unstable();
    if items.is_empty() {
        return "none".to_string();
    }
    items
        .into_iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

fn build_match_diag(item: &RssItem, found: Option<&MatchResult>, score: i32) -> String {
    let parsed = parse_release(item);
    let raw_numbers_str = format_episode_set(&parsed.absolute_eps);
    let season_numbers_str = format_episode_set(&parsed.season_relative_eps);
    let resolved_eps_str = found
        .map(|m| format_episode_set(&m.resolved_eps))
        .unwrap_or_else(|| "none".to_string());
    let canonical_abs_str = found
        .map(|m| format_episode_set(&m.canonical_abs_eps))
        .unwrap_or_else(|| "none".to_string());
    let series_label = found.map(|m| m.series.title.as_str()).unwrap_or("none");
    let explicit_season = parsed
        .season_hint
        .map(|v| v.to_string())
        .unwrap_or_else(|| "none".to_string());
    let resolution_mode = found.map(|m| m.resolution_mode).unwrap_or("none");
    let family_key = found.map(|m| m.family_key.as_str()).unwrap_or("none");
    format!(
        "series={} | family={} | group={} | batch={} | season={} | rel={} | abs={} | resolved={} | canonical_abs={} | score={} | parse={} | mode={} | core={}",
        series_label,
        family_key,
        if item.group.trim().is_empty() {
            "none"
        } else {
            item.group.trim()
        },
        item.is_batch,
        explicit_season,
        season_numbers_str,
        raw_numbers_str,
        resolved_eps_str,
        canonical_abs_str,
        score,
        parsed.parse_mode,
        resolution_mode,
        parsed.core_title
    )
}

fn group_matches_whitelist(group: &str, whitelist: &[String]) -> bool {
    whitelist
        .iter()
        .any(|wanted| wanted.eq_ignore_ascii_case(group.trim()))
}

fn group_matches_blacklist(group: &str, blacklist: &[String]) -> bool {
    blacklist
        .iter()
        .any(|blocked| blocked.eq_ignore_ascii_case(group.trim()))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod nyaa_gate_tests {
    use super::*;

    #[test]
    fn nyaa_feed_needs_the_card_on_and_its_rss_toggle_on() {
        let mut cfg = config::Config {
            rss_enabled: true,
            disable_nyaa_rss: false,
            nyaa_enabled: true,
            ..Default::default()
        };
        assert!(nyaa_rss_enabled(&cfg));
        cfg.nyaa_enabled = false;
        assert!(!nyaa_rss_enabled(&cfg), "the card's master switch wins");
        cfg.nyaa_enabled = true;
        cfg.disable_nyaa_rss = true;
        assert!(
            !nyaa_rss_enabled(&cfg),
            "the older opt-out is still honored"
        );
        cfg.disable_nyaa_rss = false;
        cfg.rss_enabled = false;
        assert!(!nyaa_rss_enabled(&cfg));
    }
}
