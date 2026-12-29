use crate::services::release_availability::Protocol;
use sqlx::{Row, SqlitePool};

pub(crate) mod excluded_archive;
mod import_policy;
pub mod migration_replay;
mod numbering;
pub(crate) mod retired_pack;
mod source_compatibility;
pub(crate) mod stalled;
pub(crate) use source_compatibility::ensure_automatic_compatibility;
#[cfg(test)]
mod requirements_failure_tests;
#[cfg(test)]
mod source_proof_tests;
pub mod source_replay;
pub use import_policy::{
    ensure_migration_replay_allowed, get_replacement_episode, legacy_imported_name_for_series,
    stamp_imported_episode_coverage,
};
pub use migration_replay::get_migration_replay;
pub use numbering::{get_numbering_snapshot, record_grab_series_routes_with_files};

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct GrabbedTorrent {
    pub id: i64,
    pub hash: String,
    pub torrent_name: String,
    pub series_id: i64,
    pub episode_numbers: Vec<i32>,
    pub state: String,
    pub grabbed_at: String,
    /// Whether the original Nyaa listing was marked as a batch/season
    /// pack. Persisted at grab time so the post-download classifier can
    /// re-run Layer 4 (temporal inference) with the same value the
    /// pre-download pass used — otherwise the "finished 1+ year ago +
    /// batch → BluRay" rule never fires on library-sweep reclassifies.
    pub is_batch: bool,
    /// Multi-client refactor — id of the `download_clients` row this
    /// grab was dispatched to. NULL on legacy rows (pre-multi-client
    /// upgrade) and on grabs whose pin resolution returned None.
    /// Post-processing routes `list_scoped` / `get_files` against the
    /// recorded client; falls back to the current default when NULL.
    pub download_client_id: Option<i64>,
    /// Misgrab guardrails: NULL until the file list has been checked;
    /// then `verified`, `misgrab`, `whitelisted`, or `unverifiable`.
    pub verification: Option<String>,
    /// What the sweep did about a misgrab: `removed`,
    /// `removed_no_delete` (seed rules kept the torrent), or `flagged`.
    pub misgrab_action: Option<String>,
    /// The magnet or .torrent URL the grab was added with, so Restore
    /// can re-add it. Empty for paths that never had one.
    pub source_url: String,
    pub indexer_id: Option<i64>,
    pub respect_seed_rules: bool,
}

/// Record a torrent grab for post-processing.
///
/// Outcomes:
///
///  1. **Fresh insert** → `Ok(Some(new_id))`. No prior active row for
///     this hash — a new grab row is inserted at state `pending`.
///  2. **Reactivation** → `Ok(Some(existing_id))`. A prior row with the
///     same non-empty hash exists in state `imported`. That row is
///     flipped back to `pending`, `imported_at` and `client_content_path`
///     are cleared, and `series_id` / `episode_numbers` / `torrent_name`
///     / `is_batch` are refreshed to the new request. Post-processing
///     will re-import the torrent as if it were fresh. This handles
///     the "I deleted the library file, re-grabbed the same release,
///     nothing happened" drift case — without it, the `INSERT OR
///     IGNORE` silently swallowed the second grab and the episode tag
///     would get stuck at `grabbed` forever.
///  3. **Pending-row dedup** → `Ok(None)`. A prior row exists in state
///     `pending`. Another flow (typically post-processing mid-import)
///     is actively working on this hash and we must not clobber its
///     columns. Callers treat `None` as "in-flight, leave it alone"
///     and skip any follow-up route/tag writes.
///  4. **Empty-hash pass-through** → `Ok(Some(new_id))`. Hash is empty
///     (legacy grab paths). Partial UNIQUE index excludes empty-hash
///     rows, so a fresh insert can't trip that constraint. If the
///     INSERT OR IGNORE still returns no row id (an unexpected
///     NOT NULL / CHECK / UNIQUE violation that OR IGNORE swallowed),
///     we surface `Ok(None)` so the anomaly is visible rather than
///     papered over. FK violations aren't in that set —
///     `PRAGMA foreign_keys = ON` bubbles them up as `Err` via the
///     `?` before reaching this branch.
///
/// `is_batch` is the caller's view (from the Nyaa listing or search
/// hit) of whether the release is a batch/season pack. Persisted so
/// the post-download classifier can feed the same flag back into
/// Layer 4.
pub async fn record_grab(
    db: &SqlitePool,
    hash: &str,
    torrent_name: &str,
    series_id: i64,
    episode_numbers: &[i32],
    is_batch: bool,
) -> Result<Option<i64>, sqlx::Error> {
    record_grab_with_release_mapping(
        db,
        hash,
        torrent_name,
        series_id,
        episode_numbers,
        is_batch,
        None,
    )
    .await
}

/// Publish the source-number decision with the grab, before import can see it.
#[allow(clippy::too_many_arguments)]
pub async fn record_grab_with_release_mapping(
    db: &SqlitePool,
    hash: &str,
    torrent_name: &str,
    series_id: i64,
    episode_numbers: &[i32],
    is_batch: bool,
    mapping: Option<&crate::services::release_numbering::ReleaseMapping>,
) -> Result<Option<i64>, sqlx::Error> {
    record_grab_with_policy(
        db,
        hash,
        torrent_name,
        series_id,
        episode_numbers,
        is_batch,
        mapping,
        None,
    )
    .await
}

