//! Retire a single rejected NZBGet video after verifying a replacement or a byte-identical independent copy.
use std::path::{Component, Path};

pub mod collection;
mod continuity;
mod cross_client;
mod duplicates;
pub mod extra;
mod intermediate;
mod live_tdarr;
mod sidecar;
mod transfer;
pub(super) use continuity::{Link, before_retirement};

use serde::Deserialize;
use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, SqlitePool};

use super::{
    nzbget_cleanup_files::{DownloadCopy, snapshot_retained},
    preservation, retained_cleanup, retained_policy, retained_source_guard,
};
use crate::{
    AppState,
    models::{config, download_clients, library_activity, series},
    services::{language_preferences, media, media_info, media_requirements::Policy, paths},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Off,
    Preview,
    Apply,
}

impl Mode {
    fn current() -> Self {
        Self::from_setting("RYOKAN_FAILED_NZBGET_CLEANUP")
    }

    fn from_setting(key: &str) -> Self {
        match paths::env_nonblank(key).as_deref() {
            Some("preview") => Self::Preview,
            Some("apply") => Self::Apply,
            _ => Self::Off,
        }
    }
}

pub(crate) fn applies() -> bool {
    Mode::current() == Mode::Apply
}

pub fn enabled() -> bool {
    Mode::current() != Mode::Off
}

/// Read-only view for Downloads. A check can outlive a re-grab of the same job.
pub(crate) fn recorded_source(
    key: &str,
    detail: &str,
    grab: i64,
    attempt: &str,
    client: i64,
    hash: &str,
) -> Option<(String, String, String, Vec<i32>)> {
    // A held multi-episode or nested file can be measured even though it
    // must never pass the cleanup worker's stricter parse() below.
    let r = Rejection::decode(key, detail).ok()?;
    if (
        r.grab_id,
        r.grabbed_at.as_str(),
        r.download_client_id,
        r.job_key.as_str(),
    ) != (grab, attempt, client, hash)
        || r.source_identity.is_empty()
        || !Path::new(&r.source_root).is_absolute()
        || !Path::new(&r.relative_path)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
        || r.relative_path.is_empty()
        || !crate::services::download_client::nzbget::owns_job_key(hash, client)
    {
        return None;
    }
    let source = Path::new(&r.source_root).join(r.relative_path);
    Some((
        r.source_root,
        source.to_str()?.to_owned(),
        r.source_identity,
        r.episodes,
    ))
}

pub(crate) async fn migrate(db: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS download_collection (
             id INTEGER PRIMARY KEY CHECK(id=1), report TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS failed_source_checks (
             rejection_id INTEGER PRIMARY KEY REFERENCES library_activity(id) ON DELETE CASCADE,
             status TEXT NOT NULL DEFAULT 'waiting', reason TEXT NOT NULL DEFAULT '',
             next_check INTEGER NOT NULL DEFAULT 0, stage TEXT NOT NULL DEFAULT '');
         CREATE INDEX IF NOT EXISTS failed_source_checks_due ON failed_source_checks(next_check,rejection_id);
         CREATE TABLE IF NOT EXISTS failed_source_preservations (
             rejection_id INTEGER NOT NULL REFERENCES failed_source_checks(rejection_id) ON DELETE CASCADE,
             retained_id INTEGER NOT NULL REFERENCES retained_download_files(id) ON DELETE CASCADE,
             rejection_key TEXT NOT NULL, original_identity TEXT NOT NULL,
             imported_identity TEXT NOT NULL, output_identity TEXT NOT NULL, library TEXT NOT NULL, pair_stamp TEXT NOT NULL,
             PRIMARY KEY (rejection_id, retained_id));
         INSERT OR IGNORE INTO failed_source_checks(rejection_id)
         SELECT id FROM library_activity WHERE action='Download file rejected';",
    )
    .execute(db).await?;
    extra::migrate(db).await?;
    duplicates::migrate(db).await?;
    transfer::migrate(db).await?;
    Ok(())
}

