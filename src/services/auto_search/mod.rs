use std::collections::HashSet;

use futures_util::stream::{self, StreamExt};

use sqlx::SqlitePool;

use crate::models::config::Config;
use crate::models::log::LogCategory;
use crate::services::custom_formats::CompiledCustomFormat;
use crate::services::logger;
use crate::services::source::{self, ClassificationResult, Resolution, Source};
use crate::services::{
    anilist::AnimeDetail,
    media,
    nyaa::{self, SearchOptions, SearchResult},
    quality,
    release_numbering::{CandidateHolds, SourceIdentityChecks},
};

// ── Pre-compiled regexes for parse_release_numbers ─────────────────────────

mod aliases;
mod batch_lookups;
mod episode_pack_fallback;
pub(crate) mod evidence;
mod numeric_title;
pub(crate) mod pack_decisions;
mod pack_detection;
mod pack_discovery;
pub(crate) use pack_decisions::Reason as PackReason;
mod provenance;
mod published_packs;
mod related_identity;
mod release_parse;
mod scoring;
mod seadex_lookup;
mod search_target;
pub(crate) mod verified_source;

pub(crate) const PACK_NUMBERING_HOLD: &str = "Ryokan could not verify the pack numbering against the provider's episode ranges. No verified alternative was found.";

/// The resolver can wrap the provider error with the affected root.
pub(crate) fn unsupported_pack_range(reason: &str) -> bool {
    reason.starts_with("Episode mapping: ")
        && reason.ends_with(crate::services::anibridge::UNSUPPORTED_RANGES)
}

/// Bound the number of client collisions we follow for one target.
pub(crate) const MAX_OCCUPIED_SOURCES: usize = 5;

pub(crate) use aliases::{SiblingRejectPrecompute, collect_synonym_aliases, sibling_match_rejects};
pub use aliases::{
    classify_match, collect_aliases, collect_extended_aliases, collect_related_identity_aliases,
    collect_sibling_aliases, dedupe_strings, distinctive_overlap_ratio, is_generic_title_token,
    matches_target, names_more_than_the_series, normalize_title, sequel_variant_aliases,
    token_overlap_ratio, token_set, with_alternate_titles,
};
pub(crate) use batch_lookups::{BatchLookups, PrivateRetry, ProviderResponses};
pub(crate) use episode_pack_fallback::{
    AdditionalPackEpisodes, find_episode_batch_choices, find_finished_backfill_packs,
    find_single_episode_batch_fallback, finished_backfill_selection,
};
pub(crate) use numeric_title::TitleNumberEvidence;
pub use pack_detection::{
    TRANSITIVE_WALK_MAX_FETCHES, detect_sibling_entries_in_pack,
    expand_parent_with_transitive_relations, is_transitive_walk_source,
};
pub use provenance::{AliasMatch, MatchKind, MatchPhase, MatchProvenance, history_summary};
pub(crate) use published_packs::{entry_pack_proof, main_video_file};
pub use release_parse::{
    has_selective_discriminator, infer_season_from_detail, parse_release_numbers,
    parse_release_season, pick_wanted_file_indices,
};
pub(crate) use release_parse::{is_media_filename, part_cour_numbers};
use release_parse::{
    normalize_subtitle, season_mismatch, trailing_subtitle_of, within_episode_slack,
};
use scoring::{
    apply_cf_seadex_overlay, apply_cf_seadex_overlay_with_breakdown, rescore_for_auto_search,
    rescore_for_auto_search_with_breakdown,
};
use seadex_lookup::{fetch_seadex_payload, is_seadex_match};
pub use seadex_lookup::{prewarm_seadex_negative, seadex_warm_cache_from_db};
pub(crate) use seadex_lookup::{seadex_gates, seadex_hashes_for_rss};
pub use search_target::{
    SearchTarget, build_missing_targets, build_monitored_targets,
    build_requirements_upgrade_targets, build_upgrade_targets,
};

#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct AutoSearchHit {
    pub target_label: String,
    pub release_title: String,
    pub release_group: String,
    pub quality_tier: String,
    pub url: String,
    pub score: i32,
}

#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct AutoSearchReport {
    pub grabbed: Vec<AutoSearchHit>,
    pub skipped: Vec<String>,
    pub quality_profile: String,
    /// Set when the per-target loop was stopped by an external
    /// signal (currently: series removed from library — see issue
    /// #102). The wrapper `emit_auto_search_terminal` short-circuits
    /// on this so the cascade-stop path's "cancelled" toast doesn't
    /// get overwritten by a generic terminal event.
    #[serde(default)]
    pub cancelled: bool,
    /// Issue #219 — advisory lines the terminal toast shows above the
    /// per-target reasons (currently: adult title with no indexer
    /// configured). Carried on the report rather than emitted mid-search
    /// because the sticky progress toast shows one event at a time.
    #[serde(default)]
    pub notes: Vec<String>,
}

/// Return all scored candidates for an episode target without grabbing anything.
/// Used by the interactive search feature. More permissive than auto-search:
/// allows batch results and uses relaxed title matching so users see a broader
/// set of candidates to choose from.
pub async fn find_all_for_target(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    target: &SearchTarget,
    _allow_batch: bool,
    cfs: &[CompiledCustomFormat],
    indexers: &crate::IndexerCache,
) -> Vec<SearchResult> {
    find_all_for_target_with_probes(db, detail, config, target, cfs, indexers, &[]).await
}

/// `find_all_for_target` plus one collapsed `"<alias> NN"` query per
/// probe episode (the first two canonical aliases), run after the
/// primary pass through the same gate. The episode-set search needs
/// them: the series-level queries only see the first page of a title's
/// uploads, which for anything but a currently airing series is packs
/// and later seasons, so a request for episodes 3-11 of a 2023 show
/// found nothing without them.
async fn find_all_for_target_with_probes(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    target: &SearchTarget,
    cfs: &[CompiledCustomFormat],
    indexers: &crate::IndexerCache,
    probe_episodes: &[i32],
) -> Vec<SearchResult> {
    // Snapshot the indexer cache once. Same shape as the auto-search
    // entry points: we clone the inner Arc<Vec<...>> under the read
    // lock and release it before any HTTP work begins so a slow indexer
    // can't pin the lock against a concurrent Settings → Indexers save.
    let effective =
        match crate::services::language_preferences::for_provider(db, config, detail.id).await {
            Ok(value) => value,
            Err(reason) => {
                logger::warn(
                    db,
                    LogCategory::AutoSearch,
                    "Search held: language settings unavailable",
                    &reason,
                )
                .await;
                return Vec::new();
            }
        };
    let config = &effective;
    let indexers_snapshot = indexers.read().await.clone();
    let indexer_slice: &[std::sync::Arc<dyn crate::services::indexers::Indexer>] =
        indexers_snapshot.as_slice();
    let (aliases, canonical_aliases, variant_aliases) = collect_aliases_with_variants(detail);
    let series_ctx = resolve_search_overrides(db, detail, config).await;
    let (aliases, canonical_aliases, variant_aliases) = add_alternate_aliases(
        aliases,
        canonical_aliases,
        variant_aliases,
        &series_ctx.alternate_titles,
    );
    let queries = append_custom_tokens(
        build_queries_mixed(
            &canonical_aliases,
            &variant_aliases,
            target,
            !series_ctx.restrict_user.is_empty(),
        ),
        &series_ctx.custom_tokens,
    );
    let preferred_groups = quality::parse_group_list(&config.preferred_groups);
    let preferred_res = preferred_resolution_search_value(config);
    let is_finished = detail.is_finished();
    let finished_mode = quality::FinishedSeriesMode::from_str(&config.finished_series_quality);
    let preferred_source_enum = Source::from_str(&config.preferred_source);
    let preferred_resolution_enum = Resolution::from_str(&config.preferred_resolution);
    // Scoring only looks at Source rank, so drop the BluRay sub-tier.
    let (cutoff_source_enum, _, _) = source::parse_cutoff_source(&config.cutoff_source);
    let cutoff_resolution_enum = Resolution::from_str(&config.cutoff_resolution);

    // Single SeaDex lookup per entry-point call, reused across every
    // candidate in the loop below. `seadex_gates` decides whether a
    // lookup is needed and whether the hardcoded boost is active —
    // it's suppressed automatically when the user has a
    // `SeaDexBestSpecification` CF to avoid double counting.
    let (seadex_needs_lookup, seadex_boost_enabled) = seadex_gates(config, cfs);
    let seadex_payload = fetch_seadex_payload(
        db,
        seadex_needs_lookup,
        detail.id,
        display_title(detail),
        &preferred_groups,
        &preferred_res,
        true,
    )
    .await;
    let seadex_hashes = seadex_payload.hashes;

    let expected_season = infer_season_from_detail(detail);
    let sibling_aliases = collect_related_identity_aliases(detail, &aliases);
    let sibling_precompute = SiblingRejectPrecompute::build(&aliases, &sibling_aliases);
    let categories = nyaa_search_categories(config, &detail.format);
    let mut seen = HashSet::new();
    let mut candidates: Vec<SearchResult> = Vec::new();

    // Seed the candidate pool with SeaDex-curated releases so they're
    // guaranteed to show up in the interactive search UI even when
    // Nyaa's text search would miss them entirely (smol-style
    // megapacks titled by season rather than entry).
    for mut result in seadex_payload.candidates {
        let dedupe_key = if !result.info_hash.is_empty() {
            result.info_hash.clone()
        } else {
            result.title.to_lowercase()
        };
        if seen.insert(dedupe_key) {
            result.match_provenance = Some(MatchProvenance::seadex(MatchPhase::SeadexSeed));
            candidates.push(result);
        }
    }

    let indexer_categories =
        crate::services::indexers::search_categories(&detail.format, detail.is_adult);
    let ctx = InteractiveQueryCtx {
        phase: MatchPhase::Primary,
        aliases: &aliases,
        canonical_owner_aliases: &canonical_aliases,
        indexer_categories: &indexer_categories,
        sibling_precompute: &sibling_precompute,
        preferred_groups: &preferred_groups,
        preferred_resolution: &preferred_res,
        target,
        expected_season,
        seadex_hashes: &seadex_hashes,
        restrict_user: &series_ctx.restrict_user,
        prefer_revisions: series_ctx.prefer_revisions,
        absolute_offset: series_ctx.absolute_offset,
        categories: &categories,
        indexers: indexer_slice,
    };

    // Interactive search: allow batch results so user can see & pick them,
    // but filter by season and episode to avoid showing wrong-season results.
    run_queries_interactive(&queries, ctx, &mut seen, &mut candidates).await;

    if !probe_episodes.is_empty() {
        let probe_aliases: Vec<String> = canonical_aliases.iter().take(2).cloned().collect();
        let mut probe_queries = Vec::new();
        for ep in probe_episodes {
            probe_queries.extend(build_queries_from_aliases(
                &probe_aliases,
                &SearchTarget::Episode(*ep),
                true,
            ));
        }
        let probe_queries =
            append_custom_tokens(dedupe_strings(probe_queries), &series_ctx.custom_tokens);
        run_queries_interactive(&probe_queries, ctx, &mut seen, &mut candidates).await;
    }

    // Try extended aliases if primary queries found nothing. Extended
    // aliases expand the own-side of the sibling-rejection comparison,
    // so rebuild the precompute with the full alias list — otherwise
    // an extended alias that legitimately overlaps with a sibling (e.g.
    // a synonym that happens to share tokens) would look like a sibling
    // win and get rejected.
    if candidates.is_empty() {
        let extended = collect_extended_aliases(detail);
        if !extended.is_empty() {
            let ext_queries = append_custom_tokens(
                build_queries_from_aliases(&extended, target, !series_ctx.restrict_user.is_empty()),
                &series_ctx.custom_tokens,
            );
            let all_aliases = [aliases.clone(), extended].concat();
            let ext_precompute = SiblingRejectPrecompute::build(&all_aliases, &sibling_aliases);
            let ext_ctx = InteractiveQueryCtx {
                phase: MatchPhase::Extended,
                aliases: &all_aliases,
                sibling_precompute: &ext_precompute,
                ..ctx
            };
            run_queries_interactive(&ext_queries, ext_ctx, &mut seen, &mut candidates).await;
        }
    }

    // #23 follow-up — When a Nyaa uploader restriction is active, every
    // Nyaa request is already scoped to `/user/<name>`, so a
    // preferred-group-prefixed query like "Erai-raws <title>" against the
    // SubsPlease user page can only return uploads SubsPlease happened to
    // name with "Erai-raws" in them — effectively never. Skip the whole
    // pass to avoid paying N × round-trip cost for zero coverage.
    if !preferred_groups.is_empty() && series_ctx.restrict_user.is_empty() {
        let group_queries = append_custom_tokens(
            build_group_queries(
                detail,
                target,
                &preferred_groups,
                &series_ctx.alternate_titles,
            ),
            &series_ctx.custom_tokens,
        );
        run_queries_interactive(
            &group_queries,
            InteractiveQueryCtx {
                phase: MatchPhase::PreferredGroup,
                ..ctx
            },
            &mut seen,
            &mut candidates,
        )
        .await;
    }

    // #30: franchise-root aliases + absolute episode number.
    // SubsPlease-style releases ("[SubsPlease] Jujutsu Kaisen - 56" for
    // JJK S3 E9) use the base franchise title and an absolute episode
    // number. Phase 1 drops them at the alias-match step because the
    // cour-specific aliases ("JJK: Shimetsu Kaiyuu - Zenpen",
    // "JUJUTSU KAISEN Season 3: The Culling Game Part 1") share only
    // 2 tokens with the release, below the 0.5 overlap threshold.
    //
    // This pass runs with a different ctx that treats franchise aliases
    // as the own-side and the computed absolute episode as the target.
    // Keep known related identity evidence: a shared franchise prefix
    // alone cannot reject a release, but a specific sibling name can.
    let franchise_precompute;
    let absolute_target;
    if series_ctx.absolute_offset > 0
        && !series_ctx.franchise_aliases.is_empty()
        && let SearchTarget::Episode(ep) = target
    {
        absolute_target = SearchTarget::Episode(ep.saturating_add(series_ctx.absolute_offset));
        franchise_precompute = SiblingRejectPrecompute::for_absolute_fallback(
            &series_ctx.franchise_aliases,
            &aliases,
            &sibling_aliases,
        );
        let franchise_queries = append_custom_tokens(
            build_queries_from_aliases(
                &series_ctx.franchise_aliases,
                &absolute_target,
                !series_ctx.restrict_user.is_empty(),
            ),
            &series_ctx.custom_tokens,
        );
        let franchise_ctx = InteractiveQueryCtx {
            phase: MatchPhase::Franchise,
            aliases: &series_ctx.franchise_aliases,
            canonical_owner_aliases: &series_ctx.franchise_aliases,
            sibling_precompute: &franchise_precompute,
            target: &absolute_target,
            // `target` already carries the absolute number, so no
            // secondary offset on top of that.
            absolute_offset: 0,
            ..ctx
        };
        run_queries_interactive(
            &franchise_queries,
            franchise_ctx,
            &mut seen,
            &mut candidates,
        )
        .await;
    }

    // Interactive search is user-driven — we want to *show* the
    // CF-filtered candidates even when they'd be dropped by an
    // auto-search path, so the minimum_score floor is suppressed here
    // (passed as `i32::MIN`). The CF score still contributes to ranking
    // so the user sees the same ordering the auto-picker would have used.
    let mut scored: Vec<SearchResult> = Vec::with_capacity(candidates.len());
    for mut c in candidates.drain(..) {
        let classification = source::classify_release(
            db,
            &c.title,
            Some(&c.resolution),
            Some(source::NyaaContext {
                info_hash: &c.info_hash,
                view_url: &c.link,
                is_batch: c.is_batch,
            }),
            Some(source::SeriesContext {
                status: &detail.status,
                season_year: detail.season_year,
                end_year: detail.end_year,
            }),
        )
        .await;
        // Interactive search uses the breakdown variants so each
        // candidate's `score_breakdown` stays in sync with its final
        // displayed score — the UI expander wants the full trail of
        // alias match / season penalty / CF contributions visible.
        let (base, mut auto_parts) = rescore_for_auto_search_with_breakdown(
            &c,
            &classification,
            config,
            &aliases,
            target,
            expected_season,
            is_finished,
            finished_mode,
            preferred_source_enum,
            preferred_resolution_enum,
            cutoff_source_enum,
            cutoff_resolution_enum,
            series_ctx.absolute_offset,
            false, // batch_search_mode — episode target, single-unit penalty applies
        );
        // No CF floor on the interactive path — see comment above.
        if let Some((final_score, cf_parts)) = apply_cf_seadex_overlay_with_breakdown(
            base,
            &c,
            &classification,
            cfs,
            &seadex_hashes,
            seadex_boost_enabled,
            i32::MIN,
        ) {
            c.score = final_score;
            c.score_breakdown.append(&mut auto_parts);
            c.score_breakdown.extend(cf_parts);
            crate::services::language_preferences::apply_audio_hint(config, &mut c);
            scored.push(c);
        }
    }

    scored.sort_by(|a, b| b.score.cmp(&a.score).then(b.seeders.cmp(&a.seeders)));
    scored
}

#[allow(clippy::too_many_arguments)]
pub async fn find_best_for_target(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    target: &SearchTarget,
    allow_batch: bool,
    batch_episode_match: bool,
    cfs: &[CompiledCustomFormat],
    indexers_cache: &crate::IndexerCache,
) -> Option<SearchResult> {
    find_best_for_target_with_diag(
        db,
        detail,
        config,
        target,
        allow_batch,
        batch_episode_match,
        cfs,
        indexers_cache,
    )
    .await
    .0
}

/// `find_best_for_target` plus candidate titles held for an unverified
/// release identity. A sample can help explain the result to the user.
#[allow(clippy::too_many_arguments)]
pub async fn find_best_for_target_with_diag(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    target: &SearchTarget,
    allow_batch: bool,
    batch_episode_match: bool,
    cfs: &[CompiledCustomFormat],
    indexers_cache: &crate::IndexerCache,
) -> (Option<SearchResult>, Vec<String>) {
    find_best_for_target_with_filter(
        db,
        detail,
        config,
        target,
        allow_batch,
        batch_episode_match,
        cfs,
        indexers_cache,
        None,
    )
    .await
}

pub type CandidateFilter<'a> = &'a (dyn Fn(&SearchResult, &ClassificationResult) -> bool + Sync);

/// Apply capability/provenance eligibility to the complete candidate pool
/// before choosing a winner, so an ineligible top score cannot hide a valid
/// second result. Interactive/manual search remains unchanged.
#[allow(clippy::too_many_arguments)]
pub async fn find_best_for_target_with_filter(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    target: &SearchTarget,
    allow_batch: bool,
    batch_episode_match: bool,
    cfs: &[CompiledCustomFormat],
    indexers_cache: &crate::IndexerCache,
    eligible: Option<CandidateFilter<'_>>,
) -> (Option<SearchResult>, Vec<String>) {
    let (ranked, diagnostics) = ranked_for_target_with_filter(
        db,
        detail,
        config,
        target,
        allow_batch,
        batch_episode_match,
        cfs,
        indexers_cache,
        eligible,
        Discovery::default(),
    )
    .await;
    (ranked.into_iter().next(), diagnostics)
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Discovery<'a> {
    pub(crate) retry: bool,
    pub(crate) responses: Option<&'a ProviderResponses>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn ranked_for_target_with_filter(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    target: &SearchTarget,
    allow_batch: bool,
    batch_episode_match: bool,
    cfs: &[CompiledCustomFormat],
    indexers_cache: &crate::IndexerCache,
    eligible: Option<CandidateFilter<'_>>,
    discovery: Discovery<'_>,
) -> (Vec<SearchResult>, Vec<String>) {
    let (scored, fuzzy_only) = collect_scored_for_target_filtered(
        db,
        detail,
        config,
        target,
        allow_batch,
        batch_episode_match,
        cfs,
        indexers_cache,
        eligible,
        discovery,
    )
    .await;
    if !scored.is_empty() {
        return (scored, fuzzy_only);
    }
    // Ordinary automatic searches also discover unmarked entry packs. This
    // fallback is single-shot, opts in only with allow_batch, and retains
    // the caller's capability/upgrade filter after the candidate is a batch.
    if allow_batch
        && published_packs::supports(detail)
        && let SearchTarget::Episode(ep) = target
    {
        let (packs, rejected) = collect_scored_batches_for_target_filtered(
            db,
            detail,
            config,
            &SearchTarget::Single,
            cfs,
            indexers_cache,
            BatchSearchMode::Automatic,
            eligible,
            None,
            None,
            None,
        )
        .await;
        let mut diagnostics = fuzzy_only;
        diagnostics.extend(rejected);
        diagnostics = dedupe_strings(diagnostics);
        let packs = packs
            .into_iter()
            .filter(|c| {
                c.replay_episodes
                    .as_ref()
                    .is_some_and(|episodes| episodes.contains(ep))
                    || c.release_mapping
                        .as_ref()
                        .is_some_and(|mapping| mapping.contains_episode(*ep))
            })
            .collect();
        return (packs, diagnostics);
    }
    (Vec::new(), fuzzy_only)
}

/// One hit of the episode-set interactive search: the release plus the
/// wanted episodes its title names, in the series' own numbering.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct EpisodeSetHit {
    pub result: SearchResult,
    pub episodes: Vec<i32>,
}

/// How many wanted episodes the episode-set search probes with their
/// own `"<alias> NN"` query (two aliases each). Past this, only the
/// series-level sweep runs: a series missing hundreds of episodes is
/// a batch case, and Nyaa tarpits query bursts.
pub const EPISODE_SET_PROBE_CAP: usize = 12;

/// Interactive search for several episodes of one series in one sweep
/// (the Wanted page's "Episodes 3-11" entry): the series-level query
/// set plus one probe query per wanted episode (the first
/// `EPISODE_SET_PROBE_CAP`), then every release that is not a batch and
/// whose parsed numbers name a wanted episode. Batches are left out on
/// purpose; the batch flow is its own menu entry, so a user who wants
/// a season pack picks it explicitly. The per-episode search stays the
/// thorough option for one gap: it also runs the extended-alias,
/// preferred-group, and franchise passes for that episode.
pub async fn find_all_for_episodes(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    episodes: &[i32],
    cfs: &[CompiledCustomFormat],
    indexers: &crate::IndexerCache,
) -> Vec<EpisodeSetHit> {
    let results = search_episode_set(db, detail, config, episodes, cfs, indexers).await;
    select_episode_set(db, detail, config, results, episodes).await
}

/// The search half of `find_all_for_episodes`: the `Single` sweep plus
/// the per-episode probes, group-map enriched, before any selection.
/// The interactive handler caches this part.
pub async fn search_episode_set(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    episodes: &[i32],
    cfs: &[CompiledCustomFormat],
    indexers: &crate::IndexerCache,
) -> Vec<SearchResult> {
    let wanted: HashSet<i32> = episodes.iter().copied().filter(|e| *e > 0).collect();
    if wanted.is_empty() {
        return Vec::new();
    }
    let mut probes: Vec<i32> = wanted.iter().copied().collect();
    probes.sort_unstable();
    probes.truncate(EPISODE_SET_PROBE_CAP);
    let mut results = find_all_for_target_with_probes(
        db,
        detail,
        config,
        &SearchTarget::Single,
        cfs,
        indexers,
        &probes,
    )
    .await;
    nyaa::enrich_results_with_group_map(db, &mut results).await;
    results
}