/// A direct request to replace one episode. Extra files in the same download
/// get no permission from this request. Batch selection and automatic search
/// use `record_grab` or `record_grab_with_release_mapping` instead.
pub async fn record_manual_episode_grab(
    db: &SqlitePool,
    hash: &str,
    torrent_name: &str,
    series_id: i64,
    episode_numbers: &[i32],
    replacement_episode: i32,
) -> Result<Option<i64>, sqlx::Error> {
    if !(1..=5000).contains(&replacement_episode) || !episode_numbers.contains(&replacement_episode)
    {
        return Err(sqlx::Error::Decode(
            "Import protection: replacement episode is outside the request".into(),
        ));
    }
    record_grab_with_policy(
        db,
        hash,
        torrent_name,
        series_id,
        episode_numbers,
        false,
        None,
        Some(replacement_episode),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn record_grab_with_policy(
    db: &SqlitePool,
    hash: &str,
    torrent_name: &str,
    series_id: i64,
    episode_numbers: &[i32],
    is_batch: bool,
    mapping: Option<&crate::services::release_numbering::ReleaseMapping>,
    replacement_episode: Option<i32>,
) -> Result<Option<i64>, sqlx::Error> {
    if hash.starts_with("receive-") {
        return Err(sqlx::Error::Decode(
            "Receive-only jobs require the transaction that records parent ownership".into(),
        ));
    }
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let result = record_grab_in_connection(
        &mut tx,
        hash,
        torrent_name,
        series_id,
        episode_numbers,
        is_batch,
        mapping,
        replacement_episode,
    )
    .await?;
    tx.commit().await?;
    Ok(result)
}

async fn validate_release_mapping(
    db: &mut sqlx::SqliteConnection,
    hash: &str,
    series_id: i64,
    mapping: &crate::services::release_numbering::ReleaseMapping,
) -> Result<(), sqlx::Error> {
    mapping
        .validate()
        .map_err(|e| sqlx::Error::Decode(e.into()))?;
    let owner: i64 = sqlx::query_scalar("SELECT anilist_id FROM series WHERE id = ?")
        .bind(series_id)
        .fetch_one(&mut *db)
        .await?;
    if mapping.anilist_id != owner {
        return Err(sqlx::Error::Decode(
            "Episode mapping: release decision belongs to another entry".into(),
        ));
    }
    if let Some(proof) = mapping.bound_source() {
        let matches_job = if hash.starts_with("receive-") {
            crate::services::receive_only_client::proof_for(hash, mapping).is_ok()
        } else if mapping.stranded_upgrade() {
            false
        } else if mapping.usenet_mirror().is_some() {
            crate::services::usenet_mirror::client_id(hash).is_some()
        } else {
            proof.info_hash.eq_ignore_ascii_case(hash)
        };
        if !matches_job {
            return Err(sqlx::Error::Decode(
                "Episode mapping: client source differs from the reviewed torrent".into(),
            ));
        }
        let saved: Option<String> = sqlx::query_scalar(
            "SELECT proof_json FROM source_numbering_decisions WHERE info_hash=? COLLATE NOCASE AND target_anilist_id=?",
        )
        .bind(&proof.info_hash)
        .bind(owner)
        .fetch_optional(&mut *db)
        .await?;
        let saved = saved.ok_or_else(|| {
            sqlx::Error::Decode("Episode mapping: the source decision is no longer saved".into())
        })?;
        let saved: crate::services::source_numbering::BoundSourceProof =
            serde_json::from_str(&saved).map_err(|error| sqlx::Error::Decode(error.into()))?;
        saved
            .validate()
            .map_err(|reason| sqlx::Error::Decode(reason.into()))?;
        if !proof.is_within_review(&saved) {
            return Err(sqlx::Error::Decode(
                "Episode mapping: the grab differs from the saved source decision".into(),
            ));
        }
        if mapping.usenet_mirror().is_none() {
            retired_pack::check_disjoint_selection(db, series_id, &proof.info_hash, proof).await?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn record_grab_in_connection(
    db: &mut sqlx::SqliteConnection,
    hash: &str,
    torrent_name: &str,
    series_id: i64,
    episode_numbers: &[i32],
    is_batch: bool,
    mapping: Option<&crate::services::release_numbering::ReleaseMapping>,
    replacement_episode: Option<i32>,
) -> Result<Option<i64>, sqlx::Error> {
    if hash.starts_with("receive-")
        && (!is_batch
            || replacement_episode.is_some()
            || mapping.is_none_or(|m| {
                !(m.missing_backfill() || m.stranded_upgrade())
                    || m.bound_source().is_none()
                    || m.usenet_mirror().is_some()
            }))
    {
        return Err(sqlx::Error::Decode(
            "Receive-only jobs require a verified private pack selection".into(),
        ));
    }
    let has_pack_review: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM reviewed_pack_plans p JOIN grabbed_torrents g
         ON g.id=p.grab_id WHERE g.hash=? COLLATE NOCASE AND g.hash!='')",
    )
    .bind(hash)
    .fetch_one(&mut *db)
    .await?;
    if has_pack_review {
        return Err(sqlx::Error::Decode(
            "Episode mapping: use the saved pack review for this source".into(),
        ));
    }
    let source_reviewed =
        crate::models::source_numbering::has_bound_history_in_connection(db, hash).await?;
    if source_reviewed && mapping.is_none_or(|mapping| mapping.bound_source().is_none()) {
        return Err(sqlx::Error::Decode(
            "Episode mapping: this source requires its saved numbering decision".into(),
        ));
    }
    if let Some(mapping) = mapping {
        validate_release_mapping(db, hash, series_id, mapping).await?;
    }
    // A migrated source reuses its reviewed per-file decision. Keep the old
    // parent, claims and routes intact; the requested slot cannot remap files.
    let migrated = sqlx::query(
        "SELECT id,series_id,state,library_migration_bridge FROM grabbed_torrents
         WHERE hash = ? COLLATE NOCASE AND hash != '' AND library_migration_bridge IS NOT NULL",
    )
    .bind(hash)
    .fetch_all(&mut *db)
    .await?;
    if !migrated.is_empty() {
        if mapping.is_some_and(|mapping| mapping.bound_source().is_some()) {
            return Err(sqlx::Error::Decode(
                "Episode mapping: this source already has library migration assignments".into(),
            ));
        }
        if migrated.len() != 1 {
            return Err(sqlx::Error::Decode(
                "Episode mapping: multiple migrated records for this source require review".into(),
            ));
        }
        let row = &migrated[0];
        let plan = migration_replay::decode_bridge(row.get("library_migration_bridge"))
            .map_err(|e| sqlx::Error::Decode(e.into()))?;
        let episodes = plan.episodes(series_id);
        if !plan.files.iter().any(|f| f.series_id == series_id)
            || episode_numbers.iter().any(|n| !episodes.contains(n))
            || replacement_episode.is_some_and(|n| !episodes.contains(&n))
        {
            return Err(sqlx::Error::Decode(
                "Episode mapping: request is outside the reviewed source-file identities".into(),
            ));
        }
        let parent: i64 = row.get("series_id");
        if replacement_episode.is_some() && parent != series_id {
            return Err(sqlx::Error::Decode("Import protection: replacement of a routed sibling requires a separate reviewed request".into()));
        }
        let status: String = row.get("state");
        if status == "pending" {
            return Ok(None);
        }
        if !matches!(status.as_str(), "imported" | "failed" | "removed") {
            return Err(sqlx::Error::Decode(
                "Episode mapping: this historical download cannot be reactivated automatically"
                    .into(),
            ));
        }
        let id: i64 = row.get("id");
        sqlx::query(
            "UPDATE grabbed_torrents SET state='pending', imported_at=NULL,
            client_content_path='', completed_seen_at=NULL, import_wait=NULL, client_removed_at=NULL,
            grabbed_at=CURRENT_TIMESTAMP, replacement_episode=?,
            import_mode=NULL, nzbget_cleanup_receipt=NULL, failure_reason='' WHERE id=?",
        )
        .bind(replacement_episode)
        .bind(id)
        .execute(&mut *db)
        .await?;
        return Ok(Some(id));
    }
    let canonical_eps = mapping.map(|m| m.episodes());
    let eps_json = serde_json::to_string(canonical_eps.as_deref().unwrap_or(episode_numbers))
        .map_err(|e| sqlx::Error::Decode(e.into()))?;
    let mapping_json = mapping
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| sqlx::Error::Decode(e.into()))?;
    let is_batch_i = if is_batch { 1_i64 } else { 0_i64 };

    // Step 1 — attempt a fresh insert. Partial UNIQUE index on (hash)
    // WHERE hash != '' AND state IN ('pending', 'imported') makes
    // INSERT OR IGNORE atomically dedup against an active row for the
    // same hash. Empty-hash rows bypass the index (see the outcome #3
    // comment on the fn) and always land.
    let inserted_id: Option<i64> = sqlx::query_scalar(
        "INSERT OR IGNORE INTO grabbed_torrents
             (hash, torrent_name, series_id, episode_numbers, state, is_batch, release_mapping, replacement_episode)
         VALUES (?, ?, ?, ?, 'pending', ?, ?, ?)
         RETURNING id",
    )
    .bind(hash)
    .bind(torrent_name)
    .bind(series_id)
    .bind(&eps_json)
    .bind(is_batch_i)
    .bind(&mapping_json)
    .bind(replacement_episode)
    .fetch_optional(&mut *db)
    .await?;

    if let Some(id) = inserted_id {
        return Ok(Some(id));
    }

    // Empty-hash insert can't conflict (excluded by partial index), so
    // reaching here with an empty hash means something else went wrong
    // (e.g. a FK violation on series_id). Report None to surface the
    // anomaly instead of silently papering over it.
    if hash.is_empty() {
        return Ok(None);
    }

    if let Some(new) = &mapping_json {
        let pending: Option<(i64, Option<String>)> = sqlx::query_as(
            "SELECT series_id, release_mapping FROM grabbed_torrents WHERE hash = ? AND state = 'pending'",
        )
        .bind(hash)
        .fetch_optional(&mut *db)
        .await?;
        if let Some((owner, saved)) = pending
            && (owner != series_id || saved.as_ref() != Some(new))
        {
            return Err(sqlx::Error::Decode(
                "Episode mapping: pending download has a different or unresolved decision".into(),
            ));
        }
    }

    // Step 2 — dedup hit. Reactivate the existing row ONLY when it's
    // already imported. `RETURNING id` gives us the existing grab's
    // primary key so callers get a consistent `Some(id)` on the drift
    // path.
    //
    // Why gate on `state='imported'` instead of `IN ('pending',
    // 'imported')`:
    //   A `pending` row means another concurrent flow — most likely
    //   post-processing mid-import — is actively working on the
    //   torrent. `stamp_client_content_path` runs BEFORE `import_torrent`,
    //   so at that moment the row is `pending` with a non-empty
    //   `client_content_path`. If we null-clobbered those columns here,
    //   the in-flight import would finish on a row that no longer
    //   knows where the download client left the file. Leaving pending rows alone
    //   (and returning Ok(None) when the insert is deduped against a
    //   pending row) matches the pre-reactivation "silent dedup"
    //   semantics for the narrow "already in progress" case and only
    //   diverges for the drift case (imported row the user wants to
    //   re-import).
    //
    // Refresh series_id / episode_numbers / torrent_name / is_batch
    // from the new request: a user who re-grabs typed a release
    // against a different episode set than the original (e.g. was a
    // batch, now a single episode) should see post-processing import
    // the new intent, not the stale one.
    let previous_series: Option<i64> = sqlx::query_scalar(
        "SELECT series_id FROM grabbed_torrents WHERE hash = ? AND state = 'imported'",
    )
    .bind(hash)
    .fetch_optional(&mut *db)
    .await?;
    let previous_mapping: Option<String> = sqlx::query_scalar::<_, Option<String>>(
        "SELECT release_mapping FROM grabbed_torrents WHERE hash = ? AND state = 'imported'",
    )
    .bind(hash)
    .fetch_optional(&mut *db)
    .await?
    .flatten();
    if let Some(old) = &previous_mapping {
        let old: crate::services::release_numbering::ReleaseMapping =
            serde_json::from_str(old).map_err(|error| sqlx::Error::Decode(error.into()))?;
        if old.bound_source().is_some() || old.requires_single_video() {
            if previous_series != Some(series_id) {
                return Err(sqlx::Error::Decode(
                    "Episode mapping: this source belongs to another reviewed release".into(),
                ));
            }
            validate_release_mapping(db, hash, series_id, &old).await?;
        }
    }
    if previous_series.is_some()
        && mapping.is_some_and(|mapping| mapping.requires_single_video())
        && (previous_series != Some(series_id) || previous_mapping != mapping_json)
    {
        return Err(sqlx::Error::Decode(
            "Episode mapping: existing source has a different saved assignment".into(),
        ));
    }
    if previous_series == Some(series_id)
        && let (Some(old), Some(new)) = (&previous_mapping, &mapping_json)
        && old != new
    {
        return Err(sqlx::Error::Decode(
            "Episode mapping: re-grab conflicts with the saved release decision".into(),
        ));
    }
    let retained_mapping = if previous_series == Some(series_id) {
        mapping_json.or(previous_mapping)
    } else {
        mapping_json
    };
    let eps_json = if let Some(json) = &retained_mapping {
        let saved: crate::services::release_numbering::ReleaseMapping =
            serde_json::from_str(json).map_err(|e| sqlx::Error::Decode(e.into()))?;
        saved
            .validate()
            .map_err(|e| sqlx::Error::Decode(e.into()))?;
        serde_json::to_string(&saved.episodes()).map_err(|e| sqlx::Error::Decode(e.into()))?
    } else {
        eps_json
    };
    if previous_series == Some(series_id) && retained_mapping.is_some() {
        let routed: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM grabbed_torrent_series r JOIN grabbed_torrents g ON g.id = r.grab_id WHERE g.hash = ? AND g.state = 'imported')")
            .bind(hash).fetch_one(&mut *db).await?;
        if routed {
            return Err(sqlx::Error::Decode("Episode mapping: existing file routes require review before a new release decision".into()));
        }
    }
    let reactivated: Option<i64> = sqlx::query_scalar(
        "UPDATE grabbed_torrents
         SET state = 'pending',
             imported_at = NULL,
             client_content_path = '',
             completed_seen_at = NULL,
             import_wait = NULL,
             client_removed_at = NULL,
             grabbed_at = CURRENT_TIMESTAMP,
             series_id = ?,
             episode_numbers = ?,
             torrent_name = ?,
             is_batch = ?,
             release_mapping = ?,
             replacement_episode = ?,
             imported_episode_coverage = NULL,
             import_mode = NULL,
             imported_source_paths = NULL,
             nzbget_cleanup_receipt = NULL
         WHERE hash = ? AND state = 'imported'
         RETURNING id",
    )
    .bind(series_id)
    .bind(&eps_json)
    .bind(torrent_name)
    .bind(is_batch_i)
    .bind(retained_mapping)
    .bind(replacement_episode)
    .bind(hash)
    .fetch_optional(&mut *db)
    .await?;

    // A same-entry retry retains its saved choice. A deliberate re-grab for a
    // different entry starts a new decision; old sibling routes must not leak
    // into it. The pending row and this cleanup become visible together.
    if let Some(id) = reactivated
        && previous_series != Some(series_id)
    {
        sqlx::query("DELETE FROM grabbed_torrent_series WHERE grab_id = ?")
            .bind(id)
            .execute(&mut *db)
            .await?;
        sqlx::query("DELETE FROM grabbed_torrent_numbering WHERE grab_id = ?")
            .bind(id)
            .execute(&mut *db)
            .await?;
    }
    Ok(reactivated)
}

/// Fill a missing decision for this import attempt only. Existing mapping
/// evidence must survive if any other path supplied it during the import.
pub(crate) async fn record_imported_single_mapping(
    db: &SqlitePool,
    grab: &GrabbedTorrent,
    mapping: &crate::services::release_numbering::ReleaseMapping,
) -> Result<(), sqlx::Error> {
    let json = serde_json::to_string(mapping).map_err(|error| sqlx::Error::Decode(error.into()))?;
    sqlx::query(
        "UPDATE grabbed_torrents SET release_mapping = ?1
         WHERE id = ?2 AND hash = ?3 AND series_id = ?4 AND grabbed_at = ?5
         AND download_client_id = ?6 AND state = 'pending' AND is_batch = 0
         AND verification IN ('verified', 'whitelisted')
         AND release_mapping IS NULL AND library_migration_bridge IS NULL
         AND imported_source_paths IS NOT NULL AND imported_episode_coverage IS NOT NULL
         AND NOT EXISTS (SELECT 1 FROM grabbed_torrent_numbering WHERE grab_id = ?2)
         AND NOT EXISTS (SELECT 1 FROM grabbed_torrent_series WHERE grab_id = ?2)",
    )
    .bind(json)
    .bind(grab.id)
    .bind(&grab.hash)
    .bind(grab.series_id)
    .bind(&grab.grabbed_at)
    .bind(grab.download_client_id)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn get_release_mapping(
    db: &SqlitePool,
    grab_id: i64,
) -> Result<Option<crate::services::release_numbering::ReleaseMapping>, String> {
    let json: Option<String> =
        sqlx::query_scalar("SELECT release_mapping FROM grabbed_torrents WHERE id = ?")
            .bind(grab_id)
            .fetch_one(db)
            .await
            .map_err(|e| format!("Episode mapping: cannot read release decision: {e}"))?;
    json.map(|json| {
        let mapping: crate::services::release_numbering::ReleaseMapping =
            serde_json::from_str(&json)
                .map_err(|e| format!("Episode mapping: invalid release decision: {e}"))?;
        mapping.validate()?;
        Ok(mapping)
    })
    .transpose()
}

/// Per-file routing row for a grabbed torrent. Used to drive
/// post-processing for multi-series batch releases: when a Phase 2
/// grab detects sibling series in a megapack, one of these gets
/// written per sibling (plus one for the parent, covering unclaimed
/// files). Post-processing iterates the torrent's video files and
/// consults the routes to decide which series' media folder each file
/// belongs to.
///
/// `file_indices` are zero-based indices into the torrent's canonical
/// file list as returned by qBit's `torrents/files` endpoint — the
/// same ordering the detection function saw at grab time.
///
/// `episode_numbers` is pre-parsed at grab time so post-processing
/// doesn't have to re-derive episode numbers from filenames (and so
/// we can record them on the parent `grabbed_torrents` row for the
/// existing `find_imported_for_episode` lookup to keep working).
#[derive(Debug, Clone)]
pub struct GrabSeriesRoute {
    pub grab_id: i64,
    pub series_id: i64,
    pub file_indices: Vec<usize>,
    pub episode_numbers: Vec<i32>,
    pub matched_subtitle: String,
    /// Amount to subtract from each file's parsed episode number at
    /// rename/tag time. Non-zero for siblings whose files use
    /// numbering that's continuous across the parent (e.g. an E14
    /// file in a 20-ep Owarimonogatari batch is actually Owari S2's
    /// E01 and needs `episode_offset = 13`). Zero for siblings with
    /// arc-local numbering.
    pub episode_offset: i32,
}

/// Write one or more `grabbed_torrent_series` rows for a freshly
/// recorded grab. Used by the Phase 2 auto-expand path in
/// `handlers::library` to persist per-sibling file routing. Single-
/// series grabs don't need to call this — post-processing falls
/// through to `grab.series_id` when no route rows exist.
pub async fn record_grab_series_routes(
    db: &SqlitePool,
    routes: &[GrabSeriesRoute],
) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    for route in routes {
        let saved: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM grabbed_torrent_numbering WHERE grab_id = ?1) OR EXISTS(SELECT 1 FROM grabbed_torrents WHERE id = ?1 AND library_migration_bridge IS NOT NULL)",
        )
        .bind(route.grab_id)
        .fetch_one(&mut *tx)
        .await?;
        if saved {
            return Err(sqlx::Error::Decode(
                "Episode mapping: cannot change routes without their saved file mapping".into(),
            ));
        }
        numbering::write_route(&mut tx, route).await?;
    }
    tx.commit().await
}

/// Fetch every route row for a grab. Returns an empty vec for legacy
/// single-series grabs that predate Phase 2 — post-processing treats
/// an empty result as "route all files to grab.series_id" in that
/// case.
pub async fn get_series_routes<'e>(
    db: impl sqlx::SqliteExecutor<'e>,
    grab_id: i64,
) -> Result<Vec<GrabSeriesRoute>, sqlx::Error> {
    // COALESCE on episode_offset keeps legacy rows (written before
    // the ALTER TABLE migration) readable as offset=0.
    let rows = sqlx::query(
        r#"SELECT grab_id, series_id, file_indices, episode_numbers, matched_subtitle,
                  COALESCE(episode_offset, 0) AS episode_offset
           FROM grabbed_torrent_series
           WHERE grab_id = ?"#,
    )
    .bind(grab_id)
    .fetch_all(db)
    .await?;

    rows.iter().map(decode_route).collect()
}

