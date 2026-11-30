//! Filename identity guard for special and OVA imports without a source proof.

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

/// A series title in a filename is stronger evidence than a label on the
/// indexer. Preserve the existing path for files without a distinct title
/// and for explicit routes whose files actually name their destination.
pub(super) async fn validate<'a>(
    db: &SqlitePool,
    files: impl Iterator<Item = (i64, &'a str, Option<&'a str>)>,
) -> Result<(), String> {
    let mut by_series = BTreeMap::<i64, Vec<(&str, Option<&str>)>>::new();
    for (series_id, name, listing) in files {
        by_series
            .entry(series_id)
            .or_default()
            .push((name, listing));
    }

    let mut special_entries = Vec::new();
    for series_id in by_series.keys().copied() {
        let row = series::get_by_id(db, series_id)
            .await
            .map_err(|e| format!("Episode mapping: cannot check the special's owner: {e}"))?;
        if let Some(row) = row
            && matches!(row.format.as_str(), "OVA" | "SPECIAL")
        {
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
        for &(name, listing) in &by_series[&target.id] {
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
