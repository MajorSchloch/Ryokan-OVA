//! Only the rejected video may be retired. A small, matching release note
//! may coexist with it. Never follow, parse as markup, move or unlink the note.
use crate::services::media_info::FileIdentity;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::Path;

const MAX_NFO: u64 = 64 * 1024;
pub(super) const OTHER: &str =
    "Expected one independent MKV, optionally with one matching plain-text NFO";

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Stamp {
    name: String,
    identity: FileIdentity,
    digest: [u8; 32],
}

fn independent(m: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        m.is_file() && m.nlink() == 1
    }
    #[cfg(not(unix))]
    {
        let _ = m;
        false
    }
}

fn note(path: &Path, name: String, meta: fs::Metadata) -> Result<Stamp, String> {
    if !independent(&meta) || !(1..=MAX_NFO).contains(&meta.len()) {
        return Err(OTHER.into());
    }
    let identity = FileIdentity::from_metadata(&meta).map_err(|_| OTHER)?;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    }
    let mut f = options.open(path).map_err(|_| OTHER)?;
    let verify = |m: fs::Metadata| {
        independent(&m) && FileIdentity::from_metadata(&m).ok().as_ref() == Some(&identity)
    };
    if !verify(f.metadata().map_err(|_| OTHER)?) {
        return Err(OTHER.into());
    }
    let mut bytes = Vec::new();
    (&mut f)
        .take(MAX_NFO + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| OTHER)?;
    let text = std::str::from_utf8(&bytes).map_err(|_| OTHER)?;
    if bytes.len() as u64 != identity.size
        || text.trim().is_empty()
        || text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
        || !verify(f.metadata().map_err(|_| OTHER)?)
        || !verify(fs::symlink_metadata(path).map_err(|_| OTHER)?)
    {
        return Err(OTHER.into());
    }
    Ok(Stamp {
        name,
        identity,
        digest: Sha256::digest(&bytes).into(),
    })
}

/// A directory listing alone cannot authorize an unlink. Preserve the observed
/// NFO identity and digest across the long comparison and the final lock.
pub(super) fn inspect(root: &Path, video_name: &str) -> Result<Option<Stamp>, String> {
    let video = Path::new(video_name);
    if video.file_name().and_then(|s| s.to_str()) != Some(video_name)
        || !video
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("mkv"))
        || !fs::symlink_metadata(root).is_ok_and(|m| m.is_dir())
    {
        return Err(OTHER.into());
    }
    let mut seen = false;
    let mut stamp = None;
    for entry in fs::read_dir(root).map_err(|_| OTHER)? {
        let entry = entry.map_err(|_| OTHER)?;
        let name = entry.file_name().into_string().map_err(|_| OTHER)?;
        let meta = fs::symlink_metadata(entry.path()).map_err(|_| OTHER)?;
        if name == video_name && independent(&meta) {
            seen = true;
        } else if stamp.is_none()
            && entry
                .path()
                .extension()
                .is_some_and(|s| s.eq_ignore_ascii_case("nfo"))
            && entry.path().file_stem() == video.file_stem()
        {
            if !independent(&meta) {
                return Err(OTHER.into());
            }
            #[cfg(target_os = "linux")]
            if super::collection::mount(&entry.path())? != super::collection::mount(root)? {
                return Err(OTHER.into());
            }
            stamp = Some(note(&entry.path(), name, meta)?);
        } else {
            return Err(OTHER.into());
        }
    }
    if !seen {
        return Err("Download file is missing".into());
    }
    Ok(stamp)
}