fn decode_route(row: &sqlx::sqlite::SqliteRow) -> Result<GrabSeriesRoute, sqlx::Error> {
    // A corrupt route is not an empty route. In particular, negative indices
    // must not wrap to usize and silently return a file to the parent entry.
    let file_indices =
        serde_json::from_str::<Vec<usize>>(row.try_get("file_indices")?).map_err(|e| {
            sqlx::Error::Decode(format!("Episode mapping: invalid saved indices: {e}").into())
        })?;
    let episode_numbers = serde_json::from_str::<Vec<i32>>(row.try_get("episode_numbers")?)
        .map_err(|e| {
            sqlx::Error::Decode(format!("Episode mapping: invalid saved episodes: {e}").into())
        })?;
    Ok(GrabSeriesRoute {
        grab_id: row.try_get("grab_id")?,
        series_id: row.try_get("series_id")?,
        file_indices,
        episode_numbers,
        matched_subtitle: row.try_get("matched_subtitle")?,
        episode_offset: row.try_get("episode_offset")?,
    })
}

/// Bulk variant of [`get_series_routes`] — fetches routes for many
/// grabs in one round-trip and groups by `grab_id`. The download-
/// progress poller calls this once per poll instead of fanning out
/// N queries for N pending grabs; the poller runs every few seconds
/// on every open series page, so the difference matters.
///
/// Grabs with no routes are simply absent from the result map; callers
/// should treat a missing entry as an empty route list.
pub async fn get_series_routes_for_grabs(
    db: &SqlitePool,
    grab_ids: &[i64],
) -> Result<std::collections::HashMap<i64, Vec<GrabSeriesRoute>>, sqlx::Error> {
    if grab_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }

    // sqlx doesn't bind `IN (?)` against a slice directly, so build
    // the placeholder list at runtime. `grab_ids` comes from a
    // `SELECT id FROM grabbed_torrents` loop so every value is a
    // trusted i64 — no injection surface.
    let placeholders = vec!["?"; grab_ids.len()].join(", ");
    let sql = format!(
        r#"SELECT grab_id, series_id, file_indices, episode_numbers, matched_subtitle,
                  COALESCE(episode_offset, 0) AS episode_offset
           FROM grabbed_torrent_series
           WHERE grab_id IN ({})"#,
        placeholders
    );
    let mut q = sqlx::query(sqlx::AssertSqlSafe(sql));
    for id in grab_ids {
        q = q.bind(*id);
    }
    let rows = q.fetch_all(db).await?;

    let mut grouped: std::collections::HashMap<i64, Vec<GrabSeriesRoute>> =
        std::collections::HashMap::new();
    for row in rows {
        let route = decode_route(&row)?;
        grouped.entry(route.grab_id).or_default().push(route);
    }
    Ok(grouped)
}

/// Look up the stored `is_batch` flag for a grab by its torrent name.
/// Returns `None` when the row doesn't exist — that's the case for
/// externally-imported library files that Ryokan never grabbed, which
/// have no batch signal one way or the other.
///
/// Used by post-download reclassification: the classifier has the
/// torrent name (via `grab.torrent_name`) but needs to know if the
/// original grab was a batch to feed Layer 4 correctly.
pub async fn get_is_batch_by_name(
    db: &SqlitePool,
    series_id: i64,
    torrent_name: &str,
) -> Option<bool> {
    sqlx::query_scalar::<_, i64>(
        "SELECT is_batch FROM grabbed_torrents WHERE series_id = ? AND torrent_name = ? ORDER BY grabbed_at DESC LIMIT 1",
    )
    .bind(series_id)
    .bind(torrent_name)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .map(|v| v != 0)
}

pub(crate) async fn record_import_wait(db: &SqlitePool, grab: &GrabbedTorrent, reason: &str) {
    let result = sqlx::query(
        "UPDATE grabbed_torrents SET import_wait=?1
        WHERE id=?2 AND grabbed_at=?3 AND hash=?4 AND state='pending' AND import_wait IS NOT ?1",
    )
    .bind(reason)
    .bind(grab.id)
    .bind(&grab.grabbed_at)
    .bind(&grab.hash)
    .execute(db)
    .await;
    if let Err(error) = result {
        tracing::warn!(grab_id=grab.id, %error, "Could not record import wait");
    }
}

/// Get all grabs that have not yet been processed.
pub async fn get_all_pending(db: &SqlitePool) -> Result<Vec<GrabbedTorrent>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, hash, torrent_name, series_id, episode_numbers, grabbed_at, \
                COALESCE(is_batch, 0) AS is_batch, download_client_id, verification, \
                misgrab_action, source_url, indexer_id, respect_seed_rules \
         FROM grabbed_torrents \
         WHERE state = 'pending' AND COALESCE(verification, '') != 'misgrab' \
         ORDER BY grabbed_at ASC",
    )
    .fetch_all(db)
    .await?;

    Ok(rows
        .iter()
        .map(|row| {
            let eps_json: String = row.get("episode_numbers");
            let episode_numbers: Vec<i32> = serde_json::from_str(&eps_json).unwrap_or_default();
            let is_batch_i: i64 = row.get("is_batch");
            GrabbedTorrent {
                verification: row
                    .try_get::<Option<String>, _>("verification")
                    .ok()
                    .flatten(),
                misgrab_action: row
                    .try_get::<Option<String>, _>("misgrab_action")
                    .ok()
                    .flatten(),
                source_url: row
                    .try_get::<Option<String>, _>("source_url")
                    .ok()
                    .flatten()
                    .unwrap_or_default(),
                indexer_id: row.try_get::<Option<i64>, _>("indexer_id").ok().flatten(),
                respect_seed_rules: row
                    .try_get::<i64, _>("respect_seed_rules")
                    .map(|v| v != 0)
                    .unwrap_or(false),
                id: row.get("id"),
                hash: row.get("hash"),
                torrent_name: row.get("torrent_name"),
                series_id: row.get("series_id"),
                episode_numbers,
                state: "pending".to_string(),
                grabbed_at: row.get("grabbed_at"),
                is_batch: is_batch_i != 0,
                download_client_id: row
                    .try_get::<Option<i64>, _>("download_client_id")
                    .ok()
                    .flatten(),
            }
        })
        .collect())
}

/// Issue #228: grabs post-processing fully imported (`imported_at`
/// set and `import_mode` neither `partial` nor `protected`; `mark_completed_no_import`
/// rows and partial imports never qualify, their download folder still
/// holds the only copy of something) whose item may still sit in a
/// download client (never removed by Ryokan, never seen gone). The
/// finished-seed sweep's work list; rows leave it through
/// `stamp_client_removed`.
pub async fn list_imported_in_client(db: &SqlitePool) -> Result<Vec<GrabbedTorrent>, sqlx::Error> {
    let sql = format!(
        "SELECT {GRAB_COLS} FROM grabbed_torrents \
         WHERE state = 'imported' AND imported_at IS NOT NULL \
           AND COALESCE(import_mode, '') NOT IN ('partial', 'protected') \
           AND client_removed_at IS NULL AND hash != '' \
         ORDER BY grabbed_at ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_all(db).await?;
    Ok(rows.iter().map(row_to_grab).collect())
}

/// Issue #228: the item left its download client (Ryokan removed it,
/// or it was already gone). Idempotent; `record_grab`'s reactivation
/// clears it again.
pub async fn stamp_client_removed(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE grabbed_torrents SET client_removed_at = CURRENT_TIMESTAMP \
         WHERE id = ? AND client_removed_at IS NULL",
    )
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

/// Batch form of [`stamp_client_removed`] for the sweep's "already gone"
/// rows. Chunked so a first pass over a long history is a handful of
/// statements, not one per row.
pub async fn stamp_client_removed_many(db: &SqlitePool, ids: &[i64]) -> Result<(), sqlx::Error> {
    for chunk in ids.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "UPDATE grabbed_torrents SET client_removed_at = CURRENT_TIMESTAMP \
             WHERE client_removed_at IS NULL AND id IN ({placeholders})"
        );
        let mut q = sqlx::query(sqlx::AssertSqlSafe(sql));
        for id in chunk {
            q = q.bind(id);
        }
        q.execute(db).await?;
    }
    Ok(())
}

/// Issue #228: the file-operation mode this grab was imported under
/// (`hardlink` / `copy` / `move`), or `partial` for a partial import;
/// `None` for rows imported before the column existed.
pub async fn import_mode(db: &SqlitePool, id: i64) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>("SELECT import_mode FROM grabbed_torrents WHERE id = ?")
        .bind(id)
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
        .flatten()
}

