//! Authenticate every byte of each v1 piece, including adjacent files. Only
//! the selected file's prefix is ever exposed to the container parser.
use super::{
    Path, Read, checked_path, fs,
    torrent_file::{V1File, V1Pack},
};
use std::io::{Seek, SeekFrom};

const PREFIX: usize = 256 << 10;
pub(super) const BUDGET: u64 = 32 << 20;

fn read(base: &Path, file: &V1File, offset: u64, buf: &mut [u8]) -> Option<()> {
    let path = base.join(&file.path);
    checked_path(&path).ok()?;
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > file.length {
        return None;
    }
    let mut f = fs::File::open(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let opened = f.metadata().ok()?;
        if opened.nlink() != 1 || opened.ino() != meta.ino() || opened.dev() != meta.dev() {
            return None;
        }
    }
    f.seek(SeekFrom::Start(offset)).ok()?;
    f.read_exact(buf).ok()
}

fn piece(pack: &V1Pack<'_>, base: &Path, start: u64, budget: &mut u64) -> Option<Vec<u8>> {
    let end = (start + pack.piece_length).min(pack.length);
    *budget = budget.checked_sub(end - start)?;
    let mut bytes = vec![0; (end - start) as usize];
    let first = pack.files.partition_point(|f| f.offset + f.length <= start);
    let mut filled = 0;
    for file in pack.files[first..].iter().take(32) {
        let lo = file.offset.max(start);
        let hi = end.min(file.offset + file.length);
        if hi > lo {
            read(
                base,
                file,
                lo - file.offset,
                &mut bytes[(lo - start) as usize..(hi - start) as usize],
            )?;
            filled += hi - lo;
        }
        if hi == end {
            break;
        }
    }
    let i = usize::try_from(start / pack.piece_length)
        .ok()?
        .checked_mul(20)?;
    (filled == end - start
        && sha1_smol::Sha1::from(&bytes[..]).digest().bytes() == pack.pieces.get(i..i + 20)?)
    .then_some(bytes)
}

pub(super) fn verified_prefix(
    pack: &V1Pack<'_>,
    base: &Path,
    index: usize,
    budget: &mut u64,
) -> Option<Vec<u8>> {
    let file = pack.files.get(index)?;
    if !(16384..=16 << 20).contains(&pack.piece_length)
        || !file.path.to_ascii_lowercase().ends_with(".mkv")
    {
        return None;
    }
    // A sparse file may have none of the relevant pieces yet. This cheap
    // read is only a hint, never a source of facts.
    let mut magic = [0; 4];
    read(base, file, 0, &mut magic)?;
    if magic != [0x1a, 0x45, 0xdf, 0xa3] {
        return None;
    }
    let offset = file.offset % pack.piece_length;
    let start = file.offset - offset;
    let bytes = piece(pack, base, start, budget)?;
    let cap = file.length.min(PREFIX as u64) as usize;
    let mut prefix = bytes[offset as usize..].to_vec();
    prefix.truncate(cap);
    if prefix.len() < cap.min(65536)
        && let Some(next) = piece(pack, base, start + pack.piece_length, budget)
    {
        prefix.extend_from_slice(&next[..next.len().min(cap - prefix.len())]);
    }
    Some(prefix)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selected_header_uses_whole_shared_piece_but_never_skipped_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let mut bytes = vec![1; 16384];
        bytes[123..127].copy_from_slice(&[0x1a, 0x45, 0xdf, 0xa3]);
        let hash = sha1_smol::Sha1::from(&bytes[..]).digest().bytes();
        let pack = V1Pack {
            piece_length: 16384,
            pieces: &hash,
            length: 16384,
            files: vec![
                V1File {
                    path: "skip.mkv".into(),
                    offset: 0,
                    length: 123,
                },
                V1File {
                    path: "episode.mkv".into(),
                    offset: 123,
                    length: 16000,
                },
                V1File {
                    path: "tail.mkv".into(),
                    offset: 16123,
                    length: 261,
                },
            ],
        };
        let prefix = || verified_prefix(&pack, &base, 1, &mut 32768);
        fs::write(base.join("episode.mkv"), &bytes[123..16123]).unwrap();
        fs::write(base.join("tail.mkv"), &bytes[16123..]).unwrap();
        assert_eq!(prefix(), None);
        fs::write(base.join("skip.mkv"), [0; 123]).unwrap();
        assert_eq!(prefix(), None);
        fs::write(base.join("skip.mkv"), &bytes[..123]).unwrap();
        assert_eq!(prefix().unwrap(), &bytes[123..16123]);
        assert_eq!(verified_prefix(&pack, &base, 1, &mut 1024), None);
        #[cfg(unix)]
        {
            fs::hard_link(base.join("tail.mkv"), base.join("other")).unwrap();
            assert_eq!(prefix(), None);
        }
    }
}
