//! A retired single-file torrent can share its save directory with other
//! jobs. Inspect every native owner, including skipped and stopped files.
//! This exception to the directory-wide guard is for retired torrents only.
use super::QbitClient;
use crate::services::download_client::{check_info_hash, cleanup_inventory, normalize_info_hash};
use serde::Deserialize;
use std::{collections::BTreeSet, path::Path};

const UNKNOWN: &str = "qBittorrent did not return a usable native inventory";

#[derive(Deserialize)]
struct File {
    index: usize,
    name: String,
    size: i64,
}

#[derive(Deserialize)]
struct Job {
    hash: String,
    #[serde(default)]
    infohash_v1: String,
    #[serde(default)]
    infohash_v2: String,
    added_on: Option<i64>,
    name: String,
    state: String,
    progress: f64,
    size: i64,
    total_size: i64,
    downloaded: i64,
    downloaded_session: i64,
    completed: i64,
    save_path: String,
    download_path: String,
    content_path: String,
}

impl Job {
    // Transferring unrelated payloads can advance byte counters. Every
    // ownership field, including the absence of payload, must stay fixed.
    fn same_owner(&self, other: &Self) -> bool {
        self.hash == other.hash
            && self.infohash_v1 == other.infohash_v1
            && self.infohash_v2 == other.infohash_v2
            && self.added_on == other.added_on
            && self.name == other.name
            && self.save_path == other.save_path
            && self.download_path == other.download_path
            && self.content_path == other.content_path
            && self.total_size == other.total_size
            && self.metadata_only() == other.metadata_only()
    }

    fn metadata_only(&self) -> bool {
        self.state == "stoppedDL"
            && self.content_path.is_empty()
            && self.progress == 0.0
            && self.size == 0
            // qBittorrent reports an unknown total until metadata arrives.
            && self.total_size == -1
            && self.downloaded == 0
            && self.downloaded_session == 0
            && self.completed == 0
    }
}

impl QbitClient {
    pub(super) async fn incomplete_directory(&self) -> Result<Option<String>, String> {
        #[derive(Deserialize)]
        struct IncompleteDirectory {
            temp_path_enabled: bool,
            #[serde(default)]
            temp_path: String,
        }
        let preferences = self
            .do_get("/api/v2/app/preferences")
            .await
            .map_err(|_| "qBittorrent incomplete-directory settings are unavailable")?
            .error_for_status()
            .map_err(|_| UNKNOWN)?
            .json::<IncompleteDirectory>()
            .await
            .map_err(|_| UNKNOWN)?;
        if preferences.temp_path_enabled && preferences.temp_path.is_empty() {
            return Err(UNKNOWN.into());
        }
        Ok(preferences
            .temp_path_enabled
            .then_some(preferences.temp_path))
    }

    async fn owners(&self) -> Result<Vec<Job>, String> {
        let mut jobs = self
            .do_get("/api/v2/torrents/info")
            .await
            .map_err(|_| UNKNOWN)?
            .error_for_status()
            .map_err(|_| UNKNOWN)?
            .json::<Vec<Job>>()
            .await
            .map_err(|_| UNKNOWN)?;
        if jobs.len() > 256 {
            return Err("The qBittorrent inventory exceeds the retirement review limit".into());
        }
        jobs.sort_unstable_by(|a, b| a.hash.cmp(&b.hash));
        Ok(jobs)
    }

    pub(super) async fn exclude_torrent_owners(
        &self,
        source: &str,
        local_path: &str,
        retired: &str,
    ) -> Result<(), String> {
        check_info_hash(retired)?;
        let jobs = self.owners().await?;
        let mut seen = BTreeSet::new();
        for job in &jobs {
            let hash = normalize_info_hash(&job.hash)
                .filter(|hash| hash.eq_ignore_ascii_case(&job.hash))
                .ok_or(UNKNOWN)?;
            if !seen.insert(hash)
                || [&job.hash, &job.infohash_v1, &job.infohash_v2]
                    .iter()
                    .any(|id| id.eq_ignore_ascii_case(retired))
            {
                return Err("The retired torrent is present or its identity is ambiguous".into());
            }
        }
        let temp = if jobs.iter().any(|job| job.download_path.is_empty()) {
            self.incomplete_directory().await?
        } else {
            None
        };
        let mut visible = BTreeSet::new();
        let mut paths = BTreeSet::new();
        for job in &jobs {
            let mut dirs = vec![job.save_path.as_str()];
            if !job.download_path.is_empty() {
                dirs.push(&job.download_path);
            } else if let Some(path) = &temp {
                dirs.push(path);
            }
            if !local_path.is_empty() {
                dirs.push(local_path);
            }
            for dir in &dirs {
                if !Path::new(dir).is_absolute() || dir.split('/').any(|p| p == "..") {
                    return Err(UNKNOWN.into());
                }
                visible.insert((*dir).to_owned());
            }
            if !job.content_path.is_empty() {
                if !dirs
                    .iter()
                    .any(|dir| Path::new(&job.content_path).starts_with(dir))
                {
                    return Err(UNKNOWN.into());
                }
                paths.insert(job.content_path.clone());
            }
            // A disjoint save directory can still have a nested mount or
            // symlink exposing the candidate. Verify every manifest.
            // Do not turn a failed request (including a disappearing job's
            // 404) into an empty manifest as the metadata polling loop does.
            let files = self
                .do_get(&format!("/api/v2/torrents/files?hash={}", job.hash))
                .await
                .map_err(|_| UNKNOWN)?
                .error_for_status()
                .map_err(|_| UNKNOWN)?
                .json::<Vec<File>>()
                .await
                .map_err(|_| UNKNOWN)?;
            if files.is_empty()
                && job.metadata_only()
                && !job.name.is_empty()
                && !job.name.contains(['/', '\\'])
            {
                // Even a stopped, empty magnet cannot name this very file.
                for dir in dirs {
                    paths.insert(Path::new(dir).join(&job.name).display().to_string());
                }
                continue;
            }
            if files.is_empty()
                || job.content_path.is_empty()
                || files
                    .iter()
                    .try_fold(0i64, |sum, f| sum.checked_add(f.size))
                    != Some(job.total_size)
            {
                return Err(UNKNOWN.into());
            }
            for (index, file) in files.iter().enumerate() {
                if file.index != index
                    || file.size < 0
                    || file.name.contains('\\')
                    || file.name.split('/').any(|s| matches!(s, "" | "." | ".."))
                {
                    return Err(UNKNOWN.into());
                }
                for dir in &dirs {
                    paths.insert(Path::new(dir).join(&file.name).display().to_string());
                }
            }
        }
        cleanup_inventory::ensure_disjoint(source, paths, visible).await?;
        let current = self.owners().await?;
        if jobs.len() != current.len() || jobs.iter().zip(current).any(|(a, b)| !a.same_owner(&b)) {
            return Err("The qBittorrent inventory changed during the file check".into());
        }
        Ok(())
    }
}