pub async fn stamp_import_mode(db: &SqlitePool, id: i64, mode: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET import_mode = ? WHERE id = ?")
        .bind(mode)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn client_removed_at(db: &SqlitePool, id: i64) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>(
        "SELECT client_removed_at FROM grabbed_torrents WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .flatten()
}

/// Only a `pending` grab becomes `imported`. A copy-mode import can run
/// for minutes, and a user who cancels meanwhile marks the grab `removed`
/// (and deletes its torrent); the unconditional UPDATE then flipped it
/// back to `imported` when the copy finished.
pub async fn mark_imported(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE grabbed_torrents SET state = 'imported', imported_at = CURRENT_TIMESTAMP, failure_reason = '' \
          WHERE id = ? AND state = 'pending'",
    )
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

/// Mark a grab as finalized without recording an actual import. Used by
/// `advance_state_without_import` when post-processing is disabled: the
/// torrent is complete on qBit's side and we want to stop polling it
/// (hence the `state = 'imported'` flip, which matches the unique-index
/// and pending-filter semantics elsewhere), but Ryokan never moved a
/// file, so `imported_at` stays NULL. Any future report or filter keyed
/// on `imported_at IS NOT NULL` will correctly see this grab as "not
/// imported by us."
pub async fn mark_completed_no_import(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET state = 'imported' WHERE id = ?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Stamp the qBit-reported content_path (or save_path fallback) on the
/// grabbed_torrents row the first time we observe the torrent as
/// complete. Sonarr-parity dual-path tracking: the qBit-side path is
/// recorded here; the library-side path lives on
/// `episode_grab_history.file_name` after post-processing.
///
/// Persist the source-side paths Ryokan imported from for this grab.
/// Stored as JSON array of strings in `grabbed_torrents.imported_source_paths`.
/// Per-grab (not per-episode) — fine because SAB grabs are 1:1 with jobs
/// and the per-episode delete path skips batch grabs at the client-delete
/// stage anyway. Used by `delete_episode_file` (in addition to the
/// inode-based fallback that covers hardlink mode) and by the series
/// remove path for copy-mode and move-mode imports where shared inodes
/// don't help.
pub async fn stamp_imported_source_paths(
    db: &SqlitePool,
    grab_id: i64,
    paths: &[String],
) -> Result<(), sqlx::Error> {
    let json = serde_json::to_string(paths).unwrap_or_else(|_| "[]".into());
    sqlx::query("UPDATE grabbed_torrents SET imported_source_paths = ? WHERE id = ?")
        .bind(json)
        .bind(grab_id)
        .execute(db)
        .await?;
    Ok(())
}

/// Read back the JSON-array source paths persisted by
/// [`stamp_imported_source_paths`]. Empty Vec when the column is NULL,
/// the grab id doesn't exist, or the JSON parses badly — all benign
/// for the cleanup-pass caller (nothing to remove).
pub async fn get_imported_source_paths(db: &SqlitePool, grab_id: i64) -> Vec<String> {
    let raw: Option<String> =
        sqlx::query_scalar("SELECT imported_source_paths FROM grabbed_torrents WHERE id = ?")
            .bind(grab_id)
            .fetch_optional(db)
            .await
            .ok()
            .flatten();
    match raw {
        Some(s) if !s.is_empty() => serde_json::from_str(&s).unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// All `(grab_id, imported_source_paths_json)` tuples for grabs in
/// state='imported' for a given series. Used by the delete-from-disk
/// fallback when `find_imported_for_episode` returns empty for an
/// episode whose media file exists on disk — the file may have been
/// imported by a sibling grab whose `episode_numbers` doesn't claim
/// it (a side-effect of the pre-fix wide-walk SAB bug, where one
/// grab's import swept in files belonging to other SAB jobs in the
/// same complete dir). The caller then matches by inode against the
/// JSON paths to recover the real source file.
pub async fn imported_source_paths_for_series(
    db: &SqlitePool,
    series_id: i64,
) -> Result<Vec<(i64, String)>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, COALESCE(imported_source_paths, '') FROM grabbed_torrents \
         WHERE series_id = ? AND state = 'imported' \
         AND COALESCE(imported_source_paths, '') != ''",
    )
    .bind(series_id)
    .fetch_all(db)
    .await?;
    Ok(rows
        .iter()
        .map(|row| (row.get::<i64, _>(0), row.get::<String, _>(1)))
        .collect())
}

/// Read back `client_content_path` for a grab id. Used by the
/// delete-from-disk path to know where to look for the source file
/// to clean up alongside the media-library hardlink. Empty string
/// when the column is NULL or the grab id doesn't exist; both cases
/// are treated as "no source path known" by the caller.
pub async fn get_client_content_path(db: &SqlitePool, grab_id: i64) -> String {
    sqlx::query_scalar::<_, String>(
        "SELECT COALESCE(client_content_path, '') FROM grabbed_torrents WHERE id = ?",
    )
    .bind(grab_id)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .unwrap_or_default()
}

/// Idempotent: `WHERE COALESCE(client_content_path, '') = ''` so a
/// later completion tick on an already-stamped row is a no-op.
pub async fn stamp_client_content_path(
    db: &SqlitePool,
    id: i64,
    path: &str,
) -> Result<(), sqlx::Error> {
    if path.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "UPDATE grabbed_torrents SET client_content_path = ?
         WHERE id = ? AND COALESCE(client_content_path, '') = ''",
    )
    .bind(path)
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn mark_failed(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    mark_failed_recorded(db, id, "Reason not recorded").await
}

pub async fn mark_failed_recorded(
    db: &SqlitePool,
    id: i64,
    reason: &str,
) -> Result<(), sqlx::Error> {
    let updated = sqlx::query("UPDATE grabbed_torrents SET state='failed' WHERE id=?")
        .bind(id)
        .execute(db)
        .await?;
    if updated.rows_affected() > 0 {
        record_failure(db, id, reason).await;
    }
    Ok(())
}

pub(crate) async fn record_failure(db: &SqlitePool, id: i64, reason: &str) {
    if let Ok(Some((series_id, name, stamp))) = sqlx::query_as::<_, (i64, String, String)>(
        "SELECT series_id,torrent_name,grabbed_at FROM grabbed_torrents WHERE id=?",
    )
    .bind(id)
    .fetch_optional(db)
    .await
    {
        let mut event = crate::models::library_activity::Event::new(
            format!("failed:{id}:{stamp}:{reason}"),
            "Failed",
            Some(series_id),
            "",
            reason,
        );
        event.detail = name;
        event.grab_id = Some(id);
        crate::models::library_activity::append(db, event).await;
    }
}

/// `mark_failed` plus a `failure_reason` the Downloads page and the
/// blocklist can tell apart from a client error or a misgrab.
pub async fn mark_failed_with_reason(
    db: &SqlitePool,
    id: i64,
    reason: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET state = 'failed', failure_reason = ? WHERE id = ?")
        .bind(reason)
        .bind(id)
        .execute(db)
        .await?;
    record_failure(db, id, reason).await;
    Ok(())
}

pub(crate) const REQUIREMENTS_FAILURE: &str =
    "Verified file requirements were not met; existing media was kept.";

pub(crate) type FailedChecks =
    std::collections::BTreeMap<i64, std::collections::BTreeMap<i32, &'static str>>;

/// A routed pack can contain the same episode number in distinct releases.
/// Keep one activity record per owner, scoped to this completed attempt.
pub(crate) fn verification_events(
    grab: &GrabbedTorrent,
    completed_seen_at: &str,
    failed: &FailedChecks,
) -> Vec<crate::models::library_activity::Event> {
    failed
        .iter()
        .filter(|(_, checks)| !checks.is_empty())
        .map(|(&sid, checks)| {
            let mut event = crate::models::library_activity::Event::new(
                format!(
                    "verification:{}:{}:{completed_seen_at}:{sid}",
                    grab.id, grab.grabbed_at
                ),
                "Failed",
                Some(sid),
                "",
                REQUIREMENTS_FAILURE,
            );
            event.grab_id = Some(grab.id);
            event.detail = serde_json::json!({
                "release": grab.torrent_name,
                "completed_at": completed_seen_at,
                "checks": checks,
            })
            .to_string();
            event
        })
        .collect()
}

/// Fail only the completed attempt which the importer actually inspected.
/// Reactivation clears `completed_seen_at`, even when it happens within the
/// same second as the original grab, so a stale import cannot fail it again.
pub(crate) async fn fail_pending_requirements_attempt(
    db: &SqlitePool,
    grab: &GrabbedTorrent,
    completed_seen_at: &str,
    checks: &FailedChecks,
) -> Result<bool, sqlx::Error> {
    fail_completed_media_attempt(
        db,
        grab,
        completed_seen_at,
        crate::services::post_processing::REQUIREMENTS_REJECTED_REASON,
        REQUIREMENTS_FAILURE,
        checks,
    )
    .await
}

pub(crate) async fn fail_completed_media_attempt(
    db: &SqlitePool,
    grab: &GrabbedTorrent,
    completed_seen_at: &str,
    reason: &str,
    description: &str,
    checks: &FailedChecks,
) -> Result<bool, sqlx::Error> {
    let mut events = verification_events(grab, completed_seen_at, checks);
    if events.is_empty() {
        let mut event = crate::models::library_activity::Event::new(
            format!("failed:{}:{}:{description}", grab.id, grab.grabbed_at),
            "Failed",
            Some(grab.series_id),
            "",
            description,
        );
        event.grab_id = Some(grab.id);
        event.detail = grab.torrent_name.clone();
        events.push(event);
    }
    for event in &mut events {
        event.capture_parent(db).await;
    }
    let mut tx = db.begin().await?;
    let updated = sqlx::query(
        "UPDATE grabbed_torrents SET state='failed',failure_reason=? \
         WHERE id=? AND hash=? AND series_id=? AND torrent_name=? AND grabbed_at=? \
         AND state='pending' AND completed_seen_at=?",
    )
    .bind(reason)
    .bind(grab.id)
    .bind(&grab.hash)
    .bind(grab.series_id)
    .bind(&grab.torrent_name)
    .bind(&grab.grabbed_at)
    .bind(completed_seen_at)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() == 1 {
        for event in events {
            crate::models::library_activity::insert_event(&mut *tx, event).await?;
        }
    }
    tx.commit().await?;
    Ok(updated.rows_affected() == 1)
}

pub(crate) async fn pending_requirements_attempt_is_current(
    db: &SqlitePool,
    grab: &GrabbedTorrent,
    completed_seen_at: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM grabbed_torrents WHERE id=? AND hash=? AND series_id=? \
         AND torrent_name=? AND grabbed_at=? AND state='pending' AND completed_seen_at=?)",
    )
    .bind(grab.id)
    .bind(&grab.hash)
    .bind(grab.series_id)
    .bind(&grab.torrent_name)
    .bind(&grab.grabbed_at)
    .bind(completed_seen_at)
    .fetch_one(db)
    .await
}

/// Record a failed URL fetch and its episode attempts together. A retry can
/// already have a second pending history row with the same release title.
pub(crate) async fn fail_pending_fetch(
    db: &SqlitePool,
    grab: &GrabbedTorrent,
) -> Result<bool, sqlx::Error> {
    finish_failed_source(db, grab, crate::services::redownload::CLIENT_ERROR_REASON).await
}

pub(crate) const RECEIVE_REJECTED: &str = "receive_only_rejected";
pub(crate) async fn reject_receive_only(
    db: &SqlitePool,
    grab: &GrabbedTorrent,
    reason: &str,
) -> Result<(), sqlx::Error> {
    if crate::services::receive_only::job_id(&grab.hash).is_none() {
        return Err(sqlx::Error::Decode("Invalid receive-only job".into()));
    }
    if finish_failed_source(db, grab, RECEIVE_REJECTED).await? {
        record_failure(db, grab.id, reason).await;
    }
    Ok(())
}

async fn finish_failed_source(
    db: &SqlitePool,
    grab: &GrabbedTorrent,
    reason: &str,
) -> Result<bool, sqlx::Error> {
    let mut tx = db.begin().await?;
    let changed = finish_failed_in(&mut tx, grab, reason).await?;
    if changed && reason == RECEIVE_REJECTED {
        crate::services::upgrade::rejected::close(&mut tx, grab.id).await?;
    }
    tx.commit().await?;
    Ok(changed)
}

pub(crate) async fn finish_failed_in(
    tx: &mut sqlx::SqliteConnection,
    grab: &GrabbedTorrent,
    reason: &str,
) -> Result<bool, sqlx::Error> {
    let failed = sqlx::query(
        "UPDATE grabbed_torrents SET state='failed', failure_reason=?
         WHERE id=? AND hash=? AND grabbed_at=? AND state='pending'",
    )
    .bind(reason)
    .bind(grab.id)
    .bind(&grab.hash)
    .bind(&grab.grabbed_at)
    .execute(&mut *tx)
    .await?;
    if failed.rows_affected() == 0 {
        return Ok(false);
    }
    let mut slots: std::collections::BTreeSet<_> = grab
        .episode_numbers
        .iter()
        .map(|&ep| (grab.series_id, ep))
        .collect();
    for route in get_series_routes(&mut *tx, grab.id).await? {
        slots.extend(
            route
                .episode_numbers
                .into_iter()
                .map(|ep| (route.series_id, ep)),
        );
    }
    for (series_id, ep) in slots {
        sqlx::query(
            "UPDATE episode_grab_history SET state='failed' WHERE id=(
               SELECT id FROM episode_grab_history WHERE series_id=? AND episode_number=?
               AND release_title=? AND state='grabbed' ORDER BY id LIMIT 1)",
        )
        .bind(series_id)
        .bind(ep)
        .bind(&grab.torrent_name)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE episode_quality_tags SET state='failed', updated_at=CURRENT_TIMESTAMP
             WHERE series_id=?1 AND episode_number=?2 AND release_title=?3 AND state='grabbed'
             AND NOT EXISTS (SELECT 1 FROM episode_grab_history WHERE series_id=?1
                             AND episode_number=?2 AND release_title=?3 AND state='grabbed')",
        )
        .bind(series_id)
        .bind(ep)
        .bind(&grab.torrent_name)
        .execute(&mut *tx)
        .await?;
    }
    Ok(true)
}

/// Import robustness (#205): record the first post-processing tick that
/// saw the download client report this grab complete. Idempotent
/// (`WHERE completed_seen_at IS NULL`) so the stall timer measures the
/// whole "complete but not imported" window, not the latest tick.
/// Reactivating an imported row (`record_grab`) clears it again.
pub async fn stamp_completed_seen(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE grabbed_torrents SET completed_seen_at = CURRENT_TIMESTAMP, import_wait=NULL \
         WHERE id = ? AND completed_seen_at IS NULL",
    )
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

/// The `completed_seen_at` stamp (SQLite `CURRENT_TIMESTAMP` text), or
/// `None` when no tick has seen the grab complete yet.
pub async fn completed_seen_at(db: &SqlitePool, id: i64) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>(
        "SELECT completed_seen_at FROM grabbed_torrents WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .flatten()
}

/// Issue #28 — stamp the indexer attribution + the
/// respect_seed_rules flag on a grab row after the grab has been
/// added to the download client and any per-indexer
/// `set_seed_rules` call has been made.
///
/// Called separately from `record_grab` (rather than added as
/// extra params) so existing call sites don't break, and so the
/// stamp can also fire from non-record_grab paths (e.g.,
/// commit_grab_and_expand) without restructuring those flows.
///
/// `indexer_id` of `None` means the grab came from Nyaa (the v1.4
/// default); the column stays NULL. `respect_seed_rules` flips
/// to true only when the indexer had real seed rules and the
/// client honored them — the delete-path skip and the
/// upgrade sweep's per-indexer rules in later PRs both key off
/// this flag.
pub async fn set_indexer_attribution(
    db: &SqlitePool,
    grab_id: i64,
    indexer_id: Option<i64>,
    respect_seed_rules: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET indexer_id = ?, respect_seed_rules = ? WHERE id = ?")
        .bind(indexer_id)
        .bind(respect_seed_rules as i64)
        .bind(grab_id)
        .execute(db)
        .await?;
    Ok(())
}

/// Update an existing grab row's batch metadata after auto-expand
/// inspected the actual file list and found more episodes than the
/// title-based `record_grab` registered. The motivating case: a BD
/// batch like "[Arid] Land of the Lustrous [Dual-Audio][BDRip 1080p
/// Hi10 FLAC] | Houseki no Kuni" has no episode-range token in the
/// title, so `parse_release_numbers` returns empty and
/// `batch_episode_numbers` falls back to `[1]`; `detect_batch_from_title`
/// also misses it (no `[bd]` / `(bd)` / `season pack` / `batch` /
/// `complete` keyword). The grab row lands as
/// `episode_numbers=[1], is_batch=0`, and post-processing's
/// `grab_claims_episode` guard rejects every file beyond ep 1 — the
/// remaining 11 episodes' history rows stay stuck at `grabbed`
/// forever even though the files imported to disk fine via
/// auto-expand's overflow path.
///
/// auto-expand has the actual file list at grab time. Once it walks
/// the parent files and discovers the real episode coverage, call
/// this helper to overwrite the grab row's `episode_numbers` (sorted,
/// deduped) and `is_batch` flag so post-processing's guard sees the
/// full picture when the torrent finally lands.
///
/// No-op (or a tightening) if `episode_numbers` is empty / single —
/// don't unset is_batch on a row that auto-expand legitimately
/// observed as single-file (would clobber the search-time classification
/// for an already-correct row).
pub async fn update_episode_coverage(
    db: &SqlitePool,
    grab_id: i64,
    episode_numbers: &[i32],
    is_batch: bool,
) -> Result<(), sqlx::Error> {
    let mut sorted: Vec<i32> = episode_numbers.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let eps_json = serde_json::to_string(&sorted).unwrap_or_else(|_| "[]".to_string());
    let is_batch_i = if is_batch { 1_i64 } else { 0_i64 };
    sqlx::query("UPDATE grabbed_torrents SET episode_numbers = ?, is_batch = ? WHERE id = ?")
        .bind(&eps_json)
        .bind(is_batch_i)
        .bind(grab_id)
        .execute(db)
        .await?;
    Ok(())
}

