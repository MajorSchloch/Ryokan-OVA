//! Remove only download videos whose bytes are still present in the library.

use std::{
    collections::HashSet,
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read},
    path::{Component, Path, PathBuf},
};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

use sha2::{Digest, Sha256};

use crate::services::media_info::FileIdentity;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct DownloadCopy {
    pub source: PathBuf,
    pub library: PathBuf,
}

#[derive(Debug, PartialEq, Eq)]
struct FileStamp {
    identity: FileIdentity,
    #[cfg(unix)]
    change_time: (i64, i64),
}

impl FileStamp {
    fn from_metadata(meta: &Metadata) -> Result<Self, String> {
        let identity = FileIdentity::from_metadata(meta).map_err(|error| error.to_string())?;
        Ok(Self {
            identity,
            #[cfg(unix)]
            change_time: (meta.ctime(), meta.ctime_nsec()),
        })
    }
}

struct VerifiedCopy {
    copy: DownloadCopy,
    source: PathStamp,
    library: PathStamp,
}

#[derive(Debug, PartialEq, Eq)]
struct PathStamp {
    parent: Option<(u64, u64)>,
    file: Option<FileStamp>,
}

/// The paths and identities observed during verification. The caller can check
/// durable import ownership and native job state before consuming this batch.
pub(super) struct VerifiedBatch {
    copies: Vec<VerifiedCopy>,
}

