//! Source paths come from import, rejection and comparison records. A job name,
//! requested episode list or advertised torrent size cannot identify a file.
use crate::services::post_processing::failed_source_cleanup;
use sqlx::SqlitePool;

#[derive(Default, sqlx::FromRow)]
pub(super) struct Source {
    pub grab: i64,
    pub title: String,
    pub client: i64,
    pub kind: String,
    pub hash: String,
    pub root: String,
    pub path: String,
    pub episodes: String,
    pub identity: String,
    pub retired_size: Option<i64>,
    pub status: String,
    pub reason: String,
    pub next_check: Option<i64>,
    pub review: Option<i64>,
    pub rejected: bool,
    pub archived: bool,
}

// A receipt is specific to one client and attempt, including after a retry.
// Use the complete sets, independent of the recent activity and cleanup pages.
const SOURCES: &str = r#"
WITH files(grab,attempt,hash,client,series,root,path,identity,status,reason,due,review,episodes) AS (
    SELECT r.grab_id,r.grabbed_at,r.hash,r.client_id,r.series_id,r.source_root,r.source,
           r.source_identity,r.status,r.reason,CASE WHEN g.state='imported' THEN r.next_check END,NULL,r.episodes_json
    FROM retained_download_files r JOIN grabbed_torrents g ON g.id=r.grab_id
    UNION ALL
    SELECT e.grab_id,e.grabbed_at,g.hash,g.download_client_id,e.series_id,e.source_root,e.source_path,
           e.source_identity,'review',e.reason,NULL,e.id,json_array(e.episode)
    FROM episode_edition_reviews e JOIN grabbed_torrents g ON g.id=e.grab_id
    JOIN series s ON s.id=e.series_id AND s.anilist_id=e.provider_id
    WHERE e.decision IS NULL AND g.state='failed'
    UNION ALL
    SELECT g.id,g.grabbed_at,g.hash,g.download_client_id,g.series_id,coalesce(g.client_content_path,''),
           p.value,'','legacy','No saved source and library file pair.',NULL,NULL,''
    FROM grabbed_torrents g JOIN json_each(CASE WHEN json_valid(g.imported_source_paths)
           AND json_type(CASE WHEN json_valid(g.imported_source_paths) THEN g.imported_source_paths END)='array'
           THEN g.imported_source_paths END) p
    WHERE p.type='text' AND g.state IN ('imported','replaced')
      AND NOT EXISTS (SELECT 1 FROM retained_download_files r WHERE r.grab_id=g.id
         AND r.source=p.value AND r.hash=g.hash AND r.grabbed_at=g.grabbed_at
         AND r.client_id=g.download_client_id)
), archives AS (
    SELECT id, evidence body FROM removed_release_downloads
    UNION ALL SELECT id, final_evidence FROM removed_release_downloads WHERE final_evidence IS NOT NULL
), snapshots AS (
    SELECT id, CASE WHEN json_valid(body) THEN body END body FROM archives
), receipts AS (
    SELECT a.id, j.value file FROM snapshots a, json_each(a.body,'$.source_files') j WHERE j.type='object'
    UNION SELECT a.id, j.value FROM snapshots a, json_each(a.body,'$.review_files') j WHERE j.type='object'
), archived_paths(id,path,identity,episodes) AS (
    SELECT id,file->>'$.source',coalesce(file->>'$.source_identity',''),coalesce(file->>'$.episodes','')
    FROM receipts WHERE json_type(file,'$.source')='text'
    UNION
    SELECT a.id,p.value,'','' FROM snapshots a,
         json_each(CASE WHEN json_valid(a.body->>'$.source_paths') THEN a.body->>'$.source_paths' END) p
    WHERE p.type='text' AND NOT EXISTS (
        SELECT 1 FROM receipts c WHERE c.id=a.id AND c.file->>'$.source'=p.value)
), retired AS (
    SELECT r.client_id, r.hash, r.retirement_owner, r.retirement_attempt,
        CASE WHEN json_valid(r.retirement_snapshot) THEN r.retirement_snapshot END snap
    FROM torrent_seed_reviews r
    WHERE r.retired_at IS NOT NULL AND r.blocked_at IS NOT NULL AND r.unblocked_at IS NULL
      AND r.verdict='Rejected'
)
SELECT g.id grab,coalesce(s.title,g.torrent_name) title,coalesce(f.client,0) client,
       coalesce(d.kind,'') kind,f.hash,f.root,f.path,f.identity,f.status,f.reason,
       f.due next_check,f.review,0 rejected,0 archived,f.episodes,NULL retired_size
FROM files f JOIN grabbed_torrents g ON g.id=f.grab AND g.hash=f.hash
    AND g.grabbed_at=f.attempt AND g.download_client_id IS f.client
