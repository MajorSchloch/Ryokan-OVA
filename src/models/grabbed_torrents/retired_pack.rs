//! Separate a completed import receipt from a vanished native job. The saved
//! numbering proofs and every imported file still belong to the original grab.
use crate::models::source_numbering;
use crate::services::download_client::{DownloadClient, source_guard::SOURCE_ACTION_LOCK};
use crate::services::release_numbering::ReleaseMapping;
use crate::services::source_numbering::{ProofOrigin, loader};
use sqlx::SqlitePool;
use std::collections::{HashMap, HashSet};

#[derive(sqlx::FromRow)]
pub(crate) struct PriorImport {
    id: i64,
    hash: String,
    series_id: i64,
    anilist_id: i64,
    pub client_id: i64,
    client_updated_at: i64,
    release_mapping: String,
    imported_episode_coverage: String,
}

pub(crate) async fn candidates(
    db: &SqlitePool,
    target: i64,
) -> Result<Vec<PriorImport>, sqlx::Error> {
    sqlx::query_as("SELECT g.id,g.hash,g.series_id,s.anilist_id,g.download_client_id AS client_id,c.updated_at AS client_updated_at,
             g.release_mapping,g.imported_episode_coverage
         FROM source_numbering_decisions d JOIN grabbed_torrents g ON g.hash=d.info_hash COLLATE NOCASE
         JOIN series s ON s.id=g.series_id JOIN download_clients c ON c.id=g.download_client_id
         WHERE d.target_anilist_id=s.anilist_id AND s.anilist_id!=?1 AND
           (EXISTS(SELECT 1 FROM source_numbering_decisions tv WHERE tv.info_hash=d.info_hash AND tv.target_anilist_id=?1)
            OR (json_valid(d.proof_json) AND json_extract(d.proof_json,'$.provenance.origin')='automatic_unique' AND
                EXISTS(SELECT 1 FROM json_each(d.proof_json,'$.domain.entries') WHERE json_extract(value,'$.anilist_id')=?1)))
           AND c.enabled=1 AND c.kind='qbittorrent'
           AND (g.client_removed_at IS NOT NULL OR unixepoch(g.grabbed_at)>=c.updated_at
             OR EXISTS(SELECT 1 FROM torrent_seed_reviews v WHERE v.client_id=c.id AND v.hash=lower(g.hash)
                AND unixepoch(v.checked_at)>=c.updated_at AND v.checked_at>=g.grabbed_at
                AND v.control IN ('Already paused; never resumed','No control change')))
           AND g.state='imported' AND g.imported_at IS NOT NULL AND g.verification='verified'
           AND g.download_client_id IS NOT NULL AND g.release_mapping IS NOT NULL
           AND g.imported_episode_coverage IS NOT NULL AND g.library_migration_bridge IS NULL")
        .bind(target).fetch_all(db).await
}

pub(crate) async fn reconcile(
    db: &SqlitePool,
    prior: &PriorImport,
    target: i64,
    wanted: &HashSet<i32>,
    client: &dyn DownloadClient,
) -> Result<bool, String> {
    let mapping: ReleaseMapping = serde_json::from_str(&prior.release_mapping)
        .map_err(|e| format!("Invalid saved numbering: {e}"))?;
    mapping.validate()?;
    let Some(old) = mapping.bound_source() else {
        return Ok(false);
    };
    let coverage: HashMap<i64, HashSet<i32>> =
        serde_json::from_str(&prior.imported_episode_coverage)
            .map_err(|e| format!("Invalid imported episode coverage: {e}"))?;
    if mapping.anilist_id != prior.anilist_id
        || coverage.len() != 1
        || coverage.get(&prior.series_id) != Some(&old.episodes().into_iter().collect())
    {
        return Ok(false);
    }
    let Some(original) = source_numbering::lookup_exact(db, &prior.hash, prior.anilist_id).await?
    else {
        return Ok(false);
    };
    if !old.is_within_review(&original.proof)
        || !client.confirms_torrent_absent(&prior.hash).await?
    {
        return Ok(false);
    }
    let saved = source_numbering::lookup_hash(db, &prior.hash).await?;
    let automatic = saved
        .iter()
        .all(|s| s.proof.origin() == Ok(ProofOrigin::AutomaticUnique));
    let next = if let Some(next) = saved
        .into_iter()
        .find(|s| s.proof.target_anilist_id == target)
    {
        next
    } else if automatic {
        let projected = loader::additional_owner(db, &original.proof, target).await?;
        source_numbering::save_automatic(db, &projected).await?
    } else {
        return Ok(false);
    };
    let used: HashSet<_> = old.selected_files.iter().map(|file| &file.name).collect();
    if !source_numbering::source_basis_matches(old, &next.proof)?
        || !next.proof.episodes().iter().any(|ep| wanted.contains(ep))
        || next
            .proof
            .selected_files
            .iter()
            .any(|file| used.contains(&file.name))
    {
        return Ok(false);
    }
    // Serialize with native adds and source exclusions. An external add racing
    // us is checked again by the isolated, create-only native preparation.
    let _actions = SOURCE_ACTION_LOCK.write().await;
    if !client.confirms_torrent_absent(&prior.hash).await? {
        return Ok(false);
    }
    // Recheck both receipts and every ownership predicate in the write itself.
    let changed = sqlx::query("UPDATE grabbed_torrents SET retired_pack_hash=hash, hash='',
           client_removed_at=COALESCE(client_removed_at,CURRENT_TIMESTAMP)
         WHERE id=?1 AND hash=?2 COLLATE NOCASE AND series_id=?3 AND download_client_id=?4
           AND state='imported' AND imported_at IS NOT NULL AND verification='verified'
           AND release_mapping=?5 AND imported_episode_coverage=?6 AND library_migration_bridge IS NULL
           AND EXISTS(SELECT 1 FROM download_clients c WHERE c.id=?4 AND c.enabled=1 AND c.kind='qbittorrent' AND c.updated_at=?11)
           AND EXISTS(SELECT 1 FROM source_numbering_decisions WHERE id=?7 AND fingerprint=?8)
           AND EXISTS(SELECT 1 FROM source_numbering_decisions WHERE id=?9 AND fingerprint=?10)
           AND NOT EXISTS(SELECT 1 FROM grabbed_torrents other WHERE other.id!=?1 AND other.hash=?2 COLLATE NOCASE)
           AND NOT EXISTS(SELECT 1 FROM episode_edition_reviews WHERE grab_id=?1 AND decision IS NULL)
           AND NOT EXISTS(SELECT 1 FROM pending_grabs WHERE info_hash=?2 COLLATE NOCASE)
           AND NOT EXISTS(SELECT 1 FROM reviewed_pack_plans WHERE grab_id=?1)
           AND NOT EXISTS(SELECT 1 FROM grabbed_torrent_series WHERE grab_id=?1 AND series_id!=?3)
           AND NOT EXISTS(SELECT 1 FROM torrent_seed_reviews WHERE hash=?2 COLLATE NOCASE AND blocked_at IS NOT NULL AND unblocked_at IS NULL)")
        .bind(prior.id).bind(&prior.hash).bind(prior.series_id).bind(prior.client_id)
        .bind(&prior.release_mapping).bind(&prior.imported_episode_coverage)
        .bind(original.id).bind(&original.fingerprint).bind(next.id).bind(&next.fingerprint).bind(prior.client_updated_at)
        .execute(db).await.map_err(|e| e.to_string())?;
    Ok(changed.rows_affected() == 1)
}

pub(crate) async fn needs_isolated_add(db: &SqlitePool, hash: &str) -> Result<bool, String> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM grabbed_torrents WHERE retired_pack_hash=?1)
        AND NOT EXISTS(SELECT 1 FROM grabbed_torrents WHERE hash=?1 COLLATE NOCASE AND state IN ('pending','imported'))")
        .bind(hash).fetch_one(db).await.map_err(|e| e.to_string())
}
