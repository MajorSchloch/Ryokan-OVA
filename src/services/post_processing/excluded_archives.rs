//! An all-skipped qBittorrent payload can be reported as seeding with zero
//! selected bytes. It will never finish a video. No archive is opened here.
use crate::AppState;
use crate::handlers::settings::CONFIG_WRITE_LOCK;
use crate::models::{
    config,
    grabbed_torrents::{GrabbedTorrent, excluded_archive},
};
use crate::services::{
    download_client::{
        DownloadClient, DownloadFile, DownloadItem, normalize_info_hash,
        source_guard::SOURCE_ACTION_LOCK,
    },
    recent_episodes,
};
use std::sync::Arc;

pub(super) fn only_skipped_archives(files: &[DownloadFile]) -> bool {
    let mut names = std::collections::HashSet::new();
    !files.is_empty()
        && files.iter().all(|file| {
            !file.wanted
                && file.progress == 0.0
                && file.size > 0
                && super::validate_relative_path_fragment(&file.name).is_ok()
                && names.insert(&file.name)
                && std::path::Path::new(&file.name)
                    .extension()
                    .is_some_and(|ext| {
                        ext.eq_ignore_ascii_case("zip") || ext.eq_ignore_ascii_case("rar")
                    })
        })
}

pub(super) async fn release(
    state: &AppState,
    grab: &GrabbedTorrent,
    client_id: i64,
    client: &Arc<dyn DownloadClient>,
    item: &DownloadItem,
    files: &[DownloadFile],
    completed_at: &str,
) -> Result<bool, String> {
    if grab.is_batch
        || grab.episode_numbers.len() != 1
        || grab.download_client_id != Some(client_id)
        || item.state != "stalledUP"
        || item.progress != 0.0
        || item.size != 0
        || item.dlspeed != 0
    {
        return Ok(false);
    }
    let Some(hash) =
        normalize_info_hash(&grab.hash).filter(|hash| item.hash.eq_ignore_ascii_case(hash))
    else {
        return Ok(false);
    };

    // The import lock is already held. Re-read native evidence before taking
    // the SQLite write lock, keeping network waits out of the transaction.
    let _config = CONFIG_WRITE_LOCK.lock().await;
    let _actions = SOURCE_ACTION_LOCK.write().await;
    if state
        .client_by_id(client_id)
        .await
        .is_none_or(|current| !Arc::ptr_eq(&current, client))
        || !config::get_config(&state.db)
            .await
            .map_err(|e| e.to_string())?
            .is_some_and(|cfg| recent_episodes::enabled(&cfg) && cfg.auto_redownload_failed)
    {
        return Ok(false);
    }
    let Some(added_at) = client.confirm_skipped_manifest(&hash, files).await? else {
        return Ok(false);
    };
    excluded_archive::finish(&state.db, grab, completed_at, added_at)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_nonempty_list_of_skipped_archives_qualifies() {
        let archive = DownloadFile {
            name: "a.rar".into(),
            size: 3,
            progress: 0.0,
            wanted: false,
        };
        assert!(!only_skipped_archives(&[]));
        for other in [
            "other.mkv",
            "other.nfo",
            "other.7z",
            "../other.zip",
            "a.rar",
        ] {
            let file = DownloadFile {
                name: other.into(),
                ..archive.clone()
            };
            assert!(!only_skipped_archives(&[archive.clone(), file]));
        }
        assert!(!only_skipped_archives(&[DownloadFile {
            wanted: true,
            ..archive
        }]));
    }
}
