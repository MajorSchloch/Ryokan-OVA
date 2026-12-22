//! Inventory is observation only. Unknown or nested paths never become deletion targets.
use crate::services::{media_info::FileIdentity, paths, post_processing::is_video_file};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

#[derive(Default)]
pub(super) struct Folder {
    pub videos: u64,
    pub bytes: u64,
    pub skipped: u64,
    entries: usize,
    single: Option<(String, String)>,
}

impl Folder {
    pub fn single(&self) -> Option<&(String, String)> {
        self.single.as_ref()
    }

    fn classify(&mut self, root: &Path) {
        let eligible = self.single.as_ref().is_some_and(|(name, _)| {
            self.skipped == 0
                && self.videos == 1
                && (self.entries == 1
                    || (self.entries == 2
                        && matches!(super::super::sidecar::inspect(root, name), Ok(Some(_)))))
        });
        if !eligible {
            self.single = None;
        }
    }
}

pub(super) type Inventory = BTreeMap<PathBuf, Folder>;

#[cfg(unix)]
fn aliases(parent: &Path, child: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let key = |m: &fs::Metadata| (m.dev(), m.ino());
    let id = match fs::metadata(parent) {
        Ok(m) => key(&m),
        Err(e) => return e.kind() != std::io::ErrorKind::NotFound,
    };
    child.ancestors().any(|p| match fs::metadata(p) {
        Ok(m) => key(&m) == id,
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    })
}

#[cfg(not(unix))]
fn aliases(_: &Path, _: &Path) -> bool {
    // No reliable filesystem key. Inventory is read-only on these hosts.
    false
}

#[cfg(target_os = "linux")]
pub(in super::super) fn mount(path: &Path) -> Result<u64, String> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOFOLLOW)
        .open(path)
        .map_err(super::error)?;
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))
        .map_err(super::error)?;
    info.lines()
        .find_map(|s| s.strip_prefix("mnt_id:")?.trim().parse().ok())
        .ok_or_else(|| "Cannot confirm download mount".into())
}

pub(in super::super) async fn check_location(
    r: &super::super::Rejection,
    cfg: &crate::models::config::Config,
    root: &Path,
) -> Result<Option<super::super::sidecar::Stamp>, String> {
    let video = r.relative_path.clone();
    let roots = [root.to_owned()];
    let job = PathBuf::from(&r.source_root);
    let source = job.join(&r.relative_path);
    let media = cfg.media_root.clone();
    let recycle = cfg.recycle_bin_path.clone();
    tokio::task::spawn_blocking(move || {
        validate(&roots, &media, &recycle)?;
        validate(std::slice::from_ref(&job), &media, &recycle)?;
        let file = fs::symlink_metadata(&source).map_err(super::error)?;
        if !file.is_file() {
            return Err("Missing download or unsafe source path".into());
        }
        #[cfg(target_os = "linux")]
        {
            // Same-device bind mounts below a category are also out of scope.
            let expected = mount(&roots[0])?;
            if mount(&job)? != expected || mount(&source)? != expected {
                return Err("The job crosses a download mount".into());
            }
        }
        super::super::sidecar::inspect(&job, &video)
    })
    .await
    .map_err(super::error)?
}

pub(in super::super) fn validate(
    roots: &[PathBuf],
    media: &str,
    recycle: &str,
) -> Result<(), String> {
    let mut protected = vec![PathBuf::from(media)];
    if !recycle.trim().is_empty() {
        protected.push(recycle.into());
    }
    if let Some(view) = paths::env_nonblank("RYOKAN_JELLYFIN_VIEW_ROOT") {
        protected.push(view.into());
    }
    let db = paths::db_dir();
    if let Ok(actual) = db.canonicalize() {
        protected.push(actual.join("source-quarantine"));
    }
    for (i, root) in roots.iter().enumerate() {
        if !root.is_absolute()
            || root.parent().is_none()
            || !root.is_dir()
            || root.canonicalize().ok().as_ref() != Some(root)
            || roots[..i].iter().chain(&protected).any(|p| {
                let overlaps = |p: &Path| root.starts_with(p) || p.starts_with(root);
                !p.is_absolute()
                    || overlaps(p)
                    || aliases(root, p)
                    || aliases(p, root)
                    || p.canonicalize()
                        .is_ok_and(|v| overlaps(&v) || aliases(root, &v))
            })
        {
            return Err("Download roots must be canonical, separate from one another, the library and recovery directories".into());
        }
        #[cfg(target_os = "linux")]
        super::mounts::check(root, &protected)?;
    }
    Ok(())
}

pub(super) fn inventory(
    roots: Vec<PathBuf>,
    media: String,
    recycle: String,
) -> Result<Inventory, String> {
    validate(&roots, &media, &recycle)?;
    let mut remaining = 100_000usize;
    let mut folders = Inventory::new();
    for root in &roots {
        let root_id =
            FileIdentity::from_metadata(&fs::symlink_metadata(root).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        let mut stack = vec![(root.clone(), None, 0usize)];
        while let Some((dir, group, depth)) = stack.pop() {
            if depth > 16 || dir.canonicalize().ok().as_deref() != Some(&dir) {
                return Err("Directory depth exceeded or path changed during scan".into());
            }
            for item in fs::read_dir(&dir).map_err(|e| e.to_string())? {
                remaining = remaining
                    .checked_sub(1)
                    .ok_or("Download scan limit reached")?;
                let item = item.map_err(|e| e.to_string())?;
                let path = item.path();
                let key = group.clone().unwrap_or_else(|| path.clone());
                let folder = folders.entry(key.clone()).or_default();
                if depth > 0 {
                    folder.entries += 1;
                }
                let meta = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
                if meta.is_symlink() || path.to_str().is_none() {
                    folder.skipped += 1;
                    continue;
                }
                let id = FileIdentity::from_metadata(&meta).map_err(|e| e.to_string())?;
                if id.device != root_id.device {
                    folder.skipped += 1;
                    continue;
                }
                if meta.is_dir() {
                    stack.push((path, Some(key), depth + 1));
                    continue;
                }
                let name = item.file_name();
                let Some(name) = name.to_str().filter(|n| is_video_file(n)) else {
                    continue;
                };
                if !meta.is_file() || meta.len() == 0 {
                    folder.skipped += 1;
                    continue;
                }
                folder.videos += 1;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    // Shared blocks are never charged to a single folder.
                    if meta.nlink() == 1 {
                        folder.bytes = folder
                            .bytes
                            .saturating_add(meta.blocks().saturating_mul(512));
                    }
                    if depth == 1
                        && meta.nlink() == 1
                        && name.to_ascii_lowercase().ends_with(".mkv")
                    {
                        folder.single = Some((name.to_owned(), id.cache_key()));
                    }
                }
                #[cfg(not(unix))]
                {
                    folder.bytes = folder.bytes.saturating_add(meta.len());
                }
            }
        }
        let end =
            FileIdentity::from_metadata(&fs::symlink_metadata(root).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        if end.device != root_id.device || end.inode != root_id.inode {
            return Err("Download mount changed during scan".into());
        }
    }
    // The remaining roots are metadata-only inventories. Only inspect
    // release notes under the configured completed-download category.
    for (job, folder) in &mut folders {
        if job.parent() == roots.first().map(PathBuf::as_path) {
            folder.classify(job);
        }
    }
    Ok(folders)
}
