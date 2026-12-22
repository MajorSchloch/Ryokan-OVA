//! Bind the evidence to exact names, mounts and inode stamps. No recursive
//! removal. The private stage is journalled before any name is moved.
#[cfg(target_os = "linux")]
use super::super::collection;
use super::super::{Policy, preservation, transfer};
use super::{Kind, Plan, Scope, error};
use crate::services::{
    media_info::{self, FileIdentity},
    post_processing::nzbget_cleanup_files::{DownloadCopy, VerifiedBatch, snapshot_retained},
    source_ffprobe,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, path::Path};

#[derive(PartialEq, Serialize, Debug)]
pub(super) struct Stamp {
    key: String,
    size: u64,
    change: (i64, i64),
}

fn same_mount(root: &Path, path: &Path) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    if collection::mount(path)? != collection::mount(root)? {
        return Err("The job crosses a download mount".into());
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (root, path);
    Ok(())
}

#[cfg(unix)]
fn stamp(p: &Path, single_link: bool) -> Result<Stamp, String> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::symlink_metadata(p).map_err(error)?;
    if !m.is_file()
        || m.len() == 0
        || (single_link && m.nlink() != 1)
        || p.canonicalize().map_err(error)? != p
    {
        return Err("Expected an independent regular download and a current media file".into());
    }
    let id = FileIdentity::from_metadata(&m).map_err(error)?;
    Ok(Stamp {
        key: id.cache_key(),
        size: id.size,
        change: (m.ctime(), m.ctime_nsec()),
    })
}

#[cfg(not(unix))]
fn stamp(_: &Path, _: bool) -> Result<Stamp, String> {
    Err("File identity unavailable".into())
}

pub(super) enum Proof {
    Installed {
        batch: VerifiedBatch,
        bytes: u64,
        comparison: Value,
    },
    Duplicate {
        batch: VerifiedBatch,
        bytes: u64,
        digest: String,
    },
    Work {
        job: Folder,
        keeper: Stamp,
    },
}

impl Proof {
    pub(super) async fn prepare(
        scope: &Scope,
        p: &Plan,
        media: &Path,
        policy: Option<&Policy>,
    ) -> Result<Self, String> {
        same_mount(&scope.root, &p.source)?;
        if let Some(policy) = policy {
            let copy = DownloadCopy {
                source: p.source.clone(),
                library: p.keeper.clone(),
            };
            let (batch, current) = snapshot_retained(&scope.root, media, copy, &p.source_identity)?;
            if current.cache_key() != p.keeper_identity || p.keeper_identity == p.source_identity {
                return Err("The replacement changed before verification".into());
            }
            let bytes = stamp(&p.source, true)?.size;
            // The retirement probe binds the original identity. Re-read the
            // actual streams under the snapshot before discarding a file.
            let raw = source_ffprobe::run_ffprobe(&p.source)
                .await
                .map_err(|_| "Cannot inspect current retired source")?;
            let fresh =
                media_info::parse_probe_json(&raw, preservation::stamp(&p.source).await?, false)
                    .map_err(error)?;
            if fresh.identity.cache_key() != p.source_identity
                || !policy.minimum_failure_is_content_rejection(&fresh)
            {
                return Err("The current streams do not confirm a minimum failure".into());
            }
            // Same-video remuxes must preserve existing tracks, too. Even a
            // strict packet match cannot prove dialogue in an added track.
            let comparison = tokio::select! {
                _=crate::services::shutdown::requested()=>return Err("Cleanup stopping".into()),
                proof=async {
                    let different = preservation::cut::different_video(&p.source,&p.keeper).await?;
                    if !different {
                        preservation::verify_independent(&p.source,&p.keeper,policy).await?;
                    }
                    let cut = preservation::cut::verify(&p.source,&p.keeper,policy).await?;
                    Ok::<_,String>(json!({"cut":cut,"strict_preservation":!different}))
                }=>proof?
            };
            batch.recheck()?;
            return Ok(Self::Installed {
                batch,
                bytes,
                comparison,
            });
        }
        match scope.kind {
            Kind::Duplicate => {
                let copy = DownloadCopy {
                    source: p.source.clone(),
                    library: p.keeper.clone(),
                };
                let (batch, retained) =
                    snapshot_retained(&scope.root, &scope.completed, copy, &p.source_identity)?;
                if retained.cache_key() != p.keeper_identity
                    || p.keeper_identity == p.source_identity
                    || stamp(&p.keeper, true)?.size != stamp(&p.source, true)?.size
                {
                    return Err("An independent retained copy could not be confirmed".into());
                }
                let digest = transfer::digest_original(&p.source, &p.source_identity).await?;
                if transfer::digest_original(&p.keeper, &p.keeper_identity).await? != digest {
                    return Err(
                        "Matching job sizes but different file contents. Both files were kept."
                            .into(),
                    );
                }
                let digest = hex::encode(digest);
                if p.evidence
                    .get("keeper_sha256")
                    .is_some_and(|v| !v.is_null() && v.as_str() != Some(&digest))
                {
                    return Err("Saved download fingerprint disagrees with current bytes".into());
                }
                batch.recheck()?;
                Ok(Self::Duplicate {
                    batch,
                    bytes: retained.size,
                    digest,
                })
            }
            Kind::Intermediate => {
                let keeper = stamp(&p.keeper, false)?;
                if !p.keeper.starts_with(media) || keeper.key != p.keeper_identity {
                    return Err("The inspected replacement is no longer in the library".into());
                }
                let job = Folder::read(&p.source, p)?;
                Ok(Self::Work { job, keeper })
            }
        }
    }

