//! Explicit, read-only inspection of pre-receipt imports. Never run this from
//! the cleanup scheduler or turn the result into a synthetic import receipt.
mod history;
mod routes;

use super::{
    nzbget_cleanup_files::{DownloadCopy, snapshot_retained},
    preservation,
    retained_cleanup::{self, Candidate},
    retained_source_guard as guard,
    tdarr_attestation::{self, HistoricalImport},
};
use crate::{
    DownloadClientsCache,
    models::{config, download_clients, series},
    services::{
        download_client, language_preferences, media, media_info, media_requirements, paths,
        source_ffprobe,
    },
};
use serde::Serialize;
use sqlx::{
    SqlitePool,
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Serialize, Default)]
struct Report {
    grab_id: i64,
    episode: Option<i32>,
    series_id: Option<i64>,
    source_bytes: Option<u64>,
    import_checked: bool,
    import_mode: Option<String>,
    activity_matched: bool,
    current_requirements: Option<media_requirements::Status>,
    independent_media_verified: bool,
    tdarr_checked: bool,
    tdarr_track_selection_verified: bool,
    client_checks_passed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    archived_route_correlated: Option<bool>,
    requirements_met: bool,
    track_and_playback_checks_passed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_comparison: Option<TargetComparison>,
    omitted_tracks: Vec<String>,
    holds: Vec<String>,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum TargetComparison {
    VerifiedMedia {
        evidence: preservation::TargetEvidence,
    },
    Held {
        reason: String,
    },
}

fn selection(args: &[String]) -> Result<(&Path, Vec<i64>), String> {
    let [flag, root, ids @ ..] = args else {
        return Err(USAGE.into());
    };
    let root = Path::new(root);
    if flag != "--verify-historical-sources"
        || !root.is_absolute()
        || root.parent().is_none()
        || !(1..=32).contains(&ids.len())
    {
        return Err(USAGE.into());
    }
    let mut seen = BTreeSet::new();
    let ids = ids
        .iter()
        .map(|id| {
            id.parse()
                .ok()
                .filter(|n| *n > 0 && seen.insert(*n))
                .ok_or(USAGE)
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok((root, ids))
}

const USAGE: &str = "Use --verify-historical-sources ABSOLUTE_DOWNLOAD_DIRECTORY GRAB_ID [GRAB_ID …] with 1 to 32 distinct positive IDs";

pub(super) async fn open(path: &Path) -> Result<SqlitePool, String> {
    SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(false)
                .read_only(true)
                .pragma("query_only", "ON")
                .busy_timeout(Duration::from_secs(5)),
        )
        .await
        .map_err(|_| "Cannot read the existing Ryokan database".into())
}

/// One JSON object per requested job. An incomplete report is never approval.
pub async fn run(args: &[String]) -> Result<(), String> {
    let (root, ids) = selection(args)?;
    let tdarr = paths::env_nonblank("RYOKAN_TDARR_DB").map(PathBuf::from);
    let history =
        history::Archive::load(paths::env_nonblank("RYOKAN_TDARR_HISTORY").map(PathBuf::from))?;
    let snapshots =
        routes::Snapshots::load(paths::env_nonblank("RYOKAN_IMPORT_SNAPSHOTS").map(PathBuf::from))
            .await?;
    let db = open(&paths::live_db_path()).await?;
    let cfg = config::get_config(&db)
        .await
        .map_err(|_| "Cannot read settings")?
        .ok_or("Settings unavailable")?;
    let media = Path::new(&cfg.media_root);
    check_roots(root, media, &cfg.recycle_bin_path)?;
    let client_rows = download_clients::list_all(&db)
        .await
        .map_err(|_| "Cannot read download clients")?;
    let clients = DownloadClientsCache::default();
    download_client::rebuild_clients_cache(&clients, &db).await;
    let audit = Audit {
        db: &db,
        clients: &clients,
        client_rows: &client_rows,
        root,
        cfg: &cfg,
        tdarr: tdarr.as_deref(),
        history: &history,
        snapshots: snapshots.as_ref(),
    };
    for grab_id in ids {
        let mut report = Report {
            grab_id,
            ..Default::default()
        };
        if let Err(reason) = audit.check(&mut report).await {
            report.holds.push(reason);
        }
        let status = if report.holds.is_empty() {
            "verified_for_review"
        } else {
            "held"
        };
        println!(
            "{}",
            serde_json::json!({"status":status,"read_only":true,"checks":report})
        );
    }
    db.close().await;
    Ok(())
}

fn check_roots(root: &Path, library: &Path, recycle: &str) -> Result<(), String> {
    let mut roots = vec![root, library];
    if !recycle.trim().is_empty() {
        roots.push(Path::new(recycle));
    }
    for (i, p) in roots.iter().enumerate() {
        if !p.is_absolute()
            || p.parent().is_none()
            || !p.is_dir()
            || p.canonicalize().ok().as_deref() != Some(*p)
            || roots[..i]
                .iter()
                .any(|other| p.starts_with(other) || other.starts_with(p))
        {
            return Err("Download, library and recovery directories must be accessible, canonical and separate".into());
        }
    }
    Ok(())
}

struct Audit<'a> {
    db: &'a SqlitePool,
    clients: &'a DownloadClientsCache,
    client_rows: &'a [download_clients::DownloadClientRow],
    root: &'a Path,
    cfg: &'a config::Config,
    tdarr: Option<&'a Path>,
    history: &'a history::Archive,
    snapshots: Option<&'a routes::Snapshots>,
}

#[derive(sqlx::FromRow, Debug, PartialEq)]
struct Import {
    import_mode: String,
    series_id: i64,
    client_id: i64,
    kind: String,
    hash: String,
    grabbed_at: String,
    imported_ms: i64,
    episode: i32,
    source: String,
    source_root: String,
    filename: Option<String>,
}

async fn receipt<'a>(
    db: impl sqlx::Executor<'a, Database = sqlx::Sqlite>,
    id: i64,
) -> Result<Import, String> {
    let mut records: Vec<Import> = sqlx::query_as(include_str!("import.sql"))
        .bind(id)
        .fetch_all(db)
        .await
        .map_err(|_| "Cannot verify historical import data")?;
    if records.len() != 1 {
        return Err("Need one unambiguous single-episode import with a completed tag and no conflicting activity, review or protected mapping".into());
    }
    Ok(records.pop().unwrap())
}

