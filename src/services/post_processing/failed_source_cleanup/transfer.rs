//! Content continuity across a planned storage move. Original receipts stay
//! immutable. A hash can corroborate an existing owner, never establish one.
use std::{
    fs,
    io::Read,
    path::Path,
    time::{Duration, Instant},
};

use super::{Rejection, Replacement};
use crate::services::{
    media_info::FileIdentity,
    paths,
    post_processing::nzbget_cleanup_files::{DownloadCopy, VerifiedBatch, snapshot_retained},
};
use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, SqlitePool};

// Only the optional continuity evidence reads this much. Do not change
// ordinary exact-identity cleanup eligibility for unusually large episodes.
const MAX_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const CHANGED: &str = "The file changed during storage transfer verification";
const UNPROVEN: &str = "File identity changed without a matching pre-move content receipt";

pub(super) async fn migrate(db: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS failed_source_fingerprints (
         rejection_id INTEGER NOT NULL REFERENCES failed_source_checks(rejection_id) ON DELETE CASCADE,
         binding TEXT NOT NULL, identity TEXT NOT NULL, stamp TEXT NOT NULL,
         digest BLOB NOT NULL CHECK(length(digest)=32),
         PRIMARY KEY (rejection_id, binding))",
    )
    .execute(db)
    .await?;
    Ok(())
}

fn error(e: impl std::fmt::Display) -> String {
    format!("Storage transfer verification failed: {e}")
}

pub(super) async fn confirm_rejection(
    db: &mut SqliteConnection,
    id: i64,
    r: &Rejection,
) -> Result<(), String> {
    binding(db, id, r, None, true).await.map(|_| ())
}

/// Bind to the exact rejection and (for the second endpoint) the complete
/// import receipt, including the attempt, client job and installed identity.
pub(super) async fn binding(
    db: &mut SqliteConnection,
    id: i64,
    r: &Rejection,
    installed: Option<&Replacement>,
    recheck: bool,
) -> Result<String, String> {
    let (key, detail): (String, String) = sqlx::query_as(
        "SELECT a.operation_key,a.detail FROM library_activity a
         JOIN failed_source_checks c ON c.rejection_id=a.id
         WHERE a.id=? AND a.action='Download file rejected' AND a.grab_id=?
           AND c.status!='removed' AND (c.status!='interrupted' OR ?)",
    )
    .bind(id)
    .bind(r.grab_id)
    .bind(recheck)
    .fetch_one(&mut *db)
    .await
    .map_err(error)?;
    if Rejection::parse(&key, &detail)? != *r {
        return Err("The rejection receipt changed".into());
    }
    let Some(file) = installed else {
        return Ok(key);
    };
    let (job, operation, detail, legacy): (String, String, String, bool) = sqlx::query_as(
        "SELECT g.hash,a.operation_key,a.detail,
           a.detail->>'$.installed_path' IS NULL OR a.detail->>'$.installed_identity' IS NULL
         FROM grabbed_torrents g
         JOIN library_activity a ON a.grab_id=g.id AND a.series_id=? AND a.provider_id=?
           AND a.action IN ('Imported','Upgraded')
           AND a.operation_key='import:'||g.id||':'||g.grabbed_at||':'||a.series_id||':'||?
         WHERE g.id=? AND g.state='imported'",
    )
    .bind(r.series_id)
    .bind(r.provider_id)
    .bind(&file.file)
    .bind(file.grab_id)
    .fetch_one(&mut *db)
    .await
    .map_err(error)?;
    // The accepted input may already have been retired. Bind this output to
    // the exact handoff which verified the cut before that retirement.
    let preservation = if let Some(stamp) = &file.pair_stamp {
        let originals: (String, String) = sqlx::query_as(
            "SELECT p.original_identity,p.imported_identity FROM failed_source_preservations p
             JOIN retained_download_files r ON r.id=p.retained_id AND r.status='removed'
               AND r.source_identity=p.original_identity AND r.library_identity=p.imported_identity
               AND r.retired_library_identity=p.output_identity AND r.library=p.library
             WHERE p.rejection_id=? AND p.rejection_key=? AND p.retained_id=?
               AND p.output_identity=? AND p.library=? AND p.pair_stamp=?",
        )
        .bind(id)
        .bind(&key)
        .bind(file.retained_id)
        .bind(&file.library_identity)
        .bind(&file.library)
        .bind(stamp)
        .fetch_one(&mut *db)
        .await
        .map_err(error)?;
        Some((file.retained_id, stamp, originals))
    } else {
        None
    };
    let fields = serde_json::json!([
        key,
        job,
        operation,
        detail,
        file.library,
        file.library_identity,
        // Only older imports rely on a retained row for the installed proof.
        if legacy { file.retained_id } else { None },
        preservation
    ]);
    Ok(hex::encode(Sha256::digest(fields.to_string().as_bytes())))
}