/// The selection half of `find_all_for_episodes` over already fetched
/// results: the series' search overrides (for the absolute offset),
/// then `select_episode_set_hits`.
pub async fn select_episode_set(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    results: Vec<SearchResult>,
    episodes: &[i32],
) -> Vec<EpisodeSetHit> {
    let wanted: HashSet<i32> = episodes.iter().copied().filter(|e| *e > 0).collect();
    if wanted.is_empty() {
        return Vec::new();
    }
    let series_ctx = resolve_search_overrides(db, detail, config).await;
    select_episode_set_hits(results, &wanted, series_ctx.absolute_offset)
}

/// The episode-set filter on its own: drop batches and releases whose
/// title names no wanted episode (relative or absolute numbering, the
/// per-episode gate's rule), keep the wanted episodes each release
/// covers, and order by first episode then score so the list reads as
/// "for episode 3, these; for episode 4, these".
pub(crate) fn select_episode_set_hits(
    results: Vec<SearchResult>,
    wanted: &HashSet<i32>,
    absolute_offset: i32,
) -> Vec<EpisodeSetHit> {
    let mut hits: Vec<EpisodeSetHit> = results
        .into_iter()
        .filter(|r| !r.is_batch)
        .filter_map(|result| {
            // The strict file-name parser, the one the interactive grab
            // records with (`held_episodes`): `parse_release_numbers`'s
            // range regex tolerates whitespace and a version tail, so
            // `Chihayafuru 2 - 05v2` read as episodes 2-5 and the row's
            // Grab posted for an episode the file does not hold. A
            // special is no wanted episode.
            let span = crate::services::media::parse_episode_span(&result.title.to_lowercase())?;
            if span.special {
                return None;
            }
            let parsed: HashSet<i32> = span.episodes().collect();
            let mut episodes: Vec<i32> = wanted
                .iter()
                .copied()
                .filter(|ep| episode_match(&parsed, *ep, absolute_offset))
                .collect();
            if episodes.is_empty() {
                return None;
            }
            episodes.sort_unstable();
            Some(EpisodeSetHit { result, episodes })
        })
        .collect();
    hits.sort_by(|a, b| {
        a.episodes[0]
            .cmp(&b.episodes[0])
            .then_with(|| b.result.score.cmp(&a.result.score))
    });
    hits
}

/// Same multi-phase auto-search as `find_best_for_target`, but picks the
/// best *batch* release instead of the best overall. Two things had to
/// change relative to the pre-existing `best + filter(is_batch)` approach
/// that this function replaces:
///
/// 1. Filtering to `is_batch` happens *before* selection. The old code
///    picked the overall best scored candidate and then filtered, which
///    returned `None` whenever the top-scored result was a single-episode
///    weekly release — i.e. for almost every popular currently- or
///    recently-finished show.
/// 2. An extra batch-probe query phase runs alongside the standard query
///    sweep. Nyaa page 1 for a plain title query on a popular show is
///    dominated by weekly single-episode uploads; batches get pushed off
///    the first page entirely. The "X batch" / "X complete" / "X 01-"
///    probes funnel toward listings whose titles carry those tokens, so
///    batches surface even when the generic queries would miss them.
pub async fn find_best_batch_for_target(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    target: &SearchTarget,
    cfs: &[CompiledCustomFormat],
    indexers_cache: &crate::IndexerCache,
) -> Option<SearchResult> {
    find_best_batch_for_target_with_diag(db, detail, config, target, cfs, indexers_cache)
        .await
        .0
}

/// `find_best_batch_for_target` plus the titles the exact title gate
/// turned away, so the caller can say "looked close" instead of
/// "nothing found".
pub async fn find_best_batch_for_target_with_diag(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    target: &SearchTarget,
    cfs: &[CompiledCustomFormat],
    indexers_cache: &crate::IndexerCache,
) -> (Option<SearchResult>, Vec<String>) {
    let (scored, rejected) = collect_scored_batches_for_target_with_diag(
        db,
        detail,
        config,
        target,
        cfs,
        indexers_cache,
        true,
    )
    .await;
    (scored.into_iter().next(), rejected)
}

/// Collection + scoring variant focused on batch releases.
///
/// Runs the same Phase 1/1.5/2/3 query sweep as the standard auto-search
/// but augments it with `quality::batch_probe_queries` to surface batches
/// that generic queries would miss on Nyaa page 1. Non-batch candidates
/// are dropped before scoring, so the returned `Vec` only contains batch
/// releases sorted by score descending.
pub async fn collect_scored_batches_for_target(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    target: &SearchTarget,
    cfs: &[CompiledCustomFormat],
    indexers_cache: &crate::IndexerCache,
    require_verbatim: bool,
) -> Vec<SearchResult> {
    collect_scored_batches_for_target_with_diag(
        db,
        detail,
        config,
        target,
        cfs,
        indexers_cache,
        require_verbatim,
    )
    .await
    .0
}