async fn locate(db: &SqlitePool, cfg: &config::Config, r: &Import) -> Result<PathBuf, String> {
    let series = series::get_by_id(db, r.series_id)
        .await
        .map_err(|_| "Cannot read the imported series")?
        .ok_or("Series no longer exists")?;
    let dir = Path::new(&cfg.media_root).join(&series.folder_name);
    if !dir.starts_with(&cfg.media_root)
        || dir.canonicalize().ok().as_deref() != Some(dir.as_path())
    {
        return Err("Invalid release path".into());
    }
    let files = media::scan_series_folder_checked(&cfg.media_root, &series).await?;
    let mut options = files.iter().filter(|f| f.holds(r.episode));
    let f = options.next().ok_or("No current file for this episode")?;
    let path = dir.join(&f.filename);
    if options.next().is_some() || !f.episodes().eq([r.episode]) || !path.starts_with(&dir) {
        return Err("Multiple files or episodes share this slot".into());
    }
    Ok(path)
}

async fn single_download(job: &Path, source: &Path) -> Result<(), String> {
    let read_error = |_| "Cannot inspect the complete NZBGet job directory";
    let mut items = tokio::fs::read_dir(job).await.map_err(read_error)?;
    let first = items.next_entry().await.map_err(read_error)?;
    if first.is_none_or(|entry| entry.path() != source)
        || items.next_entry().await.map_err(read_error)?.is_some()
    {
        return Err("The job does not contain exactly the original download file".into());
    }
    Ok(())
}

