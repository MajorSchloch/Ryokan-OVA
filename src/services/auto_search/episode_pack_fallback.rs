use sqlx::SqlitePool;

use super::{
    BatchLookups, BatchSearchMode, CandidateFilter, MatchPhase, MatchProvenance, SearchTarget,
    collect_scored_batches_for_target_filtered, entry_pack_proof, published_packs, source,
};
use crate::models::{config::Config, grabbed_torrents};
use crate::services::anilist::AnimeDetail;
use crate::services::custom_formats::CompiledCustomFormat;
use crate::services::nyaa::{self, SearchResult};
use crate::services::release_numbering::ReleaseMapping;
use crate::services::source_numbering::{BoundSourceProof, loader::narrow_for_target};

const PUBLICATION_LIMIT: usize = 3;

pub(crate) type AdditionalPackEpisodes<'a> =
    &'a (dyn Fn(i32, &SearchResult, &source::ClassificationResult) -> bool + Sync);

/// Search once for a complete, proven release and keep only the missing
/// episodes. A range in a listing or a proof for just part of the entry
/// cannot make a candidate eligible.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn find_finished_backfill_packs(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    cfs: &[CompiledCustomFormat],
    indexers_cache: &crate::IndexerCache,
    wanted: &[i32],
    mirrors: &mut Vec<SearchResult>,
    shared: Option<std::sync::Arc<super::ProviderResponses>>,
) -> (Vec<SearchResult>, Vec<String>) {
    let count = detail.episodes.unwrap_or_default();
    let mut wanted = wanted.to_vec();
    wanted.sort_unstable();
    wanted.dedup();
    if !detail.is_finished()
        || !published_packs::supports(detail)
        || wanted.len() < 2
        || wanted.iter().any(|episode| !(1..=count).contains(episode))
    {
        return (Vec::new(), Vec::new());
    }
    let lookups = BatchLookups::for_missing_pack(shared);
    let (candidates, mut diagnostics) = collect_scored_batches_for_target_filtered(
        db,
        detail,
        config,
        &SearchTarget::Single,
        cfs,
        indexers_cache,
        BatchSearchMode::FinishedBackfill,
        None,
        Some(&lookups),
        config.media_requirements_enabled.then_some(mirrors),
        None,
    )
    .await;

    let mut packs = Vec::new();
    for mut candidate in candidates {
        if candidate.replay_episodes.is_some() {
            continue;
        }
        let Some(proof) = candidate
            .release_mapping
            .as_ref()
            .and_then(ReleaseMapping::bound_source)
        else {
            continue;
        };
        let mapping = match finished_backfill_selection(proof, detail.id, count, &wanted)
            .and_then(|selection| ReleaseMapping::from_bound_source(&selection))
            .and_then(ReleaseMapping::into_missing_backfill)
        {
            Ok(mapping) => mapping,
            Err(reason) => {
                diagnostics.push(reason);
                continue;
            }
        };
        if let Err(reason) = grabbed_torrents::ensure_automatic_compatibility(
            db,
            &candidate.info_hash,
            detail.id,
            Some(&mapping),
        )
        .await
            && !crate::services::receive_only::eligible(db, Some(&mapping), true).await
        {
            diagnostics.push(reason);
            continue;
        }
        let phase = candidate
            .match_provenance
            .as_ref()
            .map_or(MatchPhase::BatchProbe, |provenance| provenance.phase);
        candidate.match_provenance = Some(
            if proof.origin().is_ok_and(|origin| origin.is_automatic()) {
                MatchProvenance::automatic_source(phase)
            } else {
                MatchProvenance::reviewed_source(phase)
            },
        );
        candidate.is_batch = true;
        candidate.release_mapping = Some(mapping);
        packs.push(candidate);
    }
    if packs.is_empty() {
        for (root, label) in [(true, "Franchise packs"), (false, "Release packs")] {
            if let Some(summary) = lookups.upgrade_proofs(root).publication_summary().await {
                diagnostics.insert(0, format!("{label} for {} · {summary}", detail.id));
            }
        }
    }
    prefer_target_packs(&mut packs, config);
    (packs, super::dedupe_strings(diagnostics))
}

