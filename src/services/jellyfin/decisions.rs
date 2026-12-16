//! Companion publishes only conflicting histories for a verified replacement.
//! Keep the last poll on the configured client, so replacing that client also
//! drops its decisions. Browser requests never wait for the background poll.

use super::JellyfinClient;
use crate::{AppState, models::series, services::http_body::read_capped};
use reqwest::{Client, StatusCode, header::AUTHORIZATION};
use serde::Deserialize;
use std::{collections::HashSet, sync::LazyLock, time::Duration};
use tokio::sync::{Mutex, RwLock};

const ENDPOINT: &str = "/RyokanCompanion/Decisions";
// Never replay a decision at a redirect destination.
static HTTP: LazyLock<Client> = LazyLock::new(|| {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .expect("Failed to build Companion HTTP client")
});

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Decision {
    pub id: String,
    source_provider_id: i32,
    #[serde(skip)]
    pub series_id: i64,
    pub title: String,
    pub episode: i32,
    pub end: i32,
    pub conflicts: i32,
    pub current_format: String,
    pub replacement_format: String,
}

fn parse(body: &[u8]) -> Result<Vec<Decision>, ()> {
    let rows: Vec<Decision> = serde_json::from_slice(body).map_err(|_| ())?;
    let mut ids = HashSet::new();
    let format =
        |s: &str| (1..=16).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_alphanumeric());
    if rows.len() > 1024
        || rows.iter().any(|r| {
            r.id.len() != 64
                || !r
                    .id
                    .bytes()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase())
                || !ids.insert(&r.id)
                || r.source_provider_id == 0
                || r.title.trim().is_empty()
                || r.title.len() > 2048
                || r.title.chars().any(char::is_control)
                || r.episode < 1
                || r.end < r.episode
                || r.conflicts < 1
                || !format(&r.current_format)
                || !format(&r.replacement_format)
        })
    {
        return Err(());
    }
    Ok(rows)
}

#[derive(Clone, Default)]
pub(crate) struct Snapshot {
    pub cases: Vec<Decision>,
    pub unavailable: bool,
}

#[derive(Default)]
pub(super) struct Cache {
    // Serialize writes so a GET started before a choice can't reopen the case.
    operation: Mutex<()>,
    snapshot: RwLock<Snapshot>,
}

/// Bind only to a currently tracked release. The signed source ID, including
/// the MAL fallback sentinel, is exactly the ID Ryokan exported.
pub(crate) async fn open(state: &AppState) -> Result<Snapshot, sqlx::Error> {
    let Some(client) = state.jellyfin.read().await.clone() else {
        return Ok(Snapshot::default());
    };
    let mut snapshot = client.decisions.snapshot.read().await.clone();
    let ids: Vec<_> = snapshot
        .cases
        .iter()
        .map(|r| i64::from(r.source_provider_id))
        .collect();
    let series = series::get_by_anilist_ids(&state.db, &ids).await?;
    snapshot.cases.retain_mut(|case| {
        let Some(owner) = series.get(&i64::from(case.source_provider_id)) else {
            return false;
        };
        case.series_id = owner.id;
        true
    });
    Ok(snapshot)
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Choice {
    Current,
    Returning,
}

pub(crate) enum Outcome {
    Accepted,
    Stale,
    Unavailable,
}

impl JellyfinClient {
    async fn fetch_decisions(&self) -> Result<Vec<Decision>, ()> {
        let response = HTTP
            .get(format!("{}{ENDPOINT}", self.base_url))
            .header(AUTHORIZATION, self.auth_header())
            .send()
            .await
            .map_err(|_| ())?;
        match response.status() {
            StatusCode::NOT_FOUND => Ok(vec![]), // Older Jellyfin installation or no Companion.
            StatusCode::OK => parse(&read_capped(response, 1 << 20).await.map_err(|_| ())?),
            _ => Err(()),
        }
    }

    pub async fn poll_companion_decisions(&self) {
        if !self.is_configured() {
            return;
        }
        let _poll = self.decisions.operation.lock().await;
        let result = self.fetch_decisions().await;
        let mut snapshot = self.decisions.snapshot.write().await;
        snapshot.unavailable = result.is_err();
        snapshot.cases = result.unwrap_or_default();
    }

    pub(crate) async fn choose_progress(
        &self,
        db: &sqlx::SqlitePool,
        id: &str,
        choice: Choice,
    ) -> Outcome {
        let _guard = self.decisions.operation.lock().await;
        let Some(source) = self
            .decisions
            .snapshot
            .read()
            .await
            .cases
            .iter()
            .find(|c| c.id == id)
            .map(|c| c.source_provider_id)
        else {
            return Outcome::Stale;
        };
        match series::get_by_anilist_id(db, i64::from(source)).await {
            Ok(Some(_)) => (),
            Ok(None) => return Outcome::Stale,
            Err(_) => return Outcome::Unavailable,
        }
        let choice = match choice {
            Choice::Current => "current",
            Choice::Returning => "returning",
        };
        let Ok(response) = HTTP
            .post(format!("{}{ENDPOINT}/{id}/{choice}", self.base_url))
            .header(AUTHORIZATION, self.auth_header())
            .send()
            .await
        else {
            return Outcome::Unavailable;
        };
        let outcome = match response.status() {
            StatusCode::NO_CONTENT => Outcome::Accepted,
            StatusCode::CONFLICT => Outcome::Stale,
            _ => return Outcome::Unavailable,
        };
        self.decisions
            .snapshot
            .write()
            .await
            .cases
            .retain(|c| c.id != id);
        outcome
    }
}
