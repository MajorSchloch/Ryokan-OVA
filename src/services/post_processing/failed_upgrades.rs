//! A failed upgrade describes the download attempt. The working library file
//! can have a different quality, even when the client failed before import.
use std::{collections::HashMap, path::Path};

use crate::AppState;
use crate::models::{episode_tags, series::Series};
use crate::services::{manual_import::import::IMPORT_LOCK, media, source, source_ffprobe};

async fn has_receipt(
    db: &sqlx::SqlitePool,
    series_id: i64,
    ep: i32,
    path: &Path,
    size: u64,
) -> Result<bool, sqlx::Error> {
    let prefix = format!("manual:{series_id}:{}:", path.display());
    // Manual imports retain their path through an in-place library transcode.
    // Native imports record the basename, actual file size, and episode.
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM library_activity WHERE series_id = ?1 AND action IN ('Imported','Replaced')
            AND substr(operation_key,1,length(?2)) = ?2 AND length(operation_key) > length(?2)
            AND substr(operation_key,length(?2) + 1) NOT GLOB '*[^0-9]*')
         OR EXISTS(SELECT 1 FROM episode_grab_history WHERE series_id = ?1 AND episode_number = ?3
            AND state = 'completed' AND file_name = ?4 AND size_bytes = ?5)",
    )
    .bind(series_id)
    .bind(&prefix)
    .bind(ep)
    .bind(path.file_name().and_then(|s| s.to_str()))
    .bind(i64::try_from(size).unwrap_or(-1))
    .fetch_one(db)
    .await
}

