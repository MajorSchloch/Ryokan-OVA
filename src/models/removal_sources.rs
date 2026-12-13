//! Download ownership survives removal of a library entry and its grab rows.
use sqlx::{FromRow, SqlitePool};
mod retention;
pub(crate) use retention::guard_source;

// Use the same projection before moving the folder and inside the final
// catalog transaction. A grab can arrive while a large recycle copy runs.
const SNAPSHOT: &str = "
    INSERT INTO removed_release_downloads
        (grab_id, grabbed_at, hash, series_id, provider_id, title, job, client_id,
         client_kind, prior_state, content_path, evidence)
    SELECT g.id, coalesce(g.grabbed_at,''), g.hash, s.id, s.anilist_id, s.title,
        g.torrent_name, g.download_client_id,
        CASE WHEN g.hash LIKE 'nzbget-%' THEN 'nzbget'
             WHEN g.hash LIKE 'receive-%' THEN 'receive-only'
             ELSE coalesce(nullif(d.kind,''),g.client_type,'') END,
        g.state, coalesce(g.client_content_path,''),
        json_object(
            'owner',g.series_id,'seed_rules',g.respect_seed_rules,
            'seed_review',(SELECT json_object('verdict',v.verdict,'control',v.control,'reason',v.reason)
               FROM torrent_seed_reviews v WHERE v.client_id=g.download_client_id
                 AND v.hash=g.hash COLLATE NOCASE AND v.retired_at IS NULL),
            'route_label',d.label,'route_updated',d.updated_at,
            'sibling_routes',(SELECT json_group_array(json_object(
                'series',r.series_id,'provider_id',related.anilist_id,'title',related.title,
                'files',r.file_indices,'episodes',r.episode_numbers,'offset',r.episode_offset,
                'subtitle',r.matched_subtitle)) FROM grabbed_torrent_series r
                JOIN series related ON related.id=r.series_id WHERE r.grab_id=g.id),
            'client_id',g.download_client_id,'content_path',g.client_content_path,'state',g.state,
            'episodes',g.episode_numbers,'source_paths',g.imported_source_paths,
            'coverage',g.imported_episode_coverage,'prior_client_removal',g.client_removed_at,
            'cleanup_receipt',g.nzbget_cleanup_receipt,'verification',g.verification,
            'failure',g.failure_reason,'release_mapping',g.release_mapping,
            'numbering',(SELECT snapshot FROM grabbed_torrent_numbering WHERE grab_id=g.id),
            'pack_plan',(SELECT plan FROM reviewed_pack_plans WHERE grab_id=g.id),
            'source_files',(SELECT json_group_array(json_object(
                'source',r.source,'source_identity',r.source_identity,
                'library',r.library,'library_identity',r.library_identity,
                'episodes',r.episodes_json,'status',r.status))
                FROM retained_download_files r WHERE r.grab_id=g.id AND r.grabbed_at=g.grabbed_at),
            'review_files',(SELECT json_group_array(json_object(
                'source',r.source_path,'source_identity',r.source_identity,
                'library',r.current_path,'library_identity',r.current_identity,'reason',r.reason))
                FROM episode_edition_reviews r WHERE r.grab_id=g.id AND r.decision IS NULL))
    FROM grabbed_torrents g JOIN series s ON s.id=OWNER
    LEFT JOIN download_clients d ON d.id=g.download_client_id
    WHERE (g.series_id=s.id OR EXISTS (SELECT 1 FROM grabbed_torrent_series r WHERE r.grab_id=g.id AND r.series_id=s.id))
    ON CONFLICT(series_id, grab_id, grabbed_at, hash) DO UPDATE SET
       final_evidence=excluded.evidence, status='held',
       reason='Download ownership changed during removal. Review the saved source records.'
    WHERE (removed_release_downloads.evidence != excluded.evidence AND NOT (
          removed_release_downloads.status='verified_cleanup'
          AND json_type(excluded.evidence,'$.prior_client_removal')='text'
          AND json_remove(removed_release_downloads.evidence,'$.prior_client_removal')=
              json_remove(excluded.evidence,'$.prior_client_removal')))
       OR removed_release_downloads.content_path != excluded.content_path
       OR removed_release_downloads.prior_state != excluded.prior_state
       OR removed_release_downloads.client_id IS NOT excluded.client_id";