    pub(super) fn detail(&self) -> Value {
        match self {
            Self::Installed {
                bytes, comparison, ..
            } => json!({"bytes":bytes,"comparison":comparison}),
            Self::Duplicate { digest, bytes, .. } => json!({"sha256":digest,"bytes":bytes}),
            Self::Work { job, keeper } => json!({"folder":job,"replacement":keeper}),
        }
    }

    pub(super) fn bytes(&self) -> u64 {
        match self {
            Self::Duplicate { bytes, .. } | Self::Installed { bytes, .. } => *bytes,
            Self::Work { job, .. } => job.files.values().map(|f| f.size).sum(),
        }
    }

    pub(super) fn recheck(&self, p: &Plan) -> Result<(), String> {
        same_mount(p.source.parent().ok_or("Missing root")?, &p.source)?;
        match self {
            Self::Duplicate { batch, .. } | Self::Installed { batch, .. } => batch.recheck(),
            Self::Work { job, keeper } => {
                if &stamp(&p.keeper, false)? != keeper || &Folder::read(&p.source, p)? != job {
                    return Err("The failed job or its replacement changed".into());
                }
                Ok(())
            }
        }
    }

    pub(super) fn retire(self, p: &Plan, stage: &Path) -> Result<(), String> {
        match self {
            Self::Duplicate { batch, .. } | Self::Installed { batch, .. } => {
                batch.retire_isolated(stage)
            }
            Self::Work { job, keeper } => job.retire(p, &keeper, stage),
        }
    }
}

#[derive(PartialEq, Serialize, Debug)]
pub(super) struct Folder {
    directory: (u64, u64),
    files: BTreeMap<String, Stamp>,
}

#[derive(Deserialize)]
struct History {
    name: String,
    history_time: i64,
    file_size_mb: u64,
    file_count: u64,
    failed_articles: u64,
}

impl Folder {
    #[cfg(unix)]
    fn read(path: &Path, p: &Plan) -> Result<Self, String> {
        use std::os::unix::fs::MetadataExt;
        let history: History =
            serde_json::from_value(p.evidence.clone()).map_err(|_| "Incomplete failure history")?;
        let start = chrono::NaiveDateTime::parse_from_str(&p.grabbed_at, "%Y-%m-%d %H:%M:%S")
            .map_err(|_| "Unknown download start time")?
            .and_utc()
            .timestamp();
        let m = fs::symlink_metadata(path).map_err(error)?;
        if !m.is_dir()
            || path.canonicalize().map_err(error)? != path
            || start <= 0
            || !(start..=history.history_time).contains(&m.mtime())
            || history.history_time > chrono::Utc::now().timestamp() - 86400
            || history.failed_articles == 0
            || history.name.trim().is_empty()
        {
            return Err(
                "Need an unchanged failed folder, missing articles and a day without retries"
                    .into(),
            );
        }
        let mut files = BTreeMap::new();
        let mut bytes = 0u64;
        let mut video = false;
        let mut archives = false;
        let mut volumes = std::collections::BTreeSet::new();
        for entry in fs::read_dir(path).map_err(error)? {
            let item = entry.map_err(error)?;
            let name = item
                .file_name()
                .into_string()
                .map_err(|_| "Unknown file name")?;
            if files.len() >= 256 || files.len() as u64 >= history.file_count {
                return Err("Unexpected file count in the failed folder".into());
            }
            let facts = stamp(&item.path(), true)?;
            same_mount(path, &item.path())?;
            if !(start..=history.history_time)
                .contains(&fs::symlink_metadata(item.path()).map_err(error)?.mtime())
            {
                return Err("A file falls outside the failed download's time window".into());
            }
            let suffix = name
                .strip_prefix(&history.name)
                .ok_or("A filename does not match the failed job")?;
            let digits =
                |s: &str| !s.is_empty() && s.len() <= 6 && s.bytes().all(|c| c.is_ascii_digit());
            let suffix = suffix.to_ascii_lowercase();
            match suffix.as_str() {
                ".mkv" | ".mp4" if !video && !archives => {
                    // A failed PAR repair by itself says nothing about a
                    // complete video. Require actual absent payload data.
                    if !missing_payload(&item.path(), facts.size)? {
                        return Err("The video may be complete despite a failed transfer".into());
                    }
                    video = true;
                }
                ".par2" | ".par.par2" => {}
                s if s
                    .strip_prefix(".part")
                    .and_then(|s| s.strip_suffix(".rar"))
                    .is_some_and(digits)
                    && !video =>
                {
                    let volume = s[5..s.len() - 4].parse::<u32>().map_err(error)?;
                    if volume == 0 || !volumes.insert(volume) {
                        return Err("Unexpected archive volume".into());
                    }
                    archives = true
                }
                s if s
                    .strip_prefix(".par.vol")
                    .or_else(|| s.strip_prefix(".vol"))
                    .and_then(|s| s.strip_suffix(".par2"))
                    .and_then(|s| s.split_once('-').or_else(|| s.split_once('+')))
                    .is_some_and(|(a, b)| digits(a) && digits(b)) => {}
                _ => return Err("Extra files or unrecognized parts in the failed folder".into()),
            }
            bytes = bytes
                .checked_add(facts.size)
                .ok_or("Work files exceed job size")?;
            files.insert(name, facts);
        }
        if archives && volumes.last().is_none_or(|v| *v as usize == volumes.len()) {
            return Err("No missing archive volume was confirmed".into());
        }
        if !(video || archives) || bytes / (1024 * 1024) >= history.file_size_mb {
            return Err("No incomplete payload confirmed for this failed job".into());
        }
        Ok(Self {
            directory: (m.dev(), m.ino()),
            files,
        })
    }

