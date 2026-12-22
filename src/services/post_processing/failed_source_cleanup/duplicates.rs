//! Collapse only independent, byte-for-byte identical rejected downloads.
//! No qualifying library import is implied. The older failure stays intact
//! until the regular, independent replacement checks can retire it.
use super::super::nzbget_cleanup_files::{DownloadCopy, snapshot_retained};
use super::{
    AppState, Path, Rejection, SqliteConnection, SqlitePool, check_episode_number, collection,
    config, download_clients, download_root, exact_folder, library_activity, retained_source_guard,
    transfer,
};
use crate::services::media_info::FileIdentity;

pub(super) async fn migrate(db: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS failed_source_duplicates (
             rejection_id INTEGER NOT NULL REFERENCES failed_source_checks(rejection_id) ON DELETE CASCADE,
             survivor_id INTEGER NOT NULL REFERENCES failed_source_checks(rejection_id) ON DELETE CASCADE,
             status TEXT NOT NULL, reason TEXT NOT NULL, next_check INTEGER NOT NULL,
             PRIMARY KEY (rejection_id,survivor_id), CHECK(rejection_id>survivor_id));
         CREATE INDEX IF NOT EXISTS failed_source_survivors ON failed_source_duplicates(survivor_id,status);",
    ).execute(db).await?;
    Ok(())
}

pub(super) async fn tick(state: &AppState, apply: bool, allowed_root: &Path) -> Result<(), String> {
    run(state, apply, allowed_root, transfer::enabled(allowed_root)).await
}

async fn run(
    state: &AppState,
    apply: bool,
    allowed_root: &Path,
    allow_move: bool,
) -> Result<(), String> {
    if crate::services::shutdown::stopping() {
        return Ok(());
    }
    // One comparison per tick. Pace pairs separately so a differing file
    // cannot starve the next possible match, or the normal replacement queue.
    let pair: Option<(i64, i64)> = sqlx::query_as(include_str!("duplicates/pairs.sql"))
        .bind(apply)
        .fetch_optional(&state.db)
        .await
        .map_err(error)?;
    let Some((id, keep_id)) = pair else {
        return Ok(());
    };
    let (status, reason) = match check(state, apply, allowed_root, id, keep_id, allow_move).await {
        Ok(Comparison::Removed) => return Ok(()),
        Ok(Comparison::Different) => (
            "different",
            "The files have the same size but different contents. Both copies were kept.".into(),
        ),
        Ok(Comparison::Preview) => (
            "preview",
            "Byte-identical download confirmed. Duplicate cleanup is in preview".into(),
        ),
        Err(reason) => ("held", reason),
    };
    if crate::services::shutdown::stopping() {
        return Ok(());
    }
    // A hold after a durable claim must leave both jobs protected.
    sqlx::query(OUTCOME)
        .bind(id)
        .bind(keep_id)
        .bind(status)
        .bind(reason)
        .execute(&state.db)
        .await
        .map_err(error)?;
    Ok(())
}

const OUTCOME: &str =
    "INSERT INTO failed_source_duplicates(rejection_id,survivor_id,status,reason,next_check)
     VALUES(?,?,?,?,unixepoch()+86400)
     ON CONFLICT(rejection_id,survivor_id) DO UPDATE SET
         status=excluded.status, reason=excluded.reason, next_check=excluded.next_check
     WHERE failed_source_duplicates.status IN ('held','preview')";

fn error(e: sqlx::Error) -> String {
    e.to_string()
}

/// Check a single receipt independently of any library replacement. A
/// pre-move capture must not adopt a recycled native key, a stale attempt
/// or a download reserved for another operation.
pub(super) async fn owner(db: &mut SqliteConnection, id: i64, r: &Rejection) -> Result<(), String> {
    if let Some(failure) = r.recovered_from {
        collection::revalidate(db, r, failure).await?;
    }
    let job = Job::load(db, id).await?;
    let reserved: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM failed_source_duplicates
         WHERE survivor_id=? AND status='interrupted')",
    )
    .bind(id)
    .fetch_one(&mut *db)
    .await
    .map_err(error)?;
    if &job.receipt != r || reserved {
        return Err("The rejection receipt changed or another cleanup needs this copy".into());
    }
    job.owner(db, None, None).await
}

struct Job {
    id: i64,
    key: String,
    detail: String,
    receipt: Rejection,
}

