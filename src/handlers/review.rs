//! User decisions awaiting resolution. Opening the queue does not probe files or clients.

pub(crate) mod count;

use askama::Template;
use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
};

use crate::{
    AppState,
    handlers::library::reconcile::populate_series_cover_urls,
    models::{config, edition_review, grabbed_torrents},
    services::jellyfin::decisions::{self, Choice, Outcome},
};

#[derive(serde::Deserialize)]
pub struct Feedback {
    message: Option<String>,
    error: Option<String>,
    job: Option<String>,
}

impl Feedback {
    fn for_response(mut self, headers: &HeaderMap) -> Self {
        if !crate::handlers::auth::flash_allowed(headers) {
            self.message = None;
            self.error = None;
        }
        self
    }
}

#[derive(Template)]
#[template(path = "review.html")]
struct Queue {
    page: &'static str,
    title_language: String,
    editions: Vec<edition_review::Summary>,
    misgrabs: Vec<grabbed_torrents::MisgrabEntry>,
    companion: decisions::Snapshot,
    feedback: Feedback,
    partial_error: bool,
    pending_editions: usize,
    job: Option<String>,
}

#[derive(Template)]
#[template(path = "review_misgrab.html")]
struct MisgrabCase {
    page: &'static str,
    title_language: String,
    case: Option<grabbed_torrents::MisgrabEntry>,
    feedback: Feedback,
    error: bool,
}

async fn title_language(state: &AppState) -> String {
    config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .map_or_else(|| "english".into(), |config| config.title_language)
}

fn render(template: impl Template) -> Response {
    match template.render() {
        Ok(body) => Html(body).into_response(),
        Err(error) => {
            tracing::error!(%error, "Could not render a review case");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not display the review page.",
            )
                .into_response()
        }
    }
}

pub(super) fn progress_id(input: Option<String>) -> Option<String> {
    input.filter(|id| {
        id.strip_prefix("review_").is_some_and(|value| {
            value.len() == 32 && value.bytes().all(|character| character.is_ascii_hexdigit())
        })
    })
}

pub(super) async fn next_edition_url(state: &AppState, previous: (i64, i32), job: &str) -> String {
    match edition_review::open_episodes(&state.db).await {
        Ok(rows) => {
            if let Some(next) = rows.into_iter().find(|case| {
                (case.series_id, case.episode) != previous
                    && !state
                        .edition_decisions
                        .is_pending(case.series_id, case.episode)
            }) {
                return format!(
                    "/system/edition-review/{}?return_to=%2Freview&job={job}",
                    next.id
                );
            }
        }
        Err(error) => tracing::warn!(%error, "Could not find the next edition review"),
    }
    format!("/review?job={job}")
}

pub async fn page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(feedback): Query<Feedback>,
) -> Response {
    let title_language = title_language(&state).await;
    let (editions, misgrabs, companion) = tokio::join!(
        edition_review::summaries(&state.db),
        grabbed_torrents::list_held_misgrabs(&state.db, &title_language, None),
        decisions::open(&state),
    );
    let partial_error = editions.is_err() || misgrabs.is_err() || companion.is_err();
    let mut editions = editions.unwrap_or_default();
    editions.retain(|case| {
        !state
            .edition_decisions
            .is_pending(case.series_id, case.episode)
    });
    let pending_editions = state.edition_decisions.len();
    let job = progress_id(feedback.job.clone());
    let mut misgrabs = misgrabs.unwrap_or_default();
    tokio::join!(
        populate_series_cover_urls(
            &state.db,
            &mut editions,
            |case| case.series_id,
            |case, url| case.cover_url = url,
        ),
        populate_series_cover_urls(
            &state.db,
            &mut misgrabs,
            |case| case.series_id,
            |case, url| case.cover_url = url,
        ),
    );
    render(Queue {
        page: "wanted",
        title_language,
        editions,
        misgrabs,
        companion: companion.unwrap_or_default(),
        feedback: feedback.for_response(&headers),
        partial_error,
        pending_editions,
        job,
    })
}

#[derive(serde::Deserialize)]
pub struct ProgressChoice {
    choice: Choice,
}

pub async fn choose_progress(
    State(state): State<AppState>,
    axum_htmx::HxRequest(boosted): axum_htmx::HxRequest,
    Path(id): Path<String>,
    axum::Form(form): axum::Form<ProgressChoice>,
) -> Response {
    // A disconnect after posting the decision must not leave the old choice
    // visible once Companion has accepted it.
    let outcome = crate::services::shutdown::spawn(async move {
        let Some(client) = state.jellyfin.read().await.clone() else {
            return Outcome::Stale;
        };
        client.choose_progress(&state.db, &id, form.choice).await
    })
    .await
    .unwrap_or(Outcome::Unavailable);
    let (key, text) = match outcome {
        Outcome::Accepted => (
            "message",
            "Companion will recheck the episode and apply your choice automatically.",
        ),
        Outcome::Stale => (
            "error",
            "This Jellyfin decision is no longer available. Ryokan will check again automatically.",
        ),
        Outcome::Unavailable => (
            "error",
            "Ryokan could not confirm your choice with Jellyfin. Check the queue again in a minute.",
        ),
    };
    crate::handlers::responses::htmx_aware_redirect(
        boosted,
        &format!("/review?{key}={}", urlencoding::encode(text)),
    )
}

pub async fn misgrab(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Query(feedback): Query<Feedback>,
) -> Response {
    let title_language = title_language(&state).await;
    let case = grabbed_torrents::list_held_misgrabs(&state.db, &title_language, Some(id)).await;
    let error = case.is_err();
    render(MisgrabCase {
        page: "wanted",
        title_language,
        case: case.unwrap_or_default().pop(),
        feedback: feedback.for_response(&headers),
        error,
    })
}

#[cfg(test)]
#[path = "review_tests.rs"]
mod tests;
