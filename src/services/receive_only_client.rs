//! Read-only view of one receive-only result for the normal import pipeline.
//! File indices refer to the original complete torrent, including skipped files.
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
};

use async_trait::async_trait;
use serde::Deserialize;
pub(super) mod header;
#[path = "../../contrib/receive-only/src/payload.rs"]
mod payload;
#[path = "../../contrib/receive-only/src/progress.rs"]
pub(super) mod progress;
pub(super) mod rejected_path;
pub(super) mod turn;

use super::{
    download_client::{
        AddOutcome, DownloadClient, DownloadFile, DownloadItem, DownloadItemState, SelectiveOutcome,
    },
    language_preferences,
    media_info::{self, FileIdentity},
    media_requirements, post_processing,
    receive_only::{self, Request},
    release_numbering::ReleaseMapping,
    source_numbering::BoundSourceProof,
    torrent_file,
};
use crate::{
    AppState,
    models::{
        config::Config,
        grabbed_torrents::{self, GrabbedTorrent},
    },
};

const RECEIPT_LIMIT: usize = 1 << 20;
const READ_ONLY: &str = "Receive-only imports do not support native client controls";
pub(super) const KIND: &str = "RyokanReceiveOnly";

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReceivedFile {
    index: usize,
    name: String,
    size: u64,
    sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    info_hash: String,
    files: Vec<ReceivedFile>,
    uploaded_bytes: u64,
}

fn hold_reason(bytes: &[u8], expected_hash: &str) -> Result<String, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Hold {
        info_hash: Option<String>,
        reason: String,
        retryable: bool,
    }
    let Ok(hold) = serde_json::from_slice::<Hold>(bytes) else {
        return Err("Receive-only worker returned an invalid hold record".into());
    };
    if hold.retryable
        || hold.info_hash.as_deref() != Some(expected_hash)
        || hold.reason.trim().is_empty()
        || hold.reason.chars().any(char::is_control)
    {
        return Err("Receive-only worker returned an inconsistent hold record".into());
    }
    Ok(hold.reason)
}

fn permanent_hold(bytes: &[u8], expected_hash: &str) -> Result<String, String> {
    let reason = hold_reason(bytes, expected_hash)?;
    Ok(format!(
        "Receive-only transfer rejected: {}",
        reason.chars().take(256).collect::<String>()
    ))
}

