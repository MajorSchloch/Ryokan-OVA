use askama::Template;
use axum::{
    extract::Form,
    extract::Query,
    extract::State,
    http::StatusCode,
    response::{Html, IntoResponse, Json, Redirect, Response},
};
use axum_htmx::HxRequest;
use serde::Deserialize;

use std::sync::Arc;

use crate::AppState;
use crate::models::grabbed_torrents;
use crate::services::download_client::{DownloadClient, DownloadItemState};
mod cleanup;
mod storage;
use std::collections::{HashMap, HashSet};

/// Route a queue-action (pause/resume/delete) to the right client by
/// looking up the grab row for `hash` and resolving its
/// `download_client_id`. The composed fallback chain via
/// `resolve_grab_client` handles legacy NULL stamps for SAB grabs
/// (nzo_id-shape heuristic) and finally the torrent default.
/// Returns `None` only when no client is configured at all.
async fn resolve_client_for_hash(state: &AppState, hash: &str) -> Option<Arc<dyn DownloadClient>> {
    let dc_id = grabbed_torrents::client_id_for_hash(&state.db, hash).await;
    state.resolve_grab_client(dc_id, hash).await
}

#[derive(Default)]
struct QueueTorrentView {
    receiver: bool,
    key: String,
    hash: String,
    name: String,
    size_display: String,
    progress_pct: String,
    speed_display: String,
    eta_display: String,
    state_label: String,
    state_badge_class: String,
    is_paused: bool,
    can_resume: bool,
    can_pause: bool,
    link_from_hold: bool,
    protocol_label: String,
    detail: String,
    pack_review_id: Option<i64>,
}

// The synthetic key must never be exposed to a native pause, delete or
// resume action. Use the same checked status snapshot as Wanted.
async fn private_transfers(db: &sqlx::SqlitePool) -> Result<Vec<QueueTorrentView>, sqlx::Error> {
    let rows = sqlx::query_as::<_, (String, String, Option<String>, bool)>(
        "SELECT hash,torrent_name,import_wait,coalesce(verification='misgrab',0)
         FROM grabbed_torrents WHERE state='pending' AND hash LIKE 'receive-%' ORDER BY id",
    )
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .filter(|(hash, ..)| crate::services::receive_only::job_id(hash).is_some())
        .map(|(hash, name, reason, review)| QueueTorrentView {
            receiver: true,
            key: format!("download-job-{}", hex::encode(hash.as_bytes())),
            hash,
            name,
            detail: if review {
                "Source identity needs review. Automatic import is on hold.".into()
            } else {
                reason.unwrap_or_else(|| "Waiting for a receive-only worker report.".into())
            },
            ..Default::default()
        })
        .collect())
}

fn format_size(bytes: i64) -> String {
    if bytes <= 0 {
        return "0 B".to_string();
    }
    let units = ["B", "KB", "MB", "GB", "TB"];
    let i = ((bytes as f64).ln() / 1024f64.ln()).floor() as usize;
    let i = i.min(units.len() - 1);
    let val = bytes as f64 / 1024f64.powi(i as i32);
    if i == 0 {
        format!("{} {}", val as i64, units[i])
    } else {
        format!("{:.1} {}", val, units[i])
    }
}

fn format_speed(bps: i64) -> String {
    if bps <= 0 {
        return String::new();
    }
    format!("{}/s", format_size(bps))
}

fn format_eta(seconds: i64) -> String {
    if seconds <= 0 || seconds >= 8640000 {
        return String::new();
    }
    let h = seconds / 3600;
    let m = (seconds % 3600) / 60;
    let s = seconds % 60;
    if h > 0 {
        format!("{}h {}m", h, m)
    } else if m > 0 {
        format!("{}m {}s", m, s)
    } else {
        format!("{}s", s)
    }
}

fn state_label(kind: DownloadItemState) -> &'static str {
    match kind {
        DownloadItemState::Downloading => "Downloading",
        DownloadItemState::DownloadingStalled => "Stalled",
        DownloadItemState::DownloadingQueued => "Queued",
        DownloadItemState::CheckingDownload => "Checking",
        DownloadItemState::Seeding | DownloadItemState::SeedingStalled => "Seeding",
        DownloadItemState::SeedingQueued => "Queued",
        DownloadItemState::CheckingSeed => "Checking",
        DownloadItemState::Paused | DownloadItemState::PausedComplete => "Paused",
        DownloadItemState::Warning => "Warning",
        DownloadItemState::Removed => "Removed",
        DownloadItemState::Errored => "Error",
    }
}

fn state_badge_class(kind: DownloadItemState) -> &'static str {
    match kind {
        DownloadItemState::Downloading => "log-badge-debug",
        DownloadItemState::DownloadingStalled
        | DownloadItemState::DownloadingQueued
        | DownloadItemState::SeedingQueued
        | DownloadItemState::Paused
        | DownloadItemState::Warning => "log-badge-warn",
        DownloadItemState::Seeding
        | DownloadItemState::SeedingStalled
        | DownloadItemState::PausedComplete => "log-badge-info",
        DownloadItemState::Errored => "log-badge-error",
        DownloadItemState::CheckingDownload
        | DownloadItemState::CheckingSeed
        | DownloadItemState::Removed => "",
    }
}