#[derive(Clone, PartialEq, Eq, Deserialize)]
struct Rejection {
    version: u8,
    release: String,
    grab_id: i64,
    grabbed_at: String,
    completed_seen_at: String,
    job_key: String,
    download_client_id: i64,
    owner_series_id: i64,
    series_id: i64,
    provider_id: i64,
    episodes: Vec<i32>,
    source_root: String,
    relative_path: String,
    source_identity: String,
    recovered_from: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
struct Replacement {
    release: String,
    grab_id: i64,
    library: String,
    library_identity: String,
    file: String,
    retained_id: Option<i64>,
    pair_stamp: Option<String>,
}

impl Rejection {
    fn decode(key: &str, detail: &str) -> Result<Self, String> {
        let r: Self = serde_json::from_str(detail).map_err(|_| "Unreadable rejection receipt")?;
        if key
            != format!(
                "download_file_rejected:{}",
                hex::encode(Sha256::digest(detail.as_bytes()))
            )
            || r.version != 1
        {
            return Err("Invalid rejection receipt".into());
        }
        Ok(r)
    }

    fn parse(key: &str, detail: &str) -> Result<Self, String> {
        let r = Self::decode(key, detail)?;
        if r.owner_series_id != r.series_id
            || r.episodes.len() != 1
            || r.episodes[0] <= 0
            || !Path::new(&r.source_root).is_absolute()
            || !matches!(
                Path::new(&r.relative_path)
                    .components()
                    .collect::<Vec<_>>()
                    .as_slice(),
                [Component::Normal(_)]
            )
            || !Path::new(&r.relative_path)
                .extension()
                .is_some_and(|s| s.eq_ignore_ascii_case("mkv"))
            || !crate::services::download_client::nzbget::owns_job_key(
                &r.job_key,
                r.download_client_id,
            )
        {
            return Err(
                "Cleanup requires a proven single episode and one Matroska file in its job folder"
                    .into(),
            );
        }
        Ok(r)
    }

    fn key(&self) -> String {
        format!(
            "failed_source_cleaned:{}:{}:{}",
            self.grab_id, self.grabbed_at, self.job_key
        )
    }

    fn owner(&self, replacement: &Replacement) -> retained_cleanup::Candidate {
        retained_cleanup::Candidate {
            library: replacement.library.clone(),
            library_identity: replacement.library_identity.clone(),
            ..self.source_owner()
        }
    }

