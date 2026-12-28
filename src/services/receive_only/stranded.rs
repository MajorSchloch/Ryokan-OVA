//! A stopped metadata attempt is evidence about the files, never a license
//! to control the client job. Only the new private selection belongs to us.
use super::{DownloadClient, Prepared, ReleaseMapping, SqliteConnection};
use crate::services::{release_availability::Protocol, source_numbering};

/// Called before staging, under BEGIN IMMEDIATE at claim, and on reopening
/// that exact pending claim after a restart. In particular a different subset
/// of the same pack has a different receipt key but is still a conflict.
pub(crate) async fn available(
    db: &mut SqliteConnection,
    series_id: i64,
    client_id: i64,
    decision: &ReleaseMapping,
    reopening: Option<i64>,
) -> Result<bool, String> {
    let proof = decision.bound_source().ok_or("Missing stranded source")?;
    let parent_id = if let Some(expected) = &decision.paused_parent {
        let Some(owner) = super::verified_parent(db, proof, true, None).await? else {
            return Ok(false);
        };
        if owner.client != client_id || owner.generation != *expected {
            return Ok(false);
        }
        Some(owner.generation.0)
    } else {
        None
    };
    let episodes = serde_json::to_string(&proof.episodes()).map_err(|e| e.to_string())?;
    let key = super::receipt_key(proof)?;
    let allowed: bool = sqlx::query_scalar(
        "WITH wanted AS (SELECT value AS ep FROM json_each(?5))
         SELECT EXISTS(SELECT 1 FROM series s JOIN download_clients c ON c.id=?2
             WHERE s.id=?1 AND s.anilist_id=?3 AND s.allow_upgrades=1 AND c.enabled=1 AND c.kind='qbittorrent')
         AND NOT EXISTS(SELECT 1 FROM pending_grabs WHERE info_hash=?4 COLLATE NOCASE)
         AND NOT EXISTS(SELECT 1 FROM interrupted_pack_adds WHERE info_hash=?4 COLLATE NOCASE)
         AND NOT EXISTS(SELECT 1 FROM torrent_seed_reviews WHERE hash=?4 COLLATE NOCASE
             AND (?8 IS NULL OR client_id!=?2))
         AND NOT EXISTS(SELECT 1 FROM grabbed_torrents g WHERE g.id IS NOT ?6 AND g.id IS NOT ?8 AND
             (g.hash=?4 COLLATE NOCASE OR g.retired_pack_hash=?4 COLLATE NOCASE OR g.hash=?7
             OR json_extract(g.release_mapping,'$.bound_source.info_hash')=?4 COLLATE NOCASE))
         AND NOT EXISTS(SELECT 1 FROM grabbed_torrents g WHERE g.id IS NOT ?6 AND g.state='pending'
             AND g.series_id=?1 AND (json_array_length(g.episode_numbers)=0
               OR EXISTS(SELECT 1 FROM json_each(g.episode_numbers) JOIN wanted ON ep=value)))
         AND NOT EXISTS(SELECT 1 FROM grabbed_torrent_series r JOIN grabbed_torrents g ON g.id=r.grab_id
             WHERE r.series_id=?1 AND g.state='pending' AND (json_array_length(r.episode_numbers)=0
               OR EXISTS(SELECT 1 FROM json_each(r.episode_numbers) JOIN wanted ON ep=value)))
         AND NOT EXISTS(SELECT 1 FROM episode_quality_tags t JOIN wanted ON ep=t.episode_number
             WHERE t.series_id=?1 AND (t.manual_override=1 OR (?6 IS NULL AND t.state='grabbed')))
         AND (?6 IS NULL OR EXISTS(SELECT 1 FROM grabbed_torrents WHERE id=?6 AND hash=?7
             AND state='pending' AND series_id=?1 AND download_client_id=?2 AND episode_numbers=?5
             AND is_batch=1 AND replacement_episode IS NULL AND library_migration_bridge IS NULL))")
        .bind(series_id).bind(client_id).bind(proof.target_anilist_id).bind(&proof.info_hash)
        .bind(episodes).bind(reopening).bind(key).bind(parent_id).fetch_one(db).await.map_err(|e|e.to_string())?;
    Ok(allowed)
}

pub(crate) async fn prepare(
    db: &sqlx::SqlitePool,
    client: &dyn DownloadClient,
    client_id: i64,
    series_id: i64,
    title: &str,
    mapping: &ReleaseMapping,
) -> Result<Option<(Prepared, ReleaseMapping)>, String> {
    if !super::configured() || client.protocol() != "torrent" {
        return Ok(None);
    }
    let Some(proof) = mapping
        .bound_source()
        .filter(|proof| proof.origin() == Ok(source_numbering::ProofOrigin::AutomaticUnique))
    else {
        return Ok(None);
    };
    let Some(publication) = proof.publication_url() else {
        return Ok(None);
    };
    let decision = mapping.clone().into_stranded_upgrade()?;
    {
        let mut connection = db.acquire().await.map_err(|e| e.to_string())?;
        if !available(&mut connection, series_id, client_id, &decision, None).await? {
            return Ok(None);
        }
    }
    if crate::models::grabbed_torrents::is_blocklisted_source(
        db,
        series_id,
        &proof.info_hash,
        title,
        Protocol::Torrent,
    )
    .await
    {
        return Ok(None);
    }
    // No dispatch has happened on this path. Failed reads may safely
    // skip to another pack. Ambiguous workspace writes must stay held.
    let inspect = async {
        let Some(metadata) = client
            .stranded_pack_metadata(&proof.info_hash, publication)
            .await?
        else {
            return Ok(None);
        };
        source_numbering::loader::refresh(db, proof).await?;
        let request = super::request_for(proof, &metadata)?;
        Ok::<_, String>(Some((metadata, request)))
    };
    let (metadata, request) = match inspect.await {
        Ok(Some(pair)) => pair,
        Ok(None) => return Ok(None),
        Err(reason) => {
            tracing::warn!(series_id, %reason, "Could not verify the stopped pack for an independent upgrade");
            return Ok(None);
        }
    };
    let prepared = super::stage(proof, metadata, request, true).await?;
    Ok(Some((prepared, decision)))
}
