//! Durable import evidence and a bounded, opt-in post-transcode cleanup pass.
use std::ops::RangeInclusive;
use std::path::Path;

use sqlx::SqlitePool;

use super::nzbget_cleanup_files::{DownloadCopy, snapshot_retained};
use super::{
    failed_source_cleanup, preservation, retained_source_guard as guard, tdarr_attestation,
};
use crate::AppState;
use crate::models::{config, download_clients, grabbed_torrents::GrabbedTorrent};
use crate::services::{media_info::FileIdentity, paths, receive_only};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Off,
    Preview,
    Apply,
}

impl Mode {
    fn current() -> Self {
        Self::read("RYOKAN_TDARR_CLEANUP")
    }

    fn target() -> Self {
        Self::read("RYOKAN_TDARR_TARGET_CLEANUP")
    }

    fn read(name: &str) -> Self {
        match paths::env_nonblank(name).as_deref() {
            Some("preview") => Self::Preview,
            Some("apply") => Self::Apply,
            _ => Self::Off,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Preview => "Preview",
            Self::Apply => "Automatic",
        }
    }

    fn limited_by(self, base: Self) -> Self {
        match (self, base) {
            (Self::Off, _) | (_, Self::Off) => Self::Off,
            (Self::Apply, Self::Apply) => Self::Apply,
            _ => Self::Preview,
        }
    }
}

pub(super) fn preview_target() -> bool {
    Mode::target() != Mode::Off
}

pub fn enabled() -> bool {
    Mode::current() != Mode::Off
}

pub(crate) fn applies() -> bool {
    Mode::current() == Mode::Apply
}

pub(crate) async fn migrate(db: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS retained_download_files (
        id INTEGER PRIMARY KEY,
        grab_id INTEGER NOT NULL REFERENCES grabbed_torrents(id) ON DELETE CASCADE,
        hash TEXT NOT NULL, grabbed_at TEXT NOT NULL, client_id INTEGER NOT NULL,
        series_id INTEGER NOT NULL, episodes_json TEXT NOT NULL, source_root TEXT NOT NULL,
        source TEXT NOT NULL, library TEXT NOT NULL, source_identity TEXT NOT NULL,
        library_identity TEXT NOT NULL, retired_library_identity TEXT, status TEXT NOT NULL DEFAULT 'waiting',
        reason TEXT NOT NULL DEFAULT '', next_check INTEGER NOT NULL DEFAULT 0,
        checked_at INTEGER, UNIQUE(grab_id, grabbed_at, hash, source));
        CREATE INDEX IF NOT EXISTS retained_files_due ON retained_download_files(next_check, id);
        ",
    )
    .execute(db)
    .await?;
    // The old single-file NZB receipt binds both original identities. In this
    // case the one owner's complete coverage also identifies this exact file.
    // Other historical source lists do not establish this relationship.
    sqlx::query("INSERT OR IGNORE INTO retained_download_files
        (grab_id,hash,grabbed_at,client_id,series_id,episodes_json,source_root,source,library,source_identity,library_identity)
        SELECT g.id, g.hash, g.grabbed_at, g.download_client_id, g.series_id, j.value,
            r ->> '$.source_root', r ->> '$.files[0].paths.source', r ->> '$.files[0].paths.library',
            r ->> '$.files[0].source_identity', r ->> '$.files[0].library_identity'
        FROM (SELECT *, CASE WHEN json_valid(nzbget_cleanup_receipt) THEN nzbget_cleanup_receipt END AS r,
             CASE WHEN json_valid(imported_episode_coverage) THEN imported_episode_coverage END AS coverage,
             CASE WHEN json_valid(imported_source_paths) THEN imported_source_paths END AS source_paths
             FROM grabbed_torrents) g
        JOIN download_clients d ON d.id=g.download_client_id AND d.kind='nzbget'
        JOIN json_each(g.coverage) j ON j.key=CAST(g.series_id AS TEXT) AND j.type='array'
        WHERE g.state='imported' AND g.client_removed_at IS NULL AND g.library_migration_bridge IS NULL
          AND g.import_mode='hardlink' AND json_array_length(r,'$.files')=1
          AND (r ->> '$.files[0].source_identity')=(r ->> '$.files[0].library_identity')
          AND (r ->> '$.grabbed_at')=g.grabbed_at AND (SELECT count(*) FROM json_each(g.coverage))=1
          AND json_array_length(CASE WHEN json_valid(j.value) THEN j.value END)>0
          AND json_array_length(source_paths)=1
          AND (r ->> '$.files[0].paths.source')=(source_paths ->> '$[0]')")
        .execute(db).await?;
    Ok(())
}

