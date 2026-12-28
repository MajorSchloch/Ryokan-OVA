//! The single native-action boundary for durable source exclusions.
//! Readers cover the native add/resume call. Retirement owns the writer while
//! it persists a block and removes the job. A database trigger also refuses a
//! late pending-owner write from an add that began before the block.
use super::*;
use sqlx::SqlitePool;
use std::sync::{Arc, LazyLock};
use tokio::sync::{RwLock, RwLockReadGuard};

pub static SOURCE_ACTION_LOCK: LazyLock<RwLock<()>> = LazyLock::new(|| RwLock::new(()));

pub(crate) struct SourceGuard {
    pub db: SqlitePool,
    pub inner: Arc<dyn DownloadClient>,
}

/// Only errors from this read-only step can advance to another search result.
#[derive(Debug)]
pub(crate) enum SourceCheckError {
    Candidate(String),
    Excluded(String),
    Indexer(String),
    Timeout,
    Unavailable(String),
}

impl std::fmt::Display for SourceCheckError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => f.write_str("Torrent metadata request timed out"),
            Self::Excluded(_) => f.write_str("Source excluded by seeding policy; reconsider it explicitly before another grab or resume"),
            Self::Candidate(reason) | Self::Indexer(reason) | Self::Unavailable(reason) => {
                f.write_str(reason)
            }
        }
    }
}

type Endpoint = (&'static str, Option<i64>, String);

/// An unavailable HTTP endpoint can be skipped for this search or feed poll.
/// Other endpoints and usable magnets from the same indexer remain eligible.
#[derive(Default)]
pub(crate) struct SourceChecks {
    timed_out: Option<std::collections::HashMap<Endpoint, String>>,
    unavailable: std::collections::HashMap<Endpoint, String>,
}

impl SourceChecks {
    /// A slow listing need not mean the whole indexer is down. Ranked searches
    /// can try a distinct alternative. RSS keeps its one-timeout limit.
    pub(crate) fn ranked() -> Self {
        Self {
            timed_out: Some(Default::default()),
            ..Self::default()
        }
    }

    fn timeout(&mut self, key: Endpoint, url: &str) {
        if let Some(first) = &mut self.timed_out
            && first.insert(key.clone(), url.to_owned()).is_none()
        {
            return;
        }
        self.unavailable
            .insert(key, SourceCheckError::Timeout.to_string());
    }

    fn check_endpoint(&self, key: &Endpoint, url: &str) -> Result<(), SourceCheckError> {
        if let Some(reason) = self.unavailable.get(key) {
            return Err(SourceCheckError::Indexer(reason.clone()));
        }
        if self
            .timed_out
            .as_ref()
            .and_then(|first| first.get(key))
            .is_some_and(|first| first == url)
        {
            return Err(SourceCheckError::Timeout);
        }
        Ok(())
    }

    pub(crate) async fn prepare(
        &mut self,
        db: &SqlitePool,
        source: (&'static str, Option<i64>),
        url: &str,
        claimed: &str,
        require_identity: bool,
    ) -> Result<(String, String), SourceCheckError> {
        let endpoint = reqwest::Url::parse(url)
            .ok()
            .filter(|u| matches!(u.scheme(), "http" | "https"))
            .map(|u| (source.0, source.1, u.origin().ascii_serialization()));
        if let Some(key) = &endpoint {
            self.check_endpoint(key, url)?;
        }
        match checked_source(db, url, claimed, require_identity).await {
            Ok((_guard, resolved, hash)) => Ok((resolved, hash)),
            Err(SourceCheckError::Timeout) => {
                if let Some(key) = endpoint {
                    self.timeout(key, url);
                }
                Err(SourceCheckError::Timeout)
            }
            Err(SourceCheckError::Indexer(reason)) => {
                if let Some(key) = endpoint {
                    self.unavailable.insert(key, reason.clone());
                }
                Err(SourceCheckError::Indexer(reason))
            }
            Err(error) => Err(error),
        }
    }
}

async fn checked_source(
    db: &SqlitePool,
    url: &str,
    claimed: &str,
    require_identity: bool,
) -> Result<(RwLockReadGuard<'static, ()>, String, String), SourceCheckError> {
    check_release_url(url)
        .map_err(|_| SourceCheckError::Candidate("Missing or invalid torrent link".into()))?;
    let guard = SOURCE_ACTION_LOCK.read().await;
    let has_blocks: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM torrent_seed_reviews WHERE blocked_at IS NOT NULL AND unblocked_at IS NULL)",
    )
    .fetch_one(db)
    .await
    .map_err(|e| SourceCheckError::Unavailable(format!("Source exclusion check unavailable: {e}")))?;
    // With no durable exclusions, preserve native HTTP compatibility. The
    // shared lock prevents a block from appearing during this native call.
    if !require_identity && !has_blocks && !url.to_ascii_lowercase().starts_with("magnet:") {
        return Ok((guard, url.to_owned(), claimed.to_owned()));
    }
    let (actual, url) = if url.to_ascii_lowercase().starts_with("magnet:") {
        crate::services::torrent_file::canonical_magnet(url).map_err(SourceCheckError::Candidate)?
    } else {
        crate::services::torrent_file::public_source_magnet(url).await?
    };
    if !claimed.is_empty() && normalize_info_hash(claimed).as_ref() != Some(&actual) {
        return Err(SourceCheckError::Candidate(
            "The supplied hash does not match the source identity".into(),
        ));
    }
    if crate::models::seed_policy::is_blocked(db, &actual)
        .await
        .map_err(|e| {
            SourceCheckError::Unavailable(format!("Source exclusion check unavailable: {e}"))
        })?
    {
        return Err(SourceCheckError::Excluded(actual));
    }
    Ok((guard, url, actual))
}
impl SourceGuard {
    async fn allow_regular_add(&self, hash: &str) -> Result<(), String> {
        if normalize_info_hash(hash).is_some() && self.needs_isolated_pack(hash).await? {
            return Err("This retired pack requires a fresh verified file selection.".into());
        }
        Ok(())
    }