    fn source_owner(&self) -> retained_cleanup::Candidate {
        retained_cleanup::Candidate {
            id: 0,
            grab_id: self.grab_id,
            hash: self.job_key.clone(),
            grabbed_at: self.grabbed_at.clone(),
            client_id: self.download_client_id,
            series_id: self.series_id,
            episodes_json: serde_json::json!(self.episodes).to_string(),
            source_root: self.source_root.clone(),
            source: Path::new(&self.source_root)
                .join(&self.relative_path)
                .display()
                .to_string(),
            library: String::new(),
            source_identity: self.source_identity.clone(),
            library_identity: String::new(),
        }
    }
}

/// Read on the same connection as the final write reservation. Never infer the
/// files in a failed job from the episodes it originally requested.
async fn replacement(
    db: &mut SqliteConnection,
    rejection_id: i64,
    r: &Rejection,
) -> Result<Replacement, String> {
    replacement_for(db, rejection_id, r, None).await
}

// A duplicate retirement checks the NZBGet keeper again after reserving
// it. Only that exact retirement may see through its own reservation.
async fn replacement_for(
    db: &mut SqliteConnection,
    rejection_id: i64,
    r: &Rejection,
    retirement: Option<(i64, &str)>,
) -> Result<Replacement, String> {
    if let Some(failure) = r.recovered_from {
        collection::revalidate(db, r, failure).await?;
    }
    let source = Path::new(&r.source_root).join(&r.relative_path);
    let source = source.to_str().ok_or("Invalid source path")?;
    let query = format!("{matches}
        SELECT m.grab_id,m.torrent_name AS release,coalesce(m.installed_path,rf.library) AS library,
               coalesce(p.output_identity,m.installed_identity,rf.library_identity) AS library_identity,m.file,
               rf.id AS retained_id, p.pair_stamp
        FROM eligible f JOIN matches m ON m.failed_id=f.id
        JOIN grabbed_torrents g ON g.id=f.id JOIN download_clients d ON d.id=g.download_client_id
        JOIN series s ON s.id=g.series_id AND s.anilist_id=?8
        JOIN library_activity a ON a.id=?2 AND a.series_id=s.id AND a.provider_id=s.anilist_id
            AND a.grab_id=g.id AND a.action='Download file rejected'
        LEFT JOIN retained_download_files rf ON rf.grab_id=m.grab_id AND rf.hash=m.hash
            AND rf.grabbed_at=m.grabbed_at AND rf.series_id=s.id AND rf.source_root=m.root
            AND rf.episodes_json=?9
        LEFT JOIN failed_source_preservations p ON p.rejection_id=a.id AND p.rejection_key=a.operation_key
            AND p.retained_id=rf.id AND rf.status='removed' AND rf.retired_library_identity=p.output_identity
            AND rf.source_identity=p.original_identity AND rf.library_identity=p.imported_identity AND rf.library=p.library
        WHERE f.id=?1 AND f.series_id=?3 AND f.hash=?4 AND g.grabbed_at=?5 AND g.completed_seen_at=?6
            AND g.download_client_id=?7 AND d.enabled=1 AND d.remove_completed=1
            AND {since} <= unixepoch(g.grabbed_at) AND g.failure_reason='requirements_rejected'
            AND g.replaced_by_grab_id IS NULL AND g.imported_at IS NULL AND g.is_batch=0
            AND NOT EXISTS(SELECT 1 FROM failed_source_duplicates du WHERE du.survivor_id=?2 AND du.status='interrupted')
            AND coalesce(g.verification,'')!='misgrab' AND g.nzbget_cleanup_receipt IS NULL
            AND coalesce(g.imported_source_paths,'[]')='[]'
            AND coalesce(g.imported_episode_coverage,json_object())=json_object()
            AND (rf.id IS NULL OR rf.status!='interrupted')
            AND ((m.installed_path IS NULL AND m.installed_identity IS NULL)
                 OR (m.installed_path LIKE '/%' AND m.installed_identity!=''
                     AND (rf.library IS NULL OR (rf.library=m.installed_path AND rf.library_identity=m.installed_identity))))
            AND json(f.slots)=?9 AND f.root=?10 AND f.torrent_name=?11 AND m.provider_id=s.anilist_id
            AND NOT EXISTS(SELECT 1 FROM grabbed_torrents o WHERE o.id!=g.id
                AND (o.hash=g.hash COLLATE NOCASE OR EXISTS(SELECT 1 FROM json_each(o.imported_source_paths) WHERE value=?12)
                 OR (coalesce(o.client_content_path,'')!='' AND
                 (o.client_content_path=f.root OR instr(?12,rtrim(o.client_content_path,'/')||'/')=1
                  OR instr(o.client_content_path,rtrim(f.root,'/')||'/')=1))))
            AND NOT EXISTS(SELECT 1 FROM retained_download_files o WHERE o.source=?12 OR o.library=?12 OR o.source_identity=?13 OR o.library_identity=?13)
            AND NOT EXISTS(SELECT 1 FROM episode_edition_reviews v WHERE v.decision IS NULL AND
                (v.source_path IN (?12,coalesce(m.installed_path,rf.library)) OR v.current_path IN (?12,coalesce(m.installed_path,rf.library)) OR v.source_identity=?13 OR v.current_identity=?13))
            AND NOT EXISTS(SELECT 1 FROM torrent_seed_reviews WHERE hash=f.hash COLLATE NOCASE AND blocked_at IS NOT NULL AND unblocked_at IS NULL)
            AND NOT EXISTS(SELECT 1 FROM library_activity other WHERE other.action='Download file rejected'
                AND other.grab_id=g.id AND other.id!=a.id AND
                    (CASE WHEN json_valid(other.detail) THEN other.detail->>'$.grabbed_at'=g.grabbed_at ELSE 1 END))
            AND NOT EXISTS(SELECT 1 FROM download_residue WHERE keeper=g.id AND status='interrupted'
                AND (?15 IS NULL OR kind!=?17 OR grab!=?15 OR attempt!=?16))
            AND NOT EXISTS(SELECT 1 FROM library_activity b WHERE b.operation_key=?14)
            LIMIT 2",
        matches = include_str!("failed_source_matches.sql"),
        since = download_clients::CLEANUP_ROUTE_SINCE,
    );
    let rows = sqlx::query_as::<_, Replacement>(sqlx::AssertSqlSafe(query))
        .bind(r.grab_id)
        .bind(rejection_id)
        .bind(r.series_id)
        .bind(&r.job_key)
        .bind(&r.grabbed_at)
        .bind(&r.completed_seen_at)
        .bind(r.download_client_id)
        .bind(r.provider_id)
        .bind(serde_json::json!(r.episodes).to_string())
        .bind(&r.source_root)
        .bind(&r.release)
        .bind(source)
        .bind(&r.source_identity)
        .bind(r.key())
        .bind(retirement.map(|(grab, _)| grab))
        .bind(retirement.map(|(_, attempt)| attempt))
        .bind(extra::DUPLICATE_KIND)
        .fetch_all(&mut *db)
        .await
        .map_err(|e| e.to_string())?;
    let mut rows = rows.into_iter();
    let result = rows
        .next()
        .ok_or("No unique current replacement receipt, or another operation owns this download")?;
    if rows.next().is_some()
        || !Path::new(&result.library).is_absolute()
        || result.library_identity.is_empty()
        || Path::new(&result.library)
            .file_name()
            .and_then(|v| v.to_str())
            != Some(result.file.as_str())
    {
        return Err("Replacement file ownership is incomplete or ambiguous".into());
    }
    crate::models::removal_sources::guard_source(
        db,
        &r.job_key,
        Path::new(&r.source_root),
        Path::new(source),
        &r.source_identity,
        None,
    )
    .await?;
    Ok(result)
}

async fn exact_folder(
    r: &Rejection,
    cfg: &config::Config,
    download_root: &Path,
) -> Result<Option<sidecar::Stamp>, String> {
    let root = Path::new(&r.source_root);
    if root.parent() != Some(download_root)
        || tokio::fs::canonicalize(root).await.ok().as_deref() != Some(root)
    {
        return Err("Source is outside the configured NZBGet job directory".into());
    }
    for area in [
        Some(Path::new(&cfg.media_root).to_owned()),
        (!cfg.recycle_bin_path.is_empty()).then(|| Path::new(&cfg.recycle_bin_path).to_owned()),
        Some(paths::db_dir().join("source-quarantine")),
    ]
    .into_iter()
    .flatten()
    {
        if area.as_os_str().is_empty() || root.starts_with(&area) || area.starts_with(root) {
            return Err("Source overlaps the library or recovery directory".into());
        }
        match tokio::fs::canonicalize(&area).await {
            Ok(actual) if root.starts_with(&actual) || actual.starts_with(root) => {
                return Err("Source overlaps a protected directory".into());
            }
            Ok(_) => {}
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    && area == paths::db_dir().join("source-quarantine") => {}
            Err(_) => return Err("Cannot verify a protected directory".into()),
        }
    }
    collection::check_location(r, cfg, download_root).await
}

async fn checked_policy(
    state: &AppState,
    cfg: &config::Config,
    r: &Rejection,
    file: &Replacement,
) -> Result<Policy, String> {
    let s = series::get_by_id(&state.db, r.series_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("Release removed")?;
    if s.anilist_id != r.provider_id {
        return Err("Release identity changed".into());
    }
    let episode = r.episodes[0];
    let files = media::scan_series_folder_checked(&cfg.media_root, &s).await?;
    let mut matches = files.iter().filter(|f| f.holds(episode));
    let found = matches.next().ok_or("Current episode is missing")?;
    if matches.next().is_some()
        || !found.episodes().eq([episode])
        || Path::new(&cfg.media_root)
            .join(&s.folder_name)
            .join(&found.filename)
            != Path::new(&file.library)
    {
        return Err("Current library scan cannot identify one independent episode file".into());
    }
    let policy =
        Policy::from_config(&language_preferences::effective_config(&state.db, cfg, s.id).await?);
    if !policy.enabled {
        return Err("Configured file checks are disabled".into());
    }
    let mut info = media_info::inspect(&state.db, Path::new(&file.library))
        .await
        .map_err(|e| e.to_string())?;
    // The automatic path requires self-contained media. An external subtitle
    // can disappear while leaving the video identity unchanged.
    info.subtitles.retain(|t| !t.external);
    if info.identity.cache_key() != file.library_identity {
        return Err("The installed file changed since its verified import".into());
    }
    policy.validate_minimum(&info)?;
    let source = Path::new(&r.source_root).join(&r.relative_path);
    let rejected = media_info::inspect(&state.db, &source)
        .await
        .map_err(|e| e.to_string())?;
    if rejected.identity.cache_key() != r.source_identity
        || !policy.minimum_failure_is_content_rejection(&rejected)
    {
        return Err(
            "The original no longer has a confirmed minimum failure under current settings".into(),
        );
    }
    Ok(policy)
}

/// A committed placement may arrive just after the failed check went to
/// sleep. Only wake exact episode receipts, never every episode in a pack.
pub(super) async fn wake_replacements(db: &SqlitePool, grab: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE failed_source_checks SET next_check=unixepoch()
         WHERE status IN ('waiting','held') AND rejection_id IN (
            SELECT a.id FROM library_activity i
            JOIN grabbed_torrents g ON g.id=i.grab_id AND g.state='imported'
            JOIN json_each(CASE WHEN json_valid(i.detail) THEN i.detail END,'$.episodes') e
            JOIN library_activity a ON a.series_id=i.series_id AND a.provider_id=i.provider_id
                AND a.action='Download file rejected' AND a.grab_id!=i.grab_id
            JOIN grabbed_torrents f ON f.id=a.grab_id AND f.state='failed'
                AND f.failure_reason='requirements_rejected'
            WHERE i.grab_id=? AND i.action IN ('Imported','Upgraded') AND e.type='integer'
              AND i.operation_key='import:'||g.id||':'||g.grabbed_at||':'||i.series_id||':'||
                   json_extract(CASE WHEN json_valid(i.detail) THEN i.detail END,'$.file')
              AND CASE WHEN json_valid(a.detail) THEN
                a.detail->>'$.grabbed_at'=f.grabbed_at AND a.detail->>'$.job_key'=f.hash
                AND a.detail->'$.episodes'=json_array(e.value) END
         )",
    )
    .bind(grab)
    .execute(db)
    .await?;
    Ok(())
}

enum Check {
    Removed,
    Eligible,
    CutPreview,
}

pub async fn tick(state: &AppState) -> Result<(), String> {
    let mode = Mode::current();
    if mode == Mode::Off {
        return Ok(());
    }
    let allowed_root = paths::env_nonblank("RYOKAN_FAILED_NZBGET_ROOT");
    let cut = Mode::from_setting("RYOKAN_FAILED_NZBGET_CUT_CLEANUP");
    let root = allowed_root.as_deref().map(Path::new);
    check_next(state, mode, cut, root).await?;
    let duplicates = Mode::from_setting("RYOKAN_FAILED_NZBGET_DUPLICATE_CLEANUP");
    if duplicates != Mode::Off
        && let Some(root) = root
        && !crate::services::shutdown::stopping()
    {
        duplicates::tick(
            state,
            mode == Mode::Apply && duplicates == Mode::Apply,
            root,
        )
        .await?;
    }
    Ok(())
}

async fn check_next(
    state: &AppState,
    mode: Mode,
    cut: Mode,
    allowed_root: Option<&Path>,
) -> Result<(), String> {
    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("Settings unavailable")?;
    if !cfg.post_processing_enabled {
        return Ok(());
    }
    // Select from the durable queue, not the 25-row report. A held source
    // yields its slot so subsequent entries can progress.
    let row: Option<(i64, String, String, i64)> = sqlx::query_as(
        "SELECT a.id,a.operation_key,a.detail,c.next_check FROM failed_source_checks c
         JOIN library_activity a ON a.id=c.rejection_id AND a.action='Download file rejected'
         JOIN grabbed_torrents g ON g.id=a.grab_id AND g.state='failed'
             AND g.failure_reason='requirements_rejected' AND g.grabbed_at=(CASE WHEN json_valid(a.detail) THEN a.detail END)->>'$.grabbed_at'
             AND g.hash=(CASE WHEN json_valid(a.detail) THEN a.detail END)->>'$.job_key'
         WHERE c.status NOT IN ('interrupted','removed')
             AND (c.next_check<=unixepoch() OR (? AND c.status='eligible') OR (? AND c.status='cut_preview'))
             AND NOT EXISTS(SELECT 1 FROM library_activity done WHERE done.operation_key=
                   'failed_source_cleaned:'||g.id||':'||g.grabbed_at||':'||g.hash)
         ORDER BY c.next_check,c.rejection_id LIMIT 1",
    )
    .bind(mode == Mode::Apply)
    .bind(mode == Mode::Apply && cut == Mode::Apply)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| e.to_string())?;
    let Some((id, key, detail, scheduled)) = row else {
        return Ok(());
    };
    let result = match Rejection::parse(&key, &detail) {
        Ok(r) => {
            let tdarr = paths::env_nonblank("RYOKAN_TDARR_DB");
            check(
                state,
                &cfg,
                (mode, cut),
                id,
                &r,
                allowed_root,
                tdarr.as_deref().map(Path::new),
            )
            .await
        }
        Err(e) => Err(e),
    };
    if crate::services::shutdown::stopping() {
        return Ok(());
    }
    let (status, reason) = match result {
        Ok(Check::Removed) => return Ok(()),
        Ok(Check::CutPreview) => (
            "cut_preview",
            "Same cut and target verified. Different-encode cleanup is in preview".into(),
        ),
        Ok(Check::Eligible) => (
            "eligible",
            "Current library file and exclusive source verified".into(),
        ),
        Err(reason) => ("held", reason),
    };
    // A replacement may have just woken the check during verification.
    // Do not overwrite that request or an interrupted staging receipt.
    sqlx::query(
        "UPDATE failed_source_checks SET status=?,reason=?,next_check=unixepoch()+86400
         WHERE rejection_id=? AND next_check=? AND status NOT IN ('removed','interrupted')",
    )
    .bind(status)
    .bind(reason)
    .bind(id)
    .bind(scheduled)
    .execute(&state.db)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn download_root<'a>(
    rejection: &Rejection,
    allowed_root: Option<&'a Path>,
    download_path: &'a str,
) -> Result<&'a Path, String> {
    // When NZBGet chooses the destination by category there is no configured
    // local download path. Require a separately authorized local root then.
    if rejection.recovered_from.is_some() && allowed_root.is_none() {
        return Err("Recovered jobs require an explicitly configured cleanup root".into());
    }
    let route_root = (!download_path.is_empty()).then(|| Path::new(download_path));
    let root = allowed_root
        .or(route_root)
        .ok_or("Set RYOKAN_FAILED_NZBGET_ROOT to the category's completed-download directory")?;
    if !root.is_absolute()
        || root.parent().is_none()
        || route_root.is_some_and(|path| !root.starts_with(path))
    {
        return Err(
            "The allowed cleanup root must be a dedicated absolute download directory".into(),
        );
    }
    Ok(root)
}