#[derive(Clone, sqlx::FromRow)]
pub(super) struct Candidate {
    pub id: i64,
    pub grab_id: i64,
    pub hash: String,
    pub grabbed_at: String,
    pub client_id: i64,
    pub series_id: i64,
    pub episodes_json: String,
    pub source_root: String,
    pub source: String,
    pub library: String,
    pub source_identity: String,
    pub library_identity: String,
}

pub(super) async fn identity(path: &Path) -> Option<FileIdentity> {
    let meta = tokio::fs::symlink_metadata(path).await.ok()?;
    (meta.is_file() && meta.len() > 0)
        .then(|| FileIdentity::from_metadata(&meta).ok())
        .flatten()
}

pub(super) struct Observation {
    pair: DownloadCopy,
    source_key: String,
    library_key: String,
    series_id: i64,
    episodes: Vec<i32>,
}

impl Observation {
    pub(super) async fn capture(
        source: &Path,
        library: &Path,
        series_id: i64,
        episodes: RangeInclusive<i32>,
        before: &FileIdentity,
        verify_separate_copies: bool,
    ) -> Option<Self> {
        let current = identity(source).await?;
        let installed = identity(library).await?;
        if &current != before
            || current.size != installed.size
            || episodes.is_empty()
            || source.to_str().is_none()
            || library.to_str().is_none()
        {
            return None;
        }
        let pair = DownloadCopy {
            source: source.into(),
            library: library.into(),
        };
        let source_key = current.cache_key();
        let library_key = installed.cache_key();
        if current.device.is_none() || current.inode.is_none() {
            return None;
        }
        if current != installed {
            // Distinct inodes need a content proof. A path and equal size alone
            // cannot establish which bytes Tdarr received from this import.
            if !verify_separate_copies {
                return None;
            }
            let proof = super::nzbget_cleanup_files::prepare_cleanup(
                source.parent()?,
                library.parent()?,
                std::slice::from_ref(&pair),
            )
            .await
            .ok()?;
            if !proof.matches_import(&[(&source_key, &library_key)]) || proof.recheck().is_err() {
                return None;
            }
        }
        Some(Self {
            pair,
            source_key,
            library_key,
            series_id,
            episodes: episodes.collect(),
        })
    }
}

