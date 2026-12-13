//! Preserve the inspected file and its actual episode route after a definite
//! minimum failure. The observation can outlive a grab. It does not authorize removal.
use std::path::Path;

use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use crate::models::{grabbed_torrents::GrabbedTorrent, library_activity, series::Series};
use crate::services::{download_client::nzbget, media_info::FileIdentity};

#[allow(clippy::too_many_arguments)]
pub(super) async fn record(
    db: &SqlitePool,
    grab: &GrabbedTorrent,
    completed_at: &str,
    root: &str,
    relative_path: &str,
    inspected: &FileIdentity,
    target: &Series,
    episodes: &[i32],
    reason: &str,
) -> Result<bool, sqlx::Error> {
    let Some(client_id) = grab.download_client_id else {
        return Ok(false);
    };
    let folder = Path::new(root);
    let source = folder.join(relative_path);
    if !nzbget::owns_job_key(&grab.hash, client_id)
        || !folder.is_absolute()
        || super::validate_relative_path_fragment(relative_path).is_err()
        || inspected.inode.is_none()
        || inspected.device.is_none()
        || episodes.is_empty()
        || episodes.iter().any(|ep| *ep <= 0)
        || tokio::fs::canonicalize(&source).await.ok().as_ref() != Some(&source)
        || super::retained_cleanup::identity(&source).await.as_ref() != Some(inspected)
    {
        return Ok(false);
    }

    let detail = json!({
        "version": 1,
        "release": grab.torrent_name,
        "grab_id": grab.id,
        "grabbed_at": grab.grabbed_at,
        "completed_seen_at": completed_at,
        "job_key": grab.hash,
        "download_client_id": client_id,
        "owner_series_id": grab.series_id,
        "series_id": target.id,
        "provider_id": target.anilist_id,
        "episodes": episodes,
        "source_root": root,
        "relative_path": relative_path,
        "source_identity": inspected.cache_key(),
        "failure": reason,
    })
    .to_string();
    let key = format!(
        "download_file_rejected:{}",
        hex::encode(Sha256::digest(detail.as_bytes()))
    );
    let mut event = library_activity::Event::new(
        key,
        "Download file rejected",
        Some(target.id),
        &target.title,
        reason,
    );
    event.provider_id = Some(target.anilist_id);
    event.grab_id = Some(grab.id);
    event.detail = detail;
    event.capture_parent(db).await;

    // The native key can be reused. Match the attempt, client and observed
    // job directory in the same writer transaction as the append.
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let current: bool = sqlx::query_scalar(
        "SELECT EXISTS (
        SELECT 1 FROM grabbed_torrents g JOIN download_clients d ON d.id=g.download_client_id
        JOIN series s ON s.id=? AND s.anilist_id=?
        WHERE g.id=? AND g.hash=? AND g.series_id=? AND g.torrent_name=?
        AND g.grabbed_at=? AND g.completed_seen_at=? AND g.download_client_id=?
        AND g.client_content_path=? AND g.state='pending' AND d.kind='nzbget'
        AND g.library_migration_bridge IS NULL)",
    )
    .bind(target.id)
    .bind(target.anilist_id)
    .bind(grab.id)
    .bind(&grab.hash)
    .bind(grab.series_id)
    .bind(&grab.torrent_name)
    .bind(&grab.grabbed_at)
    .bind(completed_at)
    .bind(client_id)
    .bind(root)
    .fetch_one(&mut *tx)
    .await?;
    let inserted = current && library_activity::insert_event(&mut *tx, event).await?;
    if inserted {
        sqlx::query("INSERT INTO failed_source_checks(rejection_id) VALUES(last_insert_rowid())")
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(inserted)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{
        models::{grabbed_torrents, series},
        test_support::{in_memory_pool, seed_series},
    };

    #[tokio::test]
    async fn only_records_the_stable_file_and_current_attempt_with_its_actual_episode_route() {
        let db = in_memory_pool().await;
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let root = folder.to_str().unwrap();
        let file = "Bonus 01.mkv";
        let path = folder.join(file);
        std::fs::write(&path, "source").unwrap();
        let inspected = crate::services::post_processing::retained_cleanup::identity(&path)
            .await
            .unwrap();
        let owner = seed_series(&db, 101, "Series").await;
        let target_id = seed_series(&db, 102, "Side story").await;
        let target = series::get_by_id(&db, target_id).await.unwrap().unwrap();
        sqlx::query("INSERT INTO download_clients(id,name,kind,url) VALUES(9,'NZB','nzbget','http://example.invalid')")
            .execute(&db).await.unwrap();
        let job_key = format!("nzbget-9-{}", "a".repeat(96));
        let grab_id = sqlx::query("INSERT INTO grabbed_torrents(hash,torrent_name,series_id,download_client_id,state,grabbed_at,completed_seen_at,client_content_path) VALUES(?,'Pack',?,9,'pending','first','complete',?)")
            .bind(&job_key).bind(owner).bind(root).execute(&db).await.unwrap().last_insert_rowid();
        let grab = grabbed_torrents::get_by_id(&db, grab_id)
            .await
            .unwrap()
            .unwrap();
        let write = |time| {
            record(
                &db,
                &grab,
                time,
                root,
                file,
                &inspected,
                &target,
                &[1, 2],
                "Media rejected: below minimum",
            )
        };
        assert!(!write("earlier").await.unwrap());
        assert!(write("complete").await.unwrap());
        assert!(!write("complete").await.unwrap());
        let detail:String=sqlx::query_scalar("SELECT detail FROM library_activity WHERE action='Download file rejected' AND series_id=? AND grab_id=?")
            .bind(target_id).bind(grab_id).fetch_one(&db).await.unwrap();
        let data: serde_json::Value = serde_json::from_str(&detail).unwrap();
        assert_eq!(data["episodes"], json!([1, 2]));
        assert_eq!(data["provider_id"], 102);
        assert_eq!(data["job_key"], job_key);
        assert_eq!(data["source_root"], root);
        assert_eq!(data["relative_path"], file);
        assert_eq!(data["source_identity"], inspected.cache_key());
        std::fs::write(&path, "another video").unwrap();
        assert!(
            !record(
                &db,
                &grab,
                "complete",
                root,
                file,
                &inspected,
                &target,
                &[3],
                "Media rejected: below minimum"
            )
            .await
            .unwrap()
        );
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM library_activity WHERE action='Download file rejected'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(count, 1);
    }
}