pub(crate) fn finished_backfill_selection(
    proof: &BoundSourceProof,
    owner: i64,
    count: i32,
    wanted: &[i32],
) -> Result<BoundSourceProof, String> {
    if proof.target_anilist_id != owner
        || proof
            .selected_files
            .iter()
            .any(|file| file.target_first != file.target_last)
        || proof.episodes().into_iter().ne(1..=count)
    {
        return Err(
            "Episode mapping: pack does not prove one file for every episode of this release"
                .into(),
        );
    }
    let names: Vec<_> = proof
        .selected_files
        .iter()
        .filter(|file| wanted.binary_search(&file.target_first).is_ok())
        .map(|file| file.name.clone())
        .collect();
    let selection = proof.narrow_to(&names)?;
    if selection.selected_files.len() != wanted.len() || selection.episodes() != wanted {
        return Err("Episode mapping: pack does not identify the exact missing files".into());
    }
    Ok(selection)
}

/// Search with the batch query shape but return only one proven video.
/// Call after the eligible standalone search misses. The returned mapping
/// requires the strict metadata-only torrent dispatch and import checks.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn find_single_episode_batch_fallback(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    target: &SearchTarget,
    cfs: &[CompiledCustomFormat],
    indexers_cache: &crate::IndexerCache,
    eligible: Option<CandidateFilter<'_>>,
    lookups: Option<&BatchLookups>,
    missing: &[i32],
    range_checks: Option<&mut Vec<SearchResult>>,
) -> (Option<SearchResult>, Vec<String>) {
    let (choices, diagnostics) = find_episode_batch_choices(
        db,
        detail,
        config,
        target,
        cfs,
        indexers_cache,
        eligible,
        lookups,
        None,
        missing,
        range_checks,
    )
    .await;
    (choices.into_iter().next(), diagnostics)
}

