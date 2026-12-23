//! Recycle bin page + JSON endpoints (#123).
//!
//! `GET /library/recycle` lists every entry grouped by date bucket with
//! Restore / Delete-now actions and an Empty button; the three `POST
//! /api/library/recycle/...` endpoints back those buttons. All filesystem
//! work lives in `services::recycle`; this module only shapes it for the
//! template and maps outcomes to HTTP.

mod assessment;
mod comparison;
#[cfg(test)]
mod decision_tests;
mod history;
mod library;
pub use comparison::compare;

use askama::Template;
use axum::{
    Json,
    extract::{Path, Query, State},
    response::{Html, IntoResponse, Response},
};
use chrono::{Duration, NaiveDate, Utc};
use serde::Deserialize;

use crate::AppState;
use crate::models::{config, log::LogCategory, series};
use crate::services::media_info;
use crate::services::recycle::{self, RecycleEntry, RecycleKind, RestoreOutcome};
use crate::services::{logger, media};
use assessment::{Assessment, Check};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

#[derive(Template)]
#[template(path = "recycle.html")]
struct RecycleTemplate {
    page: String,
    title_language: String,
    /// `recycle_bin_path` is non-empty.
    enabled: bool,
    /// The bin is configured but not writable right now, so deletes are
    /// being refused (live probe, see `services::recycle::check_unwritable`).
    unwritable: bool,
    bin_path: String,
    groups: Vec<DateGroup>,
    total_entries: usize,
    total_size: String,
    filtered: bool,
    filter_title: String,
    manual_only: bool,
    filters: Vec<(&'static str, &'static str, usize)>,
    filter_series: String,
    filter_from: String,
    filter_to: String,
    /// Non-empty when listing the bin failed (permission, IO).
    load_error: String,
}

struct DateGroup {
    date: String,
    entries: Vec<EntryView>,
}

struct EntryView {
    entry_id: String,
    series_title: String,
    series_key: String,
    /// `S01E07` for an episode, or "Entire series folder".
    label: String,
    kind_is_folder: bool,
    reason: String,
    inferred: bool,
    category: &'static str,
    verdict: &'static str,
    guidance: String,
    note: String,
    original_path: String,
    /// Unix seconds; rendered relative by base.js's `data-ts` hook.
    recycled_at: i64,
    size: String,
    size_bytes: u64,
    purge_in: String,
}

#[derive(Deserialize, Default)]
pub struct RecycleQuery {
    #[serde(default)]
    series: String,
    #[serde(default)]
    q: String,
    #[serde(default)]
    from: String,
    #[serde(default)]
    to: String,
}

