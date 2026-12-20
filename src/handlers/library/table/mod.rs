//! One read-only row per Ryokan entry, plus follows outside the library.

use crate::{
    AppState,
    models::{config, release_follows, series},
    services::{anilist::plausible_episode_count, library_link::pick_title},
};
use askama::Template;
use axum::{
    extract::State,
    http::StatusCode,
    response::{Html, IntoResponse, Response},
};
use sqlx::SqlitePool;
use std::collections::HashMap;

#[derive(Template)]
#[template(path = "library_table.html")]
struct Table {
    page: &'static str,
    title_language: String,
    rows: Vec<Entry>,
    totals: super::summary::LibraryTotals,
    pending_review_count: Option<usize>,
}

#[derive(Default)]
struct Entry {
    title: String,
    aliases: String,
    href: String,
    provider_rating: Option<i32>,
    format: String,
    status: String,
    mode: &'static str,
    followed: bool,
    follow_only: bool,
    disk: Option<usize>,
    missing: Option<usize>,
    total: Option<i32>,
    next: Option<String>,
    files: super::summary::FileSummary,
}

#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct FollowDetail {
    format: String,
    status: String,
    episodes: Option<i64>,
    next_airing_at: Option<i64>,
    next_airing_episode: Option<i64>,
}

fn airing_label(at: i64, ep: i32) -> Option<String> {
    chrono::DateTime::from_timestamp(at, 0)
        .map(|date| format!("{} UTC · Ep {ep}", date.format("%Y-%m-%d %H:%M")))
}

fn status_label(raw: &str) -> String {
    match raw {
        "RELEASING" | "CURRENTLY_AIRING" => "Airing".into(),
        "FINISHED" | "FINISHED_AIRING" => "Finished".into(),
        "NOT_YET_RELEASED" | "NOT_YET_AIRED" => "Upcoming".into(),
        "CANCELLED" => "Cancelled".into(),
        "HIATUS" => "On hiatus".into(),
        other => other.replace('_', " "),
    }
}

async fn load(db: &SqlitePool) -> Result<Table, sqlx::Error> {
    let (cfg, library, follows) = tokio::try_join!(
        config::get_config(db),
        series::get_all(db),
        release_follows::list(db)
    )?;
    let cfg = cfg.unwrap_or_default();
    crate::handlers::navigation_timing::mark("catalog");
    let progress = super::availability::load(db, &cfg.media_root, &library).await?;
    let totals = super::summary::LibraryTotals::from_library(&library, &progress);
    let aliases = super::summary::titles(db, &library).await?;
    let provider_ids = library
        .iter()
        .map(|s| s.anilist_id)
        .chain(follows.iter().map(|follow| follow.anilist_id))
        .collect::<Vec<_>>();
    let provider_ratings = super::summary::provider_ratings(db, &provider_ids).await;
    let mut follows: HashMap<_, _> = follows.into_iter().map(|f| (f.anilist_id, f)).collect();
    let mapped: HashMap<_, _> = sqlx::query_as::<_, (i64, i64)>(sqlx::AssertSqlSafe(format!(
        "{} SELECT l.series_id, l.anilist_id FROM local_anilist_ids l
            WHERE l.anilist_id IN (SELECT anilist_id FROM release_follows UNION SELECT anilist_id FROM franchise_choices WHERE selected=1)",
        series::LOCAL_ANILIST_IDS
    )))
    .fetch_all(db)
    .await?
    .into_iter()
    .collect();
    let mut rows = Vec::new();
    for s in library {
        let facts = &progress[&s.id];
        let preferred = pick_title(
            &cfg.title_language,
            &s.title_english,
            &s.title_romaji,
            &s.title_native,
        );
        let followed = mapped.contains_key(&s.id);
        if let Some(id) = mapped.get(&s.id) {
            follows.remove(id);
        }
        rows.push(Entry {
            title: if preferred.is_empty() {
                s.title.clone()
            } else {
                preferred.into()
            },
            aliases: aliases.get(&s.id).cloned().unwrap_or_default(),
            files: facts.files.clone(),
            href: super::detail::path(s.anilist_id),
            provider_rating: provider_ratings.get(&s.anilist_id).copied(),
            mode: s.monitor_mode_enum().as_str(),
            format: s.format.replace('_', " "),
            status: status_label(&s.status),
            followed,
            follow_only: false,
            disk: facts.files.complete_scan.then_some(facts.files.episodes),
            missing: (facts.availability_known && facts.files.complete_scan && facts.unknown == 0)
                .then_some(facts.missing as usize),
            total: s.episodes.and_then(|n| plausible_episode_count(n.into())),
            next: (!matches!(facts.next_airing.as_str(), "Finished" | "TBA"))
                .then(|| facts.next_airing.clone()),
        });
    }
    // Deleted titles can still have a provider detail in the local cache.
    let cached: HashMap<_, _> = sqlx::query_as::<_, (i64, String)>(
        "SELECT p.provider_id,p.detail_json FROM release_follows f
         JOIN provider_metadata_cache p ON p.provider_id=f.anilist_id",
    )
    .fetch_all(db)
    .await?
    .into_iter()
    .collect();
    let now = chrono::Utc::now().timestamp();
    for f in follows.into_values() {
        let detail = cached
            .get(&f.anilist_id)
            .and_then(|raw| serde_json::from_str::<FollowDetail>(raw).ok())
            .unwrap_or_default();
        rows.push(Entry {
            href: super::detail::path(f.anilist_id),
            title: f.title,
            provider_rating: provider_ratings.get(&f.anilist_id).copied(),
            format: detail.format.replace('_', " "),
            status: status_label(&detail.status),
            total: detail.episodes.and_then(plausible_episode_count),
            next: detail
                .next_airing_at
                .filter(|at| *at > now)
                .zip(detail.next_airing_episode.and_then(plausible_episode_count))
                .and_then(|(at, ep)| airing_label(at, ep)),
            followed: true,
            follow_only: true,
            disk: Some(0),
            ..Entry::default()
        });
    }
    rows.sort_by_cached_key(|r| r.title.to_lowercase());
    Ok(Table {
        page: "library",
        title_language: cfg.title_language,
        rows,
        totals,
        pending_review_count: None,
    })
}

pub async fn page(State(state): State<AppState>) -> Result<Response, StatusCode> {
    crate::handlers::navigation_timing::mark("setup");
    let (table, pending_review_count) = tokio::join!(
        load(&state.db),
        crate::handlers::review::count::pending_count(&state),
    );
    let mut table = table.map_err(|err| {
        tracing::error!(%err, "Could not read the library table");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    table.pending_review_count = pending_review_count;
    crate::handlers::navigation_timing::mark("rows");
    let html = table
        .render()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok((super::view_cookie("table"), Html(html)).into_response())
}

#[cfg(test)]
mod tests;
