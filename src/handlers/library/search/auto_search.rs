//! Auto-search pipeline + auto-expand sibling-pack detection.
//!
//! These two flows are intertwined: `auto_expand_library_from_pack`
//! (called when a batch grab succeeds) routes per-file downloads to
//! sibling series, and on the way it kicks off a follow-up
//! `run_auto_search_targets_with_upgrades` for any sibling whose
//! cumulative-prior-episodes offset just got hydrated. The reverse
//! direction also exists: the auto-search inner loop calls
//! `auto_expand_library_from_pack` in a `tokio::spawn` after a
//! batch grab lands. Splitting them across two files would require
//! crossing the module boundary on every call edge, so they live
//! together.
//!
//! This module also owns the public auto-search HTTP handlers
//! (`auto_search_series`, `auto_search_episode`) and the per-handler
//! progress-event helpers (`display_title_for_progress`,
//! `emit_auto_search_terminal`).

use axum::{
    extract::{Path, Query, State},
    response::Json,
};
use serde::Deserialize;
use sqlx::SqlitePool;
use std::collections::{HashSet, VecDeque};

use crate::AppState;
use crate::models::log::LogCategory;
use crate::models::{config, episode_tags, monitoring, series};
use crate::services::{anilist, auto_search, logger, media, progress, shutdown};

use super::super::reconcile::{maybe_hydrate_cumulative_offset, resolve_series_context_by};

/// Issue #102 — gate the per-target loop in
/// `run_auto_search_targets_with_upgrades` (and the parallel
/// per-series loop in `services::upgrade::run_once`) on whether the
/// caller's `series_id` still refers to a row in the `series` table.
/// Returns `true` when the loop should continue; `false` when the
/// caller should break and terminate the cascade.
///
/// `None` means the caller didn't bind the search to a tracked
/// series (typical for the search-before-add flow), so there's
/// nothing to cancel — return `true` and let the loop run.
pub(crate) async fn series_still_in_library(db: &SqlitePool, series_id: Option<i64>) -> bool {
    let Some(sid) = series_id else {
        return true;
    };
    series::get_by_id(db, sid).await.ok().flatten().is_some()
}

pub(super) fn unverified_release_titles(titles: &[String]) -> String {
    let count = titles.len();
    let noun = if count == 1 { "title" } else { "titles" };
    let sample = titles
        .iter()
        .take(2)
        .map(|title| format!("\"{title}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "Could not verify the release identity from {count} candidate {noun}. Review {sample} in Interactive Search."
    )
}

pub(super) fn batch_episode_numbers(title: &str, detail: &anilist::AnimeDetail) -> Vec<i32> {
    let mut ep_nums: Vec<i32> = auto_search::parse_release_numbers(title)
        .into_iter()
        .collect();
    if ep_nums.is_empty()
        && let Some(total) = detail.episodes
        && total > 0
        && total <= 1000
    {
        ep_nums = (1..=total).collect();
    }
    ep_nums.sort_unstable();
    ep_nums
}

// AutoExpandGrabContext + the core expansion logic live in
// `services::auto_expand` so `services::post_processing` can call the
// same routine as a fallback when the grab-time metadata wait here
// timed out. Re-export locally so call sites in this file stay terse.
use crate::services::auto_expand::{AutoExpandGrabContext, expand_from_files};

/// Grab-time outer orchestrator: wait for qBit metadata, then delegate
/// to [`services::auto_expand::expand_from_files`]. Failure here
/// (timeout, qBit error) is no longer load-bearing — post-processing
/// retries the same expansion at import time via
/// [`services::auto_expand::expand_from_files`], so a slow tracker that
/// can't deliver metadata in 3 minutes will still get sibling detection
/// once the torrent completes.
///
/// 180s ceiling (vs the 10s used by the interactive selective-narrowing
/// path) because this runs inside a `tokio::spawn` — blocking a few
/// minutes in the background is fine, the HTTP handler already
/// returned. A slow-DHT magnet or a public tracker under load can take
/// that long to fetch metadata.
#[allow(clippy::too_many_arguments)]
pub(super) async fn auto_expand_library_from_pack(
    db: &SqlitePool,
    client: std::sync::Arc<dyn crate::services::download_client::DownloadClient>,
    info_hash: &str,
    parent_detail: &anilist::AnimeDetail,
    parent_series_id: i64,
    parent_episode_numbers: &[i32],
    grab_id: i64,
    torrent_title: &str,
    grab_ctx: &AutoExpandGrabContext,
) -> usize {
    if parent_detail.id <= 0 || info_hash.is_empty() {
        return 0;
    }

    let files = match crate::services::download_client::wait_for_files(
        &*client,
        info_hash,
        std::time::Duration::from_secs(180),
    )
    .await
    {
        Ok(files) => files,
        Err(e) => {
            logger::info(
                db,
                LogCategory::Library,
                &format!(
                    "auto-expand: grab-time metadata wait failed for '{}', post-processing will retry at import time",
                    torrent_title
                ),
                &e,
            )
            .await;
            return 0;
        }
    };
    let filenames = crate::services::grab_commit::wanted_filenames(&files);

    expand_from_files(
        db,
        &filenames,
        parent_detail,
        parent_series_id,
        parent_episode_numbers,
        grab_id,
        torrent_title,
        grab_ctx,
    )
    .await
}

pub async fn run_auto_search_targets(
    state: &AppState,
    request_id: i64,
    targets: Vec<auto_search::SearchTarget>,
    allow_batch: bool,
    series_id: Option<i64>,
) -> Result<auto_search::AutoSearchReport, (axum::http::StatusCode, String)> {
    run_auto_search_targets_with_upgrades(
        state,
        request_id,
        false,
        targets,
        allow_batch,
        series_id,
        UpgradeContext::default(),
    )
    .await
}

fn can_retry_one_episode(result: &crate::services::nyaa::SearchResult, episode: i32) -> bool {
    !crate::services::upgrade::release_covers_multiple(result)
        && result.replay_episodes.is_none()
        && match &result.release_mapping {
            Some(mapping) => mapping.episodes() == [episode],
            None => !result.is_batch,
        }
}

async fn recheck_add_search(
    db: &SqlitePool,
    (id, provider_id): (i64, i64),
    episode: i32,
    media_root: &str,
) -> Result<(), &'static str> {
    let aired = crate::services::recent_episodes::monitored_aired_episodes(db, id, provider_id)
        .await
        .map_err(|_| "Episode eligibility could not be checked")?;
    if !aired.contains(&episode) {
        return Err("Episode identity, airing, or monitoring changed");
    }
    let release = series::get_by_id(db, id)
        .await
        .ok()
        .flatten()
        .filter(|release| release.anilist_id == provider_id)
        .ok_or("Release identity changed")?;
    let live_config = config::get_config(db)
        .await
        .map_err(|_| "Settings could not be checked")?
        .unwrap_or_default();
    if !live_config.auto_grab_on_add || live_config.media_root != media_root {
        return Err("Automatic search or library settings changed");
    }
    let slots = media::library_slots(live_config.media_root, vec![(&release).into()]).await;
    match slots.get(&release.folder_name) {
        Some(have) if !have.contains(&episode) => Ok(()),
        Some(_) => Err("Episode is already on disk"),
        None => Err("Release folder could not be checked"),
    }
}

pub(crate) async fn run_failed_download_search(
    state: &AppState,
    sid: i64,
    target: auto_search::SearchTarget,
    retry: crate::services::redownload::Retry,
) -> Result<auto_search::AutoSearchReport, (axum::http::StatusCode, String)> {
    run_auto_search_targets_with_upgrades(
        state,
        sid,
        false,
        vec![target],
        false,
        Some(sid),
        UpgradeContext {
            automatic_retry: true,
            duplicate: match retry {
                crate::services::redownload::Retry::Failure => None,
                crate::services::redownload::Retry::Duplicate(copy) => Some(copy),
            },
            ..Default::default()
        },
    )
    .await
}

/// Recent-episode recovery requests one missing slot. A proven file from a
/// pack can fill it without changing an existing client job.
pub(crate) async fn run_recent_missing_target(
    state: &AppState,
    target: crate::services::recent_episodes::Target,
    check_finished_pack: bool,
    repeat_check: bool,
    recovery_responses: Option<std::sync::Arc<auto_search::ProviderResponses>>,
    pack_timeouts: &mut PackTimeouts,
) -> Result<auto_search::AutoSearchReport, String> {
    let sid = target.series_id;
    let ep = target.episode;
    let demand = match crate::services::recent_episodes::Demand::capture(state, target).await {
        Ok(demand) => demand,
        Err(reason) => {
            return Ok(auto_search::AutoSearchReport {
                grabbed: Vec::new(),
                skipped: vec![reason],
                notes: Vec::new(),
                quality_profile: String::new(),
                cancelled: false,
            });
        }
    };
    let cached = crate::models::metadata_cache::get_by_series_id(&state.db, sid)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("Release metadata is unavailable")?;
    let search_target = auto_search::SearchTarget::for_episode(&cached.detail, ep);
    if ep != 1 && matches!(search_target, auto_search::SearchTarget::Single) {
        return Ok(auto_search::AutoSearchReport {
            grabbed: Vec::new(),
            skipped: vec![
                "Standalone media has one file slot; episode metadata needs review".into(),
            ],
            notes: Vec::new(),
            quality_profile: String::new(),
            cancelled: false,
        });
    }
    run_auto_search_targets_with_upgrades(
        state,
        sid,
        false,
        vec![search_target],
        false,
        Some(sid),
        UpgradeContext {
            recent_demand: Some(demand),
            recovery_responses,
            pack_timeouts: Some(pack_timeouts),
            check_finished_pack,
            repeat_check,
            ..Default::default()
        },
    )
    .await
    .map_err(|(_, reason)| reason)
}

/// What the upgrade half of a search needs to judge a found release
/// against the file on disk, built by the handler that scanned the
/// series folder; empty for a search with no upgrade targets.
#[derive(Default)]
pub(crate) struct UpgradeContext<'a> {
    pub recent_demand: Option<crate::services::recent_episodes::Demand>,
    check_finished_pack: bool,
    recovery_responses: Option<std::sync::Arc<auto_search::ProviderResponses>>,
    pack_timeouts: Option<&'a mut PackTimeouts>,
    // A previous check can exhaust its sources before creating a grab.
    repeat_check: bool,
    added_release: Option<(i64, i64)>,
    pub automatic_retry: bool,
    duplicate: Option<Box<crate::services::redownload::CopyRetry>>,
    /// The existing classification per upgrade-target episode.
    pub classifications:
        std::collections::HashMap<i32, crate::services::source::ClassificationResult>,
    pub quality_tags: std::collections::HashMap<i32, episode_tags::EpisodeQualityTag>,
    pub disk_files: Vec<media::EpisodeFile>,
    pub observed: crate::services::post_processing::content_guard::SearchObservations,
    pub requirements_loaded: bool,
}

/// Optional `?progress_id=<opaque>` query string the frontend appends to
/// auto-search trigger calls. The handler binds it to a fresh job in the
/// progress registry and the worker task emits stage events into it for
/// the sticky toast on the page.
#[derive(Deserialize, Default)]
pub struct AutoSearchQuery {
    pub progress_id: Option<String>,
    /// Build the upgrade targets from every episode on disk rather
    /// than the monitored ones. The Wanted page's cutoff tab lists
    /// files the daily sweep would upgrade regardless of monitoring,
    /// so its Search has to reach them under the default `future`
    /// mode, where an on-disk episode is never monitored.
    #[serde(default)]
    pub include_disk_upgrades: bool,
    /// `?by=anilist`: the path id is an AniList id (the page of a series
    /// not in the library), never an internal one. See
    /// `SeriesIdKind`; without it the id is read as an internal id
    /// first, and an untracked series' search ran for whichever library
    /// series had that internal id.
    #[serde(default)]
    pub by: Option<String>,
}

