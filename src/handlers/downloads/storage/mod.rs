//! Read-only, on-demand inventory. Import and cleanup workers retain exclusive
//! responsibility for policy, verification, scheduling and file removal.
mod disk;
mod records;
#[cfg(test)]
mod tests;

use crate::{
    AppState,
    models::{config, download_clients},
    services::{
        download_client::DownloadItemState,
        post_processing::{failed_source_cleanup, retained_cleanup},
        receive_only,
    },
};
use askama::Template;
use axum::{
    http::StatusCode,
    response::{Html, IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use disk::{Observation, Scope};
use futures_util::{StreamExt, stream::FuturesUnordered};
use records::Source;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

#[derive(Template)]
#[template(path = "download_storage.html")]
struct StoragePage {
    title_language: String,
    page: &'static str,
    tab: &'static str,
}

#[derive(Template, Default)]
#[template(path = "partials/downloads/storage.html")]
struct Report {
    collection: Option<failed_source_cleanup::collection::Report>,
    residue: Vec<failed_source_cleanup::extra::Outcome>,
    rows: Vec<Row>,
    exclusive: u64,
    shared: u64,
    preview: u64,
    measured: usize,
    unknown: usize,
    historical_unmeasured: usize,
    untracked: usize,
    partial_clients: bool,
    truncated: bool,
    measured_at: String,
}

struct Row {
    grab: i64,
    title: String,
    episodes: String,
    client: &'static str,
    name: String,
    kind: &'static str,
    label: &'static str,
    reason: String,
    schedule: String,
    bytes: Option<u64>,
    shared: bool,
    review: Option<i64>,
}

#[derive(Default)]
struct Clients {
    // Absence from the native listing is never evidence of deletion.
    completed: HashMap<(i64, String), DownloadItemState>,
    partial: bool,
}

impl Clients {
    async fn read(state: &AppState) -> Self {
        let pool = state.download_clients.read().await.clone();
        let mut live = Self::default();
        let mut requests = FuturesUnordered::new();
        for (&client, c) in &pool.clients {
            if c.protocol() == "torrent" {
                requests.push(async move {
                    (
                        client,
                        tokio::time::timeout(Duration::from_secs(5), c.list_scoped()).await,
                    )
                });
            }
        }
        while let Some((client, result)) = requests.next().await {
            let Ok(Ok(items)) = result else {
                live.partial = true;
                continue;
            };
            for item in items {
                if item.state_kind.is_complete() && item.progress == 1.0 {
                    live.completed
                        .insert((client, item.hash.to_ascii_lowercase()), item.state_kind);
                }
            }
        }
        live
    }
}

fn schedule(s: &Source, enabled: bool, now: i64) -> String {
    let Some(next) = s.next_check else {
        return String::new();
    };
    if matches!(s.status.as_str(), "interrupted" | "removed" | "protected") {
        return String::new();
    }
    if !enabled {
        return "Automatic checks off".into();
    }
    let apply = if s.rejected {
        failed_source_cleanup::applies()
    } else {
        retained_cleanup::applies()
    };
    if next <= now || (s.status == "eligible" && apply) {
        return "Check due".into();
    }
    DateTime::from_timestamp(next, 0)
        .map(|dt| dt.format("Next check · %b %-d, %H:%M UTC").to_string())
        .unwrap_or_else(|| "Check time unknown".into())
}

// Only a file receipt can name its episodes. A grab may cover the entire season.
fn episode_label(raw: &str) -> String {
    let Ok(numbers) = serde_json::from_str::<Vec<i32>>(raw) else {
        return String::new();
    };
    match numbers.as_slice() {
        [] => String::new(),
        [e] => format!("E{e:02}"),
        [first, .., last]
            if numbers
                .windows(2)
                .all(|pair| pair[0].checked_add(1) == Some(pair[1])) =>
        {
            format!("E{first:02}–{last:02}")
        }
        other => format!("{} episodes", other.len()),
    }
}

fn row(
    s: Source,
    obs: Observation,
    live: Option<DownloadItemState>,
    enabled: bool,
    now: i64,
) -> Row {
    let receive = receive_only::job_id(&s.hash).is_some();
    let torrent = !receive && download_clients::protocol_for_kind(&s.kind) == Some("torrent");
    let mut r = Row {
        grab: s.grab,
        title: s.title.clone(),
        episodes: episode_label(&s.episodes),
        client: if receive {
            "Receive only"
        } else {
            super::client_kind_display(&s.kind)
        },
        name: std::path::Path::new(&s.path)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        kind: "unknown",
        label: "Unverified",
        reason: s.reason.clone(),
        schedule: String::new(),
        bytes: None,
        shared: false,
        review: s.review,
    };
    if let Observation::Present {
        allocated, shared, ..
    } = obs
    {
        r.bytes = Some(allocated);
        r.shared = shared;
    }
    if s.review.is_some() || s.status == "interrupted" {
        r.kind = "review";
        r.label = "Needs review";
        if s.status == "interrupted" {
            r.reason = format!("Cleanup interrupted. {}", s.reason);
        }
        match obs {
            Observation::Unknown(reason) => r.reason = format!("{reason} {}", r.reason),
            Observation::Absent { .. } => r.reason.push_str(" No file at the recorded path."),
            _ => {}
        }
        return r;
    }
    if !torrent && live.is_none() {
        r.schedule = schedule(&s, enabled, now);
    }
    match obs {
        Observation::Unknown(reason) => {
            r.reason = if s.status == "held" && !s.reason.is_empty() {
                format!("{reason} Last check · {}", s.reason)
            } else {
                reason.into()
            };
            return r;
        }
        Observation::Absent { empty_folder } => {
            if s.status == "removed" {
                r.kind = "history";
                (r.label, r.reason) = if empty_folder {
                    (
                        "Empty folder",
                        "The original was removed. The job folder is empty.".into(),
                    )
                } else {
                    (
                        "Removed",
                        "The recorded original is gone. Other files are outside this check.".into(),
                    )
                };
                r.bytes = Some(0);
            } else {
                r.reason = "No file at the recorded path. Removal is unconfirmed.".into();
            }
            return r;
        }
        Observation::Present { .. } => {}
    }
    if s.archived {
        r.kind = "kept";
        r.label = "Release removed";
    } else if s.status == "retired" && live.is_none() {
        r.kind = "kept";
        r.label = "Rejected torrent";
        r.reason = "Ryokan removed and blocked this job. A file of the recorded size remains at its old path. Verify it before removal.".into();
    } else if torrent || live.is_some() {
        r.kind = "kept";
        r.reason = "Torrent originals are excluded from Tdarr cleanup.".into();
        r.label = match live {
            Some(DownloadItemState::Seeding | DownloadItemState::SeedingStalled) => {
                r.kind = "seeding";
                "Seeding"
            }
            Some(DownloadItemState::PausedComplete) => "Paused",
            Some(DownloadItemState::SeedingQueued) => "Queued to seed",
            Some(DownloadItemState::CheckingSeed) => "Client checking",
            _ => {
                r.reason = "No current completed job confirmed by the client.".into();
                "Torrent file"
            }
        };
    } else if s.status != "legacy" {
        (r.kind, r.label) = match s.status.as_str() {
            "eligible" if s.next_check.is_some() && !s.identity.is_empty() && !r.shared => {
                ("verified", "Passed preview")
            }
            "eligible" => {
                r.reason = if r.shared {
                    "This file shares its storage with another path.".into()
                } else {
                    "The saved preview no longer matches an active check.".into()
                };
                ("unknown", "Unverified")
            }
            "protected" => ("kept", "Protected"),
            "held" => ("waiting", "On hold"),
            "waiting" => (
                "waiting",
                if s.rejected {
                    "Awaiting replacement"
                } else {
                    "Awaiting check"
                },
            ),
            _ => ("unknown", "Unverified"),
        };
        if r.reason.is_empty() {
            r.reason = "Ryokan has not completed this file check yet.".into();
        }
    }
    r
}

fn display_bytes(bytes: impl std::borrow::Borrow<u64>) -> String {
    crate::services::recycle::human_bytes(*bytes.borrow())
}

type Outcomes<'a> = std::collections::BTreeMap<
    (&'a str, &'a str, &'a str),
    Vec<&'a failed_source_cleanup::extra::Outcome>,
>;

impl Report {
    fn residue_groups(&self) -> Outcomes<'_> {
        let mut groups = Outcomes::new();
        for row in &self.residue {
            let status = match row.status.as_str() {
                "interrupted" => "Check staging",
                "held" => "Held",
                "preview" => "Passed preview",
                "removed" => "Removed",
                _ => "Waiting",
            };
            groups
                .entry((status, &row.kind, &row.reason))
                .or_default()
                .push(row);
        }
        groups
    }

    fn build(mut files: Vec<Source>, live: Clients, scope: Scope, processing: bool) -> Self {
        let now = Utc::now();
        let mut out = Self {
            partial_clients: live.partial,
            measured_at: now.format("%b %-d, %H:%M UTC").to_string(),
            ..Self::default()
        };
        let mut seen = HashSet::new();
        let mut tracked = HashSet::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        // Prefer actionable/held evidence over a prior preview on duplicate paths.
        files.sort_by_key(|s| {
            (
                s.review.is_none(),
                s.status != "interrupted",
                s.status == "retired",
                s.status == "legacy",
                s.status == "eligible",
                s.archived,
                s.grab,
            )
        });
        for s in files {
            if Instant::now() >= deadline {
                out.truncated = true;
                break;
            }
            let key = (s.client, s.hash.to_ascii_lowercase());
            let state = if s.archived {
                None
            } else {
                live.completed.get(&key).copied()
            };
            let obs = scope.inspect(&s);
            if let Observation::Present {
                key: inode,
                allocated,
                shared,
            } = obs
            {
                if !s.archived {
                    tracked.insert(key);
                }
                if seen.insert(inode) {
                    out.measured += 1;
                    if shared {
                        out.shared = out.shared.saturating_add(allocated)
                    } else {
                        out.exclusive = out.exclusive.saturating_add(allocated)
                    }
                } else {
                    if s.review.is_none() && s.status != "interrupted" {
                        continue;
                    }
                    // Keep the action on a second review, without double counting.
                    let mut duplicate = row(s, obs, state, false, now.timestamp());
                    duplicate.bytes = None;
                    duplicate
                        .reason
                        .push_str(" Already counted in another row.");
                    out.rows.push(duplicate);
                    continue;
                }
            } else if matches!(s.status.as_str(), "legacy" | "retired") && state.is_none() {
                // Keep old, unmeasurable paths separate from both proven removals
                // and open cases. A missing mount is not evidence of a deletion.
                out.historical_unmeasured += 1;
                continue;
            }
            let enabled = processing
                && if s.rejected {
                    failed_source_cleanup::enabled()
                } else {
                    retained_cleanup::enabled()
                };
            let r = row(s, obs, state, enabled, now.timestamp());
            if r.kind == "verified" && !r.shared {
                out.preview = out.preview.saturating_add(r.bytes.unwrap_or(0));
            }
            if r.bytes.is_none() {
                out.unknown += 1;
            }
            out.rows.push(r);
        }
        out.untracked = live
            .completed
            .keys()
            .filter(|k| !tracked.contains(k))
            .count();
        out.rows.sort_by_key(|r| {
            (
                r.bytes.is_none(),
                r.bytes == Some(0),
                r.shared,
                std::cmp::Reverse(r.bytes),
                r.grab,
            )
        });
        out
    }
    fn total(&self) -> u64 {
        self.exclusive.saturating_add(self.shared)
    }
    fn percent(&self) -> u64 {
        (100.0 * self.exclusive as f64 / self.total().max(1) as f64).round() as u64
    }
}

fn html(t: impl Template) -> Response {
    match t.render() {
        Ok(body) => Html(body).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

pub(super) async fn page(state: &AppState, fragment: bool) -> Response {
    if !fragment {
        return html(StoragePage {
            title_language: config::get_title_language(&state.db).await,
            page: "downloads",
            tab: "storage",
        });
    }
    static SCAN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let Ok(permit) = SCAN.try_lock() else {
        return StatusCode::CONFLICT.into_response();
    };
    let Ok(Some(cfg)) = config::get_config(&state.db).await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let files = match records::load(&state.db).await {
        Ok(files) => files,
        Err(error) => {
            tracing::warn!(%error, "Cannot load download storage records");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let clients = Clients::read(state).await;
    // Keep the mutex in the blocking task if a slow mount outlives the request.
    let task = tokio::task::spawn_blocking(move || {
        let _guard = permit;
        Report::build(
            files,
            clients,
            Scope::new(&cfg.media_root, &cfg.recycle_bin_path),
            cfg.post_processing_enabled,
        )
    });
    match tokio::time::timeout(Duration::from_secs(25), task).await {
        Ok(Ok(mut report)) => {
            report.collection = failed_source_cleanup::collection::latest(&state.db).await;
            report.residue = match failed_source_cleanup::extra::report(&state.db).await {
                Ok(results) => results,
                Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
            };
            html(report)
        }
        _ => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}
