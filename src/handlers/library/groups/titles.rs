//! Old franchise folders can inherit the first premiere's title. Correct a
//! movie label only when the tracked TV owner supplies both sides of the match.
use crate::services::media::sanitize_folder_name;
use sqlx::{Row, SqlitePool};
use std::collections::HashMap;

fn movie_base(name: &str) -> Option<&str> {
    [
        " (Movie)",
        " (Film)",
        " - The Movie",
        " The Movie",
        " Movie",
    ]
    .into_iter()
    .find_map(|suffix| {
        let at = name.len().checked_sub(suffix.len())?;
        name.get(at..)?
            .eq_ignore_ascii_case(suffix)
            .then(|| &name[..at])
    })
    .filter(|base| !base.trim().is_empty())
}

/// Use the owner's direct provider relations, never synthetic inverse links
/// or titles from unrelated branches. One query for the entire poster grid.
pub(super) async fn television_titles(
    db: &SqlitePool,
    page: Option<&str>,
) -> Result<HashMap<String, String>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT f.page_id, f.folder, s.title_english, s.title_romaji, s.title_native,
                 r.title_english AS movie_english, r.title_romaji AS movie_romaji, r.title_native AS movie_native
          FROM library_franchises f
          JOIN library_franchise_members m ON m.folder = f.folder AND m.provider_id = f.owner_provider_id
          JOIN series s ON s.anilist_id = m.provider_id
          JOIN series_relations_cache r ON r.series_id = s.id
          WHERE f.page_id IS NOT NULL AND s.format IN ('TV','TV_SHORT','ONA') AND s.anilist_id > 0
            AND r.relation_type = 'PREQUEL' AND r.format = 'MOVIE' AND r.media_type = 'ANIME'
            AND r.related_provider_id > 0 AND r.related_provider_id != s.anilist_id
            AND NOT EXISTS (SELECT 1 FROM series_relations_cache other
                             WHERE other.series_id = s.id AND other.related_provider_id = r.related_provider_id
                               AND other.media_type = 'ANIME' AND other.relation_type != 'PREQUEL')
            AND NOT EXISTS (SELECT 1 FROM library_franchise_members other
                             WHERE other.provider_id = r.related_provider_id AND other.folder != f.folder)
            AND (?1 IS NULL OR f.page_id = ?1)",
    )
    .bind(page)
    .fetch_all(db)
    .await?;
    let mut titles = HashMap::new();
    for row in rows {
        let saved: &str = row.get("folder");
        let Some(base) = movie_base(saved) else {
            continue;
        };
        if !["movie_english", "movie_romaji", "movie_native"]
            .into_iter()
            .any(|key| sanitize_folder_name(row.get(key)).eq_ignore_ascii_case(saved))
        {
            continue;
        }
        let mut matches = ["title_english", "title_romaji", "title_native"]
            .into_iter()
            .map(|key| row.get::<&str, _>(key).trim())
            .filter(|name| {
                !name.is_empty()
                    && !name.chars().any(char::is_control)
                    && sanitize_folder_name(name).eq_ignore_ascii_case(base)
            });
        let Some(title) = matches.next() else {
            continue;
        };
        let unique = matches.all(|name| name.eq_ignore_ascii_case(title));
        // Two plausible prequels or a lossy folder-name collision are ambiguous.
        titles
            .entry(row.get::<String, _>("page_id"))
            .and_modify(|slot| *slot = None)
            .or_insert_with(|| unique.then(|| title.to_owned()));
    }
    Ok(titles
        .into_iter()
        .filter_map(|(id, name)| Some((id, name?)))
        .collect())
}

pub(in crate::handlers::library) async fn breadcrumb(
    db: &SqlitePool,
    page: &str,
    saved: String,
) -> Result<String, sqlx::Error> {
    if movie_base(&saved).is_none() {
        return Ok(saved);
    }
    Ok(television_titles(db, Some(page))
        .await?
        .remove(page)
        .unwrap_or(saved))
}