impl AutoSearchQuery {
    fn by_anilist(&self) -> bool {
        self.by.as_deref() == Some("anilist")
    }
}

/// Pick a user-facing title for progress toasts. Prefers the English
/// title, falling back to romaji — the same fallback the logger
/// already uses elsewhere in this handler.
pub(super) fn display_title_for_progress(detail: &anilist::AnimeDetail) -> &str {
    if !detail.title_english.is_empty() {
        &detail.title_english
    } else {
        &detail.title_romaji
    }
}

/// Emit a terminal progress event summarizing the outcome of an
/// auto-search task. Called from inside the spawned task so the
/// `progress::EMITTER` task-local is in scope.
/// Issue #219 — the report's advisory notes go above the per-target
/// lines on the terminal toast, which is the one event that stays on
/// screen after the search ends.
fn with_notes(report: &auto_search::AutoSearchReport, lines: Vec<String>) -> String {
    report
        .notes
        .iter()
        .cloned()
        .chain(lines)
        .collect::<Vec<_>>()
        .join("\n")
}

async fn record_search_activity(
    db: &SqlitePool,
    id: Option<i64>,
    episode: Option<i32>,
    search: auto_search::evidence::Evidence,
    result: &Result<auto_search::AutoSearchReport, (axum::http::StatusCode, String)>,
) {
    let Some(id) = id else { return };
    let (action, reason, detail) = match result {
        Ok(r) => (
            "Search completed",
            if r.cancelled && shutdown::stopping() {
                format!(
                    "Search stopped for shutdown. {} releases already queued.",
                    r.grabbed.len()
                )
            } else if r.cancelled {
                "Search stopped because the library entry changed.".to_string()
            } else {
                format!(
                    "{} releases queued; {} targets held or skipped. A queued release is not an imported file.",
                    r.grabbed.len(),
                    r.skipped.len()
                )
            },
            serde_json::json!(r),
        ),
        Err((_, e)) => ("Search failed", e.clone(), serde_json::json!({})),
    };
    let key = format!(
        "search:{id}:{}",
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
    );
    let mut event = crate::models::library_activity::Event::new(key, action, Some(id), "", &reason);
    let mut detail = detail;
    detail["search"] = serde_json::json!(search);
    if let Some(ep) = episode {
        detail["episode"] = ep.into();
    }
    event.detail = detail.to_string();
    crate::models::library_activity::append(db, event).await;
}

async fn emit_auto_search_terminal(
    result: &Result<auto_search::AutoSearchReport, (axum::http::StatusCode, String)>,
) {
    match result {
        Ok(report) => {
            // PR #104 review: the cascade-stop path (issue #102 fix)
            // emits its own terminal "Auto-search cancelled" toast
            // before returning the partial report. Without this
            // short-circuit, the wrapper would emit ANOTHER terminal
            // event (`Nothing to search` / `Grabbed N`) that
            // immediately overwrites the cancel message in the UI.
            if report.cancelled {
                return;
            }
            let grabbed = report.grabbed.len();
            if grabbed > 0 {
                // Show titles for ≤3 grabs, otherwise just the count —
                // a 50-episode batch shouldn't paste a 50-line toast.
                let body = if grabbed <= 3 {
                    Some(
                        report
                            .grabbed
                            .iter()
                            .map(|h| format!("{}: {}", h.target_label, h.release_title))
                            .collect::<Vec<_>>()
                            .join("\n"),
                    )
                } else {
                    Some(format!("{} releases queued for download", grabbed))
                };
                progress::emit(
                    "done",
                    "success",
                    format!(
                        "Grabbed {} release{}",
                        grabbed,
                        if grabbed == 1 { "" } else { "s" }
                    ),
                    body,
                    true,
                )
                .await;
            } else if !report.skipped.is_empty() {
                progress::emit(
                    "done",
                    "warn",
                    "No releases grabbed",
                    Some(with_notes(report, report.skipped.clone())),
                    true,
                )
                .await;
            } else {
                progress::emit(
                    "done",
                    "warn",
                    "Nothing to search",
                    Some(with_notes(
                        report,
                        vec!["No targets matched the requested scope".to_string()],
                    )),
                    true,
                )
                .await;
            }
        }
        Err((_, msg)) => {
            progress::emit(
                "error",
                "error",
                "Auto search failed",
                Some(msg.clone()),
                true,
            )
            .await;
        }
    }
}

const SOURCE_ALREADY_PRESENT: &str =
    "source already exists in the client; its ownership and selection were preserved";

/// At most two metadata timeouts per release in a pass, even if different
/// indexers list the same pack or many episodes are due. Never persisted.
#[derive(Default)]
pub(crate) struct PackTimeouts {
    hashes: Vec<String>,
}

impl PackTimeouts {
    fn contains(&self, hash: &str) -> bool {
        self.hashes.iter().any(|h| h.eq_ignore_ascii_case(hash))
    }

    fn exhausted(&self) -> bool {
        self.hashes.len() >= 2
    }
}

#[derive(Default)]
struct EpisodeChoices {
    backfill_episodes: Vec<i32>,
    packs: VecDeque<crate::services::nyaa::SearchResult>,
    deferred_single: Option<Box<auto_search::verified_source::Selection>>,
    mirrors: Vec<crate::services::nyaa::SearchResult>,
    ranked: Option<auto_search::verified_source::RankedSources>,
    fuzzy_titles: Vec<String>,
    batch_lookups: auto_search::BatchLookups,
    occupied: Vec<String>,
    fallback_hold: Option<String>,
    pack_numbering_held: bool,
}

impl EpisodeChoices {
    // Keep diagnostics across both pack searches. Raw listings and detailed
    // provider errors stay in the log, even when dozens of candidates fail.
    fn note_pack_holds(&mut self, diagnostics: &[String]) {
        self.pack_numbering_held |= diagnostics
            .iter()
            .any(|reason| auto_search::unsupported_pack_range(reason));
    }

    /// Prefer the remaining verified packs. Keep one retry of the first pack
    /// behind them in case every alternative is already in the client.
    fn after_pack_timeout(
        &mut self,
        pack: crate::services::nyaa::SearchResult,
        timed_out: &mut PackTimeouts,
    ) -> &'static str {
        timed_out.hashes.push(pack.info_hash.clone());
        if timed_out.exhausted() {
            self.packs.clear();
            return "checking individual episodes";
        }
        self.packs.retain(|p| !timed_out.contains(&p.info_hash));
        let alternate = !self.packs.is_empty();
        self.packs.push_back(pack);
        if alternate {
            "trying the next verified pack"
        } else {
            "retrying the verified pack"
        }
    }
}