pub(super) async fn record(
    db: &SqlitePool,
    grab: &GrabbedTorrent,
    root: &str,
    copies: &[Observation],
) -> Result<(), sqlx::Error> {
    let Some(client) = grab.download_client_id else {
        return Ok(());
    };
    let mut tx = db.begin().await?;
    for copy in copies {
        sqlx::query("INSERT OR IGNORE INTO retained_download_files
            (grab_id,hash,grabbed_at,client_id,series_id,episodes_json,source_root,source,library,source_identity,library_identity)
            SELECT id,hash,grabbed_at,download_client_id,?,?,?,?,?,?,? FROM grabbed_torrents
            WHERE id=? AND hash=? AND grabbed_at=? AND download_client_id=? AND state='pending'")
            .bind(copy.series_id).bind(serde_json::json!(copy.episodes).to_string()).bind(root)
            .bind(copy.pair.source.to_str()).bind(copy.pair.library.to_str()).bind(&copy.source_key)
            .bind(&copy.library_key).bind(grab.id).bind(&grab.hash).bind(&grab.grabbed_at).bind(client)
            .execute(&mut *tx).await?;
    }
    tx.commit().await
}

#[derive(Default)]
pub(crate) struct Overview {
    pub mode: &'static str,
    pub target_mode: &'static str,
    pub legacy: i64,
    pub rows: Vec<ReportRow>,
    pub error: String,
}
#[derive(sqlx::FromRow)]
pub(crate) struct ReportRow {
    pub name: String,
    pub status: String,
    pub reason: String,
}

pub(crate) async fn overview(db: &SqlitePool) -> Overview {
    let mode = Mode::current().label();
    let target_mode = Mode::target().limited_by(Mode::current()).label();
    let result = async {
        let legacy = sqlx::query_scalar("SELECT COUNT(*) FROM grabbed_torrents g WHERE state='imported'
            AND client_removed_at IS NULL AND json_array_length(CASE WHEN json_valid(imported_source_paths) THEN imported_source_paths END)>0
            AND NOT EXISTS(SELECT 1 FROM retained_download_files r WHERE r.grab_id=g.id AND r.grabbed_at=g.grabbed_at AND r.hash=g.hash)")
            .fetch_one(db).await?;
        let mut rows: Vec<ReportRow> = sqlx::query_as("SELECT source AS name,status,reason FROM retained_download_files
            WHERE status='interrupted' OR id IN (
                SELECT id FROM retained_download_files WHERE checked_at IS NOT NULL
                AND status NOT IN ('absent','interrupted') ORDER BY checked_at DESC,id DESC LIMIT 50)
            ORDER BY status='interrupted' DESC,checked_at DESC,id DESC")
            .fetch_all(db).await?;
        for row in &mut rows {
            row.name = Path::new(&row.name).file_name().unwrap_or_default().to_string_lossy().into_owned();
        }
        Ok::<_,sqlx::Error>(Overview { mode, target_mode, legacy, rows, error: String::new() })
    }.await;
    result.unwrap_or_else(|_| Overview {
        mode,
        target_mode,
        error: "Cleanup history is unavailable.".into(),
        ..Default::default()
    })
}

struct Outcome {
    status: &'static str,
    reason: String,
    delay: i64,
}

impl Outcome {
    fn new(status: &'static str, reason: impl Into<String>, delay: i64) -> Self {
        Self {
            status,
            reason: reason.into(),
            delay,
        }
    }
}

const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;

pub async fn tick(state: &AppState) -> Result<(), String> {
    let mode = Mode::current();
    if mode == Mode::Off {
        return Ok(());
    }
    let Some(cfg) = config::get_config(&state.db)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(());
    };
    if !cfg.post_processing_enabled {
        return Ok(());
    }
    let db_path = paths::env_nonblank("RYOKAN_TDARR_DB");
    check_next(
        state,
        &cfg,
        mode,
        Mode::target(),
        db_path.as_deref().map(Path::new),
    )
    .await
}

async fn check_next(
    state: &AppState,
    cfg: &config::Config,
    mode: Mode,
    target: Mode,
    db_path: Option<&Path>,
) -> Result<(), String> {
    if mode == Mode::Off {
        return Ok(());
    }
    let row: Option<Candidate> = sqlx::query_as("SELECT r.* FROM retained_download_files r
        JOIN grabbed_torrents g ON g.id=r.grab_id AND g.hash=r.hash AND g.grabbed_at=r.grabbed_at AND g.state='imported'
        WHERE r.status NOT IN ('removed','interrupted') AND (r.next_check <= unixepoch() OR (? AND r.status='eligible'))
        ORDER BY r.next_check,r.id LIMIT 1").bind(mode == Mode::Apply).fetch_optional(&state.db).await.map_err(|e| e.to_string())?;
    let Some(row) = row else { return Ok(()) };
    let outcome = check(state, cfg, &row, mode, target.limited_by(mode), db_path)
        .await
        .unwrap_or_else(|reason| Outcome::new("held", reason, DAY));
    sqlx::query("UPDATE retained_download_files SET status=?,reason=?,next_check=unixepoch()+?,checked_at=unixepoch()
        WHERE id=? AND status NOT IN ('removed','interrupted')")
        .bind(outcome.status).bind(outcome.reason).bind(outcome.delay).bind(row.id)
        .execute(&state.db).await.map_err(|e| e.to_string())?;
    Ok(())
}

async fn check(
    state: &AppState,
    cfg: &config::Config,
    row: &Candidate,
    mode: Mode,
    target: Mode,
    db_path: Option<&Path>,
) -> Result<Outcome, String> {
    let source = Path::new(&row.source);
    let library = Path::new(&row.library);
    match tokio::fs::symlink_metadata(source).await {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Outcome::new(
                "absent",
                "Original unavailable at its recorded path",
                7 * DAY,
            ));
        }
        Err(e) => return Err(format!("Cannot inspect the original: {e}")),
        Ok(_) => {}
    }
    // Native single-file torrents report the *file* as content path. They
    // cannot satisfy the directory-based ownership check and are never ours
    // to retire here. Keep the receipt for release removal and seed reviews.
    if receive_only::job_id(&row.hash).is_none() {
        let kind: Option<String> =
            sqlx::query_scalar("SELECT kind FROM download_clients WHERE id=?")
                .bind(row.client_id)
                .fetch_optional(&state.db)
                .await
                .map_err(|e| e.to_string())?;
        if kind
            .as_deref()
            .and_then(download_clients::protocol_for_kind)
            == Some("torrent")
        {
            return Ok(Outcome::new(
                "protected",
                "Managed by the torrent client. Tdarr cleanup keeps native torrent files.",
                7 * DAY,
            ));
        }
    }
    let db_path = db_path.ok_or("Set RYOKAN_TDARR_DB to the read-only Tdarr database")?;
    let media_root = Path::new(&cfg.media_root);
    let job_root = Path::new(&row.source_root);
    if cfg.media_root.trim().is_empty() || !media_root.is_absolute() || !job_root.is_absolute() {
        return Err("The import or library root is unavailable".into());
    }
    if !cfg.recycle_bin_path.trim().is_empty() {
        let recovery = tokio::fs::canonicalize(&cfg.recycle_bin_path)
            .await
            .map_err(|_| "Cannot check the recovery directory")?;
        if recovery.starts_with(job_root)
            || job_root.starts_with(&recovery)
            || library.starts_with(&recovery)
        {
            return Err("The download or library path overlaps the recovery directory".into());
        }
    }
    if identity(library)
        .await
        .is_some_and(|id| id.cache_key() == row.library_identity)
    {
        return Ok(Outcome::new(
            "waiting",
            "Library file still has its import identity",
            HOUR,
        ));
    }
    let (proof, installed) = snapshot_retained(
        job_root,
        media_root,
        DownloadCopy {
            source: source.into(),
            library: library.into(),
        },
        &row.source_identity,
    )?;
    {
        let mut conn = state.db.acquire().await.map_err(|e| e.to_string())?;
        guard::database(&mut conn, row).await?;
    }
    guard::native(state, row).await?;
    ensure_self_contained(job_root).await?;
    let selection =
        tdarr_attestation::verify(db_path, library, &row.library_identity, &installed).await?;
    let policy = guard::requirements(state, cfg, row).await?;
    let (omissions, changes) =
        if let Some(selected) = selection.as_ref().filter(|_| target != Mode::Off) {
            let report = preservation::verify_target(source, library, &policy, selected).await?;
            (report.omitted_tracks, report.changes)
        } else {
            (
                preservation::verify(source, library, &policy, selection.as_ref()).await?,
                Vec::new(),
            )
        };
    let mut evidence = "Verified library replacement".to_owned();
    if !changes.is_empty() {
        evidence.push_str(&format!(
            ". Target met with matching tracks and decoded timeline ({})",
            changes.join(", ")
        ));
    }
    if !omissions.is_empty() {
        evidence.push_str(&format!(
            ". Tdarr deliberately omitted {}",
            omissions.join(", ")
        ));
    }
    proof.recheck()?;
    // Base apply checks eligible rows immediately. A target-only preview
    // stays held on the normal daily cadence even when base cleanup is live.
    if !changes.is_empty() && target != Mode::Apply {
        return Ok(Outcome::new(
            "held",
            format!("Target preview only. {evidence}"),
            DAY,
        ));
    }
    if mode != Mode::Apply {
        return Ok(Outcome::new("eligible", evidence, DAY));
    }

    // Before the accepted input disappears, preserve independent media
    // evidence for any matching rejection. An unverifiable rejection stays
    // held and cannot prevent normal cleanup of the accepted input.
    let links = if failed_source_cleanup::enabled() {
        let root = paths::env_nonblank("RYOKAN_FAILED_NZBGET_ROOT");
        failed_source_cleanup::before_retirement(
            state,
            cfg,
            row,
            &policy,
            root.as_deref().map(Path::new),
        )
        .await
        .map_err(|e| e.to_string())?
    } else {
        Vec::new()
    };

    // Only the final ownership check and unlink share the import and source
    // action locks. Slow transcode and packet checks run outside these locks.
    let _importers = super::lock_importers().await;
    let _settings = crate::handlers::settings::CONFIG_WRITE_LOCK.lock().await;
    let _sources = crate::services::download_client::source_guard::SOURCE_ACTION_LOCK
        .write()
        .await;
    let current_cfg = config::get_config(&state.db)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("Settings unavailable")?;
    if !current_cfg.post_processing_enabled
        || cfg.media_root != current_cfg.media_root
        || cfg.recycle_bin_path != current_cfg.recycle_bin_path
    {
        return Err("Import or recovery settings changed during verification".into());
    }
    let checked_policy = guard::requirements(state, &current_cfg, row).await?;
    ensure_self_contained(job_root).await?;
    guard::native(state, row).await?;
    let latest_selection =
        tdarr_attestation::verify(db_path, library, &row.library_identity, &installed).await?;
    if policy != checked_policy || selection != latest_selection {
        return Err(
            "The release requirements or Tdarr stream selection changed during verification".into(),
        );
    }
    proof.recheck()?;
    // Persist intent before unlink so an interrupted operation cannot later be
    // mistaken for a normal disappearance or automatically applied twice.
    let mut tx = state
        .db
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|e| e.to_string())?;
    guard::database(&mut tx, row).await?;
    let stage = source
        .parent()
        .and_then(Path::parent)
        .ok_or("Missing parent for private staging")?
        .join(format!(
            ".ryokan-tdarr-{}-{:032x}",
            row.id,
            rand::random::<u128>()
        ))
        .join("original.mkv");
    let claimed = sqlx::query(
        "UPDATE retained_download_files SET status='interrupted',
        reason=?,checked_at=unixepoch()
        WHERE id=? AND status NOT IN ('removed','interrupted')",
    )
    .bind(format!(
        "Cleanup was interrupted. Check the original and the private staging path {}",
        stage.display()
    ))
    .bind(row.id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    if claimed.rows_affected() != 1 {
        return Err("Cleanup state changed".into());
    }
    tx.commit().await.map_err(|e| e.to_string())?;
    finish_removal(
        state,
        row,
        proof,
        &checked_policy,
        &installed,
        &evidence,
        &stage,
        links,
    )
    .await
}

/// A separate subtitle or audio file may belong to more than one release.
/// Keep the original until the external tracks can be verified as a set.
pub(super) async fn ensure_self_contained(root: &Path) -> Result<(), String> {
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || {
        for (index, entry) in walkdir::WalkDir::new(root)
            .max_open(8)
            .into_iter()
            .enumerate()
        {
            if index >= 4096 {
                return Err("The job has too many files to check for external tracks".into());
            }
            let entry = entry.map_err(|_| "Cannot inspect the complete download directory")?;
            if entry.file_type().is_symlink() {
                return Err("The download directory contains a symbolic link".into());
            }
            if entry.file_type().is_file()
                && entry
                    .path()
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| {
                        matches!(
                            ext.to_ascii_lowercase().as_str(),
                            "srt"
                                | "ass"
                                | "ssa"
                                | "vtt"
                                | "smi"
                                | "sub"
                                | "idx"
                                | "sup"
                                | "ttml"
                                | "dfxp"
                                | "mks"
                                | "mka"
                                | "m4a"
                                | "aac"
                                | "flac"
                                | "ac3"
                                | "eac3"
                                | "dts"
                                | "opus"
                                | "mp3"
                                | "wav"
                                | "ogg"
                        )
                    })
            {
                return Err(
                    "The download includes separate audio or subtitle files that need review"
                        .into(),
                );
            }
        }
        Ok(())
    })
    .await
    .map_err(|error| error.to_string())?
}

