//! Shared per-series file/torrent cleanup. Both the per-row Remove
//! handler ([`crud::remove_series`]) and the bulk delete handler
//! ([`bulk::delete_one_series`]) call into [`cleanup_series_files`] so
//! the security-critical canonicalize-and-`starts_with` guard, the PT
//! seed-rule honor (issue #28), download ownership records, and the Jellyfin refresh nudge all stay in lockstep.
//!
//! Before this lived in one place, the bulk path silently bypassed the
//! traversal guard and the seed-rule check — issue surfaced in PR #164
//! review. Whenever one path changes, the other has to change too;
//! keeping them in one helper is the only way that doesn't drift.
//!
//! [`crud::remove_series`]: super::crud::remove_series
//! [`bulk::delete_one_series`]: super::bulk

use std::path::Path;

use crate::AppState;
use crate::models::{grabbed_torrents, removal_sources, series};
use crate::services::jellyfin_view::retirements;
use crate::services::recycle::{self, RecycleKind, RecycleOutcome};

/// Outcome of a single series's filesystem + torrent cleanup pass. Each
/// field tracks one substage so callers can compose their own UX:
/// `crud::remove_series` serializes the whole report into its JSON
/// response, while `bulk::delete_one_series` checks
/// [`SeriesCleanupReport::is_clean`] to decide whether to count the
/// series as `succeeded` or fold the partial-failure signal into a
/// `BulkFailure.reason`.
#[derive(Debug)]
pub struct SeriesCleanupReport {
    /// Native jobs removed by the client.
    pub torrents_removed: u64,
    /// Retained jobs or source files with a durable record in Downloads.
    pub downloads_held: u64,
    /// Per-grab error strings: `"Download client not configured"`,
    /// `"<hash>: <client error>"`, or `"clear grabbed_torrents: <db
    /// error>"`. Empty when every grab was handled cleanly.
    pub torrent_failures: Vec<String>,
    /// One of `"skipped"` (delete_files=false or empty media_root /
    /// folder_name), `"recycled"` (moved into the recycle bin, #123),
    /// `"removed"`, `"missing"` (canonicalize-NotFound;
    /// folder already gone), or `"shared"` (another series row uses the
    /// folder, so it and its files are kept).
    pub folder_status: &'static str,
    /// Detail for `folder_status`, such as the removed path, the recycle
    /// entry ID, or the other series' title for `"shared"`.
    pub folder_detail: String,
    /// `"skipped"` (no Jellyfin client configured), `"refreshed"`, or
    /// `"error"`. Refresh runs whenever the cleanup actually does
    /// work (delete_files=true); `"skipped"` is the no-Jellyfin
    /// posture, distinct from "we didn't ask."
    pub jellyfin_status: &'static str,
    media_root: Option<String>,
    retirement: Option<retirements::Pending>,
}

impl SeriesCleanupReport {
    /// `true` when the cleanup completed without any partial-failure
    /// signal — every torrent client accepted the delete and the
    /// folder either removed cleanly, was already missing, or was
    /// skipped (delete_files=false). Used by the bulk path to decide
    /// whether to count the series as `succeeded` or fold the partial
    /// signal into `BulkFailure.reason`. The per-row path doesn't use
    /// this — its JSON response always reports the full breakdown.
    pub fn is_clean(&self) -> bool {
        self.torrent_failures.is_empty()
            && matches!(
                self.folder_status,
                "recycled" | "removed" | "missing" | "skipped"
            )
    }

    pub fn retained_summary(&self) -> Option<String> {
        (self.downloads_held > 0).then(|| {
            format!(
                "{} {} retained for review in Downloads.",
                self.downloads_held,
                if self.downloads_held == 1 {
                    "download"
                } else {
                    "downloads"
                }
            )
        })
    }

    /// One-line summary for the bulk failure-modal copy. Only called
    /// when `is_clean()` is false; assembles the partial-failure
    /// reason out of the substage signals so the user sees what
    /// didn't get cleaned. The reason rides back to the frontend as
    /// JSON via [`BulkOutcome`](super::bulk::BulkOutcome) — no
    /// HX-Trigger involvement — so any UTF-8 the filesystem can
    /// produce in `folder_detail` is fine to interpolate as-is.
    ///
    /// [`BulkOutcome`]: super::bulk::BulkOutcome
    pub fn partial_failure_reason(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.folder_status == "shared" {
            parts.push(format!(
                "files kept because {} uses the same folder",
                self.folder_detail
            ));
        }
        if !self.torrent_failures.is_empty() {
            parts.push(format!("torrent: {}", self.torrent_failures.join("; ")));
        }
        if let Some(summary) = self.retained_summary() {
            parts.push(summary);
        }
        if parts.is_empty() {
            "partial cleanup failure".to_string()
        } else {
            parts.join("; ")
        }
    }
}