/// Multi-client refactor — stamp the `download_clients.id` that
/// received the grab. NULL means "no pool entry at grab time" and
/// post-processing falls back to the current default. Called from
/// every dispatch site (autobrr, RSS, manual, auto-search) right
/// after `record_grab`.
pub async fn set_download_client(
    db: &SqlitePool,
    grab_id: i64,
    download_client_id: Option<i64>,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET download_client_id = ? WHERE id = ?")
        .bind(download_client_id)
        .bind(grab_id)
        .execute(db)
        .await?;
    Ok(())
}

/// Issue #28 — true when `info_hash` is already in
/// `grabbed_torrents` in any active state (`pending` or
/// `imported`). Used by the autobrr webhook to dedup against
/// already-handled releases — autobrr can race against torznab
/// polling and the user's manual UI grab.
pub async fn is_known_hash(db: &SqlitePool, info_hash: &str) -> bool {
    if info_hash.is_empty() {
        return false;
    }
    sqlx::query_scalar::<_, i64>(
        "SELECT 1 FROM grabbed_torrents \
         WHERE hash = ? AND state IN ('pending', 'imported') \
         LIMIT 1",
    )
    .bind(info_hash)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .is_some()
}

/// Resolve a grab's `download_client_id` by hash. Used by the
/// queue-action endpoints (pause/resume/delete) so a SAB job's
/// nzo_id routes to the SAB client and a qBit hash routes to qBit
/// — the actions only carry the hash on the wire, not the client
/// id. Returns `None` for unknown hashes or for legacy rows that
/// pre-date the multi-client refactor (column NULL); callers fall
/// back to the torrent default in both cases.
pub async fn client_id_for_hash(db: &SqlitePool, hash: &str) -> Option<i64> {
    if hash.is_empty() {
        return None;
    }
    sqlx::query_scalar::<_, Option<i64>>(
        "SELECT download_client_id FROM grabbed_torrents \
         WHERE hash = ? \
         ORDER BY id DESC LIMIT 1",
    )
    .bind(hash)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .flatten()
}

/// Issue #28 — read back the `respect_seed_rules` flag for
/// a grab row by hash. Used by delete paths (manual delete,
/// upgrade-replace) to decide whether to skip the underlying
/// `client.delete()` call so the per-tracker seed-rule policy
/// can play out. Returns false (don't skip) when the row is
/// absent or has the flag clear; that matches the Nyaa-default
/// behavior — pre-#28 grabs and Nyaa grabs delete normally.
pub async fn respects_seed_rules(db: &SqlitePool, info_hash: &str) -> bool {
    if info_hash.is_empty() {
        return false;
    }
    // `WHERE respect_seed_rules = 1` makes the row's mere existence
    // the answer — no need to read the column value back.
    sqlx::query_scalar::<_, i64>(
        "SELECT 1 FROM grabbed_torrents \
         WHERE hash = ? AND respect_seed_rules = 1 \
         ORDER BY id DESC LIMIT 1",
    )
    .bind(info_hash)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .is_some()
}

/// Mark every `pending` grab row as `failed`. Used by the #63
/// client-switch handler: when the user changes `active_client` in
/// Settings, any grab that was in-flight against the old client is
/// now orphaned (the new client has never seen that hash). Dropping
/// them from `pending` means they fall out of the partial UNIQUE
/// index on `(hash) WHERE state IN ('pending', 'imported')` and the
/// user can cleanly re-grab in the new client without a dedupe
/// collision. Returns the number of rows updated so the caller can
/// surface "N pending grabs cancelled" in the UI notice.
///
/// No reason string is stored — `grabbed_torrents` has no free-text
/// failure_reason column today. Callers log the reason separately
/// at `info` level if they want it on the trail.
pub async fn mark_all_pending_failed(db: &SqlitePool) -> Result<u64, sqlx::Error> {
    let result =
        sqlx::query("UPDATE grabbed_torrents SET state = 'failed' WHERE state = 'pending'")
            .execute(db)
            .await?;
    Ok(result.rows_affected())
}

/// Reconcile a client's explicit cancellation with its pending episode rows.
/// A different release, a completed episode, or a manual tag must survive.
pub async fn cancel_pending_grab(
    db: &SqlitePool,
    grab: &GrabbedTorrent,
) -> Result<(), sqlx::Error> {
    finish_cancelled_grab(db, grab, None).await.map(|_| ())
}

pub(crate) const NZBGET_DUPLICATE_REASON: &str = "nzbget_duplicate_copy";

pub(crate) async fn record_nzbget_duplicate(
    db: &SqlitePool,
    grab: &GrabbedTorrent,
) -> Result<bool, sqlx::Error> {
    finish_cancelled_grab(db, grab, Some(NZBGET_DUPLICATE_REASON)).await
}

