//! A failed transfer alone never authorizes another. Only a file-level
//! rejection and the exact, still-current upgrade receipts can do that.
use super::*;
use crate::models::grabbed_torrents::{self, GrabbedTorrent};
use sqlx::SqliteConnection;

/// Also repairs pre-existing queued receipts on the first poll after update.
/// Keep the inspected file's rejection distinct from its skipped siblings.
pub(crate) async fn close(db: &mut SqliteConnection, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE episode_upgrade_outcomes AS o SET outcome=CASE WHEN EXISTS(
           SELECT 1 FROM episode_upgrade_outcomes r
           WHERE r.grab_id=o.grab_id AND r.grabbed_at=o.grabbed_at
             AND r.series_id=o.series_id AND r.provider_id=o.provider_id
             AND r.import_rejection IN ('subtitles','dialogue_audio','resolution','target_audio','below_target','header_resolution'))
           THEN 'pack_rejected' ELSE 'pack_failed' END
         WHERE o.grab_id=? AND o.outcome='queued' AND EXISTS(
           SELECT 1 FROM grabbed_torrents g JOIN series s ON s.id=g.series_id
           WHERE g.id=o.grab_id AND g.grabbed_at=o.grabbed_at AND g.series_id=o.series_id
             AND s.anilist_id=o.provider_id AND g.state='failed' AND g.failure_reason=?
             AND g.hash LIKE 'receive-%' AND json_extract(g.release_mapping,'$.stranded_upgrade')=1
             AND o.episode IN (SELECT value FROM json_each(g.episode_numbers)))")
        .bind(id).bind(grabbed_torrents::RECEIVE_REJECTED).execute(db).await?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Check {
    Immediate,
    Scheduled,
}

// Check once before searching and again in the replacement transaction.
// A newer check, partial import, review, changed claim or manual action wins.
pub(crate) async fn current(
    db: &mut SqliteConnection,
    old: &GrabbedTorrent,
    check: Check,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM grabbed_torrents g JOIN series s ON s.id=g.series_id
         WHERE g.id=?1 AND g.series_id=?2 AND g.hash=?3 AND g.grabbed_at=?4 AND g.download_client_id=?5
           AND g.episode_numbers=?6 AND g.state='failed' AND g.failure_reason=?7
           AND g.imported_at IS NULL AND g.imported_episode_coverage IS NULL
           AND g.client_removed_at IS NULL AND g.is_batch=1 AND g.replacement_episode IS NULL
           AND g.library_migration_bridge IS NULL AND g.misgrab_action IS NULL
           AND coalesce(g.verification,'') IN ('','unverifiable')
           AND NOT EXISTS(SELECT 1 FROM grabbed_torrent_series WHERE grab_id=g.id)
           AND NOT EXISTS(SELECT 1 FROM episode_edition_reviews WHERE grab_id=g.id)
           AND NOT EXISTS(SELECT 1 FROM reviewed_pack_plans WHERE grab_id=g.id)
           AND NOT EXISTS(SELECT 1 FROM json_each(g.episode_numbers) ep WHERE NOT EXISTS(
             SELECT 1 FROM episode_upgrade_outcomes o WHERE o.series_id=g.series_id AND o.provider_id=s.anilist_id
               AND o.episode=ep.value AND o.grab_id=g.id AND o.grabbed_at=g.grabbed_at AND o.outcome=?8))
           AND EXISTS(SELECT 1 FROM episode_upgrade_outcomes o
             WHERE o.series_id=g.series_id AND o.provider_id=s.anilist_id AND o.grab_id=g.id
               AND o.grabbed_at=g.grabbed_at AND o.episode IN (SELECT value FROM json_each(g.episode_numbers))
               AND ((g.completed_seen_at IS NOT NULL AND o.import_rejection IN
                     ('subtitles','dialogue_audio','resolution','target_audio','below_target'))
                 OR (g.completed_seen_at IS NULL AND o.import_rejection='header_resolution')))
           AND NOT EXISTS(SELECT 1 FROM grabbed_torrents later
             WHERE later.series_id=g.series_id AND later.id>g.id AND (json_array_length(later.episode_numbers)=0
               OR EXISTS(SELECT 1 FROM json_each(later.episode_numbers) WHERE value IN
                 (SELECT value FROM json_each(g.episode_numbers))))))")
        .bind(old.id).bind(old.series_id).bind(&old.hash).bind(&old.grabbed_at).bind(old.download_client_id)
        .bind(serde_json::json!(old.episode_numbers).to_string()).bind(grabbed_torrents::RECEIVE_REJECTED)
        .bind(match check { Check::Immediate => "pack_rejected", Check::Scheduled => "pack_retry_checked" })
        .fetch_one(db).await
}