/// `collect_scored_batches_for_target` plus the titles the exact title
/// gate turned away (empty when `require_verbatim` is false).
pub async fn collect_scored_batches_for_target_with_diag(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    target: &SearchTarget,
    cfs: &[CompiledCustomFormat],
    indexers_cache: &crate::IndexerCache,
    require_verbatim: bool,
) -> (Vec<SearchResult>, Vec<String>) {
    collect_scored_batches_for_target_filtered(
        db,
        detail,
        config,
        target,
        cfs,
        indexers_cache,
        if require_verbatim {
            BatchSearchMode::Automatic
        } else {
            BatchSearchMode::Interactive
        },
        None,
        None,
        None,
        None,
    )
    .await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BatchSearchMode {
    Automatic,
    Interactive,
    EpisodeFallback,
    UpgradeFallback,
    FinishedBackfill,
}

fn is_single_episode_pack(candidate: &SearchResult) -> bool {
    candidate
        .release_mapping
        .as_ref()
        .is_some_and(crate::services::release_numbering::ReleaseMapping::is_single_episode_pack)
}

#[allow(clippy::too_many_arguments)]
async fn collect_scored_batches_for_target_filtered(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    target: &SearchTarget,
    cfs: &[CompiledCustomFormat],
    indexers_cache: &crate::IndexerCache,
    mode: BatchSearchMode,
    eligible: Option<CandidateFilter<'_>>,
    lookups: Option<&BatchLookups>,
    mirrors: Option<&mut Vec<SearchResult>>,
    range_checks: Option<&mut Vec<SearchResult>>,
) -> (Vec<SearchResult>, Vec<String>) {
    let verify_packs = matches!(
        mode,
        BatchSearchMode::UpgradeFallback | BatchSearchMode::FinishedBackfill
    );
    let require_verbatim = mode != BatchSearchMode::Interactive;
    let allow_single_episode_pack = mode != BatchSearchMode::Automatic;
    let availability =
        crate::services::release_availability::Policy::load(config, indexers_cache).await;
    let effective =
        match crate::services::language_preferences::for_provider(db, config, detail.id).await {
            Ok(value) => value,
            Err(reason) => {
                logger::warn(
                    db,
                    LogCategory::AutoSearch,
                    "Search held: language settings unavailable",
                    &reason,
                )
                .await;
                return (Vec::new(), Vec::new());
            }
        };
    let config = &effective;
    let (aliases, canonical_aliases, variant_aliases) = collect_aliases_with_variants(detail);
    let series_ctx = resolve_search_overrides(db, detail, config).await;
    let (aliases, canonical_aliases, variant_aliases) = add_alternate_aliases(
        aliases,
        canonical_aliases,
        variant_aliases,
        &series_ctx.alternate_titles,
    );
    let preferred_groups = quality::parse_group_list(&config.preferred_groups);
    let preferred_res = preferred_resolution_search_value(config);
    let is_finished = detail.is_finished();
    let finished_mode = quality::FinishedSeriesMode::from_str(&config.finished_series_quality);
    let preferred_source_enum = Source::from_str(&config.preferred_source);
    let preferred_resolution_enum = Resolution::from_str(&config.preferred_resolution);
    let (cutoff_source_enum, _, _) = source::parse_cutoff_source(&config.cutoff_source);
    let cutoff_resolution_enum = Resolution::from_str(&config.cutoff_resolution);

    let (seadex_needs_lookup, seadex_boost_enabled) = seadex_gates(config, cfs);
    let seadex_payload = fetch_seadex_payload(
        db,
        seadex_needs_lookup,
        detail.id,
        display_title(detail),
        &preferred_groups,
        &preferred_res,
        true,
    )
    .await;
    let seadex_hashes = seadex_payload.hashes;

    let expected_season = infer_season_from_detail(detail);
    let sibling_aliases = collect_related_identity_aliases(detail, &aliases);
    let sibling_precompute = SiblingRejectPrecompute::build(&aliases, &sibling_aliases);
    let mut seen = HashSet::new();
    let mut candidates: Vec<SearchResult> = Vec::new();

    let source_checks = require_verbatim.then(|| SourceIdentityChecks::from_detail(detail));

    // Seed with SeaDex-curated candidates fetched directly from their
    // view URLs. See `find_all_for_target` for the rationale — the
    // text-query sweep can't find batches whose titles don't carry
    // the target's alias tokens.
    let mut holds = CandidateHolds::default();
    for mut result in seadex_payload.candidates {
        if lookups
            .and_then(|l| l.retry.as_ref())
            .is_some_and(|r| r.excluded.contains(&result.info_hash.to_ascii_lowercase()))
        {
            if let Some(scope) = lookups {
                scope.note(&result, PackReason::Previous);
            }
            continue;
        }
        if require_verbatim && !availability.allows_result(&result) {
            if let Some(scope) = lookups {
                scope.note(&result, PackReason::Availability);
            }
            continue;
        }
        if let Some(checks) = source_checks
            && let Err(reason) = checks.check_result(&result)
        {
            holds.record("Automatic grab held", reason, &result.title);
            if let Some(scope) = lookups {
                scope.note(&result, PackReason::Identity);
            }
            continue;
        }
        if require_verbatim
            && config.media_requirements_enabled
            && !passes_presearch_requirements(
                &result,
                Some(Resolution::from_str(&config.minimum_resolution)),
                None,
            )
        {
            if let Some(scope) = lookups {
                scope.note(&result, PackReason::Minimum);
            }
            continue;
        }
        let dedupe_key = if !result.info_hash.is_empty() {
            result.info_hash.clone()
        } else {
            result.title.to_lowercase()
        };
        if seen.insert(dedupe_key) {
            result.match_provenance = Some(MatchProvenance::seadex(MatchPhase::SeadexSeed));
            candidates.push(result);
        }
    }

    let categories = nyaa_search_categories(config, &detail.format);
    let indexers_arc = indexers_cache.read().await.clone();
    // A receive-only retry can only dispatch a direct publication.
    let indexers: &[std::sync::Arc<dyn crate::services::indexers::Indexer>] =
        if lookups.is_some_and(|l| l.retry.is_some()) {
            &[]
        } else {
            &indexers_arc[..]
        };

    let fuzzy_rejected = std::sync::Mutex::new(Vec::new());
    let indexer_categories =
        crate::services::indexers::search_categories(&detail.format, detail.is_adult);
    let automatic_sources = crate::services::source_numbering::loader::Resolver::default();
    let direct_pack_aliases = collect_aliases(detail);
    let window = lookups.and_then(|scope| scope.discovery.as_deref());
    let holds = std::sync::Mutex::new(holds);
    let ctx = AutoQueryCtx {
        holds: &holds,
        responses: lookups.map(|l| l.responses.as_ref()),
        excluded_packs: lookups.and_then(|l| l.retry.as_ref()).map(|r| &r.excluded),
        receive_only_backfill: lookups.is_some_and(|l| l.receive_only_backfill),
        direct_pack_aliases: verify_packs.then_some(direct_pack_aliases.as_slice()),
        provider_numbering: None,
        allow_single_episode_pack,
        pack_checks: lookups,
        window,
        automatic_sources: window.map_or(&automatic_sources, |w| &w.early),
        source_checks,
        season_titles: None,
        numbering_target: target,
        availability: require_verbatim.then_some(&availability),
        db,
        anilist_id: detail.id,
        phase: MatchPhase::Primary,
        require_verbatim,
        minimum_resolution: config
            .media_requirements_enabled
            .then(|| Resolution::from_str(&config.minimum_resolution)),
        fuzzy_rejected: &fuzzy_rejected,
        eligible: if verify_packs { None } else { eligible },
        aliases: &aliases,
        canonical_owner_aliases: &canonical_aliases,
        indexer_categories: &indexer_categories,
        sibling_precompute: &sibling_precompute,
        preferred_groups: &preferred_groups,
        preferred_resolution: &preferred_res,
        target,
        allow_batch: true,
        expected_season,
        categories: &categories,
        batch_episode_match: false,
        seadex_hashes: &seadex_hashes,
        restrict_user: &series_ctx.restrict_user,
        prefer_revisions: series_ctx.prefer_revisions,
        reject_specials: require_verbatim && media::is_tv_format(&detail.format),
        absolute_offset: series_ctx.absolute_offset,
        indexers,
    };

    // Standard query sweep — picks up any batches that happen to surface
    // on Nyaa page 1 alongside the singles.
    let queries = append_custom_tokens(
        build_queries_mixed(
            &canonical_aliases,
            &variant_aliases,
            target,
            !series_ctx.restrict_user.is_empty(),
        ),
        &series_ctx.custom_tokens,
    );
    run_queries(&queries, ctx, &mut seen, &mut candidates).await;

    // Batch-targeted probes — the important addition for this function.
    // Explicit "batch" / "complete" keywords push the Nyaa search toward
    // listings that wouldn't appear on page 1 for a plain title query.
    let probe_aliases =
        dedupe_strings([canonical_aliases.clone(), variant_aliases.clone()].concat());
    let batch_queries = append_custom_tokens(
        quality::batch_probe_queries(&probe_aliases),
        &series_ctx.custom_tokens,
    );
    evidence::observe(|e| e.pack_search = true);
    run_queries(
        &batch_queries,
        AutoQueryCtx {
            phase: MatchPhase::BatchProbe,
            ..ctx
        },
        &mut seen,
        &mut candidates,
    )
    .await;

    // Preferred-group queries, scoped to batches. Same fallback rule as
    // `collect_scored_for_target`: only fire if no preferred-group hit
    // has surfaced yet.
    let has_preferred_hit = !preferred_groups.is_empty()
        && candidates.iter().any(|c| {
            preferred_groups
                .iter()
                .any(|g| g.eq_ignore_ascii_case(&c.group))
        });
    // #23 follow-up — see the note in `find_all_for_target`. Preferred-
    // group queries are redundant when the `/user/<name>` scope is
    // already active.
    if !has_preferred_hit && !preferred_groups.is_empty() && series_ctx.restrict_user.is_empty() {
        let group_queries = append_custom_tokens(
            build_group_queries(
                detail,
                target,
                &preferred_groups,
                &series_ctx.alternate_titles,
            ),
            &series_ctx.custom_tokens,
        );
        run_queries(
            &group_queries,
            AutoQueryCtx {
                phase: MatchPhase::PreferredGroup,
                ..ctx
            },
            &mut seen,
            &mut candidates,
        )
        .await;
    }

    if require_verbatim && !series_ctx.franchise_aliases.is_empty() {
        let root_queries = append_custom_tokens(
            quality::batch_probe_queries(&series_ctx.franchise_aliases),
            &series_ctx.custom_tokens,
        );
        let mut root_ctx = AutoQueryCtx {
            phase: MatchPhase::Franchise,
            ..ctx
        };
        if verify_packs {
            root_ctx.direct_pack_aliases = Some(&series_ctx.franchise_aliases);
        }
        run_queries(&root_queries, root_ctx, &mut seen, &mut candidates).await;
    }

    // Curated seeds did not pass run_queries' reviewed-source lookup. A
    // reviewed file mapping is the exception for a genuine multi-season pack.
    let mut identity_checked = Vec::with_capacity(candidates.len());
    for mut candidate in candidates.drain(..) {
        if candidate
            .match_provenance
            .as_ref()
            .is_some_and(|p| p.kind == MatchKind::SeadexCurated)
            && let Err(reason) = ctx.apply_source(&mut candidate).await
        {
            if let Some(scope) = lookups {
                scope.note(&candidate, PackReason::mapping(&reason));
            }
            continue;
        }
        if (verify_packs
            && candidate
                .match_provenance
                .as_ref()
                .is_some_and(|p| p.kind == MatchKind::Fuzzy))
            || published_packs::identity_allows(detail, &candidate, &aliases, &sibling_precompute)
        {
            identity_checked.push(candidate);
        } else {
            ctx.skipped(&candidate, PackReason::Identity);
        }
    }
    candidates = identity_checked;
    let pack_mappings = published_packs::promote(
        db,
        detail,
        &aliases,
        &sibling_precompute,
        series_ctx.absolute_offset,
        &mut candidates,
        ctx.eligible,
        require_verbatim,
        lookups,
    )
    .await;

    // Drop non-batches before the classify/rescore pass so we don't pay
    // the classification cost on candidates we're going to throw away.
    // SeaDex-curated candidates are exempt: the curator has already
    // blessed the release for this entry, and `detect_batch` misses
    // title forms like Roman-numeral season markers ("Mob Psycho 100
    // III") which are common in SeaDex picks. Without this exemption,
    // a curated full-season BD pack gets dropped here before it can be
    // scored.
    let ordinary_pack = |c: &SearchResult| {
        c.is_batch
            || (allow_single_episode_pack && is_single_episode_pack(c))
            || is_seadex_match(&c.info_hash, &seadex_hashes)
    };
    let usenet_candidate = |c: &SearchResult| {
        c.replay_episodes.is_none()
            && availability.result_protocol(c)
                == crate::services::release_availability::Protocol::Usenet
    };
    candidates.retain(|c| ordinary_pack(c) || (mirrors.is_some() && usenet_candidate(c)));

    let mut scored: Vec<SearchResult> = Vec::with_capacity(candidates.len());
    for mut c in candidates.drain(..) {
        let classification = source::classify_release(
            db,
            &c.title,
            Some(&c.resolution),
            Some(source::NyaaContext {
                info_hash: &c.info_hash,
                view_url: &c.link,
                is_batch: c.is_batch,
            }),
            Some(source::SeriesContext {
                status: &detail.status,
                season_year: detail.season_year,
                end_year: detail.end_year,
            }),
        )
        .await;

        if eligible.is_some_and(|allows| !allows(&c, &classification)) {
            continue;
        }

        if is_finished
            && !config.media_requirements_enabled
            && finished_mode == quality::FinishedSeriesMode::BdOnly
            && !source::passes_bd_only_filter(&classification)
        {
            continue;
        }

        if require_verbatim && config.media_requirements_enabled {
            if classification.resolution != Resolution::Unknown
                && classification.resolution.rank()
                    < Resolution::from_str(&config.minimum_resolution).rank()
            {
                continue;
            }
            c.resolution = classification.resolution.as_str().to_string();
        }
        // `collect_scored_batches_for_target` feeds both the user-facing
        // `interactive_search_batches` and the auto-grab
        // `find_best_batch_for_target`. Populating the breakdown here
        // costs a small Vec allocation per candidate on the auto path
        // too, which is cheap enough vs. the classify+network work that
        // already dominates the per-candidate cost.
        let (base, mut auto_parts) = rescore_for_auto_search_with_breakdown(
            &c,
            &classification,
            config,
            &aliases,
            target,
            expected_season,
            is_finished,
            finished_mode,
            preferred_source_enum,
            preferred_resolution_enum,
            cutoff_source_enum,
            cutoff_resolution_enum,
            series_ctx.absolute_offset,
            true, // batch_search_mode — every candidate is a batch here
        );
        if let Some((final_score, cf_parts)) = apply_cf_seadex_overlay_with_breakdown(
            base,
            &c,
            &classification,
            cfs,
            &seadex_hashes,
            seadex_boost_enabled,
            config.custom_format_minimum_score,
        ) {
            c.score = final_score;
            c.score_breakdown.append(&mut auto_parts);
            c.score_breakdown.extend(cf_parts);
            crate::services::language_preferences::apply_audio_hint(config, &mut c);
            scored.push(c);
        } else {
            ctx.skipped(&c, PackReason::Score);
        }
    }

    if require_verbatim {
        sort_automatic_candidates(&mut scored, config);
    } else {
        scored.sort_by(|a, b| b.score.cmp(&a.score).then(b.seeders.cmp(&a.seeders)));
    }
    // Misgrab guardrails: never hand back a release the blocklist knows,
    // by hash (any series) or by exact title (this series). One read per
    // search; the interactive picker deliberately skips this so its
    // "previously blocklisted, unblock and continue" flow keeps working.
    let blocklist = crate::models::grabbed_torrents::blocklist_snapshot(db, detail.id).await;
    if !blocklist.is_empty() {
        let before = scored.len();
        scored.retain(|c| {
            let blocked =
                blocklist.rejects_source(&c.info_hash, &c.title, availability.result_protocol(c));
            if blocked {
                ctx.skipped(c, PackReason::Blocked);
                evidence::observe(|e| e.blocked += 1);
            }
            !blocked
        });
        if scored.len() != before {
            tracing::debug!(
                "blocklist: dropped {} candidate(s) for anilist_id={}",
                before - scored.len(),
                detail.id
            );
        }
    }
    holds.into_inner().unwrap().log(db, detail.id, target).await;
    if let Some(mirrors) = mirrors {
        // These candidates passed the normal source and scoring gates. They
        // still need byte-level pack evidence before automatic selection.
        mirrors.extend(scored.iter().filter(|c| usenet_candidate(c)).cloned());
        scored.retain(ordinary_pack);
    }
    // Keep unproven ranges out of the ordinary candidate list, including
    // RSS, upgrades and whole-pack searches. Only a missing-episode caller
    // can ask to inspect a stopped torrent after all proven choices fail.
    if mode == BatchSearchMode::EpisodeFallback
        && let Some(checks) = range_checks
    {
        scored.retain(|c| {
            let inspect = !usenet_candidate(c)
                && c.is_batch
                && c.release_mapping.is_none()
                && c.replay_episodes.is_none()
                && c.info_hash.len() == 40
                && c.info_hash.bytes().all(|b| b.is_ascii_hexdigit())
                && c.match_provenance
                    .as_ref()
                    .is_some_and(|p| p.kind == MatchKind::Verbatim)
                && crate::services::release_numbering::episode_pack_range(&c.title).is_some();
            if inspect {
                checks.push(c.clone());
            }
            !inspect
        });
    }
    let mut diagnostics = fuzzy_rejected.into_inner().unwrap_or_default();
    if matches!(
        mode,
        BatchSearchMode::FinishedBackfill | BatchSearchMode::UpgradeFallback
    ) {
        // Only prioritize lookup order. Proof and final ranking are unchanged.
        published_packs::order_lookups(
            detail,
            &mut scored,
            &aliases,
            &sibling_precompute,
            config,
            lookups.map_or(0, BatchLookups::lookup_turn),
        );
        if let Some(window) = window {
            window.prioritize_unseen(&mut scored);
        }
    }
    if require_verbatim {
        scored =
            crate::services::release_numbering::filter_automatic_candidates_with_pack_mappings(
                db,
                detail,
                series_ctx.absolute_offset,
                target,
                scored,
                &pack_mappings,
                lookups
                    .filter(|_| verify_packs)
                    .map(|lookups| (lookups, &mut diagnostics)),
            )
            .await;
    }
    if matches!(
        mode,
        BatchSearchMode::FinishedBackfill | BatchSearchMode::UpgradeFallback
    ) {
        // Listing hints affect inspection only, never the winning proof.
        sort_automatic_candidates(&mut scored, config);
    }
    if !allow_single_episode_pack {
        scored.retain(|candidate| !is_single_episode_pack(candidate));
    }
    evidence::observe(|e| e.packs_ranked += scored.len());
    (scored, diagnostics)
}

/// Internal: run the full auto-search query sweep (Phase 1 primary →
/// Phase 1.5 extended aliases → Phase 2 preferred-group queries →
/// Phase 3 BD probe), classify each candidate exactly once, filter via
/// the BdOnly rule, rescore, and return the sorted `Vec<SearchResult>`.
///
/// Factored out so `find_best_for_target` (picks the top result) and
/// `find_best_batch_for_target` (picks the top batch) can share the
/// expensive collection pass. Filtering to batches post-sort gives the
/// same answer as filtering pre-scoring because `rescore_for_auto_search`
/// applies its per-target batch bump uniformly inside each target kind.
#[allow(clippy::too_many_arguments)]
async fn collect_scored_for_target_filtered(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    target: &SearchTarget,
    allow_batch: bool,
    batch_episode_match: bool,
    cfs: &[CompiledCustomFormat],
    indexers_cache: &crate::IndexerCache,
    eligible: Option<CandidateFilter<'_>>,
    discovery: Discovery<'_>,
) -> (Vec<SearchResult>, Vec<String>) {
    let availability =
        crate::services::release_availability::Policy::load(config, indexers_cache).await;
    let require_verbatim = true;
    let effective =
        match crate::services::language_preferences::for_provider(db, config, detail.id).await {
            Ok(value) => value,
            Err(reason) => {
                logger::warn(
                    db,
                    LogCategory::AutoSearch,
                    "Search held: language settings unavailable",
                    &reason,
                )
                .await;
                return (Vec::new(), Vec::new());
            }
        };
    let config = &effective;
    let (aliases, canonical_aliases, variant_aliases) = collect_aliases_with_variants(detail);
    let series_ctx = resolve_search_overrides(db, detail, config).await;
    let (aliases, canonical_aliases, variant_aliases) = add_alternate_aliases(
        aliases,
        canonical_aliases,
        variant_aliases,
        &series_ctx.alternate_titles,
    );
    let queries = append_custom_tokens(
        build_queries_mixed(
            &canonical_aliases,
            &variant_aliases,
            target,
            !series_ctx.restrict_user.is_empty(),
        ),
        &series_ctx.custom_tokens,
    );
    let preferred_groups = quality::parse_group_list(&config.preferred_groups);
    let preferred_res = preferred_resolution_search_value(config);
    let is_finished = detail.is_finished();
    let finished_mode = quality::FinishedSeriesMode::from_str(&config.finished_series_quality);
    let preferred_source_enum = Source::from_str(&config.preferred_source);
    let preferred_resolution_enum = Resolution::from_str(&config.preferred_resolution);
    // Scoring only looks at Source rank, so drop the BluRay sub-tier.
    let (cutoff_source_enum, _, _) = source::parse_cutoff_source(&config.cutoff_source);
    let cutoff_resolution_enum = Resolution::from_str(&config.cutoff_resolution);

    let (seadex_needs_lookup, seadex_boost_enabled) = seadex_gates(config, cfs);
    let seadex_payload = fetch_seadex_payload(
        db,
        seadex_needs_lookup,
        detail.id,
        display_title(detail),
        &preferred_groups,
        &preferred_res,
        true,
    )
    .await;
    let seadex_hashes = seadex_payload.hashes;

    let expected_season = infer_season_from_detail(detail);
    let sibling_aliases = collect_related_identity_aliases(detail, &aliases);
    let sibling_precompute = SiblingRejectPrecompute::build(&aliases, &sibling_aliases);
    let mut seen = HashSet::new();
    let mut candidates: Vec<SearchResult> = Vec::new();
    let automatic_sources = crate::services::source_numbering::loader::Resolver::default();

    let source_checks = SourceIdentityChecks::from_detail(detail);
    let season_titles =
        match crate::services::release_numbering::SeasonTitles::for_detail(db, detail).await {
            Ok(titles) => titles,
            Err(reason) => {
                logger::warn(
                    db,
                    LogCategory::AutoSearch,
                    "Automatic search held",
                    &reason,
                )
                .await;
                return (Vec::new(), Vec::new());
            }
        };

    // Seed with SeaDex-curated candidates fetched directly from their
    // view URLs — this is how the smol Kizumonogatari pack (titled
    // `[smol] Monogatari (Season 9) ...`) gets into the pool for a
    // Kizumonogatari Part 2 target whose text queries would never
    // match the smol filename.
    //
    // Per-episode auto-search targets (`allow_batch=false`) mean "don't
    // add batches in this search" — the user has explicitly opted out
    // of batch grabs for episode search. Without this filter, every
    // episode search on a SeaDex-curated series with a megapack
    // top-hit would resurrect that batch into the candidate pool,
    // bypassing the setting. SeaDex curation does not override the
    // user's batch-allowed policy; it only overrides the heuristic
    // title-matching gate inside `run_queries`.
    let mut holds = CandidateHolds::default();
    for mut result in seadex_payload.candidates {
        if !availability.allows_result(&result) {
            continue;
        }
        if let Err(reason) = source_checks.check_result(&result) {
            holds.record("Automatic grab held", reason, &result.title);
            continue;
        }
        if config.media_requirements_enabled
            && !passes_presearch_requirements(
                &result,
                Some(Resolution::from_str(&config.minimum_resolution)),
                None,
            )
        {
            continue;
        }
        let bound = match crate::services::release_numbering::apply_reviewed_source(
            db,
            detail.id,
            target,
            &mut result,
        )
        .await
        {
            Ok(true) => true,
            Ok(false) if require_verbatim => match automatic_sources
                .apply(db, detail.id, target, &mut result)
                .await
            {
                Ok(value) => value,
                Err(reason) => {
                    tracing::warn!(%reason,"automatic seed held by source evidence");
                    continue;
                }
            },
            Ok(false) => false,
            Err(reason) => {
                tracing::warn!(%reason,"automatic seed held by saved source evidence");
                continue;
            }
        };
        if let Err(reason) = season_titles.check_result(&result) {
            holds.record("Automatic grab held", reason, &result.title);
            continue;
        }
        if is_single_episode_pack(&result) {
            continue;
        }
        if let Err(reason) = crate::models::grabbed_torrents::ensure_automatic_compatibility(
            db,
            &result.info_hash,
            detail.id,
            result.release_mapping.as_ref(),
        )
        .await
        {
            holds.record(
                "Automatic candidate held: existing source assignment",
                reason,
                &result.title,
            );
            continue;
        }
        if !allow_batch && result.is_batch {
            continue;
        }
        if config.media_requirements_enabled
            && !passes_presearch_requirements(
                &result,
                Some(Resolution::from_str(&config.minimum_resolution)),
                eligible,
            )
        {
            continue;
        }
        let dedupe_key = if !result.info_hash.is_empty() {
            result.info_hash.clone()
        } else {
            result.title.to_lowercase()
        };
        if seen.insert(dedupe_key) {
            result.match_provenance = Some(if bound {
                if result
                    .release_mapping
                    .as_ref()
                    .and_then(|m| m.bound_source())
                    .is_some_and(|p| p.origin().is_ok_and(|origin| origin.is_automatic()))
                {
                    MatchProvenance::automatic_source(MatchPhase::SeadexSeed)
                } else {
                    MatchProvenance::reviewed_source(MatchPhase::SeadexSeed)
                }
            } else {
                MatchProvenance::seadex(MatchPhase::SeadexSeed)
            });
            candidates.push(result);
        }
    }

    let categories = nyaa_search_categories(config, &detail.format);
    let indexers_arc = indexers_cache.read().await.clone();
    let indexers: &[std::sync::Arc<dyn crate::services::indexers::Indexer>] = &indexers_arc[..];

    let fuzzy_rejected = std::sync::Mutex::new(Vec::new());
    let indexer_categories =
        crate::services::indexers::search_categories(&detail.format, detail.is_adult);
    let provider_numbering =
        crate::services::release_numbering::ProviderNumbering::load(db, detail, target).await;
    let holds = std::sync::Mutex::new(holds);
    let ctx = AutoQueryCtx {
        holds: &holds,
        direct_pack_aliases: None,
        responses: discovery.responses,
        excluded_packs: None,
        receive_only_backfill: false,
        provider_numbering: provider_numbering.as_ref(),
        allow_single_episode_pack: false,
        pack_checks: None,
        window: None,
        automatic_sources: &automatic_sources,
        source_checks: Some(source_checks),
        season_titles: Some(&season_titles),
        numbering_target: target,
        availability: Some(&availability),
        db,
        anilist_id: detail.id,
        phase: MatchPhase::Primary,
        require_verbatim,
        fuzzy_rejected: &fuzzy_rejected,
        minimum_resolution: config
            .media_requirements_enabled
            .then(|| Resolution::from_str(&config.minimum_resolution)),
        eligible,
        aliases: &aliases,
        canonical_owner_aliases: &canonical_aliases,
        indexer_categories: &indexer_categories,
        sibling_precompute: &sibling_precompute,
        preferred_groups: &preferred_groups,
        preferred_resolution: &preferred_res,
        target,
        allow_batch,
        expected_season,
        categories: &categories,
        batch_episode_match,
        seadex_hashes: &seadex_hashes,
        restrict_user: &series_ctx.restrict_user,
        prefer_revisions: series_ctx.prefer_revisions,
        reject_specials: require_verbatim && media::is_tv_format(&detail.format),
        absolute_offset: series_ctx.absolute_offset,
        indexers,
    };

    // A known dead end must not suppress a search under another alias.
    // Keep the final blocklist check for releases discovered in later phases.
    let blocklist = crate::models::grabbed_torrents::blocklist_snapshot(db, detail.id).await;
    let allowed = |c: &SearchResult| {
        let blocked =
            blocklist.rejects_source(&c.info_hash, &c.title, availability.result_protocol(c));
        if blocked {
            evidence::observe(|e| e.blocked += 1);
        }
        !blocked
    };
    // A proxy result may only reveal its excluded hash at preflight. Include
    // the other common episode spelling in the same ranked pool on retries.
    let extra = if discovery.retry {
        append_custom_tokens(
            retry_indexer_queries(detail, target, expected_season),
            &series_ctx.custom_tokens,
        )
    } else {
        Vec::new()
    };
    evidence::observe(|e| e.episode_search = true);
    run_queries_with_indexer_probes(&queries, &extra, ctx, &mut seen, &mut candidates).await;
    candidates.retain(allowed);

    // A legacy-shaped result may still fail the final numbering gate.
    // Search the provider coordinate unless it already yielded a candidate.
    if let Some(provider) = &provider_numbering
        && !candidates.iter().any(|result| {
            result
                .release_mapping
                .as_ref()
                .is_some_and(|mapping| mapping.provider_heading().is_some())
        })
    {
        let provider_queries = append_custom_tokens(provider.queries(), &series_ctx.custom_tokens);
        run_queries(&provider_queries, ctx, &mut seen, &mut candidates).await;
        candidates.retain(allowed);
    }

    // Phase 1.5: if no confirmed candidates, try extended aliases (synonyms +
    // decomposed sub-phrases). Rebuild the sibling precompute with the
    // full alias list so own-vs-sibling overlap comparisons see the
    // extended aliases too.
    let only_unresolved = discovery.retry
        && candidates.iter().all(|candidate| {
            candidate.info_hash.is_empty()
                && availability.result_protocol(candidate)
                    == crate::services::release_availability::Protocol::Torrent
        });
    if candidates.is_empty() || only_unresolved {
        let extended = collect_extended_aliases(detail);
        if !extended.is_empty() {
            let ext_queries = append_custom_tokens(
                build_queries_from_aliases(&extended, target, !series_ctx.restrict_user.is_empty()),
                &series_ctx.custom_tokens,
            );
            let all_aliases = [aliases.clone(), extended].concat();
            let ext_precompute = SiblingRejectPrecompute::build(&all_aliases, &sibling_aliases);
            let ext_ctx = AutoQueryCtx {
                phase: MatchPhase::Extended,
                aliases: &all_aliases,
                sibling_precompute: &ext_precompute,
                ..ctx
            };
            run_queries(&ext_queries, ext_ctx, &mut seen, &mut candidates).await;
        }
    }

    // Phase 2: if no candidate from a preferred group, try group-prefixed queries.
    let has_preferred_hit = !preferred_groups.is_empty()
        && candidates.iter().any(|c| {
            preferred_groups
                .iter()
                .any(|g| g.eq_ignore_ascii_case(&c.group))
        });

    // #23 follow-up — see the note in `find_all_for_target`. Preferred-
    // group queries are redundant when the `/user/<name>` scope is
    // already active.
    if !has_preferred_hit && !preferred_groups.is_empty() && series_ctx.restrict_user.is_empty() {
        let group_queries = append_custom_tokens(
            build_group_queries(
                detail,
                target,
                &preferred_groups,
                &series_ctx.alternate_titles,
            ),
            &series_ctx.custom_tokens,
        );
        run_queries(
            &group_queries,
            AutoQueryCtx {
                phase: MatchPhase::PreferredGroup,
                ..ctx
            },
            &mut seen,
            &mut candidates,
        )
        .await;
    }

    // Phase 3: for finished series with BD preference, probe for BD releases.
    // The "any BD candidate" check uses a filename-only heuristic so we can
    // decide before running the full classification pass.
    if is_finished && finished_mode != quality::FinishedSeriesMode::SameAsAiring {
        let has_bd_candidate = candidates
            .iter()
            .any(|c| source::looks_like_bluray_filename(&c.title));

        if !has_bd_candidate {
            let bd_queries = append_custom_tokens(
                quality::bd_probe_queries(&aliases),
                &series_ctx.custom_tokens,
            );
            run_queries(
                &bd_queries,
                AutoQueryCtx {
                    phase: MatchPhase::BdProbe,
                    ..ctx
                },
                &mut seen,
                &mut candidates,
            )
            .await;
        }
    }

    // #30: franchise-root aliases + absolute episode number.
    // Mirrors the interactive path — see the equivalent block in
    // `find_all_for_target` for the full rationale. SubsPlease-style
    // absolute-numbered releases for sequel cours ("Jujutsu Kaisen -
    // 56" for JJK S3 E9) need this pass to surface, otherwise the
    // cour-specific aliases reject them at the overlap threshold even
    // when Phase 1 queried for the absolute number.
    let franchise_precompute;
    let absolute_target;
    if series_ctx.absolute_offset > 0
        && !series_ctx.franchise_aliases.is_empty()
        && let SearchTarget::Episode(ep) = target
    {
        absolute_target = SearchTarget::Episode(ep.saturating_add(series_ctx.absolute_offset));
        franchise_precompute = SiblingRejectPrecompute::for_absolute_fallback(
            &series_ctx.franchise_aliases,
            &aliases,
            &sibling_aliases,
        );
        let franchise_queries = append_custom_tokens(
            build_queries_from_aliases(
                &series_ctx.franchise_aliases,
                &absolute_target,
                !series_ctx.restrict_user.is_empty(),
            ),
            &series_ctx.custom_tokens,
        );
        let franchise_ctx = AutoQueryCtx {
            phase: MatchPhase::Franchise,
            aliases: &series_ctx.franchise_aliases,
            canonical_owner_aliases: &series_ctx.franchise_aliases,
            sibling_precompute: &franchise_precompute,
            target: &absolute_target,
            absolute_offset: 0,
            ..ctx
        };
        run_queries(
            &franchise_queries,
            franchise_ctx,
            &mut seen,
            &mut candidates,
        )
        .await;

        // A complete source pack need not put this episode number in its
        // heading. Probe only canonical titles from the curated source root,
        // then require an automatic proof for one exact wanted file. This is
        // not permission to add a batch during an episode search.
        if require_verbatim
            && let Some(rule) =
                crate::services::anime_relations::offset_for(detail.id, detail.id_mal)
        {
            let root_aliases = crate::services::anime_relations::source_titles(db, &rule).await;
            let root_queries = append_custom_tokens(
                source_root_pack_queries(&root_aliases),
                &series_ctx.custom_tokens,
            );
            let mut root_seen = seen.clone();
            let mut root_candidates = Vec::new();
            run_queries(
                &root_queries,
                franchise_ctx,
                &mut root_seen,
                &mut root_candidates,
            )
            .await;
            for candidate in root_candidates {
                let single_automatic = candidate
                    .release_mapping
                    .as_ref()
                    .and_then(|mapping| mapping.bound_source())
                    .is_some_and(|proof| {
                        proof.origin()
                            == Ok(crate::services::source_numbering::ProofOrigin::AutomaticUnique)
                            && proof.target_anilist_id == detail.id
                            && proof.selected_files.len() == 1
                            && proof.episodes() == [*ep]
                    });
                if single_automatic && seen.insert(candidate.info_hash.clone()) {
                    candidates.push(candidate);
                }
            }
        }
    }

    holds.into_inner().unwrap().log(db, detail.id, target).await;
    // Classify + filter + rescore in one pass. Each candidate is classified
    // exactly once, and both the BdOnly filter and the classification-aware
    // scoring reuse that single result.
    let mut scored: Vec<SearchResult> = Vec::with_capacity(candidates.len());
    let mut classified = std::collections::HashMap::new();
    for mut c in candidates.drain(..) {
        let classification = source::classify_release(
            db,
            &c.title,
            Some(&c.resolution),
            Some(source::NyaaContext {
                info_hash: &c.info_hash,
                view_url: &c.link,
                is_batch: c.is_batch,
            }),
            Some(source::SeriesContext {
                status: &detail.status,
                season_year: detail.season_year,
                end_year: detail.end_year,
            }),
        )
        .await;

        // BdOnly filter: drop non-BluRay releases for finished series when the
        // user has asked for BD only. Unknown sources get a pass.
        if is_finished
            && !config.media_requirements_enabled
            && finished_mode == quality::FinishedSeriesMode::BdOnly
            && !source::passes_bd_only_filter(&classification)
        {
            continue;
        }

        if config.media_requirements_enabled {
            if classification.resolution != Resolution::Unknown
                && classification.resolution.rank()
                    < Resolution::from_str(&config.minimum_resolution).rank()
            {
                continue;
            }
            c.resolution = classification.resolution.as_str().to_string();
        }
        if eligible.is_some_and(|filter| !filter(&c, &classification)) {
            continue;
        }
        let base = rescore_for_auto_search(
            &c,
            &classification,
            config,
            &aliases,
            target,
            expected_season,
            is_finished,
            finished_mode,
            preferred_source_enum,
            preferred_resolution_enum,
            cutoff_source_enum,
            cutoff_resolution_enum,
            series_ctx.absolute_offset,
        );
        if let Some(final_score) = apply_cf_seadex_overlay(
            base,
            &c,
            &classification,
            cfs,
            &seadex_hashes,
            seadex_boost_enabled,
            config.custom_format_minimum_score,
        ) {
            c.score = final_score;
            crate::services::language_preferences::apply_audio_hint(config, &mut c);
            classified.insert(listing_key(&c), classification);
            scored.push(c);
        }
    }

    sort_automatic_candidates(&mut scored, config);
    // Misgrab guardrails: never hand back a release the blocklist knows,
    // by hash (any series) or by exact title (this series). One read per
    // search; the interactive picker deliberately skips this so its
    // "previously blocklisted, unblock and continue" flow keeps working.
    if !blocklist.is_empty() {
        let before = scored.len();
        scored.retain(allowed);
        if scored.len() != before {
            tracing::debug!(
                "blocklist: dropped {} candidate(s) for anilist_id={}",
                before - scored.len(),
                detail.id
            );
        }
    }
    scored = crate::services::release_numbering::filter_automatic_candidates(
        db,
        detail,
        series_ctx.absolute_offset,
        target,
        scored,
    )
    .await;
    scored.retain(|candidate| !is_single_episode_pack(candidate));
    // Numbering decisions may reveal a reviewed replay or a wider range.
    // Recheck that effective coverage before choosing the winner.
    if let Some(eligible) = eligible {
        scored.retain(|candidate| {
            classified
                .get(&listing_key(candidate))
                .is_some_and(|classification| eligible(candidate, classification))
        });
    }
    let titles = fuzzy_rejected.into_inner().unwrap_or_default();
    evidence::observe(|e| {
        e.ranked += scored.len();
        e.title_holds += titles.len();
    });
    (scored, titles)
}

// Separate indexer listings can share an exact display title. The GUID is
// for deduplication only, never evidence of a torrent's content identity.
fn listing_key(result: &SearchResult) -> String {
    if !result.info_hash.is_empty() {
        return result.info_hash.clone();
    }
    let id = result.indexer_id;
    if result.source_guid.is_empty() {
        format!("title:{id:?}:{}", result.title.to_lowercase())
    } else {
        format!("guid:{id:?}:{}", result.source_guid)
    }
}

/// Shared context for `run_queries` — everything that stays constant
/// across the multi-phase query sweep inside `find_best_for_target`.
/// Bundling these into a struct (and away from the positional arg list)
/// closes a real foot-gun: the function used to take four back-to-back
/// `&[String]` slices (queries, aliases, preferred_groups, categories)
/// that the compiler would happily let you shuffle into the wrong
/// order. Named fields make the swap impossible. Derive `Copy` so the
/// Phase 1.5 alias override can reuse most fields via
/// `AutoQueryCtx { aliases: &all_aliases, ..ctx }`.
impl AutoQueryCtx<'_> {
    fn skipped(&self, result: &SearchResult, reason: PackReason) {
        if let Some(scope) = self.pack_checks
            && scope.audit.is_some()
            && (result.is_batch
                || result.release_mapping.is_some()
                || (self.direct_pack_aliases.is_some_and(|aliases| {
                    !is_media_filename(&result.title)
                        && media::parse_episode_span(&result.title.to_ascii_lowercase()).is_none()
                        && crate::services::source_numbering::publication_names_owner(
                            &result.title,
                            aliases,
                        )
                }))
                || self
                    .excluded_packs
                    .is_some_and(|packs| packs.contains(&result.info_hash.to_ascii_lowercase())))
        {
            scope.note(result, reason);
        }
    }

    /// Keep promising complete owner packs for ranked file-list checks.
    /// Fuzzy here marks an unproven candidate. It cannot leave the batch
    /// search without exact file proof.
    fn deferred_pack(&self, result: &SearchResult) -> Option<MatchProvenance> {
        let aliases = self.direct_pack_aliases?;
        if !result.is_batch
            || result.info_hash.is_empty()
            || (nyaa::view_page_url(&result.link).is_none()
                && nyaa::view_page_url(&result.source_guid).is_none())
            || !crate::services::source_numbering::publication_names_owner(&result.title, aliases)
        {
            return None;
        }
        Some(MatchProvenance {
            phase: self.phase,
            kind: MatchKind::Fuzzy,
            alias: String::new(),
            ratio: 1.0,
        })
    }

    async fn apply_source(&self, result: &mut SearchResult) -> Result<bool, String> {
        let applied = self.resolve_source(result).await?;
        if self.require_verbatim && applied {
            let compatible = crate::models::grabbed_torrents::ensure_automatic_compatibility(
                self.db,
                &result.info_hash,
                self.anilist_id,
                result.release_mapping.as_ref(),
            )
            .await;
            if compatible.is_err()
                && self.receive_only_backfill
                && crate::services::receive_only::eligible(
                    self.db,
                    result.release_mapping.as_ref(),
                    false,
                )
                .await
            {
                return Ok(true);
            }
            compatible?;
        }
        Ok(applied)
    }

    async fn resolve_source(&self, result: &mut SearchResult) -> Result<bool, String> {
        if let Some(checks) = self.source_checks {
            checks.check_result(result)?;
        }
        if crate::services::release_numbering::apply_reviewed_source(
            self.db,
            self.anilist_id,
            self.numbering_target,
            result,
        )
        .await?
        {
            if let Some(titles) = self.season_titles {
                titles.check_result(result)?;
            }
            if is_single_episode_pack(result) && !self.allow_single_episode_pack {
                return Err("Episode mapping: this partial pack is available only to a single-episode fallback or an explicit file selection".into());
            }
            return Ok(true);
        }
        if let Some(titles) = self.season_titles {
            titles.check_result(result)?;
        }
        if let Some(provider) = self.provider_numbering
            && let Some(mapping) = provider.choose(&result.title, result.is_batch)?
        {
            result.release_mapping = Some(mapping);
            return Ok(true);
        }
        if self.require_verbatim {
            let normalized = normalize_title(&result.title);
            if sibling_match_rejects(
                &normalized,
                &token_set(&normalized),
                self.sibling_precompute,
            ) {
                return Ok(false);
            }
            let resolved = self
                .automatic_sources
                .apply(self.db, self.anilist_id, self.numbering_target, result)
                .await?;
            if resolved && let Some(titles) = self.season_titles {
                titles.check_result(result)?;
            }
            Ok(resolved)
        } else {
            Ok(false)
        }
    }

    fn source_provenance(&self, result: &SearchResult) -> MatchProvenance {
        if let Some(title) = result
            .release_mapping
            .as_ref()
            .and_then(|m| m.provider_heading())
        {
            MatchProvenance::provider_season(self.phase, title)
        } else if result
            .release_mapping
            .as_ref()
            .and_then(|m| m.bound_source())
            .is_some_and(|p| p.origin().is_ok_and(|origin| origin.is_automatic()))
        {
            MatchProvenance::automatic_source(self.phase)
        } else {
            MatchProvenance::reviewed_source(self.phase)
        }
    }

    /// Remember a release the verbatim gate turned away, once. The same
    /// release comes back from every query and category of a sweep,
    /// and the report lists these titles.
    fn note_rejected(&self, title: &str) {
        let mut rejected = self.fuzzy_rejected.lock().unwrap();
        if !rejected.iter().any(|t| t.eq_ignore_ascii_case(title)) {
            rejected.push(title.to_string());
        }
    }
}