/// A scheduled upgrade can narrow a full proof to several requested files.
/// Missing episode recovery uses the same search with a single selection.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn find_episode_batch_choices(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    target: &SearchTarget,
    cfs: &[CompiledCustomFormat],
    indexers_cache: &crate::IndexerCache,
    eligible: Option<CandidateFilter<'_>>,
    lookups: Option<&BatchLookups>,
    additional: Option<AdditionalPackEpisodes<'_>>,
    missing: &[i32],
    range_checks: Option<&mut Vec<SearchResult>>,
) -> (Vec<SearchResult>, Vec<String>) {
    let SearchTarget::Episode(episode) = *target else {
        return (Vec::new(), Vec::new());
    };
    if episode <= 0 || !published_packs::supports(detail) {
        return (Vec::new(), Vec::new());
    }
    let eligible_group = |candidate: &SearchResult, classified: &source::ClassificationResult| {
        additional.is_none_or(|allows| allows(episode, candidate, classified))
    };
    let (candidates, mut diagnostics) = collect_scored_batches_for_target_filtered(
        db,
        detail,
        config,
        &SearchTarget::Single,
        cfs,
        indexers_cache,
        if additional.is_some() || missing.len() >= 2 {
            BatchSearchMode::UpgradeFallback
        } else {
            BatchSearchMode::EpisodeFallback
        },
        additional.map(|_| &eligible_group as CandidateFilter<'_>),
        lookups,
        None,
        range_checks,
    )
    .await;

    use super::PackReason;
    let note = |row: &SearchResult, reason| {
        if let Some(scope) = lookups {
            scope.note(row, reason);
        }
    };
    let mut candidates = candidates;
    prefer_target_packs(&mut candidates, config);
    let mut choices = Vec::new();
    let retry = lookups.and_then(|l| l.retry.as_ref());
    for row in &candidates {
        note(row, PackReason::Waiting);
    }
    let mut fetched = 0;
    for mut candidate in candidates {
        let existing = candidate
            .release_mapping
            .as_ref()
            .and_then(ReleaseMapping::bound_source);
        let full_proof = existing
            .filter(|_| additional.is_some() || missing.len() >= 2)
            .cloned();
        let proof = match existing {
            Some(proof) => narrow_for_target(proof, target),
            None => {
                // A fresh single-file entry proof can never satisfy a private
                // retry's AutomaticUnique requirement, even for one episode.
                if retry.is_some()
                    || candidate.indexer_id.is_some()
                    || candidate.replay_episodes.is_some()
                    || !candidate.is_batch
                    || fetched == PUBLICATION_LIMIT
                {
                    note(
                        &candidate,
                        if fetched == PUBLICATION_LIMIT {
                            PackReason::Budget
                        } else {
                            PackReason::PrivateProof
                        },
                    );
                    continue;
                }
                let Some(url) = nyaa::view_page_url(&candidate.link) else {
                    note(&candidate, PackReason::Unavailable);
                    continue;
                };
                fetched += 1;
                entry_pack_proof(db, detail, &candidate.info_hash, &url, episode).await
            }
        };
        let proof = match proof {
            Ok(proof) if exact_wanted_file(&proof, detail.id, episode) => proof,
            Ok(_) => {
                note(&candidate, PackReason::Coverage);
                continue;
            }
            Err(reason) => {
                note(&candidate, PackReason::mapping(&reason));
                diagnostics.push(reason);
                continue;
            }
        };
        let mapping = match ReleaseMapping::from_bound_source(&proof) {
            Ok(mapping) => mapping,
            Err(reason) => {
                note(&candidate, PackReason::mapping(&reason));
                diagnostics.push(reason);
                continue;
            }
        };
        let incoming = source::classify_release(
            db,
            &candidate.title,
            Some(&candidate.resolution),
            Some(source::NyaaContext {
                info_hash: &candidate.info_hash,
                view_url: &candidate.link,
                is_batch: true,
            }),
            Some(source::SeriesContext {
                status: &detail.status,
                season_year: detail.season_year,
                end_year: detail.end_year,
            }),
        )
        .await;
        candidate.is_batch = false;
        candidate.release_mapping = Some(mapping);
        if eligible.is_some_and(|allows| !allows(&candidate, &incoming)) {
            if additional.is_none() {
                note(&candidate, PackReason::Policy);
            }
            continue;
        }
        if let (Some(full), Some(allows)) = (&full_proof, additional) {
            let selection = select_upgrade_files(full, episode, |number| {
                allows(number, &candidate, &incoming)
            });
            match selection.and_then(|selection| {
                let mapping = ReleaseMapping::from_bound_source(&selection)?;
                if selection.selected_files.len() > 1 {
                    mapping.into_grouped_upgrade()
                } else {
                    Ok(mapping)
                }
            }) {
                Ok(mapping) => {
                    candidate.is_batch = mapping.episodes().len() > 1;
                    candidate.release_mapping = Some(mapping);
                }
                Err(reason) => {
                    note(&candidate, PackReason::mapping(&reason));
                    diagnostics.push(reason);
                    continue;
                }
            }
        }
        if candidate.replay_episodes.is_none()
            && missing.len() >= 2
            && missing.contains(&episode)
            && let Some(full) = &full_proof
            && let Ok(selected) = finished_backfill_selection(
                full,
                detail.id,
                detail.episodes.unwrap_or_default(),
                missing,
            )
        {
            let mapping = ReleaseMapping::from_bound_source(&selected)
                .and_then(ReleaseMapping::into_missing_backfill);
            match mapping {
                Ok(mapping) => {
                    candidate.release_mapping = Some(mapping);
                    candidate.is_batch = true;
                }
                Err(reason) => {
                    note(&candidate, PackReason::mapping(&reason));
                    diagnostics.push(reason);
                    continue;
                }
            }
        }
        let mapping = candidate.release_mapping.as_ref();
        // Check before truncating the private inspection window. A higher
        // ranked, incompatible pack must not crowd out a usable source.
        if (retry.is_some()
            || (additional.is_some() && crate::services::receive_only::configured()))
            && let Some(bound) = mapping.and_then(ReleaseMapping::bound_source)
            && bound.origin() == Ok(crate::services::source_numbering::ProofOrigin::AutomaticUnique)
            && !crate::services::receive_only::compatible_paths(&bound.published_files)
        {
            note(&candidate, PackReason::UnsafePath);
            continue;
        }
        if let Some(retry) = retry {
            // A private rotation can never claim only part of its current selection.
            let Some(proof) = mapping.and_then(ReleaseMapping::bound_source).filter(|p| {
                p.origin() == Ok(crate::services::source_numbering::ProofOrigin::AutomaticUnique)
            }) else {
                note(&candidate, PackReason::PrivateProof);
                continue;
            };
            if proof.episodes() != retry.wanted {
                note(&candidate, PackReason::Coverage);
                continue;
            }
            if incoming.resolution == source::Resolution::Unknown
                && !unlabelled_files_allow_inspection(proof, config)
            {
                note(&candidate, PackReason::FileQuality);
                continue;
            }
        }
        if let Err(reason) = grabbed_torrents::ensure_automatic_compatibility(
            db,
            &candidate.info_hash,
            detail.id,
            mapping,
        )
        .await
        {
            let retained = if let Some(retry) = retry
                && let Some(proof) = mapping.and_then(ReleaseMapping::bound_source)
                && let Ok(mut connection) = db.acquire().await
            {
                matches!(
                    crate::services::receive_only::verified_parent(
                        &mut connection,
                        proof,
                        true,
                        retry.replacing,
                    )
                    .await,
                    Ok(Some(_))
                )
            } else {
                false
            };
            if !retained {
                note(&candidate, PackReason::Ownership);
                diagnostics.push(reason);
                continue;
            }
        }
        let phase = candidate
            .match_provenance
            .as_ref()
            .map_or(MatchPhase::BatchProbe, |provenance| provenance.phase);
        candidate.match_provenance = Some(
            if proof.origin().is_ok_and(|origin| origin.is_automatic()) {
                MatchProvenance::automatic_source(phase)
            } else {
                MatchProvenance::reviewed_source(phase)
            },
        );
        note(
            &candidate,
            if retry.is_some() {
                PackReason::Waiting
            } else {
                PackReason::Selected
            },
        );
        choices.push(candidate);
        if retry.is_none()
            || retry.is_some_and(|r| r.turn == 0 && choices.len() == PUBLICATION_LIMIT)
        {
            break;
        }
    }
    if let Some(retry) = retry {
        // Cached proofs can outnumber this turn's native checks. Cycle
        // through them too, so stale client entries cannot starve the rest.
        // Rotate a single window so stale high-ranked candidates cannot
        // monopolize the budget. Prefer labelled choices within that window.
        next_inspection_window(&mut choices, retry.turn);
        prefer_target_packs(&mut choices, config);
    }
    (choices, super::dedupe_strings(diagnostics))
}

// A missing label is not a pass. Contrary file or folder claims can veto
// the private trial, but only measured streams can establish an upgrade.
fn unlabelled_files_allow_inspection(proof: &BoundSourceProof, cfg: &Config) -> bool {
    use source::Resolution;
    let target = Resolution::from_str(&cfg.target_resolution);
    proof.selected_files.iter().all(|file| {
        file.name.split('/').all(|part| {
            let c = crate::services::source_filename::classify_filename(part);
            !c.is_bdmv
                && !c.evidence.iter().any(|e| e.source == source::Source::Dvd)
                && (c.resolution == Resolution::Unknown || c.resolution.rank() >= target.rank())
        })
    })
}

fn next_inspection_window<T>(choices: &mut Vec<T>, turn: u32) {
    if choices.len() > PUBLICATION_LIMIT {
        let start = (turn as usize % choices.len().div_ceil(PUBLICATION_LIMIT)) * PUBLICATION_LIMIT;
        choices.rotate_left(start);
        choices.truncate(PUBLICATION_LIMIT);
    }
}

fn select_upgrade_files(
    proof: &BoundSourceProof,
    requested: i32,
    eligible: impl Fn(i32) -> bool,
) -> Result<BoundSourceProof, String> {
    let names: Vec<_> = proof
        .selected_files
        .iter()
        .filter(|file| {
            file.target_first == file.target_last
                && (file.target_first == requested || eligible(file.target_first))
        })
        .map(|file| file.name.clone())
        .collect();
    proof.narrow_to(&names)
}

fn exact_wanted_file(proof: &BoundSourceProof, owner: i64, episode: i32) -> bool {
    proof.target_anilist_id == owner
        && proof.selected_files.len() == 1
        && proof.episodes() == [episode]
}

/// Keep the existing score order inside each resolution group. Import verifies the actual file.
fn prefer_target_packs(candidates: &mut [SearchResult], cfg: &Config) {
    use crate::services::source::Resolution;
    if cfg.media_requirements_enabled {
        let target = Resolution::from_str(&cfg.target_resolution);
        candidates.sort_by_key(|candidate| {
            Resolution::from_str(&candidate.resolution).rank() < target.rank()
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::source_numbering::tests::lagoon_proof;

    #[test]
    fn cached_proofs_cannot_hide_a_later_pack_when_native_checks_fail() {
        let mut choices = vec![1, 2, 3, 4, 5];
        next_inspection_window(&mut choices, 1);
        assert_eq!(choices, vec![4, 5, 1]);
    }

    #[test]
    fn private_trial_vetoes_contradictory_selected_files_and_folders() {
        let cfg = Config {
            target_resolution: "1080p".into(),
            ..Config::default()
        };
        let mut proof = lagoon_proof();
        for file in &mut proof.selected_files {
            file.name = format!("Season/E{:02}.mkv", file.source_first);
        }
        assert!(unlabelled_files_allow_inspection(&proof, &cfg));
        for bad in [
            "720p/E01.mkv",
            "Season/E01 [480p].mkv",
            "Season/E01 [DVD].mkv",
            "BDMV/E01.mkv",
        ] {
            proof.selected_files.last_mut().unwrap().name = bad.into();
            assert!(!unlabelled_files_allow_inspection(&proof, &cfg), "{bad}");
        }
    }

    #[test]
    fn failed_labelled_packs_cannot_starve_unknowns() {
        for known in [2, 3] {
            let all: Vec<_> = (0..known + 3).collect();
            let mut seen = std::collections::BTreeSet::new();
            for turn in 0..2 {
                let mut choices = all.clone();
                next_inspection_window(&mut choices, turn);
                seen.extend(choices);
            }
            assert_eq!(seen.into_iter().collect::<Vec<_>>(), all);
        }
    }

    #[test]
    fn finished_backfill_keeps_the_full_manifest_and_only_wanted_owner_files() {
        let proof = lagoon_proof();
        let selection = finished_backfill_selection(&proof, 1519, 12, &[2, 4]).unwrap();

        assert_eq!(selection.episodes(), [2, 4]);
        assert_eq!(selection.published_files, proof.published_files);
        assert_eq!(
            selection.selected_indices(&proof.published_files).unwrap(),
            [13, 15]
        );
        assert!(finished_backfill_selection(&selection, 1519, 12, &[2, 4]).is_err());
        assert!(finished_backfill_selection(&proof, 889, 12, &[2, 4]).is_err());
    }
}
