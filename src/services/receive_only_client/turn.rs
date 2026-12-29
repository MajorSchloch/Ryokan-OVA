//! Worker reports explain a wait. They cannot establish completion or release
//! ownership. An alternate must independently pass the normal pack gates.
use super::{progress::Progress, *};
use chrono::{DateTime, Utc};
use std::fs::File;

fn now() -> u64 {
    Utc::now().timestamp().max(0) as u64
}

fn describe(p: &Progress, time: u64) -> String {
    let total: u64 = p.request.files.iter().map(|f| f.size).sum();
    let progress = format!(
        "Receive-only · {:.1}% of selected data verified",
        100.0 * p.checked as f64 / total as f64
    );
    if let Some(retry) = p.retry_at {
        let reason = if p.idle_turns == 0 {
            "Sharing the queue".into()
        } else if p.partial {
            "No new verified pieces. Partial download kept".into()
        } else {
            format!(
                "No data after {} attempt{}",
                p.idle_turns,
                if p.idle_turns == 1 { "" } else { "s" }
            )
        };
        if retry > time
            && let Some(date) = DateTime::from_timestamp(retry as i64, 0)
        {
            return format!(
                "{progress}. {reason}. Retry eligible {}.",
                date.format("%b %d at %H:%M UTC")
            );
        }
        return format!("{progress}. {reason}. Waiting for the next worker turn.");
    }
    if time.saturating_sub(p.sampled_at) > 90 {
        return format!("{progress}. Waiting for a fresh worker report.");
    }
    if p.checked == 0 {
        format!("{progress}. Waiting for the first verified piece.")
    } else {
        format!("{progress}. Receiving and checking pieces.")
    }
}

fn read(key: &str, proof: &BoundSourceProof, dir: &Path) -> Result<Progress, String> {
    checked_path(dir)?;
    let (_, request) = saved_request(key, proof, dir)?;
    validated_progress(dir, &request)
}

pub(super) fn validated_progress(dir: &Path, request: &Request) -> Result<Progress, String> {
    let selection: Request = serde_json::from_slice(&read_metadata_file(
        &dir.join("selection.json"),
        RECEIPT_LIMIT,
    )?)
    .map_err(|e| e.to_string())?;
    let status: Progress = serde_json::from_slice(&read_metadata_file(
        &dir.join("progress.json"),
        2 * RECEIPT_LIMIT,
    )?)
    .map_err(|e| e.to_string())?;
    if request != &selection || !status.valid(request, now()) {
        return Err("Receive-only progress does not match the saved request".into());
    }
    Ok(status)
}

pub(super) async fn waiting(
    state: &AppState,
    grab: &GrabbedTorrent,
    mapping: &ReleaseMapping,
    proof: &BoundSourceProof,
    dir: PathBuf,
) -> String {
    if !matches!(
        tokio::fs::try_exists(dir.join("progress.json")).await,
        Ok(true)
    ) {
        return "Waiting for receive-only transfer and torrent piece verification".into();
    }
    let key = grab.hash.clone();
    let proof = proof.clone();
    let Ok(Ok((status, searched))) = tokio::task::spawn_blocking(move || {
        let status = read(&key, &proof, &dir)?;
        let searched = read_metadata_file(&dir.join("last-alternate"), 64)
            .is_ok_and(|value| value == status.sampled_at.to_string().as_bytes());
        Ok::<_, String>((status, searched))
    })
    .await
    else {
        return "Receive-only progress could not be verified. Keeping the current selection."
            .into();
    };
    let message = describe(&status, now());
    if mapping.stranded_upgrade() && status.can_rotate(now()) && !searched {
        crate::services::upgrade::rotation::schedule(state, grab, Some(status));
    }
    message
}

// A transfer may have received bytes without finishing even one piece, or
// restarted before reporting progress. A sparse, pre-sized file is empty only
// when the filesystem confirms that it has no allocated blocks.
#[cfg(unix)]
fn empty_tree(dir: &Path, depth: u8) -> bool {
    use std::os::unix::fs::MetadataExt;
    if depth > 64 {
        return false;
    }
    fs::read_dir(dir).is_ok_and(|mut items| {
        items.all(|item| {
            item.is_ok_and(|item| {
                fs::symlink_metadata(item.path()).is_ok_and(|m| {
                    if m.is_dir() {
                        empty_tree(&item.path(), depth + 1)
                    } else {
                        m.is_file() && m.nlink() == 1 && m.blocks() == 0
                    }
                })
            })
        })
    })
}
#[cfg(not(unix))]
fn empty_tree(_: &Path, _: u8) -> bool {
    false
}

fn idle_lock(
    dir: &Path,
    key: &str,
    proof: &BoundSourceProof,
    expected: &Progress,
) -> Result<File, String> {
    checked_path(dir)?;
    let lock = File::open(dir).map_err(|e| e.to_string())?;
    lock.try_lock().map_err(|_| "Receiver is busy")?;
    if [
        "result.json",
        "cancelled",
        "error.json",
        "output",
        "header-pause.json",
        "header-paused.json",
    ]
    .iter()
    .any(|name| {
        !fs::symlink_metadata(dir.join(name))
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    }) || read(key, proof, dir)? != *expected
        || !expected.can_rotate(now())
        || !fs::symlink_metadata(dir.join("staging")).is_ok_and(|m| m.is_dir())
        || !empty_tree(&dir.join("staging"), 0)
    {
        return Err("The receiver changed or has partial data".into());
    }
    Ok(lock)
}

// Only one discovery pass per persisted idle window, even across restarts.
// Release the directory lock before contacting any provider.
pub(in crate::services) fn claim_search(
    key: &str,
    proof: &BoundSourceProof,
    status: &Progress,
) -> Result<bool, String> {
    let dir = receive_only::job_path(key)?;
    let path = dir.join("last-alternate");
    let timestamp = status.sampled_at.to_string();
    if path.try_exists().map_err(|e| e.to_string())?
        && read_metadata_file(&path, 64)? == timestamp.as_bytes()
    {
        return Ok(false);
    }
    let _lock = idle_lock(&dir, key, proof, status)?;
    let mut tmp = tempfile::NamedTempFile::new_in(&dir).map_err(|e| e.to_string())?;
    std::io::Write::write_all(&mut tmp, timestamp.as_bytes()).map_err(|e| e.to_string())?;
    tmp.persist(path).map_err(|e| e.to_string())?;
    Ok(true)
}

// Called under the dispatch locks. Without request.json, even the previous
// worker cannot start this job. A rollback or crash before commit leaves the
// old pending owner, so publish_recorded re-arms it on the next import tick.
pub(in crate::services) fn park(
    key: &str,
    proof: &BoundSourceProof,
    status: &Progress,
) -> Result<File, String> {
    let dir = receive_only::job_path(key)?;
    let lock = idle_lock(&dir, key, proof, status)?;
    fs::rename(dir.join("request.json"), dir.join("parked-request.json"))
        .map_err(|e| e.to_string())?;
    lock.sync_all().map_err(|e| e.to_string())?;
    Ok(lock)
}