fn torrent_to_view(t: &crate::services::download_client::DownloadItem) -> QueueTorrentView {
    QueueTorrentView {
        receiver: false,
        pack_review_id: None,
        key: format!("download-job-{}", hex::encode(t.hash.as_bytes())),
        hash: t.hash.clone(),
        name: t.name.clone(),
        size_display: format_size(t.size),
        progress_pct: format!("{:.1}", t.progress * 100.0),
        speed_display: format_speed(t.dlspeed),
        eta_display: format_eta(t.eta),
        state_label: state_label(t.state_kind).to_string(),
        state_badge_class: state_badge_class(t.state_kind).to_string(),
        is_paused: matches!(
            t.state_kind,
            DownloadItemState::Paused | DownloadItemState::PausedComplete
        ),
        can_resume: true,
        can_pause: !matches!(
            t.state_kind,
            DownloadItemState::Paused | DownloadItemState::PausedComplete
        ),
        link_from_hold: false,
        protocol_label: "Torrent".into(),
        detail: String::new(),
    }
}

#[derive(Template)]
#[template(path = "downloads.html")]
struct DownloadsTemplate {
    page: String,
    tab: String,
    queue: Vec<QueueTorrentView>,
    usenet_history: Vec<QueueTorrentView>,
    queue_error: String,
    history: Vec<grabbed_torrents::GrabbedTorrentWithSeries>,
    blocklist: Vec<grabbed_torrents::GrabbedTorrentWithSeries>,
    title_language: String,
    source_jobs: Vec<QueueTorrentView>,
    seed_reviews: Vec<crate::models::seed_policy::Review>,
    seed_accepted: Vec<crate::models::seed_policy::Review>,
    seed_previous: Vec<crate::models::seed_policy::Review>,
    source_edition_cases: HashMap<(i64, String), i64>,
    accepted_only_seeding: bool,
    retire_unaccepted_sources: bool,
    source_retirements: Vec<cleanup::RetirementView>,
    seed_check_running: bool,
    retention: crate::services::post_processing::retained_cleanup::Overview,
    removed_sources: Result<Vec<crate::models::removal_sources::RemovalSource>, sqlx::Error>,
    failed_sources: Option<
        Result<crate::services::post_processing::failed_source_review::Overview, sqlx::Error>,
    >,
    cleanup_summary: String,
    cleanup_error: String,
}

impl DownloadsTemplate {
    fn edition_case(&self, review: &crate::models::seed_policy::Review) -> Option<i64> {
        self.source_edition_cases
            .get(&(review.client_id, review.hash.to_ascii_lowercase()))
            .copied()
    }

    fn source_job_key(&self, review: &crate::models::seed_policy::Review) -> Option<&str> {
        let key = format!(
            "download-job-{}-{}",
            review.client_id,
            hex::encode(review.hash.as_bytes())
        );
        self.source_jobs
            .iter()
            .find(|job| job.link_from_hold && job.key == key)
            .map(|job| job.key.as_str())
    }
}

#[derive(Deserialize)]
pub struct DownloadsQuery {
    #[serde(default)]
    check_failed: bool,
    tab: Option<String>,
    fragment: Option<String>,
}

#[derive(Template)]
#[template(path = "partials/downloads/queue.html")]
struct QueueTemplate<'a> {
    queue: &'a [QueueTorrentView],
    usenet_history: &'a [QueueTorrentView],
    queue_error: &'a str,
    source_controls: bool,
}

struct ImportStatus {
    state: String,
    failure_reason: String,
    completed: bool,
    pack_review_id: Option<i64>,
}

#[derive(Debug, PartialEq, Eq)]
enum JobLocation {
    Work,
    Sources,
    UsenetHistory,
}

fn job_view(
    item: &crate::services::download_client::DownloadItem,
    protocol: &str,
    import: Option<&ImportStatus>,
) -> (JobLocation, QueueTorrentView) {
    let pending = import.is_some_and(|s| s.state == "pending");
    let mut view = torrent_to_view(item);
    view.protocol_label = if protocol == "usenet" {
        "Usenet"
    } else {
        "Torrent"
    }
    .into();
    if protocol == "torrent" && item.state_kind.is_complete() {
        // Completed sources can resume only through their Accepted review.
        view.can_resume = false;
    }
    if import.is_none() && item.state_kind.is_complete() {
        view.state_label = "Import status unavailable".into();
        view.state_badge_class = "log-badge-warn".into();
    } else if pending && item.state_kind.is_complete() {
        view.state_label = "Awaiting import".into();
        view.state_badge_class = "log-badge-debug".into();
    }
    // A Usenet history row is not a paused transfer. Resume can requeue it.
    if protocol == "usenet"
        && (item.state_kind.is_complete()
            || matches!(
                item.state_kind,
                DownloadItemState::Errored | DownloadItemState::Removed
            ))
    {
        view.can_resume = false;
        view.can_pause = false;
        if let Some(status) = import {
            let label = match status.state.as_str() {
                "imported" if status.completed => Some("Imported"),
                "replaced" if status.completed => Some("Replaced"),
                "failed" if status.failure_reason == "requirements_rejected" => {
                    Some("Requirements rejected")
                }
                "failed" => Some("Failed"),
                "removed" => Some("Removed"),
                "cancelled" => Some("Cancelled"),
                _ => None,
            };
            if let Some(label) = label {
                view.state_label = label.into();
                view.state_badge_class = if status.state == "failed" {
                    "log-badge-error"
                } else {
                    "log-badge-info"
                }
                .into();
                return (JobLocation::UsenetHistory, view);
            }
            if matches!(status.state.as_str(), "imported" | "replaced") {
                view.state_label = "Import record needs review".into();
                view.state_badge_class = "log-badge-warn".into();
                view.detail = "No import completion time was recorded.".into();
            }
        }
    }
    if item.state_kind == DownloadItemState::Warning {
        view.state_label = "Needs review".into();
        view.detail = item.state.clone();
    }
    if protocol == "torrent" && item.state_kind.is_complete() && import.is_some() && !pending {
        (JobLocation::Sources, view)
    } else {
        (JobLocation::Work, view)
    }
}

