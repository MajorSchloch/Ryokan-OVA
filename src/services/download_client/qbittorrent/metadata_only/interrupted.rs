//! A transient ownership read can fail after qBittorrent acknowledges an add.
//! Keep the exact nonce for one recovery check, never a general right to adopt
//! a populated torrent. No record is created for a user preview.
use super::*;

#[derive(sqlx::FromRow)]
pub(in crate::services::download_client::qbittorrent) struct InterruptedAdd {
    pub marker: String,
    pub added_on: Option<i64>,
    pub isolated: bool,
    pub usable: bool,
}

impl QbitClient {
    /// Old attempts can have perfectly intact metadata but no durable add
    /// witness. Compare two snapshots around a fresh publisher read. Never
    /// convert this observation into a MetadataRecovery or consume a ticket.
    pub(in crate::services::download_client::qbittorrent) async fn inspect_stranded_pack(
        &self,
        hash: &str,
        publication: &str,
    ) -> Result<Option<Vec<u8>>, String> {
        let hash = verified_v1_hash(hash)?;
        let Some(job) = self.bounded_reviewed_job(&hash).await? else {
            return Ok(None);
        };
        if !job.is_stopped()
            || job.recoverable_attempt(&self.category).is_none()
            || job.completed != Some(0)
            || job.force_start != Some(false)
        {
            return Ok(None);
        }
        let files = self.bounded_reviewed_files(&hash).await?;
        if files.is_empty() || !files.iter().all(untouched_metadata) {
            return Ok(None);
        }
        self.reviewed_native_capability(true).await?;
        let metadata = crate::services::nyaa::fetch_recovery_metainfo(publication, &hash).await?;
        if !matches_manifest(&files, &metadata, &hash)
            || files != self.bounded_reviewed_files(&hash).await?
            || self.bounded_reviewed_job(&hash).await?.as_ref() != Some(&job)
        {
            return Ok(None);
        }
        Ok(Some(metadata))
    }

    pub(super) async fn remember_interruption(
        &self,
        hash: &str,
        marker: &str,
        added_on: Option<i64>,
        isolated: bool,
    ) -> Result<bool, String> {
        let Some((db, client)) = &self.recovery_store else {
            return Ok(false);
        };
        let saved = sqlx::query(
            "INSERT OR REPLACE INTO interrupted_pack_adds(client_id,info_hash,marker,added_on,isolated)
             SELECT ?,?,?,?,? WHERE NOT EXISTS
             (SELECT 1 FROM pending_grabs WHERE info_hash=? COLLATE NOCASE)",
        )
        .bind(client).bind(hash).bind(marker).bind(added_on).bind(isolated).bind(hash)
        .execute(db).await.map_err(|e| e.to_string())?;
        Ok(saved.rows_affected() == 1)
    }

    /// Consume before reading the native selection. A subsequent edit back
    /// to normal priorities must never make a conflicting job eligible again.
    /// Keep a spent record even if a subsequent list is empty (including 404).
    pub(in crate::services::download_client::qbittorrent) async fn take_interruption(
        &self,
        hash: &str,
    ) -> Result<Option<InterruptedAdd>, String> {
        let Some((db, client)) = &self.recovery_store else {
            return Ok(None);
        };
        sqlx::query_as(
            "UPDATE interrupted_pack_adds SET attempts=attempts+1 WHERE client_id=? AND info_hash=?
             RETURNING marker,added_on,isolated,
             (attempts=1 AND recorded_at BETWEEN unixepoch()-86400 AND unixepoch()) AS usable",
        )
        .bind(client)
        .bind(hash)
        .fetch_optional(db)
        .await
        .map_err(|e| e.to_string())
    }

    /// Acknowledgement can precede visibility. Back off briefly without
    /// consuming the witness until we actually observe an object.
    pub(super) async fn recovery_job(&self, hash: &str) -> Result<NativeJob, String> {
        let read = async {
            for attempt in 0..3 {
                if attempt > 0 {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                match self.reviewed_job(hash).await {
                    Ok(Some(job)) => return Ok(Some(job)),
                    Ok(None) => (),
                    Err(reason) if reason == OWNER_UNAVAILABLE => (),
                    Err(reason) => return Err(reason),
                }
            }
            Ok(None)
        };
        match tokio::time::timeout(CAPABILITY_TIMEOUT, read).await {
            Ok(Ok(Some(job))) => Ok(job),
            Ok(Err(reason)) => {
                self.take_interruption(hash).await?;
                Err(reason)
            }
            _ => Err(format!(
                "{RETRYABLE_METADATA_PREFIX}the metadata-only entry is not yet visible."
            )),
        }
    }

    pub(in crate::services::download_client::qbittorrent) async fn check_recovered_selection(
        &self,
        hash: &str,
        recovery: &MetadataRecovery,
        selected: Option<&[usize]>,
    ) -> Result<(), String> {
        let files = self.bounded_reviewed_files(hash).await?;
        if files.is_empty()
            || files.len() != recovery.manifest.len()
            || files.iter().enumerate().any(|(i, f)| {
                let wanted = selected.is_none_or(|indices| indices.contains(&i));
                f.index != Some(i)
                    || recovery.manifest[i].0 != f.name
                    || recovery.manifest[i].1 != f.size
                    || f.progress != 0.0
                    || f.priority != Some(i32::from(wanted))
            })
        {
            return Err(
                "The recovered file list or selection changed. The pack remains stopped.".into(),
            );
        }
        self.check_recovery_owner(
            hash,
            &recovery.marker,
            recovery.added_on,
            true,
            recovery.isolated_path.as_deref(),
        )
        .await
    }
}

pub(super) fn matches_publisher(files: &[QbitRawFile], metadata: &[u8], hash: &str) -> bool {
    files.iter().all(is_unedited_file) && matches_manifest(files, metadata, hash)
}

fn untouched_metadata(file: &QbitRawFile) -> bool {
    // qBit reports a zero-byte credit file as complete. This exception is
    // only for read-only inspection. The native add contract stays strict.
    file.priority == Some(1)
        && if file.size == 0 {
            !crate::services::post_processing::is_video_file(&file.name)
                && matches!(file.progress, 0.0 | 1.0)
        } else {
            file.size > 0 && file.progress == 0.0
        }
}

fn matches_manifest(files: &[QbitRawFile], metadata: &[u8], hash: &str) -> bool {
    let Some(manifest) = crate::services::torrent_file::recovery_files(metadata, hash) else {
        return false;
    };
    files.len() == manifest.len()
        && files
            .iter()
            .zip(manifest)
            .enumerate()
            .all(|(i, (f, expected))| {
                f.index == Some(i)
                    && f.name == expected.path
                    && u64::try_from(f.size) == Ok(expected.length)
            })
}
