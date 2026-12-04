use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::services::media_info::FileIdentity;
use crate::services::post_processing::is_video_file;
use crate::services::source_numbering::BoundSourceProof;
use crate::services::torrent_file::{self, V1File, V1Pack};

const CONTENT_MISMATCH: &str = "Usenet file does not match the verified pack contents";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FileProof {
    pub(crate) name: String,
    length: u64,
    offset: u64,
    piece_length: u64,
    covered: u64,
    digest: String,
}

pub(super) fn prepare(
    bytes: &[u8],
    proof: &BoundSourceProof,
    nzb_bytes: &[u8],
) -> Result<(Vec<u8>, Vec<FileProof>), String> {
    let mut pack = torrent_file::v1_pack(bytes, &proof.info_hash)
        .ok_or("The published pack byte layout is unavailable")?;
    let names: HashSet<_> = proof.published_files.iter().map(String::as_str).collect();
    let matches = |pack: &V1Pack<'_>| {
        pack.files.len() == names.len()
            && pack.files.iter().all(|f| names.contains(f.path.as_str()))
    };
    // Publisher trees and client manifests may show or omit the pack's
    // top-level directory. Do not strip any inner directory components.
    if !matches(&pack) {
        for file in &mut pack.files {
            let (_, path) = file.path.split_once('/').ok_or(CONTENT_MISMATCH)?;
            file.path = path.to_owned();
        }
        if !matches(&pack) {
            return Err(CONTENT_MISMATCH.into());
        }
    }

    let chosen: HashSet<_> = proof
        .selected_files
        .iter()
        .map(|f| f.name.as_str())
        .collect();
    let mut videos = BTreeMap::new();
    let mut wanted = HashSet::new();
    let mut receipts = Vec::new();
    for file in pack.files.iter().filter(|f| is_video_file(&f.path)) {
        let name = super::basename(&file.path);
        if videos.insert(name, file.length).is_some() {
            return Err("The verified pack has ambiguous NZB filenames".into());
        }
        if chosen.contains(file.path.as_str()) {
            wanted.insert(name);
            receipts.push(FileProof::from_pack(&pack, file).ok_or(
                "The verified pack cannot authenticate the selected file from its own pieces",
            )?);
        }
    }
    if receipts.len() != chosen.len() {
        return Err(CONTENT_MISMATCH.into());
    }
    let nzb = super::nzb::select(nzb_bytes, &videos, &wanted)?;
    Ok((nzb, receipts))
}

impl FileProof {
    fn from_pack(pack: &V1Pack<'_>, file: &V1File) -> Option<Self> {
        let length = pack.piece_length;
        let start = file.offset.div_ceil(length);
        let file_end = file.offset + file.length;
        let end = if file_end == pack.length {
            file_end.div_ceil(length)
        } else {
            file_end / length
        };
        if start >= end {
            return None;
        }
        let offset = start.checked_mul(length)?.checked_sub(file.offset)?;
        let covered = end.checked_mul(length)?.min(file_end) - (file.offset + offset);
        let start = usize::try_from(start.checked_mul(20)?).ok()?;
        let end = usize::try_from(end.checked_mul(20)?).ok()?;
        let proof = Self {
            name: file.path.clone(),
            length: file.length,
            offset,
            piece_length: length,
            covered,
            digest: hex::encode(Sha256::digest(pack.pieces.get(start..end)?)),
        };
        proof.valid().then_some(proof)
    }

    pub(super) fn valid(&self) -> bool {
        (1..=64 * 1024 * 1024).contains(&self.piece_length)
            && self.offset < self.piece_length
            && self.covered > 0
            && self.covered >= self.length.div_ceil(2)
            && self
                .offset
                .checked_add(self.covered)
                .is_some_and(|end| end <= self.length)
            && self.digest.len() == 64
            && self.digest.bytes().all(|b| b.is_ascii_hexdigit())
    }

    pub(super) fn verify(&self, path: &Path) -> Result<FileIdentity, String> {
        let identity = || {
            let metadata = std::fs::symlink_metadata(path).map_err(|_| CONTENT_MISMATCH)?;
            if !metadata.is_file() {
                return Err(CONTENT_MISMATCH);
            }
            FileIdentity::from_metadata(&metadata).map_err(|_| CONTENT_MISMATCH)
        };
        let before = identity()?;
        let mut file = File::open(path).map_err(|_| CONTENT_MISMATCH)?;
        if !self.valid()
            || before.size != self.length
            || FileIdentity::from_metadata(&file.metadata().map_err(|_| CONTENT_MISMATCH)?)
                .map_err(|_| CONTENT_MISMATCH)?
                != before
        {
            return Err(CONTENT_MISMATCH.into());
        }
        file.seek(SeekFrom::Start(self.offset))
            .map_err(|_| CONTENT_MISMATCH)?;
        let mut remaining = self.covered;
        let mut buffer = vec![0; 64 * 1024];
        let mut digest = Sha256::new();
        while remaining > 0 {
            let mut piece = remaining.min(self.piece_length);
            remaining -= piece;
            let mut sha1 = sha1_smol::Sha1::new();
            while piece > 0 {
                let n = piece.min(buffer.len() as u64) as usize;
                file.read_exact(&mut buffer[..n])
                    .map_err(|_| CONTENT_MISMATCH)?;
                sha1.update(&buffer[..n]);
                piece -= n as u64;
            }
            digest.update(sha1.digest().bytes());
        }
        if hex::encode(digest.finalize()) != self.digest || identity()? != before {
            return Err(CONTENT_MISMATCH.into());
        }
        Ok(before)
    }
}