/// User-facing label for a `download_clients.kind` value. Matches the
/// option labels in the Settings → Download Clients add/edit forms so
/// error copy and the form speak the same names.
fn client_kind_display(kind: &str) -> &'static str {
    match kind {
        "qbittorrent" => "qBittorrent",
        "deluge" => "Deluge",
        "transmission" => "Transmission",
        "rtorrent" => "rTorrent",
        "sabnzbd" => "SABnzbd",
        "nzbget" => "NZBGet",
        _ => "download client",
    }
}

fn normalize_tab(tab: Option<String>) -> String {
    match tab.as_deref() {
        Some("storage") => "storage".to_string(),
        Some("seeding") => "seeding".to_string(),
        Some("history") => "history".to_string(),
        Some("blocklist") => "blocklist".to_string(),
        _ => "queue".to_string(),
    }
}

pub async fn downloads_page(
    State(state): State<AppState>,
    Query(params): Query<DownloadsQuery>,
) -> Response {
    let source_fragment = params.fragment.as_deref() == Some("sources");
    let fragment = params.fragment.as_deref() == Some("queue") || source_fragment;
    let tab = normalize_tab(params.tab);
    if tab == "storage" && !fragment {
        return storage::page(&state, params.fragment.as_deref() == Some("storage")).await;
    }

    // Load once up-front so history/blocklist queries can honor the
    // user's title_language preference. Queue doesn't need it — the
    // torrent client reports the release filename, not the series.
    let title_language = crate::models::config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .map(|c| c.title_language)
        .unwrap_or_else(|| "english".to_string());

    let all_reviews = if tab == "seeding" {
        crate::models::seed_policy::list(&state.db)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut source_jobs = Vec::new();
    let mut usenet_history = Vec::new();
    let mut current_sources = HashSet::new();
    let import_result = sqlx::query_as::<_, (Option<i64>, String, String, String, bool, Option<i64>)>(
        "SELECT download_client_id,hash,state,COALESCE(failure_reason,''),datetime(imported_at) IS NOT NULL,
         CASE WHEN is_batch=1 AND state='pending' AND verification='verified'
             AND client_removed_at IS NULL AND release_mapping IS NULL AND library_migration_bridge IS NULL
             THEN id END FROM grabbed_torrents",
    )
    .fetch_all(&state.db)
    .await;
    let import_known = import_result.is_ok();
    let mut imports = HashMap::new();
    let mut source_owners = HashMap::new();
    for (client, hash, state, failure_reason, completed, pack_review_id) in
        import_result.unwrap_or_default()
    {
        let normalized = hash.to_ascii_lowercase();
        source_owners
            .entry(normalized.clone())
            .and_modify(|owner| *owner = None)
            .or_insert_with(|| client.map(|id| (id, hash)));
        if let Some(client) = client {
            // Missing, legacy unscoped, or conflicting ownership stays visible.
            imports
                .entry((client, normalized))
                .and_modify(|s| *s = None)
                .or_insert(Some(ImportStatus {
                    state,
                    failure_reason,
                    completed,
                    pack_review_id,
                }));
        }
    }
    let mut any_client_ok = false;
    let (mut queue, mut queue_error) = if tab == "queue" || tab == "seeding" {
        // Fan out across every enabled client so SAB / Usenet jobs
        // appear alongside torrent jobs in the queue. A single
        // client erroring (e.g. SAB unreachable) doesn't blank the
        // whole tab — it logs and the other clients still render.
        let pool = state.download_clients.read().await.clone();
        if pool.clients.is_empty() {
            (
                Vec::new(),
                "No download client is configured. Add one under Settings → Download Clients to see its queue here.".to_string(),
            )
        } else {
            let mut torrents = Vec::new();
            let mut errors: Vec<(i64, String)> = Vec::new();
            for (id, c) in pool.clients.iter() {
                match c.list_scoped().await {
                    Ok(items) => {
                        any_client_ok = true;
                        for item in items {
                            if c.protocol() == "torrent"
                                && item.state_kind.is_complete()
                                && item.state_kind != DownloadItemState::CheckingSeed
                                && item.progress == 1.0
                            {
                                current_sources.insert((*id, item.hash.to_ascii_lowercase()));
                            }
                            torrents.push((*id, c.protocol(), item));
                        }
                    }
                    Err(e) => errors.push((*id, e)),
                }
            }
            let is_downloading = |k: DownloadItemState| {
                matches!(
                    k,
                    DownloadItemState::Downloading
                        | DownloadItemState::DownloadingStalled
                        | DownloadItemState::DownloadingQueued
                        | DownloadItemState::CheckingDownload
                )
            };
            torrents.sort_by(|a, b| {
                let a_down = if is_downloading(a.2.state_kind) { 0 } else { 1 };
                let b_down = if is_downloading(b.2.state_kind) { 0 } else { 1 };
                a_down.cmp(&b_down).then(
                    b.2.progress
                        .partial_cmp(&a.2.progress)
                        .unwrap_or(std::cmp::Ordering::Equal),
                )
            });
            let views = torrents
                .iter()
                .filter_map(|(id, protocol, item)| {
                    let import = imports
                        .get(&(*id, item.hash.to_ascii_lowercase()))
                        .and_then(Option::as_ref);
                    let (location, mut view) = job_view(item, protocol, import);
                    if (item.state_kind == DownloadItemState::Paused
                        || item.state_kind.is_complete())
                        && pool
                            .clients
                            .get(id)
                            .is_some_and(|c| c.sonarr_impl_name() == "QBittorrent")
                    {
                        view.pack_review_id = import.and_then(|s| s.pack_review_id);
                    }
                    view.key = format!("download-job-{id}-{}", hex::encode(item.hash.as_bytes()));
                    match location {
                        JobLocation::Work => Some(view),
                        JobLocation::UsenetHistory => {
                            usenet_history.push(view);
                            None
                        }
                        JobLocation::Sources => {
                            view.can_resume = all_reviews.iter().any(|r| {
                                r.client_id == *id
                                    && r.hash.eq_ignore_ascii_case(&item.hash)
                                    && r.verdict == "Accepted"
                            });
                            view.link_from_hold = source_owners
                                .get(&item.hash.to_ascii_lowercase())
                                .and_then(Option::as_ref)
                                .is_some_and(|(owner, hash)| owner == id && hash == &item.hash);
                            source_jobs.push(view);
                            None
                        }
                    }
                })
                .collect();
            let error_msg = if errors.is_empty() {
                String::new()
            } else {
                // Interface-voice summary: identify the failing
                // client(s) by configured name AND kind — with a
                // multi-client pool a bare row name like "qbit" is
                // ambiguous — and say whether the rest of the queue
                // still rendered. The raw transport error (reqwest
                // URL, connect detail) goes to the DB log instead of
                // the page; it's diagnostic material, not direction.
                let rows = crate::models::download_clients::list_all(&state.db)
                    .await
                    .unwrap_or_default();
                let describe = |id: i64| {
                    rows.iter()
                        .find(|r| r.id == id)
                        .map(|r| format!("\"{}\" ({})", r.name, client_kind_display(&r.kind)))
                        .unwrap_or_else(|| format!("download client #{}", id))
                };
                let detail = errors
                    .iter()
                    .map(|(id, e)| format!("{}: {}", describe(*id), e))
                    .collect::<Vec<_>>()
                    .join("; ");
                crate::services::logger::warn(
                    &state.db,
                    crate::models::log::LogCategory::DownloadClient,
                    "Queue load failed for one or more download clients",
                    &detail,
                )
                .await;
                let names = errors
                    .iter()
                    .map(|(id, _)| describe(*id))
                    .collect::<Vec<_>>()
                    .join(", ");
                let lead = if errors.len() == 1 {
                    format!("Can't reach the download client {}.", names)
                } else {
                    format!("Can't reach {} download clients: {}.", errors.len(), names)
                };
                let partial = if errors.len() < pool.clients.len() {
                    " Queues from the other clients are still shown."
                } else {
                    ""
                };
                format!(
                    "{}{} Check the connection details under Settings → Download Clients; the full error is in System → Logs.",
                    lead, partial
                )
            };
            (views, error_msg)
        }
    } else {
        (Vec::new(), String::new())
    };
    if tab == "queue" {
        match private_transfers(&state.db).await {
            Ok(jobs) => queue.extend(jobs),
            Err(error) => {
                tracing::warn!(%error,"Could not load receive-only transfers");
                queue_error.push_str(" Receive-only status unavailable.");
            }
        }
    }
    let queue_error = if import_known {
        queue_error
    } else {
        format!("{queue_error} Import status is unavailable; completed jobs remain visible.")
    };
    if fragment {
        if !any_client_ok {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "Download clients are unavailable. The last displayed queue is retained.",
            )
                .into_response();
        }
        return Html(
            QueueTemplate {
                queue: if source_fragment {
                    &source_jobs
                } else {
                    &queue
                },
                queue_error: &queue_error,
                usenet_history: if source_fragment {
                    &[]
                } else {
                    &usenet_history
                },
                source_controls: source_fragment,
            }
            .render()
            .unwrap_or_default(),
        )
        .into_response();
    }

    let history = if tab == "history" {
        grabbed_torrents::get_all_with_series(&state.db, 500, &title_language)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let blocklist = if tab == "blocklist" {
        grabbed_torrents::get_blocked(&state.db, &title_language)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let mut seed_reviews = Vec::new();
    let mut seed_accepted = Vec::new();
    let mut seed_previous = Vec::new();
    for r in all_reviews {
        if !current_sources.contains(&(r.client_id, r.hash.to_ascii_lowercase())) {
            seed_previous.push(r);
        } else if r.verdict == "Accepted" {
            seed_accepted.push(r);
        } else {
            seed_reviews.push(r);
        }
    }
    let accepted_only_seeding = crate::models::config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .is_some_and(|c| c.accepted_only_seeding);
    let seed_check_running = crate::services::seed_policy::CHECK_LOCK.try_lock().is_err();
    let retire_unaccepted_sources = crate::models::config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .is_some_and(|c| c.retire_unaccepted_sources);
    let records = if tab == "seeding" {
        crate::models::seed_policy::retirements(&state.db)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let cleanup = if tab == "seeding" {
        cleanup::load().await
    } else {
        cleanup::History::default()
    };
    let source_retirements = records
        .into_iter()
        .map(|record| cleanup::RetirementView {
            cleanup: cleanup.for_source(record.client_id, &record.hash),
            record,
        })
        .collect();
    let source_edition_cases = if seed_reviews.is_empty() {
        HashMap::new()
    } else {
        crate::models::edition_review::open_source_cases(&state.db)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|(client_id, hash, case_id)| ((client_id, hash), case_id))
            .collect()
    };
    let removed_sources = if tab == "seeding" {
        crate::models::removal_sources::unresolved(&state.db).await
    } else {
        Ok(Vec::new())
    };
    let failed_sources = if tab == "seeding" && params.check_failed {
        Some(crate::services::post_processing::failed_source_review::overview(&state.db).await)
    } else {
        None
    };
    let template = DownloadsTemplate {
        removed_sources,
        failed_sources,
        source_jobs,
        seed_accepted,
        seed_previous,
        source_edition_cases,
        retention: if tab == "seeding" {
            crate::services::post_processing::retained_cleanup::overview(&state.db).await
        } else {
            Default::default()
        },
        cleanup_summary: cleanup.summary(),
        cleanup_error: cleanup.error,
        retire_unaccepted_sources,
        source_retirements,
        seed_reviews,
        accepted_only_seeding,
        seed_check_running,
        page: "downloads".to_string(),
        tab,
        queue,
        usenet_history,
        queue_error,
        history,
        blocklist,
        title_language: title_language.clone(),
    };
    Html(template.render().unwrap_or_default()).into_response()
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct TorrentActionForm {
    hash: String,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct TorrentDeleteForm {
    hash: String,
    #[serde(default)]
    delete_files: bool,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct BlocklistRemoveForm {
    pub id: i64,
}

#[utoipa::path(
    post,
    path = "/api/downloads/pause",
    tag = "Downloads",
    summary = "Pause a torrent",
    description = "Pause an active torrent download in the configured download client.",
    request_body = TorrentActionForm,
    responses(
        (status = 200, description = "Torrent paused", body = serde_json::Value),
        (status = 400, description = "Download client not configured"),
    ),
)]
pub async fn api_pause_torrent(
    State(state): State<AppState>,
    Json(form): Json<TorrentActionForm>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    let client = resolve_client_for_hash(&state, &form.hash).await.ok_or((
        axum::http::StatusCode::BAD_REQUEST,
        "Download client not configured".to_string(),
    ))?;
    client
        .pause(&form.hash)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(serde_json::json!({"ok": true})))
}

#[utoipa::path(
    post,
    path = "/api/downloads/resume",
    tag = "Downloads",
    summary = "Resume a torrent",
    description = "Resume a paused torrent download in the configured download client.",
    request_body = TorrentActionForm,
    responses(
        (status = 200, description = "Torrent resumed", body = serde_json::Value),
        (status = 400, description = "Download client not configured"),
    ),
)]
pub async fn api_resume_torrent(
    State(state): State<AppState>,
    Json(form): Json<TorrentActionForm>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    let client = resolve_client_for_hash(&state, &form.hash).await.ok_or((
        axum::http::StatusCode::BAD_REQUEST,
        "Download client not configured".to_string(),
    ))?;
    client
        .resume(&form.hash)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(serde_json::json!({"ok": true})))
}

