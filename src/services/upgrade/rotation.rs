//! A dry or definitively rejected private upgrade can change source, never
//! transport. Exchange the exact selection only when its proof is current.
use super::*;
use crate::models::grabbed_torrents::{self, GrabbedTorrent, source_replay};
use crate::services::{
    language_preferences, nyaa, receive_only,
    receive_only_client::{self, progress::Progress, turn},
    release_availability::{Policy, Protocol},
    source_numbering,
};
use auto_search::PackReason;

pub(super) static SEARCH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(in crate::services) fn schedule(
    state: &AppState,
    grab: &GrabbedTorrent,
    status: Option<Progress>,
) {
    // open() runs inside the import lock. Indexer and publisher requests
    // must not delay imports or take the dispatch locks in reverse order.
    let Ok(guard) = SEARCH.try_lock() else { return };
    let state = state.clone();
    let grab = grab.clone();
    tokio::spawn(async move {
        let _guard = guard;
        let rejected = status.is_none();
        if let Err(error) = retry(&state, &grab, status, rejected::Check::Immediate).await {
            tracing::warn!(grab_id=grab.id,%error,"Receive-only alternate check interrupted");
        }
        // A newer attempt has different receipts. A crash before this write
        // leaves the old check due, with pending ownership still protected.
        if rejected
            && !crate::services::shutdown::stopping()
            && let Ok(mut db) = state.db.acquire().await
            && let Err(error) = rejected::checked(&mut db, &grab).await
        {
            tracing::warn!(grab_id=grab.id,%error,"Could not finish alternate check");
        }
    });
}

pub(in crate::services) fn enabled(cfg: &config::Config) -> bool {
    cfg.upgrade_search_enabled
        && cfg.auto_redownload_failed
        && cfg.nyaa_enabled
        && cfg.post_processing_enabled
        && cfg.media_requirements_enabled
        && !cfg.media_root.trim().is_empty()
}

pub(super) async fn scheduled(state: &AppState, grab: &GrabbedTorrent) -> Option<bool> {
    if !receive_only::configured() {
        return None;
    }
    let Ok(_guard) = SEARCH.try_lock() else {
        logger::info(
            &state.db,
            LogCategory::AutoSearch,
            "Receive-only pack check busy. Selection kept for the next scan.",
            &format!("grab={}", grab.id),
        )
        .await;
        return None;
    };
    match retry(state, grab, None, rejected::Check::Scheduled).await {
        Ok(submitted) => submitted,
        Err(reason) => {
            logger::warn(
                &state.db,
                LogCategory::AutoSearch,
                "Receive-only pack retry held",
                &format!("grab={}, {reason}", grab.id),
            )
            .await;
            None
        }
    }
}

async fn retry(
    state: &AppState,
    grab: &GrabbedTorrent,
    status: Option<Progress>,
    check: rejected::Check,
) -> Result<Option<bool>, String> {
    let db = &state.db;
    let sid = grab.series_id;
    let settings = config::get_config(db)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("Missing settings")?;
    let cfg = language_preferences::effective_config(db, &settings, sid).await?;
    if !enabled(&cfg) || crate::services::shutdown::stopping() {
        return Ok(None);
    }
    let row = series::get_by_id(db, sid)
        .await
        .map_err(|e| e.to_string())?
        .filter(|s| s.allow_upgrades && !s.folder_name.is_empty())
        .ok_or("Upgrades unavailable")?;
    // Dispatch can still stop on a changed setting, receipt or client.
    // Save the search after dropping all dispatch locks, even on an error.
    let mut lookups = auto_search::BatchLookups::default();
    let result = Box::pin(retry_candidates(
        state,
        grab,
        status,
        check,
        cfg,
        &row,
        &mut lookups,
    ))
    .await;
    // Both an exhausted search and a successful handoff spent publication
    // lookups. Keep the ordering hint outside the dispatch locks. A failed
    // hint write must never make a committed transfer look unsuccessful.
    if matches!(result, Ok(Some(_)))
        && let Err(reason) = lookups.finish_discovery(db).await
    {
        tracing::warn!(series=sid, grab=grab.id, %reason, "Could not save pack lookup order");
    }
    lookups.save_checks(db, &row, &grab.episode_numbers).await;
    result
}