/// `by_anilist` says `request_id` is an AniList id (`?by=anilist`, see
/// [`AutoSearchQuery::by`]); otherwise it is read internal-first.
async fn run_auto_search_targets_with_upgrades(
    state: &AppState,
    request_id: i64,
    by_anilist: bool,
    targets: Vec<auto_search::SearchTarget>,
    allow_batch: bool,
    series_id: Option<i64>,
    mut upgrades: UpgradeContext<'_>,
) -> Result<auto_search::AutoSearchReport, (axum::http::StatusCode, String)> {
    // Up-front configuration check — fail fast if NO client is
    // configured at all. The per-release dispatch below resolves the
    // *correct* client (torrent vs usenet) based on
    // `result.indexer_id` so an NZB grab from a SAB-pinned indexer
    // dispatches to SAB, not to qBit. A function-scope binding to
    // `default_download_client()` here would hard-route every grab
    // through the torrent default and silently mis-route NZBs into
    // qBit's `add_torrent` (which reports success on the URL fetch
    // but never produces an infohash → grab row lands with `hash=""`
    // → reconcile loop marks it removed after 30s).
    if state.download_clients.read().await.clients.is_empty() {
        return Err((
            axum::http::StatusCode::BAD_REQUEST,
            "Download client not configured".to_string(),
        ));
    }

    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .unwrap_or_default();
    let (tracked, _, detail) = resolve_series_context_by(&state.db, request_id, by_anilist)
        .await
        .map_err(|e| (axum::http::StatusCode::BAD_GATEWAY, e))?;
    let cfg = if let Some(release) = &tracked {
        crate::services::language_preferences::effective_config(&state.db, &cfg, release.id)
            .await
            .map_err(|error| (axum::http::StatusCode::SERVICE_UNAVAILABLE, error))?
    } else {
        cfg
    };
    let upgrade_policy = crate::services::source::UpgradePolicy::from_config(&cfg);
    let requirements = crate::services::media_requirements::Policy::from_config(&cfg);
    // Every automatic entry point, including the per-episode button, reads
    // the same actual files. An empty caller context must not bypass targets.
    if requirements.enabled
        && upgrades.recent_demand.is_none()
        && let Some(tracked) = &tracked
    {
        if !upgrades.requirements_loaded {
            upgrades.disk_files = media::scan_series_folder(&cfg.media_root, tracked).await;
            upgrades.quality_tags = episode_tags::get_for_series(&state.db, tracked.id)
                .await
                .unwrap_or_default();
            upgrades.observed =
                crate::services::post_processing::content_guard::observe_for_search(
                    &state.db,
                    &cfg,
                    &tracked.folder_name,
                    &upgrades.disk_files,
                    &targets
                        .iter()
                        .filter_map(|t| match t {
                            auto_search::SearchTarget::Episode(ep) => Some(*ep),
                            auto_search::SearchTarget::Single => None,
                        })
                        .collect::<Vec<_>>(),
                )
                .await;
        }
        upgrades.classifications = upgrades
            .disk_files
            .iter()
            .flat_map(|file| {
                file.episodes().map(|ep| {
                    (
                        ep,
                        auto_search::resolve_existing_classification(
                            file,
                            upgrades.quality_tags.get(&ep),
                        ),
                    )
                })
            })
            .collect();
    }

    let title = if !detail.title_english.is_empty() {
        &detail.title_english
    } else {
        &detail.title_romaji
    };
    logger::info(
        &state.db,
        LogCategory::AutoSearch,
        &format!("Auto search started for {}", title),
        &format!("{} target(s), allow_batch={}", targets.len(), allow_batch),
    )
    .await;
    // Issue #219 — every Nyaa query for an adult title comes back
    // empty, and Phase 1.5's loosened aliases were what let an
    // unrelated release through. Say why in the log, and carry the
    // note on the terminal progress event: the sticky progress toast
    // shows one event at a time, so a mid-search warning would be
    // overwritten by the next "Searching" line before anyone saw it.
    let mut notes: Vec<String> = Vec::new();
    if detail.is_adult {
        let indexer_count = state.indexers.read().await.len();
        let no_indexer = crate::handlers::library::adult_needs_indexer(true, indexer_count);
        logger::warn(
            &state.db,
            LogCategory::AutoSearch,
            &format!("{} is marked adult", title),
            if no_indexer {
                "No indexer is configured, and Nyaa keeps adult releases on sukebei, which Ryokan does not search, so this search finds nothing."
            } else {
                "Nyaa keeps adult releases on sukebei, which Ryokan does not search. The configured indexers are asked for the adult category as well as anime."
            },
        )
        .await;
        if no_indexer {
            notes.push(
                "This title is marked adult and no indexer is configured. Nyaa keeps adult releases on sukebei, which Ryokan does not search."
                    .to_string(),
            );
        }
    }
    // The built-in Nyaa card is switched off and nothing else is
    // configured: say so, the same way, rather than reporting an
    // empty pool as if the release did not exist.
    if !cfg.nyaa_enabled {
        let indexer_count = state.indexers.read().await.len();
        if crate::handlers::library::search_has_no_source(cfg.nyaa_enabled, indexer_count) {
            logger::warn(
                &state.db,
                LogCategory::AutoSearch,
                &format!("No search source for {}", title),
                "Nyaa search is turned off on the Indexers tab and no indexer is configured, so this search finds nothing.",
            )
            .await;
            notes.push(
                "Nyaa search is turned off and no indexer is configured, so this search finds nothing."
                    .to_string(),
            );
        }
    }
    progress::emit(
        "search",
        "info",
        format!("Searching {}", title),
        Some(format!(
            "{} target{}",
            targets.len(),
            if targets.len() == 1 { "" } else { "s" }
        )),
        false,
    )
    .await;

    let pt_indexer_ids: std::collections::HashSet<i64> = state
        .indexers
        .read()
        .await
        .iter()
        .filter(|indexer| indexer.is_private_tracker())
        .map(|indexer| indexer.id())
        .collect();

    let mut grabbed = Vec::new();
    let mut skipped = Vec::new();
    let total_targets = targets.len();
    let retry_series =
        series_id.filter(|_| upgrades.recent_demand.is_some() || upgrades.automatic_retry);
    // The episode button uses automatic selection too. An exact NZBGet
    // COPY is ineligible regardless of which automatic search came first.
    let duplicate_sources = if let Some(sid) = series_id {
        crate::services::upgrade::nzbget_duplicates::Duplicates::recorded(state, Some(sid))
            .await
            .map_err(|reason| (axum::http::StatusCode::SERVICE_UNAVAILABLE, reason))?
    } else {
        Default::default()
    };
    let mut series_pack = if let Some(row) = &tracked
        && (upgrades.added_release == Some((row.id, detail.id))
            || (allow_batch && !upgrades.automatic_retry && upgrades.recent_demand.is_none()))
        && row.anilist_id == detail.id
        && detail.is_finished()
        && total_targets > 1
    {
        let wanted: Vec<_> = targets
            .iter()
            .filter_map(|target| match target {
                auto_search::SearchTarget::Episode(episode)
                    if !upgrades.classifications.contains_key(episode) =>
                {
                    Some(*episode)
                }
                _ => None,
            })
            .collect();
        match crate::services::recent_episodes::Demand::for_series_pack(
            state,
            &cfg,
            &detail,
            row.id,
            &wanted,
            upgrades.added_release.is_some(),
        )
        .await
        {
            Ok(demand) => demand,
            Err(reason) => {
                logger::info(
                    &state.db,
                    LogCategory::AutoSearch,
                    "Season pack check held",
                    &reason,
                )
                .await;
                None
            }
        }
    } else {
        None
    };
    // Clone the compiled-CF Arc out from under the read lock so the
    // scoring loop below runs without holding it.
    let cfs = state.custom_formats.read().await.clone();
    let mut pack_covered = HashSet::new();
    let mut local_timeouts = PackTimeouts::default();
    let pack_timeouts = upgrades.pack_timeouts.take().unwrap_or(&mut local_timeouts);
    let mut choices = EpisodeChoices::default();
    let mut targets = targets.into_iter().enumerate();
    let requested_missing = series_pack
        .as_ref()
        .map(|demand| demand.backfill_episodes());
    let mut series_pack_pending = series_pack.is_some();
    let mut retry_target = None;
    while let Some((idx, target)) = retry_target.take().or_else(|| {
        choices = EpisodeChoices::default();
        if let Some(responses) = &upgrades.recovery_responses {
            choices.batch_lookups.responses = responses.clone();
        }
        targets.next()
    }) {
        if shutdown::stopping() {
            return Ok(auto_search::AutoSearchReport {
                notes,
                grabbed,
                skipped,
                quality_profile: cfg.quality_profile,
                cancelled: true,
            });
        }
        let target_episode = match target {
            auto_search::SearchTarget::Episode(ep) => ep,
            auto_search::SearchTarget::Single => 1,
        };
        if pack_covered.contains(&target_episode) {
            continue;
        }
        if requirements.enabled && upgrades.classifications.contains_key(&target_episode) {
            let target_blocked = tracked.as_ref().is_none_or(|row| !row.allow_upgrades)
                || upgrades
                    .observed
                    .files
                    .get(&target_episode)
                    .is_none_or(|file| requirements.target_met(file))
                || upgrades
                    .quality_tags
                    .get(&target_episode)
                    .is_some_and(|tag| tag.manual_override || tag.state == "grabbed")
                || upgrades
                    .disk_files
                    .iter()
                    .any(|file| file.holds(target_episode) && file.is_multi_episode());
            if target_blocked {
                skipped.push(format!(
                    "{}: existing file is at its target or is protected from automatic replacement",
                    auto_search::target_label(&target)
                ));
                continue;
            }
        }
        // Issue #102 — auto-search of a "monitor all" series queues a
        // per-episode loop. If the user removes the series mid-loop
        // (typical stress-test discovery: notice the wrong show was
        // added, delete it from the library), the loop used to keep
        // grabbing episodes anyway because the targets vec was already
        // materialized. Re-check existence at the top of each iteration
        // so a removal stops the cascade promptly. Only applies when
        // the caller bound a series_id; the search-before-add flow
        // (series_id == None) is unaffected.
        if !series_still_in_library(&state.db, series_id).await {
            logger::info(
                &state.db,
                LogCategory::AutoSearch,
                &format!(
                    "Auto search cancelled for {}: series removed from library",
                    title
                ),
                &format!(
                    "{} of {} target(s) processed before cancel",
                    idx, total_targets
                ),
            )
            .await;
            progress::emit(
                "done",
                "warn",
                "Auto-search cancelled",
                Some("Series was removed from the library".to_string()),
                true,
            )
            .await;
            return Ok(auto_search::AutoSearchReport {
                notes: notes.clone(),
                grabbed,
                skipped,
                quality_profile: cfg.quality_profile,
                cancelled: true,
            });
        }
        let label = auto_search::target_label(&target);
        let is_upgrade = upgrades.classifications.contains_key(&target_episode);
        if let Some(copy) = &upgrades.duplicate
            && !copy.matches(detail.id, target_episode, is_upgrade, &requirements)
        {
            skipped.push(format!("{label}: duplicate retry target changed"));
            continue;
        }
        use crate::services::recent_episodes::{RetryPolicy, TrialSources, retry_policy};
        let retry = if let Some(sid) = retry_series {
            match retry_policy(&state.db, &cfg, sid, target_episode).await {
                Ok(policy) => policy,
                Err(reason) => {
                    skipped.push(format!("{label}: {reason}"));
                    continue;
                }
            }
        } else if let Some(sid) = series_id.filter(|_| series_pack.is_some() && !is_upgrade) {
            // An explicit library search can select a verified multi-episode pack.
            // Honor the same transport restriction for that selection.
            let mut budgets = crate::services::recent_episodes::failure_cooldowns(
                &state.db,
                &[sid],
                chrono::Utc::now().timestamp(),
            )
            .await
            .map_err(|e| (axum::http::StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
            RetryPolicy {
                protocol: budgets.protocols.remove(&sid),
                ..Default::default()
            }
        } else {
            RetryPolicy::default()
        };
        let trial_sources = if let Some(sid) = retry_series.filter(|_| retry.single_file_trial) {
            match TrialSources::load(&state.db, sid, target_episode).await {
                Ok(sources) => Some(sources),
                Err(reason) => {
                    skipped.push(format!("{label}: {reason}"));
                    continue;
                }
            }
        } else {
            None
        };
        let availability =
            crate::services::release_availability::Policy::load(&cfg, &state.indexers).await;
        let transport_ok = |result: &crate::services::nyaa::SearchResult| {
            retry
                .check_protocol(availability.result_protocol(result))
                .is_ok()
        };
        // A finished tracked series has explicit episode ownership. Only a verified
        // file selection may cover multiple slots, even when a second search starts.
        let allow_whole_batch = allow_batch
            && !(tracked.is_some() && detail.is_finished())
            && !is_upgrade
            && total_targets > 1
            && !upgrades.automatic_retry
            && trial_sources.is_none();
        progress::emit(
            "search",
            "info",
            if total_targets > 1 {
                format!("[{}/{}] {}", idx + 1, total_targets, label)
            } else {
                format!("Searching: {}", label)
            },
            None,
            false,
        )
        .await;
        let eligible =
            |result: &crate::services::nyaa::SearchResult,
             incoming: &crate::services::source::ClassificationResult| {
                if !transport_ok(result)
                    || pack_timeouts.contains(&result.info_hash)
                    || upgrades
                        .observed
                        .rejects_repair_source(target_episode, result)
                {
                    return false;
                }
                if (retry_series.is_some() || upgrades.added_release.is_some())
                    && !can_retry_one_episode(result, target_episode)
                {
                    return false;
                }
                if series_id
                    .is_some_and(|sid| duplicate_sources.contains(sid, target_episode, result))
                {
                    return false;
                }
                if let Some(sources) = &trial_sources
                    // A public proxy may only reveal the torrent identity
                    // after the read-only request. RankedSources checks it
                    // before selection and reserve checks again at dispatch.
                    && !(result.info_hash.is_empty()
                        && availability.result_protocol(result) == crate::services::release_availability::Protocol::Torrent
                        && result.indexer_id.is_some()
                        && !result.is_batch)
                    && sources
                        .check(&result.info_hash, &result.title, result.into())
                        .is_err()
                {
                    return false;
                }
                if !requirements.enabled {
                    return true;
                }
                // Mixed packs and reviewed multi-episode sources cannot bypass
                // protection by winning a search for a missing episode.
                if !upgrades.disk_files.is_empty()
                    && crate::services::upgrade::release_covers_multiple(result)
                {
                    return false;
                }
                if !is_upgrade {
                    return true;
                }
                if tracked.as_ref().is_none_or(|row| !row.allow_pt_upgrades)
                    && result
                        .indexer_id
                        .is_some_and(|id| pt_indexer_ids.contains(&id))
                {
                    return false;
                }
                let Some(existing) = upgrades.classifications.get(&target_episode) else {
                    return false;
                };
                crate::services::upgrade::judge_release_with_requirements(
                    &requirements,
                    upgrades.observed.files.get(&target_episode),
                    &upgrade_policy,
                    &cfs,
                    existing,
                    upgrades.quality_tags.get(&target_episode),
                    upgrades
                        .disk_files
                        .iter()
                        .find(|file| file.holds(target_episode)),
                    incoming,
                    result,
                )
                .is_ok()
            };
        let in_recovery = upgrades.recent_demand.is_some();
        let primary_eligible =
            |result: &crate::services::nyaa::SearchResult,
             incoming: &crate::services::source::ClassificationResult| {
                if (in_recovery || series_pack.is_some())
                    && result
                        .release_mapping
                        .as_ref()
                        .is_some_and(|mapping| mapping.bound_source().is_some())
                {
                    return false;
                }
                eligible(result, incoming)
            };
        if choices.occupied.is_empty()
            && choices.backfill_episodes.is_empty()
            && !pack_timeouts.exhausted()
        {
            choices.backfill_episodes = if let Some(demand) = &mut upgrades.recent_demand
                && trial_sources.is_none()
                && std::mem::take(&mut upgrades.check_finished_pack)
            {
                match demand.admit_backfill(state, &cfg, &detail, None).await {
                    Ok(episodes) => episodes,
                    Err(reason) => {
                        logger::warn(
                            &state.db,
                            LogCategory::AutoSearch,
                            "Finished release pack check could not start",
                            &reason,
                        )
                        .await;
                        Vec::new()
                    }
                }
            } else if let Some(pack) = &series_pack
                && series_pack_pending
                && !is_upgrade
                && pack.covers(target_episode)
            {
                series_pack_pending = false;
                pack.backfill_episodes()
            } else {
                Vec::new()
            };
            if !choices.backfill_episodes.is_empty() {
                let (mut packs, diagnostics) = auto_search::find_finished_backfill_packs(
                    &state.db,
                    &detail,
                    &cfg,
                    &cfs,
                    &state.indexers,
                    &choices.backfill_episodes,
                    &mut choices.mirrors,
                    upgrades.recovery_responses.clone(),
                )
                .await;
                if packs.is_empty() {
                    choices.note_pack_holds(&diagnostics);
                    logger::info(
                        &state.db,
                        LogCategory::AutoSearch,
                        "No verified pack for finished release; checking individual episodes",
                        &diagnostics.join(" | "),
                    )
                    .await;
                }
                choices.mirrors.retain(transport_ok);
                packs.retain(|p| transport_ok(p) && !pack_timeouts.contains(&p.info_hash));
                choices.packs = packs.into();
            }
        }
        let mut backfill_episodes = choices.backfill_episodes.clone();
        let mut best_pick = choices.packs.pop_front();
        let prefer_metainfo = |result: &crate::services::nyaa::SearchResult| {
            retry_series.is_none()
                && !result.info_hash.is_empty()
                && !result
                    .release_mapping
                    .as_ref()
                    .is_some_and(|mapping| mapping.requires_single_video())
                && auto_search::has_selective_discriminator(&detail)
        };
        let mut verified_url = None;
        let mut resolved_at_retry = false;
        let mut source_hold = None;
        if best_pick.is_none()
            && let Some(single) = choices.deferred_single.take()
        {
            best_pick = single.candidate;
            verified_url = single.verified_url;
            resolved_at_retry = single.resolved_at_retry;
        }
        if best_pick.is_none() {
            let retrying =
                upgrades.repeat_check || retry.latest_grab_id.is_some() || trial_sources.is_some();
            if choices.ranked.is_none() {
                let (ranked, titles) = auto_search::ranked_for_target_with_filter(
                    &state.db,
                    &detail,
                    &cfg,
                    &target,
                    allow_whole_batch,
                    is_upgrade,
                    &cfs,
                    &state.indexers,
                    Some(&primary_eligible),
                    auto_search::Discovery {
                        retry: retrying,
                        responses: upgrades.recovery_responses.as_deref(),
                    },
                )
                .await;
                choices.fuzzy_titles = titles;
                choices.ranked = Some(auto_search::verified_source::RankedSources::new(ranked));
            }
            if let Some(ranked) = &mut choices.ranked {
                let selection = ranked
                    .next(
                        &state.db,
                        &availability,
                        &prefer_metainfo,
                        retrying,
                        trial_sources.as_ref(),
                    )
                    .await
                    .map_err(|e| (axum::http::StatusCode::SERVICE_UNAVAILABLE, e))?;
                best_pick = selection.candidate;
                source_hold = selection.hold;
                verified_url = selection.verified_url;
                resolved_at_retry = selection.resolved_at_retry;
            }
        }
        let mut mirror = None;
        if best_pick.is_none()
            && !choices.mirrors.is_empty()
            && let Some(sid) = series_id
        {
            let selection = tokio::time::timeout(
                std::time::Duration::from_secs(40),
                crate::services::usenet_mirror::select(
                    state,
                    &detail,
                    sid,
                    &backfill_episodes,
                    std::mem::take(&mut choices.mirrors),
                    cfg.nyaa_enabled,
                ),
            )
            .await;
            match selection {
                Ok(Ok(Some(found))) => {
                    best_pick = Some(found.result);
                    mirror = Some((found.nzb, found.selection_key));
                }
                Ok(Ok(None)) => {}
                rejected => {
                    let reason = match rejected {
                        Ok(Err(reason)) => reason,
                        _ => "Usenet mirror check reached its time limit".to_string(),
                    };
                    logger::info(
                        &state.db,
                        LogCategory::AutoSearch,
                        "Usenet mirror held",
                        &reason,
                    )
                    .await;
                }
            }
        }
        let mut used_batch_fallback = false;
        let mut range_inspection = None;
        let mut batch_diagnostics = Vec::new();
        // A recent episode check may run between season-wide scans. Keep its
        // fallback until we know whether one target-quality pack can fill the gaps.
        let meets_resolution_target = |pick: &crate::services::nyaa::SearchResult| {
            crate::services::source::Resolution::from_str(&pick.resolution).rank()
                >= requirements.target_resolution.rank()
        };
        let compare_pack = (in_recovery || series_pack.is_some())
            && requirements.enabled
            && detail.is_finished()
            && backfill_episodes.is_empty()
            && trial_sources.is_none()
            && best_pick
                .as_ref()
                .is_some_and(|pick| !meets_resolution_target(pick));
        if (best_pick.is_none() || compare_pack) && series_id.is_some() {
            let available_pack =
                |result: &crate::services::nyaa::SearchResult,
                 incoming: &crate::services::source::ClassificationResult| {
                    !choices
                        .occupied
                        .iter()
                        .any(|hash| hash.eq_ignore_ascii_case(&result.info_hash))
                        && eligible(result, incoming)
                };
            if backfill_episodes.is_empty()
                && trial_sources.is_none()
                && let Some(demand) = series_pack.as_mut().or(upgrades.recent_demand.as_mut())
            {
                backfill_episodes = demand
                    .select_backfill(
                        state,
                        &cfg,
                        &detail,
                        requested_missing.as_deref(),
                        target_episode,
                    )
                    .await
                    .map_err(|reason| (axum::http::StatusCode::SERVICE_UNAVAILABLE, reason))?;
            }
            let check_pack = if backfill_episodes.len() >= 2 {
                !pack_timeouts.exhausted()
            } else {
                best_pick.is_none()
            };
            if check_pack {
                let mut ranges = Vec::new();
                let (pack, diagnostics) = auto_search::find_single_episode_batch_fallback(
                    &state.db,
                    &detail,
                    &cfg,
                    &target,
                    &cfs,
                    &state.indexers,
                    Some(&available_pack),
                    Some(&choices.batch_lookups),
                    &backfill_episodes,
                    (!is_upgrade && requirements.enabled && best_pick.is_none())
                        .then_some(&mut ranges),
                )
                .await;
                batch_diagnostics = diagnostics;
                if let Some(pack) = pack
                    && (best_pick.is_none()
                        || (meets_resolution_target(&pack)
                            && pack
                                .release_mapping
                                .as_ref()
                                .is_some_and(|m| m.missing_backfill())))
                {
                    if best_pick.is_some() {
                        choices.deferred_single =
                            Some(Box::new(auto_search::verified_source::Selection {
                                candidate: best_pick,
                                verified_url: verified_url.take(),
                                resolved_at_retry: std::mem::take(&mut resolved_at_retry),
                                hold: None,
                            }));
                    }
                    best_pick = Some(pack);
                    used_batch_fallback = true;
                } else if best_pick.is_none() {
                    // This is an inspection candidate only. No ordinary add is
                    // allowed if the stopped-client proof cannot be built.
                    let mut checks =
                        crate::services::download_client::source_guard::SourceChecks::ranked();
                    for candidate in ranges
                        .into_iter()
                        .filter(|c| {
                            transport_ok(c)
                                && !pack_timeouts.contains(&c.info_hash)
                                && !choices
                                    .occupied
                                    .iter()
                                    .any(|hash| hash.eq_ignore_ascii_case(&c.info_hash))
                                && !series_id.is_some_and(|sid| {
                                    duplicate_sources.contains(sid, target_episode, c)
                                })
                                && trial_sources.as_ref().is_none_or(|sources| {
                                    sources.check(&c.info_hash, &c.title, c.into()).is_ok()
                                })
                        })
                        .take(3)
                    {
                        match crate::services::source_numbering_grab::RangeInspection::check(
                            &state.db,
                            &detail,
                            &candidate,
                            target_episode,
                            candidate
                                .indexer_id
                                .is_some_and(|id| pt_indexer_ids.contains(&id)),
                            &mut checks,
                        )
                        .await
                        {
                            Ok(inspection) => {
                                range_inspection = Some(inspection);
                                best_pick = Some(candidate);
                                used_batch_fallback = true;
                                break;
                            }
                            Err(reason) => batch_diagnostics.push(reason),
                        }
                    }
                }
            }
        }
        match best_pick {
            Some(mut result) => {
                let is_backfill = result
                    .release_mapping
                    .as_ref()
                    .is_some_and(|mapping| mapping.missing_backfill());
                let demand = upgrades.recent_demand.as_ref().or_else(|| {
                    series_pack.as_ref().filter(|pack| {
                        is_backfill
                            || (!pack_timeouts.hashes.is_empty()
                                && !is_upgrade
                                && pack.covers(target_episode))
                    })
                });
                let label = if is_backfill {
                    format!("Season pack ({} missing episodes)", backfill_episodes.len())
                } else {
                    label
                };
                let used_batch_fallback = is_backfill
                    || used_batch_fallback
                    || result
                        .release_mapping
                        .as_ref()
                        .is_some_and(|mapping| mapping.is_single_episode_pack());
                if let Err(reason) = availability.check_result(&result) {
                    skipped.push(format!("{label}: {reason}"));
                    continue;
                }
                // Classify up front so both upgrade-verification and log labels
                // read the same result.
                let incoming_classification = crate::services::source::classify_release(
                    &state.db,
                    &result.title,
                    Some(&result.resolution),
                    Some(crate::services::source::NyaaContext {
                        info_hash: &result.info_hash,
                        view_url: &result.link,
                        is_batch: result.is_batch,
                    }),
                    Some(crate::services::source::SeriesContext {
                        status: &detail.status,
                        season_year: detail.season_year,
                        end_year: detail.end_year,
                    }),
                )
                .await;

                // For upgrade targets, verify the found release is
                // actually an upgrade over what's on disk: the same
                // decision as the daily sweep and RSS
                // (`source::judge_upgrade` through
                // `upgrade::judge_release_for_episode`: quality against
                // the cutoff, a revision from the same group, a better
                // Custom Format score). A bare rank comparison here let
                // the Wanted page's cutoff search take a BDMV pack for
                // a Remux file the sweep refuses.
                if let Some(existing) = upgrades.classifications.get(&target_episode) {
                    match crate::services::upgrade::judge_release_with_requirements(
                        &requirements,
                        upgrades.observed.files.get(&target_episode),
                        &upgrade_policy,
                        &cfs,
                        existing,
                        upgrades.quality_tags.get(&target_episode),
                        upgrades.disk_files.iter().find(|f| f.holds(target_episode)),
                        &incoming_classification,
                        &result,
                    ) {
                        Ok(kind) => {
                            logger::info(
                                &state.db,
                                LogCategory::AutoSearch,
                                &format!(
                                    "{}: upgrading ({}) from {} to {}",
                                    label,
                                    kind.as_str(),
                                    existing.label(),
                                    incoming_classification.label()
                                ),
                                &result.title,
                            )
                            .await;
                        }
                        Err(rejection) => {
                            logger::debug(
                                &state.db,
                                LogCategory::AutoSearch,
                                &format!("{}: skipped upgrade: {}", label, rejection),
                                &result.title,
                            )
                            .await;
                            skipped.push(format!("{}: {}", label, rejection));
                            continue;
                        }
                    }
                }
                // For selective downloads, prefer the `.torrent` URL
                // over the magnet: qBit can parse metadata straight
                // from the file instead of waiting on DHT/trackers.
                if let (Some(sid), Some(mapping)) = (series_id, &result.release_mapping) {
                    let owner = series::get_by_id(&state.db, sid).await.ok().flatten();
                    if owner.is_none_or(|row| row.anilist_id != mapping.anilist_id) {
                        skipped.push(format!(
                            "{label}: episode mapping belongs to another library entry"
                        ));
                        continue;
                    }
                }
                let exact_episode_source = result
                    .release_mapping
                    .as_ref()
                    .is_some_and(|mapping| mapping.requires_single_video());
                let wants_selective = prefer_metainfo(&result);
                let url =
                    auto_search::verified_source::grab_url(&result, wants_selective).to_owned();
                let client_url = verified_url.as_deref().unwrap_or(&url);
                // Per-release client routing: the indexer the release
                // came from carries a `download_client_id` pin in
                // multi-client setups. Resolve through
                // `client_for_indexer_with_id` so a torznab indexer
                // pinned to qBit dispatches to qBit and a newznab
                // indexer pinned to SAB dispatches to SAB. Without
                // this, NZB grabs from a SAB-pinned indexer routed
                // through `default_download_client()` (the *torrent*
                // default) and silently mis-fired into qBit. Returns
                // the resolved client + the persisted dispatch id so
                // the grab row can stamp `download_client_id` for
                // delete-routing later.
                // Serialize automatic commits with RSS, then re-read demand.
                // Searches remain outside this lock so a slow provider cannot
                // prevent timely RSS polls.
                let _dispatch = if series_id.is_some() {
                    Some(crate::services::rss::RSS_SYNC_LOCK.lock().await)
                } else {
                    None
                };
                if let Some(sid) = series_id {
                    let private = crate::services::receive_only::Pending::load(&state.db)
                        .await
                        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e))?;
                    if private.uses(&result.info_hash)
                        || private.owns(sid, target_episode)
                        || result
                            .release_mapping
                            .as_ref()
                            .is_some_and(|m| m.episodes().iter().any(|ep| private.owns(sid, *ep)))
                    {
                        skipped.push(format!("{label}: receive-only transfer already pending"));
                        continue;
                    }
                }
                let _post_processing = crate::services::post_processing::POST_PROC_LOCK
                    .lock()
                    .await;
                let _config = crate::handlers::settings::CONFIG_WRITE_LOCK.lock().await;
                if let Some(copy) = &upgrades.duplicate
                    && let Err(reason) = copy.recheck(state).await
                {
                    skipped.push(format!("{label}: {reason}"));
                    continue;
                }
                let receive_only = is_backfill
                    && mirror.is_none()
                    && demand.is_some()
                    && cfg.media_requirements_enabled
                    && crate::services::receive_only::eligible(
                        &state.db,
                        result.release_mapping.as_ref(),
                        true,
                    )
                    .await;
                if !receive_only
                    && mirror.is_none()
                    && (exact_episode_source || used_batch_fallback)
                {
                    if exact_episode_source && series_id.is_none() {
                        skipped.push(format!(
                            "{label}: add this release before automatic episode mapping"
                        ));
                        continue;
                    }
                    if let Err(reason) =
                        crate::models::grabbed_torrents::ensure_automatic_compatibility(
                            &state.db,
                            &result.info_hash,
                            detail.id,
                            result.release_mapping.as_ref(),
                        )
                        .await
                    {
                        skipped.push(format!("{label}: {reason}"));
                        continue;
                    }
                }
                if let Some(demand) = demand {
                    let single = (!is_backfill).then_some(target_episode);
                    if let Err(reason) = demand.recheck(state, single).await {
                        skipped.push(format!("{label}: {reason}"));
                        continue;
                    }
                } else if (!is_upgrade
                    || used_batch_fallback
                    || upgrades.observed.needs_repair(target_episode))
                    && let Some(sid) = series_id
                {
                    if let Some((id, provider_id)) = upgrades.added_release {
                        if sid != id || detail.id != provider_id {
                            skipped.push(format!("{label}: release identity changed"));
                            continue;
                        }
                        if let Err(reason) = recheck_add_search(
                            &state.db,
                            (id, provider_id),
                            target_episode,
                            &cfg.media_root,
                        )
                        .await
                        {
                            skipped.push(format!("{label}: {reason}"));
                            continue;
                        }
                    }
                    match crate::services::recent_episodes::has_pending(
                        &state.db,
                        sid,
                        target_episode,
                    )
                    .await
                    {
                        Ok(false) => {}
                        Ok(true) => {
                            skipped
                                .push(format!("{label}: a download or import is already pending"));
                            continue;
                        }
                        Err(reason) => {
                            skipped.push(format!(
                                "{label}: pending ownership could not be checked: {reason}"
                            ));
                            continue;
                        }
                    }
                }
                let check_route =
                    demand.is_some() || upgrades.duplicate.is_some() || range_inspection.is_some();
                if check_route
                    && let Some(id) = result.indexer_id
                    && !state.indexers.read().await.iter().any(|indexer| {
                        indexer.id() == id
                            && (range_inspection.is_none()
                                || indexer.is_private_tracker() == pt_indexer_ids.contains(&id))
                    })
                {
                    skipped.push(format!(
                        "{label}: search source is no longer available for this grab"
                    ));
                    continue;
                }
                let routed = if (upgrades.recent_demand.is_some()
                    || used_batch_fallback
                    || upgrades.duplicate.is_some())
                    && result.indexer_id.is_none()
                {
                    state
                        .client_for_nyaa_with_id(cfg.nyaa_download_client_id)
                        .await
                } else {
                    state.client_for_indexer_with_id(result.indexer_id).await
                };
                let (qbit, dispatch_client_id) = match routed {
                    Some(pair) => pair,
                    None => {
                        logger::warn(
                            &state.db,
                            LogCategory::AutoSearch,
                            &format!(
                                "{}: indexer pin resolved to no client (or no client configured)",
                                label
                            ),
                            &result.title,
                        )
                        .await;
                        skipped.push(format!("{}: no download client for indexer", label));
                        continue;
                    }
                };
                if verified_url.is_some() && qbit.protocol() != "torrent" {
                    skipped.push(format!("{label}: the torrent download route changed"));
                    continue;
                }
                if check_route {
                    let protocol = match result.indexer_id {
                        None => "torrent".to_string(),
                        Some(id) => crate::models::indexers::get_by_id(&state.db, id)
                            .await
                            .ok()
                            .flatten()
                            .filter(|i| i.enabled)
                            .map(|i| {
                                if i.kind == "newznab" {
                                    "usenet"
                                } else {
                                    "torrent"
                                }
                                .to_string()
                            })
                            .unwrap_or_default(),
                    };
                    if protocol != qbit.protocol() {
                        skipped.push(format!(
                            "{label}: no enabled download client for this source protocol"
                        ));
                        continue;
                    }
                }
                if url.is_empty() {
                    logger::warn(
                        &state.db,
                        LogCategory::AutoSearch,
                        &format!("{}: no magnet/torrent URL", label),
                        &result.title,
                    )
                    .await;
                    skipped.push(format!("{}: no magnet/torrent URL", label));
                    continue;
                }
                // Selective-file path for multi-part / multi-season
                // packs. `pick_wanted_file_indices` narrows by part
                // number (Kizumonogatari II in a Monogatari megapack)
                // or positive subtitle match (Stardust Crusaders in a
                // JoJo S1–S5 pack). The gate only runs this branch
                // when the detail has an actual discriminator to try,
                // so single-entry series fall through to the plain
                // add. Franchise roots without their own subtitle
                // (JoJo S1) also fall through — they're handled by
                // the multi-series auto-expand path below, which
                // downloads the full pack and routes each sibling's
                // files to its own library entry. An uncertain native result stops this grab.
                // `effective_hash` is the id Ryokan persists on
                // `grabbed_torrents.hash` — same rationale as the interactive
                // grab handler in handlers/library/search/grab.rs. BT clients
                // echo the precomputed info_hash via `add_torrent_returning_id`'s
                // default impl; SAB returns its `nzo_id`, which is the only
                // id SAB lets you key queue/history ops by. Without this
                // capture, SAB-routed grabs land with `hash=""` and the
                // post-processing reconcile loop marks them removed after
                // 30s when `list_scoped` can't match them.
                if series_id.is_none()
                    && result
                        .release_mapping
                        .as_ref()
                        .is_some_and(|mapping| mapping.bound_source().is_some())
                {
                    skipped.push(format!(
                        "{label}: add this release before using its reviewed source"
                    ));
                    continue;
                }
                if let Some(sid) = series_id
                    && crate::models::grabbed_torrents::is_blocklisted_source(
                        &state.db,
                        sid,
                        &result.info_hash,
                        &result.title,
                        availability.result_protocol(&result),
                    )
                    .await
                {
                    skipped.push(format!(
                        "{label}: this exact source was excluded after discovery"
                    ));
                    continue;
                }
                if let (Some(sid), Some(proof)) = (
                    series_id,
                    result
                        .release_mapping
                        .as_ref()
                        .and_then(|m| m.bound_source()),
                ) && mirror.is_some()
                    && crate::models::grabbed_torrents::is_blocklisted_release(
                        &state.db,
                        sid,
                        &proof.info_hash,
                        "",
                    )
                    .await
                {
                    skipped.push(format!("{label}: the original pack is blocked"));
                    continue;
                }
                // Another release may have reserved this previously anonymous
                // source during discovery. Recheck under the dispatch locks.
                if resolved_at_retry
                    && auto_search::verified_source::has_source_history(
                        &state.db,
                        &result.info_hash,
                    )
                    .await
                    .map_err(|e| (axum::http::StatusCode::SERVICE_UNAVAILABLE, e))?
                {
                    skipped.push(format!(
                        "{label}: the torrent is now reserved by another selection"
                    ));
                    continue;
                }
                let mut bound_prepared = None;
                if let Some(inspection) = range_inspection {
                    use crate::services::source_numbering_grab::RangeHold;
                    match inspection.prepare(&state.db, &*qbit).await {
                        Ok(prepared) => {
                            result.release_mapping = Some(prepared.mapping().clone());
                            result.is_batch = false;
                            if !can_retry_one_episode(&result, target_episode)
                                || !eligible(&result, &incoming_classification)
                            {
                                skipped.push(format!(
                                    "{label}: selected pack file is no longer eligible"
                                ));
                                continue;
                            }
                            bound_prepared = Some(prepared);
                        }
                        Err(hold) => {
                            let reason = match hold {
                                RangeHold::Occupied => SOURCE_ALREADY_PRESENT.to_owned(),
                                RangeHold::InvalidManifest(reason) => reason,
                                RangeHold::Client(reason) => {
                                    skipped.push(format!("{label}: {reason}"));
                                    continue;
                                }
                            };
                            logger::info(
                                &state.db,
                                LogCategory::AutoSearch,
                                &format!("{label}: pack held"),
                                &reason,
                            )
                            .await;
                            choices.occupied.push(result.info_hash.clone());
                            if choices.occupied.len() < auto_search::MAX_OCCUPIED_SOURCES {
                                choices.fallback_hold = Some(reason);
                                retry_target = Some((idx, target));
                            } else {
                                skipped.push(format!("{label}: {reason}"));
                            }
                            continue;
                        }
                    }
                }
                if let Some(sid) =
                    retry_series.or_else(|| series_id.filter(|_| is_backfill && demand.is_some()))
                {
                    let config_now = if upgrades.automatic_retry {
                        match config::get_config(&state.db).await {
                            Ok(Some(current)) if current.auto_redownload_failed => Some(current),
                            _ => {
                                skipped.push(format!(
                                    "{label}: automatic retry settings changed or are unavailable"
                                ));
                                continue;
                            }
                        }
                    } else {
                        None
                    };
                    match retry_policy(
                        &state.db,
                        config_now.as_ref().unwrap_or(&cfg),
                        sid,
                        target_episode,
                    )
                    .await
                    .and_then(|p| {
                        p.check_protocol(
                            crate::services::release_availability::Protocol::from_client(
                                qbit.protocol(),
                            ),
                        )
                    }) {
                        Ok(false) => {}
                        Ok(true) => {
                            // The failure budget may have changed while the search ran.
                            let Some(row) = tracked.as_ref().filter(|row| row.id == sid) else {
                                skipped
                                    .push(format!("{label}: current retry owner is unavailable"));
                                continue;
                            };
                            if !can_retry_one_episode(&result, target_episode) {
                                skipped.push(format!(
                                    "{label}: the hourly retry needs one verified episode"
                                ));
                                continue;
                            }
                            let source =
                                crate::models::grabbed_torrents::source_replay::SourceRef {
                                    url: &url,
                                    ..(&result).into()
                                };
                            if let Err(reason) = TrialSources::reserve(
                                &state.db,
                                row,
                                target_episode,
                                &result.info_hash,
                                &result.title,
                                source,
                            )
                            .await
                            {
                                skipped.push(format!("{label}: {reason}"));
                                continue;
                            }
                        }
                        Err(reason) => {
                            skipped.push(format!("{label}: {reason}"));
                            continue;
                        }
                    }
                }
                let mut receiver = None;
                let mut occupied_source = false;
                let selective_outcome: Result<(Option<Vec<usize>>, String), String> =
                    if let Some(prepared) = &bound_prepared {
                        Ok((prepared.kept.clone(), prepared.info_hash.clone()))
                    } else if let Some(mapping) =
                        result.release_mapping.as_ref().filter(|_| receive_only)
                    {
                        crate::services::receive_only::prepare(
                            &state.db,
                            &*qbit,
                            dispatch_client_id,
                            mapping,
                        )
                        .await
                        .map(|prepared| {
                            let outcome = (Some(prepared.indices.clone()), prepared.key.clone());
                            receiver = Some(prepared);
                            outcome
                        })
                    } else if let Some((nzb, key)) = &mirror {
                        // Some(empty) suppresses ordinary pack auto-expansion.
                        qbit.stage_selected_nzb(nzb, key)
                            .await
                            .map(|job| (Some(Vec::new()), job))
                    } else if let Some(mapping) = result
                        .release_mapping
                        .as_ref()
                        .filter(|mapping| mapping.bound_source().is_some())
                    {
                        let prepared = if used_batch_fallback {
                            crate::services::source_numbering_grab::add_new_bound(
                                &*qbit,
                                &url,
                                &result.info_hash,
                                mapping,
                            )
                            .await
                        } else {
                            crate::services::source_numbering_grab::add_bound(
                                &*qbit,
                                &url,
                                &result.info_hash,
                                mapping,
                            )
                            .await
                            .map(Some)
                        };
                        prepared.map(|prepared| {
                            if let Some(prepared) = prepared {
                                let outcome = (prepared.kept.clone(), prepared.info_hash.clone());
                                bound_prepared = Some(prepared);
                                outcome
                            } else {
                                occupied_source = true;
                                (None, String::new())
                            }
                        })
                    } else if wants_selective && qbit.protocol() == "torrent" {
                        let detail_clone = detail.clone();
                        let info_hash_clone = result.info_hash.clone();
                        let mut pick = move |files: &[String]| {
                            auto_search::pick_wanted_file_indices(files, &detail_clone)
                        };
                        match qbit
                            .add_torrent_with_file_filter(client_url, &info_hash_clone, &mut pick)
                            .await
                        {
                            // Selective branch echoes the precomputed
                            // info_hash since `add_torrent_with_file_filter`
                            // doesn't return an id. SAB grabs don't fire
                            // this branch in practice (require info_hash
                            // non-empty, which NZBs lack).
                            Ok(crate::services::download_client::SelectiveOutcome::Filtered(
                                kept,
                            )) => Ok((Some(kept), result.info_hash.clone())),
                            Ok(
                                crate::services::download_client::SelectiveOutcome::FullDownload,
                            ) => Ok((None, result.info_hash.clone())),
                            // The client may already own a partially selected job.
                            // A second add could expand its selection.
                            Err(e) => Err(e),
                        }
                    } else {
                        qbit.add_torrent_returning_id(client_url, &result.info_hash)
                            .await
                            .map(|(outcome, hash)| {
                                occupied_source = (exact_episode_source
                                || retry_series.is_some()
                                || upgrades.added_release.is_some())
                                && outcome
                                    == crate::services::download_client::AddOutcome::AlreadyPresent;
                                (None, hash)
                            })
                    };
                // Only retry a verified missing-season selection before any
                // payload or grab, including unpublished receive-only requests.
                // Recheck ownership, demand and settings on every attempt.
                if is_backfill
                    && mirror.is_none()
                    && bound_prepared.is_none()
                    && result
                        .release_mapping
                        .as_ref()
                        .is_some_and(|mapping| mapping.bound_source().is_some())
                    && demand.is_some()
                    && let Err(reason) = &selective_outcome
                    && crate::services::source_numbering_grab::is_metadata_retryable(reason)
                {
                    choices.backfill_episodes = backfill_episodes;
                    choices.fallback_hold = Some(format!("{label}: {reason}"));
                    let action = choices.after_pack_timeout(result, pack_timeouts);
                    logger::info(
                        &state.db,
                        LogCategory::AutoSearch,
                        &format!("{label}: metadata unavailable, {action}"),
                        reason,
                    )
                    .await;
                    retry_target = Some((idx, target));
                    continue;
                }
                if occupied_source {
                    if demand.is_some()
                        || upgrades.added_release.is_some()
                        || upgrades.automatic_retry
                    {
                        choices.occupied.push(result.info_hash.clone());
                        logger::info(
                            &state.db,
                            LogCategory::AutoSearch,
                            "Source already in client",
                            &result.title,
                        )
                        .await;
                        if choices.occupied.len() < auto_search::MAX_OCCUPIED_SOURCES {
                            retry_target = Some((idx, target));
                            continue;
                        }
                    }
                    skipped.push(format!("{label}: {SOURCE_ALREADY_PRESENT}"));
                    continue;
                }
                match selective_outcome {
                    Ok((kept, effective_hash)) => {
                        if is_backfill
                            && let Some(demand) = demand
                            && let Err(reason) = demand.recheck(state, None).await
                        {
                            skipped.push(format!(
                                "{label}: pack stayed paused because its episode demand changed: {reason}"
                            ));
                            continue;
                        }
                        if used_batch_fallback
                            && let Some(mapping) = &result.release_mapping
                            && let Err(reason) =
                                crate::services::source_numbering_grab::persist_entry_pack(
                                    &state.db, mapping,
                                )
                                .await
                        {
                            skipped.push(format!(
                                "{label}: batch stayed paused because its file decision could not be saved: {reason}"
                            ));
                            continue;
                        }
                        let selective_suffix = match (&kept, wants_selective) {
                            (Some(_), _) if mirror.is_some() => {
                                format!(", usenet_selection={}", backfill_episodes.len())
                            }
                            (Some(ids), _) => format!(", selective={}", ids.len()),
                            (None, true) => ", selective=full(timeout)".to_string(),
                            (None, false) => String::new(),
                        };
                        // Record for post-processing and episode quality tags.
                        if let Some(sid) = series_id {
                            let mut ep_nums: Vec<i32> = match &target {
                                auto_search::SearchTarget::Episode(n) => vec![*n],
                                auto_search::SearchTarget::Single => vec![1],
                            };
                            // For batch releases, parse all episode numbers from
                            // the title so every covered episode gets a grab tag.
                            if let Some(replay) = &result.replay_episodes {
                                ep_nums = replay.clone();
                            } else if let Some(mapping) = &result.release_mapping {
                                ep_nums = mapping.episodes();
                            } else if result.is_batch {
                                let parsed = auto_search::parse_release_numbers(&result.title);
                                if !parsed.is_empty() {
                                    ep_nums = parsed.into_iter().collect();
                                    ep_nums.sort_unstable();
                                }
                            }
                            // A persistence error must not leave episode tags
                            // claiming that this decision was recorded.
                            let recorded = crate::models::grabbed_torrents::source_replay::record(
                                &state.db,
                                &effective_hash,
                                &result.title,
                                sid,
                                &ep_nums,
                                result.is_batch,
                                result.release_mapping.as_ref(),
                                None,
                                crate::models::grabbed_torrents::source_replay::SourceRef {
                                    url: &url,
                                    guid: &result.source_guid,
                                    indexer_id: result.indexer_id,
                                    client_id: Some(dispatch_client_id),
                                    required_replay: result.replay_episodes.is_some(),
                                },
                            )
                            .await;
                            let saved = match recorded {
                                Ok(id) => id,
                                Err(error) => {
                                    logger::error(
                                        &state.db,
                                        LogCategory::Grab,
                                        "Download added, but its episode decision could not be saved",
                                        &error.to_string(),
                                    )
                                    .await;
                                    skipped.push(format!("{label}: download needs review; episode decision was not saved"));
                                    continue;
                                }
                            };
                            if let Some(receiver) = receiver {
                                if saved.is_none() {
                                    skipped.push(format!(
                                        "{label}: receive-only selection already has an owner"
                                    ));
                                    continue;
                                }
                                if let Err(reason) = receiver.publish().await {
                                    skipped.push(format!(
                                        "{label}: receive-only request awaits publication: {reason}"
                                    ));
                                    continue;
                                }
                            }
                            if let Some(prepared) = &bound_prepared {
                                if prepared.newly_added && saved.is_none() {
                                    skipped.push(format!("{label}: reviewed source stayed paused because its ownership could not be saved"));
                                    continue;
                                }
                                if let Err(reason) = prepared.resume_after_record(&*qbit).await {
                                    skipped.push(format!(
                                        "{label}: reviewed source stayed paused: {reason}"
                                    ));
                                    continue;
                                }
                            }
                            if mirror.is_some() {
                                if saved.is_none() {
                                    skipped.push(format!("{label}: NZB stayed paused because its episode selection could not be saved"));
                                    continue;
                                }
                                if let Err(reason) = qbit.resume(&effective_hash).await {
                                    skipped.push(format!(
                                        "{label}: selected NZB needs review: {reason}"
                                    ));
                                    continue;
                                }
                            }
                            let grab_id = saved.as_ref().map(|s| s.id);
                            let replayed = saved.as_ref().is_some_and(|s| s.replayed);
                            let ep_nums = saved.map(|s| s.episodes).unwrap_or_default();

                            // Issue #28 — apply per-indexer
                            // seed rules + stamp attribution.
                            // Nyaa grabs (indexer_id None) take the
                            // existing path (no seed-rule call,
                            // respect_seed_rules stays 0).
                            if let Some(gid) = grab_id {
                                let respected = !receive_only
                                    && crate::services::download_client::apply_indexer_seed_rules(
                                        &state.db,
                                        &*qbit,
                                        &effective_hash,
                                        result.indexer_id,
                                    )
                                    .await;
                                let _ = crate::models::grabbed_torrents::set_indexer_attribution(
                                    &state.db,
                                    gid,
                                    result.indexer_id,
                                    respected,
                                )
                                .await;
                                // Stamp the resolved download_client_id
                                // on the grab row so the per-grab
                                // routing in `delete_episode_file` /
                                // `cancel_pending_episode` (via
                                // `state.resolve_grab_client`) sends
                                // the eventual delete to the SAME
                                // client that received the add.
                                // Mirrors the manual grab handler in
                                // `handlers/library/search/grab.rs`.
                                let _ = crate::models::grabbed_torrents::set_download_client(
                                    &state.db,
                                    gid,
                                    Some(dispatch_client_id),
                                )
                                .await;
                                // Issue #118 — fire `Grabbed`. The
                                // auto_search path has full context:
                                // matched indexer (Nyaa-direct = None),
                                // total CF score from the scoring pass,
                                // dispatch client kind. This is the
                                // most-instrumented call site on the
                                // event taxonomy.
                                let indexer = crate::services::notifications::resolve_indexer_name(
                                    state,
                                    result.indexer_id,
                                )
                                .await;
                                crate::services::notifications::emit_grabbed(
                                    state,
                                    sid,
                                    ep_nums.first().copied().unwrap_or(0),
                                    &result.title,
                                    indexer,
                                    Some(result.score),
                                    Some(qbit.sonarr_impl_name().to_string()),
                                )
                                .await;
                            }
                            for ep_num in ep_nums.iter().filter(|_| !replayed) {
                                let _ = episode_tags::record_grab_with_match(
                                    &state.db,
                                    sid,
                                    *ep_num,
                                    &incoming_classification,
                                    &result.title,
                                    &result.group,
                                    result.size_bytes,
                                    result.is_batch,
                                    result.match_provenance.as_ref(),
                                )
                                .await;
                            }
                            // Phase 2 sibling auto-expand: when the
                            // grab is a batch covering a franchise
                            // (e.g. JoJo S1-S5), detect sibling
                            // entries in the file list and add them
                            // to the library so post-processing can
                            // route each file to the correct series.
                            // Only runs on fresh grabs (existing
                            // grab_id skips the route-write path).
                            //
                            // Skip auto-expand when selective narrowing
                            // successfully applied — the user is
                            // explicitly targeting one sibling inside a
                            // megapack (e.g. Stardust Crusaders in a
                            // JoJo pack), so the other siblings' files
                            // are marked priority=0 in qBit and will
                            // never land. Creating ghost library rows
                            // for them would leave dangling entries
                            // with no imported files. The
                            // `kept.is_none()` fallback path
                            // (selective filter timed out → full
                            // download) still auto-expands because the
                            // whole pack is actually downloading.
                            let selective_narrowed = kept.is_some()
                                && (wants_selective
                                    || result
                                        .release_mapping
                                        .as_ref()
                                        .is_some_and(|mapping| mapping.bound_source().is_some()));
                            if result.is_batch
                                && !replayed
                                && !selective_narrowed
                                && let Some(grab_id) = grab_id
                            {
                                // Fire-and-forget so the HTTP handler
                                // doesn't block up to ~60s waiting on
                                // the client to discover metadata (see
                                // the `wait_for_files` call inside
                                // `auto_expand_library_from_pack`).
                                // Failures here only affect post-
                                // processing routing, which already
                                // falls back to the parent series.
                                let db_task = state.db.clone();
                                let qbit_task = qbit.clone();
                                let info_hash_task = effective_hash.clone();
                                let detail_task = detail.clone();
                                let ep_nums_task = ep_nums.clone();
                                let title_task = result.title.clone();
                                let grab_ctx_task = AutoExpandGrabContext {
                                    classification: incoming_classification.clone(),
                                    release_group: result.group.clone(),
                                    size_bytes: result.size_bytes,
                                };
                                tokio::spawn(async move {
                                    auto_expand_library_from_pack(
                                        &db_task,
                                        qbit_task,
                                        &info_hash_task,
                                        &detail_task,
                                        sid,
                                        &ep_nums_task,
                                        grab_id,
                                        &title_task,
                                        &grab_ctx_task,
                                    )
                                    .await;
                                });
                            }
                        }
                        logger::info(
                            &state.db,
                            LogCategory::Grab,
                            &format!("Grabbed: {}", result.title),
                            &format!(
                                "target={}, group={}, score={}, tier={}, batch={}{}{}{}",
                                label,
                                result.group,
                                result.score,
                                incoming_classification.label(),
                                result.is_batch,
                                selective_suffix,
                                if availability.result_protocol(&result)
                                    == crate::services::release_availability::Protocol::Torrent
                                {
                                    format!(", indexer_seeders={}", result.seeders)
                                } else {
                                    String::new()
                                },
                                crate::services::auto_search::MatchProvenance::log_suffix(
                                    result.match_provenance.as_ref()
                                )
                            ),
                        )
                        .await;
                        progress::emit(
                            "grab",
                            "success",
                            format!("Grabbed: {}", label),
                            Some(format!(
                                "{} [{}]",
                                result.title,
                                incoming_classification.label()
                            )),
                            false,
                        )
                        .await;
                    }
                    Err(e) => {
                        if used_batch_fallback {
                            logger::info(&state.db, LogCategory::Grab, "Batch fallback held", &e)
                                .await;
                            skipped.push(format!("{label}: batch fallback held: {e}"));
                            continue;
                        }
                        logger::error(
                            &state.db,
                            LogCategory::DownloadClient,
                            &format!("Failed to add torrent for {}", label),
                            &e,
                        )
                        .await;
                        return Err((axum::http::StatusCode::BAD_GATEWAY, e));
                    }
                }
                let queued_batch = result.is_batch;
                grabbed.push(auto_search::AutoSearchHit {
                    target_label: label.clone(),
                    release_title: result.title,
                    release_group: result.group,
                    quality_tier: incoming_classification.label(),
                    url,
                    score: result.score,
                });
                if is_backfill {
                    pack_covered.extend(backfill_episodes.iter().copied());
                }
                if queued_batch && allow_whole_batch {
                    logger::info(
                        &state.db,
                        LogCategory::AutoSearch,
                        "Season pack queued; stopping episode search",
                        "",
                    )
                    .await;
                    skipped.push(
                        "Season pack queued; skipped additional episode searches".to_string(),
                    );
                    break;
                }
            }
            None => {
                logger::debug(
                    &state.db,
                    LogCategory::AutoSearch,
                    &format!("{}: no matching release found", label),
                    "",
                )
                .await;
                if !batch_diagnostics.is_empty() {
                    choices.note_pack_holds(&batch_diagnostics);
                    logger::info(
                        &state.db,
                        LogCategory::AutoSearch,
                        &format!("{label}: batch fallback held"),
                        &batch_diagnostics.join(" | "),
                    )
                    .await;
                }
                if let Some(reason) = choices.fallback_hold.as_ref().or(source_hold.as_ref()) {
                    skipped.push(format!("{label}: {reason}"));
                } else if !choices.occupied.is_empty() {
                    skipped.push(format!(
                        "{label}: {SOURCE_ALREADY_PRESENT}; no eligible alternative found"
                    ));
                } else if choices.pack_numbering_held {
                    skipped.push(format!("{label}: {}", auto_search::PACK_NUMBERING_HOLD));
                } else if choices.fuzzy_titles.is_empty() {
                    skipped.push(format!("{}: no matching release found", label));
                } else {
                    skipped.push(format!(
                        "{label}: {}",
                        unverified_release_titles(&choices.fuzzy_titles)
                    ));
                    logger::info(
                        &state.db,
                        LogCategory::AutoSearch,
                        &format!(
                            "Skipped {} candidate(s) with unverified release identity for {}",
                            choices.fuzzy_titles.len(),
                            label
                        ),
                        &choices.fuzzy_titles.join(" | "),
                    )
                    .await;
                }
            }
        }
    }

    logger::info(
        &state.db,
        LogCategory::AutoSearch,
        &format!(
            "Auto search complete: {} grabbed, {} skipped",
            grabbed.len(),
            skipped.len()
        ),
        &format!("profile={}", cfg.quality_profile),
    )
    .await;

    Ok(auto_search::AutoSearchReport {
        notes,
        grabbed,
        skipped,
        quality_profile: cfg.quality_profile,
        cancelled: false,
    })
}

