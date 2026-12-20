//! Recover only contemporaneous evidence. Never re-probe an orphan and treat
//! today's identity as the file inspected during an older attempt.
use super::super::{Rejection, replacement};
use crate::{
    models::{download_clients, grabbed_torrents::REQUIREMENTS_FAILURE, library_activity},
    services::media,
};
use sha2::{Digest, Sha256};
use sqlx::SqliteConnection;
use std::path::Path;

#[derive(Debug, PartialEq, sqlx::FromRow)]
pub(super) struct Attempt {
    pub id: i64,
    pub root: String,
    pub title: String,
    pub has_receipt: bool,
    pub prior_receipt: bool,
    route_ok: bool,
    series_id: i64,
    provider: i64,
    client: i64,
    job_key: String,
    grabbed_at: String,
    seen: Option<String>,
    release: String,
    episode: Option<i32>,
    failure: Option<i64>,
}

// The filename and a client's success status alone cannot recover episode
// ownership. Match the precise pre-file-receipt failure, including its clock.
pub(super) async fn attempts(
    db: &mut SqliteConnection,
    id: Option<i64>,
) -> Result<Vec<Attempt>, sqlx::Error> {
    let sql = format!(
        "SELECT g.id, g.client_content_path root, s.title, g.series_id, s.anilist_id provider,
        g.download_client_id client, g.hash job_key, g.grabbed_at, g.completed_seen_at seen,
        g.torrent_name release,
        coalesce(d.enabled AND d.remove_completed AND {} <= unixepoch(g.grabbed_at),0) route_ok,
        CASE WHEN g.is_batch=0 AND json_valid(g.episode_numbers) THEN
          CASE WHEN json_type(g.episode_numbers)='array' AND json_array_length(g.episode_numbers)=1
            AND json_type(g.episode_numbers,'$[0]')='integer'
            AND json_extract(g.episode_numbers,'$[0]') BETWEEN 1 AND 2147483647
          THEN json_extract(g.episode_numbers,'$[0]') END END episode,
        EXISTS(SELECT 1 FROM library_activity e WHERE e.grab_id=g.id
            AND e.action='Download file rejected' AND CASE WHEN json_valid(e.detail)
                THEN e.detail->>'$.grabbed_at'=g.grabbed_at AND e.detail->>'$.job_key'=g.hash END) has_receipt,
        EXISTS(SELECT 1 FROM library_activity e WHERE e.grab_id=g.id
            AND e.action IN ('Download file rejected','Failed download source cleaned')) prior_receipt,
        a.id failure
     FROM grabbed_torrents g
     JOIN download_clients d ON d.id=g.download_client_id AND d.kind='nzbget'
     JOIN series s ON s.id=g.series_id
     LEFT JOIN library_activity a ON a.operation_key='failed:'||g.id||':'||g.grabbed_at||':'||?1
        AND a.grab_id=g.id AND a.series_id=s.id AND a.provider_id=s.anilist_id
        AND a.action='Failed' AND a.reason=?1 AND a.detail=g.torrent_name
        AND julianday(g.completed_seen_at,'auto')>=julianday(g.grabbed_at,'auto')
        AND julianday(a.occurred_at,'auto')>=julianday(g.completed_seen_at,'auto')
     WHERE g.state='failed' AND g.failure_reason='requirements_rejected' AND g.client_content_path LIKE '/%'
        AND (?2 IS NULL OR g.id=?2)
     ORDER BY g.id",
        download_clients::CLEANUP_ROUTE_SINCE,
    );
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(REQUIREMENTS_FAILURE)
        .bind(id)
        .fetch_all(db)
        .await
}

pub(in super::super) async fn revalidate(
    db: &mut SqliteConnection,
    r: &Rejection,
    failure: i64,
) -> Result<(), String> {
    let rows = attempts(db, Some(r.grab_id)).await.map_err(super::error)?;
    // replacement() checks the full grab, route and current source. Also
    // require the original failure event to still bind this exact attempt.
    if !matches!(&rows[..], [a] if a.failure == Some(failure) && a.has_receipt &&
        a.episode == r.episodes.first().copied() && a.grabbed_at == r.grabbed_at && a.job_key == r.job_key)
    {
        return Err("The recovered failure record no longer matches this job".into());
    }
    Ok(())
}

