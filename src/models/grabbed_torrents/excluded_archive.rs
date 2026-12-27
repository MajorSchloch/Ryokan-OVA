//! Release a single automatic RSS attempt whose entire payload was skipped.
//! The client and its files are deliberately left alone.
use super::GrabbedTorrent;
use crate::models::{episode_tags, library_activity, source_numbering};
use crate::services::{recent_episodes, release_numbering::ReleaseMapping};
use sqlx::SqlitePool;

pub(crate) const REASON: &str = "excluded_archive";
const EXPLANATION: &str = "qBittorrent skipped every file. This torrent contained only ZIP or RAR archives and no video. Ryokan will look for another source.";

// Prefer the receipt bound to this history row, client and torrent. For
// legacy jobs rss_seen is mutable. Only accept an exact feed match plus
// a single successful automatic grab with a single owner in its run.
const OWNED: &str = "
    SELECT s.anilist_id, g.release_mapping
    FROM grabbed_torrents g
    JOIN series s ON s.id=g.series_id
    JOIN download_clients c ON c.id=g.download_client_id AND c.enabled=1 AND c.kind='qbittorrent'
    JOIN episode_quality_tags t ON t.series_id=g.series_id AND t.episode_number=?1
    JOIN episode_grab_history h ON h.series_id=g.series_id AND h.episode_number=?1 AND h.state='grabbed'
    LEFT JOIN library_activity a ON a.operation_key='rss-episode:'||h.id||':'||g.download_client_id||':'||lower(g.hash)
    LEFT JOIN rss_seen r ON r.item_key='hash:'||lower(g.hash)
    JOIN rss_runs run ON g.grabbed_at BETWEEN run.started_at AND run.finished_at
    WHERE g.id=?2 AND g.hash=?3 AND g.grabbed_at=?4 AND g.series_id=?5 AND g.download_client_id=?6
      AND g.torrent_name=?7 AND g.completed_seen_at=?8 AND g.source_url=?9 AND g.indexer_id IS ?10
      AND g.state='pending' AND g.episode_numbers=json_array(?1) AND g.is_batch=0
      AND g.failure_reason='' AND g.reviewed_at IS NULL AND g.client_removed_at IS NULL
      AND g.verification='unverifiable' AND g.misgrab_action IS NULL
      AND g.imported_at IS NULL AND g.imported_episode_coverage IS NULL AND g.imported_source_paths IS NULL
      AND g.replacement_episode IS NULL AND g.library_migration_bridge IS NULL AND g.release_mapping IS NOT NULL
      AND g.replaced_by_grab_id IS NULL AND g.retired_pack_hash IS NULL
      AND t.state='grabbed' AND t.manual_override=0 AND t.needs_review=0 AND t.release_title=g.torrent_name
      AND h.release_title=g.torrent_name AND h.file_name=g.torrent_name AND h.is_batch=0
      AND h.match_phase='' AND h.match_kind='' AND h.size_bytes=0 AND t.updated_at=h.grabbed_at
      AND h.grabbed_at BETWEEN g.grabbed_at AND run.finished_at
      AND run.trigger_source='auto' AND run.status='ok' AND run.grabbed>0
      AND ?11 BETWEEN unixepoch(run.started_at)-1 AND unixepoch(g.grabbed_at)+1
      AND ((a.action='Queued' AND a.grab_id=g.id AND a.series_id=g.series_id
            AND a.provider_id=s.anilist_id AND a.detail=g.torrent_name)
        OR (a.id IS NULL AND run.grabbed=1
            AND (SELECT count(*) FROM grabbed_torrents WHERE grabbed_at BETWEEN run.started_at AND run.finished_at)=1
            AND r.is_batch=0 AND r.series_id=g.series_id AND r.title=g.torrent_name
            AND r.link=g.source_url AND g.source_url!='' AND r.created_at>=g.grabbed_at
            AND ((r.source='nyaa' AND r.source_id IS NULL AND g.indexer_id IS NULL)
              OR (r.source='direct' AND r.source_id IS NOT NULL AND g.indexer_id IS NULL)
              OR (r.source='indexer' AND r.source_id=g.indexer_id))
            AND ((r.decision='grabbed' AND r.created_at<=run.finished_at)
              OR (r.decision='rejected' AND r.reason LIKE 'Logical episode already has a current queued owner%'))))
      AND NOT EXISTS(SELECT 1 FROM episode_grab_history WHERE series_id=g.series_id
          AND episode_number=?1 AND state='grabbed' AND id!=h.id)
      AND NOT EXISTS(SELECT 1 FROM pending_grabs WHERE series_id=g.series_id OR info_hash=g.hash COLLATE NOCASE)
      AND NOT EXISTS(SELECT 1 FROM grabbed_torrent_series WHERE grab_id=g.id)
      AND NOT EXISTS(SELECT 1 FROM grabbed_torrent_numbering WHERE grab_id=g.id)
      AND NOT EXISTS(SELECT 1 FROM reviewed_pack_plans WHERE grab_id=g.id)
      AND NOT EXISTS(SELECT 1 FROM episode_edition_reviews WHERE grab_id=g.id OR
          (series_id=g.series_id AND episode=?1 AND decision IS NULL))
      AND NOT EXISTS(SELECT 1 FROM torrent_seed_reviews WHERE hash=g.hash COLLATE NOCASE
          AND (client_id!=g.download_client_id OR verdict!='Unverified' OR blocked_at IS NOT NULL OR retired_at IS NOT NULL))
      AND NOT EXISTS(SELECT 1 FROM grabbed_torrents other WHERE other.id!=g.id
          AND (other.hash=g.hash COLLATE NOCASE OR (other.state='pending' AND (
                (other.series_id=g.series_id AND ?1 IN (SELECT value FROM json_each(other.episode_numbers)))
             OR EXISTS(SELECT 1 FROM grabbed_torrent_series route WHERE route.grab_id=other.id
                AND route.series_id=g.series_id AND ?1 IN (SELECT value FROM json_each(route.episode_numbers)))))))";