    /// An add can time out after the client accepted it. Report what its
    /// queue confirms, without adopting the job or changing its selection.
    async fn unconfirmed_add(&self, hash: &str, error: String) -> String {
        if normalize_info_hash(hash).is_none() {
            return format!("{error}. No exact torrent ID is available to check the client queue.");
        }
        let status = match self.inner.list_scoped().await {
            Ok(items)
                if items
                    .iter()
                    .any(|item| item.hash.eq_ignore_ascii_case(hash)) =>
            {
                "The client already lists this torrent. Its ownership and selection need review."
            }
            Ok(_) => {
                "The client did not list this torrent when checked. Submission remains unconfirmed."
            }
            Err(_) => "The client queue could not be checked. Submission remains unconfirmed.",
        };
        format!("{error}. {status}")
    }

    async fn permit(&self, hash: &str) -> Result<RwLockReadGuard<'static, ()>, String> {
        check_info_hash(hash)?;
        let guard = SOURCE_ACTION_LOCK.read().await;
        if crate::models::seed_policy::is_blocked(&self.db, hash)
            .await
            .map_err(|e| format!("Source exclusion check unavailable: {e}"))?
        {
            return Err("Source excluded by seeding policy; reconsider it explicitly before another grab or resume".into());
        }
        Ok(guard)
    }
}

