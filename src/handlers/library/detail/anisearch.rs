//! On-demand enrichment for an exact cached release.
use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use askama::Template;
use axum::{
    extract::{Path, Query, State},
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
        anilist::{self, AnimeDetail, RelatedEntry},
        anisearch::{self, AnimeMetadata, LookupError, Relation},
        library_link,
    },
};

use super::super::availability::premiere_label;

const MAX_EXCLUSIONS: usize = 128;
const MAX_EXCLUSION_BYTES: usize = MAX_EXCLUSIONS * 20;

pub(in crate::handlers::library) fn path(provider_id: i64) -> String {
    format!("{}/anisearch", super::path(provider_id))
}

pub(in crate::handlers::library) fn relations_path(
    provider_id: i64,
    displayed_ids: impl IntoIterator<Item = i64>,
) -> String {
    let url = format!("{}/relations", path(provider_id));
    let exclusions = bounded_exclusions(displayed_ids);
    if exclusions.is_empty() {
        return url;
    }
    let values: Vec<_> = exclusions.into_iter().map(|id| id.to_string()).collect();
    format!("{url}?exclude={}", values.join(","))
}

fn bounded_exclusions(ids: impl IntoIterator<Item = i64>) -> BTreeSet<i64> {
    let mut exclusions = BTreeSet::new();
    for id in ids.into_iter().filter(|id| *id > 0) {
        exclusions.insert(id);
        if exclusions.len() == MAX_EXCLUSIONS {
            break;
        }
    }
    exclusions
}

#[derive(serde::Deserialize)]
pub(super) struct RelationsQuery {
    #[serde(default)]
    exclude: String,
}

impl RelationsQuery {
    fn exclusions(&self) -> BTreeSet<i64> {
        if self.exclude.len() > MAX_EXCLUSION_BYTES {
            return BTreeSet::new();
        }
        bounded_exclusions(
            self.exclude
                .split(',')
                .take(MAX_EXCLUSIONS)
                .filter_map(|id| id.parse().ok()),
        )
    }
}

enum Outcome {
    MissingIdentity,
    NoMatch,
    DifferentEpisodeCount,
    Unavailable(LookupError),
    Found(Box<AnimeMetadata>, HashMap<u64, RelatedReleaseLabel>),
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

#[derive(Template)]
#[template(path = "partials/library/anisearch_relations.html")]
struct RelationsPartial<'a> {
    model: &'a MetadataView,
    exclusions: &'a BTreeSet<i64>,
}

#[derive(Template)]
#[template(path = "anisearch_relations.html")]
struct RelationsPage<'a> {
    model: &'a MetadataView,
    exclusions: &'a BTreeSet<i64>,
    back_url: String,
    back_label: &'static str,
    page: &'static str,
    title_language: String,
}

struct RelationGroup<'a> {
    label: &'static str,
    relations: Vec<&'a Relation>,
}

struct RelatedReleaseLabel {
    title: String,
    provider_id: i64,
}

impl RelatedReleaseLabel {
    fn url(&self) -> String {
        super::path(self.provider_id)
    }
}

impl MetadataView {
    fn relation_groups(&self, exclusions: &BTreeSet<i64>) -> Vec<RelationGroup<'_>> {
        let Outcome::Found(metadata, labels) = &self.outcome else {
            return Vec::new();
        };
        let branches = &metadata.branch_relations;
        [
            ("Side stories", &branches.side_stories),
            ("Shared universe", &branches.shared_universe),
        ]
        .into_iter()
        .filter_map(|(label, group)| {
            let relations: Vec<_> = group
                .iter()
                .filter(|relation| {
                    labels
                        .get(&relation.related_id)
                        .is_none_or(|label| !exclusions.contains(&label.provider_id))
                })
                .collect();
            (!relations.is_empty()).then_some(RelationGroup { label, relations })
        })
        .collect()
    }

    fn relation_error(&self, error: &LookupError) -> String {
        match error {
            LookupError::Busy => "A connection lookup is in progress.".to_owned(),
            LookupError::Cooldown { seconds } => format!("Try again in {seconds} seconds."),
            LookupError::Unavailable => "More connections are temporarily unavailable.".to_owned(),
        }
    }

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
    related_releases: HashMap<i64, RelatedReleaseLabel>,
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