pub(crate) async fn finish(
    db: &SqlitePool,
    grab: &GrabbedTorrent,
    completed_at: &str,
    added_at: i64,
) -> Result<bool, sqlx::Error> {
    let [episode] = grab.episode_numbers.as_slice() else {
        return Ok(false);
    };
    let mut event = library_activity::Event::new(
        format!("excluded-archive:{}:{}", grab.id, grab.grabbed_at),
        recent_episodes::FINISHED,
        Some(grab.series_id),
        "",
        EXPLANATION,
    );
    event.grab_id = Some(grab.id);
    event.capture_parent(db).await;
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let owners: Vec<(i64, String)> = sqlx::query_as(OWNED)
        .bind(episode)
        .bind(grab.id)
        .bind(&grab.hash)
        .bind(&grab.grabbed_at)
        .bind(grab.series_id)
        .bind(grab.download_client_id)
        .bind(&grab.torrent_name)
        .bind(completed_at)
        .bind(&grab.source_url)
        .bind(grab.indexer_id)
        .bind(added_at)
        .fetch_all(&mut *tx)
        .await?;
    let [(provider, json)] = owners.as_slice() else {
        return Ok(false);
    };
    let Ok(mapping) = serde_json::from_str::<ReleaseMapping>(json) else {
        return Ok(false);
    };
    if event.provider_id != Some(*provider)
        || mapping.anilist_id != *provider
        || !mapping.tv_series
        || mapping.validate().is_err()
        || mapping.bound_source().is_some()
        || mapping.episodes() != grab.episode_numbers
        || source_numbering::has_bound_history_in_connection(&mut tx, &grab.hash).await?
    {
        return Ok(false);
    }
    let Some(airing_at) =
        recent_episodes::monitored_airing(&mut tx, grab.series_id, *provider, *episode).await?
    else {
        return Ok(false);
    };
    event.detail =
        serde_json::json!({"episode":episode, "outcome":"held", "airing_at":airing_at, "release":grab.torrent_name}).to_string();
    if !library_activity::insert_event(&mut *tx, event).await? {
        return Ok(false);
    }
    sqlx::query(
        "UPDATE grabbed_torrents SET state='failed',failure_reason=?,import_wait=NULL WHERE id=?",
    )
    .bind(REASON)
    .bind(grab.id)
    .execute(&mut *tx)
    .await?;
    episode_tags::finish_pending_attempt(
        &mut tx,
        grab.series_id,
        *episode,
        &grab.torrent_name,
        "failed",
    )
    .await?;
    tx.commit().await?;
    Ok(true)
}