pub(crate) async fn migrate(db: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS release_removal_requests (
            series_id INTEGER PRIMARY KEY REFERENCES series(id) ON DELETE CASCADE);
         CREATE TABLE IF NOT EXISTS removed_release_downloads (
            id INTEGER PRIMARY KEY, grab_id INTEGER NOT NULL, grabbed_at TEXT NOT NULL, hash TEXT NOT NULL,
            series_id INTEGER NOT NULL, provider_id INTEGER NOT NULL, title TEXT NOT NULL, job TEXT NOT NULL,
            client_id INTEGER, client_kind TEXT NOT NULL, prior_state TEXT NOT NULL, content_path TEXT NOT NULL,
            evidence TEXT NOT NULL, final_evidence TEXT, recorded_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            status TEXT NOT NULL DEFAULT 'captured',
            reason TEXT NOT NULL DEFAULT 'Removal ended before Ryokan verified the download files.',
            UNIQUE(series_id, grab_id, grabbed_at, hash));
         CREATE INDEX IF NOT EXISTS removed_release_downloads_series ON removed_release_downloads(series_id);"
    ).execute(db).await?;
    Ok(())
}

// The caller holds the same SQLite write transaction that will delete the
// release. Re-read all its grabs here, including arrivals during recycling.
pub(crate) async fn capture_before_removal(
    db: &mut sqlx::SqliteConnection,
    series_id: i64,
) -> Result<(), sqlx::Error> {
    let owner = "(SELECT series_id FROM release_removal_requests WHERE series_id=?)";
    sqlx::query(sqlx::AssertSqlSafe(SNAPSHOT.replace("OWNER", owner)))
        .bind(series_id)
        .execute(db)
        .await?;
    Ok(())
}

#[derive(Clone, Debug, FromRow)]
pub struct RemovalSource {
    pub title: String,
    pub job: String,
    pub reason: String,
    pub grab_id: i64,
    pub client_kind: String,
    pub content_path: String,
}

pub async fn unresolved(db: &SqlitePool) -> Result<Vec<RemovalSource>, sqlx::Error> {
    sqlx::query_as(
        "SELECT title,job,reason,grab_id,client_kind,coalesce(json_extract(final_evidence,'$.content_path'),content_path) AS content_path FROM removed_release_downloads r
         WHERE status IN ('captured','held','protected')
           AND NOT EXISTS(SELECT 1 FROM series s WHERE s.id=r.series_id)
         ORDER BY id DESC",
    )
    .fetch_all(db)
    .await
}

#[derive(Debug, FromRow)]
pub(crate) struct Snapshot {
    pub id: i64,
    pub grab_id: i64,
    pub grabbed_at: String,
    pub hash: String,
    pub client_id: Option<i64>,
    pub client_kind: String,
    pub prior_state: String,
    pub content_path: String,
    pub evidence: String,
}

pub(crate) async fn capture(db: &SqlitePool, series_id: i64) -> Result<Vec<Snapshot>, sqlx::Error> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("INSERT OR IGNORE INTO release_removal_requests SELECT id FROM series WHERE id=?")
        .bind(series_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(sqlx::AssertSqlSafe(SNAPSHOT.replace("OWNER", "?")))
        .bind(series_id)
        .execute(&mut *tx)
        .await?;
    let rows = sqlx::query_as(
        "SELECT r.* FROM removed_release_downloads r JOIN grabbed_torrents g
           ON g.id=r.grab_id AND g.hash=r.hash AND coalesce(g.grabbed_at,'')=r.grabbed_at
         WHERE r.series_id=? AND r.status IN ('captured','held') AND r.final_evidence IS NULL ORDER BY r.grab_id",
    ).bind(series_id).fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(rows)
}

