//! Resolve a recycle entry from the release removal and protect every other source.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use crate::AppState;
use crate::models::{config::Config, grabbed_torrents::GrabbedTorrent, series};
use crate::services::post_processing::retained_cleanup::Candidate;
use crate::services::{media, recycle};

use super::{DownloadCopy, Receipt};

pub(super) struct RecycledRelease {
    pub folder: PathBuf,
    pub owners: Vec<Candidate>,
}

pub(super) async fn check_owner(
    db: &mut sqlx::SqliteConnection,
    owner: &Candidate,
) -> Result<(), String> {
    let snapshot: i64 = sqlx::query_scalar(
        "SELECT own.id FROM retained_download_files f JOIN grabbed_torrents g ON g.id=f.grab_id
         JOIN removed_release_downloads own ON own.grab_id=g.id AND own.grabbed_at=g.grabbed_at
           AND own.series_id=g.series_id AND own.hash=g.hash AND own.client_id=g.download_client_id
         WHERE f.id=? AND f.episodes_json=? AND f.status!='interrupted' AND g.respect_seed_rules=0
           AND own.final_evidence IS NULL AND own.status IN ('captured','held')
           AND json_extract(own.evidence,'$.cleanup_receipt')=g.nzbget_cleanup_receipt",
    )
    .bind(owner.id)
    .bind(&owner.episodes_json)
    .fetch_optional(&mut *db)
    .await
    .map_err(|e| e.to_string())?
    .ok_or("The saved ownership receipt changed")?;
    super::super::retained_source_guard::database_for_removal(db, owner, Some(snapshot)).await
}

pub(super) async fn resolve(
    state: &AppState,
    cfg: &Config,
    grab: &GrabbedTorrent,
    entry_id: &str,
    receipt: &Receipt,
    copies: &mut [DownloadCopy],
) -> Result<RecycledRelease, String> {
    let media_root = tokio::fs::canonicalize(&cfg.media_root)
        .await
        .map_err(|e| e.to_string())?;
    if receipt.source_root.starts_with(&media_root) || media_root.starts_with(&receipt.source_root)
    {
        return Err("The download folder overlaps the library".into());
    }
    let release = series::get_by_id(&state.db, grab.series_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("The removed release is unavailable")?;
    if !media::valid_library_location(&media_root, &release.folder_name) {
        return Err("The original release folder is invalid".into());
    }
    let original = media_root.join(release.folder_name);
    let bin = tokio::fs::canonicalize(&cfg.recycle_bin_path)
        .await
        .map_err(|e| e.to_string())?;
    let entry = recycle::find_entry(bin.to_str().ok_or("Invalid recovery path")?, entry_id)
        .await?
        .ok_or("The recycled release is unavailable")?;
    let name = original
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("Invalid original folder name")?;
    if entry.manifest.kind != recycle::RecycleKind::SeriesFolder
        || entry.manifest.series_id != Some(grab.series_id)
        || Path::new(&entry.manifest.original_path) != original
        || !matches!(entry.manifest.files.as_slice(), [saved] if saved == name)
        || entry.dir != bin.join(&entry.date).join(entry_id)
    {
        return Err("The recycle record does not match the removed release folder".into());
    }
    let folder = entry.dir.join(name);
    let owners: Vec<Candidate> = sqlx::query_as(
        "SELECT * FROM retained_download_files WHERE grab_id=? AND hash=? AND grabbed_at=?
         AND client_id=? AND series_id=? AND source_root=? AND status!='interrupted'",
    )
    .bind(grab.id)
    .bind(&grab.hash)
    .bind(&grab.grabbed_at)
    .bind(grab.download_client_id)
    .bind(grab.series_id)
    .bind(receipt.source_root.to_str())
    .fetch_all(&state.db)
    .await
    .map_err(|e| e.to_string())?;
    if owners.len() != copies.len() {
        return Err("A download file has no exact episode or ownership receipt".into());
    }
    for (copy, saved) in copies.iter_mut().zip(&receipt.files) {
        if !owners.iter().any(|o| {
            Some(o.source.as_str()) == copy.source.to_str()
                && Some(o.library.as_str()) == copy.library.to_str()
                && o.source_identity == saved.source_identity
                && o.library_identity == saved.library_identity
        }) {
            return Err("The file ownership receipt differs from the original import".into());
        }
        let relative = copy
            .library
            .strip_prefix(&original)
            .map_err(|_| "The grab also imported a file outside this release")?;
        if relative.as_os_str().is_empty()
            || !relative
                .components()
                .all(|p| matches!(p, Component::Normal(_)))
        {
            return Err("Invalid imported library file".into());
        }
        copy.library = folder.join(relative);
    }
    Ok(RecycledRelease { folder, owners })
}

/// Every regular file must be on the verified list. Empty directories can remain.
pub(super) async fn check_job_files(root: &Path, copies: &[DownloadCopy]) -> Result<(), String> {
    let root = root.to_owned();
    let expected: HashSet<_> = copies.iter().map(|copy| copy.source.clone()).collect();
    tokio::task::spawn_blocking(move || {
        for (index, entry) in walkdir::WalkDir::new(root)
            .max_open(8)
            .into_iter()
            .enumerate()
        {
            if index >= 4096 {
                return Err("The download folder has too many entries to verify".into());
            }
            let entry = entry.map_err(|e| format!("Cannot inspect the download folder: {e}"))?;
            if !(entry.file_type().is_dir()
                || entry.file_type().is_file() && expected.contains(entry.path()))
            {
                return Err(
                    "Another file remains in the download folder. Review it before cleanup.".into(),
                );
            }
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}
