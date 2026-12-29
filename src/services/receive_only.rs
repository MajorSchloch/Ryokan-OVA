//! Reuse a verified pack in a separate receive-only workspace. The native
//! client's stopped torrent and its original file selection remain independent.
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::SqliteConnection;

use super::download_client::{DownloadClient, DownloadItemState};
use super::release_numbering::ReleaseMapping;
use super::source_numbering::BoundSourceProof;
use super::{nyaa, paths, torrent_file};

#[path = "../../contrib/receive-only/src/filename.rs"]
pub(super) mod filename;
pub(crate) mod stranded;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SelectedFile {
    pub(crate) index: usize,
    pub(crate) name: String,
    pub(crate) size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub(crate) info_hash: String,
    pub(crate) files: Vec<SelectedFile>,
}

/// A private upgrade keeps the installed file's completed quality tag.
/// Other automatic paths must consult the actual pending selection.
#[derive(Default)]
pub(crate) struct Pending {
    episodes: HashMap<i64, HashSet<i32>>,
    hashes: HashSet<String>,
    failed: HashMap<i64, HashSet<String>>,
}

impl Pending {
    pub(crate) async fn load(db: &sqlx::SqlitePool) -> Result<Self, String> {
        let rows=sqlx::query_as::<_,(i64,String,Option<String>,String)>(
            "SELECT series_id,episode_numbers,json_extract(release_mapping,'$.bound_source.info_hash'),state
             FROM grabbed_torrents WHERE hash LIKE 'receive-%' AND (state='pending'
             OR (state='failed' AND json_extract(release_mapping,'$.stranded_upgrade')=1))")
            .fetch_all(db).await.map_err(|e|e.to_string())?;
        let mut pending = Self::default();
        for (sid, episodes, hash, status) in rows {
            if status == "failed" {
                if let Some(hash) = hash {
                    pending
                        .failed
                        .entry(sid)
                        .or_default()
                        .insert(hash.to_ascii_lowercase());
                }
                continue;
            }
            let eps: Vec<i32> = serde_json::from_str(&episodes).map_err(|e| e.to_string())?;
            pending.episodes.entry(sid).or_default().extend(eps);
            if let Some(hash) = hash {
                pending.hashes.insert(hash.to_ascii_lowercase());
            }
        }
        Ok(pending)
    }
    pub(crate) fn owns(&self, sid: i64, episode: i32) -> bool {
        self.episodes
            .get(&sid)
            .is_some_and(|eps| eps.contains(&episode))
    }
    pub(crate) fn excludes_upgrade(&self, sid: i64, hash: &str) -> bool {
        self.uses(hash)
            || self
                .failed
                .get(&sid)
                .is_some_and(|hashes| hashes.contains(&hash.to_ascii_lowercase()))
    }
    pub(crate) fn uses(&self, hash: &str) -> bool {
        !self.hashes.is_empty() && self.hashes.contains(&hash.to_ascii_lowercase())
    }
}

pub(crate) fn configured() -> bool {
    spool().is_some()
}

fn spool() -> Option<PathBuf> {
    paths::env_nonblank("RYOKAN_RECEIVE_ONLY_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

pub(crate) fn job_id(key: &str) -> Option<&str> {
    let id = key.strip_prefix("receive-")?;
    (id.len() == 32
        && id
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)))
    .then_some(id)
}

pub(crate) fn job_path(key: &str) -> Result<PathBuf, String> {
    let id = job_id(key).ok_or("Invalid receive-only job ID")?;
    let root = spool().ok_or("Receive-only worker is not configured")?;
    Ok(root.join("jobs").join(id))
}

/// Stop a private transfer without changing its original torrent or deleting files.
pub(crate) async fn cancel(key: &str) -> Result<(), sqlx::Error> {
    if job_id(key).is_none() {
        return Ok(());
    }
    let dir = job_path(key).map_err(sqlx::Error::Protocol)?;
    tokio::task::spawn_blocking(move || install(&dir.join("cancelled"), b"cancelled"))
        .await
        .map_err(|e| sqlx::Error::Protocol(e.to_string()))?
        .map_err(sqlx::Error::Protocol)
}

/// Before deleting series-owned rows, stop their private transfers while the
/// same write transaction still owns every pending selection.
pub(crate) async fn cancel_for_series(
    db: &mut SqliteConnection,
    series_id: i64,
) -> Result<(), sqlx::Error> {
    let pending:Vec<String>=sqlx::query_scalar("SELECT hash FROM grabbed_torrents WHERE series_id=? AND state='pending' AND hash LIKE 'receive-%'")
        .bind(series_id).fetch_all(&mut *db).await?;
    for key in pending {
        cancel(&key).await?;
    }
    Ok(())
}

pub(crate) fn receipt_key(proof: &BoundSourceProof) -> Result<String, String> {
    proof.validate()?;
    let mut slots: Vec<_> = proof
        .selected_files
        .iter()
        .map(|f| (&f.name, f.target_first, f.target_last))
        .collect();
    slots.sort_unstable();
    let identity = serde_json::to_vec(&(
        "receive-only-v1",
        &proof.info_hash,
        proof.target_anilist_id,
        slots,
    ))
    .map_err(|e| e.to_string())?;
    Ok(format!(
        "receive-{}",
        hex::encode(&Sha256::digest(identity)[..16])
    ))
}

/// The receiver constructs the entire tree before it applies file priorities.
/// A bad root or even one skipped extra therefore rules out this source.
pub(crate) fn compatible_paths(names: &[String]) -> bool {
    let files: HashSet<_> = names.iter().map(String::as_str).collect();
    !files.is_empty()
        && files.len() == names.len()
        && names.iter().all(|path| {
            let depth = path.matches('/').count();
            (1..=filename::MAX_DEPTH).contains(&depth)
                && path.split('/').all(filename::valid)
                && !path
                    .match_indices('/')
                    .any(|(end, _)| files.contains(&path[..end]))
        })
}

pub(crate) fn request_for(proof: &BoundSourceProof, metainfo: &[u8]) -> Result<Request, String> {
    let request = recorded_request(proof, metainfo)?;
    // selected_indices checked exact equality of every native and published path.
    if !compatible_paths(&proof.published_files) {
        return Err(filename::UNSAFE.into());
    }
    Ok(request)
}

/// Older receivers may already have rejected this exact manifest. Rebuild
/// their original request for evidence checks only, never for submission.
pub(crate) fn recorded_request(
    proof: &BoundSourceProof,
    metainfo: &[u8],
) -> Result<Request, String> {
    let pack = torrent_file::v1_pack(metainfo, &proof.info_hash)
        .ok_or("Torrent identity or file layout changed")?;
    let names = pack
        .files
        .iter()
        .map(|f| f.path.clone())
        .collect::<Vec<_>>();
    let indices = proof.selected_indices(&names)?;
    let files = indices
        .into_iter()
        .map(|index| SelectedFile {
            index,
            name: names[index].clone(),
            size: pack.files[index].length,
        })
        .collect();
    Ok(Request {
        info_hash: proof.info_hash.clone(),
        files,
    })
}

/// Return the client that still owns the original import. A search can consider
/// the whole season; only a disjoint, narrowed selection may be committed.
pub(crate) async fn parent(
    db: &mut SqliteConnection,
    proof: &BoundSourceProof,
    narrow: bool,
) -> Result<Option<i64>, String> {
    Ok(verified_parent(db, proof, narrow, None)
        .await?
        .map(|p| p.client))
}

pub(crate) struct Parent {
    pub client: i64,
    pub generation: (i64, String),
}

/// Only a dry private retry may preflight past its own overlapping claim.
/// The commit and every reopen must pass again with no exception.
pub(crate) async fn verified_parent(
    db: &mut SqliteConnection,
    proof: &BoundSourceProof,
    narrow: bool,
    replacing: Option<i64>,
) -> Result<Option<Parent>, String> {
    #[derive(sqlx::FromRow)]
    struct Owner {
        id: i64,
        grabbed_at: String,
        series_id: i64,
        client_id: i64,
        release_mapping: String,
        imported_episode_coverage: String,
        proof_json: String,
    }
    let rows: Vec<Owner> = sqlx::query_as(
        "SELECT g.id,g.grabbed_at,g.series_id,c.id AS client_id,g.release_mapping,g.imported_episode_coverage,d.proof_json
         FROM grabbed_torrents g JOIN series s ON s.id=g.series_id JOIN download_clients c ON c.id=g.download_client_id
         JOIN source_numbering_decisions d ON d.info_hash=g.hash COLLATE NOCASE AND d.target_anilist_id=s.anilist_id
         WHERE g.hash=?1 COLLATE NOCASE AND s.anilist_id=?2 AND c.enabled=1 AND c.kind='qbittorrent'
           AND g.state='imported' AND g.verification='verified' AND g.imported_at IS NOT NULL AND g.client_removed_at IS NULL
           AND g.imported_episode_coverage IS NOT NULL AND g.release_mapping IS NOT NULL AND g.library_migration_bridge IS NULL
           AND NOT EXISTS(SELECT 1 FROM grabbed_torrents other WHERE other.id!=g.id AND other.hash=g.hash COLLATE NOCASE)
           AND NOT EXISTS(SELECT 1 FROM pending_grabs WHERE info_hash=g.hash COLLATE NOCASE)
           AND NOT EXISTS(SELECT 1 FROM episode_edition_reviews WHERE grab_id=g.id AND decision IS NULL)
           AND NOT EXISTS(SELECT 1 FROM reviewed_pack_plans WHERE grab_id=g.id)
           AND NOT EXISTS(SELECT 1 FROM grabbed_torrent_series WHERE grab_id=g.id AND series_id!=g.series_id)
           AND EXISTS(SELECT 1 FROM torrent_seed_reviews v WHERE v.hash=g.hash COLLATE NOCASE AND v.client_id=c.id
             AND v.control='Already paused; never resumed' AND unixepoch(v.checked_at)>=c.updated_at AND v.checked_at>=g.grabbed_at)
           AND NOT EXISTS(SELECT 1 FROM torrent_seed_reviews WHERE hash=g.hash COLLATE NOCASE AND blocked_at IS NOT NULL AND unblocked_at IS NULL)")
        .bind(&proof.info_hash).bind(proof.target_anilist_id).fetch_all(&mut *db).await.map_err(|e|e.to_string())?;
    let [owner] = rows.as_slice() else {
        return Ok(None);
    };
    let saved: ReleaseMapping =
        serde_json::from_str(&owner.release_mapping).map_err(|e| e.to_string())?;
    saved.validate()?;
    let Some(old) = saved.bound_source() else {
        return Ok(None);
    };
    let original: BoundSourceProof =
        serde_json::from_str(&owner.proof_json).map_err(|e| e.to_string())?;
    original.validate()?;
    let coverage: HashMap<i64, HashSet<i32>> =
        serde_json::from_str(&owner.imported_episode_coverage).map_err(|e| e.to_string())?;
    let old_slots: HashSet<_> = old.episodes().into_iter().collect();
    if !old.is_within_review(&original)
        || !proof.is_within_review(&original)
        || coverage.len() != 1
        || coverage.get(&owner.series_id) != Some(&old_slots)
        || (narrow && proof.episodes().iter().any(|ep| old_slots.contains(ep)))
    {
        return Ok(None);
    }
    if narrow {
        let key = receipt_key(proof)?;
        let retired: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM grabbed_torrents WHERE hash=? AND state IN ('failed','removed'))")
            .bind(&key).fetch_one(&mut *db).await.map_err(|e|e.to_string())?;
        if retired {
            return Ok(None);
        }
        let other_claims: Vec<String> = sqlx::query_scalar(
            "SELECT episode_numbers FROM grabbed_torrents WHERE series_id=? AND state='pending' AND hash!=? AND id IS NOT ?")
            .bind(owner.series_id).bind(key).bind(replacing).fetch_all(&mut *db).await.map_err(|e| e.to_string())?;
        let wanted: HashSet<_> = proof.episodes().into_iter().collect();
        for encoded in other_claims {
            let claimed: Vec<i32> = serde_json::from_str(&encoded).map_err(|e| e.to_string())?;
            if claimed.is_empty() || claimed.iter().any(|n| wanted.contains(n)) {
                return Ok(None);
            }
        }
    }
    Ok(Some(Parent {
        client: owner.client_id,
        generation: (owner.id, owner.grabbed_at.clone()),
    }))
}

pub(crate) async fn eligible(
    db: &sqlx::SqlitePool,
    mapping: Option<&ReleaseMapping>,
    narrow: bool,
) -> bool {
    if !configured() {
        return false;
    }
    let Some(proof) = mapping.and_then(ReleaseMapping::bound_source) else {
        return false;
    };
    if !compatible_paths(&proof.published_files) {
        return false;
    }
    let Ok(mut connection) = db.acquire().await else {
        return false;
    };
    matches!(parent(&mut connection, proof, narrow).await, Ok(Some(_)))
}

pub(crate) struct Prepared {
    pub(crate) key: String,
    request: Vec<u8>,
    pub(crate) indices: Vec<usize>,
}

fn create_directory(path: &Path) -> Result<(), String> {
    match std::fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(e)
            if e.kind() == std::io::ErrorKind::AlreadyExists
                && std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) =>
        {
            Ok(())
        }
        Err(e) => Err(e.to_string()),
    }
}