fn entry_label(entry: &RecycleEntry) -> String {
    match entry.manifest.kind {
        RecycleKind::SeriesFolder => "Entire series folder".to_string(),
        RecycleKind::Episode => {
            let name = std::path::Path::new(&entry.manifest.original_path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            match media::parse_library_episode_span(&name.to_lowercase()) {
                Some(span) => match span.season {
                    Some(season) => format!("S{season:02}{}", span.label()),
                    None => span.label(),
                },
                None => name,
            }
        }
    }
}

fn purge_in(date: &str, age_days: i64, today: NaiveDate) -> String {
    if age_days <= 0 {
        return "never (manual only)".to_string();
    }
    let Ok(bucket) = NaiveDate::parse_from_str(date, "%Y-%m-%d") else {
        return String::new();
    };
    // `purge_old` drops a bucket once `today - bucket > age_days`, i.e.
    // on the first cleanup tick of `bucket + age_days + 1`.
    let purge_day = bucket + Duration::days(age_days + 1);
    let left = (purge_day - today).num_days();
    if left <= 0 {
        "next cleanup".to_string()
    } else if left == 1 {
        "in 1 day".to_string()
    } else {
        format!("in {left} days")
    }
}

pub async fn page(State(state): State<AppState>, Query(q): Query<RecycleQuery>) -> Html<String> {
    let cfg = config::get_config(&state.db).await.ok().flatten();
    let title_language = cfg
        .as_ref()
        .map(|c| c.title_language.clone())
        .unwrap_or_else(|| "english".to_string());
    let bin_path = cfg
        .as_ref()
        .map(|c| c.recycle_bin_path.clone())
        .unwrap_or_default();
    let age_days = cfg.as_ref().map(|c| c.recycle_bin_age_days).unwrap_or(14);
    let enabled = !bin_path.trim().is_empty();

    let (all_entries, load_error) = if enabled {
        match recycle::list_entries(&bin_path).await {
            Ok(v) => (v, String::new()),
            Err(e) => (Vec::new(), e),
        }
    } else {
        (Vec::new(), String::new())
    };

    let title = q.q.trim().to_lowercase();
    let filter_series_id: Option<i64> = q.series.trim().parse().ok();
    let from = q.from.trim().to_string();
    let to = q.to.trim().to_string();
    let today = Utc::now().date_naive();

    let mut groups: Vec<DateGroup> = Vec::new();
    let mut total_entries = 0usize;
    let mut total_bytes = 0u64;
    let filtered =
        !title.is_empty() || !q.series.trim().is_empty() || !from.is_empty() || !to.is_empty();
    let history = history::load(&state.db, &all_entries).await;
    let entries: Vec<_> = all_entries
        .into_iter()
        .filter(|e| {
            filter_series_id.is_none_or(|sid| e.manifest.series_id == Some(sid))
                && (from.is_empty() || e.date >= from)
                && (to.is_empty() || e.date <= to)
                && (title.is_empty() || e.manifest.series_title.to_lowercase().contains(&title))
        })
        .collect();
    let current = match &cfg {
        Some(config) => library::lookup(&state.db, config, &entries).await,
        None => HashMap::new(),
    };
    let facts = cached_facts(&state.db, &current).await;
    let mut filters = vec![
        ("all", "All", entries.len()),
        ("check", "Needs attention", 0),
        ("unknown", "Unverified", 0),
        ("meets", "Meets minimum", 0),
        ("folder", "Folders", 0),
    ];
    for entry in &entries {
        total_entries += 1;
        total_bytes += entry.manifest.size_bytes;
        let recorded = history.get(&entry.entry_id);
        let live = current.get(&entry.entry_id);
        let info = live
            .and_then(|v| v.path.as_ref().ok())
            .and_then(|path| facts.get(path));
        let (category, verdict, guidance) = summary(entry, live, info);
        for (key, _, n) in &mut filters {
            if *key == category {
                *n += 1;
            }
        }
        let view = EntryView {
            series_key: entry
                .manifest
                .series_id
                .map(|n| n.to_string())
                .unwrap_or_default(),
            category,
            verdict,
            guidance,
            reason: recorded
                .map(|h| h.reason.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("Reason not recorded")
                .to_string(),
            inferred: recorded.is_some_and(|h| h.inferred),
            note: recorded.map(|h| h.note.clone()).unwrap_or_default(),
            entry_id: entry.entry_id.clone(),
            series_title: if entry.manifest.series_title.is_empty() {
                "(unknown series)".to_string()
            } else {
                entry.manifest.series_title.clone()
            },
            label: entry_label(entry),
            kind_is_folder: entry.manifest.kind == RecycleKind::SeriesFolder,
            original_path: entry.manifest.original_path.clone(),
            recycled_at: entry.manifest.recycled_at,
            size: recycle::human_bytes(entry.manifest.size_bytes),
            size_bytes: entry.manifest.size_bytes,
            purge_in: purge_in(&entry.date, age_days, today),
        };
        match groups.last_mut() {
            Some(g) if g.date == entry.date => g.entries.push(view),
            _ => groups.push(DateGroup {
                date: entry.date.clone(),
                entries: vec![view],
            }),
        }
    }
    // Newest bucket first; entries inside a bucket are already newest
    // first from `list_entries`.
    groups.sort_by(|a, b| b.date.cmp(&a.date));

    let template = RecycleTemplate {
        page: "library".to_string(),
        title_language,
        enabled,
        unwritable: recycle::check_unwritable(&bin_path).await,
        bin_path,
        groups,
        total_entries,
        total_size: recycle::human_bytes(total_bytes),
        filters,
        filtered,
        manual_only: age_days <= 0,
        filter_title: q.q.trim().to_owned(),
        filter_series: q.series.trim().to_string(),
        filter_from: from,
        filter_to: to,
        load_error,
    };
    Html(template.render().unwrap_or_default())
}

// Browsing never launches a probe. Opening Compare inspects only that pair.
async fn cached_facts(
    db: &sqlx::SqlitePool,
    current: &HashMap<String, library::Current>,
) -> HashMap<PathBuf, media_info::MediaInfo> {
    let paths: HashSet<_> = current
        .values()
        .filter_map(|v| v.path.as_ref().ok().cloned())
        .collect();
    let names: Vec<_> = paths.iter().filter_map(|p| p.to_str()).collect();
    let Ok(probes) = crate::models::media_probe_cache::get_many(db, &names).await else {
        return HashMap::new();
    };
    media_info::inspect_cached_batch(paths.into_iter().collect(), std::sync::Arc::new(probes)).await
}

fn summary(
    entry: &RecycleEntry,
    current: Option<&library::Current>,
    info: Option<&media_info::MediaInfo>,
) -> (&'static str, &'static str, String) {
    if entry.manifest.kind == RecycleKind::SeriesFolder {
        return (
            "folder",
            "Entire folder",
            "Restore puts the whole folder back. It does not re-add the release to Ryokan.".into(),
        );
    }
    let Some(current) = current else {
        return (
            "unknown",
            "Unverified",
            "The original release could not be checked.".into(),
        );
    };
    if let Err(reason) = &current.path {
        return (
            "check",
            "No confirmed copy",
            format!("{reason} Keep this copy until you check the library."),
        );
    }
    let Some(info) = info else {
        return (
            "unknown",
            "Copy found",
            "Open Compare files to check the library tracks and quality.".into(),
        );
    };
    let status = Assessment::new(current.policy.as_ref(), Some(info));
    let category = match status.check {
        Check::Target | Check::Minimum => "meets",
        Check::Fails => "check",
        Check::Unknown | Check::Off => "unknown",
    };
    let facts = crate::handlers::edition_review::FileFacts::from_info(info);
    let mut description = format!(
        "{} · Audio – {} · Subtitles – {}",
        facts.quality, facts.audio, facts.subtitles
    );
    if status.check != Check::Target {
        description.push_str(" · ");
        description.push_str(&status.detail);
    }
    (category, status.label(), description)
}

fn json_err(status: axum::http::StatusCode, msg: &str) -> Response {
    (
        status,
        Json(serde_json::json!({ "ok": false, "message": msg })),
    )
        .into_response()
}

fn status_for(err: &str) -> axum::http::StatusCode {
    if err.contains("not found") {
        axum::http::StatusCode::NOT_FOUND
    } else if err.contains("invalid recycle entry id") {
        axum::http::StatusCode::BAD_REQUEST
    } else {
        axum::http::StatusCode::INTERNAL_SERVER_ERROR
    }
}

/// `(recycle_bin_path, media_root)` or the 400 to return when no bin is
/// configured.
async fn bin_path(state: &AppState) -> Result<(String, String), Box<Response>> {
    let (bin, media_root) = config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .map(|c| (c.recycle_bin_path, c.media_root))
        .unwrap_or_default();
    if bin.trim().is_empty() {
        return Err(Box::new(json_err(
            axum::http::StatusCode::BAD_REQUEST,
            "Recycle bin is not configured",
        )));
    }
    Ok((bin, media_root))
}

/// After an episode file is back on disk, undo the delete's DB side:
/// the quality tag was cleared and the grab history flipped to
/// `removed`, so the row would keep reading "removed" with the file
/// sitting right there. Re-running the reclassify core re-tags the file
/// and records a fresh `completed` history row; a pinned (manual
/// override) row just gets its state back. Best-effort: the restore
/// itself already succeeded, so failures here only log.
async fn retag_restored_episode(
    state: &AppState,
    release: &series::Series,
    media_root: &str,
    final_path: &std::path::Path,
) {
    let series_id = release.id;
    let span = if release.format.eq_ignore_ascii_case("MOVIE") {
        let root = std::path::Path::new(media_root);
        if !media::valid_library_location(root, &release.folder_name) {
            return;
        }
        let Ok(root) = tokio::fs::canonicalize(root.join(&release.folder_name)).await else {
            return;
        };
        let path = final_path.to_owned();
        let folder = media::LibraryFolder::from(release);
        tokio::task::spawn_blocking(move || {
            media::parse_tracked_episode_file(&path, &root, &folder).map(|f| f.span())
        })
        .await
        .ok()
        .flatten()
    } else {
        final_path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| media::parse_library_episode_span(&name.to_lowercase()))
    };
    let Some(span) = span else {
        return;
    };
    let episode_number = span.first;
    // The reclassify core finds the file by any episode it holds and
    // re-tags every one of them (issue #246).
    match crate::handlers::library::crud::reclassify_on_disk_episode(
        state,
        series_id,
        episode_number,
    )
    .await
    {
        Ok(_) => {}
        Err((axum::http::StatusCode::CONFLICT, _)) => {
            // Pinned via manual override: the tag row survived the delete
            // with a blank state. Restore the state without touching the
            // pin.
            let held: Vec<i32> = span.episodes().collect();
            let _ = crate::models::episode_tags::mark_completed(&state.db, series_id, &held).await;
        }
        Err((_, e)) => {
            logger::warn(
                &state.db,
                LogCategory::Library,
                &format!(
                    "Restored episode {} but could not re-tag it; run Reclassify on the episode",
                    episode_number
                ),
                &e,
            )
            .await;
        }
    }
}

/// Best-effort Jellyfin rescan so a restored folder or file shows up
/// without waiting for the next library refresh.
async fn nudge_jellyfin(state: &AppState) {
    let jelly = state.jellyfin.read().await.clone();
    if let Some(j) = jelly {
        let _ = j.refresh_library().await;
    }
}

/// `POST /api/library/recycle/{entry_id}/restore`
#[utoipa::path(
    post,
    path = "/api/library/recycle/{entry_id}/restore",
    tag = "Library",
    summary = "Restore a recycle bin entry",
    description = "Moves the entry's files back to where they were deleted from and re-tags the episode. Fails if the original location is now occupied.",
    params(("entry_id" = String, Path, description = "Recycle bin entry id (8 hex chars)")),
    responses(
        (status = 200, description = "Restored", body = serde_json::Value),
        (status = 404, description = "No such entry"),
        (status = 409, description = "Destination already exists"),
    ),
)]
pub async fn restore(State(state): State<AppState>, Path(entry_id): Path<String>) -> Response {
    // The task owns the import locks until file placement, retagging,
    // and notification finish, even when the browser disconnects.
    match crate::services::shutdown::spawn(restore_owned(state, entry_id)).await {
        Ok(response) => response,
        Err(e) => {
            tracing::error!("recycle restore task failed: {e}");
            json_err(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "Restore task failed; check the library and logs.",
            )
        }
    }
}

