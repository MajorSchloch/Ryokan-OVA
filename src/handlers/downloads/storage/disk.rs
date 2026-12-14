//! Read metadata for recorded paths only. Never walk a client's save folder,
//! probe a video or infer a pack's disk usage from its advertised size.
use super::records::Source;
use crate::services::{media_info::FileIdentity, paths, post_processing::is_video_file};
use std::path::{Component, Path, PathBuf};
use std::{fs, io};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Observation {
    Present {
        key: (u64, u64),
        allocated: u64,
        shared: bool,
    },
    Absent {
        empty_folder: bool,
    },
    Unknown(&'static str),
}

pub(super) struct Scope(Vec<PathBuf>);

impl Scope {
    pub fn new(library: &str, recycle: &str) -> Self {
        let mut excluded = vec![paths::db_dir().join("source-quarantine")];
        for root in [library, recycle] {
            if !root.trim().is_empty() {
                excluded.push(PathBuf::from(root));
            }
        }
        if let Some(view) = paths::env_nonblank("RYOKAN_JELLYFIN_VIEW_ROOT") {
            excluded.push(PathBuf::from(view));
        }
        let resolved: Vec<_> = excluded
            .iter()
            .filter_map(|p| p.canonicalize().ok())
            .collect();
        excluded.extend(resolved);
        Self(excluded)
    }

    pub fn inspect(&self, source: &Source) -> Observation {
        use Observation::*;
        let path = Path::new(&source.path);
        let root = Path::new(&source.root);
        let Some(parent) = path.parent() else {
            return Unknown("Missing file path.");
        };
        if !path.is_absolute()
            || !is_video_file(&source.path)
            || path.components().any(|c| matches!(c, Component::ParentDir))
            || (!source.root.is_empty() && !path.starts_with(root))
            || self.0.iter().any(|p| path.starts_with(p))
        {
            return Unknown("Outside the recorded download location.");
        }
        if !parent.canonicalize().is_ok_and(|p| p == parent) {
            return Unknown("Folder unavailable or redirected.");
        }
        let meta = match fs::symlink_metadata(path) {
            Ok(m) if m.is_file() => m,
            Ok(_) => return Unknown("Not a regular download file."),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // A missing file by itself says nothing about adjacent files.
                // Only NZBGet's recorded job folder can be described as empty.
                let empty_folder = source.kind == "nzbget"
                    && root == parent
                    && fs::read_dir(parent).is_ok_and(|mut entries| entries.next().is_none());
                return Absent { empty_folder };
            }
            Err(_) => return Unknown("File metadata unavailable."),
        };
        if source.status == "removed"
            || source
                .retired_size
                .is_some_and(|size| u64::try_from(size) != Ok(meta.len()))
            || (!source.identity.is_empty()
                && !FileIdentity::from_metadata(&meta)
                    .is_ok_and(|id| id.cache_key() == source.identity))
        {
            return Unknown("The path now holds a different file.");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Present {
                key: (meta.dev(), meta.ino()),
                allocated: meta.blocks().saturating_mul(512),
                shared: meta.nlink() > 1,
            }
        }
        #[cfg(not(unix))]
        Unknown("This filesystem cannot report allocation and hardlinks.")
    }
}
