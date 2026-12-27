//! Search again after a download failed: Sonarr's
//! `RedownloadFailedDownloadService`.
//!
//! Sonarr fires it from the download-failed event, which only the
//! client's own failure report (or the user's mark-as-failed) raises;
//! ordinary import failures stay out of this immediate retry path. Scheduled
//! recovery can retry a stalled import after its exact source is retired.
//! A probed source that conclusively fails the
//! configured media minimum can try another release, under the same
//! setting and an episode-level failure budget. The misgrab sweep has its own gate.
//!
//! NZBGet COPY is a discard. Its committed receipt excludes just that
//! listing and can start a bounded retry for one still-wanted episode.
//!
//! The failed row is already the blocklist entry, so the search cannot
//! pick the same release again; [`LOOP_BREAKER`] keeps a series whose
//! every grab fails in the client from searching forever.

use crate::AppState;
use crate::models::log::LogCategory;
use crate::models::{
    config, episode_tags, grabbed_torrents, grabbed_torrents::GrabbedTorrent, metadata_cache,
    monitoring, series,
};
use crate::services::{auto_search, logger, media};

pub(crate) const REPLACEMENT_FINISHED: &str = "Replacement search finished";

mod duplicate;
pub(crate) use duplicate::CopyRetry;

pub(crate) enum Retry {
    Failure,
    Duplicate(Box<CopyRetry>),
}

pub(crate) async fn after_nzbget_duplicate(state: &AppState, grab: &GrabbedTorrent) -> bool {
    let [episode] = grab.episode_numbers.as_slice() else {
        return false;
    };
    if grab.is_batch || *episode <= 0 {
        return false;
    }
    let retry = match CopyRetry::capture(state, grab.id, grab.series_id, *episode).await {
        Ok(retry) => retry,
        Err(reason) => {
            logger::info(
                &state.db,
                LogCategory::AutoSearch,
                "NZBGet duplicate retry held",
                &format!(
                    "series_id={}, episode={}, grab_id={}, reason={reason}",
                    grab.series_id, episode, grab.id
                ),
            )
            .await;
            return false;
        }
    };
    search_replacement_with_retry(
        state,
        grab,
        "an NZBGet duplicate",
        Some(Retry::Duplicate(Box::new(retry))),
    )
    .await;
    true
}

/// Failed grabs within [`WINDOW_HOURS`] before pacing starts. General failures
/// count per series and verified media failures count per episode.
pub const LOOP_BREAKER: i64 = 3;
pub const WINDOW_HOURS: i64 = 24;

/// `grabbed_torrents.failure_reason` for a grab the download client
/// reported as failed (error state, missing files).
pub const CLIENT_ERROR_REASON: &str = "client_error";

/// Why the re-search did not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skip {
    Disabled,
    LoopBreaker(i64),
}

/// The decision on its own, for tests: the setting, then the loop
/// breaker.
pub fn decide(enabled: bool, recent_failures: i64) -> Result<(), Skip> {
    if !enabled {
        return Err(Skip::Disabled);
    }
    if recent_failures >= LOOP_BREAKER {
        return Err(Skip::LoopBreaker(recent_failures));
    }
    Ok(())
}

/// Search for a replacement after `grab` failed in the download
/// client. `why` is the short cause for the log lines ("a download
/// client error"). Honors `config.auto_redownload_failed` and the loop
/// breaker; the caller has already failed the grab, so the blocklist
/// holds the release.
pub async fn after_failed_download(state: &AppState, grab: &GrabbedTorrent, why: &str) {
    let _ = after_failure(state, grab, why).await;
}