async fn restore_owned(state: AppState, entry_id: String) -> Response {
    let (bin, media_root) = match bin_path(&state).await {
        Ok(b) => b,
        Err(r) => return *r,
    };
    // Read the manifest before the move so the re-tag step knows which
    // series the file belongs to once it's back.
    let original = match recycle::find_entry(&bin, &entry_id).await {
        Ok(entry) => entry,
        Err(e) => return json_err(status_for(&e), &e),
    };
    let series_id = original
        .as_ref()
        .filter(|e| e.manifest.kind == RecycleKind::Episode)
        .and_then(|e| e.manifest.series_id);
    // Placement in the library is the importers' job, under their locks,
    // and each checks a destination is free before writing it. A restore
    // racing an import of the same episode could replace the file the
    // import just placed (a cross-device restore copies for a minute),
    // or have hardlink mode unlink the restored file. Same `try_lock`
    // pair as the temp sweep; busy means try again shortly.
    let (Ok(_post_proc), Ok(_manual_import)) = (
        crate::services::post_processing::POST_PROC_LOCK.try_lock(),
        crate::services::manual_import::import::IMPORT_LOCK.try_lock(),
    ) else {
        return json_err(
            axum::http::StatusCode::CONFLICT,
            "An import is running right now. Restore again in a moment.",
        );
    };
    let tracked = if let Some(series_id) = series_id {
        match series::get_by_id(&state.db, series_id).await {
            Ok(release) => release,
            Err(e) => {
                return json_err(
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    &e.to_string(),
                );
            }
        }
    } else {
        None
    };
    if let Some(release) = tracked
        .as_ref()
        .filter(|r| r.format.eq_ignore_ascii_case("MOVIE"))
    {
        match media::scan_series_folder_checked(&media_root, release).await {
            Ok(files) if files.iter().any(|file| file.holds(1)) => {
                return json_err(
                    axum::http::StatusCode::CONFLICT,
                    "A movie file already occupies this release. Keep or remove it before restoring another copy.",
                );
            }
            Ok(_) => {}
            Err(error) => return json_err(axum::http::StatusCode::CONFLICT, &error),
        }
    }
    match recycle::restore(&bin, &entry_id, &media_root).await {
        Ok(RestoreOutcome::Restored { final_path }) => {
            crate::services::jellyfin_view::retirements::installed(&state.db, &final_path).await;
            if let Some(release) = tracked.as_ref() {
                retag_restored_episode(&state, release, &media_root, &final_path).await;
            }
            logger::info(
                &state.db,
                LogCategory::Library,
                "Restored from recycle bin",
                &format!("entry={} to={}", entry_id, final_path.display()),
            )
            .await;
            let mut event = crate::models::library_activity::Event::new(
                format!("restore:{entry_id}"),
                "Restored",
                series_id,
                original
                    .as_ref()
                    .map(|e| e.manifest.series_title.as_str())
                    .unwrap_or("Removed title"),
                "Restored media from the recoverable bin.",
            );
            event.detail = final_path.display().to_string();
            event.recycle_entry_id = Some(entry_id.clone());
            crate::models::library_activity::append(&state.db, event).await;
            // Withdraw any previously published retirement before the scan.
            if let Err(error) = crate::services::jellyfin_view::sync(&state.db, &media_root).await {
                tracing::warn!(%error, "Could not update Jellyfin after restore");
            }
            nudge_jellyfin(&state).await;
            let name = final_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| final_path.display().to_string());
            Json(serde_json::json!({
                "ok": true,
                "message": format!("Restored {}", name),
            }))
            .into_response()
        }
        Ok(RestoreOutcome::ConflictAtTarget) => json_err(
            axum::http::StatusCode::CONFLICT,
            "Something already exists at the original location. Move or delete it first.",
        ),
        Ok(RestoreOutcome::OriginalLocationMissing) => json_err(
            axum::http::StatusCode::CONFLICT,
            "The original folder no longer exists. Re-add the series first, then restore.",
        ),
        Ok(RestoreOutcome::OutsideMediaRoot) => json_err(
            axum::http::StatusCode::CONFLICT,
            "The original location is outside the current media root. Move it back by hand.",
        ),
        Err(e) => json_err(status_for(&e), &e),
    }
}

