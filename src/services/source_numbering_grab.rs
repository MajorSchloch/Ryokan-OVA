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
        ProofOrigin::AutomaticEntryPack
            | ProofOrigin::AutomaticNamedPack
            | ProofOrigin::AutomaticProloguePack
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
    pub(crate) fn mapping(&self) -> &ReleaseMapping {
        &self.mapping
    }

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
        // A client must prove ownership of an untouched metadata-only attempt
        // before the fallback can select any files in an existing job.
        let recovery = if !files.iter().all(|file| file.wanted && file.progress == 0.0) {
            client.forget_interrupted_add(info_hash).await?;
            None
        } else if let Some(publication_url) = proof.publication_url() {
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
    select_stopped(client, info_hash, mapping, recovery)
        .await
        .map(Some)
}

/// A range from an indexer has no independently published file list. Only
/// the stopped, hash-bound native job can supply that list. Never take over
/// an existing job or change the selection of a previous grab.
pub(crate) struct RangeInspection {
    hash: String,
    range: (i32, i32),
    episode: i32,
    domain: super::source_numbering::SourceDomain,
}

pub(crate) enum RangeHold {
    Occupied,
    InvalidManifest(String),
    Client(String),
}

impl From<String> for RangeHold {
    fn from(reason: String) -> Self {
        Self::Client(reason)
    }
}

// The native stopped add uses the hash alone to avoid merging trackers
// into an existing job. Reject transport-specific parameters. An aggregate
// feed can carry a private-tracker upgrade flag even for plain UDP swarms.
// In that case require multiple distinct, unauthenticated UDP announces.
fn hash_only_transport(magnet: &str, private_feed: bool) -> bool {
    let Ok(url) = reqwest::Url::parse(magnet) else {
        return false;
    };
    if url.scheme() != "magnet" || url.fragment().is_some() {
        return false;
    }
    let mut hosts = std::collections::HashSet::new();
    for (key, value) in url.query_pairs() {
        match key.to_ascii_lowercase().as_str() {
            "xt" | "dn" | "xl" => continue,
            "tr" => {}
            _ => return false,
        }
        let Ok(tracker) = reqwest::Url::parse(&value) else {
            return false;
        };
        let Some(host) = tracker.host_str() else {
            return false;
        };
        if (tracker.scheme() != "udp"
            && (private_feed || !matches!(tracker.scheme(), "http" | "https")))
            || !tracker.username().is_empty()
            || tracker.password().is_some()
            || tracker.query().is_some()
            || tracker.fragment().is_some()
            || !matches!(tracker.path(), "" | "/" | "/announce" | "/announce/")
        {
            return false;
        }
        hosts.insert(host.to_ascii_lowercase());
    }
    !private_feed || hosts.len() >= 2
}