impl VerifiedBatch {
    /// Persist the exact pair across worker ticks. A same-size edit with
    /// restored mtime still invalidates the proof via the inode change times.
    pub(super) fn continuity_stamp(&self) -> Option<String> {
        #[cfg(unix)]
        {
            let [pair] = self.copies.as_slice() else {
                return None;
            };
            let source = pair.source.file.as_ref()?;
            let library = pair.library.file.as_ref()?;
            Some(
                serde_json::json!([
                    pair.source.parent?,
                    source.identity.cache_key(),
                    source.change_time,
                    pair.library.parent?,
                    library.identity.cache_key(),
                    library.change_time
                ])
                .to_string(),
            )
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    pub(super) fn sources_absent(&self) -> bool {
        self.copies.iter().all(|pair| pair.source.file.is_none())
    }

    /// Bind the proof to the import receipt, in the same order as the input
    /// pairs. An absent source is valid when retrying after an earlier unlink.
    pub(super) fn matches_import(&self, identities: &[(&str, &str)]) -> bool {
        self.required_retirements(identities)
            .is_ok_and(|retirements| retirements.is_empty())
    }

    /// The caller must check a completed retirement receipt for every changed
    /// library file in the result. A present original always needs its original
    /// source and library identity as well as the byte check in prepare_cleanup.
    pub(super) fn required_retirements(
        &self,
        identities: &[(&str, &str)],
    ) -> Result<Vec<(usize, String)>, String> {
        if self.copies.len() != identities.len() {
            return Err("The number of import files changed".into());
        }
        let mut retired = Vec::new();
        for (index, (pair, &(original, installed))) in
            self.copies.iter().zip(identities).enumerate()
        {
            let library = pair
                .library
                .file
                .as_ref()
                .ok_or("The imported library copy is absent")?;
            let current = library.identity.cache_key();
            if let Some(source) = &pair.source.file {
                if source.identity.cache_key() != original || current != installed {
                    return Err("An imported source or its library copy changed".into());
                }
            } else if current != installed {
                retired.push((index, current));
            }
        }
        Ok(retired)
    }

    pub(super) fn recheck(&self) -> Result<(), String> {
        for pair in &self.copies {
            check_unchanged(pair)?;
        }
        Ok(())
    }

    /// Move the public download name into a private directory before deletion.
    /// The caller records the staging path durably before invoking this.
    pub(super) fn retire_isolated(self, stage: &Path) -> Result<(), String> {
        #[cfg(unix)]
        {
            self.isolate_and_remove(stage, || {})
        }
        #[cfg(not(unix))]
        {
            let _ = stage;
            Err("Automatic source retirement requires exclusive filesystem staging".into())
        }
    }

    #[cfg(unix)]
    fn isolate_and_remove(self, stage: &Path, before_move: impl FnOnce()) -> Result<(), String> {
        use crate::services::folder_cleanup::{move_directory, sync_dir};
        use std::os::unix::fs::DirBuilderExt;
        let [pair]: [VerifiedCopy; 1] = self
            .copies
            .try_into()
            .map_err(|_| "Expected one download file")?;
        let expected = pair
            .source
            .file
            .as_ref()
            .ok_or("Verified download disappeared")?;
        let root = stage.parent().ok_or("Missing staging directory")?;
        let parent = pair
            .copy
            .source
            .parent()
            .ok_or("Missing source directory")?;
        // Completed NZBGet files are in a job folder. Retired standalone
        // torrent files are direct children of the dedicated download root.
        if parent.parent() != root.parent() && Some(parent) != root.parent() {
            return Err("Staging is outside the download volume".into());
        }
        let source = OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(&pair.copy.source)
            .map_err(|e| path_error(&pair.copy.source, e))?;
        check_unchanged(&pair)?;
        check_open_file(&source, &pair.copy.source, expected)?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(root)
            .map_err(|e| path_error(root, e))?;
        let stage_parent = check_directory(root)?.ok_or("Staging directory disappeared")?;
        before_move();
        move_directory(&pair.copy.source, stage).map_err(|e| path_error(stage, e))?;
        sync_dir(parent)
            .and_then(|_| sync_dir(root))
            .and_then(|_| sync_dir(root.parent().unwrap()))
            .map_err(|e| path_error(stage, e))?;
        let held = source.metadata().map_err(|e| path_error(stage, e))?;
        let staged = path_stamp(stage)?;
        if staged.parent != Some(stage_parent)
            || staged
                .file
                .as_ref()
                .is_none_or(|f| f.identity != expected.identity)
            || held.nlink() != 1
            || FileIdentity::from_metadata(&held).ok().as_ref() != Some(&expected.identity)
            || path_stamp(&pair.copy.library)? != pair.library
        {
            return Err(
                "A file changed during staging. Check the original and the private staging path."
                    .into(),
            );
        }
        // The source name can now be reused freely. Only remove the file in
        // our fresh, mode-0700 directory, retaining the pinned library check.
        let staged_pair = VerifiedCopy {
            copy: DownloadCopy {
                source: stage.into(),
                library: pair.copy.library.clone(),
            },
            source: staged,
            library: pair.library,
        };
        unlink(&staged_pair)?;
        sync_dir(root)
            .and_then(|_| fs::remove_dir(root))
            .and_then(|_| sync_dir(root.parent().unwrap()))
            .map_err(|e| path_error(stage, e))
    }

    /// Return the input indices actually unlinked. Already absent sources
    /// can complete a history retry but cannot attest a new removal.
    pub(super) async fn remove(self) -> Result<Vec<usize>, String> {
        tokio::task::spawn_blocking(move || remove_verified(&self.copies))
            .await
            .map_err(|error| format!("Download copy removal failed: {error}"))?
    }
}

pub(super) async fn prepare_cleanup(
    source_root: &Path,
    media_root: &Path,
    copies: &[DownloadCopy],
) -> Result<VerifiedBatch, String> {
    let source_root = source_root.to_path_buf();
    let media_root = media_root.to_path_buf();
    let copies = copies.to_vec();
    tokio::task::spawn_blocking(move || {
        verify_copies(&source_root, &media_root, &copies, verify_exact_copy)
    })
    .await
    .map_err(|error| format!("Download copy check failed: {error}"))?
}

fn verify_copies(
    source_root: &Path,
    media_root: &Path,
    copies: &[DownloadCopy],
    verify: impl Fn(&DownloadCopy, &FileStamp, &FileStamp) -> Result<(), String>,
) -> Result<VerifiedBatch, String> {
    let source_directory = check_directory(source_root)?;
    let media_directory = check_directory(media_root)?;
    if source_root.starts_with(media_root)
        || media_root.starts_with(source_root)
        || (source_directory.is_some() && source_directory == media_directory)
    {
        return Err("Download and library directories overlap".into());
    }
    let mut source_paths = HashSet::new();
    let mut library_paths = HashSet::new();
    let mut source_entries = HashSet::new();
    let mut library_entries = HashSet::new();
    let mut verified = Vec::with_capacity(copies.len());
    for copy in copies {
        check_video_path(&copy.source, source_root)?;
        check_video_path(&copy.library, media_root)?;
        if !source_paths.insert(&copy.source) || !library_paths.insert(&copy.library) {
            return Err("Download copy list repeats a source or library path".into());
        }
        let source = path_stamp(&copy.source)?;
        let library = path_stamp(&copy.library)?;
        // Bind mounts can give one directory entry two canonical paths.
        if source
            .parent
            .is_some_and(|parent| !source_entries.insert((parent, copy.source.file_name())))
            || library
                .parent
                .is_some_and(|parent| !library_entries.insert((parent, copy.library.file_name())))
        {
            return Err("Download copy list repeats a physical directory entry".into());
        }
        let retained = library
            .file
            .as_ref()
            .ok_or_else(|| format!("Library copy is missing: {}", copy.library.display()))?;
        if let Some(original) = &source.file {
            verify(copy, original, retained)?;
        }
        verified.push(VerifiedCopy {
            copy: copy.clone(),
            source,
            library,
        });
    }
    if !source_entries.is_disjoint(&library_entries) {
        return Err("A download and library path name the same physical directory entry".into());
    }
    Ok(VerifiedBatch { copies: verified })
}

fn verify_exact_copy(
    copy: &DownloadCopy,
    original: &FileStamp,
    retained: &FileStamp,
) -> Result<(), String> {
    let same_inode = original.identity.device.is_some()
        && original.identity.inode.is_some()
        && original.identity == retained.identity;
    if !same_inode
        && (original.identity.size != retained.identity.size
            || hash_file(&copy.source, original)? != hash_file(&copy.library, retained)?)
    {
        return Err(format!(
            "Download and library copies differ: {}",
            copy.source.display()
        ));
    }
    Ok(())
}

/// Hold the same pathname, parent and inode stamps across the Tdarr and track
/// checks as the byte-identical cleanup uses across its comparison.
pub(super) fn snapshot_retained(
    source_root: &Path,
    media_root: &Path,
    copy: DownloadCopy,
    source_key: &str,
) -> Result<(VerifiedBatch, FileIdentity), String> {
    let batch = verify_copies(source_root, media_root, &[copy], |copy, source, _| {
        if source.identity.inode.is_none() || source.identity.device.is_none() {
            return Err("Cannot verify the original file's filesystem identity".into());
        }
        #[cfg(unix)]
        if fs::symlink_metadata(&copy.source)
            .map_err(|error| path_error(&copy.source, error))?
            .nlink()
            != 1
        {
            return Err("The original still has another hard link".into());
        }
        if source.identity.cache_key() != source_key {
            return Err("The original download file changed since import".into());
        }
        Ok(())
    })?;
    let pair = &batch.copies[0];
    if pair.source.file.is_none() {
        return Err("The original download file is absent".into());
    }
    let identity = pair
        .library
        .file
        .as_ref()
        .expect("verified library file")
        .identity
        .clone();
    Ok((batch, identity))
}

fn check_directory(path: &Path) -> Result<Option<(u64, u64)>, String> {
    let metadata = fs::symlink_metadata(path).map_err(|error| path_error(path, error))?;
    if !path.is_absolute()
        || !metadata.is_dir()
        || fs::canonicalize(path).map_err(|error| path_error(path, error))? != path
    {
        return Err(format!("Directory must be canonical: {}", path.display()));
    }
    #[cfg(unix)]
    return Ok(Some((metadata.dev(), metadata.ino())));
    #[cfg(not(unix))]
    Ok(None)
}

fn check_video_path(path: &Path, root: &Path) -> Result<(), String> {
    if !path.strip_prefix(root).is_ok_and(|relative| {
        relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    }) || !path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(super::is_video_file)
    {
        return Err(format!(
            "Video path is outside its directory or invalid: {}",
            path.display()
        ));
    }
    Ok(())
}

fn path_stamp(path: &Path) -> Result<PathStamp, String> {
    let parent = path.parent().expect("validated video path has a parent");
    let parent = check_directory(parent)?;
    let file = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Some(FileStamp::from_metadata(&metadata)?),
        Ok(_) => return Err(format!("Expected a regular video: {}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(path_error(path, error)),
    };
    Ok(PathStamp { parent, file })
}

fn hash_file(path: &Path, expected: &FileStamp) -> Result<[u8; 32], String> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    let mut file = options
        .open(path)
        .map_err(|error| path_error(path, error))?;
    check_open_file(&file, path, expected)?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 256 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| path_error(path, error))?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    check_open_file(&file, path, expected)?;
    Ok(hash.finalize().into())
}

fn check_open_file(file: &File, path: &Path, expected: &FileStamp) -> Result<(), String> {
    let metadata = file.metadata().map_err(|error| path_error(path, error))?;
    if !metadata.is_file() || FileStamp::from_metadata(&metadata)? != *expected {
        return Err(format!("Video changed during proof: {}", path.display()));
    }
    Ok(())
}

fn check_unchanged(pair: &VerifiedCopy) -> Result<(), String> {
    if path_stamp(&pair.copy.source)? != pair.source
        || path_stamp(&pair.copy.library)? != pair.library
    {
        return Err(format!(
            "Download or library video changed during proof: {}",
            pair.copy.source.display()
        ));
    }
    Ok(())
}

fn remove_verified(verified: &[VerifiedCopy]) -> Result<Vec<usize>, String> {
    for pair in verified {
        check_unchanged(pair)?;
    }
    let mut removed = Vec::new();
    for (index, pair) in verified.iter().enumerate() {
        if pair.source.file.is_some() {
            unlink(pair)?;
            removed.push(index);
        }
    }
    Ok(removed)
}

#[cfg(unix)]
fn unlink(pair: &VerifiedCopy) -> Result<(), String> {
    use nix::unistd::{UnlinkatFlags, unlinkat};

    let path = &pair.copy.source;
    let parent = path.parent().expect("validated video path has a parent");
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
        .open(parent)
        .map_err(|error| path_error(parent, error))?;
    check_unchanged(pair)?;
    let opened = dir.metadata().map_err(|error| path_error(parent, error))?;
    if Some((opened.dev(), opened.ino())) != pair.source.parent {
        return Err(format!("Download directory changed: {}", parent.display()));
    }
    let name = path.file_name().expect("validated video path has a name");
    unlinkat(&dir, name, UnlinkatFlags::NoRemoveDir).map_err(|error| path_error(path, error))
}

#[cfg(not(unix))]
fn unlink(pair: &VerifiedCopy) -> Result<(), String> {
    check_unchanged(pair)?;
    fs::remove_file(&pair.copy.source).map_err(|error| path_error(&pair.copy.source, error))
}

fn path_error(path: &Path, error: impl std::fmt::Display) -> String {
    format!("{}: {error}", path.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn verify_and_remove(
        source_root: &Path,
        media_root: &Path,
        copies: &[DownloadCopy],
    ) -> Result<Vec<usize>, String> {
        prepare_cleanup(source_root, media_root, copies)
            .await?
            .remove()
            .await
    }

    struct Fixture {
        _root: tempfile::TempDir,
        downloads: PathBuf,
        library: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let base = root.path().canonicalize().unwrap();
            let downloads = base.join("downloads");
            let library = base.join("library");
            fs::create_dir(&downloads).unwrap();
            fs::create_dir(&library).unwrap();
            Self {
                _root: root,
                downloads,
                library,
            }
        }

        fn pair(&self, name: &str, library_bytes: Option<&[u8]>) -> DownloadCopy {
            let source = self.downloads.join(name);
            let library = self.library.join(name);
            fs::write(&source, b"original video").unwrap();
            if let Some(library_bytes) = library_bytes {
                fs::write(&library, library_bytes).unwrap();
            } else {
                fs::hard_link(&source, &library).unwrap();
            }
            DownloadCopy { source, library }
        }
    }

    #[tokio::test]
    async fn removes_verified_copy_and_hardlink_and_retries_after_success() {
        let fixture = Fixture::new();
        let copies = [
            fixture.pair("copy.mkv", Some(b"original video")),
            fixture.pair("absent.mkv", None),
            fixture.pair("link.mkv", None),
        ];
        fs::remove_file(&copies[1].source).unwrap();
        let sidecar = fixture.downloads.join("copy.en.srt");
        fs::write(&sidecar, b"subtitles").unwrap();
        assert_eq!(
            verify_and_remove(&fixture.downloads, &fixture.library, &copies).await,
            Ok(vec![0, 2])
        );
        for pair in &copies {
            assert!(!pair.source.exists());
            assert_eq!(fs::read(&pair.library).unwrap(), b"original video");
        }
        assert!(sidecar.exists());
        assert!(
            verify_and_remove(&fixture.downloads, &fixture.library, &copies)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn preflights_all_files_and_preserves_same_size_different_source() {
        let fixture = Fixture::new();
        let copies = [
            fixture.pair("exact.mkv", None),
            fixture.pair("different.mkv", Some(b"different data")),
        ];
        assert!(
            verify_and_remove(&fixture.downloads, &fixture.library, &copies)
                .await
                .is_err()
        );
        assert!(copies.iter().all(|pair| pair.source.exists()));
    }

    #[tokio::test]
    async fn library_replacement_after_proof_preserves_the_entire_set() {
        let fixture = Fixture::new();
        let copies = [
            fixture.pair("unchanged.mkv", None),
            fixture.pair("changed.mkv", None),
        ];
        let verified = prepare_cleanup(&fixture.downloads, &fixture.library, &copies)
            .await
            .unwrap();
        let replacement = fixture.library.join("new.mkv");
        fs::write(&replacement, b"transcoded video").unwrap();
        fs::rename(&replacement, &copies[1].library).unwrap();
        assert!(verified.remove().await.is_err());
        assert!(copies.iter().all(|pair| pair.source.exists()));
    }

    #[tokio::test]
    async fn equal_new_files_do_not_match_the_old_import_receipt() {
        let fixture = Fixture::new();
        let pair = fixture.pair("replace.mkv", None);
        let original = FileStamp::from_metadata(&fs::metadata(&pair.source).unwrap())
            .unwrap()
            .identity
            .cache_key();
        let copies = [pair];
        let expected = [(original.as_str(), original.as_str())];
        let verified = prepare_cleanup(&fixture.downloads, &fixture.library, &copies)
            .await
            .unwrap();
        assert!(verified.matches_import(&expected));

        let replacement = fixture.pair("replacement.mkv", None);
        fs::rename(replacement.source, &copies[0].source).unwrap();
        fs::rename(replacement.library, &copies[0].library).unwrap();
        let verified = prepare_cleanup(&fixture.downloads, &fixture.library, &copies)
            .await
            .unwrap();
        assert!(!verified.matches_import(&expected));
        assert!(copies[0].source.exists());
    }

    #[tokio::test]
    async fn rejects_overlapping_roots_and_library_paths() {
        let fixture = Fixture::new();
        let pair = fixture.pair("same.mkv", None);
        let overlap = fixture.downloads.join("overlap");
        fs::create_dir(&overlap).unwrap();
        assert!(
            verify_and_remove(&fixture.downloads, &overlap, std::slice::from_ref(&pair))
                .await
                .is_err()
        );
        let outside = DownloadCopy {
            source: pair.source.clone(),
            library: pair.source.clone(),
        };
        assert!(
            verify_and_remove(&fixture.downloads, &fixture.library, &[outside])
                .await
                .is_err()
        );
        assert!(pair.source.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_symlinked_parent_and_missing_retained_video_on_retry() {
        let fixture = Fixture::new();
        let pair = fixture.pair("exact.mkv", None);
        let alias = fixture.downloads.join("alias");
        std::os::unix::fs::symlink(&fixture.downloads, &alias).unwrap();
        let through_alias = DownloadCopy {
            source: alias.join("exact.mkv"),
            library: pair.library.clone(),
        };
        assert!(
            verify_and_remove(&fixture.downloads, &fixture.library, &[through_alias])
                .await
                .is_err()
        );
        assert!(pair.source.exists());
        fs::remove_file(&pair.source).unwrap();
        fs::remove_file(&pair.library).unwrap();
        assert!(
            verify_and_remove(&fixture.downloads, &fixture.library, &[pair])
                .await
                .is_err()
        );
    }
}

#[cfg(all(test, unix))]
mod staged_tests {
    use super::*;
    #[test]
    fn swapping_the_public_filename_cannot_unlink_the_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let downloads = base.join("downloads");
        let job = downloads.join("job");
        let library = base.join("library");
        fs::create_dir_all(&job).unwrap();
        fs::create_dir(&library).unwrap();
        let old = job.join("file.mkv");
        let current = library.join("episode.mkv");
        fs::write(&old, b"reviewed").unwrap();
        fs::write(&current, b"installed").unwrap();
        let key = FileIdentity::from_metadata(&fs::metadata(&old).unwrap())
            .unwrap()
            .cache_key();
        let (proof, _) = snapshot_retained(
            &job,
            &library,
            DownloadCopy {
                source: old.clone(),
                library: current.clone(),
            },
            &key,
        )
        .unwrap();
        let kept = job.join("reviewed.mkv");
        let stage = downloads.join(".new-private-directory/original.mkv");
        let error = proof
            .isolate_and_remove(&stage, || {
                fs::rename(&old, &kept).unwrap();
                fs::write(&old, b"unexpected new job").unwrap();
            })
            .unwrap_err();
        assert!(error.contains("staging"), "{error}");
        assert_eq!(fs::read(&kept).unwrap(), b"reviewed");
        assert_eq!(fs::read(&stage).unwrap(), b"unexpected new job");
        assert_eq!(fs::read(&current).unwrap(), b"installed");
    }
}