#[derive(Clone, Copy)]
struct AutoQueryCtx<'a> {
    holds: &'a std::sync::Mutex<CandidateHolds>,
    responses: Option<&'a ProviderResponses>,
    excluded_packs: Option<&'a HashSet<String>>,
    receive_only_backfill: bool,
    direct_pack_aliases: Option<&'a [String]>,
    provider_numbering: Option<&'a crate::services::release_numbering::ProviderNumbering>,
    allow_single_episode_pack: bool,
    pack_checks: Option<&'a BatchLookups>,
    window: Option<&'a pack_discovery::Window>,
    automatic_sources: &'a crate::services::source_numbering::loader::Resolver,
    source_checks: Option<SourceIdentityChecks>,
    season_titles: Option<&'a crate::services::release_numbering::SeasonTitles>,
    numbering_target: &'a SearchTarget,
    availability: Option<&'a crate::services::release_availability::Policy>,
    minimum_resolution: Option<Resolution>,
    eligible: Option<CandidateFilter<'a>>,
    db: &'a sqlx::SqlitePool,
    anilist_id: i64,
    /// Which query pass this context runs; stamped on every candidate.
    phase: MatchPhase,
    /// Automatic paths take only verbatim (or SeaDex-curated) matches;
    /// a fuzzy hit is dropped and its title kept for the report. The
    /// interactive batch list passes `false` and keeps fuzzy matches
    /// for the person choosing.
    require_verbatim: bool,
    fuzzy_rejected: &'a std::sync::Mutex<Vec<String>>,
    aliases: &'a [String],
    /// Supplemental names cannot rescue a missing numeric owner identity.
    canonical_owner_aliases: &'a [String],
    /// Torznab / newznab categories to ask indexers for (see
    /// `indexers::search_categories`).
    indexer_categories: &'a [i32],
    /// Precomputed token sets for own + sibling aliases, used by
    /// [`sibling_match_rejects`] to reject a release that looks MORE
    /// like a sequel/prequel/side-story than the target. Built once
    /// at the top of the collect function so the ~50-candidates ×
    /// ~5-siblings normalize/tokenize loop runs once per sweep
    /// instead of once per candidate. See `collect_related_identity_aliases`
    /// for the JJK S1→S3 motivating case.
    sibling_precompute: &'a SiblingRejectPrecompute,
    preferred_groups: &'a [String],
    preferred_resolution: &'a str,
    target: &'a SearchTarget,
    allow_batch: bool,
    expected_season: i32,
    categories: &'a [String],
    batch_episode_match: bool,
    /// Lowercase info hashes SeaDex has flagged as "best" for this
    /// target's AniList ID. A candidate whose hash is in this set
    /// bypasses the title/season/episode heuristic filters — SeaDex
    /// has already confirmed the release by AniList ID, so any
    /// title-based check is strictly inferior. Without this bypass,
    /// a smol/neoDESU-style release titled `Monogatari (Season 9)`
    /// would be rejected for a Kizumonogatari Part 2 target because
    /// `parse_release_season` would see "Season 9" and disagree
    /// with the Part-2 expected season.
    seadex_hashes: &'a HashSet<String>,
    /// #23 — Nyaa uploader name to restrict searches to. Goes straight
    /// into `SearchOptions.user`, which Nyaa translates to `?u=<name>`
    /// — server-side filter, so fewer/faster responses. Empty string
    /// means no restriction. Resolved from the per-series override or
    /// the global default at the entry point.
    restrict_user: &'a str,
    /// Score a `v2` / PROPER / REPACK above the plain release; off
    /// under the `do_not_prefer` proper policy. Goes straight into
    /// `SearchOptions.prefer_revisions`.
    prefer_revisions: bool,
    /// Drop releases that name a special (`OVA 01`, `- SP1`): true for
    /// the automatic passes over a TV-format target, whose specials
    /// are never the episode being searched for. The interactive
    /// lists (`require_verbatim = false`) and an OVA / special entry
    /// keep them.
    reject_specials: bool,
    /// #30 — Cumulative episode count across the shortest TV-format
    /// PREQUEL chain up to this target. Allows an episode-filter match
    /// on either the relative number (target_ep, AL's own numbering)
    /// OR the absolute number (target_ep + absolute_offset, which is
    /// what SubsPlease-style TV releases use for sequel cours). Zero
    /// for first-season entries and for series whose relation cache
    /// hasn't populated yet, which collapses to the legacy
    /// strict-relative behavior.
    absolute_offset: i32,
    /// Issue #28 — torznab/newznab indexers to fan out to
    /// alongside the Nyaa-direct fetch. Loaded once at the top of
    /// `collect_scored_for_target` so the per-`run_queries` call
    /// doesn't re-read the DB. Empty slice = Nyaa-only behavior
    /// (the v1.4 default; what every install sees until the user
    /// adds a row in Settings → Indexers).
    indexers: &'a [std::sync::Arc<dyn crate::services::indexers::Indexer>],
}

/// Same idea, but for the interactive-search helper which has a
/// smaller shared context and no batch override.
#[derive(Clone, Copy)]
struct InteractiveQueryCtx<'a> {
    /// Which query pass this context runs; stamped on every candidate.
    phase: MatchPhase,
    aliases: &'a [String],
    canonical_owner_aliases: &'a [String],
    /// Torznab / newznab categories to ask indexers for (see
    /// `indexers::search_categories`).
    indexer_categories: &'a [i32],
    sibling_precompute: &'a SiblingRejectPrecompute,
    preferred_groups: &'a [String],
    preferred_resolution: &'a str,
    target: &'a SearchTarget,
    expected_season: i32,
    /// Configured torznab/newznab indexers to fan out to, snapshot-
    /// cloned out of `IndexerCache` once at the entry point. Empty
    /// slice = Nyaa-only behavior (matches the auto-search
    /// `AutoQueryCtx::indexers` contract). Without this the
    /// interactive picker per-episode flow only surfaces Nyaa-direct
    /// results — torznab matches that auto-search and the batch
    /// picker would surface stayed invisible.
    indexers: &'a [std::sync::Arc<dyn crate::services::indexers::Indexer>],
    /// Nyaa category filter set — one of `1_2` (English-translated),
    /// `1_0` (Anime All, includes raws/foreign subs), or the MUSIC
    /// pair. Computed from `config.allow_non_english` at the entry
    /// point via `quality::nyaa_categories_for_format`. Previously the
    /// interactive path hardcoded `1_0`, which silently leaked raw
    /// Japanese releases and non-English-sub foreign releases into
    /// results even when the user had left "Allow non-English" off.
    categories: &'a [String],
    /// See the note on `AutoQueryCtx::seadex_hashes`. The interactive
    /// path's consequences for failing the bypass are more severe
    /// than the auto path: `run_queries_interactive` applies
    /// `season_mismatch` *unconditionally*, including for Single
    /// (movie) targets, where the auto path's `matches_target`
    /// skips it. That's why the smol Kizumonogatari II release
    /// vanished from interactive search even though auto search
    /// surfaced it.
    seadex_hashes: &'a HashSet<String>,
    /// #23 — see `AutoQueryCtx::restrict_user`.
    restrict_user: &'a str,
    /// See `AutoQueryCtx::prefer_revisions`.
    prefer_revisions: bool,
    /// #30 — see `AutoQueryCtx::absolute_offset`.
    absolute_offset: i32,
}

/// Run a set of queries against Nyaa page 1, collecting valid candidates.
///
/// Queries run concurrently under the process-wide `nyaa::NYAA_CONCURRENCY`
/// semaphore — `buffer_unordered` starts up to `NYAA_BUFFER` futures in
/// parallel, each acquires a Nyaa permit before its HTTP request, so the
/// actual in-flight outbound request count never exceeds
/// `nyaa::NYAA_MAX_CONCURRENCY` regardless of how many `run_queries`
/// callers are active simultaneously. The buffer is larger than the
/// semaphore so a freed permit is always handed off to an already-
/// polling future, keeping the pipeline saturated.
///
/// Response ordering changes vs. the previous sequential loop — two
/// queries that surface the same release may resolve in either order,
/// so the `seen.insert` dedup now attributes the "winning" copy to
/// whichever query happened to land first. Downstream code scores
/// candidates independently and sorts by score, so the attribution
/// shift is invisible in the final output.
async fn run_queries(
    queries: &[String],
    ctx: AutoQueryCtx<'_>,
    seen: &mut HashSet<String>,
    candidates: &mut Vec<SearchResult>,
) {
    run_queries_with_indexer_probes(queries, &[], ctx, seen, candidates).await
}

async fn run_queries_with_indexer_probes(
    queries: &[String],
    probes: &[String],
    ctx: AutoQueryCtx<'_>,
    seen: &mut HashSet<String>,
    candidates: &mut Vec<SearchResult>,
) {
    let opts_list: Vec<SearchOptions> = ctx
        .categories
        .iter()
        .flat_map(|category| {
            queries.iter().map(move |query| SearchOptions {
                query: query.clone(),
                category: category.clone(),
                filter: "0".to_string(),
                user: ctx.restrict_user.to_string(),
                preferred_groups: ctx.preferred_groups.to_vec(),
                preferred_resolution: ctx.preferred_resolution.to_string(),
                prefer_subs: true,
                prefer_revisions: ctx.prefer_revisions,
            })
        })
        .collect();

    let nyaa_responses = stream::iter(opts_list)
        .map(|opts| async move {
            match ctx.responses {
                Some(lookups) => lookups.nyaa(opts).await,
                None => nyaa::search(&opts, 1)
                    .await
                    .map(|response| response.results),
            }
        })
        .buffer_unordered(nyaa::NYAA_BUFFER)
        .collect::<Vec<_>>();

    let indexer_outcomes = async {
        if ctx.indexers.is_empty() {
            return Vec::new();
        }
        stream::iter([probes, queries].concat())
            .map(|query| async move {
                let search_query = crate::services::indexers::SearchQuery {
                    q: query.clone(),
                    categories: ctx.indexer_categories.to_vec(),
                    limit: None,
                    offset: None,
                };
                let outcomes = match ctx.responses {
                    Some(lookups) => lookups.indexers(ctx.indexers, &search_query).await,
                    None => {
                        crate::services::indexers::fan_out_search(ctx.indexers, &search_query).await
                    }
                };
                (query, outcomes)
            })
            .buffer_unordered(nyaa::NYAA_BUFFER)
            .collect()
            .await
    };

    // Run both lookups together, then process Nyaa first for the same
    // cross-source deduplication and scoring regardless of response order.
    let (responses, indexer_outcomes) = tokio::join!(nyaa_responses, indexer_outcomes);
    if !responses.is_empty() {
        evidence::indexer(None, responses.iter().any(Result::is_err));
        evidence::observe(|e| {
            *e.listings.get_or_insert(0) +=
                responses.iter().flatten().map(|r| r.len()).sum::<usize>();
        });
    }
    let mut indexer_releases = Vec::new();
    for (query, outcomes) in indexer_outcomes {
        for outcome in outcomes {
            evidence::indexer(Some(outcome.indexer_id), outcome.result.is_err());
            if let Ok(releases) = &outcome.result {
                evidence::observe(|e| *e.listings.get_or_insert(0) += releases.len());
            }
            match outcome.result {
                Ok(rs) => indexer_releases.extend(rs.into_iter().filter(|release| {
                    let available = ctx
                        .availability
                        .is_none_or(|policy| policy.check_indexer_release(release).is_ok());
                    if !available && ctx.pack_checks.is_some_and(|scope| scope.audit.is_some()) {
                        ctx.skipped(
                            &release.clone().into_search_result(),
                            PackReason::Availability,
                        );
                    }
                    available
                })),
                Err(e) => {
                    tracing::debug!(
                        "indexer fan-out failed for '{}' on indexer #{} ({}): {}",
                        query,
                        outcome.indexer_id,
                        outcome.indexer_name,
                        e
                    );
                }
            }
        }
    }
    // Keep priority-based attribution and maximum seeder counts when
    // multiple indexers return the same info hash.
    let indexer_releases = crate::services::indexers::dedup_for_auto_search(indexer_releases);

    // Releases the gate turned away in this call. They stay out of
    // `seen` so a later pass with more aliases can admit them, but the
    // same release comes back from every query and category here and
    // re-classifying it (an anitomy parse plus the alias loop) each
    // time is pure waste.
    let mut rejected_here: HashSet<String> = HashSet::new();
    // Curated sources can consume a publication lookup before ranking.
    // Order this phase together so a fast response full of previous holds
    // cannot exhaust the window before a later alias gets a chance.
    let responses = if let Some(window) = ctx.window {
        let mut results: Vec<_> = responses.into_iter().flatten().flatten().collect();
        window.rotate_ties(
            &mut results,
            crate::services::source_numbering::loader::MAX_PUBLICATIONS,
        );
        window.prioritize_unseen(&mut results);
        vec![Ok(results)]
    } else {
        responses
    };
    for results in responses.into_iter().flatten() {
        for mut result in results {
            if ctx
                .availability
                .is_some_and(|policy| !policy.allows_result(&result))
            {
                ctx.skipped(&result, PackReason::Availability);
                continue;
            }
            let dedupe_key = if !result.info_hash.is_empty() {
                result.info_hash.clone()
            } else {
                result.title.to_lowercase()
            };
            if seen.contains(&dedupe_key) || rejected_here.contains(&dedupe_key) {
                continue;
            }
            if ctx
                .excluded_packs
                .is_some_and(|packs| packs.contains(&result.info_hash.to_ascii_lowercase()))
            {
                ctx.skipped(&result, PackReason::Previous);
                continue;
            }
            // SeaDex trusts its AniList-ID-based curation over any
            // title heuristic. A hash match here means the release
            // is the community-curated best for this series, even
            // if its Nyaa title carries a season marker that would
            // otherwise fail `matches_target` (e.g. smol's
            // `Monogatari (Season 9)` release for a Kizumonogatari
            // Part 2 target).
            //
            // Batch filter runs unconditionally even for SeaDex
            // matches: an episode-search target with `allow_batch=
            // false` is an explicit "don't pull batches during
            // per-episode search" request from the user, and
            // silently letting SeaDex-curated batches through would
            // bypass that setting. SeaDex bypasses *heuristic* title
            // matching, not the user's batch-allowed policy.
            if !passes_presearch_requirements(&result, ctx.minimum_resolution, None) {
                ctx.skipped(&result, PackReason::Minimum);
                continue;
            }
            if !ctx.require_verbatim && !ctx.allow_batch && result.is_batch {
                continue;
            }
            if let Some(provenance) = ctx.deferred_pack(&result) {
                seen.insert(dedupe_key);
                result.match_provenance = Some(provenance);
                candidates.push(result);
                continue;
            }
            let reviewed = match ctx.apply_source(&mut result).await {
                Ok(value) => value,
                Err(reason) => {
                    ctx.skipped(&result, PackReason::mapping(&reason));
                    ctx.holds
                        .lock()
                        .unwrap()
                        .record("Automatic grab held", reason, &result.title);
                    continue;
                }
            };
            if !passes_presearch_requirements(&result, ctx.minimum_resolution, ctx.eligible) {
                continue;
            }
            if !ctx.allow_batch && result.is_batch {
                continue;
            }
            if !reviewed && ctx.reject_specials && media::is_special_release(&result.title) {
                tracing::debug!("auto-search: skipping special release {:?}", result.title);
                rejected_here.insert(dedupe_key);
                ctx.skipped(&result, PackReason::Identity);
                continue;
            }
            let provenance = if reviewed {
                ctx.source_provenance(&result)
            } else if is_seadex_match(&result.info_hash, ctx.seadex_hashes) {
                tracing::debug!(
                    "seadex: bypassing heuristic filters for SeaDex-best release title={:?} hash={}",
                    result.title,
                    result.info_hash
                );
                MatchProvenance::seadex(ctx.phase)
            } else {
                if !canonical_owner_supports_release(
                    &result.title,
                    ctx.canonical_owner_aliases,
                    ctx.target,
                ) {
                    rejected_here.insert(dedupe_key);
                    ctx.skipped(&result, PackReason::Identity);
                    continue;
                }
                match classify_match(
                    &result.title,
                    ctx.aliases,
                    ctx.sibling_precompute,
                    ctx.target,
                    ctx.expected_season,
                    ctx.batch_episode_match && result.is_batch,
                    ctx.absolute_offset,
                ) {
                    Some(m) if ctx.require_verbatim && m.kind == MatchKind::Fuzzy => {
                        ctx.skipped(&result, PackReason::Identity);
                        ctx.note_rejected(&result.title);
                        rejected_here.insert(dedupe_key);
                        continue;
                    }
                    Some(m)
                        if ctx.require_verbatim
                            && m.kind == MatchKind::Verbatim
                            && aliases::names_more_than_the_series(&result.title, ctx.aliases) =>
                    {
                        ctx.skipped(&result, PackReason::Identity);
                        ctx.note_rejected(&result.title);
                        rejected_here.insert(dedupe_key);
                        continue;
                    }
                    Some(m) => m.into_provenance(ctx.phase),
                    None => {
                        ctx.skipped(&result, PackReason::Identity);
                        continue;
                    }
                }
            };
            // Only an accepted candidate counts as seen: a release a later
            // pass can admit (an alternate title in the extended pass) must
            // not be shadowed by its rejection here.
            seen.insert(dedupe_key);
            result.match_provenance = Some(provenance);
            candidates.push(result);
        }
    }

    // Known hashes still deduplicate across direct and indexed results.
    for mut result in indexer_releases.into_iter().map(|r| r.into_search_result()) {
        if ctx
            .availability
            .is_some_and(|policy| !policy.allows_result(&result))
        {
            ctx.skipped(&result, PackReason::Availability);
            continue;
        }
        let dedupe_key = listing_key(&result);
        if seen.contains(&dedupe_key) || rejected_here.contains(&dedupe_key) {
            continue;
        }
        if !passes_presearch_requirements(&result, ctx.minimum_resolution, None) {
            ctx.skipped(&result, PackReason::Minimum);
            continue;
        }
        if !ctx.require_verbatim && !ctx.allow_batch && result.is_batch {
            continue;
        }
        if let Some(provenance) = ctx.deferred_pack(&result) {
            seen.insert(dedupe_key);
            result.match_provenance = Some(provenance);
            candidates.push(result);
            continue;
        }
        let reviewed = match ctx.apply_source(&mut result).await {
            Ok(value) => value,
            Err(reason) => {
                ctx.skipped(&result, PackReason::mapping(&reason));
                ctx.holds
                    .lock()
                    .unwrap()
                    .record("Automatic grab held", reason, &result.title);
                continue;
            }
        };
        if !passes_presearch_requirements(&result, ctx.minimum_resolution, ctx.eligible) {
            continue;
        }
        if !ctx.allow_batch && result.is_batch {
            continue;
        }
        if !reviewed && ctx.reject_specials && media::is_special_release(&result.title) {
            tracing::debug!("auto-search: skipping special release {:?}", result.title);
            rejected_here.insert(dedupe_key);
            ctx.skipped(&result, PackReason::Identity);
            continue;
        }
        let provenance = if reviewed {
            ctx.source_provenance(&result)
        } else if is_seadex_match(&result.info_hash, ctx.seadex_hashes) {
            MatchProvenance::seadex(ctx.phase)
        } else {
            if !canonical_owner_supports_release(
                &result.title,
                ctx.canonical_owner_aliases,
                ctx.target,
            ) {
                rejected_here.insert(dedupe_key);
                ctx.skipped(&result, PackReason::Identity);
                continue;
            }
            match classify_match(
                &result.title,
                ctx.aliases,
                ctx.sibling_precompute,
                ctx.target,
                ctx.expected_season,
                ctx.batch_episode_match && result.is_batch,
                ctx.absolute_offset,
            ) {
                Some(m) if ctx.require_verbatim && m.kind == MatchKind::Fuzzy => {
                    ctx.skipped(&result, PackReason::Identity);
                    ctx.note_rejected(&result.title);
                    rejected_here.insert(dedupe_key);
                    continue;
                }
                Some(m)
                    if ctx.require_verbatim
                        && m.kind == MatchKind::Verbatim
                        && aliases::names_more_than_the_series(&result.title, ctx.aliases) =>
                {
                    ctx.skipped(&result, PackReason::Identity);
                    ctx.note_rejected(&result.title);
                    rejected_here.insert(dedupe_key);
                    continue;
                }
                Some(m) => m.into_provenance(ctx.phase),
                None => {
                    ctx.skipped(&result, PackReason::Identity);
                    continue;
                }
            }
        };
        // Only an accepted candidate counts as seen: a release a later
        // pass can admit (an alternate title in the extended pass) must
        // not be shadowed by its rejection here.
        seen.insert(dedupe_key);
        result.match_provenance = Some(provenance);
        candidates.push(result);
    }
}

/// Run queries for interactive search with relaxed matching.
/// Uses relaxed alias matching (0.5 threshold) but still filters by season
/// and episode to avoid showing results from wrong seasons. Allows batch
/// results so users can see and pick them.
async fn run_queries_interactive(
    queries: &[String],
    ctx: InteractiveQueryCtx<'_>,
    seen: &mut HashSet<String>,
    candidates: &mut Vec<SearchResult>,
) {
    let opts_list: Vec<SearchOptions> = ctx
        .categories
        .iter()
        .flat_map(|category| {
            queries.iter().map(move |query| SearchOptions {
                query: query.clone(),
                category: category.clone(),
                filter: "0".to_string(),
                user: ctx.restrict_user.to_string(),
                preferred_groups: ctx.preferred_groups.to_vec(),
                preferred_resolution: ctx.preferred_resolution.to_string(),
                prefer_subs: true,
                prefer_revisions: ctx.prefer_revisions,
            })
        })
        .collect();

    let responses: Vec<_> = stream::iter(opts_list)
        .map(|opts| async move { nyaa::search(&opts, 1).await })
        .buffer_unordered(nyaa::NYAA_BUFFER)
        .collect()
        .await;

    // Fan out to configured torznab/newznab indexers in parallel with
    // the Nyaa stream. Empty `ctx.indexers` skips the pass entirely;
    // users without indexer rows configured see Nyaa-only results,
    // identical to v1.4 behavior. Helper is named so it can be
    // tested in isolation against a wiremock'd torznab/newznab.
    let indexer_responses: Vec<SearchResult> =
        fan_out_indexers_for_interactive(queries, ctx.indexers, ctx.indexer_categories).await;

    for resp in responses {
        let results = match resp {
            Ok(v) => v.results,
            Err(_) => continue,
        };
        for result in results {
            apply_interactive_filter_and_push(result, &ctx, seen, candidates);
        }
    }

    // Run torznab/newznab indexer results through the same relaxed-
    // alias / season / episode gate as Nyaa results. Dedup-key collision
    // (same infohash returned by both Nyaa and a torznab Prowlarr
    // mirror) takes the first-seen — Nyaa wins because it ran first
    // above, which is fine: per-component scoring is identical.
    for result in indexer_responses {
        apply_interactive_filter_and_push(result, &ctx, seen, candidates);
    }
}