pub(super) async fn eligible(
    db: &mut SqliteConnection,
) -> Result<std::collections::HashSet<i64>, sqlx::Error> {
    let query = concat!(
        include_str!("../../failed_source_matches.sql"),
        " SELECT id FROM eligible"
    );
    Ok(sqlx::query_scalar::<_, i64>(query)
        .bind(None::<i64>)
        .fetch_all(db)
        .await?
        .into_iter()
        .collect())
}

pub(super) enum Evidence {
    Held(&'static str),
    Verified(Box<library_activity::Event>),
}

pub(super) async fn evidence(
    db: &mut SqliteConnection,
    a: &Attempt,
    name: &str,
    identity: &str,
) -> Result<Evidence, sqlx::Error> {
    let Some(failure) = a.failure else {
        return Ok(Evidence::Held(
            "No matching failure record for this attempt",
        ));
    };
    let Some(episode) = a.episode else {
        return Ok(Evidence::Held("Requires a single episode outside a batch"));
    };
    let source = Path::new(&a.root).join(name);
    let observed: Option<String> = sqlx::query_scalar(
        "SELECT p.identity FROM media_probe_cache p JOIN library_activity f ON f.id=?1
          WHERE p.path=?2 AND p.identity IS NOT NULL AND julianday(p.cached_at,'auto') BETWEEN julianday(?3,'auto') AND julianday(f.occurred_at,'auto')
            AND json_valid(p.probe_json) AND p.size>0",
    )
    .bind(failure)
    .bind(source.to_str())
    .bind(&a.seen)
    .fetch_optional(&mut *db)
    .await?;
    use Evidence::Held;
    let Some(observed) = observed else {
        return Ok(Held("No saved inspection from the failed attempt"));
    };
    if observed != identity {
        return Ok(Held("File identity changed since the failed attempt"));
    }
    if a.prior_receipt || !a.route_ok {
        return Ok(Held("Existing receipt or changed client settings"));
    }
    if !media::parse_episode_span(&name.to_lowercase())
        .is_some_and(|span| !span.special && span.first == episode && span.last == episode)
    {
        return Ok(Held("File does not identify the same single episode"));
    }
    let reason = "Recovered the original file inspection for this failed attempt. Cleanup still requires independent verification.";
    let detail = serde_json::json!({
        "version":1,"release":a.release,"grab_id":a.id,"grabbed_at":a.grabbed_at,
        "completed_seen_at":a.seen,"job_key":a.job_key,"download_client_id":a.client,
        "owner_series_id":a.series_id,"series_id":a.series_id,"provider_id":a.provider,
        "episodes":[episode],"source_root":a.root,"relative_path":name,
        "source_identity":identity,"recovered_from":failure,"failure":reason
    })
    .to_string();
    let key = format!(
        "download_file_rejected:{}",
        hex::encode(Sha256::digest(detail.as_bytes()))
    );
    if Rejection::parse(&key, &detail).is_err() {
        return Ok(Held("Invalid job key or source path"));
    }
    let mut event = library_activity::Event::new(
        key,
        "Download file rejected",
        Some(a.series_id),
        &a.title,
        reason,
    );
    event.grab_id = Some(a.id);
    event.provider_id = Some(a.provider);
    event.detail = detail;
    Ok(Evidence::Verified(Box::new(event)))
}

pub(super) async fn enqueue(
    pool: &sqlx::SqlitePool,
    attempt: &Attempt,
    name: &str,
    identity: &str,
) -> Result<bool, sqlx::Error> {
    // All reads that bind the historical claim, and the admission to the
    // normal cleanup queue, are serialized against re-grabs and new owners.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if attempts(&mut tx, Some(attempt.id)).await?.as_slice() != std::slice::from_ref(attempt) {
        return Ok(false);
    }
    let Evidence::Verified(event) = evidence(&mut tx, attempt, name, identity).await? else {
        return Ok(false);
    };
    let Ok(receipt) = Rejection::parse(&event.key, &event.detail) else {
        return Ok(false);
    };
    if !library_activity::insert_event(&mut *tx, *event).await? {
        return Ok(false);
    }
    let id = sqlx::query_scalar("SELECT last_insert_rowid()")
        .fetch_one(&mut *tx)
        .await?;
    // Roll back the discovery as well if a unique, separately installed
    // replacement cannot be bound. Never invent a library receipt.
    if replacement(&mut tx, id, &receipt).await.is_err() {
        return Ok(false);
    }
    sqlx::query("INSERT INTO failed_source_checks(rejection_id) VALUES(?)")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}