#[derive(Clone, PartialEq, Eq)]
struct Stamp {
    identity: FileIdentity,
    change: String,
}

impl Stamp {
    fn from(m: fs::Metadata) -> Result<Self, String> {
        if !m.is_file() || m.len() == 0 {
            return Err(CHANGED.into());
        }
        #[cfg(unix)]
        let change = {
            use std::os::unix::fs::MetadataExt;
            format!("{}:{}", m.ctime(), m.ctime_nsec())
        };
        #[cfg(not(unix))]
        let change = String::new();
        Ok(Self {
            identity: FileIdentity::from_metadata(&m).map_err(error)?,
            change,
        })
    }

    fn read(path: &Path) -> Result<Self, String> {
        if !path.is_absolute() || path.canonicalize().map_err(error)? != path {
            return Err("Transfer verification requires a canonical path".into());
        }
        Self::from(fs::symlink_metadata(path).map_err(error)?)
    }
}

fn digest(path: &Path, expected: &Stamp) -> Result<Vec<u8>, String> {
    if expected.identity.size > MAX_BYTES {
        return Err("File exceeds the full-content verification limit".into());
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    }
    let mut f = options.open(path).map_err(error)?;
    let check = |file: &fs::File| -> Result<(), String> {
        if Stamp::from(file.metadata().map_err(error)?)? != *expected
            || Stamp::read(path)? != *expected
        {
            return Err(CHANGED.into());
        }
        Ok(())
    };
    check(&f)?;
    let end = Instant::now() + Duration::from_secs(300);
    let mut hasher = Sha256::new();
    let mut buf = vec![0; 256 * 1024];
    let mut remaining = expected.identity.size;
    while remaining > 0 {
        if crate::services::shutdown::stopping() || Instant::now() >= end {
            return Err("Transfer fingerprint check was interrupted or timed out".into());
        }
        let count = remaining.min(buf.len() as u64) as usize;
        f.read_exact(&mut buf[..count]).map_err(error)?;
        hasher.update(&buf[..count]);
        remaining -= count as u64;
    }
    check(&f)?;
    Ok(hasher.finalize().to_vec())
}

/// Hash the complete file only if it still has the supplied live identity.
pub(super) async fn digest_original(path: &Path, original: &str) -> Result<Vec<u8>, String> {
    let stamp = Stamp::read(path)?;
    if stamp.identity.cache_key() != original {
        return Err("The original download file changed since rejection".into());
    }
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || digest(&path, &stamp))
        .await
        .map_err(error)?
}

/// A same-volume replacement is never a transfer. Reconstruct the original
/// device and inode with the current size and mtime and require the exact key.
pub(super) fn moved(original: &str, now: &FileIdentity) -> bool {
    fn number(part: &str) -> Option<u64> {
        part.strip_prefix("Some(")?.strip_suffix(')')?.parse().ok()
    }
    let mut parts = original.rsplit(':');
    let Some(inode) = parts.next().and_then(number) else {
        return false;
    };
    let Some(device) = parts.next().and_then(number) else {
        return false;
    };
    let previous = FileIdentity {
        device: Some(device),
        inode: Some(inode),
        ..now.clone()
    };
    now.device.is_some()
        && now.inode.is_some()
        && previous.device != now.device
        && previous.cache_key() == original
}

struct Seal {
    key: String,
    hash: Vec<u8>,
}

pub(super) struct Bound {
    id: i64,
    installed: Replacement,
    source: Option<Seal>,
    library: Option<Seal>,
    moved_preservation: bool,
}

