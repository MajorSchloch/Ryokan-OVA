//! Following a new franchise never goes through the release-add or search handlers.
use std::time::Duration;

use axum::{
    Form,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use axum_htmx::HxRequest;
use serde::Deserialize;

use super::{AddPage, AppState, config, discovery, htmx_aware_redirect};
use crate::{
    models::release_follows::{self, Follow},
    services::release_follows as worker,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::handlers::library) struct FutureForm {
    franchise_id: i64,
    owner: i64,
    #[serde(default)]
    q: String,
    source: String,
    #[serde(default)]
    tv: bool,
    #[serde(default)]
    movies: bool,
    #[serde(default)]
    ovas: bool,
    #[serde(default)]
    alternatives: bool,
}

pub(in crate::handlers::library) async fn save(
    State(state): State<AppState>,
    HxRequest(htmx): HxRequest,
    Form(form): Form<FutureForm>,
) -> Response {
    let seed = form.franchise_id;
    if !(1..=i32::MAX as i64).contains(&seed) || !(1..=i32::MAX as i64).contains(&form.owner) {
        return (StatusCode::BAD_REQUEST, "Choose a valid franchise.").into_response();
    }
    if !(form.tv || form.movies || form.ovas) {
        return (
            StatusCode::BAD_REQUEST,
            "Choose TV, movies, or OVAs to follow.",
        )
            .into_response();
    }
    let cfg = config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let view = AddPage::new(&cfg, form.q, &form.source, Some(seed));
    let unavailable = (
        StatusCode::BAD_GATEWAY,
        "Could not verify existing releases. Nothing was saved. Please try again.",
    );
    let Ok(resolved) = discovery::resolve_group(&state, &view, seed).await else {
        return unavailable.into_response();
    };
    let group = &resolved.group;
    let main = discovery::representative(group);
    if main.provider_id != form.owner || group.entries.iter().any(|e| e.series_id.is_some()) {
        return (
            StatusCode::CONFLICT,
            "The franchise changed. Reopen it to review the follow.",
        )
            .into_response();
    }
    let follow = Follow {
        anilist_id: main.provider_id,
        title: discovery::display_title(group, main),
        tv: form.tv,
        movies: form.movies,
        ovas: form.ovas,
        alternatives: form.alternatives,
        ..Follow::default()
    };
    let ids = group
        .entries
        .iter()
        .map(|e| e.provider_id)
        .filter(|id| *id > 0)
        .collect();
    let Ok(Ok(known)) = tokio::time::timeout(
        Duration::from_secs(25),
        worker::existing_releases(&follow, ids),
    )
    .await
    else {
        return unavailable.into_response();
    };
    match release_follows::start_future_only(&state.db, &follow, &known).await {
        Ok(Some(id)) => {
            worker::remember_poster(&state.db, id, follow.anilist_id).await;
            worker::SETTINGS_CHANGED.notify_one();
            htmx_aware_redirect(htmx, &format!("/library/follows#follow-{id}"))
        }
        Ok(None) => htmx_aware_redirect(htmx, "/library/follows"),
        Err(error) => {
            tracing::warn!(%error, seed, "Could not save future release follow");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not save the follow. Try again.",
            )
                .into_response()
        }
    }
}
