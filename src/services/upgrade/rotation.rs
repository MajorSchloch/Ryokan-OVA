//! A dry private upgrade can change source, never transport. Keep the current
//! claim until an exact, public alternative for every slot is ready to publish.
use super::*;
use crate::models::grabbed_torrents::{self, GrabbedTorrent, source_replay};
use crate::services::{
    language_preferences, nyaa, receive_only,
    receive_only_client::{self, progress::Progress, turn},
    release_availability::{Policy, Protocol},
    source_numbering,
};

pub(super) static SEARCH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(in crate::services) fn schedule(state: &AppState, grab: &GrabbedTorrent, status: Progress) {
    // open() runs inside the import lock. Indexer and publisher requests
    // must not delay imports or take the dispatch locks in reverse order.
    let Ok(guard) = SEARCH.try_lock() else { return };
    let state = state.clone();
    let grab = grab.clone();
    tokio::spawn(async move {
        let _guard = guard;
        if let Err(error) = retry(&state, &grab, status).await {
            tracing::warn!(grab_id=grab.id,%error,"Receive-only alternate check interrupted");
        }
    });
}

fn enabled(cfg: &config::Config) -> bool {
    cfg.upgrade_search_enabled
        && cfg.auto_redownload_failed
        && cfg.nyaa_enabled
        && cfg.post_processing_enabled
        && cfg.media_requirements_enabled
        && !cfg.media_root.trim().is_empty()
}