#[utoipa::path(
    post,
    path = "/api/downloads/delete",
    tag = "Downloads",
    summary = "Delete a torrent",
    description = "Remove a torrent from the configured download client. Optionally delete downloaded files.",
    request_body = TorrentDeleteForm,
    responses(
        (status = 200, description = "Torrent deleted", body = serde_json::Value),
        (status = 400, description = "Download client not configured"),
    ),
)]
pub async fn api_delete_torrent(
    State(state): State<AppState>,
    Json(form): Json<TorrentDeleteForm>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    let client = resolve_client_for_hash(&state, &form.hash).await.ok_or((
        axum::http::StatusCode::BAD_REQUEST,
        "Download client not configured".to_string(),
    ))?;
    client
        .delete(&form.hash, form.delete_files)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(serde_json::json!({"ok": true})))
}

#[utoipa::path(
    post,
    path = "/api/downloads/blocklist/remove",
    tag = "Downloads",
    summary = "Remove from blocklist",
    description = "Remove a grabbed torrent entry from the blocklist by its database ID. \
                   HTMX requests get an empty 200 (so `hx-swap=outerHTML` removes the row); \
                   non-HTMX requests get a 303 redirect back to the blocklist tab. \
                   Form-encoded body (was JSON pre-issue-#129; the JSON path had no API \
                   consumer beyond the JS that this handler's HTMX form replaces).",
    request_body = BlocklistRemoveForm,
    responses(
        (status = 200, description = "Entry removed (HTMX)"),
        (status = 303, description = "Entry removed (form-POST fallback) — redirects to /downloads?tab=blocklist"),
        (status = 500, description = "Database error"),
    ),
)]
pub async fn api_blocklist_remove(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<BlocklistRemoveForm>,
) -> Result<Response, (StatusCode, String)> {
    grabbed_torrents::remove(&state.db, form.id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if is_htmx {
        // Empty 200 — `hx-swap=outerHTML` on the row strips it from
        // the DOM. Same shape as the Phase 1 settings deletes.
        Ok(StatusCode::OK.into_response())
    } else {
        Ok(Redirect::to("/downloads?tab=blocklist&msg=Entry+removed").into_response())
    }
}

#[derive(Deserialize)]
pub struct SeedingSettingsForm {
    #[serde(default)]
    enabled: Option<String>,
    #[serde(default)]
    retire_unaccepted: Option<String>,
}

/// Separate form: saving other settings cannot clear this switch.
pub async fn seeding_settings(
    State(state): State<AppState>,
    HxRequest(hx): HxRequest,
    Form(form): Form<SeedingSettingsForm>,
) -> Response {
    let _guard = crate::handlers::settings::CONFIG_WRITE_LOCK.lock().await;
    let mut cfg = match crate::models::config::get_config(&state.db).await {
        Ok(Some(c)) => c,
        _ => return (StatusCode::INTERNAL_SERVER_ERROR, "Settings unavailable").into_response(),
    };
    cfg.accepted_only_seeding = form.enabled.is_some();
    cfg.retire_unaccepted_sources = form.retire_unaccepted.is_some();
    if crate::models::config::save_config(&state.db, &cfg)
        .await
        .is_err()
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not save seeding policy",
        )
            .into_response();
    }
    crate::handlers::responses::htmx_aware_redirect(hx, "/downloads?tab=seeding").into_response()
}