impl Job {
    async fn load(db: &mut SqliteConnection, id: i64) -> Result<Self, String> {
        let (key, detail): (String, String) =
            sqlx::query_as("SELECT operation_key,detail FROM library_activity WHERE id=?")
                .bind(id)
                .fetch_one(db)
                .await
                .map_err(error)?;
        let receipt = Rejection::parse(&key, &detail)?;
        Ok(Self {
            id,
            key,
            detail,
            receipt,
        })
    }

    async fn owner(
        &self,
        db: &mut SqliteConnection,
        stage: Option<&str>,
        moved_key: Option<&str>,
    ) -> Result<(), String> {
        let r = &self.receipt;
        let source = Path::new(&r.source_root).join(&r.relative_path);
        let query = format!(
            concat!("{} ", include_str!("duplicates/owner.sql")),
            include_str!("../failed_source_matches.sql"),
            since = download_clients::CLEANUP_ROUTE_SINCE
        );
        let ok: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(query))
            .bind(r.grab_id)
            .bind(self.id)
            .bind(r.series_id)
            .bind(&r.job_key)
            .bind(&r.grabbed_at)
            .bind(&r.completed_seen_at)
            .bind(r.download_client_id)
            .bind(r.provider_id)
            .bind(serde_json::json!(r.episodes).to_string())
            .bind(&r.source_root)
            .bind(&r.release)
            .bind(source.to_str())
            .bind(&r.source_identity)
            .bind(r.key())
            .bind(&self.key)
            .bind(&self.detail)
            .bind(stage)
            .bind(moved_key)
            .bind(crate::models::grabbed_torrents::REQUIREMENTS_FAILURE)
            .fetch_one(&mut *db)
            .await
            .map_err(error)?;
        if !ok {
            return Err(
                "Download ownership, client route or review state cannot be confirmed".into(),
            );
        }
        for key in [Some(r.source_identity.as_str()), moved_key]
            .into_iter()
            .flatten()
        {
            crate::models::removal_sources::guard_source(
                db,
                &r.job_key,
                Path::new(&r.source_root),
                &source,
                key,
                None,
            )
            .await?;
        }
        Ok(())
    }
}

// This validates a pair for deduplication only. A matching live digest says
// nothing about either pre-move file, and can never authorize the removal of
// the last copy. Both independent jobs must have crossed the same volumes.
fn paired_move(
    original: &str,
    source: &FileIdentity,
    retained: &str,
    keeper: &FileIdentity,
) -> Result<bool, String> {
    if source.cache_key() == original && keeper.cache_key() == retained {
        return Ok(false);
    }
    // moved() checks every field, including nanosecond mtime, and validates
    // the v2 device and inode fields before we compare the old pair.
    if transfer::moved(original, source)
        && transfer::moved(retained, keeper)
        && original.rsplit(':').nth(1) == retained.rsplit(':').nth(1)
        && original.rsplit(':').next() != retained.rsplit(':').next()
        && source.device == keeper.device
        && source.inode != keeper.inode
    {
        return Ok(true);
    }
    Err("The rejected files do not establish a common storage move".into())
}

// Even two matching copies must not contradict a recorded pre-move
// fingerprint. Recheck under the same leases used for retirement.
async fn confirm_digests(
    db: &mut SqliteConnection,
    ids: (i64, i64),
    digest: &[u8],
) -> Result<(), String> {
    let conflict: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM failed_source_fingerprints f
         JOIN library_activity a ON a.id=f.rejection_id AND a.operation_key=f.binding
         WHERE f.rejection_id IN (?,?) AND
            (f.digest!=? OR f.identity IS NOT a.detail->>'$.source_identity'))",
    )
    .bind(ids.0)
    .bind(ids.1)
    .bind(digest)
    .fetch_one(db)
    .await
    .map_err(error)?;
    if conflict {
        return Err("File contents conflict with a saved download fingerprint".into());
    }
    Ok(())
}

enum Comparison {
    Different,
    Preview,
    Removed,
}