impl Audit<'_> {
    async fn owners(&self, r: &Import) -> Result<Option<i64>, String> {
        let rows = download_clients::list_all(self.db)
            .await
            .map_err(|_| "Cannot read download clients")?;
        if rows != self.client_rows {
            return Err("Download client settings changed during inspection".into());
        }
        let pool = self.clients.read().await.clone();
        let nzb = r.kind == "nzbget";
        if nzb && !download_client::nzbget::owns_job_key(&r.hash, r.client_id) {
            return Err("Unknown NZBGet job key".into());
        }
        let mut found = false;
        let mut native_id = None;
        for row in rows {
            let client = pool
                .clients
                .get(&row.id)
                .filter(|c| row.enabled && c.sonarr_impl_name().eq_ignore_ascii_case(&row.kind))
                .ok_or("Cannot check every configured client")?;
            let owner = row.id == r.client_id;
            if owner {
                if row.kind != r.kind {
                    return Err("Import client changed".into());
                }
                found = true;
            }
            client
                .check_retained_source(
                    &r.source,
                    &row.download_path,
                    (owner && nzb).then_some(r.hash.as_str()),
                )
                .await?;
            if owner && nzb {
                native_id = Some(
                    client
                        .verify_completed_cleanup(&r.hash, &r.source_root)
                        .await
                        .map_err(|_| "No unique successful NZBGet history entry")?,
                );
            }
        }
        if !found {
            return Err("Missing import client".into());
        }
        Ok(native_id)
    }

    async fn check(&self, out: &mut Report) -> Result<(), String> {
        let r = receipt(self.db, out.grab_id).await?;
        out.series_id = Some(r.series_id);
        out.episode = Some(r.episode);
        out.import_mode = Some(r.import_mode.clone());
        let source = Path::new(&r.source);
        let job = Path::new(&r.source_root);
        let torrent = r.kind == "qbittorrent";
        if !source.starts_with(self.root)
            || !job.starts_with(self.root)
            || source.canonicalize().ok().as_deref() != Some(source)
            || (torrent && source != job)
            || (!torrent && (source.parent() != Some(job) || job == self.root))
        {
            return Err(
                "The job does not own one supported original under the download root".into(),
            );
        }
        let path = locate(self.db, self.cfg, &r).await?;
        if ![source, path.as_path()].iter().all(|p| {
            p.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("mkv"))
        }) {
            return Err("Historical inspection supports only Matroska files".into());
        }
        let source_stat = retained_cleanup::identity(source)
            .await
            .ok_or("Original file unavailable")?;
        out.source_bytes = Some(source_stat.size);
        let original = source_stat.cache_key();
        let (proof, installed) = snapshot_retained(
            source.parent().ok_or("No download directory")?,
            Path::new(&self.cfg.media_root),
            DownloadCopy {
                source: source.into(),
                library: path.clone(),
            },
            &original,
        )?;
        // A bind mount can expose a single-link file under two names.
        if (source_stat.device, source_stat.inode) == (installed.device, installed.inode) {
            return Err("The library and download paths refer to the same file".into());
        }
        let resolve = || {
            let filename = r
                .filename
                .as_deref()
                .ok_or("No original import activity connects this download to the library file")?;
            let renamed = self
                .history
                .resolve(&path, filename, r.series_id, &installed)?;
            if let Some((old, _)) = renamed
                && !matches!(std::fs::symlink_metadata(old), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
            {
                return Err("The former library path is still occupied or unreadable".into());
            }
            Ok::<_, String>(renamed)
        };
        let activity = resolve();
        if let Err(reason) = &activity {
            out.holds.push(reason.clone());
        }
        out.activity_matched = activity.is_ok();
        let c = Candidate {
            id: 0,
            grab_id: out.grab_id,
            hash: r.hash.clone(),
            grabbed_at: r.grabbed_at.clone(),
            client_id: r.client_id,
            series_id: r.series_id,
            episodes_json: format!("[{}]", r.episode),
            source_root: r.source_root.clone(),
            source: r.source.clone(),
            library: path.to_str().ok_or("Invalid library filename")?.into(),
            source_identity: original.clone(),
            library_identity: installed.cache_key(),
        };
        let route = {
            let mut connection = self
                .db
                .acquire()
                .await
                .map_err(|_| "Cannot read import owners")?;
            guard::check_import(&mut connection, &c, None).await?
        };
        let title = guard::verify_title(self.db, &c).await;
        if let Err(reason) = &title {
            out.holds.push(reason.clone());
        }
        out.import_checked = title.is_ok() && out.activity_matched;
        if route == guard::Route::Changed {
            out.holds
                .push("Download client settings changed since import".into())
        }
        if torrent {
            out.holds.push("Native torrent data is protected. Retain the job archive and review the original separately".into());
        } else {
            single_download(job, source).await?;
        }
        let owner_check = || async {
            tokio::time::timeout(Duration::from_secs(30), self.owners(&r))
                .await
                .map_err(|_| "Download client check timed out")?
        };
        let owners = owner_check().await;
        if let Err(reason) = &owners {
            out.holds.push(reason.clone())
        }
        // A copy never shared the original download inode. Even if Tdarr
        // has a job for this path, its input stamp cannot certify this copy.
        let verify = || async {
            let renamed = resolve()?;
            tdarr_attestation::verify_inner(
                self.tdarr
                    .ok_or("The read-only Tdarr database is unavailable")?,
                &path,
                &original,
                &installed,
                Some(HistoricalImport {
                    renamed,
                    imported_ms: r.imported_ms,
                }),
            )
            .await
        };
        let independent = r.import_mode == "copy" || !out.activity_matched || self.tdarr.is_none();
        let evidence = if independent {
            None
        } else {
            match verify().await {
                Ok(selection) => Some(selection),
                Err(reason) => {
                    out.holds.push(reason);
                    None
                }
            }
        };
        out.tdarr_checked = evidence.is_some();
        let selection = evidence.as_ref().and_then(Option::as_ref);
        out.tdarr_track_selection_verified = selection.is_some();
        let policy = || async {
            let current = config::get_config(self.db)
                .await
                .map_err(|_| "Cannot confirm current settings")?
                .ok_or("Missing current settings")?;
            if self.cfg.media_root != current.media_root
                || self.cfg.recycle_bin_path != current.recycle_bin_path
            {
                return Err("Library or recovery roots changed during verification".into());
            }
            let effective =
                language_preferences::effective_config(self.db, &current, r.series_id).await?;
            let policy = media_requirements::Policy::from_config(&effective);
            if !policy.enabled {
                return Err::<_, String>("Current media requirements are disabled".into());
            }
            Ok(policy)
        };
        let policy_at_start = policy().await?;
        let raw = source_ffprobe::run_ffprobe(&path)
            .await
            .map_err(|_| "Unable to inspect current library file")?;
        let info = media_info::parse_probe_json(&raw, installed.clone(), false)
            .map_err(|_| "Invalid library media information")?;
        // Never credit an external track in a historical file comparison.
        let status = policy_at_start.status(&info);
        // Keep the current policy assessment separate from preservation.
        // A codec change may meet the target but cannot prove a remux.
        let prior_holds = out.holds.len();
        let result = async {
            policy_at_start.validate_minimum(&info)?;
            if independent {
                preservation::verify_independent(source, &path, &policy_at_start).await?;
                Ok(Vec::new())
            } else {
                preservation::inspect_historical(
                    source,
                    &path,
                    &policy_at_start,
                    selection,
                    &mut out.holds,
                )
                .await
            }
        }
        .await;
        // This is a separate media diagnostic. Preserve every original hold,
        // including changed client routes, and never create a cleanup receipt.
        let target_comparison = if retained_cleanup::preview_target()
            && !torrent
            && status.target_met
            && status.minimum_met
            && (result.is_err() || prior_holds != out.holds.len())
            && let Some(selected) = selection
        {
            Some(
                match preservation::verify_target(source, &path, &policy_at_start, selected).await {
                    Ok(evidence) => TargetComparison::VerifiedMedia { evidence },
                    Err(reason) => TargetComparison::Held { reason },
                },
            )
        } else {
            None
        };
        proof.recheck()?;
        if receipt(self.db, out.grab_id).await? != r
            || locate(self.db, self.cfg, &r).await? != path
            || policy().await? != policy_at_start
        {
            return Err("Import, library or media requirements changed during inspection".into());
        }
        if out.activity_matched {
            self.history.recheck()?;
            if activity != resolve() {
                return Err("Historical filename evidence changed during inspection".into());
            }
        }
        if let Some(previous) = evidence
            && previous != verify().await?
        {
            return Err("Tdarr evidence changed during inspection".into());
        }
        if let Ok(native_id) = owners {
            if owner_check().await? != native_id {
                return Err("The native job changed during verification".into());
            }
            out.client_checks_passed = true;
        }
        {
            let mut conn = self
                .db
                .acquire()
                .await
                .map_err(|_| "Cannot recheck import owners")?;
            if guard::check_import(&mut conn, &c, None).await? != route {
                return Err("Client changed during verification".into());
            }
        }
        if !torrent {
            single_download(job, source).await?;
        }
        if title.is_ok() {
            guard::verify_title(self.db, &c).await?;
        }
        // Backup matches explain an old hold. They cannot establish
        // continuous ownership or replace any of the live checks.
        if route == guard::Route::Changed
            && r.kind == "nzbget"
            && out.client_checks_passed
            && out.import_checked
            && let Some(snapshots) = self.snapshots
        {
            match snapshots.correlates(self.db, out.grab_id).await {
                Ok(matched) => out.archived_route_correlated = Some(matched),
                Err(reason) => out.holds.push(reason),
            }
        }
        proof.recheck()?;
        out.requirements_met = status.minimum_met;
        out.target_comparison = target_comparison;
        out.current_requirements = Some(status);
        out.omitted_tracks = result?;
        out.independent_media_verified = independent;
        out.track_and_playback_checks_passed = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