#[async_trait]
impl DownloadClient for SourceGuard {
    async fn test(&self) -> Result<String, String> {
        self.inner.test().await
    }
    async fn add_torrent(&self, url: &str, hash: &str) -> Result<AddOutcome, String> {
        let (_guard, url, hash) = checked_source(&self.db, url, hash, false)
            .await
            .map_err(|e| e.to_string())?;
        self.allow_regular_add(&hash).await?;
        self.inner.add_torrent(&url, &hash).await
    }
    async fn add_torrent_returning_id(
        &self,
        url: &str,
        hash: &str,
    ) -> Result<(AddOutcome, String), String> {
        let (_guard, url, hash) = checked_source(&self.db, url, hash, false)
            .await
            .map_err(|e| e.to_string())?;
        self.allow_regular_add(&hash).await?;
        match self.inner.add_torrent_returning_id(&url, &hash).await {
            Ok(outcome) => Ok(outcome),
            Err(error) => Err(self.unconfirmed_add(&hash, error).await),
        }
    }
    async fn add_torrent_paused(&self, url: &str, hash: &str) -> Result<AddOutcome, String> {
        let (_guard, url, hash) = checked_source(&self.db, url, hash, false)
            .await
            .map_err(|e| e.to_string())?;
        self.allow_regular_add(&hash).await?;
        self.inner.add_torrent_paused(&url, &hash).await
    }
    async fn confirms_torrent_absent(&self, hash: &str) -> Result<bool, String> {
        self.inner.confirms_torrent_absent(hash).await
    }
    async fn needs_isolated_pack(&self, hash: &str) -> Result<bool, String> {
        crate::models::grabbed_torrents::retired_pack::needs_isolated_add(&self.db, hash).await
    }
    async fn add_isolated_pack(
        &self,
        hash: &str,
        publication: Option<&str>,
    ) -> Result<(AddOutcome, Option<MetadataRecovery>), String> {
        let _guard = self.permit(hash).await?;
        let preview: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pending_grabs WHERE info_hash=? COLLATE NOCASE)",
        )
        .bind(hash)
        .fetch_one(&self.db)
        .await
        .map_err(|e| e.to_string())?;
        if preview || !self.needs_isolated_pack(hash).await? {
            return Err("The pack now has another selection. It remains held.".into());
        }
        self.inner.add_isolated_pack(hash, publication).await
    }
    async fn add_torrent_metadata_only(&self, hash: &str) -> Result<AddOutcome, String> {
        let _guard = self.permit(hash).await?;
        self.allow_regular_add(hash).await?;
        self.inner.add_torrent_metadata_only(hash).await
    }
    async fn stranded_pack_metadata(
        &self,
        hash: &str,
        publication: &str,
    ) -> Result<Option<Vec<u8>>, String> {
        let _guard = self.permit(hash).await?;
        self.allow_regular_add(hash).await?;
        self.inner.stranded_pack_metadata(hash, publication).await
    }
    async fn recover_torrent_metadata_only(
        &self,
        hash: &str,
        publication_url: &str,
    ) -> Result<Option<MetadataRecovery>, String> {
        let _guard = self.permit(hash).await?;
        self.allow_regular_add(hash).await?;
        let claimed: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM grabbed_torrents WHERE hash=? COLLATE NOCASE
               AND (state IN ('pending','imported') OR library_migration_bridge IS NOT NULL)
               UNION ALL SELECT 1 FROM pending_grabs WHERE info_hash=? COLLATE NOCASE)",
        )
        .bind(hash)
        .bind(hash)
        .fetch_one(&self.db)
        .await
        .map_err(|_| "Could not check ownership of the existing metadata attempt.")?;
        if claimed {
            self.inner.forget_interrupted_add(hash).await?;
            return Ok(None);
        }
        self.inner
            .recover_torrent_metadata_only(hash, publication_url)
            .await
    }
    async fn forget_interrupted_add(&self, hash: &str) -> Result<(), String> {
        self.inner.forget_interrupted_add(hash).await
    }
    async fn check_recovered_files(
        &self,
        hash: &str,
        recovery: &MetadataRecovery,
        selected: Option<&[usize]>,
    ) -> Result<(), String> {
        let _guard = self.permit(hash).await?;
        let claimed: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pending_grabs WHERE info_hash=? COLLATE NOCASE
               UNION ALL SELECT 1 FROM grabbed_torrents WHERE hash=? COLLATE NOCASE
               AND (state='pending' OR (state='imported' AND NOT ?) OR library_migration_bridge IS NOT NULL))",
        )
        .bind(hash)
        .bind(hash)
        .bind(recovery.isolated_path.is_some())
        .fetch_one(&self.db)
        .await
        .map_err(|e| e.to_string())?;
        if claimed || self.needs_isolated_pack(hash).await? != recovery.isolated_path.is_some() {
            return Err(
                "Pack ownership changed during recovery. The selection was preserved.".into(),
            );
        }
        self.inner
            .check_recovered_files(hash, recovery, selected)
            .await
    }
    async fn finish_torrent_metadata_recovery(
        &self,
        hash: &str,
        recovery: &MetadataRecovery,
    ) -> Result<(), String> {
        let _guard = self.permit(hash).await?;
        self.inner
            .finish_torrent_metadata_recovery(hash, recovery)
            .await
    }
    async fn add_torrent_with_file_filter(
        &self,
        url: &str,
        hash: &str,
        filter: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
    ) -> Result<SelectiveOutcome, String> {
        let (_guard, url, hash) = checked_source(&self.db, url, hash, false)
            .await
            .map_err(|e| e.to_string())?;
        self.allow_regular_add(&hash).await?;
        match self
            .inner
            .add_torrent_with_file_filter(&url, &hash, filter)
            .await
        {
            Ok(outcome) => Ok(outcome),
            Err(error) => Err(self.unconfirmed_add(&hash, error).await),
        }
    }
    async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
        self.inner.list_scoped().await
    }
    async fn check_retained_source(
        &self,
        source: &str,
        local_path: &str,
        verified_job: Option<&str>,
    ) -> Result<(), String> {
        self.inner
            .check_retained_source(source, local_path, verified_job)
            .await
    }

    async fn check_retired_torrent(
        &self,
        source: &str,
        local_path: &str,
        retired_hash: &str,
    ) -> Result<(), String> {
        self.inner
            .check_retired_torrent(source, local_path, retired_hash)
            .await
    }

    async fn list_scoped_fresh(&self) -> Result<Vec<DownloadItem>, String> {
        self.inner.list_scoped_fresh().await
    }
    async fn download_stall(
        &self,
        hash: &str,
        idle_seconds: i64,
    ) -> Result<Option<DownloadStall>, String> {
        self.inner.download_stall(hash, idle_seconds).await
    }
    async fn confirm_skipped_manifest(
        &self,
        hash: &str,
        files: &[DownloadFile],
    ) -> Result<Option<i64>, String> {
        self.inner.confirm_skipped_manifest(hash, files).await
    }
    async fn get_files(&self, hash: &str) -> Result<Vec<DownloadFile>, String> {
        self.inner.get_files(hash).await
    }
    async fn pause(&self, hash: &str) -> Result<(), String> {
        self.inner.pause(hash).await
    }
    async fn resume(&self, hash: &str) -> Result<(), String> {
        let _guard = self.permit(hash).await?;
        self.allow_regular_add(hash).await?;
        self.inner.resume(hash).await
    }
    async fn delete(&self, hash: &str, delete_files: bool) -> Result<(), String> {
        self.inner.delete(hash, delete_files).await
    }
    async fn set_file_wanted(
        &self,
        hash: &str,
        files: &[usize],
        wanted: bool,
    ) -> Result<(), String> {
        let _guard = self.permit(hash).await?;
        self.inner.set_file_wanted(hash, files, wanted).await
    }
    async fn set_seed_rules(&self, hash: &str, rules: SeedRules) -> Result<(), String> {
        self.inner.set_seed_rules(hash, rules).await
    }
    fn sonarr_impl_name(&self) -> &'static str {
        self.inner.sonarr_impl_name()
    }
    fn protocol(&self) -> &'static str {
        self.inner.protocol()
    }
}

#[test]
fn ranked_search_can_try_a_different_link_after_a_single_timeout() {
    let endpoint = ("indexer", Some(1), "https://example.invalid".to_owned());
    let mut ranked = SourceChecks::ranked();
    ranked.timeout(endpoint.clone(), "/first");
    assert!(ranked.check_endpoint(&endpoint, "/first").is_err());
    assert!(ranked.check_endpoint(&endpoint, "/second").is_ok());
    ranked.timeout(endpoint.clone(), "/second");
    assert!(ranked.check_endpoint(&endpoint, "/third").is_err());

    let mut poll = SourceChecks::default();
    poll.timeout(endpoint.clone(), "/first");
    assert!(poll.check_endpoint(&endpoint, "/second").is_err());
}