/// Retry one automatically acquired episode whose actual source failed its
/// configured minimum. An explicit replacement request, a batch or changed
/// user intent must never turn into a new automatic acquisition here.
pub async fn after_requirements_rejected(state: &AppState, grab: &GrabbedTorrent) -> bool {
    if grab.is_batch || grab.episode_numbers.len() != 1 || grab.episode_numbers[0] <= 0 {
        return false;
    }
    if !matches!(
        grabbed_torrents::get_replacement_episode(&state.db, grab.id).await,
        Ok(None)
    ) {
        return false;
    }
    // This row may have been cancelled, reactivated or superseded since the
    // import began. Only the exact, durably blocklisted failure may re-search.
    let current_failure: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM grabbed_torrents WHERE id=? AND series_id=? \
         AND hash=? AND torrent_name=? AND state='failed' AND failure_reason=?)",
    )
    .bind(grab.id)
    .bind(grab.series_id)
    .bind(&grab.hash)
    .bind(&grab.torrent_name)
    .bind(crate::services::post_processing::REQUIREMENTS_REJECTED_REASON)
    .fetch_one(&state.db)
    .await
    .unwrap_or(false);
    if !current_failure {
        return false;
    }
    let Some(series) = series::get_by_id(&state.db, grab.series_id)
        .await
        .ok()
        .flatten()
    else {
        return false;
    };
    let Ok(Some(cfg)) = config::get_config(&state.db).await else {
        return false;
    };
    if !cfg.media_requirements_enabled {
        return false;
    }
    let ep = grab.episode_numbers[0];
    let Ok(tags) = episode_tags::get_for_series(&state.db, grab.series_id).await else {
        return false;
    };
    if tags
        .get(&ep)
        .is_some_and(|tag| tag.manual_override || tag.state == "grabbed")
    {
        return false;
    }
    let Ok(pending) = grabbed_torrents::get_all_pending(&state.db).await else {
        return false;
    };
    if pending
        .iter()
        .any(|other| other.series_id == grab.series_id && other.episode_numbers.contains(&ep))
    {
        return false;
    }
    let selecting_replacement =
        crate::models::pending_grabs::has_selection_for_series(&state.db, grab.series_id)
            .await
            .unwrap_or(true);
    if selecting_replacement {
        return false;
    }
    let Ok(files) = media::scan_series_folder_checked(&cfg.media_root, &series).await else {
        return false;
    };
    let on_disk = files
        .iter()
        .any(|file| file.is_own_season() && file.holds(ep));
    if on_disk {
        // Quality upgrades intentionally include existing episodes under the
        // default future monitoring mode. The title's fresh opt-in controls it.
        if !series.allow_upgrades {
            return false;
        }
    } else if !monitoring::get_monitored_episode_numbers(&state.db, grab.series_id)
        .await
        .is_ok_and(|episodes| episodes.contains(&ep))
    {
        return false;
    }
    // The scheduled paths own the hourly trial once the initial episode
    // budget is spent. This immediate path still retries the earlier failures.
    if !matches!(
        crate::services::recent_episodes::retry_allowed(&state.db, &cfg, grab.series_id, ep).await,
        Ok(false)
    ) {
        return false;
    }
    after_failure(state, grab, "a verified media-requirement rejection").await
}

async fn after_failure(state: &AppState, grab: &GrabbedTorrent, why: &str) -> bool {
    // Both reads fail closed: a database hiccup must not turn into an
    // unbounded run of searches.
    let enabled = config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .map(|c| c.auto_redownload_failed)
        .unwrap_or(false);
    let on_hold = crate::services::recent_episodes::release_on_hold(&state.db, grab.series_id)
        .await
        .unwrap_or(true);
    match decide(enabled, if on_hold { LOOP_BREAKER } else { 0 }) {
        Ok(()) => {
            search_replacement_with_retry(state, grab, why, Some(Retry::Failure)).await;
            true
        }
        Err(Skip::Disabled) => {
            logger::debug(
                &state.db,
                LogCategory::AutoSearch,
                &format!(
                    "Not re-searching after {} for '{}': automatic re-search is off",
                    why, grab.torrent_name
                ),
                "",
            )
            .await;
            false
        }
        Err(Skip::LoopBreaker(n)) => {
            logger::warn(
                &state.db,
                LogCategory::AutoSearch,
                &format!(
                    "Not re-searching after {} for '{}': at least {} download failures for this series in {}h",
                    why, grab.torrent_name, n, WINDOW_HOURS
                ),
                "the series needs a look; check the download client and the configured indexers",
            )
            .await;
            false
        }
    }
}

/// Take a failed download out of the client, the way Sonarr's
/// "Remove Failed" does: the grab is blocklisted and a replacement is
/// coming, so the broken item only wastes space. Torrents under seed
/// rules stay (`respects_seed_rules`); usenet jobs go too. Failures
/// are logged and never block the re-search.
pub async fn remove_failed_from_client(state: &AppState, grab: &GrabbedTorrent) {
    // Sonarr's per-client "Remove Failed Downloads" (default on). A
    // legacy grab with no stamped client follows the default.
    let switch_on = match grab.download_client_id {
        Some(id) => crate::models::download_clients::get_by_id(&state.db, id)
            .await
            .ok()
            .flatten()
            .is_none_or(|row| row.remove_failed),
        None => true,
    };
    if !switch_on {
        logger::info(
            &state.db,
            LogCategory::DownloadClient,
            &format!(
                "Keeping failed download '{}' in the client (remove failed downloads is off for it)",
                grab.torrent_name
            ),
            &grab.hash,
        )
        .await;
        return;
    }
    let Some(client) = state
        .resolve_grab_client(grab.download_client_id, &grab.hash)
        .await
    else {
        return;
    };
    let _config_guard = crate::handlers::settings::CONFIG_WRITE_LOCK.lock().await;
    if crate::services::seed_policy::retain_rejected_source(state, grab, &client).await {
        return;
    }
    if client.protocol() != "usenet"
        && grabbed_torrents::respects_seed_rules(&state.db, &grab.hash).await
    {
        logger::info(
            &state.db,
            LogCategory::DownloadClient,
            &format!(
                "Keeping failed download '{}' in the client (respect_seed_rules)",
                grab.torrent_name
            ),
            &grab.hash,
        )
        .await;
        return;
    }
    if let Err(e) = client.delete(&grab.hash, true).await {
        logger::warn(
            &state.db,
            LogCategory::DownloadClient,
            &format!(
                "Failed to remove failed download '{}' from the client",
                grab.torrent_name
            ),
            &e,
        )
        .await;
    }
}