/// Fan out interactive-search queries to configured torznab/newznab
/// indexers, dedup the resulting Releases (cross-indexer + cross-
/// query), and convert each survivor to the `SearchResult` shape so
/// the caller can run the same relaxed-alias / season / episode gate
/// it runs over Nyaa results. Empty `indexers` returns an empty Vec
/// without firing any HTTP — preserves the v1.4 Nyaa-only baseline
/// for users who haven't configured any torznab/newznab rows.
///
/// Pulled out of `run_queries_interactive` so the indexer-side of
/// the bug fix can be tested directly against a wiremock without
/// also having to mock Nyaa. The auto-search path's `run_queries`
/// has the same shape inline; deduping the two would require
/// threading a `seen` HashSet through, and the savings aren't worth
/// the indirection.
async fn fan_out_indexers_for_interactive(
    queries: &[String],
    indexers: &[std::sync::Arc<dyn crate::services::indexers::Indexer>],
    indexer_categories: &[i32],
) -> Vec<SearchResult> {
    if indexers.is_empty() {
        return Vec::new();
    }
    let outcome_streams: Vec<_> = stream::iter(queries.iter().cloned())
        .map(|query| async move {
            let search_query = crate::services::indexers::SearchQuery {
                q: query.clone(),
                categories: indexer_categories.to_vec(),
                limit: None,
                offset: None,
            };
            crate::services::indexers::fan_out_search(indexers, &search_query).await
        })
        .buffer_unordered(nyaa::NYAA_BUFFER)
        .collect()
        .await;
    let mut releases: Vec<crate::services::indexers::Release> = Vec::new();
    for outcomes in outcome_streams {
        for outcome in outcomes {
            match outcome.result {
                Ok(rs) => releases.extend(rs),
                Err(e) => {
                    tracing::debug!(
                        "interactive indexer fan-out failed for indexer #{} ({}): {}",
                        outcome.indexer_id,
                        outcome.indexer_name,
                        e
                    );
                }
            }
        }
    }
    crate::services::indexers::dedup_for_auto_search(releases)
        .into_iter()
        .map(|r| r.into_search_result())
        .collect()
}

/// Per-result interactive filter. Pulled out of `run_queries_interactive`
/// so both the Nyaa loop and the indexer-fan-out loop apply the
/// same relaxed-alias / sibling-rejection / season / episode gate
/// without code duplication.
pub(crate) fn canonical_owner_supports_release(
    title: &str,
    aliases: &[String],
    target: &SearchTarget,
) -> bool {
    !matches!(target, SearchTarget::Episode(_))
        || aliases.is_empty()
        || !TitleNumberEvidence::new(title)
            .filter_aliases(aliases)
            .is_empty()
}

fn apply_interactive_filter_and_push(
    mut result: SearchResult,
    ctx: &InteractiveQueryCtx<'_>,
    seen: &mut HashSet<String>,
    candidates: &mut Vec<SearchResult>,
) {
    // Dedup is namespaced by source: Nyaa-direct results dedup
    // against each other (Nyaa returns the same release across
    // multiple alias-query passes), and indexer results dedup
    // per-indexer (`<id>:<hash>`). A release that surfaces from
    // BOTH Nyaa and an indexer (e.g. a Prowlarr Nyaa-mirror, or a
    // tracker that re-uploads public releases) shows up as TWO
    // rows — once attributed to Nyaa, once to the indexer — so the
    // user can pick a preferred tracker.
    //
    // This implements the "interactive search policy (decision
    // #3)" called out in `services::indexers::dedup_for_auto_search`'s
    // doc comment: per-(indexer, infohash) rows so the user has
    // actual attribution to pick from. The pre-fix dedup keyed
    // only on `info_hash`, which silently collapsed indexer rows
    // into their Nyaa twin and made the new Indexer column always
    // read "Nyaa" for any release Nyaa also carried — exactly the
    // symptom that surfaced post-rollout when nekoBT searches
    // returned successful responses but the modal showed no
    // nekoBT-attributed rows.
    let source_tag = match result.indexer_id {
        Some(id) => id.to_string(),
        None => "nyaa".to_string(),
    };
    let dedupe_key = if !result.info_hash.is_empty() {
        format!("{source_tag}:{}", result.info_hash)
    } else {
        format!("{source_tag}:{}", result.title.to_lowercase())
    };
    if !seen.insert(dedupe_key) {
        return;
    }
    // SeaDex trusts its AniList-ID-based curation over any title
    // heuristic. If this hash is in the set, skip all alias / season /
    // episode checks below — the unconditional `season_mismatch` in
    // particular drops releases like smol's `Monogatari (Season 9)`
    // for a Kizumonogatari Part 2 target, even though SeaDex has
    // already confirmed the AniList ID match.
    if is_seadex_match(&result.info_hash, ctx.seadex_hashes) {
        tracing::debug!(
            "seadex: bypassing heuristic filters for SeaDex-best release title={:?} hash={}",
            result.title,
            result.info_hash
        );
        result.match_provenance = Some(MatchProvenance::seadex(ctx.phase));
        candidates.push(result);
        return;
    }
    if !canonical_owner_supports_release(&result.title, ctx.canonical_owner_aliases, ctx.target) {
        return;
    }
    // Relaxed alias matching: lower threshold than auto search. The
    // fuzzy half scores distinctive tokens only (#219) so a "The
    // Animation" release can't ride in on the format words alone.
    let normalized_title = normalize_title(&result.title);
    let title_tokens = token_set(&normalized_title);
    // Relaxed alias matching: lower threshold than auto search and no
    // surplus budget, so users see a broader set of candidates to pick
    // from. The fuzzy half scores distinctive tokens only (#219).
    let Some(alias_match) = aliases::best_alias_match(
        &normalized_title,
        &title_tokens,
        ctx.aliases,
        aliases::RELAXED_ALIAS_POLICY,
    ) else {
        return;
    };
    // Sibling rejection: same sequel/prequel guard as the auto path —
    // a release that matches a sibling more tightly than us is almost
    // certainly for the sibling.
    if sibling_match_rejects(&normalized_title, &title_tokens, ctx.sibling_precompute) {
        return;
    }
    // Season check: reject results clearly from a different season
    if season_mismatch(&result.title, ctx.expected_season) {
        return;
    }
    // Episode check for single-episode targets (allow batches through).
    // #30 — A release passes if its parsed number matches either the
    // relative target (AL's per-cour numbering) OR the absolute number
    // `target + absolute_offset` (what SubsPlease-style TV releases use
    // for sequel cours, e.g. JJK S3 E9 shipped as "Jujutsu Kaisen -
    // 56" with offset 47). When offset is 0 this collapses to the
    // legacy strict-relative behavior.
    if let SearchTarget::Episode(target_ep) = ctx.target
        && !result.is_batch
    {
        let parsed = parse_release_numbers(&result.title);
        if !parsed.is_empty() && !episode_match(&parsed, *target_ep, ctx.absolute_offset) {
            return;
        }
    }
    result.match_provenance = Some(alias_match.into_provenance(ctx.phase));
    candidates.push(result);
}

/// #30 — Episode-filter acceptance check. A release's parsed episode
/// numbers match the target when they carry either the relative target
/// number (AL's own per-cour numbering) or the absolute number derived
/// by adding the cumulative prior-cour episode count. `offset == 0`
/// reduces to the strict-relative path used for first-season entries
/// and for series whose relation cache hasn't populated yet.
pub(super) fn episode_match(parsed: &HashSet<i32>, target_ep: i32, absolute_offset: i32) -> bool {
    if parsed.contains(&target_ep) {
        return true;
    }
    if absolute_offset > 0 {
        let absolute = target_ep.saturating_add(absolute_offset);
        if parsed.contains(&absolute) {
            return true;
        }
    }
    false
}

/// Build group-prefixed queries for the fallback search.
/// e.g. "SubsPlease Jujutsu Kaisen - 01", "SubsPlease Jujutsu Kaisen 01"
fn build_group_queries(
    detail: &AnimeDetail,
    target: &SearchTarget,
    preferred_groups: &[String],
    alternate_titles: &[String],
) -> Vec<String> {
    // Skip `collect_aliases_with_variants` here — that helper also
    // builds the combined own+variant list (for `matches_target`'s
    // alias pool), which `build_group_queries` never consumes. Fetch
    // the two pieces we actually need directly and leave the combined
    // allocation to the call sites that use it.
    let canonical_aliases = if alternate_titles.is_empty() {
        collect_aliases(detail)
    } else {
        dedupe_strings([collect_aliases(detail), alternate_titles.to_vec()].concat())
    };
    let variant_aliases = sequel_variant_aliases(&canonical_aliases);
    let mut queries = Vec::new();

    for group in preferred_groups {
        for alias in &canonical_aliases {
            match target {
                SearchTarget::Single => {
                    queries.push(format!("{} {}", group, alias));
                }
                SearchTarget::Episode(ep) => {
                    queries.push(format!("{} {} - {:02}", group, alias, ep));
                    queries.push(format!("{} {} {:02}", group, alias, ep));
                }
            }
        }
        // Variants run collapsed: one query per (group × variant). Every
        // Nyaa query is a sequential HTTP round-trip, and the two-form
        // fan-out on canonical aliases already covers the hyphen vs
        // bare-number convention; variants emit the zero-padded form
        // only because it's the most common release-group shape.
        for variant in &variant_aliases {
            match target {
                SearchTarget::Single => {
                    queries.push(format!("{} {}", group, variant));
                }
                SearchTarget::Episode(ep) => {
                    queries.push(format!("{} {} {:02}", group, variant, ep));
                }
            }
        }
    }

    dedupe_strings(queries)
}

/// Resolve the best-available classification for an on-disk episode. Public
/// so RSS upgrade detection can use the same hydration order.
pub fn resolve_existing_classification(
    file: &media::EpisodeFile,
    tag: Option<&crate::models::episode_tags::EpisodeQualityTag>,
) -> ClassificationResult {
    if let Some(tag) = tag {
        if !tag.source.is_empty() || !tag.resolution.is_empty() {
            return source::classification_from_stored_full(
                &tag.source,
                &tag.resolution,
                tag.is_remux,
                tag.is_bdmv,
                source::WebKind::from_str(&tag.web_kind),
                tag.classification_confidence,
                tag.needs_review,
            );
        }
        if !tag.release_title.is_empty() {
            return source::classify_release_sync(&tag.release_title, None);
        }
    }
    // No usable tag — fall back to the on-disk filename + parsed quality.
    source::classify_release_sync(&file.filename, Some(&file.quality))
}

pub fn target_label(target: &SearchTarget) -> String {
    match target {
        SearchTarget::Single => "Single".to_string(),
        SearchTarget::Episode(ep) => format!("Episode {}", ep),
    }
}

/// Per-series search context resolved from the `series` row (with
/// fallbacks to global `config` defaults for the user-controlled
/// overrides). One DB hit per entry-point call for the series row
/// plus one extra when `absolute_offset > 0` to walk the franchise
/// root titles.
struct SeriesSearchCtx {
    /// #23 — Extra tokens appended verbatim to every Nyaa query after
    /// the title aliases. Empty means no extra tokens.
    custom_tokens: String,
    /// #23 — Nyaa uploader name (`?u=<name>`) server-side filter.
    /// Empty means no restriction.
    restrict_user: String,
    /// From `config.proper_policy`; see `AutoQueryCtx::prefer_revisions`.
    prefer_revisions: bool,
    /// #30 — Cumulative TV-cour episode count for the entry's PREQUEL
    /// chain. Zero for first-season entries and for series whose
    /// relation cache hasn't populated yet. Used by the episode filter
    /// to accept absolute-numbered Nyaa releases against a
    /// relative-numbered AL target.
    absolute_offset: i32,
    /// #30 — Titles of every TV-format ancestor on the PREQUEL chain.
    /// Used to build queries like `Jujutsu Kaisen 56` that a Nyaa text
    /// search will actually match against a SubsPlease-shaped release
    /// title. The cour-specific AL titles (e.g. "JUJUTSU KAISEN Season
    /// 3: The Culling Game Part 1", "Jujutsu Kaisen: Shimetsu Kaiyuu
    /// Zenpen") don't appear in SubsPlease release names, so without
    /// these franchise-root titles the absolute-numbered release is
    /// never in the candidate pool — loosening the filter alone is
    /// not enough. Empty for first-season entries.
    franchise_aliases: Vec<String>,
    /// The user's alternate titles for the series (one per line on the
    /// series page). First-class aliases: they drive the primary
    /// queries and count as an exact match at the title gate, the same
    /// as the AniList titles. Read off the series row here rather than
    /// the metadata detail so a title added a minute ago counts on the
    /// next search, cache or no cache.
    alternate_titles: Vec<String>,
}

/// Resolve per-series search overrides + the cumulative-prior-episodes
/// offset, falling back to global defaults from `config`. Per-series
/// user overrides (`#23`) win when non-empty; the `#30` offset and
/// franchise aliases have no global default (both are derived from
/// the per-series relation cache).
async fn resolve_search_overrides(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
) -> SeriesSearchCtx {
    let row = crate::models::series::get_by_anilist_id(db, detail.id)
        .await
        .ok()
        .flatten();
    match row {
        Some(s) => resolve_search_overrides_from_row_async(db, &s, config).await,
        None => SeriesSearchCtx {
            custom_tokens: config.default_custom_query_tokens.clone(),
            restrict_user: config.default_restrict_to_uploader.clone(),
            prefer_revisions: crate::services::source::ProperPolicy::from_str(
                &config.proper_policy,
            )
            .prefers_revisions(),
            // No series row means the entry isn't in the library yet;
            // no relation cache to pull an offset from, so the filter
            // stays strict-relative. This only affects provisional
            // Sonarr-shim searches for unadded series.
            absolute_offset: 0,
            franchise_aliases: Vec::new(),
            alternate_titles: Vec::new(),
        },
    }
}

/// Nyaa categories for one series, or none at all when the built-in
/// Nyaa search is switched off on its Indexers-tab card. An empty list
/// builds no Nyaa queries, so every collector then runs on the
/// configured indexers alone; the fan-out and merge need no other
/// change.
fn nyaa_search_categories(config: &Config, format: &str) -> Vec<String> {
    if !config.nyaa_enabled {
        return Vec::new();
    }
    quality::nyaa_categories_for_format(format, allows_non_english(config))
}

/// Configured subtitle requirements may need releases outside Nyaa's
/// English-only category. Legacy categories remain unchanged otherwise.
pub fn allows_non_english(config: &Config) -> bool {
    config.allow_non_english
        || config
            .required_audio_languages
            .split(',')
            .filter_map(crate::services::media_info::normalize_language)
            .any(|language| language != "en")
        || (config.media_requirements_enabled
            && (config.minimum_subtitle_check || config.target_subtitle_check)
            && config
                .required_subtitle_languages
                .split(',')
                .filter_map(crate::services::media_info::normalize_language)
                .any(|language| language != "en"))
}

/// Async entry-point variant — hits the DB for franchise aliases when
/// the series has a non-zero offset. The sync test variant below is
/// kept for unit tests that don't need the alias lookup.
async fn resolve_search_overrides_from_row_async(
    db: &SqlitePool,
    series: &crate::models::series::Series,
    config: &Config,
) -> SeriesSearchCtx {
    let mut ctx = resolve_search_overrides_from_row(series, config);
    if ctx.absolute_offset > 0 && series.anilist_id != 0 {
        // #206 — When the offset came from an anime-relations rule the
        // rule names the entry whose title absolute-numbered releases
        // carry, which is not always the PREQUEL-chain root. Its titles
        // come from the provider cache (the metadata refresh hydrates
        // them); an uncached source falls back to the walk so this is
        // never worse than before.
        let mut aliases = Vec::new();
        if let Some(rule) =
            crate::services::anime_relations::offset_for(series.anilist_id, series.mal_id)
        {
            aliases = crate::services::anime_relations::source_titles(db, &rule).await;
        }
        if aliases.is_empty() {
            aliases =
                crate::models::local_metadata::resolve_franchise_aliases(db, series.anilist_id)
                    .await;
        }
        ctx.franchise_aliases = aliases;
    }
    ctx
}

fn resolve_search_overrides_from_row(
    series: &crate::models::series::Series,
    config: &Config,
) -> SeriesSearchCtx {
    let custom_tokens = if series.custom_query_tokens.is_empty() {
        config.default_custom_query_tokens.clone()
    } else {
        series.custom_query_tokens.clone()
    };
    let restrict_user = if series.restrict_to_uploader.is_empty() {
        config.default_restrict_to_uploader.clone()
    } else {
        series.restrict_to_uploader.clone()
    };
    SeriesSearchCtx {
        custom_tokens,
        restrict_user,
        prefer_revisions: crate::services::source::ProperPolicy::from_str(&config.proper_policy)
            .prefers_revisions(),
        absolute_offset: series.cumulative_prior_episodes.max(0),
        // Left empty in the sync variant — callers that need them use
        // the async variant. Tests pin the sync variant's behavior on
        // the other fields only.
        franchise_aliases: Vec::new(),
        alternate_titles: series.alternate_title_list(),
    }
}

/// Fold the series' alternate titles into both alias lists: the
/// combined list the title gate matches against and the canonical list
/// the queries are built from.
fn add_alternate_aliases(
    aliases: Vec<String>,
    canonical: Vec<String>,
    variants: Vec<String>,
    alternate_titles: &[String],
) -> (Vec<String>, Vec<String>, Vec<String>) {
    if alternate_titles.is_empty() {
        return (aliases, canonical, variants);
    }
    let alternate_variants = sequel_variant_aliases(alternate_titles);
    (
        dedupe_strings(
            [
                aliases,
                alternate_titles.to_vec(),
                alternate_variants.clone(),
            ]
            .concat(),
        ),
        dedupe_strings([canonical, alternate_titles.to_vec()].concat()),
        dedupe_strings([variants, alternate_variants].concat()),
    )
}

/// #23 — Append user-supplied custom query tokens to every query in
/// the list. Empty tokens is a no-op so the common path stays
/// allocation-free. Tokens are appended verbatim — users can pass any
/// Nyaa query syntax (quoted phrases, minus-prefix exclusions, etc.)
/// that `build_queries_from_aliases` didn't generate.
fn append_custom_tokens(queries: Vec<String>, tokens: &str) -> Vec<String> {
    let trimmed = tokens.trim();
    if trimmed.is_empty() {
        return queries;
    }
    queries
        .into_iter()
        .map(|q| format!("{} {}", q, trimmed))
        .collect()
}

/// Build the Nyaa text-query variants for each alias. The full sweep
/// emits four variants per alias for Episode targets (`title 9`,
/// `title - 09`, `title 09`, `"title" 09`) to cover punctuation and
/// padding conventions across uploaders, plus two variants for Single
/// targets (bare + phrase-match).
///
/// #23 follow-up — When a Nyaa uploader restriction (`?u=<name>`) is
/// active those variants collapse to the same token set against a
/// single uploader's catalog: Nyaa's tokenizer ignores punctuation,
/// and the phrase-match variant narrows a result set that's already
/// narrowed by the server-side user filter. Running all four in
/// sequence burned 15–25s per sweep for no additional coverage.
/// `collapsed = true` emits a single canonical variant per alias —
/// the zero-padded episode form (`title 09`) for Episode targets, the
/// bare alias for Single targets — cutting the per-alias query count
/// 4→1 (Episode) and 2→1 (Single).
/// Compute canonical aliases, variant aliases, and the combined match
/// list for a detail. The canonical aliases run through the full query
/// fan-out (`build_queries_from_aliases` with the call-site's `collapsed`
/// flag); the variants run through a single-query collapsed path to keep
/// the per-sweep Nyaa HTTP round-trip count bounded — each query is a
/// sequential network hit inside `run_queries`, so a 6-extra-aliases ×
/// 4-queries-per-alias fan-out doubled the end-to-end search latency
/// visibly in the wild (issue #84 follow-up).
fn collect_aliases_with_variants(detail: &AnimeDetail) -> (Vec<String>, Vec<String>, Vec<String>) {
    let canonical = collect_aliases(detail);
    let synonyms = collect_synonym_aliases(detail);
    let synonym_variants = sequel_variant_aliases(&synonyms);
    // Supplemental names use one query each, rather than the canonical
    // four-query fan-out. Provider synonym lists can be long: bound the
    // extra query forms while retaining every full name for matching.
    const MAX_SYNONYM_QUERY_FORMS: usize = 8;
    let mut seen: HashSet<String> = canonical.iter().map(|s| normalize_title(s)).collect();
    let synonym_queries: Vec<String> = synonyms
        .iter()
        .chain(synonym_variants.iter())
        .filter(|s| seen.insert(normalize_title(s)))
        .take(MAX_SYNONYM_QUERY_FORMS)
        .cloned()
        .collect();
    let variants = dedupe_strings([sequel_variant_aliases(&canonical), synonym_queries].concat());
    let combined = dedupe_strings(
        [
            canonical.clone(),
            variants.clone(),
            synonyms,
            synonym_variants,
        ]
        .concat(),
    );
    (combined, canonical, variants)
}

/// Build the per-sweep query list — canonical aliases at full fan-out,
/// variants collapsed to one query each. See the docstring on
/// `collect_aliases_with_variants` for the latency rationale.
fn build_queries_mixed(
    canonical: &[String],
    variants: &[String],
    target: &SearchTarget,
    collapsed: bool,
) -> Vec<String> {
    let mut queries = build_queries_from_aliases(canonical, target, collapsed);
    if !variants.is_empty() {
        queries.extend(build_queries_from_aliases(variants, target, true));
    }
    // Some indexers distinguish spellings the local matcher treats as
    // equivalent. Send one compact probe per spelling without changing
    // the aliases that can establish a release's identity.
    const MAX_APOSTROPHE_FREE_FORMS: usize = 3;
    let apostrophe_free: Vec<_> = dedupe_strings(
        canonical
            .iter()
            .chain(variants)
            .filter_map(|title| aliases::title_without_apostrophes(title))
            .collect(),
    )
    .into_iter()
    .take(MAX_APOSTROPHE_FREE_FORMS)
    .collect();
    queries.extend(build_queries_from_aliases(&apostrophe_free, target, true));
    dedupe_strings(queries)
}

// Indexers can treat a bare episode and SxxExx as unrelated tokens. These
// probes never add match aliases or override the provider's episode mapping.
fn retry_indexer_queries(detail: &AnimeDetail, target: &SearchTarget, season: i32) -> Vec<String> {
    let SearchTarget::Episode(ep) = *target else {
        return Vec::new();
    };
    if ep <= 0
        || !(media::is_tv_format(&detail.format)
            || detail.format == "ONA" && detail.episodes != Some(1))
    {
        return Vec::new();
    }
    let season = season.max(1);
    dedupe_strings(
        collect_aliases(detail)
            .into_iter()
            .map(|name| aliases::title_without_apostrophes(&name).unwrap_or(name))
            .map(|name| format!("{name} S{season:02}E{ep:02}"))
            .collect(),
    )
    .into_iter()
    .take(2)
    .collect()
}