fn check_episode_number(r: &Rejection) -> Result<(), String> {
    let ordinary =
        media::parse_episode_span(&r.relative_path.to_ascii_lowercase()).is_some_and(|span| {
            !span.special && span.first == r.episodes[0] && span.last == span.first
        });
    if !ordinary {
        return Err("The rejected filename does not confirm one matching episode".into());
    }
    Ok(())
}

// A policy-only comparison of different encodes cannot resolve a cut label.
fn check_episode(r: &Rejection, release: &str, file: &str) -> Result<(), String> {
    check_episode_number(r)?;
    check_cut_labels([&r.release, &r.relative_path, release, file])
}

fn check_cut_labels(names: [&str; 4]) -> Result<(), String> {
    for name in names {
        let compact: String = name
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_lowercase())
            .collect();
        if [
            "uncut",
            "censored",
            "directorscut",
            "alternatecut",
            "extended",
            "specialedition",
            "recap",
        ]
        .iter()
        .any(|label| compact.contains(label))
        {
            return Err("A release names a possible alternate cut".into());
        }
    }
    Ok(())
}

async fn check(
    state: &AppState,
    cfg: &config::Config,
    (mode, cut): (Mode, Mode),
    id: i64,
    r: &Rejection,
    allowed_root: Option<&Path>,
    tdarr_db: Option<&Path>,
) -> Result<Check, String> {
    let replacement_result = {
        let mut conn = state.db.acquire().await.map_err(|e| e.to_string())?;
        let found = replacement(&mut conn, id, r).await;
        // A waiting source can acquire a pre-move fingerprint only when
        // its own immutable receipt and independent ownership still hold.
        if let Err(reason) = &found
            && (allowed_root.is_none() || duplicates::owner(&mut conn, id, r).await.is_err())
        {
            return Err(reason.clone());
        }
        found
    };
    let route = download_clients::get_by_id(&state.db, r.download_client_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("Download client unavailable")?;
    let root = download_root(r, allowed_root, &route.download_path)?;
    let note = exact_folder(r, cfg, root).await?;
    retained_source_guard::native(state, &r.source_owner()).await?;
    let replaced = match replacement_result {
        Ok(replacement) => replacement,
        Err(reason) => {
            transfer::capture_source(&state.db, id, r).await?;
            return Err(reason);
        }
    };
    let owner = r.owner(&replaced);
    let source = Path::new(&owner.source);
    let library = Path::new(&replaced.library);
    let media_root = Path::new(&cfg.media_root);
    // A changed output may be a completed transcode of a protected torrent.
    // Never use the new inode to rewrite an import or mint a transfer proof.
    let live = if cut != Mode::Off
        && let Some(db) = tdarr_db
        && retained_cleanup::identity(library)
            .await
            .is_some_and(|i| i.cache_key() != replaced.library_identity)
    {
        live_tdarr::Proof::load(&state.db, r, &replaced, media_root, db).await?
    } else {
        None
    };
    let (proof, source_key, library_key, bound) = if let Some(live) = &live {
        transfer::capture_source(&state.db, id, r).await?;
        let (pair, output) = snapshot_retained(
            Path::new(&r.source_root),
            media_root,
            DownloadCopy {
                source: source.into(),
                library: library.into(),
            },
            &r.source_identity,
        )?;
        if &output != live.output() {
            return Err("The verified Tdarr output changed".into());
        }
        (pair, r.source_identity.clone(), output.cache_key(), None)
    } else {
        let (pair, source_key, library_key, bound) =
            transfer::verify(&state.db, id, r, &replaced, media_root).await?;
        (pair, source_key, library_key, Some(bound))
    };
    let moved = bound
        .as_ref()
        .filter(|_| source_key != r.source_identity || library_key != replaced.library_identity);
    if let Some(transfer) = moved {
        let mut conn = state.db.acquire().await.map_err(|e| e.to_string())?;
        transfer::claims(&mut conn, r, &source_key, &library_key, transfer).await?;
    }
    let live_source = Rejection {
        source_identity: source_key.clone(),
        ..r.clone()
    };
    let live_file = Replacement {
        library_identity: library_key.clone(),
        ..replaced.clone()
    };
    let policy = checked_policy(state, cfg, &live_source, &live_file).await?;
    // Never use a failed strict comparison as permission to drop tracks.
    // Tdarr receipts remain transitive only for exact video preservation.
    let verify = async {
        let frames = if let Some(stamp) = &replaced.pair_stamp {
            if !bound
                .as_ref()
                .is_some_and(transfer::Bound::moved_preservation)
                && proof.continuity_stamp().as_ref() != Some(stamp)
            {
                return Err("The rejected file or Tdarr output changed after verification".into());
            }
            preservation::verify(source, library, &policy, None).await?;
            None
        } else if cut != Mode::Off && preservation::cut::different_video(source, library).await? {
            check_episode(r, &replaced.release, &replaced.file)?;
            retained_source_guard::verify_source_title(&state.db, &owner, true).await?;
            Some(preservation::cut::verify(source, library, &policy).await?)
        } else if live.is_some() {
            return Err("The Tdarr output requires an independent different-encode check".into());
        } else {
            preservation::verify_independent(source, library, &policy).await?;
            None
        };
        Ok::<_, String>(frames)
    };
    // Only the read-only, long-running work can be cancelled. Leave it
    // due on restart and never interrupt a durable retirement claim.
    let cut_proof = tokio::select! {
        _ = crate::services::shutdown::requested() => return Err("Comparison interrupted by shutdown".into()),
        result = verify => result?,
    };
    proof.recheck()?;
    if let Some(live) = &live
        && (mode != Mode::Apply || cut == Mode::Preview)
    {
        live.attest(&replaced).await?;
        let mut conn = state.db.acquire().await.map_err(|e| e.to_string())?;
        live.confirm(&mut conn, id, r, &replaced).await?;
    }
    if exact_folder(r, cfg, root).await? != note {
        return Err("The job contents changed during verification".into());
    }
    if cut_proof.is_some() && cut == Mode::Preview {
        return Ok(Check::CutPreview);
    }
    if mode != Mode::Apply {
        return Ok(Check::Eligible);
    }

    let _importers = super::lock_importers().await;
    let _settings = crate::handlers::settings::CONFIG_WRITE_LOCK.lock().await;
    let _sources = crate::services::download_client::source_guard::SOURCE_ACTION_LOCK
        .write()
        .await;
    let current = config::get_config(&state.db)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("Settings unavailable")?;
    if !current.post_processing_enabled
        || current.media_root != cfg.media_root
        || current.recycle_bin_path != cfg.recycle_bin_path
        || download_clients::get_by_id(&state.db, r.download_client_id)
            .await
            .map_err(|e| e.to_string())?
            .as_ref()
            != Some(&route)
    {
        return Err("Settings or client ownership changed during verification".into());
    }
    if policy != checked_policy(state, &current, &live_source, &live_file).await? {
        return Err("Effective requirements changed during verification".into());
    }
    retained_source_guard::native(state, &owner).await?;
    if cut_proof.is_some() {
        retained_source_guard::verify_source_title(&state.db, &owner, true).await?;
    }
    if let Some(live) = &live {
        live.attest(&replaced).await?;
    }

    let mut tx = state
        .db
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|e| e.to_string())?;
    if replacement(&mut tx, id, r).await? != replaced {
        return Err("Replacement receipt changed".into());
    }
    if let Some(transfer) = moved {
        transfer::claims(&mut tx, r, &source_key, &library_key, transfer).await?;
    }
    if let Some(live) = &live {
        live.confirm(&mut tx, id, r, &replaced).await?;
    }
    if exact_folder(r, &current, root).await? != note {
        return Err("The job contents changed during verification".into());
    }
    proof.recheck()?;
    let stage = root
        .join(format!(
            ".ryokan-failed-review-{id}-{:032x}",
            rand::random::<u128>()
        ))
        .join("original.mkv");
    let claim=sqlx::query("UPDATE failed_source_checks SET status='interrupted',stage=?,
        reason='Cleanup started; completion needs confirmation' WHERE rejection_id=? AND status NOT IN ('removed','interrupted')")
        .bind(stage.to_str()).bind(id).execute(&mut *tx).await.map_err(|e|e.to_string())?;
    if claim.rows_affected() != 1 {
        return Err("Another cleanup owns this source".into());
    }
    tx.commit().await.map_err(|e| e.to_string())?;

    // Record intent durably first. A crash following unlink must leave a
    // visible interrupted record, even if a different file appears at this path.
    let mut tx = state
        .db
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|e| e.to_string())?;
    if replacement(&mut tx, id, r).await? != replaced {
        return Err("Replacement receipt changed".into());
    }
    if let Some(transfer) = moved {
        transfer::claims(&mut tx, r, &source_key, &library_key, transfer).await?;
    }
    if let Some(live) = &live {
        live.confirm(&mut tx, id, r, &replaced).await?;
    }
    retained_policy::confirm(&state.db, r.series_id, &policy).await?;
    if exact_folder(r, &current, root).await? != note {
        return Err("The job contents changed during verification".into());
    }
    proof.retire_isolated(&stage)?;
    let mut event = library_activity::Event::new(
        r.key(),
        "Failed download source cleaned",
        Some(r.series_id),
        &r.release,
        if cut_proof.is_some() {
            "The library encode met the current target. All episode pictures and timing matched after checking clock offsets and any empty padding. Optional tracks may differ."
        } else {
            "An independent import passed the active requirements and retained the rejected video's tracks and cut."
        },
    );
    event.provider_id = Some(r.provider_id);
    event.grab_id = Some(r.grab_id);
    event.detail=serde_json::json!({"version":1,"source_root":r.source_root,"source":owner.source,
        "preserved_nfo":note.is_some(),"pre_move_identity_verified":moved.is_some(),
        "protected_tdarr_input":live.as_ref().map(live_tdarr::Proof::retained_id),
        "current_source_identity":source_key,"current_library_identity":library_key,
        "source_identity":r.source_identity,"replacement":replaced.library,"replacement_identity":replaced.library_identity,
        "compared_cut_frames":cut_proof.as_ref().map(|proof| proof.frames),"cut_timing":cut_proof,"replacement_grab":replaced.grab_id,"episodes":r.episodes,"verified_through_tdarr":live.is_some() || replaced.pair_stamp.is_some()}).to_string();
    if !library_activity::insert_event(&mut *tx, event)
        .await
        .map_err(|e| e.to_string())?
    {
        return Err("Cleanup completion is already recorded".into());
    }
    sqlx::query("UPDATE failed_source_checks SET status='removed',reason='Verified rejected download removed' WHERE rejection_id=? AND status='interrupted'")
        .bind(id).execute(&mut *tx).await.map_err(|e|e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(Check::Removed)
}

#[cfg(test)]
mod tests;