pub(super) fn install(path: &Path, data: &[u8]) -> Result<(), String> {
    let dir = path.parent().ok_or("Invalid receive-only job path")?;
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
    file.write_all(data)
        .and_then(|_| file.as_file().sync_all())
        .map_err(|e| e.to_string())?;
    match file.persist_noclobber(path) {
        Ok(_) => std::fs::File::open(dir)
            .and_then(|dir| dir.sync_all())
            .map_err(|e| e.to_string()),
        Err(e)
            if e.error.kind() == std::io::ErrorKind::AlreadyExists
                && std::fs::read(path).is_ok_and(|existing| existing == data) =>
        {
            Ok(())
        }
        Err(e) => Err(format!(
            "Receive-only job could not be published: {}",
            e.error
        )),
    }
}

impl Prepared {
    /// The worker sees the request only after the normal grab transaction
    /// recorded its episode ownership and validated the parent again.
    pub(crate) async fn publish(self) -> Result<(), String> {
        let dir = job_path(&self.key)?;
        tokio::task::spawn_blocking(move || install(&dir.join("request.json"), &self.request))
            .await
            .map_err(|e| e.to_string())?
    }
}

pub(crate) async fn prepare(
    db: &sqlx::SqlitePool,
    client: &dyn DownloadClient,
    client_id: i64,
    mapping: &ReleaseMapping,
) -> Result<Prepared, String> {
    let proof = mapping
        .bound_source()
        .filter(|_| mapping.missing_backfill())
        .ok_or("Receive-only transfer needs a missing-episode pack decision")?;
    {
        let mut connection = db.acquire().await.map_err(|e| e.to_string())?;
        if parent(&mut connection, proof, true).await? != Some(client_id) {
            return Err("Paused pack ownership changed".into());
        }
    }
    let publication = proof
        .publication_url()
        .ok_or("Pack has no verified public torrent listing")?;
    super::source_numbering::loader::refresh(db, proof).await?;
    let metainfo = nyaa::fetch_recovery_metainfo(publication, &proof.info_hash).await?;
    let request = request_for(proof, &metainfo)?;
    verify_paused_files(db, client, proof, &request).await?;
    stage(proof, metainfo, request, false).await
}

