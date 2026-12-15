//! Evidence for the Companion's generated links only. Missing files, changes to
//! monitoring and release removal with files kept can never create a receipt.
use super::{Path, PathBuf, SqlitePool, error, media, playable_extension};
use crate::services::media_info::FileIdentity;
use serde::Serialize;

// Never cascade with series. Its row and alias have gone by the time a
// successful whole-release deletion is visible to Jellyfin.
pub(crate) async fn migrate(db: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS jellyfin_retirements (
            id INTEGER PRIMARY KEY AUTOINCREMENT, series_id INTEGER NOT NULL,
            source_provider_id INTEGER NOT NULL, alias TEXT NOT NULL, folder TEXT NOT NULL,
            media_root TEXT NOT NULL, paths TEXT NOT NULL, whole_release INTEGER NOT NULL,
            replacement TEXT, replacement_identity TEXT)",
    )
    .execute(db)
    .await?;
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Snapshot {
    retirement_revision: i64,
    retirements: Vec<Receipt>,
}

impl Snapshot {
    /// Keep the guide and the current high-water mark intact. Only large
    /// catalogs need the second serialization pass. The oldest evidence
    /// stays in the database even when it cannot fit in this export.
    pub(super) fn encode(self, catalog: impl Serialize, limit: usize) -> Result<Vec<u8>, String> {
        #[derive(Serialize)]
        struct Export<T> {
            #[serde(flatten)]
            catalog: T,
            #[serde(flatten)]
            changes: Snapshot,
        }
        let mut export = Export {
            catalog,
            changes: self,
        };
        let json = serde_json::to_vec(&export).map_err(error)?;
        if json.len() <= limit {
            return Ok(json);
        }
        let mut overflow = json.len() - limit;
        let receipts = &mut export.changes.retirements;
        let mut count = 0;
        for event in receipts.iter() {
            count += 1;
            let comma = usize::from(count < receipts.len());
            overflow =
                overflow.saturating_sub(serde_json::to_vec(event).map_err(error)?.len() + comma);
            if overflow == 0 {
                break;
            }
        }
        if overflow != 0 {
            return Err(
                "The Jellyfin franchise guide exceeds the Companion catalog size limit".into(),
            );
        }
        receipts.drain(..count);
        serde_json::to_vec(&export).map_err(error)
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Receipt {
    id: i64,
    source_provider_id: i32,
    alias: String,
    paths: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    replacement: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    replacement_bytes: Option<u64>,
    whole_release: bool,
}

fn plain(name: &str) -> bool {
    media::usable_folder_name(name)
        && !name.starts_with('.')
        && name.trim() == name
        && name.len() <= 255
        && !name.chars().any(char::is_control)
}

fn valid_video(path: &str) -> bool {
    path.len() <= 2048 && path.split('/').all(plain) && playable_extension(Path::new(path))
}

// Inconclusive reads must withhold permission without losing the underlying
// evidence. Reuse of a retired path or a changed replacement revokes it.
enum Invalid {
    Retry,
    Revoke,
}

fn identity(path: &Path) -> Result<FileIdentity, Invalid> {
    let meta = path.symlink_metadata().map_err(|_| Invalid::Retry)?;
    if !meta.is_file()
        || meta.len() == 0
        || path.canonicalize().map_err(|_| Invalid::Retry)? != path
    {
        return Err(Invalid::Revoke);
    }
    FileIdentity::from_metadata(&meta).map_err(|_| Invalid::Retry)
}

fn inventory(base: &Path) -> Option<Vec<PathBuf>> {
    let mut files = Vec::new();
    for (count, entry) in walkdir::WalkDir::new(base)
        .follow_root_links(false)
        .into_iter()
        .enumerate()
    {
        let entry = entry.ok()?;
        if count >= super::RELEASE_SCAN_ENTRIES
            || entry.depth() > super::RELEASE_SCAN_DEPTH
            || entry.file_type().is_symlink()
        {
            return None;
        }
        if entry.file_type().is_file() && playable_extension(entry.path()) {
            files.push(entry.into_path());
        }
    }
    Some(files)
}

#[derive(Debug)]
pub(crate) struct Pending {
    series_id: i64,
    folder: String,
    root: PathBuf,
    receipt: Receipt,
}

pub(crate) enum Change<'a> {
    Release(&'a str),
    Episode(&'a Path),
    Upgrade(&'a [PathBuf], &'a Path),
}

// Capture the alias and exact set of regular files before touching the old
// media. Missing evidence only disables automation of the generated view.
pub(crate) async fn capture(
    db: &SqlitePool,
    series_id: i64,
    root: &str,
    change: Change<'_>,
) -> Option<Pending> {
    // The Companion can transfer playback history only for an unambiguous
    // one-to-one replacement. A many-to-one import stays on hold.
    if matches!(change, Change::Upgrade(paths, _) if paths.len() != 1) || root.trim().is_empty() {
        return None;
    }
    let (source_provider_id, folder, alias): (i32, String, String) = sqlx::query_as(
        "SELECT s.anilist_id,s.folder_name,a.folder_name FROM series s
         JOIN series_library_aliases a ON a.series_id=s.id WHERE s.id=?",
    )
    .bind(series_id)
    .fetch_optional(db)
    .await
    .ok()??;
    if source_provider_id == 0 || !plain(&alias) || !media::usable_library_path(&folder) {
        return None;
    }
    let base = Path::new(root).join(&folder);
    let whole_release = matches!(change, Change::Release(_));
    let (old, replacement) = match change {
        Change::Release(expected) if expected == folder => (None, None),
        Change::Release(_) => return None,
        Change::Episode(path) => (Some(vec![path.to_owned()]), None),
        Change::Upgrade(paths, path) => (
            Some(paths.to_vec()),
            Some(path.strip_prefix(&base).ok()?.to_str()?.to_owned()),
        ),
    };
    let root = PathBuf::from(root);
    tokio::task::spawn_blocking(move || {
        let root = root.canonicalize().ok()?;
        if base.canonicalize().ok()? != root.join(&folder) {
            return None;
        }
        let old = match old {
            Some(paths) => paths,
            None => inventory(&base)?,
        };
        let mut paths = Vec::new();
        for file in old {
            let name = file.strip_prefix(&base).ok()?.to_str()?;
            if !valid_video(name) || identity(&root.join(&folder).join(name)).is_err() {
                return None;
            }
            paths.push(name.to_owned());
        }
        paths.sort();
        if paths.is_empty()
            || paths.windows(2).any(|p| p[0] == p[1])
            || replacement.as_ref().is_some_and(|p| {
                !valid_video(p) || paths.contains(p) || gone(&base.join(p)).is_err()
            })
        {
            return None;
        }
        Some(Pending {
            series_id,
            folder,
            root,
            receipt: Receipt {
                id: 0,
                source_provider_id,
                alias,
                paths,
                replacement,
                replacement_bytes: None,
                whole_release,
            },
        })
    })
    .await
    .ok()?
}

fn gone(path: &Path) -> Result<(), Invalid> {
    match path.symlink_metadata() {
        Ok(_) => Err(Invalid::Revoke),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(Invalid::Retry),
    }
}

/// Retire the permission as soon as the path is reused, even if the
/// compatibility view isn't mounted when this import/restore completes.
pub(crate) async fn installed(db: &SqlitePool, file: &Path) {
    let Ok(path) = tokio::fs::canonicalize(file).await else {
        return;
    };
    let Some(path) = path.to_str() else { return };
    if let Err(error) = sqlx::query(
        "DELETE FROM jellyfin_retirements WHERE
            media_root||'/'||folder=?1
            OR (whole_release AND substr(?1,1,length(media_root||'/'||folder||'/'))=media_root||'/'||folder||'/')
            OR EXISTS (SELECT 1 FROM json_each(paths) WHERE media_root||'/'||folder||'/'||value=?1)"
    ).bind(path).execute(db).await {
        tracing::warn!(%error, "Could not withdraw Jellyfin retirement evidence after placement");
    }
}

impl Pending {
    // Only call after a successful recycle/unlink and a committed replacement
    // (if any). Never grant permission from the absence of an old path alone.
    pub(crate) async fn commit(self, db: &SqlitePool) {
        if let Err(error) = self.insert(db).await {
            tracing::warn!(%error, "Could not record Jellyfin retirement evidence");
        }
    }

    async fn insert(self, db: &SqlitePool) -> Result<(), String> {
        let (entry, replacement_identity) = tokio::task::spawn_blocking(move || {
            let base = self.root.join(&self.folder);
            if self.receipt.whole_release && gone(&base).is_err()
                || !self
                    .receipt
                    .paths
                    .iter()
                    .all(|p| gone(&base.join(p)).is_ok())
            {
                return Err("retired paths are still present");
            }
            let installed = self
                .receipt
                .replacement
                .as_ref()
                .map(|p| {
                    identity(&base.join(p))
                        .map(|f| f.cache_key())
                        .map_err(|_| "unverified replacement")
                })
                .transpose()?;
            Ok((self, installed))
        })
        .await
        .map_err(error)??;
        let r = entry.receipt;
        let paths = serde_json::to_string(&r.paths).map_err(error)?;
        if paths.len() > 256 * 1024 {
            return Err("Too many retired paths for automatic reconciliation".into());
        }
        let mut tx = db.begin_with("BEGIN IMMEDIATE").await.map_err(error)?;
        sqlx::query("INSERT INTO jellyfin_retirements(series_id,source_provider_id,alias,folder,media_root,paths,whole_release,replacement,replacement_identity)
            VALUES(?,?,?,?,?,?,?,?,?)")
            .bind(entry.series_id).bind(r.source_provider_id).bind(r.alias).bind(entry.folder)
            .bind(entry.root.to_str().ok_or("Invalid media root")?).bind(paths)
            .bind(r.whole_release).bind(r.replacement).bind(replacement_identity)
            .execute(&mut *tx).await.map_err(error)?;
        sqlx::query("DELETE FROM jellyfin_retirements WHERE id <= last_insert_rowid() - 256")
            .execute(&mut *tx)
            .await
            .map_err(error)?;
        tx.commit().await.map_err(error)
    }
}

#[derive(sqlx::FromRow)]
struct Stored {
    id: i64,
    source_provider_id: i32,
    folder: String,
    alias: String,
    whole_release: bool,
    paths: String,
    replacement: Option<String>,
    replacement_identity: Option<String>,
}

impl Stored {
    fn current(self, root: &Path) -> Result<Receipt, Invalid> {
        let paths: Vec<String> = serde_json::from_str(&self.paths).map_err(|_| Invalid::Revoke)?;
        if self.id <= 0
            || self.source_provider_id == 0
            || !plain(&self.alias)
            || !media::usable_library_path(&self.folder)
            || paths.is_empty()
            || (!self.whole_release && paths.len() != 1)
            || self.replacement.is_some() != self.replacement_identity.is_some()
            || (self.whole_release && self.replacement.is_some())
            || paths.windows(2).any(|p| p[0] >= p[1])
        {
            return Err(Invalid::Revoke);
        }
        let base = root.join(self.folder);
        if self.whole_release {
            gone(&base)?;
        } else if base.canonicalize().map_err(|_| Invalid::Retry)? != base {
            return Err(Invalid::Revoke);
        }
        for path in &paths {
            if !valid_video(path) {
                return Err(Invalid::Revoke);
            }
            gone(&base.join(path))?;
        }
        let replacement_bytes = if let Some(path) = &self.replacement {
            if !valid_video(path) {
                return Err(Invalid::Revoke);
            }
            let file = identity(&base.join(path))?;
            if Some(file.cache_key()) != self.replacement_identity {
                return Err(Invalid::Revoke);
            }
            Some(file.size)
        } else {
            None
        };
        Ok(Receipt {
            id: self.id,
            source_provider_id: self.source_provider_id,
            alias: self.alias,
            paths,
            replacement: self.replacement,
            replacement_bytes,
            whole_release: self.whole_release,
        })
    }
}

pub(super) async fn snapshot(db: &SqlitePool, root: &Path) -> Result<Snapshot, String> {
    let root = tokio::fs::canonicalize(root).await.map_err(error)?;
    let mut tx = db.begin().await.map_err(error)?;
    // The watermark must never go backwards, even after every receipt has
    // been invalidated by a later restore or by reusing a library alias.
    let retirement_revision = sqlx::query_scalar(
        "SELECT coalesce((SELECT seq FROM sqlite_sequence WHERE name='jellyfin_retirements'),0)",
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(error)?;
    let rows = sqlx::query_as::<_, Stored>(
        "SELECT r.* FROM jellyfin_retirements r
         WHERE r.media_root=? AND (
            (r.whole_release=0 AND EXISTS(
                SELECT 1 FROM series s JOIN series_library_aliases a ON a.series_id=s.id
                WHERE s.id=r.series_id AND s.anilist_id=r.source_provider_id
                AND s.folder_name=r.folder AND a.folder_name=r.alias COLLATE BINARY))
            OR (r.whole_release=1 AND NOT EXISTS(
                SELECT 1 FROM series s LEFT JOIN series_library_aliases a ON a.series_id=s.id
                WHERE s.id=r.series_id OR s.anilist_id=r.source_provider_id
                OR s.folder_name=r.folder COLLATE NOCASE OR a.folder_name=r.alias)))
         ORDER BY r.id DESC LIMIT 256",
    )
    .bind(root.to_str().ok_or("Invalid media root")?)
    .fetch_all(&mut *tx)
    .await
    .map_err(error)?;
    tx.commit().await.map_err(error)?;
    let (mut retirements, stale) = tokio::task::spawn_blocking(move || {
        let mut valid = Vec::new();
        let mut stale = Vec::new();
        let mut remaining = 1024 * 1024;
        for row in rows {
            let id = row.id;
            match row.current(&root) {
                Ok(r) => {
                    let size = serde_json::to_vec(&r).map_or(usize::MAX, |v| v.len() + 1);
                    if size > remaining {
                        break;
                    }
                    valid.push(r);
                    remaining -= size;
                }
                Err(Invalid::Revoke) => stale.push(id),
                Err(Invalid::Retry) => continue,
            }
        }
        (valid, stale)
    })
    .await
    .map_err(error)?;
    if !stale.is_empty() {
        sqlx::query(
            "DELETE FROM jellyfin_retirements WHERE id IN (SELECT value FROM json_each(?))",
        )
        .bind(serde_json::to_string(&stale).map_err(error)?)
        .execute(db)
        .await
        .map_err(error)?;
    }
    retirements.reverse();
    Ok(Snapshot {
        retirement_revision,
        retirements,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retirement_export_preserves_the_guide_and_newest_receipts_within_the_byte_limit() {
        let guide = serde_json::json!({ "schemaVersion": 1, "franchises": [{"title":"新しい"}] });
        let event = |id| Receipt {
            id,
            source_provider_id: 1,
            alias: "Alias".into(),
            paths: vec![format!("Season 01/E{id}.mkv")],
            replacement: None,
            replacement_bytes: None,
            whole_release: false,
        };
        let encode = |retirements, limit| {
            Snapshot {
                retirement_revision: 3,
                retirements,
            }
            .encode(&guide, limit)
        };
        let two = encode(vec![event(2), event(3)], usize::MAX).unwrap();
        let none = encode(vec![], usize::MAX).unwrap();
        assert_eq!(
            encode(vec![event(1), event(2), event(3)], two.len()).unwrap(),
            two
        );
        assert_eq!(encode(vec![event(3)], none.len()).unwrap(), none);
        assert!(encode(vec![event(3)], none.len() - 1).is_err());
        let actual: serde_json::Value = serde_json::from_slice(&none).unwrap();
        assert_eq!(actual["retirementRevision"], 3);
        assert_eq!(actual["franchises"], guide["franchises"]);
    }
}