async fn finish_cancelled_grab(
    db: &SqlitePool,
    grab: &GrabbedTorrent,
    reason: Option<&str>,
) -> Result<bool, sqlx::Error> {
    let mut tx = db.begin().await?;
    let cancelled = sqlx::query(
        "UPDATE grabbed_torrents SET state='removed', failure_reason=COALESCE(?,failure_reason)
         WHERE id=? AND hash=? AND grabbed_at=? AND state='pending'",
    )
    .bind(reason)
    .bind(grab.id)
    .bind(&grab.hash)
    .bind(&grab.grabbed_at)
    .execute(&mut *tx)
    .await?;
    if cancelled.rows_affected() == 0 {
        return Ok(false);
    }
    crate::services::receive_only::cancel(&grab.hash).await?;
    let routes = get_series_routes(&mut *tx, grab.id).await?;
    let slots = std::iter::once((grab.series_id, &grab.episode_numbers))
        .chain(routes.iter().map(|r| (r.series_id, &r.episode_numbers)));
    for (series_id, episodes) in slots {
        for episode in episodes {
            super::episode_tags::finish_pending_attempt(
                &mut tx,
                series_id,
                *episode,
                &grab.torrent_name,
                "removed",
            )
            .await?;
            // A classification pinned during the download keeps its values.
            sqlx::query(
                "UPDATE episode_quality_tags SET state = '', updated_at = CURRENT_TIMESTAMP
                 WHERE series_id = ? AND episode_number = ? AND release_title = ?
                 AND state = 'grabbed' AND manual_override = 1",
            )
            .bind(series_id)
            .bind(episode)
            .bind(&grab.torrent_name)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    Ok(true)
}

pub async fn mark_removed(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    let hash: Option<String> = sqlx::query_scalar(
        "UPDATE grabbed_torrents SET state = 'removed' WHERE id = ? RETURNING hash",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(hash) = hash {
        crate::services::receive_only::cancel(&hash).await?;
    }
    tx.commit().await
}

/// Flip a previously-imported grab to the `replaced` state and stamp
/// `replaced_by_grab_id` with the id of the new grab that took its
/// place. Called by post-processing when a higher-scoring upgrade
/// lands on the same episode(s) as an existing import — distinct from
/// `mark_removed`, which is the user-cancel / cleanup path.
///
/// The history UI reads both columns: `replaced` rows show a "replaced
/// by <new release>" tooltip + link so users can see why an earlier
/// download disappeared, and the replacing grab's row surfaces a
/// "superseded N grabs" note derived from the reverse lookup.
pub async fn mark_replaced(
    db: &SqlitePool,
    id: i64,
    replaced_by_grab_id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE grabbed_torrents SET state = 'replaced', replaced_by_grab_id = ? WHERE id = ?",
    )
    .bind(replaced_by_grab_id)
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

/// Build the `series_title` SELECT expression honoring the user's
/// `title_language` preference. Mirrors the fallback order in
/// `services::nfo::title_for_preference` — `NULLIF(col, '')` is needed
/// because `series` columns are `NOT NULL DEFAULT ''` rather than
/// nullable, so a plain COALESCE would return the first empty string
/// instead of skipping to the next field.
///
/// Fallback order (must match nfo::title_for_preference):
/// - `romaji`  → english → native → title
/// - `native`  → english → romaji → title
/// - english / anything else → romaji → native → title
fn title_select_expr(preference: &str) -> &'static str {
    match preference {
        "romaji" => {
            "COALESCE(NULLIF(s.title_romaji, ''), NULLIF(s.title_english, ''), NULLIF(s.title_native, ''), s.title, '') AS series_title"
        }
        "native" => {
            "COALESCE(NULLIF(s.title_native, ''), NULLIF(s.title_english, ''), NULLIF(s.title_romaji, ''), s.title, '') AS series_title"
        }
        _ => {
            "COALESCE(NULLIF(s.title_english, ''), NULLIF(s.title_romaji, ''), NULLIF(s.title_native, ''), s.title, '') AS series_title"
        }
    }
}

// The download history shows current parent-entry identities. Raw source
// claims remain in storage. Cross-entry targets are represented by their own
// episode history and ownership, not relabeled as parent episodes here.
const DISPLAY_EPISODES_SQL: &str = r#"CASE
    WHEN g.imported_episode_coverage IS NOT NULL THEN
        COALESCE(json_extract(g.imported_episode_coverage, '$."' || g.series_id || '"'), '[]')
    WHEN g.library_migration_bridge IS NOT NULL THEN CASE
        WHEN NOT json_valid(g.library_migration_bridge) THEN '[]'
        WHEN COALESCE(json_extract(g.library_migration_bridge, '$.version'), 0) NOT IN (1, 2) THEN '[]'
        ELSE (SELECT json_group_array(json_extract(identity.value, '$.to_episode'))
            FROM json_each(g.library_migration_bridge, '$.identities') identity
            WHERE json_extract(identity.value, '$.from_series') = g.series_id
              AND json_extract(identity.value, '$.to_series') = g.series_id
              AND EXISTS(SELECT 1 FROM json_each(g.episode_numbers) source
                  WHERE source.value = json_extract(identity.value, '$.from_episode'))) END
    ELSE g.episode_numbers END AS episode_numbers"#;

/// Get all grabbed torrents with series title, ordered by most recent first.
pub async fn get_all_with_series(
    db: &SqlitePool,
    limit: i64,
    title_language: &str,
) -> Result<Vec<GrabbedTorrentWithSeries>, sqlx::Error> {
    let sql = format!(
        r#"SELECT g.id, g.hash, g.torrent_name, g.series_id, {DISPLAY_EPISODES_SQL}, g.state, g.grabbed_at, g.imported_at,
                  COALESCE(g.failure_reason, '') AS failure_reason,
                  {title_expr},
                  COALESCE(s.anilist_id, 0) AS anilist_id,
                  g.replaced_by_grab_id,
                  COALESCE(rby.torrent_name, '') AS replaced_by_torrent_name,
                  (SELECT COUNT(*) FROM grabbed_torrents rp WHERE rp.replaced_by_grab_id = g.id) AS replaces_count
           FROM grabbed_torrents g
           LEFT JOIN series s ON s.id = g.series_id
           LEFT JOIN grabbed_torrents rby ON rby.id = g.replaced_by_grab_id
           ORDER BY g.grabbed_at DESC
           LIMIT ?"#,
        title_expr = title_select_expr(title_language),
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(limit)
        .fetch_all(db)
        .await?;

    Ok(rows
        .iter()
        .map(|row| {
            let eps_json: String = row.get("episode_numbers");
            let episode_numbers: Vec<i32> = serde_json::from_str(&eps_json).unwrap_or_default();
            GrabbedTorrentWithSeries {
                id: row.get("id"),
                hash: row.get("hash"),
                torrent_name: row.get("torrent_name"),
                series_id: row.get("series_id"),
                episode_numbers,
                state: row.get("state"),
                grabbed_at: row.get("grabbed_at"),
                imported_at: row.get("imported_at"),
                series_title: row.get("series_title"),
                anilist_id: row.get("anilist_id"),
                replaced_by_grab_id: row.get("replaced_by_grab_id"),
                replaced_by_torrent_name: row.get("replaced_by_torrent_name"),
                replaces_count: row.get("replaces_count"),
                failure_reason: row.get("failure_reason"),
            }
        })
        .collect())
}

/// Get all failed/blocked torrents.
pub async fn get_blocked(
    db: &SqlitePool,
    title_language: &str,
) -> Result<Vec<GrabbedTorrentWithSeries>, sqlx::Error> {
    let sql = format!(
        r#"SELECT g.id, g.hash, g.torrent_name, g.series_id, {DISPLAY_EPISODES_SQL}, g.state, g.grabbed_at, g.imported_at,
                  COALESCE(g.failure_reason, '') AS failure_reason,
                  {title_expr},
                  COALESCE(s.anilist_id, 0) AS anilist_id,
                  g.replaced_by_grab_id,
                  '' AS replaced_by_torrent_name,
                  0 AS replaces_count
           FROM grabbed_torrents g
           LEFT JOIN series s ON s.id = g.series_id
           WHERE g.state = 'failed'
           ORDER BY g.grabbed_at DESC"#,
        title_expr = title_select_expr(title_language),
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_all(db).await?;

    Ok(rows
        .iter()
        .map(|row| {
            let eps_json: String = row.get("episode_numbers");
            let episode_numbers: Vec<i32> = serde_json::from_str(&eps_json).unwrap_or_default();
            GrabbedTorrentWithSeries {
                id: row.get("id"),
                hash: row.get("hash"),
                torrent_name: row.get("torrent_name"),
                series_id: row.get("series_id"),
                episode_numbers,
                state: row.get("state"),
                grabbed_at: row.get("grabbed_at"),
                imported_at: row.get("imported_at"),
                series_title: row.get("series_title"),
                anilist_id: row.get("anilist_id"),
                replaced_by_grab_id: row.get("replaced_by_grab_id"),
                replaced_by_torrent_name: row.get("replaced_by_torrent_name"),
                replaces_count: row.get("replaces_count"),
                failure_reason: row.get("failure_reason"),
            }
        })
        .collect())
}

/// Is this infohash blocklisted for every series? True when a
/// `grabbed_torrents` row for the hash is `failed` for a reason other
/// than a misgrab (see [`is_blocklisted_for`]).
pub async fn is_blocklisted(db: &SqlitePool, hash: &str) -> Result<bool, sqlx::Error> {
    is_blocklisted_for(db, hash, None).await
}

/// Is this infohash blocklisted for `series_id`? A misgrab verdict
/// means "not this series", so its failed row blocks the hash for the
/// series it was grabbed for only; it used to block the release for
/// the series it really is. Every other failure blocks it everywhere.
/// Checked by the interactive file-picker preview endpoint so the
/// modal can render the inline-unblock warning (plan decision #12),
/// and by autobrr.
pub async fn is_blocklisted_for(
    db: &SqlitePool,
    hash: &str,
    series_id: Option<i64>,
) -> Result<bool, sqlx::Error> {
    if hash.is_empty() {
        return Ok(false);
    }
    if super::seed_policy::is_blocked(db, hash).await? {
        return Ok(true);
    }
    let existing: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM grabbed_torrents WHERE hash = ? AND state = 'failed' \
           AND (COALESCE(failure_reason, '') != 'misgrab' OR series_id = ?) LIMIT 1",
    )
    .bind(hash)
    .bind(series_id)
    .fetch_optional(db)
    .await?;
    Ok(existing.is_some())
}

/// Flip every `state='failed'` row that blocks this hash for
/// `series_id` (see [`is_blocklisted_for`]) to `state='replaced'` with
/// a back-pointer to the new grab id. Called by the inline-unblock path
/// in `handlers::grab::grab_confirm` and by the Misgrabs tab's Restore,
/// after `record_grab` writes the fresh pending row. Another series'
/// misgrab row stays: it says the release is not *that* series, which
/// a grab for this one doesn't change, and clearing it let that
/// series' automatic searches grab the release again.
///
/// Using `replaced` (rather than `removed`) preserves the hash→id
/// audit trail: the Downloads page's blocklist view filters on
/// `state='failed'`, and the new pending row's provenance is still
/// walkable through `replaced_by_grab_id`.
pub async fn unblock_by_hash(
    db: &SqlitePool,
    hash: &str,
    replaced_by: i64,
    series_id: Option<i64>,
) -> Result<u64, sqlx::Error> {
    if hash.is_empty() {
        return Ok(0);
    }
    let result = sqlx::query(
        "UPDATE grabbed_torrents \
         SET state = 'replaced', replaced_by_grab_id = ? \
         WHERE hash = ? AND state = 'failed' \
           AND (COALESCE(failure_reason, '') != 'misgrab' OR series_id = ?)",
    )
    .bind(replaced_by)
    .bind(hash)
    .bind(series_id)
    .execute(db)
    .await?;
    Ok(result.rows_affected())
}

/// Mark a grabbed torrent as failed (blocklisted) by matching torrent name and series.
pub async fn mark_failed_by_name(
    db: &SqlitePool,
    series_id: i64,
    torrent_name: &str,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE grabbed_torrents SET state = 'failed' WHERE series_id = ? AND torrent_name = ? AND state IN ('pending', 'imported')",
    )
    .bind(series_id)
    .bind(torrent_name)
    .execute(db)
    .await?;
    Ok(result.rows_affected())
}

/// Find previously imported grabs for a series that cover a given episode.
/// Used by post-processing to identify old torrents to clean up during upgrades.
///
/// Unions two paths so Phase 2 sibling-routed imports get found
/// correctly: (1) legacy path — grab rows where `series_id` is the
/// primary and the episode appears in `grabbed_torrents.episode_numbers`;
/// (2) routes path — grab rows where the series appears in
/// `grabbed_torrent_series` (as a sibling of a batch torrent) and the
/// episode appears in the route row's `episode_numbers`. Without the
/// second path, upgrades for a sibling series would never find the
/// batch import to clean up.
pub async fn find_imported_for_episode(
    db: &SqlitePool,
    series_id: i64,
    episode_number: i32,
) -> Result<Vec<GrabbedTorrent>, sqlx::Error> {
    // Actual ownership can include a new entry without an old route row.
    // Claims remain immutable; returned episodes describe the requested owner.
    let rows = sqlx::query(
        r#"WITH owned AS (
            SELECT g.*, CASE WHEN g.imported_episode_coverage IS NOT NULL THEN
                COALESCE(json_extract(g.imported_episode_coverage, '$."' || ?1 || '"'), '[]')
                ELSE (SELECT json_group_array(value) FROM (
                    SELECT value FROM json_each(g.episode_numbers) WHERE g.series_id = ?1
                    UNION SELECT je.value FROM grabbed_torrent_series r, json_each(r.episode_numbers) je
                    WHERE r.grab_id = g.id AND r.series_id = ?1)) END AS owned_episodes
            FROM grabbed_torrents g WHERE g.state = 'imported'
        ) SELECT id, hash, torrent_name, series_id, owned_episodes AS episode_numbers,
            grabbed_at, COALESCE(is_batch, 0) AS is_batch, download_client_id FROM owned
            WHERE EXISTS(SELECT 1 FROM json_each(owned_episodes) WHERE value = ?2)
            ORDER BY grabbed_at DESC"#,
    )
    .bind(series_id)
    .bind(episode_number)
    .fetch_all(db)
    .await?;

    Ok(rows
        .iter()
        .map(|row| {
            let eps_json: String = row.get("episode_numbers");
            let episode_numbers: Vec<i32> = serde_json::from_str(&eps_json).unwrap_or_default();
            let is_batch_i: i64 = row.get("is_batch");
            GrabbedTorrent {
                verification: row
                    .try_get::<Option<String>, _>("verification")
                    .ok()
                    .flatten(),
                misgrab_action: row
                    .try_get::<Option<String>, _>("misgrab_action")
                    .ok()
                    .flatten(),
                source_url: row
                    .try_get::<Option<String>, _>("source_url")
                    .ok()
                    .flatten()
                    .unwrap_or_default(),
                indexer_id: row.try_get::<Option<i64>, _>("indexer_id").ok().flatten(),
                respect_seed_rules: row
                    .try_get::<i64, _>("respect_seed_rules")
                    .map(|v| v != 0)
                    .unwrap_or(false),
                id: row.get("id"),
                hash: row.get("hash"),
                torrent_name: row.get("torrent_name"),
                series_id: row.get("series_id"),
                episode_numbers,
                state: "imported".to_string(),
                grabbed_at: row.get("grabbed_at"),
                is_batch: is_batch_i != 0,
                download_client_id: row
                    .try_get::<Option<i64>, _>("download_client_id")
                    .ok()
                    .flatten(),
            }
        })
        .collect())
}

/// Same shape as [`find_imported_for_episode`] but for pending rows —
/// the torrent is in qBit but post-processing hasn't imported it yet.
/// Used by the cancel-pending handler to find what to pull out of qBit
/// before marking the row 'removed'.
///
/// `grabbed_torrents.state = 'pending'` is the on-the-wire label for
/// this stage (distinct from `episode_tags.state = 'grabbed'`, which
/// describes the episode's UI state and uses a different vocabulary
/// — yes, it's confusing). Returns both direct single-series grabs
/// and routed multi-series grabs (parent batch whose route targets
/// this series+episode), same UNION shape as the imported variant.
pub async fn find_pending_for_episode(
    db: &SqlitePool,
    series_id: i64,
    episode_number: i32,
) -> Result<Vec<GrabbedTorrent>, sqlx::Error> {
    let rows = sqlx::query(
        r#"SELECT id, hash, torrent_name, series_id, episode_numbers, grabbed_at, is_batch, download_client_id FROM (
             SELECT g.id AS id, g.hash AS hash, g.torrent_name AS torrent_name,
                    g.series_id AS series_id, g.episode_numbers AS episode_numbers,
                    g.grabbed_at AS grabbed_at,
                    COALESCE(g.is_batch, 0) AS is_batch,
                    g.download_client_id AS download_client_id
             FROM grabbed_torrents g, json_each(g.episode_numbers) AS je
             WHERE g.series_id = ? AND je.value = ? AND g.state = 'pending'
             UNION
             SELECT g.id AS id, g.hash AS hash, g.torrent_name AS torrent_name,
                    g.series_id AS series_id, g.episode_numbers AS episode_numbers,
                    g.grabbed_at AS grabbed_at,
                    COALESCE(g.is_batch, 0) AS is_batch,
                    g.download_client_id AS download_client_id
             FROM grabbed_torrents g
             JOIN grabbed_torrent_series r ON r.grab_id = g.id
             , json_each(r.episode_numbers) AS je
             WHERE r.series_id = ? AND je.value = ? AND g.state = 'pending'
           )
           ORDER BY grabbed_at DESC"#,
    )
    .bind(series_id)
    .bind(episode_number)
    .bind(series_id)
    .bind(episode_number)
    .fetch_all(db)
    .await?;

    Ok(rows
        .iter()
        .map(|row| {
            let eps_json: String = row.get("episode_numbers");
            let episode_numbers: Vec<i32> = serde_json::from_str(&eps_json).unwrap_or_default();
            let is_batch_i: i64 = row.get("is_batch");
            GrabbedTorrent {
                verification: row
                    .try_get::<Option<String>, _>("verification")
                    .ok()
                    .flatten(),
                misgrab_action: row
                    .try_get::<Option<String>, _>("misgrab_action")
                    .ok()
                    .flatten(),
                source_url: row
                    .try_get::<Option<String>, _>("source_url")
                    .ok()
                    .flatten()
                    .unwrap_or_default(),
                indexer_id: row.try_get::<Option<i64>, _>("indexer_id").ok().flatten(),
                respect_seed_rules: row
                    .try_get::<i64, _>("respect_seed_rules")
                    .map(|v| v != 0)
                    .unwrap_or(false),
                id: row.get("id"),
                hash: row.get("hash"),
                torrent_name: row.get("torrent_name"),
                series_id: row.get("series_id"),
                episode_numbers,
                state: "pending".to_string(),
                grabbed_at: row.get("grabbed_at"),
                is_batch: is_batch_i != 0,
                download_client_id: row
                    .try_get::<Option<i64>, _>("download_client_id")
                    .ok()
                    .flatten(),
            }
        })
        .collect())
}

/// Bulk variant for post-processing's library scan: fetch every
/// imported grab covering this series in one round-trip, including
/// grabs that reach the series via the sibling-routes path. Returns
/// `(torrent_name, episode_numbers)` for each, sorted most-recent
/// first by `grabbed_at`.
///
/// scan_library_for_unclassified used to do *two* per-file queries
/// (`find_imported_for_episode` + a fallback `most_recent_…`) per
/// disk file inside a held POST_PROC_LOCK. For a 100-series, 24-ep
/// library that's ~4800 sequential round-trips per pass. With this
/// helper the caller pre-builds an in-memory map per series and the
/// per-file path is lock-free dictionary lookups.
///
/// `UNION ALL` (not `UNION`) because dedup falls naturally out of the
/// caller's `entry().or_insert_with()` first-write-wins semantics; we
/// don't pay for SQLite's UNION-side sort/hash.
pub async fn imported_grabs_for_series(
    db: &SqlitePool,
    series_id: i64,
) -> Result<Vec<(String, Vec<i32>)>, sqlx::Error> {
    let rows = sqlx::query(
        r#"WITH owned AS (
            SELECT g.torrent_name, g.grabbed_at,
                CASE WHEN g.imported_episode_coverage IS NOT NULL THEN
                COALESCE(json_extract(g.imported_episode_coverage, '$."' || ?1 || '"'), '[]')
                ELSE (SELECT json_group_array(value) FROM (
                    SELECT value FROM json_each(g.episode_numbers) WHERE g.series_id = ?1
                    UNION SELECT je.value FROM grabbed_torrent_series r, json_each(r.episode_numbers) je
                    WHERE r.grab_id = g.id AND r.series_id = ?1)) END AS episode_numbers
            FROM grabbed_torrents g WHERE g.state = 'imported'
        ) SELECT torrent_name, episode_numbers, grabbed_at FROM owned
          WHERE json_array_length(episode_numbers) > 0 ORDER BY grabbed_at DESC"#,
    )
    .bind(series_id)
    .fetch_all(db)
    .await?;

    Ok(rows
        .iter()
        .map(|row| {
            let torrent_name: String = row.get("torrent_name");
            let eps_json: String = row.get("episode_numbers");
            let episode_numbers: Vec<i32> = serde_json::from_str(&eps_json).unwrap_or_default();
            (torrent_name, episode_numbers)
        })
        .collect())
}