fn build_queries_from_aliases(
    aliases: &[String],
    target: &SearchTarget,
    collapsed: bool,
) -> Vec<String> {
    let mut queries = Vec::new();

    for alias in aliases {
        match target {
            SearchTarget::Single => {
                queries.push(alias.clone());
                if !collapsed {
                    queries.push(format!("\"{}\"", alias));
                }
            }
            SearchTarget::Episode(ep) => {
                if collapsed {
                    queries.push(format!("{} {:02}", alias, ep));
                } else {
                    queries.push(format!("{} {}", alias, ep));
                    queries.push(format!("{} - {:02}", alias, ep));
                    queries.push(format!("{} {:02}", alias, ep));
                    queries.push(format!("\"{}\" {:02}", alias, ep));
                }
            }
        }
    }

    dedupe_strings(queries)
}

const SOURCE_ROOT_PACK_ALIAS_CAP: usize = 2;

/// Two canonical root aliases, with one bare and one BD query each. Full
/// source proof and ordinary eligibility remain mandatory after discovery.
fn source_root_pack_queries(aliases: &[String]) -> Vec<String> {
    dedupe_strings(aliases.to_vec())
        .into_iter()
        .take(SOURCE_ROOT_PACK_ALIAS_CAP)
        .flat_map(|alias| [alias.clone(), format!("{alias} BD")])
        .collect()
}

/// Human-readable short label for a series, used in SeaDex lookup log
/// rows. Prefers the English title and falls back to romaji so users
/// browsing the Log Viewer see the same title the Auto Search banner
/// uses.
fn display_title(detail: &AnimeDetail) -> &str {
    if !detail.title_english.is_empty() {
        &detail.title_english
    } else {
        &detail.title_romaji
    }
}

/// Map the config's resolution preference to the bare-number string form that
/// Nyaa search options expect ("480", "720", "1080", "2160").
fn preferred_resolution_search_value(config: &Config) -> String {
    match Resolution::from_str(if config.media_requirements_enabled {
        &config.target_resolution
    } else {
        &config.preferred_resolution
    }) {
        Resolution::R480p => "480".to_string(),
        Resolution::R576p => "576".to_string(),
        Resolution::R720p => "720".to_string(),
        Resolution::R1080p => "1080".to_string(),
        Resolution::R2160p => "2160".to_string(),
        Resolution::Unknown => "1080".to_string(),
    }
}

fn passes_presearch_requirements(
    result: &SearchResult,
    minimum: Option<Resolution>,
    eligible: Option<CandidateFilter<'_>>,
) -> bool {
    if minimum.is_none() && eligible.is_none() {
        return true;
    }
    let classification = source::classify_release_sync(&result.title, Some(&result.resolution));
    // Unknown labels may be resolved by the full classifier later. Known
    // ineligible claims must not suppress the extended-alias fallback.
    (classification.resolution == Resolution::Unknown
        || minimum.is_none_or(|minimum| classification.resolution.rank() >= minimum.rank()))
        && eligible.is_none_or(|filter| filter(result, &classification))
}

pub(crate) fn requirements_resolution_priority(cfg: &Config, resolution: &str) -> (i32, i32) {
    let target = Resolution::from_str(&cfg.target_resolution).rank();
    let incoming = Resolution::from_str(resolution).rank();
    if incoming >= target {
        (0, i32::from(incoming - target))
    } else {
        (1, i32::from(target - incoming))
    }
}

fn sort_automatic_candidates(scored: &mut [SearchResult], cfg: &Config) {
    scored.sort_by(|a, b| {
        let preference = if cfg.media_requirements_enabled {
            requirements_resolution_priority(cfg, &a.resolution)
                .cmp(&requirements_resolution_priority(cfg, &b.resolution))
        } else {
            std::cmp::Ordering::Equal
        };
        preference
            .then(b.score.cmp(&a.score))
            .then(b.seeders.cmp(&a.seeders))
    });
}

/// Numbers that look like episode numbers but are actually technical metadata.
#[cfg(test)]
mod tests {
    use super::*;

    // ── fan_out_indexers_for_interactive ─────────────────────────────
    //
    // Regression coverage for the interactive-search bug where torznab/
    // newznab indexers were wired up correctly for auto-search and RSS
    // but completely skipped on the per-episode interactive picker.
    // `find_all_for_target` didn't accept an indexer cache and
    // `run_queries_interactive` didn't fan out — every result came
    // straight from Nyaa and the user saw no nekoBT hits even when
    // logs proved the indexer WAS being queried (by auto-search /
    // RSS, on a separate code path). These tests pin the helper that
    // closed the gap.

    /// Empty indexer slice = no-op + no HTTP. Preserves the v1.4
    /// Nyaa-only baseline for users who haven't configured any
    /// torznab/newznab rows. Without this guard, every interactive
    /// search would pay a futures-iter setup cost and the bug-fix
    /// would have landed as a regression for the majority of users.
    #[tokio::test]
    async fn fan_out_skips_when_no_indexers_configured() {
        let result = fan_out_indexers_for_interactive(
            &["any query".to_string()],
            &[], // no indexers configured,
            &[],
        )
        .await;
        assert!(
            result.is_empty(),
            "empty indexer slice must short-circuit to an empty Vec without firing any HTTP"
        );
    }

    /// Torznab indexer end-to-end: configure a wiremock'd torznab
    /// indexer, call the helper, assert that the resulting
    /// SearchResult carries the indexer's name (so the UI's
    /// "Indexer" column attributes it correctly).
    /// #219 follow-up: an adult title asks the indexer for the XXX
    /// parent category alongside anime, because Prowlarr and Jackett
    /// file sukebei there and a 5070-only request returns nothing.
    /// The mock only answers a request whose `cat` is exactly
    /// `5070,6000`, so a regression to the anime-only default fails
    /// the count.
    #[tokio::test]
    async fn fan_out_asks_for_the_adult_category_when_requested() {
        use crate::services::indexers::torznab::TorznabIndexer;
        use std::sync::Arc;
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api"))
            .and(query_param("cat", "5070,6000"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
<channel>
<item>
  <title>[sukebei] Adult Show - 01</title>
  <guid>g-adult</guid>
  <enclosure url="http://server/dl/adult" length="1000000000" type="application/x-bittorrent"/>
  <torznab:attr name="seeders" value="3"/>
  <torznab:attr name="leechers" value="0"/>
  <torznab:attr name="infohash" value="ABCDEF1234567890"/>
  <torznab:attr name="category" value="6070"/>
</item>
</channel>
</rss>"#,
            ))
            .expect(1)
            .mount(&server)
            .await;

        let row = crate::models::indexers::Indexer {
            id: 8,
            name: "sukebei-via-prowlarr".to_string(),
            kind: crate::models::indexers::KIND_TORZNAB.to_string(),
            url: format!("{}/api", server.uri()),
            api_key: "k".to_string(),
            priority: 25,
            enabled: true,
            is_private_tracker: false,
            seed_ratio: None,
            seed_time_minutes: None,
            min_seeders: 0,
            request_timeout_secs: Some(5),
            download_client_id: None,
            rss_enabled: false,
            rss_last_polled_at: None,
            rss_last_poll_error: String::new(),
            rss_last_item_count: 0,
            categories: String::new(),
            caps_json: String::new(),
            caps_refreshed_at: None,
            created_at: 0,
            updated_at: 0,
        };
        let indexer = TorznabIndexer::from_row_arc(&row).expect("indexer must build");
        let indexers: Vec<Arc<dyn crate::services::indexers::Indexer>> = vec![indexer];

        let categories = crate::services::indexers::search_categories("OVA", true);
        let results =
            fan_out_indexers_for_interactive(&["Adult Show".to_string()], &indexers, &categories)
                .await;
        assert_eq!(results.len(), 1, "the XXX-tagged release comes back");
        assert_eq!(results[0].title, "[sukebei] Adult Show - 01");
    }