async fn retry(state: &AppState, grab: &GrabbedTorrent, status: Progress) -> Result<(), String> {
    let db = &state.db;
    let sid = grab.series_id;
    let settings = config::get_config(db)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("Missing settings")?;
    let cfg = language_preferences::effective_config(db, &settings, sid).await?;
    if !enabled(&cfg) || crate::services::shutdown::stopping() {
        return Ok(());
    }
    let old = grabbed_torrents::get_release_mapping(db, grab.id)
        .await?
        .filter(|m| m.stranded_upgrade())
        .ok_or("Missing private upgrade decision")?;
    let proof = receive_only_client::proof_for(&grab.hash, &old)?.clone();
    let key = grab.hash.clone();
    let window = status.clone();
    if !tokio::task::spawn_blocking(move || turn::claim_search(&key, &proof, &window))
        .await
        .map_err(|e| e.to_string())??
    {
        return Ok(());
    }
    let row = series::get_by_id(db, sid)
        .await
        .map_err(|e| e.to_string())?
        .filter(|s| s.allow_upgrades && !s.folder_name.is_empty())
        .ok_or("Upgrades unavailable")?;
    let cached = metadata_cache::get_by_series_id(db, sid)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("Missing release metadata")?;
    let detail = auto_search::with_alternate_titles(cached.detail, &row.alternate_titles);
    let requirements = RequirementsPolicy::from_config(&cfg);
    let files = media::scan_series_folder_checked(&cfg.media_root, &row).await?;
    let observed = crate::services::post_processing::content_guard::observe_for_search(
        db,
        &cfg,
        &row.folder_name,
        &files,
    )
    .await;
    let tags = episode_tags::get_for_series(db, sid)
        .await
        .map_err(|e| e.to_string())?;
    let wanted = &grab.episode_numbers;
    let Some(&first) = wanted.first() else {
        return Ok(());
    };
    let targets = auto_search::build_requirements_upgrade_targets(
        &files,
        wanted,
        &tags,
        &requirements,
        &observed.files,
    );
    if detail.id != row.anilist_id
        || targets.len() != wanted.len()
        || wanted
            .iter()
            .any(|ep| files.iter().filter(|f| f.holds(*ep)).count() != 1)
    {
        return Ok(());
    }
    // The client IDs for worker jobs are synthetic. Exclude the real hashes,
    // including prior attempts even when they were published under other URLs.
    let mut skipped: HashSet<String> = sqlx::query_scalar::<_, String>(
        "SELECT lower(json_extract(release_mapping,'$.bound_source.info_hash')) FROM grabbed_torrents
         WHERE series_id=? AND hash LIKE 'receive-%' AND json_extract(release_mapping,'$.bound_source.info_hash') IS NOT NULL")
        .bind(sid)
        .fetch_all(db)
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .collect();
    let cfs = state.custom_formats.read().await.clone();
    let availability = Policy::load(&cfg, &state.indexers).await;
    let lookups = auto_search::BatchLookups::default();
    let (client, client_id) = state
        .client_for_nyaa_with_id(cfg.nyaa_download_client_id)
        .await
        .ok_or("Missing receive-only owner")?;
    if Some(client_id) != grab.download_client_id || client.protocol() != "torrent" {
        return Ok(());
    }
    for _ in 0..3 {
        let eligible = |ep: i32, result: &nyaa::SearchResult, incoming: &ClassificationResult| {
            let Some((_, existing)) = targets
                .iter()
                .find(|(t, _)| matches!(t,auto_search::SearchTarget::Episode(n) if *n==ep))
            else {
                return false;
            };
            result.indexer_id.is_none()
                && result.replay_episodes.is_none()
                && !skipped.contains(&result.info_hash.to_ascii_lowercase())
                && availability.allows_result(result)
                && !observed.is_installed_special(ep, result)
                && judge_replacement_file(
                    &requirements,
                    observed.files.get(&ep),
                    existing,
                    tags.get(&ep),
                    files.iter().find(|f| f.holds(ep)),
                    incoming,
                    result,
                )
                .is_ok()
        };
        let (candidate, _) = auto_search::find_episode_batch_fallback(
            db,
            &detail,
            &cfg,
            &auto_search::SearchTarget::Episode(first),
            &cfs,
            &state.indexers,
            Some(&|r, c| eligible(first, r, c)),
            Some(&lookups),
            Some(&eligible),
            &[],
            None,
        )
        .await;
        let Some(result) = candidate else {
            break;
        };
        if !skipped.insert(result.info_hash.to_ascii_lowercase()) {
            break;
        }
        let Some(mapping) = result
            .release_mapping
            .as_ref()
            .filter(|m| m.episodes() == *wanted)
        else {
            continue;
        };
        let Some(proof) = mapping.bound_source().filter(|p| {
            p.origin() == Ok(source_numbering::ProofOrigin::AutomaticUnique)
                && p.info_hash.eq_ignore_ascii_case(&result.info_hash)
                && p.target_anilist_id == row.anilist_id
        }) else {
            continue;
        };
        let Some(publication) = proof.publication_url() else {
            continue;
        };
        let url = auto_search::verified_source::grab_url(&result, false);
        if url.is_empty() || !client.confirms_torrent_absent(&proof.info_hash).await? {
            continue;
        }
        // A bad listing must not exhaust the entire window. Nothing has
        // been written or submitted, so another distinct candidate is safe.
        let inspect = async {
            let metadata = nyaa::fetch_recovery_metainfo(publication, &proof.info_hash).await?;
            source_numbering::loader::refresh(db, proof).await?;
            let request = receive_only::request_for(proof, &metadata)?;
            let decision = mapping.clone().into_stranded_upgrade()?;
            Ok::<_, String>((metadata, request, decision))
        };
        let (metadata, request, decision) = match inspect.await {
            Ok(valid) => valid,
            Err(error) => {
                tracing::info!(grab_id=grab.id,%error,"Skipped unverified alternate pack");
                continue;
            }
        };
        let incoming = source::classify_release(
            db,
            &result.title,
            Some(&result.resolution),
            Some(source::NyaaContext {
                info_hash: &result.info_hash,
                view_url: &result.link,
                is_batch: true,
            }),
            Some(source::SeriesContext {
                status: &row.status,
                season_year: row.season_year,
                end_year: row.end_year,
            }),
        )
        .await;
        let _rss = crate::services::rss::RSS_SYNC_LOCK.lock().await;
        let _processing = crate::services::post_processing::lock_importers().await;
        let _settings = crate::handlers::settings::CONFIG_WRITE_LOCK.lock().await;
        let current = config::get_config(db)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("Missing settings")?;
        let (current_client, current_id) = state
            .client_for_nyaa_with_id(current.nyaa_download_client_id)
            .await
            .ok_or("Receive-only owner changed")?;
        if crate::services::shutdown::stopping()
            || current_id != client_id
            || current_client.protocol() != "torrent"
            || !enabled(&language_preferences::effective_config(db, &current, sid).await?)
            || current.nyaa_download_client_id != cfg.nyaa_download_client_id
            || current.minimum_torrent_seeders != cfg.minimum_torrent_seeders
            || !pack_selection_is_current(
                db,
                &row,
                &requirements,
                &cfg,
                &files,
                &result,
                PackClaim::Rotate,
            )
            .await?
            || grabbed_torrents::is_blocklisted_source(
                db,
                sid,
                &proof.info_hash,
                &result.title,
                Protocol::Torrent,
            )
            .await
            || !current_client
                .confirms_torrent_absent(&proof.info_hash)
                .await?
        {
            return Ok(());
        }
        grabbed_torrents::ensure_automatic_compatibility(
            db,
            &proof.info_hash,
            detail.id,
            Some(mapping),
        )
        .await?;
        let worker = receive_only::stage(proof, metadata, request, true).await?;
        let old_proof = receive_only_client::proof_for(&grab.hash, &old)?.clone();
        let old_key = grab.hash.clone();
        let _lock = tokio::task::spawn_blocking(move || turn::park(&old_key, &old_proof, &status))
            .await
            .map_err(|e| e.to_string())??;
        let saved = source_replay::rotate(
            db,
            grab,
            &worker.key,
            &result.title,
            &decision,
            source_replay::SourceRef {
                url,
                client_id: Some(client_id),
                ..Default::default()
            },
        )
        .await
        .map_err(|e| e.to_string())?;
        let mut outcomes = Vec::new();
        for ep in saved.episodes {
            episode_tags::record_candidate(
                db,
                sid,
                ep,
                &incoming,
                &result.title,
                &result.group,
                result.size_bytes,
                true,
                result.match_provenance.as_ref(),
                true,
            )
            .await
            .map_err(|e| e.to_string())?;
            outcomes.push((ep, Outcome::Queued(saved.id)));
        }
        record_outcomes(db, &row, &outcomes).await;
        outcomes::record_history(db, &row, &outcomes).await;
        worker.publish().await?;
        logger::info(
            db,
            LogCategory::Grab,
            "Switched idle receive-only upgrade to another verified pack",
            &format!(
                "series={sid}, old={}, new={}, episodes={wanted:?}",
                grab.id, saved.id
            ),
        )
        .await;
        return Ok(());
    }
    logger::info(
        db,
        LogCategory::AutoSearch,
        "No eligible alternative pack. Keeping receive-only retry.",
        &format!("series={sid}, grab={}", grab.id),
    )
    .await;
    Ok(())
}