pub(crate) async fn cancel_capture(db: &SqlitePool, series_id: i64) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    sqlx::query("DELETE FROM release_removal_requests WHERE series_id=?")
        .bind(series_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM removed_release_downloads WHERE series_id=? AND status='captured'")
        .bind(series_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

// A newly queued grab can arrive between the slow folder move and the catalog
// transaction. That transaction archived it before cascading its live row.
pub(crate) async fn late_jobs(
    db: &SqlitePool,
    series_id: i64,
) -> Result<Vec<Snapshot>, sqlx::Error> {
    sqlx::query_as(
        "SELECT * FROM removed_release_downloads r WHERE series_id=? AND status='captured'
        AND NOT EXISTS(SELECT 1 FROM series s WHERE s.id=r.series_id) ORDER BY grab_id",
    )
    .bind(series_id)
    .fetch_all(db)
    .await
}

pub(crate) async fn held_count(db: &SqlitePool, series_id: i64) -> Result<u64, sqlx::Error> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM removed_release_downloads WHERE series_id=?
        AND status IN ('captured','held','protected')",
    )
    .bind(series_id)
    .fetch_one(db)
    .await?;
    Ok(count as u64)
}

/// Retain the writer lease until the native operation finishes. A re-grab,
/// newly confirmed picker or change to a shared pack cannot race the decision.
pub(crate) async fn exclusive_attempt<'a>(
    db: &'a SqlitePool,
    series_id: i64,
    source: &Snapshot,
    after_removal: bool,
) -> Result<sqlx::Transaction<'a, sqlx::Sqlite>, String> {
    let mut tx = db
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|e| e.to_string())?;
    if !after_removal {
        let sql = SNAPSHOT
            .replace("OWNER", "?1")
            .replace("ON CONFLICT(", "AND g.id=?2 ON CONFLICT(");
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(series_id)
            .bind(source.grab_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
    }
    let valid: bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM removed_release_downloads r
        JOIN download_clients d ON r.client_id=d.id AND d.enabled=1 AND d.kind=r.client_kind
        WHERE r.id=?1 AND r.series_id=?2 AND r.grab_id=?3 AND r.hash=?4 AND r.grabbed_at=?5
          AND r.final_evidence IS NULL AND r.status IN ('captured','held') AND r.evidence=?6
          AND d.updated_at IS json_extract(r.evidence,'$.route_updated') AND d.label IS json_extract(r.evidence,'$.route_label')
          AND ((?7=0 AND EXISTS(SELECT 1 FROM grabbed_torrents g
               WHERE g.id=r.grab_id AND g.hash=r.hash AND g.series_id=?2 AND g.grabbed_at=r.grabbed_at
                 AND g.state=r.prior_state AND g.download_client_id=r.client_id))
            OR (?7=1 AND NOT EXISTS(SELECT 1 FROM series WHERE id=?2)
                 AND NOT EXISTS(SELECT 1 FROM grabbed_torrents WHERE id=?3)))
          AND NOT EXISTS(SELECT 1 FROM grabbed_torrents g WHERE g.hash=?4 COLLATE NOCASE
                 AND (g.respect_seed_rules=1 OR (g.id!=?3 AND g.state IN ('pending','imported'))))
          AND NOT EXISTS(SELECT 1 FROM grabbed_torrent_series WHERE grab_id=?3 AND series_id!=?2)
          AND NOT EXISTS(SELECT 1 FROM pending_grabs WHERE info_hash=?4 COLLATE NOCASE))")
        .bind(source.id).bind(series_id).bind(source.grab_id).bind(&source.hash)
        .bind(&source.grabbed_at).bind(&source.evidence).bind(after_removal)
        .fetch_one(&mut *tx).await.map_err(|e|e.to_string())?;
    if valid {
        Ok(tx)
    } else {
        Err("The download owner, client settings or selection changed. The job was kept.".into())
    }
}