impl RangeInspection {
    pub(crate) async fn check(
        db: &sqlx::SqlitePool,
        detail: &super::anilist::AnimeDetail,
        result: &super::nyaa::SearchResult,
        episode: i32,
        private_feed: bool,
        checks: &mut super::download_client::source_guard::SourceChecks,
    ) -> Result<Self, String> {
        use super::{anime_relations, auto_search, release_numbering, source_numbering};
        let hash = source_numbering::normalized_hash(&result.info_hash)?;
        let row = crate::models::series::get_by_anilist_id(db, detail.id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("Missing tracked release")?;
        if detail.id <= 0
            || !super::media::is_tv_format(&detail.format)
            || row.cumulative_prior_episodes != 0
            || anime_relations::has_source_namespace(detail.id)
            || anime_relations::offset_for(detail.id, detail.id_mal).is_some()
            || auto_search::verified_source::has_source_history(db, &hash).await?
        {
            return Err(
                "Episode mapping: range requires a new, unambiguous entry-relative source".into(),
            );
        }
        release_numbering::SourceIdentityChecks::from_detail(detail).check_result(result)?;
        let domain = source_numbering::load_domain(db, detail.id).await?;
        let context = release_numbering::NumberingContext::load(
            detail.id,
            detail.id_mal,
            &detail.format,
            detail.episodes,
            0,
            domain.source_season,
        )
        .await?;
        let range = context.check_pack_range(&result.title)?;
        if !(range.0..=range.1).contains(&episode) {
            return Err("Episode mapping: wanted episode outside advertised range".into());
        }
        let (magnet, _) = checks
            .prepare(
                db,
                ("indexer", result.indexer_id),
                auto_search::verified_source::grab_url(result, false),
                &hash,
                true,
            )
            .await
            .map_err(|e| e.to_string())?;
        if !hash_only_transport(&magnet, private_feed) {
            return Err("Episode mapping: this pack needs tracker-specific metadata".into());
        }
        Ok(Self {
            hash,
            range,
            episode,
            domain,
        })
    }

    pub(crate) async fn prepare(
        self,
        db: &sqlx::SqlitePool,
        client: &dyn DownloadClient,
    ) -> Result<PreparedBoundGrab, RangeHold> {
        use super::{auto_search, source_numbering};
        if client.protocol() != "torrent"
            || auto_search::verified_source::has_source_history(db, &self.hash).await?
            || source_numbering::load_domain(db, self.domain.root_anilist_id).await? != self.domain
        {
            return Err(RangeHold::Client(
                "Episode mapping: source ownership, route or numbering changed".into(),
            ));
        }
        if client
            .list_scoped()
            .await?
            .iter()
            .any(|item| item.hash.eq_ignore_ascii_case(&self.hash))
            || client.add_torrent_metadata_only(&self.hash).await? == AddOutcome::AlreadyPresent
        {
            return Err(RangeHold::Occupied);
        }
        client.pause(&self.hash).await?;
        let files = wait_for_files(client, &self.hash, std::time::Duration::from_secs(10)).await?;
        let names: Vec<_> = files.into_iter().map(|file| file.name).collect();
        let proof = BoundSourceProof::for_native_range(
            self.domain,
            &self.hash,
            &names,
            self.episode,
            self.range,
        )
        .map_err(RangeHold::InvalidManifest)?;
        let mapping = ReleaseMapping::from_bound_source(&proof)?;
        select_stopped(client, &self.hash, &mapping, None)
            .await
            .map_err(RangeHold::Client)
    }
}

async fn select_stopped(
    client: &dyn DownloadClient,
    info_hash: &str,
    mapping: &ReleaseMapping,
    mut recovery: Option<MetadataRecovery>,
) -> Result<PreparedBoundGrab, String> {
    let proof = mapping
        .bound_source()
        .ok_or("Episode mapping: missing source proof")?;
    // The strict native method returns only after metadata is ready and the
    // new job is stopped. Verify stop control before changing priorities;
    // a legacy paused-add or whole-download fallback is never permitted.
    // Recovery already proved a stopped job. Never send a control request
    // until we recheck the native owner, complete manifest and priorities.
    let stopped = if recovery.is_some() {
        Ok(())
    } else {
        client.pause(info_hash).await
    };
    let recovering = recovery.is_some();
    let validated = async {
        stopped?;
        let files = wait_for_files(client, info_hash, std::time::Duration::from_secs(10)).await?;
        let names: Vec<_> = files.iter().map(|file| file.name.clone()).collect();
        let selected = selected_indices(proof, &names)?;
        let unwanted: Vec<_> = (0..names.len())
            .filter(|index| !selected.contains(index))
            .collect();
        if let Some(ticket) = &recovery {
            if files.len() != ticket.manifest.len()
                || files
                    .iter()
                    .zip(&ticket.manifest)
                    .any(|(file, (name, size))| {
                        !file.wanted
                            || file.progress != 0.0
                            || file.name != *name
                            || file.size != *size
                    })
            {
                return Err(
                    "The pack changed during recovery. Its selection was preserved.".into(),
                );
            }
            client
                .check_recovered_files(info_hash, ticket, None)
                .await?;
        }
        if !unwanted.is_empty() {
            client.set_file_wanted(info_hash, &unwanted, false).await?;
        }
        if let Some(ticket) = &mut recovery {
            // The verified original selection was all normal. Never enable
            // a file again if the user deselected it while we were working.
            client
                .check_recovered_files(info_hash, ticket, Some(&selected))
                .await?;
            ticket.selected = Some(selected.clone());
        } else {
            client.set_file_wanted(info_hash, &selected, true).await?;
        }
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
    if validated.is_err() && !recovering {
        // Keep all partial data. A reviewed source never falls back to a
        // whole download when metadata or a priority operation fails.
        let _ = client.pause(info_hash).await;
    }
    validated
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
