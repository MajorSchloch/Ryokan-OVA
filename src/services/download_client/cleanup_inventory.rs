//! Native clients can see local files through a different path, including a
//! bind mount. Compare inode identities as well as the reported path spelling.
use std::{
    collections::BTreeSet,
    fs,
    path::{Component, Path},
};

pub(super) async fn ensure_disjoint(
    source: &str,
    roots: BTreeSet<String>,
    visible_dirs: BTreeSet<String>,
) -> Result<(), String> {
    let source = source.to_owned();
    tokio::task::spawn_blocking(move || {
        check_paths(Path::new(&source), &roots)?;
        // A guessed prefix for an inaccessible foreign client's mount cannot
        // exclude a second view of this source. Require its reported location
        // (or the parent of an old job directory) to be visible to Ryokan.
        for value in visible_dirs {
            let path = Path::new(&value);
            if !path.is_absolute() || !fs::metadata(path).is_ok_and(|m| m.is_dir()) {
                return Err(
                    "A native download directory is unavailable in Ryokan's filesystem".into(),
                );
            }
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(unix)]
fn check_paths(source: &Path, roots: &BTreeSet<String>) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let mut ancestors = Vec::new();
    let mut directory = false;
    for ancestor in source.ancestors() {
        let metadata =
            fs::metadata(ancestor).map_err(|e| format!("Cannot verify cleanup location: {e}"))?;
        if ancestor == source {
            directory = metadata.is_dir();
        }
        ancestors.push((ancestor, metadata.dev(), metadata.ino()));
    }
    for raw in roots {
        let root = Path::new(raw);
        if !root.is_absolute()
            || root
                .components()
                .any(|part| matches!(part, Component::ParentDir))
        {
            return Err("A download client reported an unsafe job path".into());
        }
        if source.starts_with(root) || root.starts_with(source) {
            return Err("Another native job may still use this download file".into());
        }
        // A reported path can be absent on this host (e.g. a remote
        // container's path or a purged NZB directory). Use its first existing
        // ancestor and remaining components to compare it through mount aliases.
        for ancestor in root.ancestors() {
            let metadata = match fs::metadata(ancestor) {
                Ok(metadata) => metadata,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("Cannot verify a native job directory: {e}")),
            };
            let rest = root
                .strip_prefix(ancestor)
                .map_err(|_| "Invalid native job path")?;
            for &(path, dev, ino) in &ancestors {
                if dev == metadata.dev() && ino == metadata.ino() {
                    let mapped = path.join(rest);
                    if source.starts_with(&mapped) || mapped.starts_with(source) {
                        return Err("Another native job may still use this download file".into());
                    }
                }
            }
            if !directory {
                break;
            }
            // A whole intermediate directory can also contain an existing
            // file reached through another mount or a symlink. Check the
            // resolved path and continue up through the mount's ancestors.
            if fs::canonicalize(ancestor)
                .map_err(|e| format!("Cannot resolve a native job directory: {e}"))?
                .starts_with(source)
            {
                return Err("Another native job may still use this download folder".into());
            }
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_paths(_: &Path, _: &BTreeSet<String>) -> Result<(), String> {
    Err("Native download ownership verification needs filesystem identities".into())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[test]
    fn checks_component_boundaries_and_linked_native_roots() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("job");
        fs::create_dir(&root).unwrap();
        let source = root.join("episode.mkv");
        fs::write(&source, b"retained").unwrap();
        let alias = base.join("other-mount");
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        let check = |path: &Path| {
            check_paths(
                &source,
                &BTreeSet::from([path.to_str().unwrap().to_owned()]),
            )
        };
        assert!(check(&base.join("job-extra")).is_ok());
        assert!(check(&root.join("another.mkv")).is_ok());
        assert!(check(&alias).is_err());
        assert!(check(&alias.join("episode.mkv")).is_err());
        assert!(check(Path::new("unknown")).is_err());
        let link = base.join("linked-episode.mkv");
        std::os::unix::fs::symlink(&source, &link).unwrap();
        for path in [link, alias.join("episode.mkv")] {
            assert!(
                check_paths(&root, &BTreeSet::from([path.to_str().unwrap().to_owned()])).is_err()
            );
        }
    }
}