#[derive(Debug)]
pub struct SeriesCleanupFailure {
    pub stage: &'static str,
    pub message: String,
}

/// Keep Ryokan importers out until the caller finishes the catalog removal.
/// The recycle copy still verifies changes from external writers such as Tdarr.
pub(super) use crate::services::post_processing::lock_importers as lock_media_removal;

/// Per-series cleanup pass shared by [`crud::remove_series`] and
/// [`bulk::delete_one_series`]. Runs whenever the user asked for
/// `delete_files=true`; callers that don't want filesystem cleanup
/// shouldn't call this at all.
///
/// 1. Save download ownership before touching files or jobs.
/// 2. Validate and remove the series folder. A failed move or verification
///    stops removal before touching the download jobs or the catalog.
/// 3. Retire verified source copies and stop eligible native jobs. Save a
///    review record when source files or ownership need further checks.
/// 4. Return the captured file inventory for publishing to Jellyfin only
///    after the caller has committed the catalog removal.
///
/// The DB cascade (`series::remove`) is **not** part of this helper —
/// callers run it after the helper returns a report.
///
/// [`crud::remove_series`]: super::crud::remove_series
/// [`bulk::delete_one_series`]: super::bulk
pub async fn cleanup_series_files(
    state: &AppState,
    series_id: i64,
    folder_name: &str,
    series_title: &str,
    media_root: Option<&str>,
    recycle_bin_path: &str,
) -> Result<SeriesCleanupReport, SeriesCleanupFailure> {
    let sources = removal_sources::capture(&state.db, series_id)
        .await
        .map_err(|error| SeriesCleanupFailure {
            stage: "capture_download_ownership",
            message: format!("Could not save the download ownership records ({error})."),
        })?;
    let retirement = retirements::capture(
        &state.db,
        series_id,
        media_root.unwrap_or_default(),
        retirements::Change::Release(folder_name),
    )
    .await;
    let (folder_status, folder_detail, recycled_entry) = match remove_series_folder(
        state,
        series_id,
        folder_name,
        series_title,
        media_root,
        recycle_bin_path,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(error) => {
            if let Err(cancel) = removal_sources::cancel_capture(&state.db, series_id).await {
                tracing::error!(%cancel, "Could not cancel the download removal snapshot");
            }
            return Err(SeriesCleanupFailure {
                stage: "cleanup_folder",
                message: format!(
                    "Could not remove the series folder. The library entry and download jobs were kept. {error}"
                ),
            });
        }
    };
    let mut report = SeriesCleanupReport {
        torrents_removed: 0,
        downloads_held: 0,
        torrent_failures: Vec::new(),
        folder_status,
        folder_detail,
        jellyfin_status: "skipped",
        media_root: media_root.map(String::from),
        retirement,
    };

    for source in &sources {
        let outcome =
            retire_removal_job(state, series_id, source, recycled_entry.as_deref(), false).await;
        record_outcome(state, source, outcome, &mut report).await?;
    }

    // series::remove cancels the private receiver and cascades grab rows.
    // Keep them until that transaction so it can also capture newly added jobs.

    Ok(report)
}

/// Publish only after the release row and its alias have been removed.
async fn publish_removal(state: &AppState, report: &mut SeriesCleanupReport) {
    if matches!(report.folder_status, "recycled" | "removed")
        && let Some(receipt) = report.retirement.take()
    {
        receipt.commit(&state.db).await;
    }
    if let Some(root) = report.media_root.as_deref()
        && let Err(e) = crate::services::jellyfin_view::sync(&state.db, root).await
    {
        report.jellyfin_status = "error";
        report
            .folder_detail
            .push_str(&format!("; Jellyfin view: {e}"));
        return;
    }
    let jellyfin_opt = state.jellyfin.read().await.clone();
    if let Some(jelly) = jellyfin_opt {
        report.jellyfin_status = match jelly.refresh_library().await {
            Ok(()) => "refreshed",
            Err(_) => "error",
        };
    }
}