pub(crate) async fn verify_paused_files(
    db: &sqlx::SqlitePool,
    client: &dyn DownloadClient,
    proof: &BoundSourceProof,
    request: &Request,
) -> Result<(), String> {
    let native = client.list_scoped_fresh().await?;
    let mut matches = native
        .iter()
        .filter(|job| job.hash.eq_ignore_ascii_case(&proof.info_hash));
    let original = matches
        .next()
        .filter(|_| matches.next().is_none())
        .ok_or("Previous pack is absent or ambiguous in its client")?;
    if original.state_kind != DownloadItemState::PausedComplete {
        return Err("Previous pack must be stopped and complete for its original selection".into());
    }
    let files = client.get_files(&proof.info_hash).await?;
    let saved:String=sqlx::query_scalar("SELECT release_mapping FROM grabbed_torrents WHERE hash=? COLLATE NOCASE AND state='imported'").bind(&proof.info_hash).fetch_one(db).await.map_err(|e|e.to_string())?;
    let saved: ReleaseMapping = serde_json::from_str(&saved).map_err(|e| e.to_string())?;
    let old = saved
        .bound_source()
        .ok_or("Previous pack decision is no longer available")?;
    let native_selection: Vec<_> = files.iter().map(|f| (f.name.as_str(), f.wanted)).collect();
    old.validate_files_with_selection(&proof.info_hash, &native_selection, true)?;
    if files.iter().any(|f| f.wanted && f.progress != 1.0) {
        return Err("Original selection is incomplete".into());
    }
    let native_sizes: HashMap<_, _> = files.iter().map(|f| (f.name.as_str(), f.size)).collect();
    if request
        .files
        .iter()
        .any(|f| i64::try_from(f.size).ok().as_ref() != native_sizes.get(f.name.as_str()))
    {
        return Err("Native file size differs from the torrent metainfo".into());
    }
    Ok(())
}

