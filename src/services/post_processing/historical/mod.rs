//! Explicit, read-only inspection of pre-receipt imports. Never run this from
//! the cleanup scheduler or turn the result into a synthetic import receipt.
mod history;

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
    tdarr_checked: bool,
    tdarr_track_selection_verified: bool,
    client_checks_passed: bool,
    requirements_met: bool,
    track_and_playback_checks_passed: bool,
    omitted_tracks: Vec<String>,
    holds: Vec<String>,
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

async fn open(path: &Path) -> Result<SqlitePool, String> {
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
    let tdarr = paths::env_nonblank("RYOKAN_TDARR_DB")
        .ok_or("Set RYOKAN_TDARR_DB to the read-only database")?;
    let history =
        history::Archive::load(paths::env_nonblank("RYOKAN_TDARR_HISTORY").map(PathBuf::from))?;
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
        tdarr: Path::new(&tdarr),
        history: &history,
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
    tdarr: &'a Path,
    history: &'a history::Archive,
}

#[derive(sqlx::FromRow, Debug, PartialEq)]
struct Import {
    series_id: i64,
    client_id: i64,
    kind: String,
    hash: String,
    grabbed_at: String,
    imported_ms: i64,
    episode: i32,
    source: String,
    source_root: String,
    filename: String,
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
        return Err("Need one original hardlink, one current episode and one matching import record without an open review or protected mapping".into());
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
        out.episode = Some(r.episode);
        out.series_id = Some(r.series_id);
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
            library_identity: original.clone(),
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
        out.import_checked = title.is_ok();
        if route == guard::Route::Changed {
            out.holds
                .push("Download client settings changed since import".into())
        }
        if torrent {
            out.holds.push("Native torrent data is protected. Retain the job archive and review the original separately".into());
        } else {
            retained_cleanup::ensure_self_contained(job).await?;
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
        let verify = || async {
            let renamed = self
                .history
                .resolve(&path, &r.filename, r.series_id, &installed)?;
            tdarr_attestation::verify_inner(
                self.tdarr,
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
        let evidence = verify().await;
        out.tdarr_checked = evidence.is_ok();
        let selection = match &evidence {
            Ok(result) => result.as_ref(),
            Err(reason) => {
                out.holds.push(reason.clone());
                None
            }
        };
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
        policy_at_start.validate_minimum(&info)?;
        out.requirements_met = true;
        out.omitted_tracks = preservation::inspect_historical(
            source,
            &path,
            &policy_at_start,
            selection,
            &mut out.holds,
        )
        .await?;
        proof.recheck()?;
        if receipt(self.db, out.grab_id).await? != r
            || locate(self.db, self.cfg, &r).await? != path
            || policy().await? != policy_at_start
        {
            return Err("Import, library or media requirements changed during inspection".into());
        }
        if evidence.is_ok() {
            self.history.recheck()?;
        }
        if evidence.is_ok() && evidence != verify().await {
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
            retained_cleanup::ensure_self_contained(job).await?;
        }
        if title.is_ok() {
            guard::verify_title(self.db, &c).await?;
        }
        proof.recheck()?;
        out.track_and_playback_checks_passed = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
