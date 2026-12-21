//! A protected torrent is read-only import evidence. It is never a cleanup
//! candidate or a substitute for comparing the rejection to today's library.
use super::super::{
    nzbget_cleanup_files::{DownloadCopy, VerifiedBatch, snapshot_retained},
    retained_cleanup::Candidate,
    tdarr_attestation,
};
use super::{Rejection, Replacement, retained_source_guard};
use crate::services::media_info::FileIdentity;
use sqlx::SqliteConnection;
use std::path::{Path, PathBuf};

#[derive(sqlx::FromRow, PartialEq, Eq)]
struct Receipt {
    id: i64,
    hash: String,
    grabbed_at: String,
    client_id: i64,
    client_path: String,
    source_root: String,
    source: String,
    imported_ms: i64,
    activity_key: String,
    detail: String,
}

// For single-file torrents the client may report the file itself while the
// retained row records its parent. Use the actual client path for ownership.
async fn receipt(
    db: &mut SqliteConnection,
    r: &Rejection,
    file: &Replacement,
) -> Result<Option<Receipt>, String> {
    let episodes = serde_json::json!(r.episodes).to_string();
    let mut rows = sqlx::query_as::<_,Receipt>(
        "SELECT t.id,t.hash,t.grabbed_at,t.client_id,t.source_root,t.source,g.client_content_path AS client_path,
                unixepoch(g.imported_at)*1000 AS imported_ms,a.operation_key AS activity_key,a.detail
         FROM retained_download_files t
         JOIN grabbed_torrents g ON g.id=t.grab_id AND g.hash=t.hash AND g.grabbed_at=t.grabbed_at
           AND g.download_client_id=t.client_id AND g.series_id=t.series_id
         JOIN download_clients d ON d.id=t.client_id AND d.kind IN ('qbittorrent','deluge','transmission','rtorrent')
         JOIN library_activity a ON a.grab_id=g.id AND a.series_id=t.series_id AND a.provider_id=?1
           AND a.action IN ('Imported','Upgraded')
           AND a.operation_key='import:'||g.id||':'||g.grabbed_at||':'||a.series_id||':'||?2
         WHERE t.grab_id=?3 AND t.series_id=?4 AND t.episodes_json=?5 AND g.is_batch=0
           AND t.status='protected' AND t.retired_library_identity IS NULL
           AND t.library=?6 AND t.library_identity=?7 AND t.source_identity=t.library_identity
           AND g.client_content_path IN (t.source,t.source_root) AND g.import_mode='hardlink' AND g.verification='verified'
           AND CASE WHEN json_valid(g.imported_source_paths) AND json_valid(g.imported_episode_coverage)
               THEN json(g.imported_source_paths)=json_array(t.source)
                AND json(g.imported_episode_coverage)=json_object(CAST(t.series_id AS TEXT),json(?5)) END
           AND CASE WHEN json_valid(a.detail) THEN a.detail->'$.episodes'=?5
                AND a.detail->>'$.installed_path'=t.library
                AND a.detail->>'$.installed_identity'=t.library_identity END
           AND (SELECT count(*) FROM retained_download_files WHERE grab_id=g.id)=1
         LIMIT 2")
        .bind(r.provider_id).bind(&file.file).bind(file.grab_id).bind(r.series_id)
        .bind(&episodes).bind(&file.library).bind(&file.library_identity)
        .fetch_all(&mut *db).await.map_err(|e|e.to_string())?;
    let Some(row) = rows.pop() else {
        return Ok(None);
    };
    if !rows.is_empty()
        || file.retained_id.is_some_and(|id| id != row.id)
        || Path::new(&row.source).parent() != Some(Path::new(&row.source_root))
    {
        return Err("The protected torrent input is ambiguous".into());
    }
    retained_source_guard::database(
        db,
        &Candidate {
            id: row.id,
            grab_id: file.grab_id,
            hash: row.hash.clone(),
            grabbed_at: row.grabbed_at.clone(),
            client_id: row.client_id,
            series_id: r.series_id,
            episodes_json: episodes,
            source_root: row.client_path.clone(),
            source: row.source.clone(),
            library: file.library.clone(),
            source_identity: file.library_identity.clone(),
            library_identity: file.library_identity.clone(),
        },
    )
    .await?;
    Ok(Some(row))
}

pub(super) struct Proof {
    db_path: PathBuf,
    receipt: Receipt,
    input: VerifiedBatch,
    output: FileIdentity,
}

impl Proof {
    pub(super) async fn load(
        db: &sqlx::SqlitePool,
        r: &Rejection,
        file: &Replacement,
        media_root: &Path,
        tdarr: &Path,
    ) -> Result<Option<Self>, String> {
        if file.pair_stamp.is_some() {
            return Ok(None);
        }
        let row = {
            let mut conn = db.acquire().await.map_err(|e| e.to_string())?;
            receipt(&mut conn, r, file).await?
        };
        let Some(row) = row else { return Ok(None) };
        let (input, output) = snapshot_retained(
            Path::new(&row.source_root),
            media_root,
            DownloadCopy {
                source: row.source.clone().into(),
                library: file.library.clone().into(),
            },
            &file.library_identity,
        )?;
        let proof = Self {
            db_path: tdarr.into(),
            receipt: row,
            input,
            output,
        };
        proof.attest(file).await?;
        Ok(Some(proof))
    }

    pub(super) fn retained_id(&self) -> i64 {
        self.receipt.id
    }

    pub(super) async fn attest(&self, file: &Replacement) -> Result<(), String> {
        // Validate the worker, publication and health records. Only the
        // direct cut comparison can establish that the rejection is redundant.
        tdarr_attestation::verify_inner(
            &self.db_path,
            Path::new(&file.library),
            &file.library_identity,
            &self.output,
            Some(tdarr_attestation::HistoricalImport {
                renamed: None,
                imported_ms: self.receipt.imported_ms,
            }),
        )
        .await?;
        self.input.recheck()
    }

    pub(super) async fn confirm(
        &self,
        db: &mut SqliteConnection,
        rejection_id: i64,
        r: &Rejection,
        file: &Replacement,
    ) -> Result<(), String> {
        super::transfer::confirm_rejection(db, rejection_id, r).await?;
        if receipt(db, r, file).await?.as_ref() != Some(&self.receipt) {
            return Err("The protected input receipt changed during comparison".into());
        }
        self.input.recheck()
    }

    pub(super) fn output(&self) -> &FileIdentity {
        &self.output
    }
}