/// The on-disk episodes an auto-search may look for upgrades of: none
/// when the series' Upgrades switch is off (the daily sweep and RSS
/// honor the same switch), every file on disk for the Wanted page's
/// cutoff search, else the monitored ones.
fn upgrade_candidate_episodes<'a>(
    tracked: Option<&series::Series>,
    include_disk_upgrades: bool,
    existing_eps: &'a [i32],
    monitored_eps: &'a [i32],
) -> &'a [i32] {
    if tracked.is_some_and(|s| !s.allow_upgrades) {
        &[]
    } else if include_disk_upgrades {
        existing_eps
    } else {
        monitored_eps
    }
}

#[utoipa::path(
    post,
    path = "/api/series/{anilist_id}/auto-search",
    tag = "Library",
    summary = "Auto-search all episodes",
    description = "Automatically search and grab the best release for every monitored episode of a series.",
    params(
        ("anilist_id" = i64, Path, description = "AniList ID or internal series ID"),
    ),
    responses(
        (status = 200, description = "Auto-search report", body = auto_search::AutoSearchReport),
        (status = 502, description = "Metadata fetch failed"),
    ),
)]
pub async fn auto_search_series(
    State(state): State<AppState>,
    Path(request_id): Path<i64>,
    Query(q): Query<AutoSearchQuery>,
) -> Result<Json<auto_search::AutoSearchReport>, (axum::http::StatusCode, String)> {
    auto_search_series_with_retry(state, request_id, q, false).await
}