pub(super) async fn checked(
    db: &mut SqliteConnection,
    grab: &GrabbedTorrent,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE episode_upgrade_outcomes SET outcome='pack_retry_checked',checked_at=unixepoch()
        WHERE series_id=? AND grab_id=? AND grabbed_at=? AND outcome='pack_rejected'",
    )
    .bind(grab.series_id)
    .bind(grab.id)
    .bind(&grab.grabbed_at)
    .execute(db)
    .await?;
    Ok(())
}

/// Reserve private slots before ordinary episode or grouped pack dispatch.
/// Only a complete, unchanged selection can enter the scheduled retry.
pub(super) async fn reserve(
    db: &sqlx::SqlitePool,
    sid: i64,
    provider: i64,
    targets: &mut Vec<(auto_search::SearchTarget, ClassificationResult)>,
) -> Result<Vec<GrabbedTorrent>, String> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT g.id,json_group_array(o.episode) FROM episode_upgrade_outcomes o JOIN grabbed_torrents g
           ON g.id=o.grab_id AND g.series_id=o.series_id AND g.grabbed_at=o.grabbed_at
         WHERE o.series_id=? AND o.provider_id=? AND o.outcome IN ('queued','pack_rejected','pack_retry_checked')
           AND g.hash LIKE 'receive-%' AND g.state='failed' AND g.failure_reason=?
           AND json_extract(g.release_mapping,'$.stranded_upgrade')=1
           AND o.episode IN (SELECT value FROM json_each(g.episode_numbers))
         GROUP BY g.id ORDER BY g.id DESC")
        .bind(sid).bind(provider).bind(grabbed_torrents::RECEIVE_REJECTED)
        .fetch_all(db).await.map_err(|e|e.to_string())?;
    let mut groups = Vec::new();
    for (id, json) in rows {
        let mut episodes: Vec<i32> = serde_json::from_str(&json).map_err(|e| e.to_string())?;
        episodes.sort_unstable();
        let before = targets.len();
        targets.retain(|(target, _)| {
            !matches!(target, auto_search::SearchTarget::Episode(ep) if episodes.contains(ep))
        });
        if before - targets.len() == episodes.len()
            && let Some(grab) = grabbed_torrents::get_by_id(db, id)
                .await
                .map_err(|e| e.to_string())?
            && grab.episode_numbers == episodes
        {
            let mut connection = db.acquire().await.map_err(|e| e.to_string())?;
            if current(&mut connection, &grab, Check::Scheduled)
                .await
                .map_err(|e| e.to_string())?
            {
                groups.push(grab);
                continue;
            }
        }
        if before != targets.len() {
            logger::info(
                db,
                LogCategory::AutoSearch,
                "Private upgrade held until its entire selection is eligible",
                &format!("series={sid}, grab={id}, reserved={episodes:?}"),
            )
            .await;
        }
    }
    Ok(groups)
}

/// At most one extra search per rejection. No timer or in-memory job queue:
/// pending work survives restarts. Further attempts use the upgrade schedule.
pub(in crate::services) async fn poll(
    state: &AppState,
    cfg: &config::Config,
) -> Result<(), sqlx::Error> {
    let db = &state.db;
    let id: Option<i64> = sqlx::query_scalar(
        "SELECT g.id FROM episode_upgrade_outcomes o JOIN grabbed_torrents g
           ON g.id=o.grab_id AND g.series_id=o.series_id AND g.grabbed_at=o.grabbed_at
         JOIN series s ON s.id=o.series_id AND s.anilist_id=o.provider_id
         WHERE o.outcome IN ('queued','pack_rejected') AND g.hash LIKE 'receive-%' AND g.state='failed'
           AND g.failure_reason=? AND json_extract(g.release_mapping,'$.stranded_upgrade')=1
           AND o.episode IN (SELECT value FROM json_each(g.episode_numbers))
         ORDER BY o.checked_at,g.id LIMIT 1")
        .bind(grabbed_torrents::RECEIVE_REJECTED).fetch_optional(db).await?;
    let Some(id) = id else { return Ok(()) };
    let Some(grab) = grabbed_torrents::get_by_id(db, id).await? else {
        return Ok(());
    };
    let mut connection = db.acquire().await?;
    close(&mut connection, id).await?;
    if !rotation::enabled(cfg)
        || !crate::services::receive_only::configured()
        || UPGRADE_LOCK.try_lock().is_err()
    {
        return Ok(());
    }
    if current(&mut connection, &grab, Check::Immediate).await? {
        rotation::schedule(state, &grab, None);
    } else {
        checked(&mut connection, &grab).await?;
    }
    Ok(())
}
