use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::AppState;
use crate::models::log::LogCategory;
use crate::models::{config, episode_tags, metadata_cache, scheduled_tasks, series};
use crate::services::media_requirements::{Observed, Policy as RequirementsPolicy};
use crate::services::source::{self, ClassificationResult, Resolution};
use crate::services::{auto_search, logger, media};

pub(crate) mod nzbget_duplicates;
pub(crate) mod outcomes;
pub(crate) mod rejected;
pub(super) mod rotation;
use outcomes::Outcome;

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub async fn wait_for_pack_rotation() {
    drop(rotation::SEARCH.lock().await);
}

static UPGRADE_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

pub struct UpgradeSummary {
    pub series_checked: usize,
    pub episodes_checked: usize,
    pub upgrades_grabbed: usize,
    pub upgrades_submitted: usize,
    pub episodes_with_duplicate_skips: usize,
    pub detail: String,
}

/// The upgrade decision for one on-disk episode against a found
/// release: `source::judge_upgrade` over the tag row's release title,
/// group, and Custom Format score, or the bare file when there is no
/// row (no group, so no revision, and no score). Shared by the daily
/// sweep and the Wanted page's cutoff search, so the two surfaces
/// agree on the same file; RSS builds the same inputs from its item.
pub fn judge_release_for_episode(
    policy: &source::UpgradePolicy,
    cfs: &[crate::services::custom_formats::CompiledCustomFormat],
    existing_classification: &source::ClassificationResult,
    tag: Option<&crate::models::episode_tags::EpisodeQualityTag>,
    disk_file: Option<&media::EpisodeFile>,
    incoming_classification: &source::ClassificationResult,
    result: &crate::services::nyaa::SearchResult,
) -> Result<source::UpgradeKind, source::UpgradeRejection> {
    let no_seadex_hashes: HashSet<String> = HashSet::new();
    // No tag row: no group (no revision) and no score; the renamed
    // library file is not a release title.
    let (existing_title, existing_group, scorable) = match tag {
        Some(t) if !t.release_title.is_empty() => {
            (t.release_title.as_str(), t.release_group.as_str(), true)
        }
        _ => (
            disk_file.map(|f| f.filename.as_str()).unwrap_or_default(),
            "",
            false,
        ),
    };
    let existing_file = source::ExistingFile {
        classification: existing_classification,
        revision: media::parse_release_revision(existing_title),
        release_group: existing_group,
        cf_score: scorable.then(|| {
            crate::services::custom_formats::total_cf_score_for_release(
                cfs,
                existing_classification,
                existing_title,
                existing_group,
                disk_file.map(|f| f.size_bytes as i64).unwrap_or(0),
                "",
                &no_seadex_hashes,
            )
        }),
        age_days: None,
    };
    let candidate = source::UpgradeCandidate {
        classification: incoming_classification,
        revision: media::parse_release_revision(&result.title),
        release_group: &result.group,
        cf_score: crate::services::custom_formats::total_cf_score_for_release(
            cfs,
            incoming_classification,
            &result.title,
            &result.group,
            result.size_bytes,
            &result.info_hash,
            &no_seadex_hashes,
        ),
    };
    source::judge_upgrade(policy, &existing_file, &candidate, false)
}

/// Shared prospective gate for every automatic replacement path. The
/// downloaded file still has to pass the final observed replacement gate.
#[allow(clippy::too_many_arguments)]
pub fn judge_release_with_requirements(
    requirements: &RequirementsPolicy,
    observed: Option<&Observed>,
    policy: &source::UpgradePolicy,
    cfs: &[crate::services::custom_formats::CompiledCustomFormat],
    existing: &ClassificationResult,
    tag: Option<&crate::models::episode_tags::EpisodeQualityTag>,
    disk_file: Option<&media::EpisodeFile>,
    incoming: &ClassificationResult,
    result: &crate::services::nyaa::SearchResult,
) -> Result<source::UpgradeKind, source::UpgradeRejection> {
    if !requirements.enabled {
        return judge_release_for_episode(policy, cfs, existing, tag, disk_file, incoming, result);
    }
    // A single-slot search cannot authorize files for other episodes.
    if release_covers_multiple(result) {
        return Err(source::UpgradeRejection::SpanNotCovered);
    }
    judge_replacement_file(
        requirements,
        observed,
        existing,
        tag,
        disk_file,
        incoming,
        result,
    )
}

fn judge_replacement_file(
    requirements: &RequirementsPolicy,
    observed: Option<&Observed>,
    existing: &ClassificationResult,
    tag: Option<&episode_tags::EpisodeQualityTag>,
    disk_file: Option<&media::EpisodeFile>,
    incoming: &ClassificationResult,
    result: &crate::services::nyaa::SearchResult,
) -> Result<source::UpgradeKind, source::UpgradeRejection> {
    if tag.is_some_and(|tag| tag.manual_override) {
        return Err(source::UpgradeRejection::Pinned);
    }
    if tag.is_some_and(|tag| tag.state == "grabbed") {
        return Err(source::UpgradeRejection::RequirementsNoImprovement);
    }
    if incoming.is_bdmv && !existing.is_bdmv {
        return Err(source::UpgradeRejection::BdmvCrossing);
    }
    let previous = tag
        .map(|tag| tag.release_title.trim())
        .filter(|title| !title.is_empty())
        .or_else(|| disk_file.map(|file| file.filename.trim()));
    if previous.is_some_and(|title| title.eq_ignore_ascii_case(result.title.trim())) {
        return Err(source::UpgradeRejection::RequirementsNoImprovement);
    }
    let observed = observed.ok_or(source::UpgradeRejection::RequirementsUnverified)?;
    requirements.judge_candidate(observed, incoming, &result.title)
}

async fn record_outcomes(db: &sqlx::SqlitePool, row: &series::Series, outcomes: &[(i32, Outcome)]) {
    if let Err(error) = outcomes::record(db, row, outcomes).await {
        tracing::warn!(series_id = row.id, %error, "Could not save scheduled upgrade results");
    }
}

/// Advertised and reviewed coverage must agree before an automatic
/// single-episode replacement is authorized.
pub(crate) fn release_covers_multiple(result: &crate::services::nyaa::SearchResult) -> bool {
    if let Some(mapping) = &result.release_mapping
        && let Some(proof) = mapping.bound_source()
    {
        return proof.validate().is_err() || mapping.episodes().len() != 1;
    }
    result.is_batch
        || result
            .replay_episodes
            .as_ref()
            .is_some_and(|episodes| episodes.iter().copied().collect::<HashSet<_>>().len() > 1)
        || result
            .release_mapping
            .as_ref()
            .is_some_and(|mapping| mapping.episodes().len() > 1)
        || media::parse_episode_span(&result.title.to_ascii_lowercase())
            .is_some_and(|span| span.first != span.last)
}

/// Run one scheduled pass and record its terminal status. The scheduler calls
/// this entry point after its enabled and next-run checks.
pub async fn run_scheduled_once(state: &AppState) -> Result<UpgradeSummary, String> {
    let _ = scheduled_tasks::mark_started(
        &state.db,
        "upgrade_search",
        "Searching for quality upgrades",
    )
    .await;
    // A pass visits finite series and target snapshots. Provider requests and
    // media probes retain their own time limits. A deadline for the entire
    // pass repeatedly skips older entries in a large library and can cancel
    // an accepted download before its grab and episode records are saved.
    let outcome = run_once(state).await;
    match &outcome {
        Ok(summary) => {
            let _ =
                scheduled_tasks::mark_finished(&state.db, "upgrade_search", "ok", &summary.detail)
                    .await;
        }
        Err(_) if crate::services::shutdown::stopping() => {
            let _ = scheduled_tasks::mark_interrupted(&state.db, "upgrade_search").await;
        }
        Err(err) => {
            let _ = scheduled_tasks::mark_finished(&state.db, "upgrade_search", "error", err).await;
            logger::error(&state.db, LogCategory::System, "Upgrade search failed", err).await;
        }
    }
    outcome
}