/// The search itself, detached: one episode gets an episode search,
/// anything else the series' auto-search (which covers every missing
/// monitored episode, Sonarr's season search included). Shared with the
/// misgrab sweep, which gates it on its own counter.
pub async fn search_replacement(state: &AppState, grab: &GrabbedTorrent, why: &str) {
    search_replacement_with_retry(state, grab, why, None).await;
}

async fn search_replacement_with_retry(
    state: &AppState,
    grab: &GrabbedTorrent,
    why: &str,
    retry: Option<Retry>,
) {
    let Some(series_row) = series::get_by_id(&state.db, grab.series_id)
        .await
        .ok()
        .flatten()
    else {
        return;
    };
    // The library id, never the AniList id: both search entry points
    // read an id as an internal one first, so an AniList id searched
    // whichever series had that internal id (Cowboy Bebop is AniList
    // 1) and bound what it found to this series as a fresh misgrab.
    let series_id = series_row.id;
    let single_episode = if !grab.is_batch && grab.episode_numbers.len() == 1 {
        Some(grab.episode_numbers[0])
    } else {
        None
    };
    let title = grab.torrent_name.clone();
    let why = why.to_string();
    let state = state.clone();
    crate::services::shutdown::spawn(async move {
        use crate::handlers::library::search::{
            AutoSearchQuery, auto_search_series_with_retry, run_auto_search_targets,
            run_failed_download_search,
        };
        let outcome = match single_episode {
            Some(ep) => {
                let target = match metadata_cache::get_by_series_id(&state.db, series_id).await {
                    Ok(Some(cached)) => auto_search::SearchTarget::for_episode(&cached.detail, ep),
                    _ => auto_search::SearchTarget::Episode(ep),
                };
                let (result, search) = auto_search::evidence::capture(async {
                    if let Some(retry) = retry {
                        run_failed_download_search(&state, series_id, target, retry).await
                    } else {
                        run_auto_search_targets(
                            &state,
                            series_id,
                            vec![target],
                            false,
                            Some(series_id),
                        )
                        .await
                    }
                })
                .await;
                // Keep replacement attempts distinct from scheduled checks.
                // In particular they must never advance the recovery cooldown.
                let (outcome, reason) = match &result {
                    Ok(r) if !r.grabbed.is_empty() => {
                        ("queued", "Queued a replacement after a failed download")
                    }
                    Ok(r) if r.cancelled => ("stopped", "Stopped the replacement search"),
                    Ok(_) => ("held", "No replacement was queued"),
                    Err(_) => ("error", "The replacement search failed"),
                };
                let mut event = crate::models::library_activity::Event::new(
                    format!("replacement-search:{series_id}:{}", rand::random::<u64>()),
                    REPLACEMENT_FINISHED,
                    Some(series_id),
                    &series_row.title,
                    reason,
                );
                event.provider_id = Some(series_row.anilist_id);
                event.detail =
                    serde_json::json!({"episode":ep,"outcome":outcome,"search":search}).to_string();
                crate::models::library_activity::append(&state.db, event).await;
                result.map(|r| r.grabbed.len())
            }
            None => auto_search_series_with_retry(
                state.clone(),
                series_id,
                AutoSearchQuery::default(),
                retry.is_some(),
            )
            .await
            .map(|json| json.0.grabbed.len()),
        };
        match outcome {
            Ok(n) => {
                logger::info(
                    &state.db,
                    LogCategory::AutoSearch,
                    &format!(
                        "Re-search after {} for '{}' grabbed {} release(s)",
                        why, title, n
                    ),
                    &format!("series_id={series_id}"),
                )
                .await
            }
            Err((_, e)) => {
                logger::warn(
                    &state.db,
                    LogCategory::AutoSearch,
                    &format!("Re-search after {} for '{}' failed", why, title),
                    &e,
                )
                .await
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decide_honors_the_setting_then_the_loop_breaker() {
        assert_eq!(decide(false, 0), Err(Skip::Disabled));
        assert_eq!(decide(true, 0), Ok(()));
        assert_eq!(decide(true, LOOP_BREAKER - 1), Ok(()));
        assert_eq!(
            decide(true, LOOP_BREAKER),
            Err(Skip::LoopBreaker(LOOP_BREAKER))
        );
        assert_eq!(decide(false, LOOP_BREAKER), Err(Skip::Disabled));
    }
}