/// The final DELETE also snapshots jobs that arrived while the folder was
/// moving. Stop uniquely owned pending transfers and include all holds.
pub(super) async fn finish_removal(
    state: &AppState,
    series_id: i64,
    report: &mut SeriesCleanupReport,
) -> Result<(), String> {
    publish_removal(state, report).await;
    for source in removal_sources::late_jobs(&state.db, series_id)
        .await
        .map_err(|e| e.to_string())?
    {
        let outcome = retire_removal_job(state, series_id, &source, None, true).await;
        record_outcome(state, &source, outcome, report)
            .await
            .map_err(|e| e.message)?;
    }
    report.downloads_held = removal_sources::held_count(&state.db, series_id)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

enum SourceDisposition {
    VerifiedCleanup,
    Absent,
    Protected(&'static str),
    Held(String),
    Detached,
    ClientError(String),
}

async fn record_outcome(
    state: &AppState,
    source: &removal_sources::Snapshot,
    outcome: SourceDisposition,
    report: &mut SeriesCleanupReport,
) -> Result<(), SeriesCleanupFailure> {
    use SourceDisposition::*;
    let (status, reason) = match &outcome {
        VerifiedCleanup => {
            report.torrents_removed += 1;
            (
                "verified_cleanup",
                "Verified source copies and their successful NZBGet job were removed.",
            )
        }
        Absent => (
            "absent",
            "A prior verified cleanup removed this job and its output folder.",
        ),
        Detached => {
            report.torrents_removed += 1;
            report.downloads_held += 1;
            (
                "held",
                "The torrent job was removed. Its source files were kept for review.",
            )
        }
        Held(reason) => {
            report.downloads_held += 1;
            ("held", reason.as_str())
        }
        Protected(reason) => {
            report.downloads_held += 1;
            ("protected", *reason)
        }
        ClientError(reason) => {
            report.downloads_held += 1;
            report.torrent_failures.push(reason.to_owned());
            ("held", reason.as_str())
        }
    };
    removal_sources::disposition(&state.db, source, status, reason)
        .await
        .map_err(|error| SeriesCleanupFailure {
            stage: "record_download_cleanup",
            message: format!("Could not record the download cleanup outcome ({error})."),
        })
}

async fn retire_removal_job(
    state: &AppState,
    series_id: i64,
    source: &removal_sources::Snapshot,
    recycled_entry: Option<&str>,
    after_removal: bool,
) -> SourceDisposition {
    use SourceDisposition::*;
    let hash = &source.hash;
    let Ok(data) = serde_json::from_str::<serde_json::Value>(&source.evidence) else {
        return Held("Download ownership evidence could not be read.".into());
    };
    if hash.is_empty() {
        return Held("No client job identity was recorded.".into());
    }
    if data["seed_rules"].as_i64() == Some(1) {
        return Protected("The torrent is retained for its seeding rules.");
    }
    if data["owner"].as_i64() != Some(series_id)
        || data["sibling_routes"].as_array().is_some_and(|routes| {
            routes
                .iter()
                .any(|r| r["series"].as_i64() != Some(series_id))
        })
        || grabbed_torrents::hash_in_use_elsewhere(&state.db, hash, series_id, source.grab_id).await
    {
        return Protected(
            "Another release uses this download. Its per-release file selections were saved.",
        );
    }
    if data["review_files"]
        .as_array()
        .is_some_and(|files| !files.is_empty())
        || !data["pack_plan"].is_null()
        || !data["numbering"].is_null()
    {
        return Held("A file review or a pack mapping references this download.".into());
    }
    if source.client_kind == "receive-only" {
        return Held("Check the retained receive-only files against the transfer receipt.".into());
    }
    if source.client_kind == "nzbget" && completed_source_absent(source, &data).await {
        return Absent;
    }
    if !matches!(source.prior_state.as_str(), "imported" | "pending") {
        return Held(format!(
            "The saved download state is {}. Its history and any remaining files need review.",
            source.prior_state
        ));
    }
    let Some(client_id) = source.client_id else {
        return Held(
            "The original download client was not recorded. No client command was sent.".into(),
        );
    };
    let Some(client) = state
        .download_clients
        .read()
        .await
        .clients
        .get(&client_id)
        .cloned()
    else {
        return Held("The original download client is unavailable. Its files need review.".into());
    };
    if !client
        .sonarr_impl_name()
        .eq_ignore_ascii_case(&source.client_kind)
    {
        return Held("The saved native client type changed. Its files need review.".into());
    }
    if source.client_kind == "nzbget" && source.prior_state == "imported" {
        let Some(entry_id) = recycled_entry else {
            return Held(
                "No recorded recycled library copy is available for source verification.".into(),
            );
        };
        let Ok(Some(grab)) = grabbed_torrents::get_by_id(&state.db, source.grab_id).await else {
            return Held("The saved download attempt is no longer available.".into());
        };
        if grab.grabbed_at != source.grabbed_at
            || grab.hash != *hash
            || grab.series_id != series_id
            || !data["cleanup_receipt"].is_string()
        {
            return Held("The NZBGet import has no matching verified cleanup receipt. Its history and files were kept.".into());
        }
        return match crate::services::post_processing::remove_recycled_nzbget(
            state, &grab, client_id, &client, entry_id,
        )
        .await
        {
            Ok(_) => VerifiedCleanup,
            Err(reason) => Held(reason),
        };
    }
    // Prevent new ownership while the last SQLite and native checks run.
    // The source lock also serializes other Ryokan operations on the client.
    let _settings = crate::handlers::settings::CONFIG_WRITE_LOCK.lock().await;
    let _actions = crate::services::download_client::source_guard::SOURCE_ACTION_LOCK
        .write()
        .await;
    if !state
        .download_clients
        .read()
        .await
        .clients
        .get(&client_id)
        .is_some_and(|now| std::sync::Arc::ptr_eq(now, &client))
    {
        return Held("The configured download client changed. The job was kept.".into());
    }
    let _lease =
        match removal_sources::exclusive_attempt(&state.db, series_id, source, after_removal).await
        {
            Ok(lease) => lease,
            Err(reason) => return Held(reason),
        };
    if source.client_kind == "nzbget" {
        return match client.cancel_owned_pending_nzb(hash).await {
            Ok(())=>Held("Ryokan paused the pending NZBGet job and confirmed the pause. Its files and native job were kept for review.".into()),
            Err(reason)=>Held(reason)
        };
    }
    if client.protocol() != "torrent" {
        return Held(
            "This client cannot confirm a safe cancellation with its files retained.".into(),
        );
    }
    if !data["seed_review"].is_null() {
        return Protected(
            "The torrent has a seeding decision. Its native job and source files were kept.",
        );
    }
    let jobs = match client.list_scoped_fresh().await {
        Ok(jobs) => jobs,
        Err(reason) => return ClientError(reason),
    };
    let mut matching = jobs.iter().filter(|j| j.hash.eq_ignore_ascii_case(hash));
    let Some(job) = matching.next() else {
        return Held(
            "The saved torrent is absent from its original client category. Its files need review."
                .into(),
        );
    };
    if matching.next().is_some()
        || source.content_path.is_empty()
        || job.content_path != source.content_path
    {
        return Held("The native job and its recorded output folder could not be matched. Its files need review.".into());
    }
    use crate::services::download_client::DownloadItemState;
    if matches!(
        job.state_kind,
        DownloadItemState::Seeding
            | DownloadItemState::SeedingStalled
            | DownloadItemState::SeedingQueued
            | DownloadItemState::CheckingSeed
    ) {
        return Protected(
            "The torrent is seeding or queued to seed. Its native job and source files were kept.",
        );
    }
    // Imported pathname lists do not certify every payload in a torrent.
    // Never let an unverified or shared directory reach native delete-data.
    match client.delete(hash, false).await {
        Ok(()) => Detached,
        Err(reason) => ClientError(reason),
    }
}

async fn missing_file(path: &Path) -> bool {
    path.is_absolute()
        && tokio::fs::symlink_metadata(path)
            .await
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

// A completed verified import receipt is the authority for the job directory.
// Check its parent is mounted/reachable before interpreting a missing child.
async fn completed_source_absent(
    source: &removal_sources::Snapshot,
    data: &serde_json::Value,
) -> bool {
    if source.prior_state != "imported" || !data["prior_client_removal"].is_string() {
        return false;
    }
    let Some(receipt) = data["cleanup_receipt"]
        .as_str()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
    else {
        return false;
    };
    let root = Path::new(&source.content_path);
    let Some(parent) = root.parent() else {
        return false;
    };
    let Some(files) = receipt["files"].as_array() else {
        return false;
    };
    receipt["grabbed_at"].as_str() == Some(source.grabbed_at.as_str())
        && receipt["source_root"].as_str() == Some(source.content_path.as_str())
        && !files.is_empty()
        && files.iter().all(|f| {
            f["paths"]["source"].as_str().is_some_and(|s| {
                Path::new(s).strip_prefix(root).is_ok_and(|rel| {
                    rel.components().count() > 0
                        && rel
                            .components()
                            .all(|c| matches!(c, std::path::Component::Normal(_)))
                })
            })
        })
        && parent != Path::new("/")
        && tokio::fs::canonicalize(parent)
            .await
            .is_ok_and(|p| p == parent)
        && missing_file(root).await
}

async fn remove_series_folder(
    state: &AppState,
    series_id: i64,
    folder_name: &str,
    series_title: &str,
    media_root: Option<&str>,
    recycle_bin_path: &str,
) -> Result<(&'static str, String, Option<String>), String> {
    let Some(root) =
        media_root.filter(|root| !root.trim().is_empty() && !folder_name.trim().is_empty())
    else {
        return Ok(("skipped", String::new(), None));
    };
    let root = Path::new(root);
    if !crate::services::media::valid_library_location(root, folder_name) {
        return Err(format!("Refused to use the folder name {folder_name:?}."));
    }
    // Legacy entries can share a folder. Keep it for the other title.
    if let Some(other) = series::other_series_in_folder(&state.db, series_id, folder_name)
        .await
        .map_err(|err| format!("Could not check folder ownership ({err})."))?
    {
        return Ok(("shared", other, None));
    }

    let folder = root.join(folder_name);
    let root = tokio::fs::canonicalize(root)
        .await
        .map_err(|err| format!("Could not resolve the media root ({err})."))?;
    let canonical = match tokio::fs::canonicalize(&folder).await {
        Ok(path) => path,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(("missing", folder.display().to_string(), None));
        }
        Err(err) => return Err(format!("Could not resolve {} ({err}).", folder.display())),
    };
    // The media root itself is never a series folder.
    if !canonical.starts_with(&root) || canonical == root {
        return Err(format!(
            "Refused to remove {}. Its resolved path ({}) is at or outside the media root.",
            folder.display(),
            canonical.display()
        ));
    }
    let outcome = recycle::recycle_with_reason(
        &state.db,
        recycle_bin_path,
        RecycleKind::SeriesFolder,
        Some(series_id),
        series_title,
        &canonical,
        "Removed the release and its library folder.",
    )
    .await?;
    let path = canonical.display();
    Ok(match outcome {
        RecycleOutcome::Recycled { entry_id } => (
            "recycled",
            format!("{path} (recycle entry {entry_id})"),
            Some(entry_id),
        ),
        RecycleOutcome::DirectDeleted => ("removed", path.to_string(), None),
        RecycleOutcome::Missing => ("missing", path.to_string(), None),
    })
}

#[cfg(test)]
mod removal_source_tests {
    use super::*;
    use crate::test_support::{
        build_test_app_state, in_memory_pool, seed_grabbed_torrent, seed_series,
    };

    #[tokio::test]
    async fn whole_release_retirement_needs_a_confirmed_folder_removal_and_catalog_deletion() {
        let db = in_memory_pool().await;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let state = build_test_app_state(db.clone(), None);
        for (provider, folder) in [(-312, "Missing"), (-315, "Present")] {
            let sid = seed_series(&db, provider, folder).await;
            sqlx::query("INSERT INTO series_library_aliases(series_id,folder_name) VALUES(?,?)")
                .bind(sid)
                .bind(folder)
                .execute(&db)
                .await
                .unwrap();
            if folder == "Present" {
                std::fs::create_dir(root.join(folder)).unwrap();
                std::fs::write(root.join(folder).join("Episode.mkv"), b"example").unwrap();
            }
            let mut report = cleanup_series_files(&state, sid, folder, folder, root.to_str(), "")
                .await
                .unwrap();
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM jellyfin_retirements")
                    .fetch_one(&db)
                    .await
                    .unwrap(),
                0
            );
            series::remove(&db, sid).await.unwrap();
            finish_removal(&state, sid, &mut report).await.unwrap();
        }
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT source_provider_id,alias FROM jellyfin_retirements WHERE whole_release=1",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(rows, vec![(-315, "Present".into())]);
    }

    #[tokio::test]
    async fn failed_nzbget_download_stays_owned_after_removal_without_source_stamps() {
        let db = in_memory_pool().await;
        let sid = seed_series(&db, 244, "Example").await;
        let gid = seed_grabbed_torrent(&db, sid, "nzbget-1-test", "Show e01", &[1]).await;
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("episode.mkv");
        tokio::fs::write(&video, b"retained").await.unwrap();
        sqlx::query("UPDATE grabbed_torrents SET state='failed',client_content_path=? WHERE id=?")
            .bind(dir.path().to_str().unwrap())
            .bind(gid)
            .execute(&db)
            .await
            .unwrap();
        let state = build_test_app_state(db.clone(), None);
        let report = cleanup_series_files(&state, sid, "Example", "Example", None, "")
            .await
            .unwrap();
        assert_eq!(report.torrents_removed, 0);
        series::remove(&db, sid).await.unwrap();
        let rows = removal_sources::unresolved(&db).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].grab_id, gid);
        assert!(rows[0].reason.contains("failed"));
        assert_eq!(tokio::fs::read(video).await.unwrap(), b"retained");
    }
}