#[derive(Deserialize)]
pub struct ReconsiderSourceForm {
    client_id: i64,
    hash: String,
}
/// Reconsideration clears only this policy exclusion. Older failure blocks and
/// all verification requirements remain. It starts no download or seed job.
pub async fn reconsider_seed_source(
    State(state): State<AppState>,
    HxRequest(hx): HxRequest,
    Form(form): Form<ReconsiderSourceForm>,
) -> Response {
    let Some(hash) = crate::services::download_client::normalize_info_hash(&form.hash) else {
        return (StatusCode::BAD_REQUEST, "Invalid source identity").into_response();
    };
    let _config = crate::handlers::settings::CONFIG_WRITE_LOCK.lock().await;
    let _source = crate::services::download_client::source_guard::SOURCE_ACTION_LOCK
        .write()
        .await;
    if crate::models::seed_policy::unblock(&state.db, form.client_id, &hash)
        .await
        .is_err()
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not reconsider source",
        )
            .into_response();
    }
    crate::handlers::responses::htmx_aware_redirect(hx, "/downloads?tab=seeding").into_response()
}

/// Owned operation: navigation or a page disconnect cannot interrupt review.
pub async fn check_seed_sources(
    State(state): State<AppState>,
    HxRequest(hx): HxRequest,
) -> Response {
    let Ok(guard) = crate::services::seed_policy::CHECK_LOCK
        .clone()
        .try_lock_owned()
    else {
        return (StatusCode::CONFLICT, "A source check is already running").into_response();
    };
    crate::services::shutdown::spawn(async move {
        let _guard = guard;
        // Hold unknown completed jobs before any potentially slow source probes.
        let result = async {
            crate::services::seed_policy::check_all(&state, false).await?;
            crate::services::seed_policy::check_all(&state, true).await
        }
        .await;
        if let Err(e) = result {
            crate::services::logger::warn(
                &state.db,
                crate::models::log::LogCategory::DownloadClient,
                "Torrent source check failed",
                &e,
            )
            .await;
        }
    });
    crate::handlers::responses::htmx_aware_redirect(hx, "/downloads?tab=seeding").into_response()
}