async fn retry_candidates(
    state: &AppState,
    grab: &GrabbedTorrent,
    status: Option<Progress>,
    check: rejected::Check,
    cfg: config::Config,
    row: &series::Series,
    lookups: &mut auto_search::BatchLookups,
) -> Result<Option<bool>, String> {
    let db = &state.db;
    let sid = grab.series_id;
    let old = grabbed_torrents::get_release_mapping(db, grab.id)
        .await?
        .filter(|m| m.stranded_upgrade())
        .ok_or("Missing private upgrade decision")?;
    let proof = receive_only_client::proof_for(&grab.hash, &old)?.clone();
    if proof.episodes() != grab.episode_numbers {
        return Ok(None);
    }
    let previous_hash = proof.info_hash.clone();
    if let Some(window) = status.clone() {
        let key = grab.hash.clone();
        if !tokio::task::spawn_blocking(move || turn::claim_search(&key, &proof, &window))
            .await
            .map_err(|e| e.to_string())??
        {
            return Ok(None);
        }
    } else {
        receive_only_client::header::retry_guard(db, grab, &proof, &cfg).await?;
        if crate::services::recent_episodes::release_on_hold(db, sid)
            .await
            .map_err(|e| e.to_string())?
        {
            logger::info(
                db,
                LogCategory::AutoSearch,
                "Rejected pack retry paused at the release failure limit",
                &format!("series={sid}, grab={}", grab.id),
            )
            .await;
            return Ok(None);
        }
        let mut connection = db.acquire().await.map_err(|e| e.to_string())?;
        if !rejected::current(&mut connection, grab, check)
            .await
            .map_err(|e| e.to_string())?
        {
            return Ok(None);
        }
    }
    let cached = metadata_cache::get_by_series_id(db, sid)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("Missing release metadata")?;
    let detail = auto_search::with_alternate_titles(cached.detail, &row.alternate_titles);
    let requirements = RequirementsPolicy::from_config(&cfg);
    let files = media::scan_series_folder_checked(&cfg.media_root, row).await?;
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
        return Ok(None);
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
        return Ok(None);
    }
    // The client IDs for worker jobs are synthetic. Exclude the real hashes,
    // including prior attempts even when they were published under other URLs.
    let skipped: HashSet<String> = sqlx::query_scalar::<_, String>(
        "SELECT lower(json_extract(release_mapping,'$.bound_source.info_hash')) FROM grabbed_torrents
         WHERE series_id=?1 AND hash LIKE 'receive-%' AND json_extract(release_mapping,'$.bound_source.info_hash') IS NOT NULL
         UNION SELECT lower(hash) FROM grabbed_torrents
         WHERE series_id=?1 AND state='imported' AND EXISTS (
           SELECT 1 FROM json_each(episode_numbers) WHERE value IN (SELECT value FROM json_each(?2)))")
        .bind(sid).bind(serde_json::json!(wanted).to_string())
        .fetch_all(db)
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .collect();
    let cfs = state.custom_formats.read().await.clone();
    let availability = Policy::load(&cfg, &state.indexers).await;
    let replacing = status.as_ref().map(|_| grab.id);
    lookups.set_private_retry(auto_search::PrivateRetry {
        turn: status
            .as_ref()
            .map_or(u32::from(check == rejected::Check::Scheduled), |report| {
                report.idle_turns.saturating_sub(3)
            }),
        wanted: wanted.clone(),
        excluded: skipped,
        replacing,
    });
    lookups
        .resume_discovery(db, sid, detail.id, grab.id)
        .await?;
    let (client, client_id) = state
        .client_for_nyaa_with_id(cfg.nyaa_download_client_id)
        .await
        .ok_or("Missing receive-only owner")?;
    if Some(client_id) != grab.download_client_id || client.protocol() != "torrent" {
        return Ok(None);
    }
    let eligible = |ep: i32, result: &nyaa::SearchResult, incoming: &ClassificationResult| {
        let Some((_, existing)) = targets
            .iter()
            .find(|(t, _)| matches!(t,auto_search::SearchTarget::Episode(n) if *n==ep))
        else {
            return false;
        };
        let reject = |reason| {
            if ep == first {
                lookups.note(result, reason);
            }
            false
        };
        if result.indexer_id.is_some() || result.replay_episodes.is_some() {
            return reject(PackReason::PrivateProof);
        }
        if !availability.allows_result(result) {
            return reject(PackReason::Availability);
        }
        if observed.is_installed_special(ep, result) {
            return reject(PackReason::Policy);
        }
        let installed = observed.files.get(&ep);
        let decision = judge_replacement_file(
            &requirements,
            installed,
            existing,
            tags.get(&ep),
            files.iter().find(|f| f.holds(ep)),
            incoming,
            result,
        );
        // Only a verified rejection can justify measuring an unknown alternative.
        // Never displace an inconclusive transfer. All other vetoes in the shared judge
        // still apply, and the worker preflight requires the actual target for
        // every selected file before any replacement is imported.
        if incoming.resolution == Resolution::Unknown
            && status.is_none()
            && matches!(decision, Err(source::UpgradeRejection::RequirementsMinimum))
            && installed.is_some_and(|old| {
                requirements.minimum_met(old)
                    && old.resolution.rank() < requirements.target_resolution.rank()
            })
            && incoming.source != source::Source::Dvd
        {
            return true;
        }
        if let Err(reason) = decision {
            return reject(PackReason::policy(reason, incoming.resolution));
        }
        if incoming.resolution.rank() < requirements.target_resolution.rank() {
            return reject(PackReason::BelowTarget);
        }
        true
    };
    let (choices, _) = Box::pin(auto_search::find_episode_batch_choices(
        db,
        &detail,
        &cfg,
        &auto_search::SearchTarget::Episode(first),
        &cfs,
        &state.indexers,
        Some(&|r, c| eligible(first, r, c)),
        Some(lookups),
        Some(&eligible),
        &[],
        None,
    ))
    .await;
    if status.is_none() {
        lookups
            .explain_previous(db, grab, detail.id, &previous_hash)
            .await;
    }
    for result in choices {
        lookups.note(&result, PackReason::PrivateProof);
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
        if url.is_empty() {
            lookups.note(&result, PackReason::Unavailable);
            continue;
        }
        // A bad listing must not exhaust the entire window. Nothing has
        // been written or submitted, so another distinct candidate is safe.
        lookups.note(&result, PackReason::Inspection);
        let inspect = async {
            let mut decision = mapping.clone().into_stranded_upgrade()?;
            if !client.confirms_torrent_absent(&proof.info_hash).await? {
                let mut connection = db.acquire().await.map_err(|e| e.to_string())?;
                let parent = receive_only::verified_parent(&mut connection, proof, true, replacing)
                    .await?
                    .filter(|p| p.client == client_id)
                    .ok_or("Existing torrent is not a disjoint stopped import")?;
                decision.paused_parent = Some(parent.generation);
            } else {
                grabbed_torrents::ensure_automatic_compatibility(
                    db,
                    &proof.info_hash,
                    detail.id,
                    Some(mapping),
                )
                .await?;
            }
            let metadata = nyaa::fetch_recovery_metainfo(publication, &proof.info_hash).await?;
            source_numbering::loader::refresh(db, proof).await?;
            let request = receive_only::request_for(proof, &metadata)?;
            if decision.paused_parent.is_some() {
                receive_only::verify_paused_files(db, client.as_ref(), proof, &request).await?;
            }
            Ok::<_, String>((metadata, request, decision))
        };
        let (metadata, request, decision) = match inspect.await {
            Ok(valid) => valid,
            Err(error) => {
                tracing::info!(grab_id=grab.id,%error,"Skipped unverified alternate pack");
                continue;
            }
        };
        lookups.note(&result, PackReason::Recheck);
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
                row,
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
        {
            return Ok(None);
        }
        if decision.paused_parent.is_some() {
            receive_only::verify_paused_files(db, current_client.as_ref(), proof, &request).await?;
        } else {
            if !current_client
                .confirms_torrent_absent(&proof.info_hash)
                .await?
            {
                return Ok(None);
            }
            grabbed_torrents::ensure_automatic_compatibility(
                db,
                &proof.info_hash,
                detail.id,
                Some(mapping),
            )
            .await?;
        }
        let worker = receive_only::stage(proof, metadata, request, true).await?;
        let _lock = if let Some(status) = status.clone() {
            let old_proof = receive_only_client::proof_for(&grab.hash, &old)?.clone();
            let old_key = grab.hash.clone();
            Some(
                tokio::task::spawn_blocking(move || turn::park(&old_key, &old_proof, &status))
                    .await
                    .map_err(|e| e.to_string())??,
            )
        } else {
            receive_only_client::header::retry_guard(
                db,
                grab,
                receive_only_client::proof_for(&grab.hash, &old)?,
                &cfg,
            )
            .await?
        };
        let saved = source_replay::rotate(
            db,
            grab,
            check,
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
        record_outcomes(db, row, &outcomes).await;
        outcomes::record_history(db, row, &outcomes).await;
        worker.publish().await?;
        lookups.note(
            &result,
            if incoming.resolution == Resolution::Unknown {
                PackReason::Measuring
            } else {
                PackReason::Queued
            },
        );
        logger::info(
            db,
            LogCategory::Grab,
            "Switched receive-only upgrade to another verified pack",
            &format!(
                "series={sid}, old={}, new={}, episodes={wanted:?}",
                grab.id, saved.id
            ),
        )
        .await;
        return Ok(Some(true));
    }
    if status.is_none() && check == rejected::Check::Scheduled {
        sqlx::query("UPDATE episode_upgrade_outcomes SET checked_at=unixepoch()
                WHERE series_id=? AND provider_id=? AND grab_id=? AND grabbed_at=? AND outcome='pack_retry_checked'")
                .bind(sid).bind(row.anilist_id).bind(grab.id).bind(&grab.grabbed_at)
                .execute(db).await.map_err(|e|e.to_string())?;
    }
    logger::info(
        db,
        LogCategory::AutoSearch,
        if status.is_some() { "No eligible alternative pack. Keeping receive-only retry." }
        else { "No eligible alternative for rejected pack. Installed files kept for the next upgrade scan." },
        &format!("series={sid}, grab={}", grab.id),
    )
    .await;
    Ok(Some(false))
}