    #[cfg(unix)]
    fn retire(&self, p: &Plan, keeper: &Stamp, stage: &Path) -> Result<(), String> {
        use crate::services::folder_cleanup::{move_directory, sync_dir};
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        let root = p.source.parent().ok_or("Missing job root")?;
        let private = stage.parent().ok_or("Missing stage")?;
        if private.parent() != Some(root) {
            return Err("Invalid private directory".into());
        }
        let pinned = fs::File::open(&p.source).map_err(error)?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(private)
            .map_err(error)?;
        let check = || -> Result<(), String> {
            let m = pinned.metadata().map_err(error)?;
            if self.directory != (m.dev(), m.ino()) || &stamp(&p.keeper, false)? != keeper {
                return Err("Source or library identity changed during staging".into());
            }
            Ok(())
        };
        check()?;
        move_directory(&p.source, stage).map_err(error)?;
        sync_dir(root)
            .and_then(|_| sync_dir(private))
            .map_err(error)?;
        check()?;
        if &Self::read(stage, p)? != self || p.source.try_exists().map_err(error)? {
            return Err("Job changed during isolation. Inspect the private stage.".into());
        }
        // Never traverse or erase unknown children. If another process
        // changes a name, stop and retain the outstanding staging receipt.
        for (name, expected) in &self.files {
            check()?;
            let m = fs::symlink_metadata(stage).map_err(error)?;
            let child = stage.join(name);
            if (m.dev(), m.ino()) != self.directory || &stamp(&child, true)? != expected {
                return Err("Failed job changed inside the private stage".into());
            }
            nix::unistd::unlinkat(
                &pinned,
                name.as_str(),
                nix::unistd::UnlinkatFlags::NoRemoveDir,
            )
            .map_err(error)?;
        }
        sync_dir(stage)
            .and_then(|_| fs::remove_dir(stage))
            .and_then(|_| sync_dir(private))
            .and_then(|_| fs::remove_dir(private))
            .and_then(|_| sync_dir(root))
            .map_err(error)
    }
    #[cfg(not(unix))]
    fn read(_: &Path, _: &Plan) -> Result<Self, String> {
        Err("File identity unavailable".into())
    }
    #[cfg(not(unix))]
    fn retire(&self, _: &Plan, _: &Stamp, _: &Path) -> Result<(), String> {
        Err("Exclusive staging unavailable".into())
    }
}

// Do not mistake compressed filesystems, nominal file size, or missing
// parity data for an incomplete video. Require a substantial physical hole.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn missing_payload(path: &Path, size: u64) -> Result<bool, String> {
    use nix::unistd::{Whence, lseek};
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
        .map_err(error)?;
    let end = i64::try_from(size).map_err(error)?;
    let mut offset = 0;
    for _ in 0..64 {
        let hole = lseek(&file, offset, Whence::SeekHole).map_err(error)?;
        if hole >= end {
            return Ok(false);
        }
        offset = match lseek(&file, hole, Whence::SeekData) {
            Ok(pos) => pos,
            Err(nix::errno::Errno::ENXIO) => end,
            Err(e) => return Err(error(e)),
        };
        if offset > hole && offset <= end && offset - hole >= 256 * 1024 {
            return Ok(true);
        }
        if offset >= end || offset <= hole {
            break;
        }
    }
    Ok(false)
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn missing_payload(_: &Path, _: u64) -> Result<bool, String> {
    Ok(false)
}