/// `POST /api/library/recycle/{entry_id}/purge`: permanently delete one
/// entry ("Delete now").
#[utoipa::path(
    post,
    path = "/api/library/recycle/{entry_id}/purge",
    tag = "Library",
    summary = "Permanently delete a recycle bin entry",
    params(("entry_id" = String, Path, description = "Recycle bin entry id (8 hex chars)")),
    responses(
        (status = 200, description = "Deleted; reports bytes freed", body = serde_json::Value),
        (status = 404, description = "No such entry"),
    ),
)]
pub async fn purge_entry(State(state): State<AppState>, Path(entry_id): Path<String>) -> Response {
    let (bin, _) = match bin_path(&state).await {
        Ok(b) => b,
        Err(r) => return *r,
    };
    match recycle::delete_entry(&bin, &entry_id).await {
        Ok(bytes) => {
            logger::info(
                &state.db,
                LogCategory::Library,
                "Deleted recycle bin entry permanently",
                &format!("entry={} bytes={}", entry_id, bytes),
            )
            .await;
            Json(serde_json::json!({
                "ok": true,
                "bytes": bytes,
                "message": format!("Deleted permanently ({})", recycle::human_bytes(bytes)),
            }))
            .into_response()
        }
        Err(e) => json_err(status_for(&e), &e),
    }
}