#[allow(clippy::too_many_arguments)]
async fn finish_removal(
    state: &AppState,
    row: &Candidate,
    proof: super::nzbget_cleanup_files::VerifiedBatch,
    checked_policy: &crate::services::media_requirements::Policy,
    installed: &FileIdentity,
    evidence: &str,
    stage: &Path,
    links: Vec<failed_source_cleanup::Link>,
) -> Result<Outcome, String> {
    let mut tx = state
        .db
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|e| e.to_string())?;
    let final_check = async {
        guard::database(&mut tx, row).await?;
        super::retained_policy::confirm(&state.db, row.series_id, checked_policy).await?;
        proof.recheck()
    }
    .await;
    if let Err(reason) = final_check {
        // No unlink was attempted. This is a safe hold and can be retried.
        sqlx::query("UPDATE retained_download_files SET status='held', reason=?, next_check=unixepoch()+? WHERE id=? AND status='interrupted'")
            .bind(&reason).bind(DAY).bind(row.id).execute(&mut *tx).await.map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        return Err(reason);
    }
    for link in links {
        link.record(&mut tx, row, &installed.cache_key())
            .await
            .map_err(|e| e.to_string())?;
    }
    // Never unlink the public name. A concurrent download can reuse that
    // name after the last check. On failure the durable staging record stays.
    let stage = stage.to_owned();
    tokio::task::spawn_blocking(move || proof.retire_isolated(&stage))
        .await
        .map_err(|e| format!("Source retirement interrupted: {e}"))??;
    let reason = format!("{evidence}. Removed the original download.");
    sqlx::query(
        "UPDATE retained_download_files SET status='removed',retired_library_identity=?,
        reason=?,checked_at=unixepoch() WHERE id=?",
    )
    .bind(installed.cache_key())
    .bind(&reason)
    .bind(row.id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(Outcome::new("removed", reason, 0))
}

#[cfg(test)]
mod tests;