pub(crate) async fn auto_search_series_with_retry(
    state: AppState,
    request_id: i64,
    q: AutoSearchQuery,
    automatic_retry: bool,
) -> Result<Json<auto_search::AutoSearchReport>, (axum::http::StatusCode, String)> {
    search_series(state, request_id, q, automatic_retry, None).await
}

pub(crate) async fn auto_search_newly_added(
    state: AppState,
    tracked: &series::Series,
) -> Result<(), (axum::http::StatusCode, String)> {
    search_series(
        state,
        tracked.anilist_id,
        AutoSearchQuery {
            by: Some("anilist".into()),
            ..Default::default()
        },
        false,
        Some((tracked.id, tracked.anilist_id)),
    )
    .await
    .map(|_| ())
}

async fn search_series(
    state: AppState,
    request_id: i64,
    q: AutoSearchQuery,
    automatic_retry: bool,
    expected: Option<(i64, i64)>,
) -> Result<Json<auto_search::AutoSearchReport>, (axum::http::StatusCode, String)> {
    let progress_handle = match progress::sanitize_progress_id(q.progress_id.as_deref()) {
        Some(id) => Some(state.progress.register(id).await),
        None => None,
    };
    if let Some(h) = &progress_handle {
        h.emit("start", "info", "Preparing auto-search…", None, false)
            .await;
    }
    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .unwrap_or_default();

    let by_anilist = q.by_anilist();
    let (tracked_row, provider_id, detail) =
        resolve_series_context_by(&state.db, request_id, by_anilist)
            .await
            .map_err(|e| (axum::http::StatusCode::BAD_GATEWAY, e))?;
    if let Some(expected) = expected
        && tracked_row
            .as_ref()
            .is_none_or(|row| (row.id, row.anilist_id) != expected || row.monitor_mode == "none")
    {
        return Err((
            axum::http::StatusCode::CONFLICT,
            "The added release is no longer monitored.".into(),
        ));
    }

    let tracked = if let Some(row) = tracked_row {
        Some(row)
    } else {
        // AniList id first: a MAL id can name several AniList entries
        // (#292), and only a MAL-fallback row of it is this series.
        let by_anilist = series::get_by_anilist_id(&state.db, provider_id)
            .await
            .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        match (by_anilist, detail.id_mal) {
            (Some(row), _) => Some(row),
            (None, Some(mid)) => series::get_by_mal_id_for_entry(&state.db, provider_id, mid)
                .await
                .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?,
            (None, None) => None,
        }
    };
    let tracked = maybe_hydrate_cumulative_offset(&state.db, tracked, &detail).await;
    let cfg = if let Some(release) = &tracked {
        crate::services::language_preferences::effective_config(&state.db, &cfg, release.id)
            .await
            .map_err(|error| (axum::http::StatusCode::SERVICE_UNAVAILABLE, error))?
    } else {
        cfg
    };
    let folder_name = tracked
        .as_ref()
        .map(|s| s.folder_name.as_str())
        .unwrap_or_default();
    let existing_files = if let Some(series) = tracked.as_ref() {
        media::scan_series_folder(&cfg.media_root, series).await
    } else {
        Vec::new()
    };
    let existing_eps: Vec<i32> = existing_files.iter().flat_map(|f| f.episodes()).collect();

    let monitored_eps = if let Some((id, provider_id)) = expected {
        crate::services::recent_episodes::monitored_aired_episodes(&state.db, id, provider_id)
            .await
            .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .into_iter()
            .filter(|episode| !existing_eps.contains(episode))
            .collect()
    } else if let Some(ref tracked_series) = tracked {
        monitoring::get_monitored_episode_numbers(&state.db, tracked_series.id)
            .await
            .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    } else {
        Vec::new()
    };

    let mut targets = if expected.is_some() && monitored_eps.is_empty() {
        Vec::new()
    } else if tracked.is_some() {
        auto_search::build_monitored_targets(&detail, &existing_eps, &monitored_eps)
    } else {
        auto_search::build_missing_targets(&detail, &existing_eps)
    };

    // Also include upgrade targets: episodes on disk below the quality cutoff.
    let (cutoff_source, cutoff_is_remux, cutoff_is_bdmv) =
        crate::services::source::parse_cutoff_source(&cfg.cutoff_source);
    let cutoff_resolution = crate::services::source::Resolution::from_str(&cfg.cutoff_resolution);
    let quality_tags = if let Some(ref t) = tracked {
        episode_tags::get_for_series(&state.db, t.id)
            .await
            .unwrap_or_default()
    } else {
        std::collections::HashMap::new()
    };
    let upgrade_candidates = upgrade_candidate_episodes(
        tracked.as_ref(),
        q.include_disk_upgrades,
        &existing_eps,
        &monitored_eps,
    );
    let requirements = crate::services::media_requirements::Policy::from_config(&cfg);
    let observed = if requirements.enabled {
        crate::services::post_processing::content_guard::observe_for_search(
            &state.db,
            &cfg,
            folder_name,
            &existing_files,
            upgrade_candidates,
        )
        .await
    } else {
        Default::default()
    };
    let upgrade_targets = if requirements.enabled {
        auto_search::build_requirements_upgrade_targets(
            &existing_files,
            upgrade_candidates,
            &quality_tags,
            &requirements,
            &observed.files,
        )
    } else {
        auto_search::build_upgrade_targets(
            &existing_files,
            upgrade_candidates,
            cutoff_source,
            cutoff_resolution,
            cutoff_is_remux,
            cutoff_is_bdmv,
            &quality_tags,
        )
    };
    // Merge upgrade targets (avoid duplicates with missing targets).
    let existing_target_eps: std::collections::HashSet<i32> = targets
        .iter()
        .filter_map(|t| match t {
            auto_search::SearchTarget::Episode(n) => Some(*n),
            _ => None,
        })
        .collect();
    for (target, _) in &upgrade_targets {
        if let auto_search::SearchTarget::Episode(n) = target
            && !existing_target_eps.contains(n)
        {
            targets.push(target.clone());
        }
    }

    let target_summary = if targets.len() <= 5 {
        targets
            .iter()
            .map(auto_search::target_label)
            .collect::<Vec<_>>()
            .join(", ")
    } else {
        format!("{} targets", targets.len())
    };
    let upgrade_count = upgrade_targets.len();
    let title_for_log = if !detail.title_english.is_empty() {
        &detail.title_english
    } else {
        &detail.title_romaji
    };
    logger::debug(
        &state.db,
        LogCategory::AutoSearch,
        &format!("Missing targets for {}: {}", title_for_log, target_summary),
        &format!(
            "on_disk={}, monitored={}, upgradeable={}, total={:?}",
            existing_eps.len(),
            monitored_eps.len(),
            upgrade_count,
            detail.episodes
        ),
    )
    .await;
    let series_id_for_grab = tracked.as_ref().map(|s| s.id);
    // What the search task needs to judge an upgrade: the existing
    // classification per target, plus the tag rows and disk files the
    // policy gate reads the revision, group, and score from.
    let upgrades = UpgradeContext {
        recent_demand: None,
        recovery_responses: None,
        pack_timeouts: None,
        check_finished_pack: false,
        repeat_check: false,
        added_release: expected,
        automatic_retry,
        duplicate: None,
        classifications: upgrade_targets
            .into_iter()
            .filter_map(|(t, classification)| match t {
                auto_search::SearchTarget::Episode(n) => Some((n, classification)),
                _ => None,
            })
            .collect(),
        quality_tags,
        disk_files: existing_files,
        observed,
        requirements_loaded: requirements.enabled,
    };
    // Spawn as an independent task so the grab completes even if the client
    // disconnects. The spawned future is wrapped in `progress::scope` when a
    // progress handle was registered, so deep callees inside the search
    // pipeline can `progress::emit` into the toast without threading the
    // handle through every signature.
    let state_clone = state.clone();
    let progress_for_task = progress_handle.clone();
    let handle = shutdown::spawn(progress::run_with_progress(progress_for_task, async move {
        let (result, evidence) =
            auto_search::evidence::capture(run_auto_search_targets_with_upgrades(
                &state_clone,
                request_id,
                by_anilist,
                targets,
                expected.is_none(),
                series_id_for_grab,
                upgrades,
            ))
            .await;
        record_search_activity(&state_clone.db, series_id_for_grab, None, evidence, &result).await;
        emit_auto_search_terminal(&result).await;
        result
    }));
    let report = handle.await.map_err(|e| {
        (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!("Search task failed: {}", e),
        )
    })??;
    Ok(Json(report))
}

