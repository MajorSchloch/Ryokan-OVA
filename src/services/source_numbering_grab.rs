//! Narrow an exact reviewed torrent before recording its episode ownership.
#[cfg(test)]
#[path = "source_numbering_grab_tests.rs"]
mod tests;

use crate::services::download_client::{
    AddOutcome, DownloadClient, MetadataRecovery, RETRYABLE_METADATA_PREFIX, wait_for_files,
};
use crate::services::release_numbering::ReleaseMapping;
use crate::services::source_numbering::{BoundSourceProof, ProofOrigin};

pub(crate) async fn reconcile_retired_packs(
    state: &crate::AppState,
    row: &crate::models::series::Series,
    wanted: &std::collections::HashSet<i32>,
    purpose: crate::models::grabbed_torrents::retired_pack::Purpose,
) {
    use crate::models::{grabbed_torrents::retired_pack, log::LogCategory};
    use crate::services::logger;
    let candidates = match retired_pack::candidates(&state.db, row.anilist_id, purpose).await {
        Ok(rows) => rows,
        Err(error) => {
            logger::warn(
                &state.db,
                LogCategory::AutoSearch,
                "Could not check retired pack imports",
                &error.to_string(),
            )
            .await;
            return;
        }
    };
    for prior in candidates {
        let Some(client) = state.client_by_id(prior.client_id).await else {
            continue;
        };
        match retired_pack::reconcile(&state.db, &prior, row.anilist_id, wanted, client.as_ref())
            .await
        {
            Ok(true) => {
                logger::info(
                    &state.db,
                    LogCategory::AutoSearch,
                    "Retired pack available for a new verified selection",
                    &row.title,
                )
                .await
            }
            Ok(false) => {}
            Err(reason) => {
                logger::warn(
                    &state.db,
                    LogCategory::AutoSearch,
                    "Previous pack import kept its assignment",
                    &reason,
                )
                .await
            }
        }
    }
}

pub(crate) const HOLD_PREFIX: &str = "Reviewed source held: ";

pub(crate) fn is_metadata_retryable(reason: &str) -> bool {
    reason.starts_with(RETRYABLE_METADATA_PREFIX)
        || reason.starts_with("Metadata-only preparation timed out.")
}

pub(crate) async fn mapping_for_selection(
    db: &sqlx::SqlitePool,
    series_id: i64,
    hash: &str,
    filenames: &[String],
) -> Result<Option<ReleaseMapping>, String> {
    if hash.len() != 40 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Ok(None);
    }
    let owner = crate::models::series::get_by_id(db, series_id)
        .await
        .map_err(|error| format!("Episode mapping: could not read the selected release: {error}"))?
        .ok_or("Episode mapping: the selected release no longer exists")?;
    let Some(saved) =
        crate::models::source_numbering::lookup_exact(db, hash, owner.anilist_id).await?
    else {
        return Ok(None);
    };
    crate::services::source_numbering::loader::refresh(db, &saved.proof).await?;
    let exact_selection = matches!(
        saved.proof.origin()?,
        ProofOrigin::AutomaticEntryPack | ProofOrigin::AutomaticNamedPack
    );
    let selected: Vec<_> = filenames
        .iter()
        .filter(|name| {
            if exact_selection {
                !name.is_empty()
            } else {
                crate::services::auto_search::is_media_filename(name)
            }
        })
        .cloned()
        .collect();
    let proof = saved.proof.narrow_to(&selected)?;
    ReleaseMapping::from_bound_source(&proof).map(Some)
}

/// Save a newly verified entry pack only after native metadata preparation.
/// Refreshing an existing automatic or reviewed source needs no new write.
pub(crate) async fn persist_entry_pack(
    db: &sqlx::SqlitePool,
    mapping: &ReleaseMapping,
) -> Result<(), String> {
    let Some(proof) = mapping.bound_source() else {
        return Ok(());
    };
    if proof.origin()? == ProofOrigin::AutomaticEntryPack {
        let saved = crate::models::source_numbering::save_entry_pack(db, proof).await?;
        if saved.proof != *proof {
            return Err(
                "Episode mapping: the saved entry-pack decision has a different origin".into(),
            );
        }
    }
    Ok(())
}

pub(crate) fn selected_indices(
    proof: &BoundSourceProof,
    names: &[String],
) -> Result<Vec<usize>, String> {
    proof.selected_indices(names)
}