/// Remove a grabbed torrent record entirely.
pub async fn remove(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM grabbed_torrents WHERE id = ?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Whether deleting `hash` (series `series_id`'s grab `grab_id`) from
/// the client would take another series' download with it: another
/// series has a live grab with that hash (this series' grab was
/// cancelled and the release re-grabbed there), or the grab is a batch
/// that also routes files to another series. A lookup error counts as
/// "in use", so in doubt the data stays.
///
/// Live is `pending` / `imported`, the states the partial unique index
/// on `hash` covers. A failed, removed or replaced row is a grab that
/// is over (an old misgrab of this release for another series, say),
/// and counting it left this series' own download in the client.
pub async fn hash_in_use_elsewhere(
    db: &SqlitePool,
    hash: &str,
    series_id: i64,
    grab_id: i64,
) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT EXISTS(SELECT 1 FROM grabbed_torrents \
                        WHERE hash = ? COLLATE NOCASE AND series_id != ? \
                          AND state IN ('pending', 'imported')) \
             OR EXISTS(SELECT 1 FROM grabbed_torrent_series \
                        WHERE grab_id = ? AND series_id != ?)",
    )
    .bind(hash)
    .bind(series_id)
    .bind(grab_id)
    .bind(series_id)
    .fetch_one(db)
    .await
    .map_or(true, |in_use| in_use != 0)
}

/// Return every (id, hash) pair currently associated with `series_id`,
/// regardless of state. Used by the "remove series" handler so we can
/// stop seeding and tell qBittorrent to drop the data when the user
/// removes a series from the library — without this, qBit keeps holding
/// torrent state for a series Ryokan has already forgotten about.
pub async fn get_all_for_series(
    db: &SqlitePool,
    series_id: i64,
) -> Result<Vec<(i64, String, Option<i64>)>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, hash, download_client_id FROM grabbed_torrents WHERE series_id = ?",
    )
    .bind(series_id)
    .fetch_all(db)
    .await?;

    Ok(rows
        .iter()
        .map(|row| {
            let id: i64 = row.get("id");
            let hash: String = row.get("hash");
            let dc_id: Option<i64> = row.try_get("download_client_id").unwrap_or(None);
            (id, hash, dc_id)
        })
        .collect())
}

/// Delete every grabbed_torrents row for a series in one query. Called
/// after the per-torrent qBit delete pass during series removal so the
/// table doesn't accumulate stale rows pointing at hashes qBit no longer
/// knows about.
pub async fn delete_all_for_series(db: &SqlitePool, series_id: i64) -> Result<u64, sqlx::Error> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    crate::services::receive_only::cancel_for_series(&mut tx, series_id).await?;
    let result = sqlx::query("DELETE FROM grabbed_torrents WHERE series_id = ?")
        .bind(series_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(result.rows_affected())
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct GrabbedTorrentWithSeries {
    pub id: i64,
    pub hash: String,
    pub torrent_name: String,
    pub series_id: i64,
    pub episode_numbers: Vec<i32>,
    pub state: String,
    pub grabbed_at: String,
    pub imported_at: Option<String>,
    pub series_title: String,
    pub anilist_id: i64,
    /// When `state = 'replaced'`, the id of the grab that superseded
    /// this one (upgrade-driven replacement from post-processing).
    /// `None` for any other state and for replaced rows written before
    /// the column was introduced.
    pub replaced_by_grab_id: Option<i64>,
    /// Title of the grab referenced by `replaced_by_grab_id`, resolved
    /// via a LEFT JOIN at query time so the UI can render a "replaced
    /// by <release>" tooltip without a second round-trip. Empty when
    /// the pointer is NULL or dangles.
    pub replaced_by_torrent_name: String,
    /// Count of rows that carry `replaced_by_grab_id = this.id` — i.e.
    /// how many prior grabs this one superseded. Drives the
    /// "superseded N grabs" note on the replacing row. Zero for the
    /// common case.
    pub replaces_count: i64,
    /// Why a `failed` row is on the blocklist: `misgrab`,
    /// `import_stalled`, `client_error` (the download client reported
    /// the item failed), or empty for an import failure that recorded
    /// no reason.
    pub failure_reason: String,
}

impl GrabbedTorrentWithSeries {
    /// Server-rendered short-form humanized `grabbed_at` for the
    /// Downloads → History + Blocklist timestamp columns. Mirrors the
    /// JS renderer in `static/js/base.js` exactly so the 30s tick
    /// produces the same string (idempotent textContent assignment,
    /// no paint). Pre-rendering eliminates the boost-nav flash where
    /// the raw "2026-05-04 12:34:56" briefly showed before JS replaced
    /// it with "5h ago" — and the column-width snap that followed
    /// (table-layout: auto sized to the longer hidden text). See
    /// `services::relative_time` for the full rationale.
    pub fn grabbed_at_relative(&self) -> String {
        crate::services::relative_time::humanize_sqlite_short_now(&self.grabbed_at)
    }

    /// Label for the Blocklist tab's reason tag; empty when the row
    /// carries no reason. Unknown reasons show as stored.
    pub fn failure_reason_label(&self) -> &str {
        match self.failure_reason.as_str() {
            "misgrab" => "Misgrab",
            crate::services::post_processing::IMPORT_STALLED_REASON => "Import stalled",
            stalled::REASON => "Download stalled",
            excluded_archive::REASON => "Only excluded archives",
            crate::services::redownload::CLIENT_ERROR_REASON => "Download failed",
            crate::services::post_processing::REQUIREMENTS_REJECTED_REASON => {
                "Media requirements not met"
            }
            other => other,
        }
    }
}

#[cfg(test)]
mod tests;

// ── Misgrab guardrails ───────────────────────────────────────────────

/// What the file-list check saw, stored as JSON in
/// `grabbed_torrents.verification_detail` and shown on the Misgrabs tab.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct VerificationDetail {
    /// A sample of the media file names (at most a handful).
    #[serde(default)]
    pub files: Vec<String>,
    /// How many media files the list held in total, so the tab can say
    /// "24 files, first 5 shown" instead of counting the sample.
    #[serde(default)]
    pub file_count: usize,
    /// The file that matched an alias, when one did.
    #[serde(default)]
    pub matched: Option<String>,
    /// One-line reason for the verdict.
    #[serde(default)]
    pub reason: String,
    /// Advisory notes (for example a season mismatch that did not
    /// change the verdict).
    #[serde(default)]
    pub notes: Vec<String>,
}

const GRAB_COLS: &str = "id, hash, torrent_name, series_id, episode_numbers, state, grabbed_at, \
     COALESCE(is_batch, 0) AS is_batch, download_client_id, verification, misgrab_action, \
     COALESCE(source_url, '') AS source_url, indexer_id, COALESCE(respect_seed_rules, 0) AS respect_seed_rules";

fn row_to_grab(row: &sqlx::sqlite::SqliteRow) -> GrabbedTorrent {
    let eps_json: String = row.get("episode_numbers");
    let episode_numbers: Vec<i32> = serde_json::from_str(&eps_json).unwrap_or_default();
    let is_batch_i: i64 = row.get("is_batch");
    GrabbedTorrent {
        id: row.get("id"),
        hash: row.get("hash"),
        torrent_name: row.get("torrent_name"),
        series_id: row.get("series_id"),
        episode_numbers,
        state: row.get("state"),
        grabbed_at: row.get("grabbed_at"),
        is_batch: is_batch_i != 0,
        download_client_id: row
            .try_get::<Option<i64>, _>("download_client_id")
            .ok()
            .flatten(),
        verification: row
            .try_get::<Option<String>, _>("verification")
            .ok()
            .flatten(),
        misgrab_action: row
            .try_get::<Option<String>, _>("misgrab_action")
            .ok()
            .flatten(),
        source_url: row.try_get::<String, _>("source_url").unwrap_or_default(),
        indexer_id: row.try_get::<Option<i64>, _>("indexer_id").ok().flatten(),
        respect_seed_rules: row
            .try_get::<i64, _>("respect_seed_rules")
            .map(|v| v != 0)
            .unwrap_or(false),
    }
}

pub async fn get_by_id(db: &SqlitePool, id: i64) -> Result<Option<GrabbedTorrent>, sqlx::Error> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {GRAB_COLS} FROM grabbed_torrents WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(row.as_ref().map(row_to_grab))
}

pub(crate) async fn get_unreviewed_grab(
    db: &SqlitePool,
    id: i64,
) -> Result<Option<GrabbedTorrent>, sqlx::Error> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {GRAB_COLS} FROM grabbed_torrents WHERE id = ? AND reviewed_at IS NULL"
    )))
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(row.as_ref().map(row_to_grab))
}

/// Record the file-list verdict once. Returns false when the row was
/// already stamped (a grab-time spawn and the sweep can race; the first
/// writer wins and the verdict never flips on its own).
pub async fn stamp_verification(
    db: &SqlitePool,
    id: i64,
    verdict: &str,
    detail_json: &str,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE grabbed_torrents \
         SET verification = ?, verified_at = CURRENT_TIMESTAMP, verification_detail = ? \
         WHERE id = ? AND verification IS NULL",
    )
    .bind(verdict)
    .bind(detail_json)
    .bind(id)
    .execute(db)
    .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn get_verification_detail(db: &SqlitePool, id: i64) -> VerificationDetail {
    sqlx::query_scalar::<_, String>(
        "SELECT COALESCE(verification_detail, '') FROM grabbed_torrents WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .and_then(|json| serde_json::from_str(&json).ok())
    .unwrap_or_default()
}

pub async fn get_verification(db: &SqlitePool, id: i64) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>(
        "SELECT verification FROM grabbed_torrents WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .flatten()
}

/// True when any row for the hash was whitelisted by Restore, so a
/// re-added torrent (a new row) is never flagged again.
pub async fn is_whitelisted_hash(db: &SqlitePool, hash: &str) -> bool {
    if hash.is_empty() {
        return false;
    }
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM grabbed_torrents WHERE hash = ? AND verification = 'whitelisted'",
    )
    .bind(hash)
    .fetch_one(db)
    .await
    .map(|n| n > 0)
    .unwrap_or(false)
}

/// Whitelist every row for the hash: the user said the release is
/// `series_id`'s. Another series' misgrab verdict is left as it is
/// (see [`unblock_by_hash`]), so it stays on the Misgrabs tab.
pub async fn whitelist_by_hash(
    db: &SqlitePool,
    hash: &str,
    series_id: Option<i64>,
) -> Result<u64, sqlx::Error> {
    if hash.is_empty() {
        return Ok(0);
    }
    let result = sqlx::query(
        "UPDATE grabbed_torrents \
         SET verification = 'whitelisted', reviewed_at = CURRENT_TIMESTAMP \
         WHERE hash = ? AND (COALESCE(verification, '') != 'misgrab' OR series_id = ?)",
    )
    .bind(hash)
    .bind(series_id)
    .execute(db)
    .await?;
    Ok(result.rows_affected())
}

/// Pending grabs whose file list has not been checked yet, old enough
/// that the grab-time spawn has had its chance.
pub async fn list_unverified_pending(
    db: &SqlitePool,
    min_age_secs: i64,
) -> Result<Vec<GrabbedTorrent>, sqlx::Error> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {GRAB_COLS} FROM grabbed_torrents \
         WHERE state = 'pending' AND verification IS NULL AND library_migration_bridge IS NULL AND hash != '' \
           AND grabbed_at <= datetime('now', ? || ' seconds') \
         ORDER BY grabbed_at ASC"
    )))
    .bind(format!("-{min_age_secs}"))
    .fetch_all(db)
    .await?;
    Ok(rows.iter().map(row_to_grab).collect())
}

/// Misgrabs the sweep has not acted on yet.
pub async fn list_unhandled_misgrabs(db: &SqlitePool) -> Result<Vec<GrabbedTorrent>, sqlx::Error> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {GRAB_COLS} FROM grabbed_torrents \
         WHERE verification = 'misgrab' AND misgrab_action IS NULL \
         ORDER BY verified_at ASC"
    )))
    .fetch_all(db)
    .await?;
    Ok(rows.iter().map(row_to_grab).collect())
}

/// Blocklist every active row for the hash (the grab and any sibling
/// rows auto-expand wrote) with a reason the Downloads page can show.
pub async fn mark_failed_by_hash_with_reason(
    db: &SqlitePool,
    hash: &str,
    reason: &str,
) -> Result<u64, sqlx::Error> {
    if hash.is_empty() {
        return Ok(0);
    }
    let result = sqlx::query(
        "UPDATE grabbed_torrents SET state = 'failed', failure_reason = ? \
         WHERE hash = ? AND state IN ('pending', 'imported')",
    )
    .bind(reason)
    .bind(hash)
    .execute(db)
    .await?;
    Ok(result.rows_affected())
}

