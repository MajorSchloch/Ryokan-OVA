//! Reject a private upgrade early only after independently authenticating a
//! selected video header and receiving an exact, stopped, zero-upload receipt.
//! A header never establishes acceptable media, completion or import coverage.
mod matroska;
mod pieces;

use super::*;
use crate::{
    models::config,
    services::{source::Resolution, upgrade},
};
use media_requirements::Policy;
use std::fs::File;

const HINT: &str = "header-pause.json";
const ACK: &str = "header-paused.json";
const PARKED: &str = "parked-request.json";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Paused {
    request: Request,
    uploaded_bytes: u64,
}

struct Evidence {
    ep: i32,
    dimensions: (u32, u32),
    prefix: Vec<u8>,
}

fn absent(dir: &Path, name: &str) -> bool {
    fs::symlink_metadata(dir.join(name)).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

fn paused(dir: &Path, request: &Request) -> Result<File, String> {
    let lock = File::open(dir).map_err(|e| e.to_string())?;
    lock.try_lock()
        .map_err(|_| "Waiting for the receiver to finish pausing")?;
    let ack: Paused =
        serde_json::from_slice(&read_metadata_file(&dir.join(ACK), 2 * RECEIPT_LIMIT)?)
            .map_err(|e| e.to_string())?;
    if ack.uploaded_bytes != 0
        || &ack.request != request
        || read_metadata_file(&dir.join(HINT), RECEIPT_LIMIT)?
            != serde_json::to_vec(request).map_err(|e| e.to_string())?
    {
        return Err("The receiver did not confirm the exact selection and zero upload".into());
    }
    Ok(lock)
}

fn evidence(
    dir: &Path,
    proof: &BoundSourceProof,
    source: &[u8],
    request: &Request,
    policy: &Policy,
    expected: Option<i32>,
) -> Option<Evidence> {
    let pack = torrent_file::v1_pack(source, &request.info_hash)?;
    let mut budget = pieces::BUDGET;
    let base = dir.join("staging");
    // Give every file a turn within a fixed I/O budget. Use the hint's
    // timestamp to repeat that turn once the worker has released its lock.
    // Retry validation requests the exact recorded episode regardless of order.
    let time = fs::symlink_metadata(dir.join(HINT))
        .and_then(|m| m.modified())
        .unwrap_or_else(|_| std::time::SystemTime::now())
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let count = request.files.len();
    let start = (time.as_secs() / 60) as usize % count.max(1);
    for selected in request.files.iter().cycle().skip(start).take(count) {
        let binding = proof
            .selected_files
            .iter()
            .find(|f| f.name == selected.name)?;
        let ep = binding.target_first;
        if binding.target_last != ep || expected.is_some_and(|wanted| wanted != ep) {
            continue;
        }
        let Some(prefix) = pieces::verified_prefix(&pack, &base, selected.index, &mut budget)
        else {
            continue;
        };
        let Some((w, h)) = matroska::dimensions(&prefix) else {
            continue;
        };
        let resolution = Resolution::from_observed_dimensions(w, h);
        if resolution != Resolution::Unknown && resolution.rank() < policy.target_resolution.rank()
        {
            return Some(Evidence {
                ep,
                dimensions: (w, h),
                prefix,
            });
        }
    }
    None
}

struct Inspection {
    lock: Option<File>,
    failure: Option<Evidence>,
    request: Request,
}

async fn inspect(
    key: &str,
    proof: &BoundSourceProof,
    cfg: &Config,
    parked_ep: Option<i32>,
) -> Result<Inspection, String> {
    let dir = receive_only::job_path(key)?;
    let policy = Policy::from_config(cfg);
    let enabled = upgrade::rotation::enabled(cfg) && policy.valid();
    let (key, proof) = (key.to_owned(), proof.clone());
    let mut result = tokio::task::spawn_blocking(move || {
        checked_path(&dir)?;
        let parked = parked_ep.is_some();
        let name = if parked { PARKED } else { "request.json" };
        let (source, request) = bound_request(&key, &proof, &dir, name)?;
        let lock = if parked || !absent(&dir, ACK) {
            Some(paused(&dir, &request)?)
        } else {
            None
        };
        if (parked && !absent(&dir, "request.json"))
            || !proof.origin()?.is_automatic()
            || ["cancelled", "result.json", "error.json", "output"]
                .iter()
                .any(|name| !absent(&dir, name))
            || turn::validated_progress(&dir, &request)?.checked == 0
        {
            return Err(
                "Receive-only header check requires an unchanged partial transfer".to_string(),
            );
        }
        let failure = if enabled && (lock.is_some() || absent(&dir, HINT)) {
            evidence(&dir, &proof, &source, &request, &policy, parked_ep)
        } else {
            None
        };
        Ok(Inspection {
            lock,
            failure,
            request,
        })
    })
    .await
    .map_err(|e| e.to_string())??;
    if let Some(bad) = &result.failure
        && !matroska::confirmed(&bad.prefix, bad.dimensions).await
    {
        result.failure = None;
    }
    Ok(result)
}

async fn effective(db: &sqlx::SqlitePool, sid: i64) -> Result<Config, String> {
    let cfg = config::get_config(db)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("Missing settings")?;
    language_preferences::effective_config(db, &cfg, sid).await
}

pub(super) async fn check(
    state: &AppState,
    grab: &GrabbedTorrent,
    mapping: &ReleaseMapping,
    proof: &BoundSourceProof,
    dir: &Path,
) -> Result<Option<String>, String> {
    if !dir.join("progress.json").exists() || proof.episodes() != grab.episode_numbers {
        return Ok(None);
    }
    let cfg = effective(&state.db, grab.series_id).await?;
    let pending = !absent(dir, HINT) || !absent(dir, ACK);
    if !pending && !upgrade::rotation::enabled(&cfg) {
        return Ok(None);
    }
    let inspection = match inspect(&grab.hash, proof, &cfg, None).await {
        Ok(value) => value,
        Err(_) if !pending => return Ok(None),
        Err(e) => return Err(e),
    };
    let Some(lock) = inspection.lock else {
        if inspection.failure.is_some() {
            receive_only::install(
                &dir.join(HINT),
                &serde_json::to_vec(&inspection.request).map_err(|e| e.to_string())?,
            )?;
        } else if !pending {
            return Ok(None);
        }
        return Ok(Some(
            "Low video resolution detected. Waiting for the receiver to confirm a safe pause."
                .into(),
        ));
    };
    let _settings = crate::handlers::settings::CONFIG_WRITE_LOCK.lock().await;
    let current = effective(&state.db, grab.series_id).await?;
    let policy = Policy::from_config(&current);
    let Some(bad) = inspection
        .failure
        .filter(|_| upgrade::rotation::enabled(&current) && policy == Policy::from_config(&cfg))
    else {
        // A changed target or inconclusive second read must leave this job
        // eligible for ordinary completion. The worker rechecks saved pieces.
        for marker in [ACK, HINT] {
            fs::remove_file(dir.join(marker)).map_err(|e| e.to_string())?;
        }
        return Ok(None);
    };
    let (w, h) = bad.dimensions;
    let reason = format!(
        "E{:02} has a verified {w}×{h} video header, below the {} target. Installed files and partial data kept.",
        bad.ep,
        policy.target_resolution.as_str()
    );
    reject(&state.db, grab, mapping, bad.ep, dir, &lock)
        .await
        .map_err(|e| e.to_string())?;
    drop(_settings);
    grabbed_torrents::record_failure(&state.db, grab.id, &reason).await;
    Ok(Some(reason))
}

async fn reject(
    db: &sqlx::SqlitePool,
    grab: &GrabbedTorrent,
    mapping: &ReleaseMapping,
    ep: i32,
    dir: &Path,
    lock: &File,
) -> Result<(), sqlx::Error> {
    let changed =
        || sqlx::Error::Protocol("Private upgrade ownership changed during header check".into());
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let client = grab.download_client_id.ok_or_else(changed)?;
    let saved: Option<String> = sqlx::query_scalar(
        "SELECT release_mapping FROM grabbed_torrents
        WHERE id=? AND state='pending' AND completed_seen_at IS NULL AND failure_reason=''",
    )
    .bind(grab.id)
    .fetch_optional(&mut *tx)
    .await?
    .flatten();
    if saved
        .as_deref()
        .and_then(|s| serde_json::from_str::<ReleaseMapping>(s).ok())
        .as_ref()
        != Some(mapping)
        || !receive_only::stranded::available(
            &mut tx,
            grab.series_id,
            client,
            mapping,
            Some(grab.id),
        )
        .await
        .map_err(sqlx::Error::Protocol)?
    {
        return Err(changed());
    }
    let updated = sqlx::query("UPDATE episode_upgrade_outcomes SET import_rejection='header_resolution'
        WHERE series_id=? AND provider_id=? AND episode=? AND grab_id=? AND grabbed_at=? AND outcome='queued' AND import_rejection IS NULL")
        .bind(grab.series_id).bind(mapping.anilist_id).bind(ep).bind(grab.id).bind(&grab.grabbed_at).execute(&mut *tx).await?;
    if updated.rows_affected() != 1
        || !grabbed_torrents::finish_failed_in(&mut tx, grab, grabbed_torrents::RECEIVE_REJECTED)
            .await?
    {
        return Err(changed());
    }
    upgrade::rejected::close(&mut tx, grab.id).await?;
    if !upgrade::rejected::current(&mut tx, grab, upgrade::rejected::Check::Immediate).await?
        || ["cancelled", "result.json", "error.json", "output"]
            .iter()
            .any(|name| !absent(dir, name))
    {
        return Err(changed());
    }
    // A rollback leaves the owner pending. publish_recorded re-arms only
    // this same selection, and the pause receipt still prevents a restart.
    fs::rename(dir.join("request.json"), dir.join(PARKED))?;
    lock.sync_all()?;
    tx.commit().await
}

/// Validate again before discovery and hold the directory lock across the
/// final replacement transaction. Never accept a progress report as a receipt.
pub(in crate::services) async fn retry_guard(
    db: &sqlx::SqlitePool,
    grab: &GrabbedTorrent,
    proof: &BoundSourceProof,
    cfg: &Config,
) -> Result<Option<File>, String> {
    let failure: Option<(i32, String)> = sqlx::query_as("SELECT o.episode,o.import_rejection FROM episode_upgrade_outcomes o JOIN grabbed_torrents g
        ON o.grab_id=g.id AND o.grabbed_at=g.grabbed_at AND o.series_id=g.series_id
        WHERE g.id=? AND g.grabbed_at=? AND g.completed_seen_at IS NULL AND o.import_rejection IN ('header_resolution','unsafe_path')")
        .bind(grab.id).bind(&grab.grabbed_at).fetch_optional(db).await.map_err(|e|e.to_string())?;
    let Some((ep, code)) = failure else {
        completed_rejection(&grab.hash, proof).await?;
        return Ok(None);
    };
    if code == "unsafe_path" {
        return rejected_path::guard(&grab.hash, proof).await.map(Some);
    }
    let result = inspect(&grab.hash, proof, cfg, Some(ep)).await?;
    if result.failure.is_none() || result.lock.is_none() {
        return Err("The parked header rejection could not be verified".into());
    }
    Ok(result.lock)
}