#[cfg(test)]
mod queue_tests;

#[cfg(test)]
mod tests {
    use super::*;

    // Mirror of the exhaustive-match pattern in
    // `services::download_client::tests::all_variants_with_slugs` —
    // a new enum variant has to be added to the inner match before
    // the test compiles, which forces both state_label and
    // state_badge_class to get an explicit mapping instead of
    // falling through to a fallback arm.
    fn all_variants_with_expected() -> Vec<(DownloadItemState, &'static str, &'static str, bool)> {
        // (variant, expected_label, expected_badge_class, expected_is_paused)
        use DownloadItemState::*;
        fn _exhaustive(v: DownloadItemState) {
            match v {
                Downloading | DownloadingStalled | DownloadingQueued | CheckingDownload => {}
                Seeding | SeedingStalled | SeedingQueued | CheckingSeed => {}
                Paused | PausedComplete => {}
                Warning | Removed | Errored => {}
            }
        }
        vec![
            (Downloading, "Downloading", "log-badge-debug", false),
            (DownloadingStalled, "Stalled", "log-badge-warn", false),
            (DownloadingQueued, "Queued", "log-badge-warn", false),
            (CheckingDownload, "Checking", "", false),
            (Seeding, "Seeding", "log-badge-info", false),
            (SeedingStalled, "Seeding", "log-badge-info", false),
            (SeedingQueued, "Queued", "log-badge-warn", false),
            (CheckingSeed, "Checking", "", false),
            (Paused, "Paused", "log-badge-warn", true),
            (PausedComplete, "Paused", "log-badge-info", true),
            (Removed, "Removed", "", false),
            (Warning, "Warning", "log-badge-warn", false),
            (Errored, "Error", "log-badge-error", false),
        ]
    }

    #[test]
    fn state_label_covers_every_variant() {
        for (v, label, _, _) in all_variants_with_expected() {
            assert_eq!(state_label(v), label, "label mismatch for {v:?}");
        }
    }

    #[test]
    fn state_badge_class_covers_every_variant() {
        for (v, _, badge, _) in all_variants_with_expected() {
            assert_eq!(state_badge_class(v), badge, "badge mismatch for {v:?}");
        }
    }

    fn item(kind: DownloadItemState) -> crate::services::download_client::DownloadItem {
        crate::services::download_client::DownloadItem {
            hash: "a".repeat(40),
            name: "Fixture".into(),
            size: 1024,
            progress: 1.0,
            dlspeed: 0,
            state: "native warning".into(),
            category: String::new(),
            eta: 0,
            save_path: String::new(),
            content_path: String::new(),
            state_kind: kind,
            seeding_done: false,
        }
    }

