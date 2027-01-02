//! Filename and slot guards for series, special, OVA and movie imports without a source proof.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use sqlx::SqlitePool;

use crate::models::{metadata_cache, series};
use crate::services::auto_search;
use crate::services::release_numbering::source_identity_name;

fn titles(row: &series::Series) -> [&str; 4] {
    [
        &row.title,
        &row.title_romaji,
        &row.title_english,
        &row.title_native,
    ]
}

fn canonical_heading(title: &str) -> Option<String> {
    source_identity_name(title, false).ok()
}

pub(super) struct Candidate<'a> {
    pub name: &'a str,
    pub listing: Option<&'a str>,
    pub mapped_end: Option<i32>,
    pub has_route: bool,
}

impl Candidate<'_> {
    fn validate_movie(&self, row: &series::Series, claimed: &[i32]) -> Result<(), String> {
        use crate::services::media::parse_episode_span;
        let base = Path::new(self.name)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(self.name);
        let span = parse_episode_span(&base.to_lowercase());
        if !self.has_route
            && (span.is_some_and(|s| s.season == Some(0))
                || self
                    .listing
                    .and_then(|name| parse_episode_span(&name.to_lowercase()))
                    .is_some_and(|s| s.season == Some(0)))
        {
            return Err(format!(
                "Episode mapping: no verified feature assignment for '{base}'; review its source numbering"
            ));
        }
        let end = if let Some(end) = self.mapped_end {
            Some(end)
        } else {
            span.or_else(|| super::span_from_grab_episodes(claimed))
                .map(|span| {
                    super::resolve_episode(span, None, row.cumulative_prior_episodes, claimed, 1)
                })
                .transpose()?
                .map(|slot| slot.episode_last)
        };
        if end.is_some_and(|end| end != 1) {
            return Err(format!(
                "Episode mapping: '{base}' exceeds this movie's single local episode; review its source numbering"
            ));
        }
        Ok(())
    }
}

/// A series title in a filename is stronger evidence than a label on the
/// indexer. Preserve the existing path for files without a distinct title
/// and for explicit routes whose files actually name their destination.
pub(super) async fn validate<'a>(
    db: &SqlitePool,
    claimed: &[i32],
    files: impl Iterator<Item = (i64, Candidate<'a>)>,
) -> Result<(), String> {
    let mut by_series = BTreeMap::<i64, Vec<Candidate>>::new();
    for (series_id, candidate) in files {
        by_series.entry(series_id).or_default().push(candidate);
    }

    let mut special_entries = Vec::new();
    for (&series_id, files) in &by_series {
        let row = series::get_by_id(db, series_id)
            .await
            .map_err(|e| format!("Episode mapping: cannot check the episode's owner: {e}"))?;
        let Some(row) = row else { continue };
        if crate::services::release_numbering::regular_episode_format(&row.format, row.episodes) {
            let titles =
                crate::services::release_numbering::SeasonTitles::load(db, row.anilist_id).await?;
            for candidate in files {
                // In ordinary packs the edition may only appear on the directory.
                if crate::services::release_numbering::directors_cut(candidate.name) {
                    titles.check(candidate.name)?;
                }
                if let Some(name) = Path::new(candidate.name)
                    .file_name()
                    .and_then(|n| n.to_str())
                {
                    titles.check(name)?;
                }
                if let Some(listing) = candidate.listing {
                    titles.check(listing)?;
                }
            }
        } else if row.format.eq_ignore_ascii_case("MOVIE") && row.episodes == Some(1) {
            for candidate in files {
                candidate.validate_movie(&row, claimed)?;
            }
        } else if matches!(row.format.as_str(), "OVA" | "SPECIAL") {
            special_entries.push(row);
        }
    }
    if special_entries.is_empty() {
        return Ok(());
    }

    let tracked = series::get_all(db)
        .await
        .map_err(|e| format!("Episode mapping: cannot check sibling release titles: {e}"))?;
    for target in special_entries {
        let mut own: HashSet<_> = titles(&target)
            .into_iter()
            .filter_map(canonical_heading)
            .collect();
        let mut other: HashSet<_> = tracked
            .iter()
            .filter(|row| row.id != target.id && row.anilist_id != target.anilist_id)
            .flat_map(titles)
            .filter_map(canonical_heading)
            .collect();
        if let Ok(Some(cached)) = metadata_cache::get_by_series_id(db, target.id).await
            && cached.provider_id == target.anilist_id
            && cached.detail.id == target.anilist_id
        {
            own.extend(
                auto_search::collect_aliases(&cached.detail)
                    .into_iter()
                    .filter_map(|title| canonical_heading(&title)),
            );
            other.extend(
                cached
                    .detail
                    .relations
                    .iter()
                    .filter(|rel| {
                        rel.id != target.anilist_id && rel.media_type.eq_ignore_ascii_case("ANIME")
                    })
                    .flat_map(|rel| [&rel.title_romaji, &rel.title_english, &rel.title_native])
                    .filter_map(|title| canonical_heading(title)),
            );
        }
        for &Candidate { name, listing, .. } in &by_series[&target.id] {
            let filename = Path::new(name).file_name().and_then(|name| name.to_str());
            let heading = filename
                .and_then(|name| source_identity_name(name, true).ok())
                .or_else(|| {
                    listing.and_then(|title| {
                        source_identity_name(title, true)
                            .ok()
                            .or_else(|| canonical_heading(title))
                    })
                });
            if let Some(heading) = heading
                && other.contains(&heading)
                && !own.contains(&heading)
            {
                return Err(format!(
                    "Episode mapping: the source for '{}' names a different release than '{}'. Review it before import.",
                    filename.unwrap_or(name),
                    target.title
                ));
            }
        }
    }
    Ok(())
}