pub async fn set_misgrab_action(db: &SqlitePool, id: i64, action: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET misgrab_action = ? WHERE id = ?")
        .bind(action)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn mark_misgrab_reviewed(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET reviewed_at = CURRENT_TIMESTAMP WHERE id = ?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn set_source_url(db: &SqlitePool, id: i64, url: &str) -> Result<(), sqlx::Error> {
    let changed = sqlx::query("UPDATE grabbed_torrents SET source_url = ?1 WHERE id = ?2 AND (library_migration_bridge IS NULL OR source_url = ?1)")
        .bind(url).bind(id).execute(db).await?.rows_affected();
    if changed == 0 {
        return Err(sqlx::Error::Decode(
            "Episode mapping: a reviewed source URL cannot be changed by a late setter".into(),
        ));
    }
    Ok(())
}

/// Blocklist check by hash (any series, except a misgrab's, which is
/// this series only: see [`is_blocklisted_for`]) or by exact release
/// title for this series. The failed row written by a misgrab, an
/// import failure, or the user's "mark failed" is the blocklist entry.
pub async fn is_blocklisted_release(
    db: &SqlitePool,
    series_id: i64,
    hash: &str,
    title: &str,
) -> bool {
    is_blocklisted_source(db, series_id, hash, title, Protocol::Unknown).await
}

#[derive(sqlx::FromRow)]
struct FailedTitle {
    torrent_name: String,
    hash: String,
    download_client_id: Option<i64>,
    client_kind: Option<String>,
    indexer_kind: Option<String>,
    client_error_only: bool,
}

impl FailedTitle {
    fn usenet_transfer_failed(&self) -> bool {
        self.client_error_only
            && Protocol::recorded_job(
                self.download_client_id,
                self.client_kind.as_deref(),
                self.indexer_kind.as_deref(),
                &self.hash,
            ) == Some(Protocol::Usenet)
    }
}

// The title list and the final dispatch recheck read the same failed receipts.
// A confirmed Usenet transfer error says nothing about the contents of a torrent.
async fn failed_titles(
    db: &SqlitePool,
    series_id: Option<i64>,
    anilist_id: Option<i64>,
    title: Option<&str>,
) -> Result<Vec<FailedTitle>, sqlx::Error> {
    sqlx::query_as(
        "SELECT g.torrent_name,g.hash,g.download_client_id,c.kind AS client_kind,i.kind AS indexer_kind,
         (COALESCE(g.failure_reason,'')=?4 AND g.reviewed_at IS NULL AND g.replacement_episode IS NULL
          AND COALESCE(g.verification,'')!='misgrab') AS client_error_only
         FROM grabbed_torrents g LEFT JOIN download_clients c ON c.id=g.download_client_id LEFT JOIN indexers i ON i.id=g.indexer_id
         WHERE g.series_id=COALESCE(?1,(SELECT id FROM series WHERE anilist_id=?2)) AND g.state='failed'
         AND g.torrent_name!='' AND (?3 IS NULL OR g.torrent_name = ?3 COLLATE NOCASE)
         AND COALESCE(g.failure_reason,'') NOT IN (?5,?6,?7)",
    ).bind(series_id).bind(anilist_id).bind(title).bind(crate::services::redownload::CLIENT_ERROR_REASON)
    .bind(stalled::REASON).bind(RECEIVE_REJECTED).bind(excluded_archive::REASON).fetch_all(db).await
}

fn independent_torrent(protocol: Protocol, hash: &str) -> bool {
    protocol == Protocol::Torrent
        && crate::services::download_client::normalize_info_hash(hash).is_some()
}

pub(crate) async fn is_blocklisted_source(
    db: &SqlitePool,
    series_id: i64,
    hash: &str,
    title: &str,
    protocol: Protocol,
) -> bool {
    let normalized = crate::services::download_client::normalize_info_hash(hash);
    let hash = normalized.as_deref().unwrap_or(hash);
    if is_blocklisted_for(db, hash, Some(series_id))
        .await
        .unwrap_or(true)
    {
        return true;
    }
    if title.is_empty() {
        return false;
    }
    let torrent = protocol == Protocol::Torrent && normalized.is_some();
    failed_titles(db, Some(series_id), None, Some(title))
        .await
        .map(|rows| {
            rows.iter()
                .any(|row| !torrent || !row.usenet_transfer_failed())
        })
        .unwrap_or(true)
}

/// One read of the blocklist for a whole search: every failed hash, plus
/// the failed release titles of the series being searched.
#[derive(Debug, Default, Clone)]
pub struct BlocklistSnapshot {
    pub hashes: std::collections::HashSet<String>,
    pub titles: std::collections::HashSet<String>,
    usenet_transfer_titles: std::collections::HashSet<String>,
    unavailable: bool,
}

impl BlocklistSnapshot {
    pub fn rejects(&self, hash: &str, title: &str) -> bool {
        self.rejects_source(hash, title, Protocol::Unknown)
    }

    pub(crate) fn rejects_source(&self, hash: &str, title: &str, protocol: Protocol) -> bool {
        let title = title.to_lowercase();
        self.unavailable
            || (!hash.is_empty() && self.hashes.contains(&hash.trim().to_ascii_lowercase()))
            || self.titles.contains(&title)
            || (self.usenet_transfer_titles.contains(&title)
                && !independent_torrent(protocol, hash))
    }

    pub fn is_empty(&self) -> bool {
        !self.unavailable
            && self.hashes.is_empty()
            && self.titles.is_empty()
            && self.usenet_transfer_titles.is_empty()
    }
}

pub async fn blocklist_snapshot(db: &SqlitePool, anilist_id: i64) -> BlocklistSnapshot {
    let mut snapshot = BlocklistSnapshot::default();
    match sqlx::query_scalar::<_, String>("SELECT hash FROM torrent_seed_reviews WHERE blocked_at IS NOT NULL AND unblocked_at IS NULL")
        .fetch_all(db).await {
        Ok(hashes) => snapshot.hashes.extend(hashes.into_iter().map(|h|h.to_ascii_lowercase())),
        Err(_) => snapshot.unavailable = true,
    }
    // Two indexed reads instead of one joined scan: failed hashes come
    // off `idx_grabbed_torrents_state`, and the titles only for the
    // series being searched through the partial
    // `(series_id, torrent_name) WHERE state = 'failed'` index.
    // A misgrab's hash counts only for the series it was misgrabbed for.
    if let Ok(hashes) = sqlx::query_scalar::<_, String>(
        "SELECT DISTINCT hash FROM grabbed_torrents WHERE state = 'failed' AND hash != '' \
           AND (COALESCE(failure_reason, '') != 'misgrab' \
                OR series_id IN (SELECT id FROM series WHERE anilist_id = ?))",
    )
    .bind(anilist_id)
    .fetch_all(db)
    .await
    {
        snapshot
            .hashes
            .extend(hashes.into_iter().map(|h| h.to_ascii_lowercase()));
    } else {
        snapshot.unavailable = true;
    }
    match failed_titles(db, None, Some(anilist_id), None).await {
        Ok(rows) => {
            for row in rows {
                let titles = if row.usenet_transfer_failed() {
                    &mut snapshot.usenet_transfer_titles
                } else {
                    &mut snapshot.titles
                };
                titles.insert(row.torrent_name.to_lowercase());
            }
        }
        Err(_) => snapshot.unavailable = true,
    }
    snapshot
}

/// Failed grabs of a series *grabbed* within the last `hours`: the
/// loop breaker for the automatic re-search after a failed download.
/// Windowed on the grab time on purpose: the loop it breaks is a run
/// of quick re-grabs that keep failing, and each re-grab is a fresh
/// row; one old download that fails after days is a single failure.
pub async fn count_recent_failed(
    db: &SqlitePool,
    series_id: i64,
    hours: i64,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM grabbed_torrents \
         WHERE series_id = ? AND state = 'failed' \
           AND grabbed_at >= datetime('now', ? || ' hours') AND COALESCE(failure_reason,'')!=?",
    )
    .bind(series_id)
    .bind(format!("-{hours}"))
    .bind(stalled::REASON)
    .fetch_one(db)
    .await
}

/// Misgrabs detected for the series within the window; the re-search
/// loop breaker.
pub async fn count_recent_misgrabs(db: &SqlitePool, series_id: i64, hours: i64) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM grabbed_torrents \
         WHERE series_id = ? AND verification = 'misgrab' \
           AND verified_at >= datetime('now', ? || ' hours')",
    )
    .bind(series_id)
    .bind(format!("-{hours}"))
    .fetch_one(db)
    .await
    .unwrap_or(0)
}

/// A row on the System > Misgrabs tab.
#[derive(Debug, Clone, serde::Serialize)]
pub struct MisgrabEntry {
    pub id: i64,
    pub hash: String,
    pub torrent_name: String,
    pub series_id: i64,
    pub anilist_id: i64,
    pub series_title: String,
    pub cover_url: String,
    pub episode_numbers: Vec<i32>,
    pub state: String,
    pub misgrab_action: String,
    pub verified_at: String,
    pub files_sample: Vec<String>,
    /// Total media files in the release (0 for rows stamped before the
    /// count was recorded; the template then falls back to the sample).
    pub file_count: usize,
    pub notes: Vec<String>,
}

impl MisgrabEntry {
    /// Total media files, falling back to the sample size for rows
    /// written before the count existed.
    pub fn total_files(&self) -> usize {
        self.file_count.max(self.files_sample.len())
    }

    /// True when the sample does not show every file.
    pub fn files_truncated(&self) -> bool {
        self.total_files() > self.files_sample.len()
    }

    /// Human wording for the Status column.
    pub fn status_label(&self) -> &'static str {
        match self.misgrab_action.as_str() {
            "removed" => "Removed and blocklisted",
            "removed_no_delete" => "Removed, kept seeding",
            "flagged" => "Held in client, not imported",
            _ => "Detected, action pending",
        }
    }
}

/// Detected misgrabs the user has not restored or dismissed.
pub async fn list_misgrabs(
    db: &SqlitePool,
    title_language: &str,
) -> Result<Vec<MisgrabEntry>, sqlx::Error> {
    list_misgrabs_matching(db, title_language, false, None).await
}

/// Keep cases that still require a user decision. Remediated misgrabs remain
/// in the diagnostic history even when the sweep marked them as unreviewed.
pub(crate) async fn list_held_misgrabs(
    db: &SqlitePool,
    title_language: &str,
    id: Option<i64>,
) -> Result<Vec<MisgrabEntry>, sqlx::Error> {
    list_misgrabs_matching(db, title_language, true, id).await
}

const UNREVIEWED_MISGRAB: &str = "g.verification = 'misgrab' AND g.reviewed_at IS NULL";
const HELD_MISGRAB: &str =
    "g.state = 'pending' AND g.misgrab_action = 'flagged' AND g.hash != '' AND s.id IS NOT NULL";

/// A routed pack owns its selected episode slots through its routes, in place of its parent.
pub(crate) async fn pending_library_slots(
    db: &SqlitePool,
) -> Result<Vec<(i64, i32, bool)>, sqlx::Error> {
    sqlx::query_as(
        "WITH owned AS (
           SELECT g.series_id, g.episode_numbers, g.verification FROM grabbed_torrents g
           WHERE g.state='pending' AND NOT EXISTS (SELECT 1 FROM grabbed_torrent_series r WHERE r.grab_id=g.id)
           UNION ALL
           SELECT r.series_id, r.episode_numbers, g.verification FROM grabbed_torrents g
           JOIN grabbed_torrent_series r ON r.grab_id=g.id WHERE g.state='pending'
         ) SELECT DISTINCT series_id, e.value, coalesce(verification='misgrab', 0) FROM owned
           JOIN json_each(CASE WHEN json_valid(episode_numbers) THEN episode_numbers ELSE '[]' END) e
           WHERE e.type='integer' AND e.value>0"
    ).fetch_all(db).await
}

/// The queue badge and library need only the case identity and download name.
pub(crate) async fn held_case_ids(db: &SqlitePool) -> Result<Vec<(i64, i64, String)>, sqlx::Error> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT g.id, g.series_id, g.torrent_name FROM grabbed_torrents g
         JOIN series s ON s.id = g.series_id WHERE {UNREVIEWED_MISGRAB} AND {HELD_MISGRAB}
         ORDER BY g.verified_at DESC, g.id DESC"
    )))
    .fetch_all(db)
    .await
}

async fn list_misgrabs_matching(
    db: &SqlitePool,
    title_language: &str,
    held_only: bool,
    id: Option<i64>,
) -> Result<Vec<MisgrabEntry>, sqlx::Error> {
    let sql = format!(
        r#"SELECT g.id, g.hash, g.torrent_name, g.series_id, g.episode_numbers, g.state,
                  COALESCE(g.misgrab_action, '') AS misgrab_action,
                  COALESCE(g.verified_at, '') AS verified_at,
                  COALESCE(g.verification_detail, '') AS verification_detail,
                  {title_expr},
                  COALESCE(s.anilist_id, 0) AS anilist_id,
                  COALESCE(s.cover_url, '') AS cover_url
           FROM grabbed_torrents g
           LEFT JOIN series s ON s.id = g.series_id
           WHERE {UNREVIEWED_MISGRAB}
             AND (NOT ?1 OR ({HELD_MISGRAB}))
             AND (?2 IS NULL OR g.id = ?2)
           ORDER BY g.verified_at DESC, g.id DESC"#,
        title_expr = title_select_expr(title_language),
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(held_only)
        .bind(id)
        .fetch_all(db)
        .await?;
    Ok(rows
        .iter()
        .map(|row| {
            let eps_json: String = row.get("episode_numbers");
            let detail_json: String = row.get("verification_detail");
            let detail: VerificationDetail = serde_json::from_str(&detail_json).unwrap_or_default();
            MisgrabEntry {
                id: row.get("id"),
                hash: row.get("hash"),
                torrent_name: row.get("torrent_name"),
                series_id: row.get("series_id"),
                anilist_id: row.get("anilist_id"),
                series_title: row.get("series_title"),
                cover_url: row.get("cover_url"),
                episode_numbers: serde_json::from_str(&eps_json).unwrap_or_default(),
                state: row.get("state"),
                misgrab_action: row.get("misgrab_action"),
                verified_at: row.get("verified_at"),
                files_sample: detail.files,
                file_count: detail.file_count,
                notes: detail.notes,
            }
        })
        .collect())
}