    fn imported(state: &str) -> ImportStatus {
        ImportStatus {
            pack_review_id: None,
            state: state.into(),
            failure_reason: String::new(),
            completed: state == "imported" || state == "replaced",
        }
    }

    #[test]
    fn completed_sources_leave_work_only_with_known_ownership() {
        let complete = item(DownloadItemState::PausedComplete);
        assert_eq!(
            job_view(&complete, "torrent", Some(&imported("imported"))).0,
            JobLocation::Sources
        );
        let (location, view) = job_view(&complete, "torrent", Some(&imported("pending")));
        assert_eq!(location, JobLocation::Work);
        assert_eq!(view.state_label, "Awaiting import");
        let (location, view) = job_view(&complete, "torrent", None);
        assert_eq!(location, JobLocation::Work);
        assert_eq!(view.state_label, "Import status unavailable");
        assert!(!view.can_resume);
        let html = QueueTemplate {
            queue: &[view],
            usenet_history: &[],
            queue_error: "",
            source_controls: false,
        }
        .render()
        .unwrap();
        assert!(!html.contains("data-dl-action=\"resume\""));
    }

    #[test]
    fn usenet_history_records_outcomes_without_transfer_controls() {
        let complete = item(DownloadItemState::PausedComplete);
        for (state, label) in [
            ("imported", "Imported"),
            ("replaced", "Replaced"),
            ("failed", "Failed"),
            ("removed", "Removed"),
            ("cancelled", "Cancelled"),
        ] {
            let (location, view) = job_view(&complete, "usenet", Some(&imported(state)));
            assert_eq!(location, JobLocation::UsenetHistory);
            assert_eq!(view.state_label, label);
            assert!(!view.can_resume && !view.can_pause);
        }
        let mut rejected = imported("failed");
        rejected.failure_reason = "requirements_rejected".into();
        assert_eq!(
            job_view(&complete, "usenet", Some(&rejected)).1.state_label,
            "Requirements rejected"
        );
    }

    #[test]
    fn uncertain_pending_and_warning_jobs_stay_in_current_work() {
        let complete = item(DownloadItemState::PausedComplete);
        for import in [None, Some(imported("pending")), Some(imported("unknown"))] {
            assert_eq!(
                job_view(&complete, "usenet", import.as_ref()).0,
                JobLocation::Work
            );
        }
        let mut incomplete_record = imported("imported");
        incomplete_record.completed = false;
        let (location, view) = job_view(&complete, "usenet", Some(&incomplete_record));
        assert_eq!(location, JobLocation::Work);
        assert_eq!(view.state_label, "Import record needs review");
        let (location, view) = job_view(
            &item(DownloadItemState::Warning),
            "usenet",
            Some(&imported("imported")),
        );
        assert_eq!(location, JobLocation::Work);
        assert_eq!(view.state_label, "Needs review");
        assert_eq!(view.detail, "native warning");
        assert_eq!(
            job_view(
                &item(DownloadItemState::Downloading),
                "usenet",
                Some(&imported("imported"))
            )
            .0,
            JobLocation::Work
        );
    }

    #[tokio::test]
    async fn private_transfer_shows_the_import_wait_without_native_controls() {
        let db = crate::test_support::in_memory_pool().await;
        let sid = crate::test_support::seed_series(&db, 601, "Example").await;
        let key = format!("receive-{}", "a".repeat(32));
        let id =
            crate::test_support::seed_grabbed_torrent(&db, sid, &key, "Private source", &[8]).await;
        sqlx::query("UPDATE grabbed_torrents SET verification='unverifiable',import_wait='Partial download kept. Retry eligible at 12:00 UTC.' WHERE id=?")
            .bind(id).execute(&db).await.unwrap();
        let jobs = private_transfers(&db).await.unwrap();
        assert_eq!(jobs.len(), 1);
        let html = QueueTemplate {
            queue: &jobs,
            usenet_history: &[],
            queue_error: "",
            source_controls: false,
        }
        .render()
        .unwrap();
        assert!(
            html.contains("Private source")
                && html.contains("Partial download kept. Retry eligible at 12:00 UTC.")
        );
        assert!(!html.contains("data-dl-action"));
        sqlx::query("UPDATE grabbed_torrents SET state='imported' WHERE id=?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        assert!(private_transfers(&db).await.unwrap().is_empty());
    }

    #[test]
    fn past_usenet_results_render_separately_from_current_transfers() {
        let work = job_view(
            &item(DownloadItemState::PausedComplete),
            "usenet",
            Some(&imported("pending")),
        )
        .1;
        let past = job_view(
            &item(DownloadItemState::PausedComplete),
            "usenet",
            Some(&imported("imported")),
        )
        .1;
        let html = QueueTemplate {
            queue: &[work],
            usenet_history: &[past],
            queue_error: "",
            source_controls: false,
        }
        .render()
        .unwrap();
        let (work, past) = html.split_once("id=\"usenet-history\"").unwrap();
        assert!(work.contains("Awaiting import") && !work.contains("Imported"));
        assert!(past.contains("Imported"));
        assert!(
            !past.contains("data-dl-action=\"resume\"")
                && !past.contains("data-dl-action=\"pause\"")
        );
        assert!(past.contains("data-dl-action=\"delete\""));
        assert!(!past.contains("<th>Progress</th>"));
    }

    #[test]
    fn partial_client_error_keeps_healthy_rows_and_source_resume_gate() {
        let mut source = torrent_to_view(&item(DownloadItemState::PausedComplete));
        source.can_resume = false;
        let html = QueueTemplate {
            queue: &[source],
            usenet_history: &[],
            source_controls: true,
            queue_error: "Other client unavailable",
        }
        .render()
        .unwrap();
        assert!(html.contains("Other client unavailable"));
        assert!(html.contains("Fixture"));
        assert!(!html.contains("data-dl-action=\"resume\""));
        assert!(html.contains("data-dl-action=\"delete\""));
    }

    // ── format_size ───────────────────────────────────────────────────

    #[test]
    fn format_size_zero_or_negative_renders_zero_bytes() {
        // Negative bytes can't physically happen, but i64 lets the
        // value through. The defensive `<= 0` arm exists for that
        // case; pin it with both 0 and a negative input. The string
        // is a literal "0 B" so the queue row renders something
        // rather than an empty cell.
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(-1), "0 B");
    }