pub(crate) struct PreparedBoundGrab {
    pub kept: Option<Vec<usize>>,
    pub info_hash: String,
    pub newly_added: bool,
    mapping: ReleaseMapping,
    recovery: Option<MetadataRecovery>,
}

impl PreparedBoundGrab {
    /// Call only after durable source ownership was recorded. Recheck the
    /// client selection at that boundary; pre-existing jobs keep their state.
    pub async fn resume_after_record(&self, client: &dyn DownloadClient) -> Result<(), String> {
        if self.newly_added {
            verify_client_selection(client, &self.info_hash, &self.mapping).await?;
            if let Some(recovery) = &self.recovery {
                client
                    .finish_torrent_metadata_recovery(&self.info_hash, recovery)
                    .await?;
                verify_client_selection(client, &self.info_hash, &self.mapping).await?;
            }
            client.resume(&self.info_hash).await?;
        }
        Ok(())
    }
}

/// The existing optional selective path may fall back to a whole download.
/// A bound numbering decision cannot: actual wanted files must match its proof.
pub(crate) async fn add_bound(
    client: &dyn DownloadClient,
    url: &str,
    info_hash: &str,
    mapping: &ReleaseMapping,
) -> Result<PreparedBoundGrab, String> {
    prepare_bound(client, url, info_hash, mapping, false)
        .await?
        .ok_or_else(|| {
            "Batch is already in the client; its file selection and ownership were preserved".into()
        })
}

/// A fallback can recover a verified metadata-only attempt. `None` means
/// the client already owns the source and kept its selection.
pub(crate) async fn add_new_bound(
    client: &dyn DownloadClient,
    url: &str,
    info_hash: &str,
    mapping: &ReleaseMapping,
) -> Result<Option<PreparedBoundGrab>, String> {
    prepare_bound(client, url, info_hash, mapping, true).await
}