pub(crate) async fn disposition(
    db: &SqlitePool,
    source: &Snapshot,
    status: &str,
    reason: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE removed_release_downloads SET status=?,reason=? WHERE id=? AND final_evidence IS NULL")
        .bind(status).bind(reason).bind(source.id).execute(db).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        models::series,
        test_support::{in_memory_pool, seed_grabbed_torrent, seed_series},
    };

    #[tokio::test]
    async fn archive_survives_removal_and_captures_late_arrivals() {
        let db = in_memory_pool().await;
        let sid = seed_series(&db, 2001, "Show").await;
        let gid = seed_grabbed_torrent(&db, sid, "nzbget-test", "Download", &[1]).await;
        sqlx::query("UPDATE grabbed_torrents SET state='failed',client_content_path='/downloads/first',failure_reason='No dialogue' WHERE id=?")
            .bind(gid).execute(&db).await.unwrap();
        let rows = capture(&db, sid).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].evidence.contains("No dialogue"));
        disposition(&db, &rows[0], "held", "Check retained files")
            .await
            .unwrap();
        assert!(unresolved(&db).await.unwrap().is_empty());
        let next = seed_grabbed_torrent(&db, sid, "nzbget-late", "Second download", &[2]).await;
        series::remove(&db, sid).await.unwrap();
        let rows = unresolved(&db).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].grab_id, next);
        assert_eq!(rows[1].reason, "Check retained files");
        assert_eq!(rows[1].content_path, "/downloads/first");
        assert_eq!(rows[1].client_kind, "nzbget");
        migrate(&db).await.unwrap();
        assert_eq!(unresolved(&db).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn removing_a_routed_release_keeps_its_shared_pack_selection() {
        let db = in_memory_pool().await;
        let main = seed_series(&db, 3009, "Main").await;
        let sibling = seed_series(&db, 3010, "Sibling").await;
        let gid = seed_grabbed_torrent(&db, main, "pack", "Combined pack", &[1]).await;
        sqlx::query("INSERT INTO grabbed_torrent_series(grab_id,series_id,file_indices,episode_numbers,episode_offset)
             VALUES(?,?,'[3,4]','[1,2]',12)").bind(gid).bind(sibling).execute(&db).await.unwrap();
        let source = capture(&db, sibling).await.unwrap().pop().unwrap();
        let data: serde_json::Value = serde_json::from_str(&source.evidence).unwrap();
        assert_eq!(data["owner"], main);
        assert_eq!(data["sibling_routes"][0]["files"], "[3,4]");
        assert_eq!(data["sibling_routes"][0]["episodes"], "[1,2]");
        assert_eq!(data["sibling_routes"][0]["offset"], 12);
        disposition(&db, &source, "protected", "Shared pack")
            .await
            .unwrap();
        series::remove(&db, sibling).await.unwrap();
        let added = seed_series(&db, 3010, "Sibling").await;
        assert_ne!(sibling, added);
        assert_eq!(unresolved(&db).await.unwrap()[0].reason, "Shared pack");
        assert!(
            crate::models::grabbed_torrents::get_by_id(&db, gid)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn a_tracking_only_or_cancelled_removal_creates_no_review_cases() {
        let db = in_memory_pool().await;
        for (i, cancel) in [(0, false), (1, true)] {
            let sid = seed_series(&db, 2002 + i, "Show").await;
            seed_grabbed_torrent(&db, sid, "job", "Test", &[1]).await;
            if cancel {
                capture(&db, sid).await.unwrap();
                cancel_capture(&db, sid).await.unwrap();
            }
            series::remove(&db, sid).await.unwrap();
        }
        assert!(unresolved(&db).await.unwrap().is_empty());
    }
}