#[utoipa::path(
    post,
    path = "/api/series/{anilist_id}/auto-search/{episode_number}",
    tag = "Library",
    summary = "Auto-search single episode",
    description = "Automatically search and grab the best release for a specific episode.",
    params(
        ("anilist_id" = i64, Path, description = "AniList ID or internal series ID"),
        ("episode_number" = i32, Path, description = "Episode number"),
    ),
    responses(
        (status = 200, description = "Auto-search report", body = auto_search::AutoSearchReport),
        (status = 400, description = "Invalid episode for media type"),
        (status = 502, description = "Metadata fetch failed"),
    ),
)]
pub async fn auto_search_episode(
    State(state): State<AppState>,
    Path((request_id, episode_number)): Path<(i64, i32)>,
    Query(q): Query<AutoSearchQuery>,
) -> Result<Json<auto_search::AutoSearchReport>, (axum::http::StatusCode, String)> {
    let progress_handle = match progress::sanitize_progress_id(q.progress_id.as_deref()) {
        Some(id) => Some(state.progress.register(id).await),
        None => None,
    };
    if let Some(h) = &progress_handle {
        h.emit(
            "start",
            "info",
            format!("Searching episode {}…", episode_number),
            None,
            false,
        )
        .await;
    }
    let by_anilist = q.by_anilist();
    let (tracked_row, _, detail) = resolve_series_context_by(&state.db, request_id, by_anilist)
        .await
        .map_err(|e| (axum::http::StatusCode::BAD_GATEWAY, e))?;

    let series_id_for_grab: Option<i64> = tracked_row.as_ref().map(|s| s.id);

    if let Some(_tracked) = tracked_row {
        // Monitoring status does not block manual episode searches.
    } else if matches!(detail.format.as_str(), "MOVIE" | "SPECIAL" | "OVA" | "ONA")
        && episode_number != 1
    {
        return Err((
            axum::http::StatusCode::BAD_REQUEST,
            "Single-entry media can only search episode 1".to_string(),
        ));
    }

    logger::debug(
        &state.db,
        LogCategory::AutoSearch,
        &format!(
            "Episode search: series_ref={}, episode={}",
            request_id, episode_number
        ),
        "allow_batch=false",
    )
    .await;
    // Collapse to Single for single-entry media so movie/OVA/special
    // release titles (which don't carry episode numbers) aren't filtered
    // out by the Episode(n) matching rules.
    let target = auto_search::SearchTarget::for_episode(&detail, episode_number);

    // Spawn as an independent task so the grab completes even if the client
    // disconnects. The spawn is wrapped in `progress::run_with_progress`
    // when a progress handle was registered above so deep callees can emit
    // into the user's sticky toast without threading the handle down.
    let state_clone = state.clone();
    let progress_for_task = progress_handle.clone();
    let handle = shutdown::spawn(progress::run_with_progress(progress_for_task, async move {
        let (result, evidence) =
            auto_search::evidence::capture(run_auto_search_targets_with_upgrades(
                &state_clone,
                request_id,
                by_anilist,
                vec![target],
                false,
                series_id_for_grab,
                UpgradeContext::default(),
            ))
            .await;
        record_search_activity(
            &state_clone.db,
            series_id_for_grab,
            Some(episode_number),
            evidence,
            &result,
        )
        .await;
        emit_auto_search_terminal(&result).await;
        result
    }));
    let report = handle.await.map_err(|e| {
        (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!("Search task failed: {}", e),
        )
    })??;
    Ok(Json(report))
}