    #[tokio::test]
    async fn fan_out_torznab_indexer_results_carry_indexer_name() {
        use crate::services::indexers::torznab::TorznabIndexer;
        use std::sync::Arc;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
<channel>
<item>
  <title>[nekoBT] Test Show - 01</title>
  <guid>g1</guid>
  <enclosure url="http://server/dl/abc" length="1000000000" type="application/x-bittorrent"/>
  <torznab:attr name="seeders" value="42"/>
  <torznab:attr name="leechers" value="0"/>
  <torznab:attr name="infohash" value="ABCDEF1234567890"/>
</item>
</channel>
</rss>"#,
            ))
            .mount(&server)
            .await;

        let row = crate::models::indexers::Indexer {
            id: 7,
            name: "nekoBT".to_string(),
            kind: crate::models::indexers::KIND_TORZNAB.to_string(),
            url: format!("{}/api", server.uri()),
            api_key: "k".to_string(),
            priority: 25,
            enabled: true,
            is_private_tracker: false,
            seed_ratio: None,
            seed_time_minutes: None,
            min_seeders: 0,
            request_timeout_secs: Some(5),
            download_client_id: None,
            rss_enabled: false,
            rss_last_polled_at: None,
            rss_last_poll_error: String::new(),
            rss_last_item_count: 0,
            categories: String::new(),
            caps_json: String::new(),
            caps_refreshed_at: None,
            created_at: 0,
            updated_at: 0,
        };
        let indexer = TorznabIndexer::from_row_arc(&row).expect("indexer must build");
        let indexers: Vec<Arc<dyn crate::services::indexers::Indexer>> = vec![indexer];

        let results =
            fan_out_indexers_for_interactive(&["Test Show".to_string()], &indexers, &[]).await;
        assert_eq!(
            results.len(),
            1,
            "expected one result from the wiremock'd torznab"
        );
        assert_eq!(results[0].title, "[nekoBT] Test Show - 01");
        assert_eq!(
            results[0].indexer_name, "nekoBT",
            "indexer_name must propagate end-to-end (Release → SearchResult) so the \
             UI 'Indexer' column attributes the row to nekoBT"
        );
        assert_eq!(results[0].indexer_id, Some(7));
    }

    /// Per-source dedup invariant: a release that surfaces from
    /// BOTH Nyaa and an indexer with the same infohash must appear
    /// as TWO rows in the candidate pool, one per source. This is
    /// the explicit "interactive search policy (decision #3)" from
    /// `services::indexers::dedup_for_auto_search`'s doc.
    ///
    /// Pre-fix the dedup keyed only on `info_hash`, which silently
    /// merged the indexer row into its Nyaa twin. Result: the
    /// "Indexer" column always read "Nyaa" for any release Nyaa
    /// also carried. nekoBT-attributable rows became invisible to
    /// the user even when nekoBT was returning identical results.
    /// The user reported this verbatim post-fan-out rollout.
    #[tokio::test]
    async fn interactive_filter_dedup_is_per_source_not_per_hash() {
        // Build a HashSet + candidates Vec by hand and exercise
        // `apply_interactive_filter_and_push` directly with two
        // SearchResults sharing an infohash but differing in
        // `indexer_id` (None = Nyaa, Some(7) = nekoBT). Pre-fix
        // both went through the same `seen.insert(hash)` and the
        // second got skipped; post-fix the source-namespaced key
        // lets both through.
        use std::collections::HashSet;
        let nyaa_result = SearchResult {
            match_provenance: None,
            release_mapping: None,
            source_guid: String::new(),
            replay_episodes: None,
            title: "[smol] Nisemonogatari".to_string(),
            link: String::new(),
            magnet: String::new(),
            torrent: String::new(),
            size: String::new(),
            size_bytes: 0,
            seeders: 50,
            leechers: 0,
            downloads: 0,
            group: "smol".to_string(),
            resolution: "1080".to_string(),
            quality_label: String::new(),
            source: String::new(),
            web_kind: String::new(),
            is_remux: false,
            is_bdmv: false,
            is_batch: true,
            is_trusted: true,
            score: 100,
            info_hash: "deadbeef".to_string(),
            score_breakdown: Vec::new(),
            upload_date: String::new(),
            published_at: None,
            indexer_id: None,
            indexer_name: String::new(),
        };
        let mut indexer_result = nyaa_result.clone();
        indexer_result.indexer_id = Some(7);
        indexer_result.indexer_name = "nekoBT".to_string();

        // Build a permissive ctx so the alias / season / episode
        // gate downstream of the dedup doesn't reject anything.
        let aliases = vec!["Monogatari".to_string(), "Nisemonogatari".to_string()];
        let sibling_precompute = SiblingRejectPrecompute::build(&aliases, &[]);
        let preferred_groups: Vec<String> = Vec::new();
        let target = SearchTarget::Single;
        let seadex_hashes = std::collections::HashSet::new();
        let categories = vec!["1_2".to_string()];
        let ctx = InteractiveQueryCtx {
            phase: MatchPhase::Primary,
            aliases: &aliases,
            indexer_categories: &[],
            canonical_owner_aliases: &aliases,
            sibling_precompute: &sibling_precompute,
            preferred_groups: &preferred_groups,
            preferred_resolution: "1080p",
            target: &target,
            expected_season: 0,
            seadex_hashes: &seadex_hashes,
            restrict_user: "",
            prefer_revisions: true,
            absolute_offset: 0,
            categories: &categories,
            indexers: &[],
        };

        let mut seen: HashSet<String> = HashSet::new();
        let mut candidates: Vec<SearchResult> = Vec::new();

        apply_interactive_filter_and_push(nyaa_result, &ctx, &mut seen, &mut candidates);
        apply_interactive_filter_and_push(indexer_result, &ctx, &mut seen, &mut candidates);

        assert_eq!(
            candidates.len(),
            2,
            "Same infohash from Nyaa + nekoBT must produce two rows so the user \
             can pick a preferred source. A regression here would hide every \
             nekoBT-attributed row whose hash also lives on Nyaa."
        );
        assert!(
            candidates.iter().any(|c| c.indexer_name.is_empty()),
            "Nyaa-direct row (empty indexer_name) must be present"
        );
        assert!(
            candidates.iter().any(|c| c.indexer_name == "nekoBT"),
            "nekoBT-attributed row must be present"
        );
    }

    /// Counterpart: the SAME source returning the SAME hash twice
    /// (which happens because `run_queries_interactive` runs N
    /// alias-prefixed queries against Nyaa and they overlap) MUST
    /// still dedup. Without this branch surviving the per-source
    /// rewrite, every Nyaa result would land 3-5x in the candidate
    /// pool — the user would see massive duplication.
    #[tokio::test]
    async fn interactive_filter_still_dedups_within_a_single_source() {
        use std::collections::HashSet;
        let nyaa_result = SearchResult {
            match_provenance: None,
            release_mapping: None,
            source_guid: String::new(),
            replay_episodes: None,
            title: "[smol] Nisemonogatari".to_string(),
            link: String::new(),
            magnet: String::new(),
            torrent: String::new(),
            size: String::new(),
            size_bytes: 0,
            seeders: 50,
            leechers: 0,
            downloads: 0,
            group: "smol".to_string(),
            resolution: "1080".to_string(),
            quality_label: String::new(),
            source: String::new(),
            web_kind: String::new(),
            is_remux: false,
            is_bdmv: false,
            is_batch: true,
            is_trusted: true,
            score: 100,
            info_hash: "deadbeef".to_string(),
            score_breakdown: Vec::new(),
            upload_date: String::new(),
            published_at: None,
            indexer_id: None,
            indexer_name: String::new(),
        };

        let aliases = vec!["Monogatari".to_string()];
        let sibling_precompute = SiblingRejectPrecompute::build(&aliases, &[]);
        let preferred_groups: Vec<String> = Vec::new();
        let target = SearchTarget::Single;
        let seadex_hashes = std::collections::HashSet::new();
        let categories = vec!["1_2".to_string()];
        let ctx = InteractiveQueryCtx {
            phase: MatchPhase::Primary,
            aliases: &aliases,
            indexer_categories: &[],
            canonical_owner_aliases: &aliases,
            sibling_precompute: &sibling_precompute,
            preferred_groups: &preferred_groups,
            preferred_resolution: "1080p",
            target: &target,
            expected_season: 0,
            seadex_hashes: &seadex_hashes,
            restrict_user: "",
            prefer_revisions: true,
            absolute_offset: 0,
            categories: &categories,
            indexers: &[],
        };

        let mut seen: HashSet<String> = HashSet::new();
        let mut candidates: Vec<SearchResult> = Vec::new();

        apply_interactive_filter_and_push(nyaa_result.clone(), &ctx, &mut seen, &mut candidates);
        apply_interactive_filter_and_push(nyaa_result, &ctx, &mut seen, &mut candidates);

        assert_eq!(
            candidates.len(),
            1,
            "Two Nyaa hits with identical infohash must collapse to one row \
             (otherwise alias-query overlap floods the candidate pool)"
        );
    }

    /// Newznab variant — identical wire format, identical client,
    /// just `kind = "newznab"`. Locks in that the indexer-name
    /// plumbing isn't accidentally torznab-specific. Without this,
    /// a future refactor that special-cased torznab would break
    /// usenet attribution silently.
    #[tokio::test]
    async fn fan_out_newznab_indexer_results_carry_indexer_name() {
        use crate::services::indexers::torznab::TorznabIndexer;
        use std::sync::Arc;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"<?xml version="1.0"?>
<rss version="2.0">
<channel>
<item>
  <title>Test.Show.S01E01.WEB-DL</title>
  <guid>nzb-g1</guid>
  <enclosure url="http://server/nzb/abc" length="500000000" type="application/x-nzb"/>
  <torznab:attr name="size" value="500000000"/>
</item>
</channel>
</rss>"#,
            ))
            .mount(&server)
            .await;

        let row = crate::models::indexers::Indexer {
            id: 9,
            name: "NZBGeek".to_string(),
            kind: crate::models::indexers::KIND_NEWZNAB.to_string(),
            url: format!("{}/api", server.uri()),
            api_key: "k".to_string(),
            priority: 30,
            enabled: true,
            is_private_tracker: false,
            seed_ratio: None,
            seed_time_minutes: None,
            min_seeders: 0,
            request_timeout_secs: Some(5),
            download_client_id: None,
            rss_enabled: false,
            rss_last_polled_at: None,
            rss_last_poll_error: String::new(),
            rss_last_item_count: 0,
            categories: String::new(),
            caps_json: String::new(),
            caps_refreshed_at: None,
            created_at: 0,
            updated_at: 0,
        };
        let indexer = TorznabIndexer::from_row_arc(&row).expect("indexer must build");
        let indexers: Vec<Arc<dyn crate::services::indexers::Indexer>> = vec![indexer];

        let results =
            fan_out_indexers_for_interactive(&["Test Show".to_string()], &indexers, &[]).await;
        assert_eq!(
            results.len(),
            1,
            "expected one result from the wiremock'd newznab"
        );
        assert_eq!(
            results[0].indexer_name, "NZBGeek",
            "newznab indexers must surface their name through the same plumbing as \
             torznab — the UI Indexer column needs to attribute usenet hits too"
        );
        assert_eq!(results[0].indexer_id, Some(9));
    }

    // ── detect_sibling_entries_in_pack ──────────────────────────────

    fn pinned_720p_web_tag(
        manual_override: bool,
    ) -> crate::models::episode_tags::EpisodeQualityTag {
        crate::models::episode_tags::EpisodeQualityTag {
            episode_number: 1,
            quality_tag: "WEB-720p".to_string(),
            release_title: "[Group] Show - 01 [WEB-DL 720p].mkv".to_string(),
            release_group: "Group".to_string(),
            state: "completed".to_string(),
            source: "Web".to_string(),
            resolution: "720p".to_string(),
            is_remux: false,
            is_bdmv: false,
            web_kind: "WEBDL".to_string(),
            classification_confidence: 1.0,
            needs_review: false,
            manual_override,
            classification_evidence: String::new(),
            classification_attempted_at: None,
        }
    }

    fn dummy_720p_episode_file(episode_number: i32) -> media::EpisodeFile {
        media::EpisodeFile {
            filename: "[Group] Show - 01 [WEB-DL 720p].mkv".to_string(),
            episode_number,
            episode_last: episode_number,
            season_number: None,
            quality: "720p".to_string(),
            size_bytes: 0,
            size_display: String::new(),
            modified_secs: None,
            is_special: false,
        }
    }

    // Regression: build_upgrade_targets must skip rows the user has pinned
    // via manual override. Otherwise the upgrade sweep selects a "better"
    // release, post-processing replaces the on-disk file, and the
    // manual_override SQL guards on record_grab / update_classification
    // silently drop the tag write — the user loses their pinned file with
    // no audit trail.
    #[test]
    fn build_upgrade_targets_skips_manual_override_rows() {
        let file = dummy_720p_episode_file(1);
        let mut tags = std::collections::HashMap::new();
        tags.insert(1_i32, pinned_720p_web_tag(true));

        let targets = build_upgrade_targets(
            &[file],
            &[1],
            Source::BluRay,
            Resolution::R1080p,
            false,
            false,
            &tags,
        );
        assert!(
            targets.is_empty(),
            "manual_override row should be skipped, got {} target(s)",
            targets.len()
        );
    }

    // Sanity check the regression test: with the same file but
    // manual_override = false, the upgrade target IS produced. Confirms the
    // skip is the new behavior, not an unrelated "everything skips" bug.
    #[test]
    fn build_upgrade_targets_yields_target_when_not_manual_override() {
        let file = dummy_720p_episode_file(1);
        let mut tags = std::collections::HashMap::new();
        tags.insert(1_i32, pinned_720p_web_tag(false));

        let targets = build_upgrade_targets(
            &[file],
            &[1],
            Source::BluRay,
            Resolution::R1080p,
            false,
            false,
            &tags,
        );
        assert_eq!(targets.len(), 1, "auto-classified row should be upgraded");
    }

    // An upgrade already downloading is not searched for again. The
    // Wanted cutoff tab hid such a slot while its "Search all" and the
    // daily sweep still targeted it and grabbed a second release.
    #[test]
    fn build_upgrade_targets_skips_slots_whose_tag_row_is_grabbed() {
        let file = dummy_720p_episode_file(1);
        let mut tag = pinned_720p_web_tag(false);
        tag.state = "grabbed".to_string();
        let mut tags = std::collections::HashMap::new();
        tags.insert(1_i32, tag);

        let targets = build_upgrade_targets(
            &[file],
            &[1],
            Source::BluRay,
            Resolution::R1080p,
            false,
            false,
            &tags,
        );
        assert!(
            targets.is_empty(),
            "a grabbed slot is an upgrade in flight, got {} target(s)",
            targets.len()
        );
    }

    // ── #23 — Search override resolver + token append ──────────────────────

    fn series_with_overrides(tokens: &str, user: &str) -> crate::models::series::Series {
        crate::models::series::Series {
            is_adult: false,
            id: 1,
            anilist_id: 1,
            mal_id: None,
            title: String::new(),
            title_romaji: String::new(),
            title_english: String::new(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "TV".to_string(),
            status: String::new(),
            episodes: None,
            season_year: None,
            end_year: None,
            folder_name: String::new(),
            monitor_mode: "future".to_string(),
            allow_upgrades: true,
            allow_pt_upgrades: false,
            custom_query_tokens: tokens.to_string(),
            restrict_to_uploader: user.to_string(),
            alternate_titles: String::new(),
            cumulative_prior_episodes: 0,
            monitor_mode_manual_override: false,
            user_score: None,
            added_at: String::new(),
        }
    }

    fn cfg_with_defaults(tokens: &str, user: &str) -> Config {
        Config {
            default_custom_query_tokens: tokens.to_string(),
            default_restrict_to_uploader: user.to_string(),
            ..Config::default()
        }
    }

    #[test]
    fn resolve_overrides_per_series_wins_over_global() {
        let series = series_with_overrides("bd 1080p", "SubsPlease");
        let cfg = cfg_with_defaults("web 720p", "Erai-raws");
        let ctx = resolve_search_overrides_from_row(&series, &cfg);
        assert_eq!(ctx.custom_tokens, "bd 1080p");
        assert_eq!(ctx.restrict_user, "SubsPlease");
    }

    #[test]
    fn resolve_overrides_falls_back_to_global_when_series_blank() {
        let series = series_with_overrides("", "");
        let cfg = cfg_with_defaults("web 720p", "Erai-raws");
        let ctx = resolve_search_overrides_from_row(&series, &cfg);
        assert_eq!(ctx.custom_tokens, "web 720p");
        assert_eq!(ctx.restrict_user, "Erai-raws");
    }

    #[test]
    fn resolve_overrides_per_field_independent_fallback() {
        // One field set, the other blank — blank inherits, set wins.
        let series = series_with_overrides("", "SubsPlease");
        let cfg = cfg_with_defaults("web 720p", "Erai-raws");
        let ctx = resolve_search_overrides_from_row(&series, &cfg);
        assert_eq!(
            ctx.custom_tokens, "web 720p",
            "blank field should inherit global"
        );
        assert_eq!(
            ctx.restrict_user, "SubsPlease",
            "set field should beat global"
        );
    }

    #[test]
    fn resolve_overrides_surfaces_absolute_offset_from_series_row() {
        // #30 — series row carries the cached prior-cour episode count,
        // resolver lifts it verbatim onto the context used by the query
        // sweep.
        let mut series = series_with_overrides("", "");
        series.cumulative_prior_episodes = 47; // e.g. JJK S3 = S1(24) + S2(23)
        let cfg = cfg_with_defaults("", "");
        let ctx = resolve_search_overrides_from_row(&series, &cfg);
        assert_eq!(ctx.absolute_offset, 47);
    }

    #[test]
    fn resolve_overrides_negative_offset_clamped_to_zero() {
        // Defensive: a bad write somewhere upstream mustn't produce
        // negative episode numbers at the filter layer.
        let mut series = series_with_overrides("", "");
        series.cumulative_prior_episodes = -5;
        let cfg = cfg_with_defaults("", "");
        let ctx = resolve_search_overrides_from_row(&series, &cfg);
        assert_eq!(ctx.absolute_offset, 0);
    }

    #[test]
    fn append_tokens_is_noop_when_empty() {
        let qs = vec!["Frieren 01".to_string(), "Frieren - 01".to_string()];
        assert_eq!(append_custom_tokens(qs.clone(), ""), qs);
        assert_eq!(append_custom_tokens(qs.clone(), "   "), qs);
    }

    #[test]
    fn append_tokens_adds_to_each_query() {
        let qs = vec!["Frieren 01".to_string(), "Frieren - 01".to_string()];
        let out = append_custom_tokens(qs, "bd 1080p");
        assert_eq!(
            out,
            vec![
                "Frieren 01 bd 1080p".to_string(),
                "Frieren - 01 bd 1080p".to_string(),
            ]
        );
    }

    // ── #23 follow-up — collapsed query variants when ?u= is active ────

    #[test]
    fn build_queries_full_mode_emits_four_episode_variants() {
        // Regression pin. The full sweep is what runs when no Nyaa
        // uploader filter is set; dropping any of these variants would
        // silently break coverage for uploaders that skip padding,
        // use a specific separator, etc.
        let aliases = vec!["Frieren".to_string()];
        let out = build_queries_from_aliases(&aliases, &SearchTarget::Episode(9), false);
        assert_eq!(
            out.len(),
            4,
            "full-sweep episode target should emit 4 per alias, got {out:?}"
        );
        assert!(out.contains(&"Frieren 9".to_string()));
        assert!(out.contains(&"Frieren - 09".to_string()));
        assert!(out.contains(&"Frieren 09".to_string()));
        assert!(out.contains(&"\"Frieren\" 09".to_string()));
    }

    #[test]
    fn build_queries_collapsed_mode_emits_one_episode_variant() {
        // With /user/<name> scope active, extra variants all return the
        // same uploader's catalog so we drop from 4→1 to cut wall-time.
        let aliases = vec!["Frieren".to_string()];
        let out = build_queries_from_aliases(&aliases, &SearchTarget::Episode(9), true);
        assert_eq!(out, vec!["Frieren 09".to_string()]);
    }

    #[test]
    fn build_queries_collapsed_mode_emits_one_single_variant() {
        let aliases = vec!["Jujutsu Kaisen 0".to_string()];
        let out = build_queries_from_aliases(&aliases, &SearchTarget::Single, true);
        assert_eq!(out, vec!["Jujutsu Kaisen 0".to_string()]);
    }

    #[test]
    fn build_queries_collapsed_scales_with_alias_count() {
        // One variant per alias — the case-insensitive dedupe on
        // `dedupe_strings` collapses romaji/english when they share a
        // lowercase key ("Jujutsu Kaisen" and "JUJUTSU KAISEN"), so a
        // typical three-field AL detail still produces two distinct
        // collapsed queries.
        let aliases = vec![
            "Jujutsu Kaisen".to_string(),
            "JUJUTSU KAISEN".to_string(),
            "呪術廻戦".to_string(),
        ];
        let out = build_queries_from_aliases(&aliases, &SearchTarget::Episode(56), true);
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|q| q.ends_with(" 56")));
    }

    // ─── Tier 2 deferred — small testable helpers ───────────────────
    //
    // The audit flagged 139 missed mutants in this file. Most are in
    // `find_all_for_target`, `collect_scored_for_target`, and
    // `collect_scored_batches_for_target` — all of which call
    // `run_queries`/`run_queries_interactive` which makes live HTTP
    // requests to Nyaa and torznab indexers. Pinning those needs a
    // wiremock-Nyaa harness that doesn't exist yet (significant lift,
    // out of scope for this commit).
    //
    // The pure-function helpers ARE testable end-to-end without
    // network mocking. This block pins them.

    #[test]
    fn retry_indexer_probes_are_bounded_and_only_for_episodes() {
        let mut series = detail(101, "Rival", "A Rival’s Friend", "別名");
        series.format = "TV_SHORT".into();
        let episode = SearchTarget::Episode(11);
        assert_eq!(
            retry_indexer_queries(&series, &episode, 0),
            ["Rival S01E11", "A Rivals Friend S01E11"]
        );
        assert!(retry_indexer_queries(&series, &SearchTarget::Single, 0).is_empty());
        series.title_native.clear();
        series.title_english = "Rival".into();
        assert_eq!(
            retry_indexer_queries(&series, &episode, 2),
            ["Rival S02E11"]
        );
        series.format = "OVA".into();
        assert!(retry_indexer_queries(&series, &episode, 2).is_empty());
    }

    pub(super) fn detail(id: i64, romaji: &str, english: &str, native: &str) -> AnimeDetail {
        AnimeDetail {
            country_of_origin: None,
            release_date: None,
            is_adult: false,
            id,
            id_mal: None,
            title_romaji: romaji.into(),
            title_english: english.into(),
            title_native: native.into(),
            cover_url: String::new(),
            banner_url: String::new(),
            format: "TV".into(),
            status: "FINISHED".into(),
            status_display: "Finished".into(),
            episodes: Some(12),
            duration: Some(24),
            season: String::new(),
            season_year: Some(2024),
            end_year: Some(2024),
            description: String::new(),
            genres: vec![],
            average_score: None,
            average_score_display: None,
            score_is_ten_point: false,
            score_class: String::new(),
            next_airing_episode: None,
            next_airing_at: None,
            synonyms: vec![],
            streaming_episodes: vec![],
            relations: vec![],
        }
    }

    fn related_anime(
        relation: &str,
        romaji: &str,
        english: &str,
    ) -> crate::services::anilist::RelatedEntry {
        crate::services::anilist::RelatedEntry {
            release_date: None,
            id: 1,
            id_mal: None,
            title_romaji: romaji.into(),
            title_english: english.into(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "TV".into(),
            status: "FINISHED".into(),
            status_display: String::new(),
            episodes: None,
            relation_type: relation.into(),
            season_year: None,
            start_date: None,
            media_type: "ANIME".into(),
        }
    }

    /// AniList 170068 as the demo cached it.
    fn frieren_minis() -> AnimeDetail {
        let mut d = detail(
            170068,
            "Sousou no Frieren: ●● no Mahou",
            "",
            "葬送のフリーレン ～●●の魔法～",
        );
        d.format = "ONA".into();
        d.synonyms = vec![
            "Sousou no Frieren Mini Anime".into(),
            "Frieren: Beyond Journey’s End Mini Anime".into(),
            "Sousou no Frieren Marumaru no Mahou".into(),
            "Frieren: Beyond Journey's End: Magic of ??".into(),
        ];
        d.relations = vec![
            related_anime(
                "PARENT",
                "Sousou no Frieren",
                "Frieren: Beyond Journey’s End",
            ),
            related_anime("SEQUEL", "Sousou no Frieren: ●● no Mahou Part 2", ""),
        ];
        d
    }

    #[test]
    fn extended_aliases_skip_a_head_that_is_a_related_title() {
        let extended = collect_extended_aliases(&frieren_minis());
        for parent in ["Sousou no Frieren", "Beyond Journey's End", "Frieren"] {
            assert!(
                !extended.iter().any(|a| a.eq_ignore_ascii_case(parent)),
                "{parent} names the parent series: {extended:?}"
            );
        }
        // The minis' own subtitle survives.
        assert!(extended.iter().any(|a| a == "●● no Mahou"), "{extended:?}");
    }

    #[test]
    fn the_parent_batch_matches_no_alias_of_the_minis_verbatim() {
        // The grab that went wrong: the extended pass matched this on
        // "Sousou no Frieren", its trailing words.
        let release = normalize_title(
            "[Tenrai-Sensei] Frieren: Beyond Journey's End (Season 1+OVAs) [BD][1080p][HEVC 10bit x265][Dual Audio] Sousou no Frieren",
        );
        let detail = frieren_minis();
        let aliases: Vec<String> = collect_aliases(&detail)
            .into_iter()
            .chain(collect_extended_aliases(&detail))
            .collect();
        for alias in &aliases {
            let normalized = normalize_title(alias);
            assert!(
                normalized.is_empty() || !release.contains(&normalized),
                "{alias} matches the parent's batch"
            );
        }
    }

    #[test]
    fn related_special_requires_a_qualified_release_title() {
        let mut d = detail(
            7338,
            "DARKER THAN BLACK: Kuro no Keiyakusha - Gaiden",
            "Darker than Black: Origins",
            "DARKER THAN BLACK -黒の契約者- 外伝",
        );
        d.format = "SPECIAL".into();
        d.episodes = Some(4);
        d.synonyms = vec!["Darker than BLACK: Origin".into()];
        d.relations = vec![
            related_anime(
                "SEQUEL",
                "DARKER THAN BLACK: Ryuusei no Gemini",
                "Darker than Black: Gemini of the Meteor",
            ),
            related_anime(
                "PREQUEL",
                "DARKER THAN BLACK: Sakura no Hana no Mankai no Shita",
                "",
            ),
        ];

        let (aliases, canonical, variants) = collect_aliases_with_variants(&d);
        let (mut aliases, _, _) = add_alternate_aliases(
            aliases,
            canonical,
            variants,
            &["Black Contract Side Story".into()],
        );
        let siblings = collect_related_identity_aliases(&d, &aliases);
        aliases.extend(collect_extended_aliases(&d));
        let sibling_precompute = SiblingRejectPrecompute::build(&aliases, &siblings);
        let allows_automatic_match = |name, episode| {
            classify_match(
                name,
                &aliases,
                &sibling_precompute,
                &SearchTarget::Episode(episode),
                infer_season_from_detail(&d),
                false,
                0,
            )
            .is_some_and(|matched| matched.kind == MatchKind::Verbatim)
                && !aliases::names_more_than_the_series(name, &aliases)
        };

        for title in [
            "[Fixture]Darker than Black Kuro no Keiyakusha - 01 (Dual Audio 10bit BD1080p x265)",
            "[Group] Darker than Black - 01 [1080p]",
            "[Group] Kuro no Keiyakusha - 01 [1080p]",
        ] {
            assert!(
                !allows_automatic_match(title, 1),
                "main series admitted: {title}"
            );
        }
        for title in [
            "[Fixture] Darker than Black Gaiden - 04 [10bit BD 1080p]",
            "[Group] Darker than Black Kuro no Keiyakusha Gaiden - 04 [1080p]",
            "[Group] Darker than Black Origin - 04 [1080p]",
            "[Group] Black Contract Side Story - 04 [1080p]",
        ] {
            assert!(
                allows_automatic_match(title, 4),
                "Gaiden title rejected: {title}"
            );
        }
    }

    #[test]
    fn a_synonym_that_is_a_related_title_is_not_an_alias() {
        let mut d = frieren_minis();
        d.synonyms.push("Frieren: Beyond Journey's End".into());
        let extended = collect_extended_aliases(&d);
        assert!(
            !extended
                .iter()
                .any(|a| normalize_title(a) == "frieren beyond journeys end"),
            "{extended:?}"
        );
    }

    #[test]
    fn a_head_no_related_entry_is_titled_stays() {
        let mut d = detail(
            108465,
            "Mushoku Tensei: Isekai Ittara Honki Dasu",
            "Mushoku Tensei: Jobless Reincarnation",
            "",
        );
        d.relations = vec![
            related_anime(
                "SEQUEL",
                "Mushoku Tensei: Isekai Ittara Honki Dasu Part 2",
                "",
            ),
            related_anime("SEQUEL", "Mushoku Tensei II: Isekai Ittara Honki Dasu", ""),
        ];
        let extended = collect_extended_aliases(&d);
        assert!(
            extended.iter().any(|a| a == "Mushoku Tensei"),
            "{extended:?}"
        );
    }

    #[test]
    fn a_tail_that_is_a_related_title_is_not_an_alias() {
        // Brotherhood's romaji ends in the 2003 series' English title,
        // and only a head run of segments used to be checked.
        let mut d = detail(
            5114,
            "Hagane no Renkinjutsushi: FULLMETAL ALCHEMIST",
            "Fullmetal Alchemist: Brotherhood",
            "鋼の錬金術師 FULLMETAL ALCHEMIST",
        );
        d.relations = vec![related_anime(
            "ALTERNATIVE",
            "Hagane no Renkinjutsushi",
            "Fullmetal Alchemist",
        )];
        let extended = collect_extended_aliases(&d);
        for other in ["Fullmetal Alchemist", "Hagane no Renkinjutsushi"] {
            assert!(
                !extended.iter().any(|a| a.eq_ignore_ascii_case(other)),
                "{other} names the 2003 series: {extended:?}"
            );
        }
    }

    #[test]
    fn a_title_this_series_shares_with_a_related_entry_stays_an_alias() {
        // A remake carries its original's title, here as its English
        // title and as the tail of its romaji. The related-title filter
        // only ever drops extended aliases, so the series still answers
        // to it.
        let mut d = detail(
            9001,
            "Fruits Basket (2019): Fruits Basket",
            "Fruits Basket",
            "",
        );
        d.relations = vec![related_anime("ALTERNATIVE", "Fruits Basket", "")];
        let all: Vec<String> = collect_aliases(&d)
            .into_iter()
            .chain(collect_extended_aliases(&d))
            .collect();
        for own in ["Fruits Basket", "Fruits Basket (2019): Fruits Basket"] {
            assert!(all.iter().any(|a| a == own), "{own}: {all:?}");
        }
    }

    #[test]
    fn display_title_prefers_english_when_present() {
        // Pin the English-first preference (line 1669). The
        // `replace -> "" / "xyzzy"` mutations are caught by asserting
        // the exact returned string, and `delete !` is caught by the
        // English-empty branch in the second test.
        let d = detail(
            1,
            "Sousou no Frieren",
            "Frieren: Beyond Journey's End",
            "葬送のフリーレン",
        );
        assert_eq!(display_title(&d), "Frieren: Beyond Journey's End");
    }

    #[test]
    fn display_title_falls_back_to_romaji_when_english_empty() {
        // Empty title_english → `delete !` mutation at line 1669:8
        // would invert the guard and return romaji even when English
        // is present. Pin the empty-english fallback.
        let d = detail(2, "Sousou no Frieren", "", "葬送のフリーレン");
        assert_eq!(display_title(&d), "Sousou no Frieren");
    }

    #[rstest::rstest]
    #[case::ep_target_relative(5, 5, 0, true)] // direct hit on relative number
    #[case::ep_target_absolute_offset(52, 5, 47, true)] // parsed=52 = target(5)+offset(47)
    #[case::ep_neither_relative_nor_absolute(99, 5, 0, false)] // no match
    #[case::offset_not_active_returns_false_for_absolute(52, 5, 0, false)] // offset=0 → no absolute branch
    fn episode_match_pins_target_and_absolute_branches(
        #[case] parsed_value: i32,
        #[case] target_ep: i32,
        #[case] absolute_offset: i32,
        #[case] expected: bool,
    ) {
        // Pin line 1376's `absolute_offset > 0` guard. Mutating to
        // `>= 0` would activate the absolute-number branch even when
        // offset is zero, which is what the function explicitly avoids
        // (the offset=0 case must collapse to the strict-relative
        // path used for first-season entries).
        let mut parsed = HashSet::new();
        parsed.insert(parsed_value);
        assert_eq!(episode_match(&parsed, target_ep, absolute_offset), expected);
    }

    #[rstest::rstest]
    // Each band of `Resolution::from_str` mapped to the corresponding
    // bare-number string the Nyaa search pipeline expects. Pins both
    // return-substitution mutations at line 1679 (the function-level
    // replacement to `""` or `"xyzzy"`) and the Unknown→1080 default
    // (line 1685).
    #[case::r480("480p", "480")]
    #[case::r576("576p", "576")]
    #[case::r720("720p", "720")]
    #[case::r1080("1080p", "1080")]
    #[case::r2160("2160p", "2160")]
    #[case::unknown_defaults_to_1080("garbage", "1080")]
    #[case::empty_defaults_to_1080("", "1080")]
    fn preferred_resolution_search_value_maps_each_band(
        #[case] preferred: &str,
        #[case] expected: &str,
    ) {
        let cfg = Config {
            preferred_resolution: preferred.into(),
            ..Default::default()
        };
        assert_eq!(preferred_resolution_search_value(&cfg), expected);
    }

    #[test]
    fn build_queries_mixed_returns_canonical_only_when_variants_empty() {
        // Pin line 1627's `!variants.is_empty()` guard. With empty
        // variants, the function MUST return the canonical query set
        // unchanged. Mutating `delete !` would call
        // `build_queries_from_aliases` with empty variants, which is
        // a no-op (returns empty) but the extend would still happen —
        // observationally identical, so this test pins the result
        // shape only.
        let canonical = vec!["Show".to_string()];
        let variants: Vec<String> = vec![];
        let out = build_queries_mixed(&canonical, &variants, &SearchTarget::Episode(1), true);
        // collapsed=true with one alias and Episode(1) → one query.
        assert_eq!(out.len(), 1);
        assert_eq!(out[0], "Show 01");
    }

    #[test]
    fn build_queries_mixed_includes_variant_queries_when_present() {
        // Variants run collapsed=true regardless of the call-site's
        // `collapsed` flag (so a 4-variant fan-out doesn't multiply
        // the canonical 4-form sweep by 4 again). Pin both the
        // canonical AND variant query presence so the function-level
        // return-substitution mutations (`vec![]`, `vec!["xyzzy"]`,
        // `vec![String::new()]`) at line 1626 all flip MISSED → CAUGHT.
        let canonical = vec!["Show".to_string()];
        let variants = vec!["Show 2".to_string()];
        let out = build_queries_mixed(&canonical, &variants, &SearchTarget::Single, false);
        // Canonical Single non-collapsed: bare + quoted = 2.
        // Variants collapsed=true: bare = 1.
        // Total = 3 (no overlap because the strings differ).
        assert_eq!(out.len(), 3, "got {out:?}");
        assert!(out.iter().any(|q| q == "Show"));
        assert!(out.iter().any(|q| q == "\"Show\""));
        assert!(out.iter().any(|q| q == "Show 2"));
    }

    #[test]
    fn full_provider_synonyms_use_collapsed_queries_and_preserve_canonical_identity() {
        let mut d = detail(1, "Original Quest Part 2", "", "");
        d.synonyms = vec![
            "Alternative Quest Season 2".into(),
            "Alternative Quest: Season 2".into(),
        ];
        let (combined, canonical, variants) = collect_aliases_with_variants(&d);
        assert_eq!(canonical, vec!["Original Quest Part 2"]);
        assert!(combined.iter().any(|s| s == "Alternative Quest Season 2"));
        let queries = build_queries_mixed(&canonical, &variants, &SearchTarget::Episode(3), false);
        assert!(queries.iter().any(|q| q == "Alternative Quest Season 2 03"));
        assert!(
            !queries
                .iter()
                .any(|q| q == "Alternative Quest Season 2 - 03")
        );
        assert!(
            !queries
                .iter()
                .any(|q| q == "\"Alternative Quest Season 2\" 03")
        );
        assert_eq!(
            infer_season_from_detail(&d),
            0,
            "a synonym cannot turn Part 2 into TV season 2"
        );
    }

    #[test]
    fn full_synonym_queries_are_bounded_without_truncating_matching_names() {
        let mut d = detail(1, "Original Quest", "", "");
        d.synonyms = (0..100).map(|n| format!("Alternative Quest {n}")).collect();
        let (combined, canonical, variants) = collect_aliases_with_variants(&d);
        assert_eq!(variants.len(), 8);
        assert!(combined.iter().any(|s| s == "Alternative Quest 99"));
        let queries = build_queries_mixed(&canonical, &variants, &SearchTarget::Episode(3), false);
        assert_eq!(queries.len(), 4 + 8);
    }

    #[test]
    fn full_synonym_queries_exclude_known_related_titles() {
        let mut d = frieren_minis();
        d.synonyms.push("Frieren: Beyond Journey's End".into());
        let (combined, canonical, variants) = collect_aliases_with_variants(&d);
        let queries = build_queries_mixed(&canonical, &variants, &SearchTarget::Single, false);
        assert!(
            !combined
                .iter()
                .any(|s| normalize_title(s) == "frieren beyond journeys end")
        );
        assert!(
            !queries
                .iter()
                .any(|s| normalize_title(s) == "frieren beyond journeys end")
        );
        assert!(queries.iter().any(|s| s == "Sousou no Frieren Mini Anime"));
    }

    #[test]
    fn provider_aliases_cannot_hide_a_related_movie_head() {
        let mut d = detail(
            1575,
            "Code Geass: Hangyaku no Lelouch",
            "Code Geass: Lelouch of the Rebellion",
            "",
        );
        let mut movie = related_anime(
            "OTHER",
            "Code Geass: Boukoku no Akito 1 - Yokuryuu wa Maiorita",
            "Code Geass: Akito the Exiled - The Wyvern Arrives",
        );
        movie.format = "MOVIE".into();
        d.relations.push(movie);
        d.synonyms = vec![
            "Code Geass: Boukoku no Akito".into(),
            "Code Geass Boukoku no Akito TV".into(),
            "Boukoku".into(),
        ];
        let (combined, _, _) = collect_aliases_with_variants(&d);
        assert!(
            !combined
                .iter()
                .any(|s| normalize_title(s).contains("code geass boukoku no akito"))
        );
        let related = collect_related_identity_aliases(&d, &combined);
        assert!(
            related
                .iter()
                .any(|s| normalize_title(s) == "code geass boukoku no akito")
        );
        let precomputed = SiblingRejectPrecompute::build(&combined, &related);
        assert!(
            classify_match(
                "[LNS] Code Geass - Boukoku no Akito (Akito the Exiled) - 01 [BD 1080p]",
                &combined,
                &precomputed,
                &SearchTarget::Episode(1),
                0,
                false,
                0
            )
            .is_none()
        );
        assert!(
            !collect_extended_aliases(&d)
                .iter()
                .any(|s| normalize_title(s).contains("code geass boukoku no akito"))
        );
    }

    #[test]
    fn provider_aliases_do_not_redefine_episodic_part_identity() {
        let mut d = detail(1, "Original Quest", "", "");
        d.synonyms = vec![
            "Alternative Quest Part 2".into(),
            "Alternative Quest".into(),
        ];
        let (combined, _, _) = collect_aliases_with_variants(&d);
        assert!(!combined.iter().any(|s| s == "Alternative Quest Part 2"));
        assert!(combined.iter().any(|s| s == "Alternative Quest"));
        d.title_romaji = "Original Quest Part 2".into();
        let (combined, _, _) = collect_aliases_with_variants(&d);
        assert!(combined.iter().any(|s| s == "Alternative Quest Part 2"));
    }

    #[test]
    fn explicit_alternate_names_get_structural_query_variants() {
        let d = detail(1, "Original Quest", "", "");
        let (combined, canonical, variants) = collect_aliases_with_variants(&d);
        let (combined, canonical, variants) = add_alternate_aliases(
            combined,
            canonical,
            variants,
            &["Alternative Quest Season 2".into()],
        );
        assert!(canonical.iter().any(|s| s == "Alternative Quest Season 2"));
        assert!(combined.iter().any(|s| s == "Alternative Quest S02"));
        let queries = build_queries_mixed(&canonical, &variants, &SearchTarget::Episode(3), false);
        assert!(queries.iter().any(|q| q == "Alternative Quest S02 03"));
        assert!(!queries.iter().any(|q| q == "Alternative Quest S02 - 03"));
    }

    #[test]
    fn collect_aliases_with_variants_returns_non_empty_combined_canonical_variants() {
        // The mutation surface (12 substitutions of the 3-tuple
        // return) all collapse to either an empty Vec, a single-
        // entry-with-empty-string Vec, or a single-entry-with-"xyzzy"
        // Vec. Asserting the function returns NON-empty content with
        // recognizable substrings of the input AnimeDetail kills all
        // 12 substitutions.
        let d = detail(
            1,
            "Sousou no Frieren",
            "Frieren: Beyond Journey's End",
            "葬送のフリーレン",
        );
        let (combined, canonical, variants) = collect_aliases_with_variants(&d);

        assert!(
            !combined.is_empty(),
            "combined alias list must not be empty"
        );
        assert!(
            !canonical.is_empty(),
            "canonical alias list must not be empty"
        );
        // Combined must include canonical entries.
        for c in &canonical {
            assert!(
                combined.iter().any(|x| x == c),
                "combined missing canonical alias {c:?}"
            );
        }
        // Variants are derived from canonical sequel-numbering, so they
        // may be empty for a one-shot title (no S2 / Part variants
        // detected). Just assert the field exists with its own type.
        let _: Vec<String> = variants;

        // Sanity: at least one alias contains a substring of the
        // input title fields, so the substitution-to-"xyzzy" or
        // empty-string would fail this check.
        assert!(
            canonical
                .iter()
                .any(|a| a.contains("Frieren") || a.contains("Sousou")),
            "canonical must carry a recognizable token from the input"
        );
    }

    #[test]
    fn interactive_filter_stamps_provenance_kind_and_phase() {
        use std::collections::HashSet;
        fn mk(title: &str, hash: &str) -> SearchResult {
            SearchResult {
                match_provenance: None,
                release_mapping: None,
                source_guid: String::new(),
                replay_episodes: None,
                title: title.to_string(),
                link: String::new(),
                magnet: String::new(),
                torrent: String::new(),
                size: String::new(),
                size_bytes: 0,
                seeders: 10,
                leechers: 0,
                downloads: 0,
                group: "G".to_string(),
                resolution: "1080".to_string(),
                quality_label: String::new(),
                source: String::new(),
                web_kind: String::new(),
                is_remux: false,
                is_bdmv: false,
                is_batch: false,
                is_trusted: false,
                score: 0,
                info_hash: hash.to_string(),
                score_breakdown: Vec::new(),
                upload_date: String::new(),
                published_at: None,
                indexer_id: None,
                indexer_name: String::new(),
            }
        }
        let aliases = vec!["Sousou no Frieren".to_string()];
        let sibling_precompute = SiblingRejectPrecompute::build(&aliases, &[]);
        let preferred_groups: Vec<String> = Vec::new();
        let target = SearchTarget::Single;
        let seadex_hashes: HashSet<String> = ["cafebabe".to_string()].into_iter().collect();
        let categories = vec!["1_2".to_string()];
        let ctx = InteractiveQueryCtx {
            phase: MatchPhase::Extended,
            aliases: &aliases,
            canonical_owner_aliases: &aliases,
            sibling_precompute: &sibling_precompute,
            preferred_groups: &preferred_groups,
            preferred_resolution: "1080p",
            target: &target,
            expected_season: 0,
            seadex_hashes: &seadex_hashes,
            restrict_user: "",
            prefer_revisions: true,
            absolute_offset: 0,
            categories: &categories,
            indexers: &[],
            indexer_categories: &[],
        };
        let mut seen: HashSet<String> = HashSet::new();
        let mut candidates: Vec<SearchResult> = Vec::new();

        apply_interactive_filter_and_push(
            mk("[G] Sousou no Frieren - 01 [1080p]", "aaaa"),
            &ctx,
            &mut seen,
            &mut candidates,
        );
        // "sousou frieren 02": 2 of 2 distinctive tokens but not a
        // substring, so fuzzy at 1.0 under the relaxed policy.
        apply_interactive_filter_and_push(
            mk("[G] Sousou Frieren - 02 [1080p]", "bbbb"),
            &ctx,
            &mut seen,
            &mut candidates,
        );
        apply_interactive_filter_and_push(
            mk("[smol] Something Else Entirely", "cafebabe"),
            &ctx,
            &mut seen,
            &mut candidates,
        );
        apply_interactive_filter_and_push(
            mk("[G] Unrelated Show - 01", "dddd"),
            &ctx,
            &mut seen,
            &mut candidates,
        );

        assert_eq!(candidates.len(), 3, "the unrelated title must be rejected");
        let p0 = candidates[0].match_provenance.as_ref().expect("stamped");
        assert_eq!(
            (p0.kind, p0.phase),
            (MatchKind::Verbatim, MatchPhase::Extended)
        );
        assert_eq!(p0.alias, "Sousou no Frieren");
        let p1 = candidates[1].match_provenance.as_ref().expect("stamped");
        assert_eq!(p1.kind, MatchKind::Fuzzy);
        assert!((p1.ratio - 1.0).abs() < f32::EPSILON);
        let p2 = candidates[2].match_provenance.as_ref().expect("stamped");
        assert_eq!(p2.kind, MatchKind::SeadexCurated);
        assert!(p2.alias.is_empty());
    }
}

