//! Resolve an exact episode edition hold without accepting paths from the browser.
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use sha2::{Digest, Sha256};

use crate::{
    AppState,
    models::{
        config::Config, edition_review::Review, grabbed_torrents::GrabbedTorrent, series::Series,
    },
};

/// Local reservations for accepted decisions until the owned task finishes.
#[derive(Clone, Default)]
pub struct PendingDecisions {
    slots: Arc<Mutex<HashSet<(i64, i32)>>>,
}

impl PendingDecisions {
    pub(crate) fn reserve(&self, series_id: i64, episode: i32) -> Option<PendingDecision> {
        let slot = (series_id, episode);
        self.slots
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(slot)
            .then(|| PendingDecision {
                decisions: self.clone(),
                slot,
            })
    }

    pub(crate) fn is_pending(&self, series_id: i64, episode: i32) -> bool {
        self.slots
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(&(series_id, episode))
    }

    pub(crate) fn len(&self) -> usize {
        self.slots
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len()
    }
}

pub(crate) struct PendingDecision {
    decisions: PendingDecisions,
    slot: (i64, i32),
}

impl Drop for PendingDecision {
    fn drop(&mut self) {
        self.decisions
            .slots
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.slot);
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_hold(
    db: &sqlx::SqlitePool,
    grab: &GrabbedTorrent,
    provider_id: i64,
    episode: i32,
    source_root: &Path,
    source_path: &Path,
    current_path: &Path,
    source_identity: String,
    current_identity: String,
    reason: String,
) {
    let (Ok(source_root), Ok(source_path), Ok(current_path)) = tokio::join!(
        tokio::fs::canonicalize(source_root),
        tokio::fs::canonicalize(source_path),
        tokio::fs::canonicalize(current_path),
    ) else {
        return;
    };
    if !source_path.starts_with(&source_root) {
        return;
    }
    let (Some(source_root), Some(source_path), Some(current_path)) = (
        source_root.to_str(),
        source_path.to_str(),
        current_path.to_str(),
    ) else {
        return;
    };
    let review = Review {
        id: 0,
        grab_id: grab.id,
        grabbed_at: grab.grabbed_at.clone(),
        series_id: grab.series_id,
        provider_id,
        episode,
        source_root: source_root.into(),
        source_path: source_path.into(),
        source_identity,
        current_path: current_path.into(),
        current_identity,
        reason,
    };
    if review.check_files().await.is_err() {
        return;
    }
    if let Err(error) = crate::models::edition_review::save(db, &review).await {
        tracing::warn!(grab_id = grab.id, %error, "Could not record an edition review");
        return;
    }
    let mut event = crate::models::library_activity::Event::new(
        format!("edition:hold:{}:{}", grab.id, grab.grabbed_at),
        "Held",
        Some(grab.series_id),
        "",
        &review.reason,
    );
    event.provider_id = Some(provider_id);
    event.grab_id = Some(grab.id);
    event.detail = format!("Episode {episode} · {}", grab.torrent_name);
    crate::models::library_activity::append(db, event).await;
}

pub(crate) async fn checked_current(
    review: &Review,
    cfg: &Config,
    series: &Series,
) -> Result<(PathBuf, String), String> {
    if cfg.media_root.trim().is_empty() || series.folder_name.trim().is_empty() {
        return Err("This episode no longer has a library folder.".into());
    }
    let root = tokio::fs::canonicalize(&cfg.media_root)
        .await
        .map_err(|_| "The library is unavailable.".to_string())?;
    let folder = tokio::fs::canonicalize(root.join(&series.folder_name))
        .await
        .map_err(|_| "The episode folder is unavailable.".to_string())?;
    let (current, identity) = Review::file_identity(Path::new(&review.current_path)).await?;
    if series.id != review.series_id
        || series.anilist_id != review.provider_id
        || !folder.starts_with(&root)
        || !current.starts_with(&folder)
    {
        return Err("The current file location changed. Reload the review.".into());
    }
    if identity != review.current_identity {
        let files =
            super::media::scan_series_folder_checked(&cfg.media_root, &series.folder_name).await?;
        let mut matches = files.iter().filter(|file| file.holds(review.episode));
        let exact_slot = matches.next().is_some_and(|file| {
            !file.is_multi_episode()
                && !super::media::is_stream_stub(&file.filename)
                && folder.join(&file.filename) == current
        }) && matches.next().is_none();
        if !exact_slot {
            return Err(
                "The original library path no longer identifies one file for this episode.".into(),
            );
        }
    }
    Ok((current, identity))
}

pub(crate) async fn checked_paths(
    review: &Review,
    cfg: &Config,
    series: &Series,
) -> Result<(PathBuf, PathBuf, String), String> {
    let (current, identity) = checked_current(review, cfg, series).await?;
    let source = checked_source(review, cfg, &identity).await?;
    Ok((current, source, identity))
}

pub(crate) async fn checked_source(
    review: &Review,
    cfg: &Config,
    current_identity: &str,
) -> Result<PathBuf, String> {
    let root = tokio::fs::canonicalize(&cfg.media_root)
        .await
        .map_err(|_| "The library is unavailable.".to_string())?;
    let source = review.checked_file(true).await?;
    let recovery = if cfg.recycle_bin_path.trim().is_empty() {
        None
    } else {
        tokio::fs::canonicalize(&cfg.recycle_bin_path).await.ok()
    };
    if !source.starts_with(Path::new(&review.source_root))
        || source.starts_with(&root)
        || recovery.is_some_and(|bin| source.starts_with(bin))
        || review.source_identity == current_identity
    {
        return Err("The candidate location changed. Reload the review.".into());
    }
    Ok(source)
}

/// Bind a comparison to the exact file versions shown. A refreshed view
/// stays read-only, and the saved hold still records the original evidence.
pub(crate) fn comparison_token(review: &Review, current_identity: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(review.id.to_be_bytes());
    digest.update(review.source_identity.as_bytes());
    digest.update([0]);
    digest.update(current_identity.as_bytes());
    hex::encode(digest.finalize())
}

pub(crate) fn matches_comparison(
    review: &Review,
    current_identity: &str,
    comparison: Option<&str>,
) -> bool {
    match comparison {
        Some(token) => comparison_token(review, current_identity) == token,
        None => review.current_identity == current_identity,
    }
}

pub(crate) async fn keep(state: &AppState, review: &Review, all: bool) -> Result<(), String> {
    crate::models::edition_review::dismiss(&state.db, review, all)
        .await
        .map_err(|err| err.to_string())?;
    let mut event = crate::models::library_activity::Event::new(
        format!("edition:kept:{}", review.id),
        "Reviewed",
        Some(review.series_id),
        "",
        "Dismissed the edition review and retained the source files.",
    );
    event.provider_id = Some(review.provider_id);
    event.grab_id = Some(review.grab_id);
    event.detail = format!("Episode {}", review.episode);
    crate::models::library_activity::append(&state.db, event).await;
    Ok(())
}