#[cfg(test)]
mod upgrade_candidate_tests {
    use super::*;

    fn tracked(allow_upgrades: bool) -> series::Series {
        series::Series {
            is_adult: false,
            id: 1,
            anilist_id: 101,
            mal_id: None,
            title: "Show".to_string(),
            title_romaji: String::new(),
            title_english: String::new(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "TV".to_string(),
            status: "RELEASING".to_string(),
            episodes: Some(12),
            season_year: None,
            end_year: None,
            folder_name: "Show".to_string(),
            monitor_mode: "all".to_string(),
            allow_upgrades,
            allow_pt_upgrades: false,
            custom_query_tokens: String::new(),
            restrict_to_uploader: String::new(),
            alternate_titles: String::new(),
            cumulative_prior_episodes: 0,
            monitor_mode_manual_override: false,
            user_score: None,
            added_at: String::new(),
        }
    }

    #[test]
    fn the_series_upgrades_switch_leaves_no_upgrade_candidates() {
        let on_disk = [1, 2, 3];
        let monitored = [2, 3];
        let on = tracked(true);
        let off = tracked(false);
        assert_eq!(
            upgrade_candidate_episodes(Some(&on), false, &on_disk, &monitored),
            [2, 3]
        );
        assert_eq!(
            upgrade_candidate_episodes(Some(&on), true, &on_disk, &monitored),
            [1, 2, 3]
        );
        for include_disk in [false, true] {
            assert!(
                upgrade_candidate_episodes(Some(&off), include_disk, &on_disk, &monitored)
                    .is_empty()
            );
        }
    }
}