async fn resolve_identity(
    db: &SqlitePool,
    provider_id: i64,
    panel: Panel,
) -> Result<Option<CachedIdentity>, String> {
    let mut details = metadata_cache::exact_cached_details(db, &[provider_id])
        .await
        .map_err(|error| error.to_string())?;
    let detail = match details.remove(&provider_id) {
        Some(detail) => detail,
        // Branch Map can show a relation before its own release detail has
        // been cached. Only this explicit click may fetch that exact entry.
        None if matches!(panel, Panel::Relations) => tokio::time::timeout(
            Duration::from_secs(3),
            anilist::get_anime_detail(provider_id),
        )
        .await
        .map_err(|error| error.to_string())??,
        None => return Ok(None),
    };
    if detail.id != provider_id {
        return Ok(None);
    }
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
    let compatible = series::compatible_cached_mal_pairs(db, &pairs)
        .await
        .map_err(|error| error.to_string())?;
    if !compatible.contains(&(provider_id, mal_id)) {
        return Ok(None);
    }
    let related_releases = compatible
        .into_iter()
        .filter_map(|(_, mal)| {
            let related = candidates.get(&mal).copied().flatten()?;
            let title = library_link::pick_title(
                "english",
                &related.title_english,
                &related.title_romaji,
                &related.title_native,
            );
            (!title.is_empty()).then(|| {
                (
                    mal,
                    RelatedReleaseLabel {
                        title: title.to_owned(),
                        provider_id: related.id,
                    },
                )
            })
        })
        .collect();
    let episodes = detail
        .episodes
        .and_then(|count| u32::try_from(count).ok())
        .filter(|count| *count > 0);
    Ok(Some(CachedIdentity {
        mal_id,
        episodes,
        related_releases,
    }))
}

fn relation_overlays(
    local: HashMap<i64, RelatedReleaseLabel>,
    links: &HashMap<i64, u64>,
) -> HashMap<u64, RelatedReleaseLabel> {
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

async fn load(db: &SqlitePool, provider_id: i64, panel: Panel) -> Outcome {
    let identity = match resolve_identity(db, provider_id, panel).await {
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
                let mal_ids: Vec<_> = identity.related_releases.keys().copied().collect();
                let mapped = anisearch::related_link_ids(&mal_ids);
                let labels = relation_overlays(identity.related_releases, &mapped);
                Outcome::Found(Box::new(metadata), labels)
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
    Path(identity): Path<(String, i64)>,
    headers: HeaderMap,
    HxRequest(is_htmx): HxRequest,
) -> Response {
    render_panel(
        &state.db,
        identity,
        &headers,
        is_htmx,
        Panel::Metadata,
        &BTreeSet::new(),
    )
    .await
}

pub(super) async fn relations(
    State(state): State<AppState>,
    Path(identity): Path<(String, i64)>,
    Query(query): Query<RelationsQuery>,
    headers: HeaderMap,
    HxRequest(is_htmx): HxRequest,
) -> Response {
    render_panel(
        &state.db,
        identity,
        &headers,
        is_htmx,
        Panel::Relations,
        &query.exclusions(),
    )
    .await
}

#[derive(Clone, Copy)]
enum Panel {
    Metadata,
    Relations,
}

async fn render_panel(
    db: &SqlitePool,
    (provider, id): (String, i64),
    headers: &HeaderMap,
    is_htmx: bool,
    panel: Panel,
    exclusions: &BTreeSet<i64>,
) -> Response {
    if let Some(refused) = refuse_cross_site_get(headers) {
        return refused;
    }
    let provider_id = match (provider.as_str(), id) {
        ("anilist", id) if id > 0 => id,
        ("mal", id) if id > 0 => -id,
        _ => return (StatusCode::NOT_FOUND, "Anime not found.").into_response(),
    };
    let model = MetadataView {
        lookup_url: match panel {
            Panel::Metadata => path(provider_id),
            Panel::Relations => relations_path(provider_id, exclusions.iter().copied()),
        },
        outcome: load(db, provider_id, panel).await,
    };
    let html = match (panel, is_htmx) {
        (Panel::Metadata, true) => MetadataPartial { model: &model }.render(),
        (Panel::Relations, true) => RelationsPartial {
            model: &model,
            exclusions,
        }
        .render(),
        (Panel::Metadata, false) => MetadataPage {
            model: &model,
            release_url: super::path(provider_id),
            page: "library",
            title_language: config::get_naming_prefs(db).await.title_language,
        }
        .render(),
        (Panel::Relations, false) => {
            let (back_url, back_label) = if provider_id > 0 {
                (
                    format!(
                        "/discover?franchise_id={provider_id}&order=branches&branch={provider_id}#add-anime-releases-title"
                    ),
                    "Back to branch map",
                )
            } else {
                (super::path(provider_id), "Back to release")
            };
            RelationsPage {
                model: &model,
                exclusions,
                back_url,
                back_label,
                page: "library",
                title_language: config::get_naming_prefs(db).await.title_language,
            }
            .render()
        }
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