    #[test]
    fn format_size_under_1_kib_uses_b_with_no_decimals() {
        // First-tier units render with no decimal — "12 B" reads more
        // naturally than "12.0 B" for tiny values.
        assert_eq!(format_size(1), "1 B");
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1023), "1023 B");
    }

    #[test]
    fn format_size_unit_boundaries_round_to_one_decimal() {
        // 1 KB = 1024 → "1.0 KB" (note: KB unit-string, decimal on).
        assert_eq!(format_size(1024), "1.0 KB");
        // 1 MB.
        assert_eq!(format_size(1024 * 1024), "1.0 MB");
        // 1 GB.
        assert_eq!(format_size(1024i64.pow(3)), "1.0 GB");
        // 1 TB — top unit, larger values stay in TB.
        assert_eq!(format_size(1024i64.pow(4)), "1.0 TB");
    }

    #[test]
    fn format_size_clamps_at_top_unit() {
        // Beyond TB (1024^4), the index is capped at 4 (TB) so a
        // hypothetical PB-sized torrent doesn't underflow into an
        // empty unit slot.
        let huge = 1024i64.pow(5);
        assert!(format_size(huge).ends_with(" TB"), "{}", format_size(huge));
    }

    // ── format_speed ─────────────────────────────────────────────────

    #[test]
    fn format_speed_zero_renders_blank() {
        // 0 bps means "no transfer in flight" — surface as blank so
        // the queue row reads cleanly rather than "0 B/s".
        assert_eq!(format_speed(0), "");
        assert_eq!(format_speed(-1), "");
    }

    #[test]
    fn format_speed_appends_per_second_to_size() {
        assert_eq!(format_speed(1024), "1.0 KB/s");
        assert_eq!(format_speed(2 * 1024 * 1024), "2.0 MB/s");
    }

    // ── format_eta ───────────────────────────────────────────────────

    #[test]
    fn format_eta_zero_or_sentinel_renders_blank() {
        assert_eq!(format_eta(0), "");
        assert_eq!(format_eta(-1), "");
        // 8_640_000s = 100 days. qBit returns this as the "infinity"
        // sentinel; treat as unknown, render blank.
        assert_eq!(format_eta(8_640_000), "");
        assert_eq!(format_eta(9_999_999), "");
    }

    #[test]
    fn format_eta_seconds_only_under_one_minute() {
        assert_eq!(format_eta(45), "45s");
        assert_eq!(format_eta(1), "1s");
    }

    #[test]
    fn format_eta_minutes_and_seconds_under_one_hour() {
        assert_eq!(format_eta(60), "1m 0s");
        assert_eq!(format_eta(125), "2m 5s");
    }

    #[test]
    fn format_eta_hours_and_minutes_at_or_above_one_hour() {
        // Seconds drop out at the hour level — "1h 30m 5s" would be
        // visual noise for an ETA estimate that's already coarse.
        assert_eq!(format_eta(3600), "1h 0m");
        assert_eq!(format_eta(3661), "1h 1m");
        assert_eq!(format_eta(7320), "2h 2m");
    }

    // ── normalize_tab ────────────────────────────────────────────────

    #[test]
    fn normalize_tab_known_tabs_pass_through() {
        assert_eq!(normalize_tab(Some("history".into())), "history");
        assert_eq!(normalize_tab(Some("blocklist".into())), "blocklist");
    }

    #[test]
    fn normalize_tab_unknown_or_missing_defaults_to_queue() {
        // Queue is the natural landing — opening /downloads with no
        // explicit tab should show what's currently transferring.
        assert_eq!(normalize_tab(None), "queue");
        assert_eq!(normalize_tab(Some("garbage".into())), "queue");
        assert_eq!(normalize_tab(Some("".into())), "queue");
    }

    #[test]
    fn torrent_view_is_paused_flag_matches_enum() {
        // Drives the pause/resume button on the queue row. Reading
        // a client-native "paused" prefix from the legacy
        // `state.starts_with("paused")` path would silently break
        // for Transmission (numeric states) and rtorrent (computed
        // strings) — the derivation has to go through state_kind.
        for (v, _, _, expected_paused) in all_variants_with_expected() {
            let item = crate::services::download_client::DownloadItem {
                hash: "a".repeat(40),
                name: "Release".to_string(),
                size: 0,
                progress: 0.0,
                dlspeed: 0,
                state: String::new(),
                category: String::new(),
                eta: 0,
                save_path: String::new(),
                content_path: String::new(),
                state_kind: v,
                seeding_done: false,
            };
            let view = torrent_to_view(&item);
            assert_eq!(view.is_paused, expected_paused, "is_paused for {v:?}");
        }
    }
}