pub(super) async fn stage(
    proof: &BoundSourceProof,
    metainfo: Vec<u8>,
    request: Request,
    fresh: bool,
) -> Result<Prepared, String> {
    let key = receipt_key(proof)?;
    let dir = job_path(&key)?;
    let indices = request.files.iter().map(|f| f.index).collect();
    let request = serde_json::to_vec(&request).map_err(|e| e.to_string())?;
    tokio::task::spawn_blocking(move || {
        let root = dir.parent().ok_or("Invalid receive-only directory")?;
        let spool = root.parent().ok_or("Invalid receive-only spool path")?;
        if std::fs::canonicalize(spool).map_err(|e| e.to_string())? != spool {
            return Err(
                "Receive-only spool must be a private directory at its configured path".into(),
            );
        }
        create_directory(root)?;
        create_directory(&dir)?;
        if fresh
            && std::fs::read_dir(&dir)
                .map_err(|e| e.to_string())?
                .any(|entry| !entry.is_ok_and(|e| e.file_name() == "source.torrent"))
        {
            return Err("A previous receive-only workspace needs review".into());
        }
        if dir
            .join("cancelled")
            .try_exists()
            .map_err(|e| e.to_string())?
        {
            return Err("This receive-only selection was cancelled".into());
        }
        install(&dir.join("source.torrent"), &metainfo)
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok(Prepared {
        key,
        request,
        indices,
    })
}

/// A restart between committing ownership and publishing the request can
/// recover the same transfer from the saved, content-addressed metainfo.
pub(crate) async fn publish_recorded(
    key: &str,
    proof: &BoundSourceProof,
    parent: Option<(&sqlx::SqlitePool, &dyn DownloadClient)>,
) -> Result<(), String> {
    if receipt_key(proof)? != key {
        return Err("Receive-only ID differs from the stored file decision".into());
    }
    let dir = job_path(key)?;
    let committed = proof.clone();
    let request = tokio::task::spawn_blocking(move || {
        let source = dir.join("source.torrent");
        let metadata = std::fs::symlink_metadata(&source).map_err(|e| e.to_string())?;
        if !metadata.is_file() || metadata.len() > torrent_file::TORRENT_BODY_CAP as u64 {
            return Err("Invalid receive-only metainfo".into());
        }
        let metainfo = std::fs::read(source).map_err(|e| e.to_string())?;
        request_for(&committed, &metainfo)
    })
    .await
    .map_err(|e| e.to_string())??;
    if let Some((db, client)) = parent {
        verify_paused_files(db, client, proof, &request).await?;
    }
    Prepared {
        key: key.to_owned(),
        request: serde_json::to_vec(&request).map_err(|e| e.to_string())?,
        indices: request.files.iter().map(|f| f.index).collect(),
    }
    .publish()
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::source_numbering::tests::{lagoon_files, lagoon_proof};
    #[test]
    fn receive_only_checks_the_complete_path_tree_including_skipped_extras() {
        let valid = |paths: &[&str]| {
            compatible_paths(&paths.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        };
        let episode = "Series/本編/01.mkv";
        assert!(valid(&[episode, "Series/Extras/Opening 1.mkv"]));
        for other in [
            "Series: Part 2/02.mkv",
            "Series/Extras/Intro: 1.mkv",
            "Series/Extras/",
            "Series//Extras",
            "Series/./extra",
            "Series/../extra",
            "Series/a\\b",
            "Series/a\nb",
            "Series/本編",
            "Series/本編/01.mkv/extra",
            episode,
        ] {
            assert!(!valid(&[episode, other]), "{other:?}");
        }
        let deepest = format!("{}extra", "dir/".repeat(filename::MAX_DEPTH));
        assert!(valid(&[&deepest]));
        assert!(!valid(&[&format!("root/{deepest}")]));
    }

    #[test]
    fn receive_only_job_ids_are_bound_to_the_exact_selection() {
        let full = lagoon_proof();
        let files = lagoon_files();
        let left = full.narrow_to(&files[12..14]).unwrap();
        let right = full.narrow_to(&files[13..15]).unwrap();
        let key = receipt_key(&left).unwrap();
        assert!(job_id(&key).is_some());
        assert_ne!(key, receipt_key(&right).unwrap());
        assert_eq!(
            key,
            receipt_key(
                &full
                    .narrow_to(&[files[13].clone(), files[12].clone()])
                    .unwrap()
            )
            .unwrap()
        );
        assert!(job_id(&format!("{key}/..")).is_none());
        assert!(job_id(&key.to_uppercase()).is_none());
    }

    #[test]
    fn receive_only_maps_wanted_slots_in_native_order_and_excludes_present_files() {
        use super::super::source_numbering::prepare_review;
        let names = lagoon_files();
        let mut order: Vec<_> = (0..names.len()).collect();
        order.rotate_left(16);
        let outer = "Fixture";
        let native: Vec<_> = order
            .iter()
            .map(|&n| format!("{outer}/{}", names[n]))
            .collect();
        let mut info = b"d5:filesl".to_vec();
        for &n in &order {
            let name = &names[n];
            info.extend(format!("d6:lengthi1e4:pathl{}:{}ee", name.len(), name).bytes());
        }
        info.extend(
            format!(
                "e4:name{}:{}12:piece lengthi32e6:pieces20:",
                outer.len(),
                outer
            )
            .bytes(),
        );
        info.extend([0; 20]);
        info.push(b'e');
        let mut meta = b"d4:info".to_vec();
        meta.extend(&info);
        meta.push(b'e');
        let hash = torrent_file::torrent_info_hash(&meta).unwrap();
        let selection: Vec<_> = order
            .iter()
            .zip(&native)
            .filter(|(n, _)| (12..24).contains(*n) && ![13, 17, 19].contains(n))
            .map(|(_, s)| s.clone())
            .collect();
        let proof = prepare_review(lagoon_proof().domain, &hash, &native, 1519)
            .unwrap()
            .confirm(&selection)
            .unwrap();
        let request = request_for(&proof, &meta).unwrap();
        assert_eq!(proof.episodes(), vec![1, 3, 4, 5, 7, 9, 10, 11, 12]);
        assert_eq!(request.files.len(), 9);
        assert!(request.files.windows(2).all(|p| p[0].index < p[1].index));
        for file in request.files {
            assert_eq!(file.name, native[file.index]);
            assert!(selection.contains(&file.name));
        }
        *meta.last_mut().unwrap() = b'x';
        assert!(request_for(&proof, &meta).is_err());
    }

    #[test]
    fn receive_only_publication_is_idempotent_and_refuses_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("request.json");
        install(&file, b"first").unwrap();
        install(&file, b"first").unwrap();
        assert!(install(&file, b"second").is_err());
        assert_eq!(std::fs::read(file).unwrap(), b"first");
    }
}
