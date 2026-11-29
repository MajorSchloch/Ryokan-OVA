//! On-demand enrichment for an exact cached release.
use std::collections::HashMap;

use askama::Template;
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
};
use axum_htmx::HxRequest;
use sqlx::SqlitePool;

use crate::{
    AppState,
    handlers::{auth::refuse_cross_site_get, library::languages},
    models::{config, metadata_cache, series},
    services::{
        anilist::{AnimeDetail, RelatedEntry},
        anisearch::{self, AnimeMetadata, LookupError},
        library_link,
    },
};

use super::super::availability::premiere_label;

pub(in crate::handlers::library) fn path(provider_id: i64) -> String {
    format!("{}/anisearch", super::path(provider_id))
}

enum Outcome {
    MissingIdentity,
    NoMatch,
    DifferentEpisodeCount,
    Unavailable(LookupError),
    Found(Box<AnimeMetadata>, HashMap<u64, String>),
}

struct MetadataView {
    lookup_url: String,
    outcome: Outcome,
}

#[derive(Template)]
#[template(path = "partials/library/anisearch_metadata.html")]
struct MetadataPartial<'a> {
    model: &'a MetadataView,
}

#[derive(Template)]
#[template(path = "anisearch_metadata.html")]
struct MetadataPage<'a> {
    model: &'a MetadataView,
    release_url: String,
    page: &'static str,
    title_language: String,
}

impl MetadataView {
    fn dates(&self, start: &Option<String>, end: &Option<String>) -> Option<String> {
        let label = |date: &str| {
            let label = premiere_label(date);
            (label != "TBA").then_some(label)
        };
        match (
            start.as_deref().and_then(label),
            end.as_deref().and_then(label),
        ) {
            (Some(start), Some(end)) if start != end => Some(format!("{start} – {end}")),
            (Some(start), _) => Some(start),
            (None, Some(end)) => Some(format!("Until {end}")),
            (None, None) => None,
        }
    }

    fn language_name<'a>(&self, language: &'a str) -> &'a str {
        languages::CHOICES
            .iter()
            .find_map(|(code, name)| (*code == language).then_some(*name))
            .unwrap_or(language)
    }
}

struct CachedIdentity {
    mal_id: i64,
    episodes: Option<u32>,
    related_titles: HashMap<i64, String>,
}

fn related_candidates(detail: &AnimeDetail) -> HashMap<i64, Option<&RelatedEntry>> {
    let mut candidates: HashMap<i64, Option<&RelatedEntry>> = HashMap::new();
    for related in &detail.relations {
        if let Some(mal_id) = related.id_mal.filter(|id| *id > 0)
            && related.media_type == "ANIME"
            && related.id > 0
            && related.id != detail.id
        {
            candidates
                .entry(mal_id)
                .and_modify(|previous| {
                    if previous.is_some_and(|entry| entry.id != related.id) {
                        *previous = None;
                    }
                })
                .or_insert(Some(related));
        }
    }
    candidates
}

async fn cached_identity(
    db: &SqlitePool,
    provider_id: i64,
) -> Result<Option<CachedIdentity>, sqlx::Error> {
    let mut details = metadata_cache::exact_cached_details(db, &[provider_id]).await?;
    let Some(detail) = details.remove(&provider_id) else {
        return Ok(None);
    };
    let Some(mal_id) = detail
        .id_mal
        .filter(|id| *id > 0 && (provider_id > 0 || provider_id == -*id))
    else {
        return Ok(None);
    };
    let candidates = related_candidates(&detail);
    if candidates.contains_key(&mal_id) {
        return Ok(None);
    }
    let pairs: Vec<_> = std::iter::once((provider_id, mal_id))
        .chain(
            candidates
                .iter()
                .filter_map(|(&mal, detail)| detail.map(|detail| (detail.id, mal))),
        )
        .collect();
    let compatible = series::compatible_cached_mal_pairs(db, &pairs).await?;
    if !compatible.contains(&(provider_id, mal_id)) {
        return Ok(None);
    }
    let related_titles = compatible
        .into_iter()
        .filter_map(|(_, mal)| {
            let related = candidates.get(&mal).copied().flatten()?;
            let title = library_link::pick_title(
                "english",
                &related.title_english,
                &related.title_romaji,
                &related.title_native,
            );
            (!title.is_empty()).then(|| (mal, title.to_owned()))
        })
        .collect();
    let episodes = detail
        .episodes
        .and_then(|count| u32::try_from(count).ok())
        .filter(|count| *count > 0);
    Ok(Some(CachedIdentity {
        mal_id,
        episodes,
        related_titles,
    }))
}

fn title_overlays(local: HashMap<i64, String>, links: &HashMap<i64, u64>) -> HashMap<u64, String> {
    let mut titles = HashMap::new();
    for (mal, title) in local {
        if let Some(&related_id) = links.get(&mal) {
            titles
                .entry(related_id)
                .and_modify(|previous| *previous = None)
                .or_insert(Some(title));
        }
    }
    titles
        .into_iter()
        .filter_map(|(id, title)| title.map(|title| (id, title)))
        .collect()
}

async fn load(db: &SqlitePool, provider_id: i64) -> Outcome {
    let identity = match cached_identity(db, provider_id).await {
        Ok(Some(identity)) => identity,
        Ok(None) => return Outcome::MissingIdentity,
        Err(error) => {
            tracing::debug!(%error, provider_id, "Could not read the aniSearch release identity");
            return Outcome::Unavailable(LookupError::Unavailable);
        }
    };
    match anisearch::lookup(identity.mal_id).await {
        Ok(Some(metadata)) => {
            if identity
                .episodes
                .zip(metadata.episodes.filter(|count| *count > 0))
                .is_some_and(|(cached, found)| cached != found)
            {
                Outcome::DifferentEpisodeCount
            } else {
                let mal_ids: Vec<_> = identity.related_titles.keys().copied().collect();
                let mapped = anisearch::related_link_ids(&mal_ids);
                let titles = title_overlays(identity.related_titles, &mapped);
                Outcome::Found(Box::new(metadata), titles)
            }
        }
        Ok(None) => Outcome::NoMatch,
        Err(error) => {
            tracing::debug!(%error, provider_id, "Could not load the aniSearch release");
            Outcome::Unavailable(error)
        }
    }
}

pub(super) async fn page(
    State(state): State<AppState>,
    Path((provider, id)): Path<(String, i64)>,
    headers: HeaderMap,
    HxRequest(is_htmx): HxRequest,
) -> Response {
    if let Some(refused) = refuse_cross_site_get(&headers) {
        return refused;
    }
    let provider_id = match (provider.as_str(), id) {
        ("anilist", id) if id > 0 => id,
        ("mal", id) if id > 0 => -id,
        _ => return (StatusCode::NOT_FOUND, "Anime not found.").into_response(),
    };
    let model = MetadataView {
        lookup_url: path(provider_id),
        outcome: load(&state.db, provider_id).await,
    };
    let html = if is_htmx {
        MetadataPartial { model: &model }.render()
    } else {
        MetadataPage {
            model: &model,
            release_url: super::path(provider_id),
            page: "library",
            title_language: config::get_naming_prefs(&state.db).await.title_language,
        }
        .render()
    };
    match html {
        Ok(html) => Html(html).into_response(),
        Err(error) => {
            tracing::error!(%error, "Could not render the aniSearch metadata panel");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open aniSearch metadata.",
            )
                .into_response()
        }
    }
}

#[cfg(test)]
mod tests;
