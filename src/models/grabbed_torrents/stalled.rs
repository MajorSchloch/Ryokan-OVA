//! Reconcile a pause of one exact incomplete source with its episode history.
use sqlx::SqlitePool;

use super::GrabbedTorrent;
use crate::models::library_activity;

pub(crate) const REASON: &str = "download_stalled";
pub(crate) const PAUSE_INTENT: &str = "download_stall_pause:";

pub(crate) async fn current(
    db: &SqlitePool,
    grab: &GrabbedTorrent,
    episode: i32,
) -> Result<Option<(String, i64)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT g.failure_reason,unixepoch(g.grabbed_at) FROM grabbed_torrents g
         WHERE g.id=? AND g.hash=? AND g.grabbed_at=? AND g.download_client_id=?
           AND g.state='pending' AND g.completed_seen_at IS NULL
           AND g.library_migration_bridge IS NULL AND g.replacement_episode IS NULL
           AND COALESCE(g.verification,'')!='misgrab' AND unixepoch(g.grabbed_at) IS NOT NULL
           AND (SELECT count(*) FROM grabbed_torrents WHERE lower(hash)=lower(g.hash))=1
           AND NOT EXISTS(SELECT 1 FROM grabbed_torrent_series WHERE grab_id=g.id)
           AND NOT EXISTS(SELECT 1 FROM pending_grabs WHERE lower(info_hash)=lower(g.hash))
           AND EXISTS(SELECT 1 FROM episode_monitor_state
                      WHERE series_id=g.series_id AND episode_number=? AND monitored=1)",
    )
    .bind(grab.id)
    .bind(&grab.hash)
    .bind(&grab.grabbed_at)
    .bind(grab.download_client_id)
    .bind(episode)
    .fetch_optional(db)
    .await
}

pub(crate) async fn set_intent(
    db: &SqlitePool,
    grab: &GrabbedTorrent,
    expected: &str,
    value: &str,
) -> Result<bool, sqlx::Error> {
    let updated = sqlx::query(
        "UPDATE grabbed_torrents SET failure_reason=?
         WHERE id=? AND hash=? AND grabbed_at=? AND download_client_id=?
           AND state='pending' AND completed_seen_at IS NULL AND failure_reason=?",
    )
    .bind(value)
    .bind(grab.id)
    .bind(&grab.hash)
    .bind(&grab.grabbed_at)
    .bind(grab.download_client_id)
    .bind(expected)
    .execute(db)
    .await?;
    Ok(updated.rows_affected() == 1)
}

pub(crate) async fn finish(
    db: &SqlitePool,
    grab: &GrabbedTorrent,
    episode: i32,
    intent: &str,
) -> Result<(), sqlx::Error> {
    let mut event = library_activity::Event::new(
        format!("download-stalled:{}:{}", grab.id, grab.grabbed_at),
        "Held",
        Some(grab.series_id),
        "",
        "Paused a stalled download. Source files were kept and another source can be tried.",
    );
    event.grab_id = Some(grab.id);
    event.detail = grab.torrent_name.clone();
    event.capture_parent(db).await;
    let mut tx = db.begin().await?;
    let updated = sqlx::query(
        "UPDATE grabbed_torrents SET state='failed',failure_reason=?
         WHERE id=? AND hash=? AND grabbed_at=? AND download_client_id=?
           AND state='pending' AND completed_seen_at IS NULL AND failure_reason=?",
    )
    .bind(REASON)
    .bind(grab.id)
    .bind(&grab.hash)
    .bind(&grab.grabbed_at)
    .bind(grab.download_client_id)
    .bind(intent)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() == 1 {
        crate::models::episode_tags::finish_pending_attempt(
            &mut tx,
            grab.series_id,
            episode,
            &grab.torrent_name,
            "failed",
        )
        .await?;
        sqlx::query(
            "UPDATE episode_quality_tags SET state='',updated_at=CURRENT_TIMESTAMP
             WHERE series_id=? AND episode_number=? AND release_title=?
               AND state='grabbed' AND manual_override=1",
        )
        .bind(grab.series_id)
        .bind(episode)
        .bind(&grab.torrent_name)
        .execute(&mut *tx)
        .await?;
        library_activity::insert_event(&mut *tx, event).await?;
    }
    tx.commit().await
}