impl Receipt {
    fn validate(&self, request: &Request) -> Result<(), String> {
        if self.uploaded_bytes != 0
            || self.info_hash != request.info_hash
            || self.files.is_empty()
            || self.files.len() != request.files.len()
            || self.files.iter().zip(&request.files).any(|(got, wanted)| {
                got.index != wanted.index
                    || got.name != wanted.name
                    || got.size != wanted.size
                    || got.sha256.len() != 64
                    || !got
                        .sha256
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
        {
            return Err("Receive-only completion does not match the committed file selection or upload policy".into());
        }
        Ok(())
    }
}

fn checked_path(path: &Path) -> Result<(), String> {
    if !path.is_absolute() || fs::canonicalize(path).map_err(|e| e.to_string())? != path {
        return Err("Receive-only path contains a link or an unsafe component".into());
    }
    Ok(())
}

fn read_metadata_file(path: &Path, cap: usize) -> Result<Vec<u8>, String> {
    checked_path(path)?;
    let metadata = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !metadata.is_file() || metadata.len() > cap as u64 {
        return Err("Invalid receive-only metadata file".into());
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .and_then(|f| f.take(cap as u64 + 1).read_to_end(&mut bytes))
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 != metadata.len() {
        return Err("Receive-only metadata changed".into());
    }
    Ok(bytes)
}

fn saved_request(
    key: &str,
    proof: &BoundSourceProof,
    dir: &Path,
) -> Result<(Vec<u8>, Request), String> {
    bound_request(key, proof, dir, "request.json")
}

fn bound_request(
    key: &str,
    proof: &BoundSourceProof,
    dir: &Path,
    name: &str,
) -> Result<(Vec<u8>, Request), String> {
    if receive_only::receipt_key(proof)? != key {
        return Err("Receive-only job belongs to another source selection".into());
    }
    let source = read_metadata_file(&dir.join("source.torrent"), torrent_file::TORRENT_BODY_CAP)?;
    let request = receive_only::recorded_request(proof, &source)?;
    let saved: Request =
        serde_json::from_slice(&read_metadata_file(&dir.join(name), RECEIPT_LIMIT)?)
            .map_err(|e| e.to_string())?;
    if saved != request {
        return Err("Receive-only request differs from the saved episode map".into());
    }
    Ok((source, request))
}

fn receipt_for(
    key: &str,
    proof: &BoundSourceProof,
    dir: &Path,
) -> Result<(Vec<DownloadFile>, Receipt), String> {
    let (source, request) = saved_request(key, proof, dir)?;
    let receipt: Receipt = serde_json::from_slice(&read_metadata_file(
        &dir.join("result.json"),
        RECEIPT_LIMIT,
    )?)
    .map_err(|e| e.to_string())?;
    receipt.validate(&request)?;
    let pack = torrent_file::v1_pack(&source, &request.info_hash)
        .ok_or("Invalid receive-only torrent manifest")?;
    let selected: HashSet<_> = request.files.iter().map(|f| f.index).collect();
    let files = pack
        .files
        .into_iter()
        .enumerate()
        .map(|(index, f)| {
            let wanted = selected.contains(&index);
            Ok(DownloadFile {
                name: f.path,
                size: i64::try_from(f.length).map_err(|_| "Invalid native file length")?,
                wanted,
                progress: if wanted { 1.0 } else { 0.0 },
            })
        })
        .collect::<Result<_, String>>()?;
    Ok((files, receipt))
}

/// Only a real, completed zero-upload request can be retried after rejection.
/// A cancelled, unfinished or failed worker is a separate review case.
pub(super) async fn completed_rejection(key: &str, proof: &BoundSourceProof) -> Result<(), String> {
    let dir = receive_only::job_path(key)?;
    let key = key.to_owned();
    let proof = proof.clone();
    tokio::task::spawn_blocking(move || {
        for name in ["cancelled", "error.json", "parked-request.json"] {
            if !matches!(fs::symlink_metadata(dir.join(name)), Err(e) if e.kind()==std::io::ErrorKind::NotFound) {
                return Err("Receive-only termination requires review".into());
            }
        }
        receipt_for(&key, &proof, &dir).map(|_| ())
    }).await.map_err(|e|e.to_string())?
}

pub(super) struct ReceiveOnly {
    pub(super) item: DownloadItem,
    files: Vec<DownloadFile>,
}

pub(crate) fn proof_for<'a>(
    key: &str,
    mapping: &'a ReleaseMapping,
) -> Result<&'a BoundSourceProof, String> {
    mapping.validate()?;
    let proof = mapping
        .bound_source()
        .filter(|_| {
            (mapping.missing_backfill() || mapping.stranded_upgrade())
                && mapping.usenet_mirror().is_none()
        })
        .ok_or("Receive-only import requires a private pack decision")?;
    if receive_only::receipt_key(proof)? != key {
        return Err("Receive-only source decision belongs to another job".into());
    }
    Ok(proof)
}

/// Only the worker's selected output file can be retired. Keep the torrent,
/// request, result, and every other selected episode for independent checks.
pub(crate) async fn cleanup_selection(
    key: &str,
    mapping: &ReleaseMapping,
    source_root: &Path,
    source: &Path,
    episodes: &[i32],
) -> Result<(), String> {
    let proof = proof_for(key, mapping)?.clone();
    let dir = receive_only::job_path(key)?;
    if dir.join("output") != source_root {
        return Err("Receive-only cleanup directory differs from its private spool".into());
    }
    let name = source
        .strip_prefix(source_root)
        .ok()
        .and_then(Path::to_str)
        .ok_or("The source is outside the receive-only output")?;
    if proof
        .selected_files
        .iter()
        .filter(|f| f.name == name && (f.target_first..=f.target_last).eq(episodes.iter().copied()))
        .count()
        != 1
    {
        return Err("The receive-only selection does not own this episode file".into());
    }
    let key = key.to_owned();
    let name = name.to_owned();
    tokio::task::spawn_blocking(move || {
        for marker in ["cancelled", "error.json"] {
            match fs::symlink_metadata(dir.join(marker)) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                _ => return Err("Receive-only transfer is held or unavailable".into()),
            }
        }
        let (_, receipt) = receipt_for(&key, &proof, &dir)?;
        if !receipt.files.iter().any(|f| f.name == name) {
            return Err("Receive-only completion does not cover this source".into());
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

pub(super) async fn check_cancelled(state: &AppState, grab: &GrabbedTorrent) -> Result<(), String> {
    let marker = receive_only::job_path(&grab.hash)?.join("cancelled");
    match tokio::fs::symlink_metadata(marker).await {
        Ok(_) => {
            grabbed_torrents::cancel_pending_grab(&state.db, grab)
                .await
                .map_err(|e| e.to_string())?;
            Err("Receive-only transfer was cancelled".into())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

impl ReceiveOnly {
    pub(super) async fn open(
        state: &AppState,
        grab: &GrabbedTorrent,
    ) -> Result<(i64, Self), String> {
        let id = grab
            .download_client_id
            .filter(|_| grab.is_batch && grab.state == "pending")
            .ok_or("Receive-only source has no pending batch owner")?;
        check_cancelled(state, grab).await?;
        let mapping = grabbed_torrents::get_release_mapping(&state.db, grab.id)
            .await?
            .ok_or("Receive-only numbering decision missing")?;
        let proof = proof_for(&grab.hash, &mapping)?;
        {
            let mut connection = state.db.acquire().await.map_err(|e| e.to_string())?;
            let owned = if mapping.stranded_upgrade() {
                receive_only::stranded::available(
                    &mut connection,
                    grab.series_id,
                    id,
                    &mapping,
                    Some(grab.id),
                )
                .await?
            } else {
                receive_only::parent(&mut connection, proof, true).await? == Some(id)
            };
            if !owned {
                return Err("Receive-only source ownership changed".into());
            }
        }
        let dir = receive_only::job_path(&grab.hash)?;
        if !tokio::fs::try_exists(dir.join("request.json"))
            .await
            .map_err(|e| e.to_string())?
        {
            let parent = if mapping.paused_parent.is_some() {
                Some(
                    state
                        .client_by_id(id)
                        .await
                        .ok_or("Stopped parent client unavailable")?,
                )
            } else {
                None
            };
            receive_only::publish_recorded(
                &grab.hash,
                proof,
                parent.as_deref().map(|c| (&state.db, c)),
            )
            .await?;
        }
        if tokio::fs::try_exists(dir.join("error.json"))
            .await
            .map_err(|e| e.to_string())?
        {
            let dir = dir.clone();
            let key = grab.hash.clone();
            let committed = proof.clone();
            let reported = tokio::task::spawn_blocking(move || {
                saved_request(&key, &committed, &dir)?;
                read_metadata_file(&dir.join("error.json"), 4096)
            })
            .await
            .map_err(|e| e.to_string())??;
            let reason = permanent_hold(&reported, &proof.info_hash)?;
            grabbed_torrents::reject_receive_only(&state.db, grab, &reason)
                .await
                .map_err(|e| e.to_string())?;
            return Err(reason);
        }
        if !tokio::fs::try_exists(dir.join("result.json"))
            .await
            .map_err(|e| e.to_string())?
        {
            if mapping.stranded_upgrade()
                && proof.origin()?.is_automatic()
                && let Some(message) = header::check(state, grab, &mapping, proof, &dir).await?
            {
                return Err(message);
            }
            return Err(turn::waiting(state, grab, &mapping, proof, dir).await);
        }
        let key = grab.hash.clone();
        let proof = proof.clone();
        let (files, output) = tokio::task::spawn_blocking(move || {
            let (files, _) = receipt_for(&key, &proof, &dir)?;
            let output = dir.join("output");
            checked_path(&output)?;
            Ok::<_, String>((files, output))
        })
        .await
        .map_err(|e| e.to_string())??;
        let size = files
            .iter()
            .filter(|f| f.wanted)
            .try_fold(0i64, |sum, f| sum.checked_add(f.size))
            .ok_or("Receive-only selection is too large")?;
        let output = output
            .into_os_string()
            .into_string()
            .map_err(|_| "Invalid receive-only output directory")?;
        Ok((
            id,
            Self {
                item: DownloadItem {
                    hash: grab.hash.clone(),
                    name: grab.torrent_name.clone(),
                    size,
                    progress: 1.0,
                    dlspeed: 0,
                    state: "Verified receive-only transfer".into(),
                    category: String::new(),
                    eta: 0,
                    save_path: output.clone(),
                    content_path: output,
                    state_kind: DownloadItemState::PausedComplete,
                    seeding_done: false,
                },
                files,
            },
        ))
    }
}

fn output_names(root: &Path) -> Result<HashSet<PathBuf>, String> {
    checked_path(root)?;
    let mut next = vec![root.to_owned()];
    let mut found = HashSet::new();
    while let Some(dir) = next.pop() {
        for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let kind = entry.file_type().map_err(|e| e.to_string())?;
            let path = entry.path();
            if kind.is_dir() {
                next.push(path)
            } else if kind.is_file() {
                found.insert(path);
            } else {
                return Err("Unexpected link or special file in receive-only output".into());
            }
        }
    }
    Ok(found)
}

fn verify_payload(path: &Path, file: &ReceivedFile, cancel: &Path) -> Result<FileIdentity, String> {
    checked_path(path)?;
    let identity = || {
        let stat = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
        if !stat.is_file() || stat.len() != file.size {
            return Err("Receive-only file size changed".to_string());
        }
        FileIdentity::from_metadata(&stat).map_err(|e| e.to_string())
    };
    let before = identity()?;
    let input = fs::File::open(path).map_err(|e| e.to_string())?;
    if FileIdentity::from_metadata(&input.metadata().map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?
        != before
    {
        return Err("Receive-only file changed before verification".into());
    }
    let digest = payload::checksum(&input, file.size, || match fs::symlink_metadata(cancel) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    })
    .map_err(|e| e.to_string())?;
    if digest != file.sha256 || identity()? != before {
        return Err("Receive-only file no longer matches the piece-verified result".into());
    }
    Ok(before)
}

pub(super) async fn preflight(
    state: &AppState,
    cfg: &Config,
    grab: &GrabbedTorrent,
    proof: &BoundSourceProof,
    upgrade: bool,
    root: &Path,
) -> Result<HashMap<usize, FileIdentity>, String> {
    let dir = receive_only::job_path(&grab.hash)?;
    if dir.join("output") != root {
        return Err("Receive-only output was redirected".into());
    }
    let key = grab.hash.clone();
    let committed = proof.clone();
    let started = std::time::Instant::now();
    let result = tokio::task::spawn_blocking(move || {
        let (_, receipt) = receipt_for(&key, &committed, &dir)?;
        let output = dir.join("output");
        let expected: HashSet<_> = receipt.files.iter().map(|f| output.join(&f.name)).collect();
        if expected != output_names(&output)? {
            return Err("Receive-only output has missing or unexpected files".into());
        }
        let cancel = dir.join("cancelled");
        // The worker writes the receipt in request order. Start with its most
        // recent reads while they may still be cached. Never skip a digest.
        receipt
            .files
            .iter()
            .rev()
            .map(|file| {
                if !post_processing::is_video_file(&file.name) {
                    return Err("Receive-only selection contains a non-video file".into());
                }
                let path = output.join(&file.name);
                let identity = verify_payload(&path, file, &cancel)?;
                Ok((file.index, path, identity))
            })
            .collect::<Result<Vec<_>, String>>()
    })
    .await
    .map_err(|e| e.to_string())?;
    let checksum_ms = started.elapsed().as_millis();
    check_cancelled(state, grab).await?;
    let mut verified = result?;
    verified.reverse();
    let inspect_started = std::time::Instant::now();
    let effective = language_preferences::effective_config(&state.db, cfg, grab.series_id).await?;
    let policy = media_requirements::Policy::from_config(&effective);
    if !policy.enabled {
        return Err("Receive-only pack verification needs active media requirements".into());
    }
    let count = verified.len();
    let mut identities = HashMap::new();
    for (index, path, identity) in verified {
        let info = media_info::inspect_with_sidecars(&state.db, &path, &[], None, count)
            .await
            .map_err(|e| format!("Receive-only media inspection failed: {e}"))?;
        if info.identity != identity {
            return Err("Receive-only file changed during media inspection".into());
        }
        use super::upgrade::outcomes::{self, ImportRejection};
        let observed = policy.observe(&info);
        let failure = if let Err(reason) = policy.validate_minimum(&info) {
            if !upgrade {
                return Err(reason);
            }
            if !policy.minimum_failure_is_content_rejection(&info) {
                return Err(format!("Receive-only upgrade needs review. {reason}"));
            }
            let rejection = ImportRejection::from_probe_failure(&reason, true);
            Some((reason, rejection))
        } else if upgrade && !policy.target_met(&observed) {
            let rejection = if observed.resolution.rank() < policy.target_resolution.rank() {
                Some(ImportRejection::BelowTarget)
            } else if policy.target_subtitle_check && !observed.subtitles_satisfied {
                let mut target = policy.clone();
                target.minimum_subtitle_check = true;
                if !target.minimum_failure_is_content_rejection(&info) {
                    return Err("Receive-only upgrade needs review. Target subtitles could not be verified.".into());
                }
                Some(ImportRejection::Subtitles)
            } else if info.audio.iter().all(|track| track.language.is_some()) {
                Some(ImportRejection::TargetAudio)
            } else {
                return Err(
                    "Receive-only upgrade needs review. Target audio could not be verified.".into(),
                );
            };
            Some(("Media requirement: the verified pack does not reach the configured upgrade target.".into(), rejection))
        } else {
            None
        };
        if let Some((reason, rejection)) = failure {
            if let Some(rejection) = rejection {
                let name = path
                    .strip_prefix(root)
                    .ok()
                    .and_then(Path::to_str)
                    .ok_or("Receive-only file escaped its output directory")?;
                let ep = proof.resolve_file(name)?.first;
                outcomes::record_import_rejection(
                    &state.db,
                    grab,
                    proof.target_anilist_id,
                    &[ep],
                    rejection,
                )
                .await
                .map_err(|e| e.to_string())?;
            }
            return Err(reason);
        }
        identities.insert(index, identity);
    }
    tracing::info!(
        grab_id = grab.id,
        files = count,
        checksum_ms,
        media_inspection_ms = inspect_started.elapsed().as_millis(),
        "Receive-only pack verified"
    );
    Ok(identities)
}

#[async_trait]
impl DownloadClient for ReceiveOnly {
    async fn test(&self) -> Result<String, String> {
        Ok(self.item.state.clone())
    }
    async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
        Ok(vec![self.item.clone()])
    }
    async fn get_files(&self, key: &str) -> Result<Vec<DownloadFile>, String> {
        if key != self.item.hash {
            return Err("Unknown receive-only job".into());
        }
        Ok(self.files.clone())
    }
    async fn add_torrent(&self, _: &str, _: &str) -> Result<AddOutcome, String> {
        Err(READ_ONLY.into())
    }
    async fn add_torrent_with_file_filter(
        &self,
        _: &str,
        _: &str,
        _: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
    ) -> Result<SelectiveOutcome, String> {
        Err(READ_ONLY.into())
    }
    async fn pause(&self, _: &str) -> Result<(), String> {
        Err(READ_ONLY.into())
    }
    async fn resume(&self, _: &str) -> Result<(), String> {
        Err(READ_ONLY.into())
    }
    async fn delete(&self, _: &str, _: bool) -> Result<(), String> {
        Err(READ_ONLY.into())
    }
    async fn set_file_wanted(&self, _: &str, _: &[usize], _: bool) -> Result<(), String> {
        Err(READ_ONLY.into())
    }
    fn sonarr_impl_name(&self) -> &'static str {
        KIND
    }
    fn protocol(&self) -> &'static str {
        "receive-only"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::receive_only::SelectedFile;
    use serde_json::json;
    use sha2::{Digest, Sha256};

    fn temp() -> (tempfile::TempDir, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().canonicalize().unwrap();
        (d, path)
    }

    #[test]
    fn receive_only_accepts_only_the_exact_zero_upload_receipt() {
        let request = Request {
            info_hash: "a".repeat(40),
            files: vec![SelectedFile {
                index: 4,
                name: "Pack/Show E02.mkv".into(),
                size: 5,
            }],
        };
        let good = json!({"info_hash":request.info_hash,"uploaded_bytes":0,"files":[{"index":4,"name":"Pack/Show E02.mkv","size":5,"sha256":"3".repeat(64)}]});
        let validate = |v: &serde_json::Value| {
            serde_json::from_value::<Receipt>(v.clone())
                .ok()
                .is_some_and(|r| r.validate(&request).is_ok())
        };
        assert!(validate(&good));
        for (key, value) in [
            ("index", json!(3)),
            ("name", json!("Show E02.mkv")),
            ("size", json!(6)),
            ("sha256", json!("x".repeat(64))),
        ] {
            let mut changed = good.clone();
            changed["files"][0][key] = value;
            assert!(!validate(&changed));
        }
        let mut wrong = good.clone();
        wrong["uploaded_bytes"] = json!(1);
        assert!(!validate(&wrong));
        wrong = good.clone();
        wrong["info_hash"] = json!("b".repeat(40));
        assert!(!validate(&wrong));
        wrong = good.clone();
        wrong["files"]
            .as_array_mut()
            .unwrap()
            .push(good["files"][0].clone());
        assert!(!validate(&wrong));
    }

    #[test]
    fn receive_only_rechecks_the_entire_file_and_rejects_changed_bytes() {
        let (_temp, root) = temp();
        let path = root.join("Show - 02.mkv");
        fs::write(&path, b"video").unwrap();
        let result = ReceivedFile {
            index: 1,
            name: "Show - 02.mkv".into(),
            size: 5,
            sha256: hex::encode(Sha256::digest(b"video")),
        };
        let cancel = root.join("cancelled");
        assert!(verify_payload(&path, &result, &cancel).is_ok());
        fs::write(&path, b"videX").unwrap();
        assert!(verify_payload(&path, &result, &cancel).is_err());
        fs::write(&path, b"video").unwrap();
        fs::write(&cancel, b"").unwrap();
        assert!(verify_payload(&path, &result, &cancel).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn receive_only_rejects_links_in_the_output_or_its_ancestors() {
        use std::os::unix::fs::symlink;
        let (_temp, root) = temp();
        let output = root.join("output");
        fs::create_dir(&output).unwrap();
        let video = output.join("Show.mkv");
        fs::write(&video, b"video").unwrap();
        assert_eq!(
            output_names(&output).unwrap(),
            HashSet::from([video.clone()])
        );
        let linked = root.join("alias");
        symlink(&output, &linked).unwrap();
        assert!(checked_path(&linked.join("Show.mkv")).is_err());
        symlink(&video, output.join("extra.mkv")).unwrap();
        assert!(output_names(&output).is_err());
    }

    #[test]
    fn receive_only_requires_a_matching_missing_backfill_decision() {
        let proof = crate::services::source_numbering::tests::lagoon_proof();
        let key = receive_only::receipt_key(&proof).unwrap();
        let mapping = ReleaseMapping::from_bound_source(&proof).unwrap();
        assert!(proof_for(&key, &mapping).is_err());
        let missing = mapping.into_missing_backfill().unwrap();
        assert_eq!(
            proof_for(&key, &missing).unwrap().info_hash,
            proof.info_hash
        );
        assert!(proof_for(&format!("receive-{}", "0".repeat(32)), &missing).is_err());
    }

    #[test]
    fn receive_only_validates_permanent_hold_identity() {
        let raw = br#"{"info_hash":"a","reason":"Unsupported source layout","retryable":false}"#;
        assert!(
            permanent_hold(raw, "a")
                .unwrap()
                .contains("Unsupported source layout")
        );
        assert!(permanent_hold(raw, "b").is_err());
        assert!(permanent_hold(b"{}", "a").is_err());
    }
}