#[cfg(test)]
mod nyaa_gate_tests {
    use super::*;

    #[test]
    fn nyaa_off_builds_no_categories_and_on_matches_the_quality_table() {
        let mut config = Config {
            allow_non_english: true,
            ..Default::default()
        };
        assert_eq!(
            nyaa_search_categories(&config, "TV"),
            quality::nyaa_categories_for_format("TV", true)
        );
        config.allow_non_english = false;
        assert_eq!(
            nyaa_search_categories(&config, "MUSIC"),
            quality::nyaa_categories_for_format("MUSIC", false)
        );
        config.nyaa_enabled = false;
        assert!(nyaa_search_categories(&config, "TV").is_empty());
        assert!(nyaa_search_categories(&config, "MUSIC").is_empty());
    }
}

#[cfg(test)]
mod episode_set_tests {
    use super::*;

    fn hit(title: &str, score: i32, is_batch: bool) -> SearchResult {
        SearchResult {
            match_provenance: None,
            release_mapping: None,
            source_guid: String::new(),
            replay_episodes: None,
            title: title.to_string(),
            link: String::new(),
            magnet: String::new(),
            torrent: String::new(),
            size: String::new(),
            size_bytes: 0,
            seeders: 1,
            leechers: 0,
            downloads: 0,
            group: String::new(),
            resolution: "1080".to_string(),
            quality_label: String::new(),
            source: String::new(),
            web_kind: String::new(),
            is_remux: false,
            is_bdmv: false,
            is_batch,
            is_trusted: false,
            score,
            info_hash: String::new(),
            score_breakdown: Vec::new(),
            upload_date: String::new(),
            published_at: None,
            indexer_id: None,
            indexer_name: String::new(),
        }
    }

    #[test]
    fn backfill_priority_respects_shifted_ranges_seasons_and_target_quality() {
        let detail = super::tests::detail(1, "Quiet Horizon", "", "");
        let aliases = collect_aliases(&detail);
        let siblings = SiblingRejectPrecompute::build(&aliases, &[]);
        let cfg = Config {
            media_requirements_enabled: true,
            target_resolution: "1080".into(),
            ..Config::default()
        };
        let priority = |label: &str, resolution: &str| {
            let mut candidate = hit(&format!("Quiet Horizon {label}"), 1, true);
            candidate.resolution = resolution.into();
            published_packs::backfill_priority(&detail, &candidate, &aliases, &siblings, &cfg)
        };
        let full = priority("(01-12)", "1080");
        assert_eq!(priority("13 ~ 24", "1080"), full);
        assert_eq!(priority("S01E01-E12", "1080"), full);
        assert!(full < priority("S01", "720"));
        assert!(priority("S01", "1080") < priority("Season 2", "1080"));
        assert!(priority("S01", "1080") < priority("(01-06)", "1080"));
    }

    #[tokio::test]
    async fn scheduled_lookups_progress_past_evicted_hashes_and_ranking_changes() {
        let db = crate::test_support::in_memory_pool().await;
        let sid = crate::test_support::seed_series(&db, 701, "Quiet Horizon").await;
        let detail = super::tests::detail(701, "Quiet Horizon", "", "");
        let aliases = collect_aliases(&detail);
        let siblings = SiblingRejectPrecompute::build(&aliases, &[]);
        let mut visited = HashSet::new();
        for turn in 0..36 {
            let mut rows: Vec<_> = (0..100)
                .map(|n| {
                    let mut row = hit("Quiet Horizon (01-12)", 100 - n, true);
                    row.info_hash = format!("{n:040x}");
                    row.match_provenance = Some(MatchProvenance {
                        kind: MatchKind::Verbatim,
                        phase: MatchPhase::Primary,
                        alias: String::new(),
                        ratio: 1.0,
                    });
                    row
                })
                .collect();
            let mut scope = BatchLookups::default();
            scope.resume_discovery(&db, sid, 701, 0).await.unwrap();
            if turn == 1 {
                rows.swap(1, 3);
            }
            published_packs::order_lookups(
                &detail,
                &mut rows,
                &aliases,
                &siblings,
                &Config::default(),
                scope.lookup_turn(),
            );
            let window = scope.discovery.as_ref().unwrap();
            window.prioritize_unseen(&mut rows);
            for row in &rows[..3] {
                if turn == 1 {
                    assert!(!visited.contains(&row.info_hash));
                }
                window.note_unmarked(&row.info_hash);
                visited.insert(row.info_hash.clone());
            }
            scope.finish_discovery(&db).await.unwrap();
        }
        assert_eq!(visited.len(), 100);
        for (provider, grab) in [(702, 0), (701, 1)] {
            let mut other = BatchLookups::default();
            other
                .resume_discovery(&db, sid, provider, grab)
                .await
                .unwrap();
            assert_eq!(other.lookup_turn(), 0);
            let mut probe = hit("Quiet Horizon", 1, true);
            for hash in &visited {
                probe.info_hash.clone_from(hash);
                assert_eq!(other.discovery.as_ref().unwrap().last_seen(&probe), None);
            }
        }
    }

    #[test]
    fn upgrade_lookups_start_with_matching_season_then_advance_each_budget() {
        let detail = super::tests::detail(1, "Quiet Horizon Season 3 Part 2", "", "");
        let aliases = collect_aliases(&detail);
        let siblings = SiblingRejectPrecompute::build(&aliases, &[]);
        let mut hits = vec![];
        for phase in [MatchPhase::Franchise, MatchPhase::BatchProbe] {
            for n in 0..6 {
                let title = if n < 3 {
                    "Quiet Horizon Season 2"
                } else {
                    "Quiet Horizon Season 3 Part 2"
                };
                let mut candidate = hit(title, 100 - n, true);
                candidate.match_provenance = Some(MatchProvenance {
                    kind: MatchKind::Fuzzy,
                    phase,
                    alias: String::new(),
                    ratio: 1.0,
                });
                hits.push(candidate);
            }
        }
        for turn in 0..3 {
            let mut rows = hits.clone();
            published_packs::order_lookups(
                &detail,
                &mut rows,
                &aliases,
                &siblings,
                &Config::default(),
                turn,
            );
            for phase in [MatchPhase::Franchise, MatchPhase::BatchProbe] {
                let first: Vec<_> = rows
                    .iter()
                    .filter(|c| c.match_provenance.as_ref().unwrap().phase == phase)
                    .take(3)
                    .map(|c| c.score)
                    .collect();
                assert_eq!(
                    first,
                    if turn == 1 {
                        vec![100, 99, 98]
                    } else {
                        vec![97, 96, 95]
                    }
                );
            }
        }
    }

    #[test]
    fn requirements_target_resolution_beats_source_and_format_scores() {
        let cfg = Config {
            media_requirements_enabled: true,
            target_resolution: "1080".into(),
            ..Config::default()
        };
        let mut hits = vec![
            hit("[BD] Show - 01 (720p)", 10_000, false),
            hit("[WEB] Show - 01 (1080p)", 5, false),
            hit("[BD] Show - 01 (2160p)", 20_000, false),
        ];
        hits[0].resolution = "720".into();
        hits[2].resolution = "2160".into();
        sort_automatic_candidates(&mut hits, &cfg);
        assert!(hits[0].title.contains("1080"));
        assert!(hits[1].title.contains("2160"));
        let mut legacy = cfg;
        legacy.media_requirements_enabled = false;
        sort_automatic_candidates(&mut hits, &legacy);
        assert_eq!(hits[0].score, 20_000);
    }

    #[test]
    fn automatic_strict_title_gate_keeps_the_target_release_despite_omitted_apostrophe() {
        use crate::services::media_requirements::{Observed, Policy};

        let cfg = Config {
            media_requirements_enabled: true,
            target_resolution: "1080".into(),
            required_subtitle_languages: "en".into(),
            ..Config::default()
        };
        let policy = Policy::from_config(&cfg);
        let old = Observed {
            resolution: Resolution::R720p,
            subtitles_satisfied: false,
            audio_satisfied: true,
            present_target_audio: 0,
            wrong_episode: false,
            duration_seconds: Some(1364.676),
        };
        let aliases = vec![
            "My Girlfriend's Friend".into(),
            "Kanojo no Tomodachi".into(),
        ];
        let siblings = SiblingRejectPrecompute::build(&aliases, &[]);
        let mut hits = vec![
            hit(
                "[Doomdos] - Kanojo no Tomodachi - S01E05 [Uncensored] [720p OV WEB-DL] [My Girlfriend's Friend]",
                10_000,
                false,
            ),
            hit(
                "[ToonsHub] My Girlfriends Friend S01E05 REPACK 1080p UNCENSORED ADN WEB-DL AAC2.0 H.264 (Kanojo no Tomodachi, Multi-Subs)",
                1,
                false,
            ),
            hit(
                "[Group] My Girlfriends Friend S02E05 [1080p]",
                50_000,
                false,
            ),
        ];
        hits[0].resolution = "720".into();
        let eligible = |candidate: &SearchResult, classification: &ClassificationResult| {
            policy
                .judge_candidate(&old, classification, &candidate.title)
                .is_ok()
        };
        hits.retain(|candidate| {
            classify_match(
                &candidate.title,
                &aliases,
                &siblings,
                &SearchTarget::Episode(5),
                1,
                false,
                0,
            )
            .is_some_and(|matched| matched.kind == MatchKind::Verbatim)
                && !names_more_than_the_series(&candidate.title, &aliases)
                && passes_presearch_requirements(
                    candidate,
                    Some(Resolution::R720p),
                    Some(&eligible),
                )
        });
        assert_eq!(
            hits.len(),
            2,
            "both correct-episode editions must reach ranking"
        );
        sort_automatic_candidates(&mut hits, &cfg);
        assert!(hits[0].title.starts_with("[ToonsHub]"));
        assert_eq!(hits[0].resolution, "1080");
    }

    #[test]
    fn requirements_floor_and_upgrade_filter_leave_eligible_alternative() {
        let mut candidates = vec![
            hit("[BD] Show - 01 (720p)", 10_000, false),
            hit("[WEB] Show - 01 (1080p)", 5, false),
        ];
        candidates[0].resolution = "720".into();
        let eligible = |_: &SearchResult, classification: &ClassificationResult| {
            classification.resolution == Resolution::R1080p
        };
        candidates.retain(|result| {
            passes_presearch_requirements(result, Some(Resolution::R720p), Some(&eligible))
        });
        assert_eq!(candidates.len(), 1);
        assert!(candidates[0].title.contains("1080"));
        assert!(!passes_presearch_requirements(
            &hit("[BD] Show - 01 (480p)", 999, false),
            Some(Resolution::R720p),
            None
        ));
    }

    #[test]
    fn requirements_use_configured_non_english_languages_and_target() {
        let mut cfg = Config {
            media_requirements_enabled: true,
            required_subtitle_languages: "es".into(),
            target_resolution: "2160".into(),
            ..Config::default()
        };
        assert!(allows_non_english(&cfg));
        assert_eq!(preferred_resolution_search_value(&cfg), "2160");
        assert_eq!(
            nyaa_search_categories(&cfg, "TV"),
            quality::nyaa_categories_for_format("TV", true)
        );
        cfg.required_subtitle_languages = "eng".into();
        assert!(!allows_non_english(&cfg));
        cfg.required_subtitle_languages = "es".into();
        cfg.media_requirements_enabled = false;
        assert!(!allows_non_english(&cfg));
    }

    #[test]
    fn requirements_prospective_gate_refuses_numeric_and_reviewed_ranges() {
        use crate::services::media_requirements::{Observed, Policy};
        use crate::services::upgrade::judge_release_with_requirements;
        let cfg = Config {
            media_requirements_enabled: true,
            required_subtitle_languages: "es".into(),
            ..Default::default()
        };
        let policy = Policy::from_config(&cfg);
        let legacy = source::UpgradePolicy::from_config(&cfg);
        let existing = source::classify_release_sync("[A] Show - 01 WEB 1080p", None);
        let incoming = source::classify_release_sync("[B] Show - 01 WEB 1080p", None);
        let observed = Observed {
            resolution: Resolution::R1080p,
            subtitles_satisfied: false,
            audio_satisfied: true,
            present_target_audio: 0,
            wrong_episode: false,
            duration_seconds: None,
        };
        let judge = |result: &SearchResult| {
            judge_release_with_requirements(
                &policy,
                Some(&observed),
                &legacy,
                &[],
                &existing,
                None,
                None,
                &incoming,
                result,
            )
        };
        let mut single = hit("[B] Show - 01 WEB 1080p", 1, false);
        assert!(judge(&single).is_ok());
        let range = hit("[B] Show - S01E01-E02 WEB 1080p", 1, false);
        assert_eq!(judge(&range), Err(source::UpgradeRejection::SpanNotCovered));
        single.replay_episodes = Some(vec![1, 2]);
        assert_eq!(
            judge(&single),
            Err(source::UpgradeRejection::SpanNotCovered)
        );
        single.replay_episodes = None;
        single.release_mapping=Some(serde_json::from_value(serde_json::json!({"version":1,"anilist_id":1,"tv_series":true,"source_first":1,"source_last":2,"target_first":1,"source_season":1,"basis":"season_relative"})).unwrap());
        assert_eq!(
            judge(&single),
            Err(source::UpgradeRejection::SpanNotCovered)
        );
        single.release_mapping = None;
        let mut raw = incoming.clone();
        raw.is_bdmv = true;
        assert_eq!(
            judge_release_with_requirements(
                &policy,
                Some(&observed),
                &legacy,
                &[],
                &existing,
                None,
                None,
                &raw,
                &single
            ),
            Err(source::UpgradeRejection::BdmvCrossing)
        );
        let unknown = hit("[B] Show - 01", 1, false);
        let eligible = |result: &SearchResult, classification: &ClassificationResult| {
            judge_release_with_requirements(
                &policy,
                Some(&observed),
                &legacy,
                &[],
                &existing,
                None,
                None,
                classification,
                result,
            )
            .is_ok()
        };
        let mut unknown = unknown;
        unknown.resolution.clear();
        assert!(!passes_presearch_requirements(
            &unknown,
            Some(Resolution::R720p),
            Some(&eligible)
        ));
    }

    #[test]
    fn keeps_wanted_singles_drops_batches_orders_by_episode_then_score() {
        let wanted: HashSet<i32> = [3, 4, 5].into_iter().collect();
        let hits = select_episode_set_hits(
            vec![
                hit("[A] Show - 04 (1080p)", 50, false),
                hit("[B] Show - 03 (1080p)", 40, false),
                hit("[C] Show - 03 (720p)", 90, false),
                hit("[D] Show - 01-12 (Batch)", 999, true),
                hit("[E] Show - 07 (1080p)", 80, false),
                hit("[F] Show - 04-05 (1080p)", 10, false),
                hit("[G] Show (Movie)", 70, false),
            ],
            &wanted,
            0,
        );
        let titles: Vec<&str> = hits.iter().map(|h| h.result.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "[C] Show - 03 (720p)",
                "[B] Show - 03 (1080p)",
                "[A] Show - 04 (1080p)",
                "[F] Show - 04-05 (1080p)",
            ]
        );
        assert_eq!(
            hits[3].episodes,
            vec![4, 5],
            "a multi-episode file lists every wanted episode it holds"
        );
    }

    #[test]
    fn absolute_numbering_reaches_the_relative_target() {
        // JJK S3 E9 shipped as "Jujutsu Kaisen - 56" with offset 47.
        let wanted: HashSet<i32> = [9].into_iter().collect();
        let hits = select_episode_set_hits(
            vec![hit("[S] Jujutsu Kaisen - 56 (1080p)", 1, false)],
            &wanted,
            47,
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].episodes, vec![9]);
    }

    #[test]
    fn a_title_ending_in_a_digit_with_a_revision_names_one_episode() {
        // The loose release parser read `Chihayafuru 2 - 05v2` as the
        // range 2-5 and offered episodes 2-4 a file that holds only 5.
        let wanted: HashSet<i32> = [2, 3, 4, 5].into_iter().collect();
        let hits = select_episode_set_hits(
            vec![
                hit("[HorribleSubs] Chihayafuru 2 - 05v2 [720p].mkv", 1, false),
                hit("[HorribleSubs] Chihayafuru 2 - 5 [720p].mkv", 1, false),
                hit("[Group] Show - OVA 02 (1080p).mkv", 1, false),
            ],
            &wanted,
            0,
        );
        assert_eq!(
            hits.len(),
            2,
            "{:?}",
            hits.iter().map(|h| &h.result.title).collect::<Vec<_>>()
        );
        assert_eq!(hits[0].episodes, vec![5]);
        assert_eq!(hits[1].episodes, vec![5]);
    }
}
