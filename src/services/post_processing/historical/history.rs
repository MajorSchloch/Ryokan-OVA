//! An old path is only a lookup key. It cannot attest a transcode by itself.
use crate::services::media_info::FileIdentity;
use serde::Deserialize;
use std::{
    io::Read,
    path::{Path, PathBuf},
};

#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Rename {
    series_id: i64,
    before: PathBuf,
    after: PathBuf,
    identity: String,
}

#[derive(Default)]
pub(super) struct Archive {
    database: PathBuf,
    moves: Vec<Rename>,
}

impl Archive {
    pub(super) fn load(directory: Option<PathBuf>) -> Result<Self, String> {
        let Some(directory) = directory else {
            return Ok(Self::default());
        };
        let path = directory.join("renames.json");
        const LIMIT: u64 = 8 * 1024 * 1024;
        if !path.is_absolute()
            || path.canonicalize().ok().as_ref() != Some(&path)
            || !path.is_file()
        {
            return Err("Missing or redirected rename manifest".into());
        }
        let mut bytes = Vec::new();
        std::fs::File::open(&path)
            .and_then(|f| f.take(LIMIT + 1).read_to_end(&mut bytes))
            .map_err(|_| "Cannot read the rename manifest")?;
        if bytes.len() as u64 > LIMIT {
            return Err("Rename manifest exceeds 8 MiB".into());
        }
        let moves =
            serde_json::from_slice(&bytes).map_err(|_| "Invalid historical renames.json")?;
        Ok(Self {
            database: directory.join("tdarr-before.sqlite"),
            moves,
        })
    }

    pub(super) fn recheck(&self) -> Result<(), String> {
        if let Some(dir) = self.database.parent()
            && Self::load(Some(dir.to_owned()))?.moves != self.moves
        {
            return Err("The rename manifest changed during verification".into());
        }
        Ok(())
    }

    pub(super) fn resolve(
        &self,
        path: &Path,
        filename: &str,
        series: i64,
        identity: &FileIdentity,
    ) -> Result<Option<(&Path, &Path)>, String> {
        if filename.is_empty()
            || Path::new(filename).file_name().and_then(|n| n.to_str()) != Some(filename)
        {
            return Err("Invalid file name in the original import".into());
        }
        let mut matches = self.moves.iter().filter(|r| r.after == path);
        let Some(rename) = matches.next() else {
            if path.file_name().and_then(|s| s.to_str()) == Some(filename)
                && !self.moves.iter().any(|r| r.before == path)
            {
                return Ok(None);
            }
            return Err("No rename record connects the import to this file".into());
        };
        if matches.next().is_some()
            || rename.series_id != series
            || rename.before == path
            || rename.before.parent() != path.parent()
            || rename.before.file_name().and_then(|s| s.to_str()) != Some(filename)
            || rename.identity != identity.cache_key()
            || self
                .moves
                .iter()
                .filter(|r| r.before == rename.before)
                .count()
                != 1
            || self
                .moves
                .iter()
                .any(|r| r.before == path || r.after == rename.before)
        {
            return Err("Conflicting rename, release or current file identity".into());
        }
        Ok(Some((&rename.before, &self.database)))
    }
}