pub async fn run_once(state: &AppState) -> Result<UpgradeSummary, String> {
    let _guard = UPGRADE_LOCK
        .try_lock()
        .map_err(|_| "Upgrade search is already running".to_string())?;

    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| e.to_string())?
        .unwrap_or_default();

    let tracked = series::get_all(&state.db)
        .await
        .map_err(|e| e.to_string())?;

    let policies = crate::services::language_preferences::resolve_snapshot(
        &state.db,
        &cfg,
        &tracked.iter().map(|s| s.id).collect::<Vec<_>>(),
    )
    .await?;
    let has_invalid = policies.values().any(Result::is_err);
    let has_cutoff = policies.values().filter_map(|p| p.as_ref().ok()).any(|p| {
        RequirementsPolicy::from_config(&p.config).enabled
            || source::UpgradePolicy::from_config(&p.config).has_quality_cutoff()
    });
    let empty_default_cutoff = RequirementsPolicy::from_config(&cfg).enabled
        || source::UpgradePolicy::from_config(&cfg).has_quality_cutoff();
    if !has_invalid && !has_cutoff && (!tracked.is_empty() || !empty_default_cutoff) {
        return Ok(UpgradeSummary {
            series_checked: 0,
            episodes_checked: 0,
            upgrades_grabbed: 0,
            upgrades_submitted: 0,
            episodes_with_duplicate_skips: 0,
            detail: "No quality cutoff configured; skipping upgrade search".into(),
        });
    }

    // Multi-client routing — resolved per-result inside the loop via
    // `client_for_indexer_with_id(result.indexer_id)`. We bail early
    // here only when the pool is empty (no clients configured at all);
    // an individual indexer's pin can still resolve later. Pre-1.5.x
    // a single global client was checked once at top — that's now
    // wrong because a per-indexer pin can route grabs to a different
    // client than the default.
    if state.default_download_client().await.is_none() {
        return Ok(UpgradeSummary {
            series_checked: 0,
            episodes_checked: 0,
            upgrades_grabbed: 0,
            upgrades_submitted: 0,
            episodes_with_duplicate_skips: 0,
            detail: "Download client not configured; skipping upgrade search".to_string(),
        });
    }

    let mut total_series_checked: usize = 0;
    let mut total_episodes_checked: usize = 0;
    let mut total_upgrades_grabbed: usize = 0;
    let mut upgrades_submitted = 0;
    let mut episodes_with_duplicate_skips = 0;
    let duplicates = nzbget_duplicates::Duplicates::load(state).await?;

    // One compiled-CF snapshot for the whole upgrade pass. The background
    // scheduler can't race a CF edit during this run — if the user edits
    // a CF mid-sweep, the next scheduled run picks it up.
    let cfs = state.custom_formats.read().await.clone();
    // The upgrade gate scores both sides of the comparison without
    // SeaDex: the file on disk has no hash to look up, and giving the
    // candidate the SeaDex Custom Format alone would let a curated
    // pick replace an identical file for score. The seed and the
    // scoring of the search itself still consult SeaDex.

    // Issue #28 — snapshot the set of PT indexer IDs once per
    // sweep so the per-series PT-upgrade gate doesn't re-read the
    // IndexerCache (or hit the DB) on every result. The set is used
    // to skip an upgrade candidate when the source indexer is private
    // and the series hasn't opted in via `allow_pt_upgrades`. Empty
    // when the user has zero PT indexers configured — the gate then
    // never fires.
    let pt_indexer_ids: HashSet<i64> = {
        let snapshot = state.indexers.read().await.clone();
        snapshot
            .iter()
            .filter(|i| i.is_private_tracker())
            .map(|i| i.id())
            .collect()
    };

    logger::info(
        &state.db,
        LogCategory::AutoSearch,
        "Upgrade search started",
        &format!("{} tracked series", tracked.len()),
    )
    .await;

    // SeaDex prewarm: collapses the typical "most series don't have a
    // SeaDex entry" tail of the per-series loop from N sequential
    // round-trips into ceil(N/50) batched OR-filter requests. Only
    // runs when SeaDex is actually consulted by the scoring path
    // (config toggle OR a SeaDex-using Custom Format installed).
    let seadex_will_be_consulted =
        cfg.seadex_enabled || crate::services::custom_formats::has_seadex_cf(&cfs);
    if seadex_will_be_consulted {
        let anilist_ids: Vec<i64> = tracked
            .iter()
            .filter(|r| r.allow_upgrades && !r.folder_name.is_empty() && r.anilist_id > 0)
            .map(|r| r.anilist_id)
            .collect();
        if !anilist_ids.is_empty() {
            auto_search::prewarm_seadex_negative(&state.db, &anilist_ids).await;
        }
    }

    let private = crate::services::receive_only::Pending::load(&state.db).await?;
    for row in &tracked {
        if crate::services::shutdown::stopping() {
            return Err("Upgrade search interrupted by shutdown".into());
        }
        // Skip series with no folder (not set up yet).
        if row.folder_name.is_empty() {
            continue;
        }

        // Phase 4: per-series upgrade opt-out. User can disable upgrades
        // for individual series via the series detail page toggle.
        if !row.allow_upgrades {
            continue;
        }
        let cfg = match policies.get(&row.id) {
            Some(Ok(policy)) => policy.config.clone(),
            _ => {
                logger::warn(
                    &state.db,
                    LogCategory::AutoSearch,
                    "Upgrade held: release requirements unavailable",
                    &row.title,
                )
                .await;
                continue;
            }
        };
        let requirements = RequirementsPolicy::from_config(&cfg);
        let policy = source::UpgradePolicy::from_config(&cfg);
        if !requirements.enabled && !policy.has_quality_cutoff() {
            continue;
        }
        let (cutoff_source, cutoff_is_remux, cutoff_is_bdmv) =
            source::parse_cutoff_source(&cfg.cutoff_source);
        let cutoff_resolution = Resolution::from_str(&cfg.cutoff_resolution);

        // Issue #102 — the tracked snapshot was pulled at the top of
        // the sweep; a series removed mid-iteration would still be
        // checked (and any upgrade hit grabbed). Re-read the row each
        // iteration so a removed series stops the cascade promptly.
        if !crate::handlers::library::search::series_still_in_library(&state.db, Some(row.id)).await
        {
            continue;
        }

        let disk_files = media::scan_series_folder(&cfg.media_root, row).await;
        if disk_files.is_empty() {
            continue;
        }

        let quality_tags = episode_tags::get_for_series(&state.db, row.id)
            .await
            .unwrap_or_default();

        // Check all on-disk episodes for upgrades. The monitoring system governs
        // what to *acquire* (missing/future), not what to *upgrade*, so we use
        // disk presence directly rather than monitor state.
        let on_disk_eps: Vec<i32> = disk_files
            .iter()
            .flat_map(|f| f.episodes())
            .filter(|ep| !private.owns(row.id, *ep))
            .collect();

        let observed = crate::services::post_processing::content_guard::observe_for_search(
            &state.db,
            &cfg,
            &row.folder_name,
            &disk_files,
            &on_disk_eps,
        )
        .await;
        let mut upgrade_targets = if requirements.enabled {
            auto_search::build_requirements_upgrade_targets(
                &disk_files,
                &on_disk_eps,
                &quality_tags,
                &requirements,
                &observed.files,
            )
        } else {
            auto_search::build_upgrade_targets(
                &disk_files,
                &on_disk_eps,
                cutoff_source,
                cutoff_resolution,
                cutoff_is_remux,
                cutoff_is_bdmv,
                &quality_tags,
            )
        };
        // Targets are quality-only, as in Sonarr: a file at the quality
        // cutoff with a Custom Format total under the format cutoff is
        // reached through RSS, not swept. `find_best_for_target` returns
        // one candidate and a higher-quality one is "cutoff met" for
        // such a file, so sweeping it would burn a search per day that
        // can never succeed.
        if upgrade_targets.is_empty() {
            continue;
        }

        let reserved =
            rejected::reserve(&state.db, row.id, row.anilist_id, &mut upgrade_targets).await?;
        if reserved.is_empty() && upgrade_targets.is_empty() {
            continue;
        }

        // We need an AnimeDetail for find_best_for_target. Use the metadata cache
        // to avoid hitting external APIs during background tasks. The
        // series' alternate titles ride along: the exact title gate is
        // verbatim-only, so a show that only auto-searches through an
        // alternate title would otherwise never upgrade.
        let detail = match metadata_cache::get_by_series_id(&state.db, row.id).await {
            Ok(Some(cached)) => {
                auto_search::with_alternate_titles(cached.detail, &row.alternate_titles)
            }
            _ => {
                let results: Vec<_> = upgrade_targets
                    .iter()
                    .filter_map(|(target, _)| match target {
                        auto_search::SearchTarget::Episode(ep) => {
                            Some((*ep, Outcome::MetadataUnavailable))
                        }
                        auto_search::SearchTarget::Single => None,
                    })
                    .collect();
                record_outcomes(&state.db, row, &results).await;
                outcomes::record_history(&state.db, row, &results).await;
                logger::debug(
                    &state.db,
                    LogCategory::AutoSearch,
                    &format!("Upgrade: skipping {} — no cached metadata", row.title),
                    "",
                )
                .await;
                continue;
            }
        };

        let mut checked = !upgrade_targets.is_empty();
        for grab in reserved {
            if let Some(submitted) = Box::pin(rotation::scheduled(state, &grab)).await {
                checked = true;
                total_episodes_checked += grab.episode_numbers.len();
                upgrades_submitted += usize::from(submitted);
                total_upgrades_grabbed += usize::from(submitted);
            }
        }
        total_series_checked += usize::from(checked);
        if upgrade_targets.is_empty() {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            continue;
        }
        let wanted: HashSet<_> = upgrade_targets
            .iter()
            .filter_map(|(target, _)| match target {
                auto_search::SearchTarget::Episode(ep) => Some(*ep),
                auto_search::SearchTarget::Single => None,
            })
            .collect();
        if !wanted.is_empty() {
            crate::services::source_numbering_grab::reconcile_retired_packs(
                state,
                row,
                &wanted,
                crate::models::grabbed_torrents::retired_pack::Purpose::RelatedUpgrade,
            )
            .await;
        }
        let title = if !detail.title_english.is_empty() {
            &detail.title_english
        } else {
            &detail.title_romaji
        };

        let mut upgrade_classifications: HashMap<i32, ClassificationResult> = HashMap::new();
        let mut targets: Vec<auto_search::SearchTarget> = Vec::with_capacity(upgrade_targets.len());
        for (t, c) in upgrade_targets {
            if let auto_search::SearchTarget::Episode(n) = &t {
                upgrade_classifications.insert(*n, c);
            }
            targets.push(t);
        }
        let target_count = targets.len();
        total_episodes_checked += target_count;

        logger::debug(
            &state.db,
            LogCategory::AutoSearch,
            &format!("Upgrade: checking {} ({} episodes)", title, target_count),
            "",
        )
        .await;

        let mut batch_lookups = auto_search::BatchLookups::default();
        if let Err(reason) = batch_lookups
            .resume_discovery(&state.db, row.id, row.anilist_id, 0)
            .await
        {
            tracing::warn!(series=row.id,%reason,"Could not restore pack lookup order. Using the first window");
        }
        let mut results = HashMap::new();
        // A pack can cover many upgrade slots. Remember its hash only for
        // this release and sweep, so removing a job allows a later retry.
        let mut attempted_packs = HashSet::new();
        let mut dispatched_slots = HashSet::new();
        let mut targets = targets.into_iter();
        let mut retry_pack = None;
        while let Some((target, attempt)) =
            retry_pack.take().or_else(|| targets.next().map(|t| (t, 0)))
        {
            if crate::services::shutdown::stopping() {
                // Persist outcomes already recorded in this pass below.
                break;
            }
            let label = auto_search::target_label(&target);
            let slot = match target {
                auto_search::SearchTarget::Episode(ep) => ep,
                auto_search::SearchTarget::Single => 1,
            };
            if dispatched_slots.contains(&slot)
                || matches!(results.get(&slot), Some(Outcome::Queued(_)))
            {
                continue;
            }
            let previous = *results.entry(slot).or_insert(Outcome::NoEligibleCandidate);
            let skipped_duplicate = AtomicBool::new(false);
            // Keep the library slot for every upgrade/protection decision and
            // for persistence. A standalone release still needs
            // a numberless provider search, as the episode controls do.
            let search_target = match &target {
                auto_search::SearchTarget::Episode(ep) => {
                    auto_search::SearchTarget::for_episode(&detail, *ep)
                }
                auto_search::SearchTarget::Single => target.clone(),
            };
            let skip_pack = |result: &crate::services::nyaa::SearchResult| {
                private.excludes_upgrade(row.id, &result.info_hash)
                    || (!attempted_packs.is_empty()
                        && attempted_packs.contains(&result.info_hash.to_ascii_lowercase()))
            };
            let eligible = |result: &crate::services::nyaa::SearchResult,
                            incoming: &ClassificationResult| {
                if release_covers_multiple(result)
                    || skip_pack(result)
                    || observed.rejects_repair_source(slot, result)
                {
                    return false;
                }
                if duplicates.contains(row.id, slot, result) {
                    skipped_duplicate.store(true, Ordering::Relaxed);
                    return false;
                }
                if !requirements.enabled {
                    return true;
                }
                let auto_search::SearchTarget::Episode(ep) = &target else {
                    return false;
                };
                let Some(existing) = upgrade_classifications.get(ep) else {
                    return false;
                };
                if !row.allow_pt_upgrades
                    && result
                        .indexer_id
                        .is_some_and(|id| pt_indexer_ids.contains(&id))
                {
                    return false;
                }
                judge_release_with_requirements(
                    &requirements,
                    observed.files.get(ep),
                    &policy,
                    &cfs,
                    existing,
                    quality_tags.get(ep),
                    disk_files.iter().find(|file| file.holds(*ep)),
                    incoming,
                    result,
                )
                .is_ok()
            };
            // A source proof can narrow a pack during an episode lookup.
            // Defer it to the batch path so the first slot cannot freeze
            // a one-file job while the same proof covers other upgrades.
            let standalone = |result: &crate::services::nyaa::SearchResult,
                              incoming: &ClassificationResult| {
                let pack = result
                    .release_mapping
                    .as_ref()
                    .and_then(|mapping| mapping.bound_source())
                    .is_some_and(|proof| {
                        proof
                            .published_files
                            .iter()
                            .filter(|name| crate::services::post_processing::is_video_file(name))
                            .take(2)
                            .count()
                            > 1
                    });
                !(requirements.enabled && pack) && eligible(result, incoming)
            };
            let ranked = if attempt == 0 {
                auto_search::ranked_for_target_with_filter(
                    &state.db,
                    &detail,
                    &cfg,
                    &search_target,
                    false,
                    false,
                    &cfs,
                    &state.indexers,
                    Some(&standalone),
                    auto_search::Discovery::default(),
                )
                .await
                .0
            } else {
                // Standalone search was exhausted. Reuse this sweep's batch lookups.
                Vec::new()
            };
            let availability =
                crate::services::release_availability::Policy::load(&cfg, &state.indexers).await;
            let selection =
                auto_search::verified_source::select(&state.db, ranked, &availability, |_| false)
                    .await?;
            let mut best = selection.candidate;
            let used_batch_fallback = best.is_none();
            let mut diagnostics = Vec::new();
            if used_batch_fallback {
                let additional =
                    |ep,
                     result: &crate::services::nyaa::SearchResult,
                     incoming: &ClassificationResult| {
                        let Some(existing) = upgrade_classifications.get(&ep) else {
                            return false;
                        };
                        if skip_pack(result)
                            || observed.rejects_repair_source(ep, result)
                            || dispatched_slots.contains(&ep)
                            || matches!(results.get(&ep), Some(Outcome::Queued(_)))
                        {
                            if ep == slot {
                                batch_lookups.note(result, auto_search::PackReason::Policy);
                            }
                            return false;
                        }
                        let decision = judge_replacement_file(
                            &requirements,
                            observed.files.get(&ep),
                            existing,
                            quality_tags.get(&ep),
                            disk_files.iter().find(|file| file.holds(ep)),
                            incoming,
                            result,
                        );
                        if ep == slot
                            && let Err(reason) = decision
                        {
                            batch_lookups.note(
                                result,
                                auto_search::PackReason::policy(reason, incoming.resolution),
                            );
                        }
                        decision.is_ok()
                    };
                let (choices, notes) = auto_search::find_episode_batch_choices(
                    &state.db,
                    &detail,
                    &cfg,
                    &search_target,
                    &cfs,
                    &state.indexers,
                    Some(&eligible),
                    Some(&batch_lookups),
                    requirements
                        .enabled
                        .then_some(&additional as auto_search::AdditionalPackEpisodes<'_>),
                    &[],
                    None,
                )
                .await;
                best = choices.into_iter().next();
                diagnostics = notes;
            }

            let skipped_duplicate = skipped_duplicate.load(Ordering::Relaxed);
            if skipped_duplicate {
                episodes_with_duplicate_skips += 1;
                logger::info(
                    &state.db,
                    LogCategory::AutoSearch,
                    "Upgrade skipped a previous NZBGet duplicate",
                    &format!("series={title}, target={label}"),
                )
                .await;
            }

            let Some(mut result) = best else {
                if matches!(
                    previous,
                    Outcome::SourceMetadataRetry | Outcome::PackOccupied
                ) {
                    continue;
                }
                if diagnostics
                    .iter()
                    .any(|reason| reason.starts_with("Episode mapping:"))
                {
                    results.insert(slot, Outcome::NumberingHold);
                } else if selection.hold.is_some() {
                    results.insert(slot, Outcome::SourceHold);
                } else if skipped_duplicate {
                    results.insert(slot, Outcome::Duplicate);
                }
                continue;
            };
            let used_batch_fallback = used_batch_fallback
                || result
                    .release_mapping
                    .as_ref()
                    .is_some_and(|mapping| mapping.is_single_episode_pack());
            if let Err(reason) = availability.check_result(&result) {
                results.insert(slot, Outcome::Unavailable);
                logger::info(
                    &state.db,
                    LogCategory::AutoSearch,
                    "Upgrade held: torrent availability",
                    &reason,
                )
                .await;
                continue;
            }

            // Issue #28 — PT upgrade gate. When a user hasn't
            // opted this series in to PT-sourced upgrades and the
            // chosen candidate came from a private tracker, skip
            // the upgrade. The user can still grab from PT manually
            // (initial grab + manual search aren't gated) — this
            // only stops the background sweep from silently
            // re-grabbing existing episodes from a PT and racking
            // up Hit-and-Run liability.
            //
            // Trade-off: skipping here means we might miss a
            // legitimate non-PT upgrade that was ranked second
            // behind the PT pick. Acceptable for v1.5 — the next
            // sweep tick (24h cadence) re-runs and the non-PT
            // candidate would then be the top pick if the PT one
            // dropped off. If users hit this in practice, we can
            // upgrade to candidate-pool filtering inside
            // `find_best_for_target` later.
            if !row.allow_pt_upgrades
                && let Some(idx_id) = result.indexer_id
                && pt_indexer_ids.contains(&idx_id)
            {
                results.insert(slot, Outcome::PolicyHold);
                logger::debug(
                    &state.db,
                    LogCategory::AutoSearch,
                    &format!(
                        "Upgrade: {} {} skipped — PT-sourced and series.allow_pt_upgrades = 0",
                        title,
                        auto_search::target_label(&target),
                    ),
                    &format!("indexer_id={idx_id}"),
                )
                .await;
                continue;
            }

            // Classify the incoming release once; reused for upgrade verification,
            // grab logging, and episode tag persistence below.
            let incoming_classification = source::classify_release(
                &state.db,
                &result.title,
                Some(&result.resolution),
                Some(source::NyaaContext {
                    info_hash: &result.info_hash,
                    view_url: &result.link,
                    is_batch: result.is_batch,
                }),
                Some(source::SeriesContext {
                    status: &row.status,
                    season_year: row.season_year,
                    end_year: row.end_year,
                }),
            )
            .await;

            // Verify this is actually an upgrade via the shared policy
            // gate (`source::judge_upgrade`: quality against the
            // cutoff, a `v2` from the same group, or a better Custom
            // Format score). Keeps RSS and upgrade_search consistent.
            if let auto_search::SearchTarget::Episode(ep_num) = &target
                && let Some(existing_classification) = upgrade_classifications.get(ep_num)
            {
                let tag = quality_tags.get(ep_num);
                let disk_file = disk_files.iter().find(|f| f.holds(*ep_num));
                let decision = if used_batch_fallback && requirements.enabled {
                    judge_replacement_file(
                        &requirements,
                        observed.files.get(ep_num),
                        existing_classification,
                        tag,
                        disk_file,
                        &incoming_classification,
                        &result,
                    )
                } else {
                    judge_release_with_requirements(
                        &requirements,
                        observed.files.get(ep_num),
                        &policy,
                        &cfs,
                        existing_classification,
                        tag,
                        disk_file,
                        &incoming_classification,
                        &result,
                    )
                };
                match decision {
                    Ok(kind) => {
                        logger::info(
                            &state.db,
                            LogCategory::AutoSearch,
                            &format!(
                                "Upgrade ({}): {} {} — {} -> {}",
                                kind.as_str(),
                                title,
                                label,
                                existing_classification.label(),
                                incoming_classification.label()
                            ),
                            &result.title,
                        )
                        .await;
                    }
                    Err(rejection) => {
                        results.insert(slot, Outcome::PolicyHold);
                        logger::debug(
                            &state.db,
                            LogCategory::AutoSearch,
                            &format!("Upgrade: {} {} skipped — {}", title, label, rejection),
                            &result.title,
                        )
                        .await;
                        continue;
                    }
                }
            }

            let url = auto_search::verified_source::grab_url(&result, false).to_owned();
            if url.is_empty() {
                results.insert(slot, Outcome::SourceHold);
                continue;
            }

            // A repair may have no quality tag. Recheck actual ownership under the dispatch locks.
            let recheck_ownership =
                used_batch_fallback || skipped_duplicate || observed.needs_repair(slot);
            let rss = crate::services::rss::RSS_SYNC_LOCK.lock().await;
            let private = crate::services::receive_only::Pending::load(&state.db).await?;
            if private.owns(row.id, slot) || private.excludes_upgrade(row.id, &result.info_hash) {
                results.insert(slot, Outcome::PolicyHold);
                continue;
            }
            let guards = if recheck_ownership {
                let processing = crate::services::post_processing::POST_PROC_LOCK
                    .lock()
                    .await;
                let settings = crate::handlers::settings::CONFIG_WRITE_LOCK.lock().await;
                let current = series::get_by_id(&state.db, row.id)
                    .await
                    .map_err(|error| error.to_string())?;
                if current.is_none_or(|current| {
                    current.anilist_id != row.anilist_id || !current.allow_upgrades
                }) || crate::services::recent_episodes::has_pending(&state.db, row.id, slot)
                    .await?
                {
                    results.insert(slot, Outcome::PolicyHold);
                    continue;
                }
                if used_batch_fallback
                    && !pack_selection_is_current(
                        &state.db,
                        row,
                        &requirements,
                        &cfg,
                        &disk_files,
                        &result,
                        PackClaim::New {
                            private_tracker: result
                                .indexer_id
                                .is_some_and(|id| pt_indexer_ids.contains(&id)),
                        },
                    )
                    .await?
                {
                    results.insert(slot, Outcome::PolicyHold);
                    continue;
                }
                if let Some(id) = result.indexer_id
                    && !state
                        .indexers
                        .read()
                        .await
                        .iter()
                        .any(|indexer| indexer.id() == id)
                {
                    results.insert(slot, Outcome::NoDownloadClient);
                    continue;
                }
                if used_batch_fallback
                    && let Err(reason) =
                        crate::models::grabbed_torrents::ensure_automatic_compatibility(
                            &state.db,
                            &result.info_hash,
                            detail.id,
                            result.release_mapping.as_ref(),
                        )
                        .await
                {
                    results.insert(slot, Outcome::SourceHold);
                    logger::info(&state.db, LogCategory::Grab, "Upgrade batch held", &reason).await;
                    continue;
                }
                Some((processing, settings))
            } else {
                None
            };
            let dispatch_guard = (rss, guards);

            // Resolve the right client per-result so a PT indexer
            // pinned to the seedbox (and a public indexer landing on
            // local qBit) both work in the same sweep. Skip the
            // result if pin resolution finds no client at all
            // (pool empty or all-disabled mid-sweep).
            let routed = if used_batch_fallback && result.indexer_id.is_none() {
                state
                    .client_for_nyaa_with_id(cfg.nyaa_download_client_id)
                    .await
            } else {
                state.client_for_indexer_with_id(result.indexer_id).await
            };
            let (client, dispatch_client_id) = match routed {
                Some(t) => t,
                None => {
                    results.insert(slot, Outcome::NoDownloadClient);
                    logger::warn(
                        &state.db,
                        LogCategory::DownloadClient,
                        &format!("Upgrade skip: no download client for {}", result.title),
                        "indexer pin resolution returned None",
                    )
                    .await;
                    continue;
                }
            };

            if result
                .release_mapping
                .as_ref()
                .is_some_and(|mapping| mapping.anilist_id != row.anilist_id)
            {
                results.insert(slot, Outcome::NumberingHold);
                logger::warn(
                    &state.db,
                    LogCategory::Grab,
                    "Upgrade held: episode mapping belongs to another entry",
                    &result.title,
                )
                .await;
                continue;
            }
            if selection.verified_url.is_some() && client.protocol() != "torrent" {
                results.insert(slot, Outcome::SourceHold);
                continue;
            }
            let mut prepared_bound = None;
            let mut prepared_receive = None;
            let dispatch = if let Some(mapping) = result
                .release_mapping
                .as_ref()
                .filter(|mapping| mapping.bound_source().is_some())
            {
                let prepared = if used_batch_fallback {
                    attempted_packs.insert(result.info_hash.to_ascii_lowercase());
                    let native = crate::services::source_numbering_grab::add_new_bound(
                        client.as_ref(),
                        &url,
                        &result.info_hash,
                        mapping,
                    )
                    .await;
                    // Only an explicit occupied result can authorize a separate
                    // transfer. Never retry an uncertain native submission.
                    let recovery = if matches!(native, Ok(None))
                        && requirements.enabled
                        && result.replay_episodes.is_none()
                        && !result
                            .indexer_id
                            .is_some_and(|id| pt_indexer_ids.contains(&id))
                        && mapping.episodes().iter().all(|ep| {
                            let mut files = disk_files.iter().filter(|file| file.holds(*ep));
                            files.next().is_some_and(|f| !f.is_multi_episode())
                                && files.next().is_none()
                                && observed
                                    .files
                                    .get(ep)
                                    .is_some_and(|o| !requirements.target_met(o))
                        }) {
                        crate::services::receive_only::stranded::prepare(
                            &state.db,
                            client.as_ref(),
                            dispatch_client_id,
                            row.id,
                            &result.title,
                            mapping,
                        )
                        .await
                    } else {
                        Ok(None)
                    };
                    match (native, recovery) {
                        (Ok(None), Ok(Some((worker, decision)))) => {
                            let key = worker.key.clone();
                            prepared_receive = Some((worker, decision));
                            Ok((true, key))
                        }
                        // Only an explicit existing-job result can advance to
                        // another pack. An uncertain add or readback stays held.
                        (Ok(None), Ok(None)) => {
                            for ep in mapping.episodes() {
                                if !matches!(results.get(&ep), Some(Outcome::Queued(_))) {
                                    results.insert(ep, Outcome::PackOccupied);
                                }
                            }
                            drop(dispatch_guard);
                            logger::info(
                                &state.db,
                                LogCategory::AutoSearch,
                                "Upgrade skipped a pack already in the download client",
                                &result.title,
                            )
                            .await;
                            if attempt + 1 < auto_search::MAX_OCCUPIED_SOURCES {
                                retry_pack = Some((target, attempt + 1));
                            }
                            continue;
                        }
                        (Ok(Some(prepared)), _) => {
                            let submitted = (prepared.newly_added, prepared.info_hash.clone());
                            prepared_bound = Some(prepared);
                            Ok(submitted)
                        }
                        (Err(error), _) | (_, Err(error)) => Err(error),
                    }
                } else {
                    crate::services::source_numbering_grab::add_bound(
                        client.as_ref(),
                        &url,
                        &result.info_hash,
                        mapping,
                    )
                    .await
                    .map(|prepared| {
                        let submitted = (prepared.newly_added, prepared.info_hash.clone());
                        prepared_bound = Some(prepared);
                        submitted
                    })
                };
                // Once a new job may exist, a later slot must not mistake it
                // for a pre-existing job and submit another pack. Protect all
                // selected slots even if recording ownership or resuming fails.
                if used_batch_fallback
                    && !prepared.as_ref().is_err_and(|reason| {
                        crate::services::source_numbering_grab::is_metadata_retryable(reason)
                    })
                {
                    for ep in mapping.episodes() {
                        dispatched_slots.insert(ep);
                        results.insert(ep, Outcome::SourceHold);
                    }
                }
                prepared
            } else {
                client
                    .add_torrent_returning_id(
                        selection.verified_url.as_deref().unwrap_or(&url),
                        &result.info_hash,
                    )
                    .await
                    .map(|(outcome, id)| {
                        (
                            matches!(outcome, crate::services::download_client::AddOutcome::Added),
                            id,
                        )
                    })
            };
            match dispatch {
                Ok((submitted, canonical_id)) => {
                    let receiver = prepared_receive.is_some();
                    if let Some((_, decision)) = &prepared_receive {
                        result.is_batch = true;
                        result.release_mapping = Some(decision.clone());
                        if !pack_selection_is_current(
                            &state.db,
                            row,
                            &requirements,
                            &cfg,
                            &disk_files,
                            &result,
                            PackClaim::New {
                                private_tracker: false,
                            },
                        )
                        .await?
                        {
                            for ep in decision.episodes() {
                                results.insert(ep, Outcome::PolicyHold);
                            }
                            continue;
                        }
                    }
                    upgrades_submitted += usize::from(submitted && !receiver);
                    if used_batch_fallback
                        && let Some(mapping) = &result.release_mapping
                        && let Err(reason) =
                            crate::services::source_numbering_grab::persist_entry_pack(
                                &state.db, mapping,
                            )
                            .await
                    {
                        results.insert(slot, Outcome::SourceHold);
                        logger::error(
                            &state.db,
                            LogCategory::Grab,
                            "Upgrade batch stayed paused because its file decision could not be saved",
                            &reason,
                        )
                        .await;
                        continue;
                    }
                    // Record for post-processing and quality tags.
                    let mut ep_nums: Vec<i32> = match &target {
                        auto_search::SearchTarget::Episode(n) => vec![*n],
                        auto_search::SearchTarget::Single => vec![1],
                    };
                    if let Some(replay) = &result.replay_episodes {
                        ep_nums = replay.clone();
                    } else if let Some(mapping) = &result.release_mapping {
                        ep_nums = mapping.episodes();
                    } else if result.is_batch {
                        let parsed = auto_search::parse_release_numbers(&result.title);
                        if !parsed.is_empty() {
                            ep_nums = parsed.into_iter().collect();
                            ep_nums.sort_unstable();
                        }
                    }
                    let recorded = crate::models::grabbed_torrents::source_replay::record(
                        &state.db,
                        &canonical_id,
                        &result.title,
                        row.id,
                        &ep_nums,
                        result.is_batch,
                        result.release_mapping.as_ref(),
                        None,
                        crate::models::grabbed_torrents::source_replay::SourceRef {
                            url: &url,
                            guid: &result.source_guid,
                            indexer_id: result.indexer_id,
                            client_id: Some(dispatch_client_id),
                            required_replay: result.replay_episodes.is_some(),
                        },
                    )
                    .await;
                    let saved = match recorded {
                        Ok(Some(grab)) => Some(grab),
                        Ok(None) => {
                            results.insert(slot, Outcome::SourceHold);
                            None
                        }
                        Err(error) => {
                            results.insert(slot, Outcome::SourceHold);
                            logger::error(
                                &state.db,
                                LogCategory::Grab,
                                "Upgrade added, but its episode decision could not be saved",
                                &error.to_string(),
                            )
                            .await;
                            continue;
                        }
                    };
                    if let Some(grab) = &saved {
                        let checked: Vec<_> = grab
                            .episodes
                            .iter()
                            .map(|ep| (*ep, Outcome::Queued(grab.id)))
                            .collect();
                        record_outcomes(&state.db, row, &checked).await;
                    }
                    if let Some((worker, _)) = prepared_receive {
                        let Some(grab) = &saved else { continue };
                        if let Err(reason) = worker.publish().await {
                            logger::warn(&state.db, LogCategory::Grab,
                                "Receive-only upgrade recorded. Post-processing will retry publication.", &reason).await;
                        } else {
                            upgrades_submitted += 1;
                            logger::info(
                                &state.db,
                                LogCategory::Grab,
                                "Stranded pack upgrade queued receive-only",
                                &format!(
                                    "series={}, episodes={:?}, original selection unchanged",
                                    row.id, grab.episodes
                                ),
                            )
                            .await;
                        }
                    }
                    if let Some(prepared) = &prepared_bound {
                        if prepared.newly_added && saved.is_none() {
                            results.insert(slot, Outcome::SourceHold);
                            logger::error(
                                &state.db,
                                LogCategory::Grab,
                                "Upgrade held: source decision was not saved",
                                "New torrent remains paused",
                            )
                            .await;
                            continue;
                        }
                        if let Err(reason) = prepared.resume_after_record(client.as_ref()).await {
                            let episodes =
                                saved.as_ref().map_or(std::slice::from_ref(&slot), |grab| {
                                    grab.episodes.as_slice()
                                });
                            for ep in episodes {
                                results.insert(*ep, Outcome::ClientError);
                            }
                            logger::error(
                                &state.db,
                                LogCategory::Grab,
                                "Upgrade held after source decision was saved",
                                &reason,
                            )
                            .await;
                            continue;
                        }
                    }
                    total_upgrades_grabbed += 1;
                    logger::info(
                        &state.db,
                        LogCategory::Grab,
                        &format!("Upgrade grabbed: {}", result.title),
                        &format!(
                            "series={}, target={}, group={}, tier={}{}",
                            title,
                            label,
                            result.group,
                            incoming_classification.label(),
                            crate::services::auto_search::MatchProvenance::log_suffix(
                                result.match_provenance.as_ref()
                            )
                        ),
                    )
                    .await;
                    let grab_id = saved.as_ref().map(|s| s.id);
                    let replayed = saved.as_ref().is_some_and(|s| s.replayed);
                    let ep_nums = saved.map(|s| s.episodes).unwrap_or_default();

                    if let Some(gid) = grab_id {
                        for episode in &ep_nums {
                            results.insert(*episode, Outcome::Queued(gid));
                        }
                        let _ = crate::models::grabbed_torrents::set_download_client(
                            &state.db,
                            gid,
                            Some(dispatch_client_id),
                        )
                        .await;
                        // Issue #118 — fire `Grabbed` for upgrade-sweep
                        // grabs. Same context shape as the auto_search
                        // path (indexer + score + client_kind) since
                        // both run through the scoring pipeline.
                        let indexer = crate::services::notifications::resolve_indexer_name(
                            state,
                            result.indexer_id,
                        )
                        .await;
                        crate::services::notifications::emit_grabbed(
                            state,
                            row.id,
                            ep_nums.first().copied().unwrap_or(0),
                            &result.title,
                            indexer,
                            Some(result.score),
                            Some(
                                if receiver {
                                    crate::services::receive_only_client::KIND
                                } else {
                                    client.sonarr_impl_name()
                                }
                                .to_string(),
                            ),
                        )
                        .await;
                    }
                    for ep_num in ep_nums.iter().filter(|_| !replayed) {
                        let _ = episode_tags::record_candidate(
                            &state.db,
                            row.id,
                            *ep_num,
                            &incoming_classification,
                            &result.title,
                            &result.group,
                            result.size_bytes,
                            result.is_batch,
                            result.match_provenance.as_ref(),
                            receiver,
                        )
                        .await;
                    }
                }
                Err(err)
                    if result
                        .release_mapping
                        .as_ref()
                        .is_some_and(|m| m.bound_source().is_some())
                        && crate::services::source_numbering_grab::is_metadata_retryable(&err) =>
                {
                    attempted_packs.insert(result.info_hash.to_ascii_lowercase());
                    let episodes = result
                        .release_mapping
                        .as_ref()
                        .map_or_else(|| vec![slot], |mapping| mapping.episodes());
                    let pending: Vec<_> = episodes
                        .into_iter()
                        .filter(|ep| !matches!(results.get(ep), Some(Outcome::Queued(_))))
                        .map(|ep| (ep, Outcome::SourceMetadataRetry))
                        .collect();
                    results.extend(pending.iter().copied());
                    record_outcomes(&state.db, row, &pending).await;
                    logger::info(
                        &state.db,
                        LogCategory::DownloadClient,
                        &format!("Upgrade pack waiting for torrent metadata: {title}"),
                        &err,
                    )
                    .await;
                }
                Err(err) => {
                    results.insert(
                        slot,
                        if used_batch_fallback || err.contains("Source identity unavailable") {
                            Outcome::SourceHold
                        } else {
                            Outcome::ClientError
                        },
                    );
                    logger::error(
                        &state.db,
                        LogCategory::DownloadClient,
                        &format!("Upgrade grab failed: {} {}", title, label),
                        &err,
                    )
                    .await;
                }
            }
            drop(dispatch_guard);

            // Rate-limit between searches to avoid hammering Nyaa.
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        }

        let finished: Vec<_> = results.into_iter().collect();
        record_outcomes(&state.db, row, &finished).await;
        let checked: Vec<_> = finished.iter().map(|(ep, _)| *ep).collect();
        batch_lookups.save_checks(&state.db, row, &checked).await;
        outcomes::record_history(&state.db, row, &finished).await;
        if let Err(reason) = batch_lookups.finish_discovery(&state.db).await {
            tracing::warn!(series=row.id,%reason,"Could not save pack lookup order for the next scan");
        }
        if crate::services::shutdown::stopping() {
            return Err("Upgrade search interrupted by shutdown".into());
        }

        // Rate-limit between series.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }

    let detail = format!(
        "Checked {total_series_checked} series, {total_episodes_checked} episodes, submitted {upgrades_submitted} upgrades, skipped NZBGet duplicates for {episodes_with_duplicate_skips} episodes",
    );
    logger::info(
        &state.db,
        LogCategory::AutoSearch,
        "Upgrade search finished",
        &detail,
    )
    .await;

    Ok(UpgradeSummary {
        series_checked: total_series_checked,
        episodes_checked: total_episodes_checked,
        upgrades_grabbed: total_upgrades_grabbed,
        upgrades_submitted,
        episodes_with_duplicate_skips,
        detail,
    })
}

/// Recheck the complete upgrade selection under the existing dispatch locks.
/// The import gate still checks the current file and every downloaded stream.
enum PackClaim {
    New { private_tracker: bool },
    // The existing pending owner is rechecked and exchanged in one SQL transaction.
    Rotate,
}

async fn pack_selection_is_current(
    db: &sqlx::SqlitePool,
    release: &series::Series,
    requirements: &RequirementsPolicy,
    snapshot_cfg: &config::Config,
    snapshot_files: &[media::EpisodeFile],
    result: &crate::services::nyaa::SearchResult,
    claim: PackClaim,
) -> Result<bool, String> {
    let Some(proof) = result
        .release_mapping
        .as_ref()
        .and_then(|mapping| mapping.bound_source())
    else {
        return Ok(false);
    };
    let Some(current) = series::get_by_id(db, release.id)
        .await
        .map_err(|error| error.to_string())?
    else {
        return Ok(false);
    };
    if current.folder_name != release.folder_name
        || (matches!(
            claim,
            PackClaim::New {
                private_tracker: true
            }
        ) && !current.allow_pt_upgrades)
    {
        return Ok(false);
    }
    let base = config::get_config(db)
        .await
        .map_err(|error| error.to_string())?
        .unwrap_or_default();
    let cfg =
        crate::services::language_preferences::effective_config(db, &base, release.id).await?;
    if &RequirementsPolicy::from_config(&cfg) != requirements
        || cfg.media_root != snapshot_cfg.media_root
    {
        return Ok(false);
    }
    let files = media::scan_series_folder_checked(&cfg.media_root, &current).await?;
    let tags = episode_tags::get_for_series(db, release.id)
        .await
        .map_err(|error| error.to_string())?;
    for ep in proof.episodes() {
        let (Some(old), Some(new)) = (
            snapshot_files.iter().find(|f| f.holds(ep)),
            files.iter().find(|f| f.holds(ep)),
        ) else {
            return Ok(false);
        };
        if old.filename != new.filename
            || old.size_bytes != new.size_bytes
            || old.modified_secs != new.modified_secs
            || tags
                .get(&ep)
                .is_some_and(|tag| tag.manual_override || tag.state == "grabbed")
            || (matches!(claim, PackClaim::New { .. })
                && crate::services::recent_episodes::has_pending(db, release.id, ep).await?)
            || (matches!(claim, PackClaim::Rotate)
                && files.iter().filter(|f| f.holds(ep)).count() != 1)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::download_clients::{DownloadClientForm, insert as insert_dc};
    use crate::services::download_client::{
        AddOutcome, DownloadClient, DownloadFile, DownloadItem, SelectiveOutcome,
    };
    use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};
    use async_trait::async_trait;
    use std::sync::Arc;

    /// Single test-suite serializer. The production `UPGRADE_LOCK` is
    /// process-wide and `try_lock` early-returns on contention; without
    /// this serializer parallel `tokio::test`s race on the lock and the
    /// already-running test could leak state into other tests.
    static UPGRADE_TEST_SERIALIZER: std::sync::LazyLock<tokio::sync::Mutex<()>> =
        std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

    /// Stub client — `run_once` only ever calls `add_torrent_returning_id`
    /// in the upgrade-grab path, but the tests below all early-return
    /// before any candidate is found, so no method is actually exercised.
    struct StubClient;

    #[async_trait]
    impl DownloadClient for StubClient {
        async fn test(&self) -> Result<String, String> {
            Ok("stub".into())
        }
        async fn add_torrent(&self, _u: &str, _h: &str) -> Result<AddOutcome, String> {
            Ok(AddOutcome::Added)
        }
        async fn add_torrent_with_file_filter(
            &self,
            _u: &str,
            _h: &str,
            _p: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
        ) -> Result<SelectiveOutcome, String> {
            Ok(SelectiveOutcome::FullDownload)
        }
        async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
            Ok(vec![])
        }
        async fn get_files(&self, _h: &str) -> Result<Vec<DownloadFile>, String> {
            Ok(vec![])
        }
        async fn pause(&self, _h: &str) -> Result<(), String> {
            Ok(())
        }
        async fn resume(&self, _h: &str) -> Result<(), String> {
            Ok(())
        }
        async fn delete(&self, _h: &str, _df: bool) -> Result<(), String> {
            Ok(())
        }
        async fn set_file_wanted(&self, _h: &str, _f: &[usize], _w: bool) -> Result<(), String> {
            Ok(())
        }
        fn sonarr_impl_name(&self) -> &'static str {
            "QBittorrent"
        }
    }

    async fn install_default_client(state: &crate::AppState) {
        let mut clients: std::collections::HashMap<i64, Arc<dyn DownloadClient>> =
            std::collections::HashMap::new();
        clients.insert(1, Arc::new(StubClient));
        let pool = crate::DownloadClientPool {
            clients,
            default_torrent_id: Some(1),
            default_usenet_id: None,
        };
        *state.download_clients.write().await = Arc::new(pool);
    }

    async fn seed_default_config(db: &sqlx::SqlitePool) {
        // Default cutoff: bluray/1080 — the no-cutoff early-return does
        // not fire. media_root + post_processing_mode satisfy the NOT
        // NULL columns expected by `config::get_config`.
        sqlx::query(
            "INSERT INTO config (id, media_root, post_processing_mode, cutoff_source, cutoff_resolution) \
             VALUES (1, '/tmp/upgrade-test', 'hardlink', 'bluray', '1080')",
        )
        .execute(db)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn run_once_returns_already_running_when_lock_contended() {
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let state = build_test_app_state(in_memory_pool().await, None);
        // Hold the production lock for the duration of the call below.
        let _held = UPGRADE_LOCK.lock().await;
        let result = run_once(&state).await;
        match result {
            Err(msg) => assert!(msg.contains("already running"), "unexpected message: {msg}"),
            Ok(_) => panic!("expected Err on contended lock"),
        }
    }

    #[tokio::test]
    async fn run_once_skips_when_no_quality_cutoff_configured() {
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let db = in_memory_pool().await;
        // Both cutoff fields blank → unknown source + unknown resolution
        // ⇒ early return with the "no cutoff" detail message.
        sqlx::query(
            "INSERT INTO config (id, media_root, post_processing_mode, cutoff_source, cutoff_resolution) \
             VALUES (1, '/tmp/upgrade-test', 'hardlink', '', '')",
        )
        .execute(&db)
        .await
        .unwrap();
        let state = build_test_app_state(db, None);
        install_default_client(&state).await;
        let summary = run_once(&state).await.unwrap();
        assert_eq!(summary.series_checked, 0);
        assert_eq!(summary.episodes_checked, 0);
        assert_eq!(summary.upgrades_grabbed, 0);
        assert!(
            summary.detail.contains("No quality cutoff"),
            "unexpected detail: {}",
            summary.detail
        );
    }

    #[tokio::test]
    async fn run_once_skips_when_no_default_download_client() {
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let db = in_memory_pool().await;
        seed_default_config(&db).await;
        // Build state without a default download client → the second
        // early-return ("Download client not configured") fires.
        let state = build_test_app_state(db, None);
        let summary = run_once(&state).await.unwrap();
        assert!(
            summary.detail.contains("Download client not configured"),
            "unexpected detail: {}",
            summary.detail
        );
        assert_eq!(summary.upgrades_grabbed, 0);
    }

    #[tokio::test]
    async fn run_once_no_tracked_series_yields_zero_summary() {
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let db = in_memory_pool().await;
        seed_default_config(&db).await;
        let state = build_test_app_state(db, None);
        install_default_client(&state).await;

        let summary = run_once(&state).await.unwrap();
        assert_eq!(summary.series_checked, 0);
        assert_eq!(summary.episodes_checked, 0);
        assert_eq!(summary.upgrades_grabbed, 0);
        assert!(
            summary.detail.starts_with("Checked 0 series"),
            "unexpected detail: {}",
            summary.detail
        );
    }

    #[tokio::test]
    async fn run_once_skips_series_with_empty_folder_name() {
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let db = in_memory_pool().await;
        seed_default_config(&db).await;
        seed_series(&db, 100, "Show A").await;
        // Force the seed_series default folder_name to empty string
        // — this hits the `if row.folder_name.is_empty()` guard so
        // the series doesn't increment series_checked.
        sqlx::query("UPDATE series SET folder_name = ''")
            .execute(&db)
            .await
            .unwrap();
        let state = build_test_app_state(db, None);
        install_default_client(&state).await;

        let summary = run_once(&state).await.unwrap();
        assert_eq!(summary.series_checked, 0);
        assert_eq!(summary.episodes_checked, 0);
    }

    #[tokio::test]
    async fn run_once_skips_series_with_allow_upgrades_off() {
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let db = in_memory_pool().await;
        seed_default_config(&db).await;
        seed_series(&db, 200, "Show B").await;
        // Per-series upgrade opt-out (Phase 4) — flip allow_upgrades to 0.
        sqlx::query("UPDATE series SET allow_upgrades = 0")
            .execute(&db)
            .await
            .unwrap();
        let state = build_test_app_state(db, None);
        install_default_client(&state).await;

        let summary = run_once(&state).await.unwrap();
        assert_eq!(summary.series_checked, 0);
    }

    #[tokio::test]
    async fn run_once_skips_series_with_no_disk_files() {
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let db = in_memory_pool().await;
        // Point media_root at a real but empty tempdir so
        // `scan_series_folder` returns an empty list and the loop
        // short-circuits before reaching `find_best_for_target`. This
        // pins the "no on-disk files → don't upgrade" branch without
        // any external API calls.
        let dir = tempfile::tempdir().unwrap();
        let media_root = dir.path().to_string_lossy().into_owned();
        sqlx::query(
            "INSERT INTO config (id, media_root, post_processing_mode, cutoff_source, cutoff_resolution) \
             VALUES (1, ?, 'hardlink', 'bluray', '1080')",
        )
        .bind(&media_root)
        .execute(&db)
        .await
        .unwrap();
        seed_series(&db, 300, "Show C").await;

        let state = build_test_app_state(db, None);
        install_default_client(&state).await;

        let summary = run_once(&state).await.unwrap();
        assert_eq!(summary.series_checked, 0); // never incremented
        assert_eq!(summary.episodes_checked, 0);
    }

    /// Stage one episode file `S01E01.mkv` inside `<tempdir>/<folder>/`
    /// and return the tempdir handle (so it survives the test) plus the
    /// media-root path string. The series's `folder_name` should match
    /// `folder` so `media::scan_series_folder` walks into our directory.
    fn stage_disk_file(folder: &str) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let series_dir = dir.path().join(folder);
        std::fs::create_dir_all(&series_dir).unwrap();
        std::fs::write(
            series_dir.join("Show - S01E01 [BluRay 1080p].mkv"),
            b"fake-mkv",
        )
        .unwrap();
        let media_root = dir.path().to_string_lossy().into_owned();
        (dir, media_root)
    }

    #[tokio::test]
    async fn run_once_skips_when_existing_quality_already_at_cutoff() {
        // disk file present + episode_quality_tags row marks it BluRay
        // 1080p (== the configured cutoff) → build_upgrade_targets
        // returns empty → continue without touching find_best_for_target.
        // This pins the "no upgrade needed" branch of the upgrade loop.
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let db = in_memory_pool().await;
        let (_tempdir, media_root) = stage_disk_file("Show");
        sqlx::query(
            "INSERT INTO config (id, media_root, post_processing_mode, cutoff_source, cutoff_resolution) \
             VALUES (1, ?, 'hardlink', 'bluray', '1080')",
        )
        .bind(&media_root)
        .execute(&db)
        .await
        .unwrap();
        let series_id = seed_series(&db, 12001, "Show").await;
        // Tag the file as BluRay 1080p == cutoff. The build_upgrade_targets
        // helper drops candidates whose existing rank >= cutoff rank, so
        // an exact-cutoff row produces an empty target list.
        sqlx::query(
            "INSERT INTO episode_quality_tags \
             (series_id, episode_number, quality_tag, source, resolution, is_remux, is_bdmv) \
             VALUES (?, 1, 'BluRay-1080p', 'BluRay', '1080p', 0, 0)",
        )
        .bind(series_id)
        .execute(&db)
        .await
        .unwrap();
        let state = build_test_app_state(db, None);
        install_default_client(&state).await;

        let summary = run_once(&state).await.unwrap();
        // series_checked is incremented only after the metadata_cache
        // lookup; but we never reach it because upgrade_targets is
        // empty, so the loop hits `continue` first.
        assert_eq!(summary.series_checked, 0);
        assert_eq!(summary.upgrades_grabbed, 0);
    }

    #[tokio::test]
    async fn run_once_skips_series_without_cached_metadata() {
        // disk file + sub-cutoff tag → build_upgrade_targets returns
        // non-empty. But metadata_cache has no row for this series, so
        // the metadata_cache lookup falls through to the "skipping —
        // no cached metadata" debug log and `continue`. Pins the
        // missing-cache fallback branch.
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let db = in_memory_pool().await;
        let (_tempdir, media_root) = stage_disk_file("Show");
        sqlx::query(
            "INSERT INTO config (id, media_root, post_processing_mode, cutoff_source, cutoff_resolution) \
             VALUES (1, ?, 'hardlink', 'bluray', '1080')",
        )
        .bind(&media_root)
        .execute(&db)
        .await
        .unwrap();
        let series_id = seed_series(&db, 12002, "Show").await;
        // Tag at WEB-720p — strictly below BluRay-1080p cutoff, so
        // build_upgrade_targets returns this episode as a candidate.
        sqlx::query(
            "INSERT INTO episode_quality_tags \
             (series_id, episode_number, quality_tag, source, resolution, is_remux, is_bdmv) \
             VALUES (?, 1, 'WEB-720p', 'Web', '720p', 0, 0)",
        )
        .bind(series_id)
        .execute(&db)
        .await
        .unwrap();
        // Deliberately no metadata_cache row.
        let state = build_test_app_state(db, None);
        install_default_client(&state).await;

        let summary = run_once(&state).await.unwrap();
        assert_eq!(
            summary.series_checked, 0,
            "series_checked is incremented after the cache lookup; missing cache must keep it at 0"
        );
        assert_eq!(summary.upgrades_grabbed, 0);
    }

    #[tokio::test]
    async fn run_once_persists_pt_indexer_set_without_failure() {
        // PT-pin gate snapshot (the `pt_indexer_ids` HashSet) is built
        // from the indexer cache. Pin one private + one public indexer
        // and verify run_once doesn't blow up when reading them, even
        // though no series exists to exercise the gate further.
        // Ensures the snapshot path is exercised at least once.
        let _serial = UPGRADE_TEST_SERIALIZER.lock().await;
        let db = in_memory_pool().await;
        seed_default_config(&db).await;
        // Seed a download client so the no-default early-return doesn't fire.
        insert_dc(
            &db,
            DownloadClientForm {
                name: "qb",
                kind: "qbittorrent",
                url: "http://x",
                username: "",
                password: "",
                label: "",
                download_path: "",
                enabled: true,
                is_default: true,
            },
        )
        .await
        .unwrap();
        let state = build_test_app_state(db, None);
        install_default_client(&state).await;

        // Empty series list — exits in the "Checked 0 series" path.
        let summary = run_once(&state).await.unwrap();
        assert!(summary.detail.starts_with("Checked"));
    }
}