impl Bound {
    pub(super) fn moved_preservation(&self) -> bool {
        self.moved_preservation
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Verification {
    Original,
    AllowMove,
    /// Once the pair no longer matches exactly, do not mint either seal.
    PriorPairOnly,
}

async fn endpoint(
    db: &SqlitePool,
    id: i64,
    r: &Rejection,
    installed: Option<&Replacement>,
    path: &Path,
    live: &Stamp,
    mode: Verification,
) -> Result<Option<Seal>, String> {
    let original = installed.map_or(&r.source_identity, |file| &file.library_identity);
    let changed = live.identity.cache_key() != *original;
    if changed && (mode == Verification::Original || !moved(original, &live.identity)) {
        return Err(UNPROVEN.into());
    }
    if live.identity.size > MAX_BYTES {
        return if changed {
            Err(UNPROVEN.into())
        } else {
            Ok(None)
        };
    }
    let (key, saved) = {
        let mut conn = db.acquire().await.map_err(error)?;
        let key = binding(&mut conn, id, r, installed, false).await?;
        let saved: Option<(String, String, Vec<u8>)> = sqlx::query_as(
            "SELECT identity,stamp,digest FROM failed_source_fingerprints WHERE rejection_id=? AND binding=?",
        )
        .bind(id)
        .bind(&key)
        .fetch_optional(&mut *conn)
        .await
        .map_err(error)?;
        (key, saved)
    };
    if let Some((identity, stamp, hash)) = &saved {
        if identity != original {
            return Err(UNPROVEN.into());
        }
        if !changed && stamp == &live.change && !stamp.is_empty() {
            return Ok(Some(Seal {
                key,
                hash: hash.clone(),
            }));
        }
    } else if changed || mode == Verification::PriorPairOnly {
        return Err(UNPROVEN.into());
    }

    let file = path.to_owned();
    let expected = live.clone();
    let hash = tokio::task::spawn_blocking(move || digest(&file, &expected))
        .await
        .map_err(error)??;
    if let Some((_, _, previous)) = saved {
        if hash != previous {
            return Err("Contents differ from the original transfer fingerprint".into());
        }
        return Ok(Some(Seal { key, hash }));
    }

    // No writer lock during the byte scan. Verify the binding again at
    // publication. Never replace an existing receipt with a new observation.
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await.map_err(error)?;
    if binding(&mut tx, id, r, installed, false).await? != key || Stamp::read(path)? != *live {
        return Err(CHANGED.into());
    }
    sqlx::query(
        "INSERT INTO failed_source_fingerprints(rejection_id,binding,identity,stamp,digest)
          VALUES(?,?,?,?,?)",
    )
    .bind(id)
    .bind(&key)
    .bind(original)
    .bind(&live.change)
    .bind(&hash)
    .execute(&mut *tx)
    .await
    .map_err(error)?;
    tx.commit().await.map_err(error)?;
    Ok(Some(Seal { key, hash }))
}

/// Capture while an eligible rejection is still waiting for a replacement.
/// No changed identity is accepted on this path.
pub(super) async fn capture_source(db: &SqlitePool, id: i64, r: &Rejection) -> Result<(), String> {
    let source = Path::new(&r.source_root).join(&r.relative_path);
    let stamp = Stamp::read(&source)?;
    endpoint(db, id, r, None, &source, &stamp, Verification::Original)
        .await
        .map(|_| ())
}

pub(super) fn enabled(root: &Path) -> bool {
    paths::env_nonblank("RYOKAN_FAILED_NZBGET_TRANSFER").as_deref() == Some("verify")
        && paths::env_nonblank("RYOKAN_FAILED_NZBGET_ROOT")
            .is_some_and(|allowed| Path::new(&allowed) == root)
}

pub(super) async fn verify(
    db: &SqlitePool,
    id: i64,
    r: &Rejection,
    replaced: &Replacement,
    media_root: &Path,
) -> Result<(VerifiedBatch, String, String, Bound), String> {
    let enabled = Path::new(&r.source_root).parent().is_some_and(enabled);
    verify_pair(db, id, r, replaced, media_root, enabled).await
}

/// The stored format is VerifiedBatch::continuity_stamp. When just one
/// filesystem moves, compare the other's *complete* original stamp, including
/// its parent and ctime. Moved endpoints must still pass device, mtime and
/// byte checks in endpoint(). A changed stamp alone never authorizes a move.
type PairStamp = (
    (u64, u64),
    String,
    (i64, i64),
    (u64, u64),
    String,
    (i64, i64),
);

fn preservation_moved(
    proof: &VerifiedBatch,
    original: &str,
    source: &str,
    library: &str,
) -> Result<bool, String> {
    let changed = "The rejected file or Tdarr output changed after verification";
    let current = proof.continuity_stamp().ok_or(changed)?;
    if current == original {
        return Ok(false);
    }
    let old: PairStamp = serde_json::from_str(original).map_err(|_| changed)?;
    let new: PairStamp = serde_json::from_str(&current).map_err(|_| changed)?;
    if old.1 != source
        || old.4 != library
        || (new.1 == source && (new.0, new.2) != (old.0, old.2))
        || (new.4 == library && (new.3, new.5) != (old.3, old.5))
        || (new.1 == source && new.4 == library)
    {
        return Err(changed.into());
    }
    Ok(true)
}

async fn verify_pair(
    db: &SqlitePool,
    id: i64,
    r: &Rejection,
    replaced: &Replacement,
    media_root: &Path,
    enabled: bool,
) -> Result<(VerifiedBatch, String, String, Bound), String> {
    let source = Path::new(&r.source_root).join(&r.relative_path);
    let library = Path::new(&replaced.library);
    let old = Stamp::read(&source)?;
    let source_key = old.identity.cache_key();
    // A replacement may have vanished or changed independently. While the
    // original is still present, save its proof even if the pair must wait.
    // A Tdarr handoff requires the exact original pair before either seal.
    let original = replaced.pair_stamp.is_none() && source_key == r.source_identity;
    let original_seal = if original {
        endpoint(db, id, r, None, &source, &old, Verification::Original).await?
    } else {
        None
    };
    let (batch, installed) = snapshot_retained(
        Path::new(&r.source_root),
        media_root,
        DownloadCopy {
            source: source.clone(),
            library: library.into(),
        },
        &source_key,
    )?;
    let new = Stamp::read(library)?;
    if new.identity != installed || Stamp::read(&source)? != old {
        return Err(CHANGED.into());
    }
    let library_key = installed.cache_key();
    let changed = source_key != r.source_identity || library_key != replaced.library_identity;
    if changed && !enabled {
        return Err(UNPROVEN.into());
    }
    let moved_preservation = if let Some(stamp) = &replaced.pair_stamp {
        let moved = preservation_moved(
            &batch,
            stamp,
            &r.source_identity,
            &replaced.library_identity,
        )?;
        if moved != changed || replaced.retained_id.is_none() {
            return Err(UNPROVEN.into());
        }
        moved
    } else {
        false
    };
    let mode = if !enabled {
        Verification::Original
    } else if moved_preservation {
        Verification::PriorPairOnly
    } else {
        Verification::AllowMove
    };
    let bound = Bound {
        id,
        installed: replaced.clone(),
        source: if original {
            original_seal
        } else {
            endpoint(db, id, r, None, &source, &old, mode).await?
        },
        library: endpoint(db, id, r, Some(replaced), library, &new, mode).await?,
        moved_preservation,
    };
    if changed && (bound.source.is_none() || bound.library.is_none()) {
        return Err(UNPROVEN.into());
    }
    batch.recheck()?;
    Ok((batch, source_key, library_key, bound))
}

/// replacement() still checks the original keys under each writer lease.
/// Also refuse conflicts with the new keys on the destination filesystem.
pub(super) async fn claims(
    db: &mut SqliteConnection,
    r: &Rejection,
    source_key: &str,
    library_key: &str,
    bound: &Bound,
) -> Result<(), String> {
    // Both writer reservations re-check the exact attempts and digests, even
    // after the durable staging claim changed the status to interrupted.
    for (saved, endpoint, original) in [
        (&bound.source, None, &r.source_identity),
        (
            &bound.library,
            Some(&bound.installed),
            &bound.installed.library_identity,
        ),
    ] {
        let seal = saved.as_ref().ok_or(UNPROVEN)?;
        if binding(db, bound.id, r, endpoint, true).await? != seal.key {
            return Err(UNPROVEN.into());
        }
        let matches: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM failed_source_fingerprints
             WHERE rejection_id=? AND binding=? AND identity=? AND digest=?)",
        )
        .bind(bound.id)
        .bind(&seal.key)
        .bind(original)
        .bind(&seal.hash)
        .fetch_one(&mut *db)
        .await
        .map_err(error)?;
        if !matches {
            return Err(UNPROVEN.into());
        }
    }
    let claimed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM retained_download_files
                       WHERE source_identity=?1 OR library_identity=?1)
             OR EXISTS(SELECT 1 FROM episode_edition_reviews WHERE decision IS NULL AND
                       (source_identity IN (?1,?2) OR current_identity IN (?1,?2)))",
    )
    .bind(source_key)
    .bind(library_key)
    .fetch_one(&mut *db)
    .await
    .map_err(error)?;
    if claimed {
        return Err("Another cleanup or review claims the transferred file".into());
    }
    crate::models::removal_sources::guard_source(
        db,
        &r.job_key,
        Path::new(&r.source_root),
        &Path::new(&r.source_root).join(&r.relative_path),
        source_key,
        None,
    )
    .await
}

#[cfg(all(test, unix))]
mod tests;