async fn check(
    state: &AppState,
    apply: bool,
    root: &Path,
    id: i64,
    keep_id: i64,
    allow_move: bool,
) -> Result<Comparison, String> {
    let (source, keeper) = {
        let mut db = state.db.acquire().await.map_err(error)?;
        let source = Job::load(&mut db, id).await?;
        let keeper = Job::load(&mut db, keep_id).await?;
        source.owner(&mut db, None, None).await?;
        keeper.owner(&mut db, None, None).await?;
        (source, keeper)
    };
    let r = &source.receipt;
    let keep = &keeper.receipt;
    if r.recovered_from.is_some()
        || keep.recovered_from.is_some()
        || r.series_id != keep.series_id
        || r.provider_id != keep.provider_id
        || r.episodes != keep.episodes
        || r.download_client_id != keep.download_client_id
        || r.grab_id == keep.grab_id
        || r.job_key.eq_ignore_ascii_case(&keep.job_key)
        || r.source_identity == keep.source_identity
    {
        return Err("Expected two independent jobs for the same episode".into());
    }
    let cfg = config::get_config(&state.db)
        .await
        .map_err(error)?
        .ok_or("Settings unavailable")?;
    if !cfg.post_processing_enabled {
        return Err("Post-processing disabled".into());
    }
    let route = download_clients::get_by_id(&state.db, r.download_client_id)
        .await
        .map_err(error)?
        .ok_or("Download client unavailable")?;
    download_root(r, Some(root), &route.download_path)?;
    let note = exact_folder(r, &cfg, root).await?;
    let kept_note = exact_folder(keep, &cfg, root).await?;
    // Conflicting edition labels cannot change the contents of two
    // byte-identical videos. Never use a similarity or cut comparison here.
    check_episode_number(r)?;
    check_episode_number(keep)?;
    let owner = r.source_owner();
    let kept_owner = keep.source_owner();
    let copy = DownloadCopy {
        source: Path::new(&owner.source).to_owned(),
        library: Path::new(&kept_owner.source).to_owned(),
    };
    let live = super::super::retained_cleanup::identity(&copy.source)
        .await
        .ok_or("Cannot identify the rejected download")?;
    let source_key = live.cache_key();
    let (proof, identity) = snapshot_retained(
        Path::new(&r.source_root),
        Path::new(&keep.source_root),
        copy.clone(),
        &source_key,
    )?;
    if identity.size == 0 || identity.size != live.size {
        return Err("The retained download changed since inspection".into());
    }
    let keeper_key = identity.cache_key();
    let moved = paired_move(&r.source_identity, &live, &keep.source_identity, &identity)?;
    if moved && !allow_move {
        return Err(
            "Both copies moved. Enable storage transfer verification to compare them".into(),
        );
    }
    let new_source = moved.then_some(source_key.as_str());
    let new_keeper = moved.then_some(keeper_key.as_str());
    if moved {
        let mut db = state.db.acquire().await.map_err(error)?;
        source.owner(&mut db, None, new_source).await?;
        keeper.owner(&mut db, None, new_keeper).await?;
    }
    let verify = || async {
        for job in [&owner, &kept_owner] {
            retained_source_guard::verify_source_title(&state.db, job, true).await?;
            retained_source_guard::native(state, job).await?;
        }
        Ok::<(), String>(())
    };
    let initial = async {
        verify().await?;
        let digest = transfer::digest_original(&copy.source, &source_key).await?;
        let other = transfer::digest_original(&copy.library, &keeper_key).await?;
        Ok::<_, String>((digest == other).then_some(digest))
    };
    let digest = tokio::select! {
        _ = crate::services::shutdown::requested() => return Err("Comparison interrupted by shutdown".into()),
        result = initial => result?,
    };
    let recheck = || async {
        if exact_folder(r, &cfg, root).await? != note
            || exact_folder(keep, &cfg, root).await? != kept_note
        {
            return Err("Download folder changed during comparison".into());
        }
        proof.recheck()
    };
    recheck().await?;
    // Only a completed comparison of both unchanged files is terminal.
    // New attempts receive new receipt IDs and their own comparison.
    let Some(digest) = digest else {
        return Ok(Comparison::Different);
    };
    if !apply {
        let mut db = state.db.acquire().await.map_err(error)?;
        source.owner(&mut db, None, new_source).await?;
        keeper.owner(&mut db, None, new_keeper).await?;
        confirm_digests(&mut db, (id, keep_id), &digest).await?;
        return Ok(Comparison::Preview);
    }

    let _importers = super::super::lock_importers().await;
    let _settings = crate::handlers::settings::CONFIG_WRITE_LOCK.lock().await;
    let _sources = crate::services::download_client::source_guard::SOURCE_ACTION_LOCK
        .write()
        .await;
    let current = config::get_config(&state.db)
        .await
        .map_err(error)?
        .ok_or("Settings unavailable")?;
    if !current.post_processing_enabled
        || current.media_root != cfg.media_root
        || current.recycle_bin_path != cfg.recycle_bin_path
        || download_clients::get_by_id(&state.db, r.download_client_id)
            .await
            .map_err(error)?
            .as_ref()
            != Some(&route)
    {
        return Err("Settings or client ownership changed during comparison".into());
    }
    tokio::select! {
        _ = crate::services::shutdown::requested() => return Err("Cleanup interrupted by shutdown".into()),
        result = verify() => result?,
    }

    let stage = root
        .join(format!(
            ".ryokan-failed-review-{id}-{:032x}",
            rand::random::<u128>()
        ))
        .join("original.mkv");
    let stage = stage.to_str().ok_or("Invalid staging path")?;
    let mut tx = state
        .db
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(error)?;
    source.owner(&mut tx, None, new_source).await?;
    keeper.owner(&mut tx, None, new_keeper).await?;
    confirm_digests(&mut tx, (id, keep_id), &digest).await?;
    recheck().await?;
    let protected: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM failed_source_duplicates
         WHERE (survivor_id=? AND status IN ('interrupted','removed'))
            OR (survivor_id=? AND status='interrupted'))
         OR EXISTS(SELECT 1 FROM download_residue WHERE keeper=? AND status IN ('interrupted','removed'))",
    )
    .bind(id)
    .bind(keep_id)
    .bind(r.grab_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(error)?;
    if protected {
        return Err("Another cleanup depends on this copy".into());
    }
    let reason = "Duplicate cleanup started. Confirm completion before retiring either download.";
    let pair = sqlx::query(OUTCOME)
        .bind(id)
        .bind(keep_id)
        .bind("interrupted")
        .bind(reason)
        .execute(&mut *tx)
        .await
        .map_err(error)?;
    let claim = sqlx::query(
        "UPDATE failed_source_checks SET status='interrupted',stage=?,reason=?
        WHERE rejection_id=? AND status NOT IN ('removed','interrupted')",
    )
    .bind(stage)
    .bind(reason)
    .bind(id)
    .execute(&mut *tx)
    .await
    .map_err(error)?;
    if pair.rows_affected() != 1 || claim.rows_affected() != 1 {
        return Err("Another cleanup owns this source".into());
    }
    tx.commit().await.map_err(error)?;

    // Never auto-replay a committed claim. If unlink or journaling fails,
    // the staged path and the keeper reservation remain available for review.
    let mut tx = state
        .db
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(error)?;
    source.owner(&mut tx, Some(stage), new_source).await?;
    keeper.owner(&mut tx, None, new_keeper).await?;
    confirm_digests(&mut tx, (id, keep_id), &digest).await?;
    let reason = format!(
        "Removed one byte-identical download. Kept the original of job #{} for review.",
        keep.grab_id
    );
    let updated = sqlx::query(
        "UPDATE failed_source_duplicates SET status='removed',reason=?
        WHERE rejection_id=? AND survivor_id=? AND status='interrupted'",
    )
    .bind(&reason)
    .bind(id)
    .bind(keep_id)
    .execute(&mut *tx)
    .await
    .map_err(error)?;
    if updated.rows_affected() != 1 {
        return Err("The duplicate cleanup reservation changed".into());
    }
    recheck().await?;
    proof.retire_isolated(Path::new(stage))?;
    let mut event = library_activity::Event::new(
        r.key(),
        "Failed download source cleaned",
        Some(r.series_id),
        &r.release,
        &reason,
    );
    event.grab_id = Some(r.grab_id);
    event.provider_id = Some(r.provider_id);
    event.detail = serde_json::json!({
        "version": 1, "source_root": r.source_root, "source": owner.source,
        "source_identity": r.source_identity, "episodes": r.episodes,
        "preserved_nfo": note.is_some(), "survivor_grab": keep.grab_id,
        "survivor": kept_owner.source, "survivor_identity": keep.source_identity,
        "compared_after_move": moved, "current_source_identity": source_key,
        "current_survivor_identity": keeper_key,
        "compared_bytes": identity.size, "sha256": hex::encode(digest)
    })
    .to_string();
    if !library_activity::insert_event(&mut *tx, event)
        .await
        .map_err(error)?
    {
        return Err("Cleanup already recorded".into());
    }
    let updated = sqlx::query(
        "UPDATE failed_source_checks SET status='removed',reason=?
         WHERE rejection_id=? AND status='interrupted' AND stage=?",
    )
    .bind(reason)
    .bind(id)
    .bind(stage)
    .execute(&mut *tx)
    .await
    .map_err(error)?;
    if updated.rows_affected() != 1 {
        return Err("The cleanup reservation changed".into());
    }
    tx.commit().await.map_err(error)?;
    Ok(Comparison::Removed)
}

#[cfg(all(test, unix))]
mod tests;