async fn prepare_bound(
    client: &dyn DownloadClient,
    url: &str,
    info_hash: &str,
    mapping: &ReleaseMapping,
    require_new: bool,
) -> Result<Option<PreparedBoundGrab>, String> {
    let proof = mapping
        .bound_source()
        .ok_or("Episode mapping: missing source proof")?;
    proof.validate()?;
    if client.protocol() != "torrent" || !proof.info_hash.eq_ignore_ascii_case(info_hash) {
        return Err("Episode mapping: the download source differs from its saved decision".into());
    }
    crate::services::download_client::check_release_url(url)?;
    if url.starts_with("magnet:")
        && crate::services::torrent_file::magnet_info_hash(url)
            .is_none_or(|hash| !hash.eq_ignore_ascii_case(info_hash))
    {
        return Err("Episode mapping: magnet identity differs from the reviewed torrent".into());
    }
    // Reviews currently originate from public Nyaa listings. A canonical
    // magnet binds the client's actual add to the reviewed hash even when an
    // indexer supplied an HTTP download URL that later redirects or changes.
    let isolated = client.needs_isolated_pack(info_hash).await?;
    let already_present = !isolated
        && client
            .list_scoped()
            .await?
            .iter()
            .any(|item| item.hash.eq_ignore_ascii_case(info_hash));
    let preserve_existing = require_new || mapping.missing_backfill();
    if already_present && preserve_existing && proof.publication_url().is_none() {
        return Ok(None);
    }
    let (outcome, recovery) = if isolated {
        let prepared = client
            .add_isolated_pack(info_hash, proof.publication_url())
            .await?;
        if prepared.0 == AddOutcome::AlreadyPresent {
            if require_new {
                return Ok(None);
            }
            return Err(
                "Pack reuse held: a native job already exists; its selection was preserved.".into(),
            );
        }
        prepared
    } else if already_present {
        let files = match client.get_files(info_hash).await {
            Ok(files) => files,
            Err(_) if preserve_existing => return Ok(None),
            Err(reason) => return Err(reason),
        };
        // A client must prove ownership of an empty metadata-only attempt
        // before the fallback can select any files in an existing job.
        let recovery = if files.iter().all(|file| file.wanted && file.progress == 0.0)
            && let Some(publication_url) = proof.publication_url()
        {
            client
                .recover_torrent_metadata_only(info_hash, publication_url)
                .await?
        } else {
            None
        };
        if recovery.is_none() {
            if preserve_existing {
                return Ok(None);
            }
            let actual: Vec<_> = files
                .iter()
                .map(|file| (file.name.as_str(), file.wanted))
                .collect();
            proof.validate_files(info_hash, &actual)?;
            let names: Vec<_> = files.iter().map(|file| file.name.clone()).collect();
            return Ok(Some(PreparedBoundGrab {
                kept: Some(selected_indices(proof, &names)?),
                info_hash: info_hash.to_ascii_lowercase(),
                newly_added: false,
                mapping: mapping.clone(),
                recovery: None,
            }));
        }
        (AddOutcome::Added, recovery)
    } else {
        match client.add_torrent_metadata_only(info_hash).await {
            Err(reason) if is_metadata_retryable(&reason) => {
                let Some(publication_url) = proof.publication_url() else {
                    return Err(reason);
                };
                match client
                    .recover_torrent_metadata_only(info_hash, publication_url)
                    .await?
                {
                    Some(recovery) => (AddOutcome::Added, Some(recovery)),
                    None => return Err(reason),
                }
            }
            result => (result?, None),
        }
    };
    match outcome {
        AddOutcome::AlreadyPresent if preserve_existing => return Ok(None),
        AddOutcome::AlreadyPresent => {
            // The scoped list may miss another category or a concurrent add.
            // Never pause, reselect, or resume a job we did not create.
            verify_client_selection(client, info_hash, mapping).await?;
            let files = client.get_files(info_hash).await?;
            let names: Vec<_> = files.iter().map(|file| file.name.clone()).collect();
            return Ok(Some(PreparedBoundGrab {
                kept: Some(selected_indices(proof, &names)?),
                info_hash: info_hash.to_ascii_lowercase(),
                newly_added: false,
                mapping: mapping.clone(),
                recovery: None,
            }));
        }
        AddOutcome::Added => {}
    }
    // The strict native method returns only after metadata is ready and the
    // new job is stopped. Verify stop control before changing priorities;
    // a legacy paused-add or whole-download fallback is never permitted.
    let stopped = client.pause(info_hash).await;
    let validated = async {
        stopped?;
        let files = wait_for_files(client, info_hash, std::time::Duration::from_secs(10)).await?;
        let names: Vec<_> = files.iter().map(|file| file.name.clone()).collect();
        let selected = selected_indices(proof, &names)?;
        let unwanted: Vec<_> = (0..names.len())
            .filter(|index| !selected.contains(index))
            .collect();
        if !unwanted.is_empty() {
            client.set_file_wanted(info_hash, &unwanted, false).await?;
        }
        client.set_file_wanted(info_hash, &selected, true).await?;
        verify_client_selection(client, info_hash, mapping).await?;
        Ok(PreparedBoundGrab {
            kept: Some(selected),
            info_hash: info_hash.to_ascii_lowercase(),
            newly_added: true,
            mapping: mapping.clone(),
            recovery,
        })
    }
    .await;
    if validated.is_err() {
        // Keep all partial data. A reviewed source never falls back to a
        // whole download when metadata or a priority operation fails.
        let _ = client.pause(info_hash).await;
    }
    validated.map(Some)
}

pub(crate) async fn verify_client_selection(
    client: &dyn DownloadClient,
    hash: &str,
    mapping: &ReleaseMapping,
) -> Result<(), String> {
    let files = client.get_files(hash).await?;
    let actual: Vec<_> = files
        .iter()
        .map(|file| (file.name.as_str(), file.wanted))
        .collect();
    mapping.validate_bound_files(hash, &actual)
}

/// A picker uses cached indices. Refuse a changed client order before it can
/// apply those indices to different source files.
pub(crate) async fn validate_preview_manifest(
    client: &dyn DownloadClient,
    hash: &str,
    mapping: &ReleaseMapping,
    preview_names: &[String],
) -> Result<(), String> {
    let files = client.get_files(hash).await?;
    let names: Vec<_> = files.iter().map(|file| file.name.clone()).collect();
    if names != preview_names {
        return Err(
            "Episode mapping: the client file list changed. Reopen the file picker.".into(),
        );
    }
    let proof = mapping
        .bound_source()
        .ok_or("Episode mapping: missing source proof")?;
    proof.selected_indices(&names)?;
    Ok(())
}