LEFT JOIN download_clients d ON d.id=f.client LEFT JOIN series s ON s.id=f.series
UNION ALL
SELECT r.grab_id,r.title,coalesce(r.client_id,0),coalesce(r.client_kind,''),r.hash,
       r.content_path,p.path,p.identity,'archive',r.reason,NULL,NULL,0,1,p.episodes,NULL
FROM removed_release_downloads r JOIN archived_paths p ON r.id=p.id
WHERE r.status IN ('captured','held','protected')
  AND NOT EXISTS(SELECT 1 FROM series s WHERE s.id=r.series_id)
UNION ALL
-- Single-file torrents report the *file* as content path. A retirement
-- snapshot is evidence of a past location, never permission to unlink.
SELECT g.id,s.title,r.client_id,d.kind,g.hash,r.snap->>'$.item.save_path',g.client_content_path,
       '','retired','',NULL,NULL,1,0,'',r.snap->>'$.files[0].size'
FROM retired r JOIN grabbed_torrents g ON g.id=r.retirement_owner AND g.grabbed_at=r.retirement_attempt
    AND g.hash=r.hash COLLATE NOCASE AND g.download_client_id=r.client_id
JOIN series s ON s.id=g.series_id
JOIN download_clients d ON d.id=r.client_id AND d.kind='qbittorrent'
WHERE g.state='failed' AND g.failure_reason='requirements_rejected' AND g.client_removed_at IS NOT NULL
  AND r.snap->>'$.owner.id'=g.id AND r.snap->>'$.owner.grabbed_at'=g.grabbed_at
  AND r.snap->>'$.owner.series_id'=g.series_id AND r.snap->>'$.owner.state'='failed'
  AND r.snap->>'$.item.hash'=g.hash COLLATE NOCASE AND r.snap->>'$.item.content_path'=g.client_content_path
  AND json_array_length(r.snap,'$.files')=1 AND json_type(r.snap,'$.files[0].size')='integer'
  AND r.snap->>'$.files[0].size'>0 AND r.snap->>'$.files[0].wanted'=1 AND r.snap->>'$.files[0].progress'=1
  AND r.snap->>'$.item.save_path' LIKE '/%' AND instr(r.snap->>'$.files[0].name','/')=0
  AND g.client_content_path=rtrim(r.snap->>'$.item.save_path','/')||'/'||(r.snap->>'$.files[0].name')
"#;

#[derive(sqlx::FromRow)]
struct Failed {
    id: i64,
    title: String,
    client: i64,
    hash: String,
    grabbed_at: String,
    operation_key: String,
    detail: String,
    status: String,
    reason: String,
    next_check: Option<i64>,
}

pub(super) async fn load(db: &SqlitePool) -> Result<Vec<Source>, sqlx::Error> {
    let mut tx = db.begin().await?;
    let mut files: Vec<Source> = sqlx::query_as(SOURCES).fetch_all(&mut *tx).await?;
    let rejected: Vec<Failed> = sqlx::query_as(
        concat!("SELECT g.id,s.title,g.download_client_id client,g.hash,g.grabbed_at,a.operation_key,
                a.detail,c.status,
                CASE WHEN g.state='failed' THEN trim(c.reason||' '||coalesce((",
                    include_str!("../../../services/post_processing/failed_source_cleanup/duplicates/notes.sql"),
                "),'')) ELSE c.reason END reason,
                CASE WHEN g.state='failed' AND g.failure_reason='requirements_rejected' AND NOT EXISTS
                  (SELECT 1 FROM library_activity done WHERE done.operation_key=
                   'failed_source_cleaned:'||g.id||':'||g.grabbed_at||':'||g.hash)
                  THEN c.next_check END next_check
         FROM failed_source_checks c JOIN library_activity a ON a.id=c.rejection_id
         JOIN grabbed_torrents g ON g.id=a.grab_id
         JOIN series s ON s.id=a.series_id AND s.anilist_id=a.provider_id
         JOIN download_clients d ON d.id=g.download_client_id AND d.kind='nzbget'
         WHERE a.action='Download file rejected' AND g.grabbed_at IS NOT NULL")
    ).fetch_all(&mut *tx).await?;
    tx.commit().await?;
    for r in rejected {
        let Some((root, path, identity, episodes)) = failed_source_cleanup::recorded_source(
            &r.operation_key,
            &r.detail,
            r.id,
            &r.grabbed_at,
            r.client,
            &r.hash,
        ) else {
            continue;
        };
        files.push(Source {
            grab: r.id,
            title: r.title,
            client: r.client,
            kind: "nzbget".into(),
            hash: r.hash,
            root,
            path,
            episodes: serde_json::json!(episodes).to_string(),
            identity,
            retired_size: None,
            status: r.status,
            reason: r.reason,
            next_check: r.next_check,
            review: None,
            rejected: true,
            archived: false,
        });
    }
    Ok(files)
}