pub(super) async fn repair(
    state: &AppState,
    root: &str,
    series: &Series,
    failed: &HashMap<i32, String>,
) -> Result<(), sqlx::Error> {
    let Ok(files) = media::scan_series_folder_checked(root, series).await else {
        return Ok(());
    };
    let directory = Path::new(root).join(&series.folder_name);
    let mut verified = Vec::new();
    for file in &files {
        let path = directory.join(&file.filename);
        let mut slots = Vec::new();
        for ep in file.episodes() {
            if let Some(release) = failed.get(&ep)
                && files.iter().filter(|f| f.holds(ep)).count() == 1
                && has_receipt(&state.db, series.id, ep, &path, file.size_bytes).await?
            {
                slots.push((ep, release));
            }
        }
        if slots.is_empty() {
            continue;
        }
        let Ok(probe) = source_ffprobe::probe_cached(&state.db, &path).await else {
            continue;
        };
        let Some(observed_resolution) = source_ffprobe::scan_ffprobe_json(&probe.json).resolution
        else {
            continue;
        };
        let classification = source::classify_post_download(
            &state.db,
            &path,
            Some(&directory),
            path.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&file.filename),
            Some(source::SeriesContext {
                status: &series.status,
                season_year: series.season_year,
                end_year: series.end_year,
            }),
            false,
        )
        .await;
        if classification.resolution == observed_resolution {
            verified.push((file, probe.identity, classification, slots));
        }
    }
    if verified.is_empty() {
        return Ok(());
    }
    // Probing happens outside the placement locks. Recheck the file identity,
    // the series directory and uniqueness before committing any result.
    let _post = super::POST_PROC_LOCK.lock().await;
    let Ok(_manual) = IMPORT_LOCK.try_lock() else {
        return Ok(());
    };
    let Some(current) = crate::models::series::get_by_id(&state.db, series.id).await? else {
        return Ok(());
    };
    if current.anilist_id != series.anilist_id
        || current.folder_name != series.folder_name
        || !crate::models::config::get_config(&state.db)
            .await?
            .is_some_and(|cfg| cfg.media_root == root)
    {
        return Ok(());
    }
    let Ok(files) = media::scan_series_folder_checked(root, &current).await else {
        return Ok(());
    };
    let mut restored = 0;
    for (file, identity, classification, slots) in verified {
        let current_identity = tokio::fs::metadata(directory.join(&file.filename))
            .await
            .ok()
            .and_then(|meta| source_ffprobe::FileIdentity::from_metadata(&meta).ok());
        if current_identity.as_ref() != Some(&identity) {
            continue;
        }
        for (ep, failed_release) in slots {
            let mut owners = files.iter().filter(|f| f.holds(ep));
            if owners.next().is_some_and(|f| f.filename == file.filename) && owners.next().is_none()
            {
                restored += usize::from(
                    episode_tags::restore_installed_tag(
                        &state.db,
                        series.id,
                        ep,
                        failed_release,
                        &file.filename,
                        &classification,
                    )
                    .await?,
                );
            }
        }
    }
    if restored > 0 {
        tracing::info!(
            series_id = series.id,
            restored,
            "Restored installed episode quality after failed downloads"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{library_activity, media_probe_cache};
    use crate::services::source_ffprobe::FileIdentity;

    #[tokio::test]
    async fn failed_upgrade_repairs_only_a_unique_verified_install_and_preserves_attempts() {
        let db = crate::test_support::in_memory_pool().await;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_str().unwrap();
        sqlx::query("INSERT INTO config(id,media_root) VALUES(1,?)")
            .bind(root)
            .execute(&db)
            .await
            .unwrap();
        let id = crate::test_support::seed_series(&db, 12, "Example").await;
        let directory = temp.path().join("Example");
        std::fs::create_dir(&directory).unwrap();
        for ep in 1..=7 {
            sqlx::query("INSERT INTO episode_quality_tags(series_id,episode_number,state,release_title,quality_tag,source,resolution,manual_override) VALUES(?,?,'failed','Failed 1080p','WEB-1080p','Web','1080p',?)")
                .bind(id)
                .bind(ep)
                .bind(ep == 5)
                .execute(&db).await.unwrap();
            sqlx::query("INSERT INTO episode_grab_history(series_id,episode_number,state,release_title) VALUES(?,?,'failed','Failed 1080p')")
                .bind(id).bind(ep).execute(&db).await.unwrap();
            if ep == 7 {
                continue; // Missing file.
            }
            let path = directory.join(format!("Example S01E{ep:02} [720p BD].mkv"));
            std::fs::write(&path, b"episode fixture").unwrap();
            let meta = path.metadata().unwrap();
            let identity = FileIdentity::from_metadata(&meta).unwrap();
            let json = if ep == 4 {
                r#"{"streams":[]}"#
            } else {
                r#"{"streams":[{"codec_type":"video","width":960,"height":720}]}"#
            };
            media_probe_cache::upsert_identified(
                &db,
                path.canonicalize().unwrap().to_str().unwrap(),
                &identity.cache_key(),
                meta.len() as i64,
                json,
            )
            .await;
            if ep == 2 {
                // Native import with a matching per-episode landed file receipt.
                sqlx::query("INSERT INTO episode_grab_history(series_id,episode_number,state,release_title,file_name,size_bytes) VALUES(?,?,'completed','Previous',?,?)")
                    .bind(id).bind(ep).bind(path.file_name().unwrap().to_str()).bind(meta.len() as i64).execute(&db).await.unwrap();
            } else if ep != 6 {
                library_activity::try_append(
                    &db,
                    library_activity::Event::new(
                        format!("manual:{id}:{}:123", path.display()),
                        "Imported",
                        Some(id),
                        "Example",
                        "Manual import",
                    ),
                )
                .await
                .unwrap();
            }
            if ep == 3 {
                std::fs::copy(&path, directory.join("Other S01E03.mkv")).unwrap();
            }
        }
        let state = crate::test_support::build_test_app_state(db.clone(), None);
        super::super::scan_series_for_unclassified(&state, id).await;
        let tags = episode_tags::get_for_series(&db, id).await.unwrap();
        for ep in [1, 2] {
            assert_eq!(tags[&ep].state, "completed");
            assert_eq!(tags[&ep].resolution, "720p");
            assert!(tags[&ep].release_title.contains("[720p BD]"));
        }
        for ep in 3..=7 {
            assert_eq!(tags[&ep].state, "failed");
        }
        super::super::scan_series_for_unclassified(&state, id).await;
        let failed: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM episode_grab_history WHERE state='failed'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(failed, 7);
        let active: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM episode_grab_history WHERE state='completed'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(active, 1);
    }
}