/// `POST /api/library/recycle/empty`: permanently delete every entry.
#[utoipa::path(
    post,
    path = "/api/library/recycle/empty",
    tag = "Library",
    summary = "Empty the recycle bin",
    responses(
        (status = 200, description = "Emptied; reports entries and bytes freed", body = serde_json::Value),
        (status = 400, description = "No recycle bin configured"),
    ),
)]
pub async fn empty(State(state): State<AppState>) -> Response {
    let (bin, _) = match bin_path(&state).await {
        Ok(b) => b,
        Err(r) => return *r,
    };
    match recycle::empty(&bin).await {
        Ok(report) => {
            logger::info(
                &state.db,
                LogCategory::Library,
                "Emptied recycle bin",
                &format!(
                    "entries={} bytes={} date_dirs={}",
                    report.entries, report.bytes, report.date_dirs
                ),
            )
            .await;
            Json(serde_json::json!({
                "ok": true,
                "entries": report.entries,
                "bytes": report.bytes,
                "message": format!(
                    "Recycle bin emptied ({} entr{}, {})",
                    report.entries,
                    if report.entries == 1 { "y" } else { "ies" },
                    recycle::human_bytes(report.bytes)
                ),
            }))
            .into_response()
        }
        Err(e) => json_err(status_for(&e), &e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{build_test_app_state, in_memory_pool};
    use axum::body::to_bytes;

    async fn body_string(resp: Response) -> String {
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// End-to-end through the handlers: configure a bin, recycle a real
    /// file, render the page, restore via the endpoint, then purge an
    /// unknown id. Guards the Askama render path (`unwrap_or_default`
    /// would otherwise turn a runtime template failure into a silent
    /// blank page).
    #[tokio::test]
    async fn restore_waits_for_a_running_import() {
        // An import placing files holds POST_PROC_LOCK; a restore in the
        // middle of it could overwrite, or be unlinked by, that import.
        let db = in_memory_pool().await;
        let tmp = tempfile::tempdir().unwrap();
        config::save_config(
            &db,
            &config::Config {
                media_root: tmp.path().join("media").display().to_string(),
                recycle_bin_path: tmp.path().join("recycle").display().to_string(),
                recycle_bin_age_days: 30,
                ..config::Config::default()
            },
        )
        .await
        .unwrap();
        let state = build_test_app_state(db, None);
        let _import = crate::services::post_processing::POST_PROC_LOCK
            .lock()
            .await;
        let resp = restore(State(state), Path("0123abcd".to_string())).await;
        assert_eq!(resp.status(), axum::http::StatusCode::CONFLICT);
        assert!(body_string(resp).await.contains("import is running"));
    }

    #[tokio::test]
    async fn restore_holds_a_numbered_movie_when_its_canonical_slot_is_occupied() {
        let db = in_memory_pool().await;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("media");
        let bin = tmp.path().join("recycle");
        let sid = crate::test_support::seed_series(&db, 9101, "Example Film").await;
        sqlx::query("UPDATE series SET format='MOVIE', season_year=2022 WHERE id=?")
            .bind(sid)
            .execute(&db)
            .await
            .unwrap();
        let season = root.join("Example Film").join("Season 01");
        std::fs::create_dir_all(&season).unwrap();
        let old = season.join("Example Film - S01E01.mkv");
        let current = season.join("Example Film (2022).mkv");
        std::fs::write(&old, b"older cut").unwrap();
        std::fs::write(&current, b"current film").unwrap();
        config::save_config(
            &db,
            &config::Config {
                media_root: root.display().to_string(),
                recycle_bin_path: bin.display().to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let outcome = recycle::recycle(
            &db,
            bin.to_str().unwrap(),
            RecycleKind::Episode,
            Some(sid),
            "Example Film",
            &old,
        )
        .await
        .unwrap();
        let recycle::RecycleOutcome::Recycled { entry_id } = outcome else {
            panic!("expected recovered entry");
        };
        let state = build_test_app_state(db, None);
        let denied = restore(State(state.clone()), Path(entry_id.clone())).await;
        assert_eq!(denied.status(), axum::http::StatusCode::CONFLICT);
        assert!(
            body_string(denied)
                .await
                .contains("already occupies this release")
        );
        assert!(!old.exists());
        assert_eq!(std::fs::read(&current).unwrap(), b"current film");
        assert!(
            recycle::find_entry(bin.to_str().unwrap(), &entry_id)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn page_lists_entries_and_endpoints_round_trip() {
        let db = in_memory_pool().await;
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("recycle");
        let season = tmp.path().join("media").join("Show").join("Season 01");
        std::fs::create_dir_all(&season).unwrap();
        let video = season.join("Show - S01E07.mkv");
        std::fs::write(&video, b"bytes").unwrap();
        config::save_config(
            &db,
            &config::Config {
                media_root: tmp.path().join("media").display().to_string(),
                recycle_bin_path: bin.display().to_string(),
                recycle_bin_age_days: 30,
                ..config::Config::default()
            },
        )
        .await
        .unwrap();
        let outcome = recycle::recycle(
            &db,
            bin.to_str().unwrap(),
            RecycleKind::Episode,
            Some(9),
            "Show",
            &video,
        )
        .await
        .unwrap();
        let recycle::RecycleOutcome::Recycled { entry_id } = outcome else {
            panic!("expected Recycled");
        };

        let state = build_test_app_state(db.clone(), None);
        let html = page(State(state.clone()), Query(RecycleQuery::default()))
            .await
            .0;
        assert!(html.contains("<h2>Recycle Bin</h2>"), "page must render");
        assert!(
            html.contains(&format!("recycle-{entry_id}")),
            "entry row missing"
        );
        assert!(html.contains("S01E07"));
        assert!(html.contains("recycle-empty-btn"));
        assert!(!html.contains("Recycle bin is off"));

        assert!(html.contains("Reason not recorded"));
        assert!(html.contains("Compare files"));
        let mut event = crate::models::library_activity::Event::new(
            "manual-retirement",
            "Recycled",
            None,
            "Show",
            "Removed by request",
        );
        event.recycle_entry_id = Some(entry_id.clone());
        event.note = "Longer cut".into();
        crate::models::library_activity::append(&db, event).await;
        let mut later = crate::models::library_activity::Event::new(
            "later-restore",
            "Restored",
            None,
            "Show",
            "Later restore attempt",
        );
        later.recycle_entry_id = Some(entry_id.clone());
        crate::models::library_activity::append(&db, later).await;
        let html = page(State(state.clone()), Query(RecycleQuery::default()))
            .await
            .0;
        assert!(html.contains("Removed by request") && html.contains("Longer cut"));
        assert!(!html.contains("Later restore attempt"));
        let comparison =
            body_string(compare(State(state.clone()), Path(entry_id.clone())).await).await;
        assert!(
            comparison.contains("Recycled copy") && comparison.contains("Current library copy")
        );
        assert!(comparison.contains("original release is no longer tracked"));
        assert!(comparison.contains("Unverified"));

        // Series filter that matches nothing hides the row but keeps the page.
        let html = page(
            State(state.clone()),
            Query(RecycleQuery {
                series: "12345".into(),
                ..Default::default()
            }),
        )
        .await
        .0;
        assert!(html.contains("Nothing matches these filters"));
        assert!(!html.contains("id=\"recycle-empty-btn\""));
        assert!(!html.contains(&format!("recycle-{entry_id}")));

        // Restore through the endpoint puts the file back.
        let resp = restore(State(state.clone()), Path(entry_id.clone())).await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        assert!(video.is_file());
        let resp = restore(State(state.clone()), Path(entry_id.clone())).await;
        assert_eq!(resp.status(), axum::http::StatusCode::NOT_FOUND);
        let resp = purge_entry(State(state.clone()), Path("zz".into())).await;
        assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
        let resp = empty(State(state.clone())).await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let body = body_string(resp).await;
        assert!(body.contains("\"ok\":true"));
    }

    #[tokio::test]
    async fn page_without_bin_shows_disabled_banner_and_endpoints_refuse() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let html = page(State(state.clone()), Query(RecycleQuery::default()))
            .await
            .0;
        assert!(html.contains("Recycle bin is off"));
        let resp = empty(State(state)).await;
        assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
    }

    #[test]
    fn purge_in_copy_matches_sweep_semantics() {
        let today = NaiveDate::from_ymd_opt(2026, 8, 28).unwrap();
        assert_eq!(purge_in("2026-08-28", 30, today), "in 31 days");
        assert_eq!(purge_in("2026-07-29", 30, today), "in 1 day");
        // 31 days old: the next hourly sweep drops it.
        assert_eq!(purge_in("2026-07-28", 30, today), "next cleanup");
        assert_eq!(purge_in("2026-01-01", 30, today), "next cleanup");
        assert_eq!(purge_in("2026-08-28", 0, today), "never (manual only)");
        assert_eq!(purge_in("garbage", 30, today), "");
    }

    #[test]
    fn entry_label_parses_episode_from_filename() {
        let mk = |kind: RecycleKind, path: &str| RecycleEntry {
            entry_id: "aaaaaaaa".into(),
            date: "2026-08-28".into(),
            dir: std::path::PathBuf::from("/bin/2026-08-28/aaaaaaaa"),
            manifest: recycle::RecycleManifest {
                kind,
                series_id: Some(1),
                series_title: "Show".into(),
                original_path: path.into(),
                reason: String::new(),
                recycled_at: 0,
                size_bytes: 0,
                files: vec![],
            },
        };
        assert_eq!(
            entry_label(&mk(
                RecycleKind::Episode,
                "/m/Show/Season 01/Show - S01E07.mkv"
            )),
            "S01E07"
        );
        assert_eq!(
            entry_label(&mk(
                RecycleKind::Episode,
                "/m/Show/Season 01/unparseable.mkv"
            )),
            "unparseable.mkv"
        );
        assert_eq!(
            entry_label(&mk(RecycleKind::SeriesFolder, "/m/Show")),
            "Entire series folder"
        );
    }
}
