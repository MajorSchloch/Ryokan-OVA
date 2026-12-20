//! Preserve proof that a rejected file matched the accepted input, while the
//! original is still available. A Tdarr report by itself proves no such link.
use super::*;
use crate::services::post_processing::nzbget_cleanup_files::VerifiedBatch;

pub(in crate::services::post_processing) struct Link {
    rejection: i64,
    key: String,
    proof: VerifiedBatch,
}

/// Called only after the accepted input and output passed the full Tdarr
/// checks. Bound the work on a single tick.
pub(in crate::services::post_processing) async fn before_retirement(
    state: &AppState,
    cfg: &config::Config,
    row: &retained_cleanup::Candidate,
    policy: &Policy,
    allowed_root: Option<&Path>,
) -> Result<Vec<Link>, sqlx::Error> {
    let rows: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT a.id,a.operation_key,a.detail FROM library_activity a
         JOIN failed_source_checks c ON c.rejection_id=a.id
         JOIN grabbed_torrents g ON g.id=a.grab_id AND g.state='failed'
         WHERE a.action='Download file rejected' AND a.series_id=? AND c.status IN ('waiting','held','eligible')
           AND CASE WHEN json_valid(a.detail) THEN a.detail->'$.episodes'=? AND
               a.detail->>'$.grabbed_at'=g.grabbed_at AND a.detail->>'$.job_key'=g.hash END
         ORDER BY a.id DESC LIMIT 4",
    )
    .bind(row.series_id)
    .bind(&row.episodes_json)
    .fetch_all(&state.db)
    .await?;
    let mut links = Vec::new();
    for (id, key, detail) in rows {
        let verify = async {
            let r = Rejection::parse(&key, &detail)?;
            let mut file = {
                let mut conn = state.db.acquire().await.map_err(|e| e.to_string())?;
                replacement(&mut conn, id, &r).await?
            };
            if file.retained_id != Some(row.id)
                || file.pair_stamp.is_some()
                || file.library != row.library
                || file.library_identity != row.library_identity
                || file.grab_id != row.grab_id
                || row.series_id != r.series_id
            {
                return Err("Different replacement".into());
            }
            let route = download_clients::get_by_id(&state.db, r.download_client_id)
                .await
                .map_err(|e| e.to_string())?
                .ok_or("Download client unavailable")?;
            let root = download_root(&r, allowed_root, &route.download_path)?;
            exact_folder(&r, cfg, root).await?;
            let source = Path::new(&r.source_root).join(&r.relative_path);
            let (proof, installed) = snapshot_retained(
                Path::new(&r.source_root),
                Path::new(&cfg.media_root),
                DownloadCopy {
                    source: source.clone(),
                    library: row.library.clone().into(),
                },
                &r.source_identity,
            )?;
            file.library_identity = installed.cache_key();
            if policy != &checked_policy(state, cfg, &r, &file).await? {
                return Err("Effective requirements changed".into());
            }
            retained_source_guard::native(state, &r.owner(&file)).await?;
            // Establish the exact cut with the pre-transcode video packets.
            preservation::verify_independent(&source, Path::new(&row.source), policy).await?;
            proof.recheck()?;
            Ok::<_, String>(Link {
                rejection: id,
                key,
                proof,
            })
        };
        match verify.await {
            Ok(link) => links.push(link),
            Err(reason) => tracing::debug!(id, %reason, "No verified link to rejected download"),
        }
    }
    Ok(links)
}

impl Link {
    /// This insert shares the retirement transaction. It becomes usable only
    /// after a successful unlink and commit of the same output identity.
    pub(in crate::services::post_processing) async fn record(
        self,
        db: &mut SqliteConnection,
        row: &retained_cleanup::Candidate,
        installed: &str,
    ) -> Result<(), sqlx::Error> {
        if self.proof.recheck().is_err() {
            return Ok(());
        }
        let Some(stamp) = self.proof.continuity_stamp() else {
            return Ok(());
        };
        let result = sqlx::query(
            "INSERT INTO failed_source_preservations
             (rejection_id,retained_id,rejection_key,original_identity,imported_identity,output_identity,library,pair_stamp)
             SELECT a.id,r.id,a.operation_key,r.source_identity,r.library_identity,?,r.library,?
             FROM library_activity a JOIN failed_source_checks c ON c.rejection_id=a.id
             JOIN retained_download_files r ON r.id=? AND r.status='interrupted'
             WHERE a.id=? AND a.operation_key=? AND c.status IN ('waiting','eligible','held')
               AND r.grab_id=? AND r.hash=? AND r.grabbed_at=? AND r.source=? AND r.library=?
               AND r.source_identity=? AND r.library_identity=? AND r.series_id=? AND r.episodes_json=?",
        ).bind(installed).bind(stamp).bind(row.id).bind(self.rejection).bind(&self.key)
         .bind(row.grab_id).bind(&row.hash).bind(&row.grabbed_at).bind(&row.source).bind(&row.library)
         .bind(&row.source_identity).bind(&row.library_identity).bind(row.series_id).bind(&row.episodes_json)
         .execute(&mut *db).await?;
        if result.rows_affected() == 1 {
            sqlx::query("UPDATE failed_source_checks SET next_check=0 WHERE rejection_id=?")
                .bind(self.rejection)
                .execute(&mut *db)
                .await?;
        }
        Ok(())
    }
}
