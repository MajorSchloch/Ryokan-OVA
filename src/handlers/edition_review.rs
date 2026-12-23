//! Browser entry points for an exact episode edition review.
use std::{path::Path, process::Stdio, time::Duration};

use askama::Template;
use axum::{
    Form,
    body::Body,
    extract::{Path as UrlPath, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Response},
};
use axum_htmx::HxRequest;

use crate::{
    AppState,
    models::{config, edition_review as reviews, series},
    services::{
        edition_review::{
            checked_current, checked_paths, checked_source, comparison_token, matches_comparison,
        },
        media_info::{self, MediaInfo},
        media_requirements::Policy,
    },
};

const MAX_CLIP_BYTES: u64 = 4 << 20;
static CLIP_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

#[derive(Template)]
#[template(path = "edition_review.html")]
struct Page {
    page: &'static str,
    title_language: String,
    title: String,
    series_id: i64,
    episode: i32,
    current: Candidate,
    candidates: Vec<Candidate>,
    current_changed: bool,
    message: String,
    return_to: String,
    job: Option<String>,
    decision_pending: bool,
}

struct Candidate {
    id: i64,
    name: String,
    duration: String,
    quality: String,
    audio: String,
    subtitles: String,
    status: String,
    reason: String,
    comparison: String,
    playable: bool,
    meets_minimum: bool,
}

impl Candidate {
    fn unavailable(review: &reviews::Review) -> Self {
        Self {
            id: review.id,
            name: Path::new(&review.current_path)
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into(),
            duration: "Unknown".into(),
            quality: "Unknown".into(),
            audio: "Unverified".into(),
            subtitles: "Unverified".into(),
            status: "Current file changed or unavailable".into(),
            reason: String::new(),
            comparison: String::new(),
            playable: false,
            meets_minimum: false,
        }
    }

    fn from_info(
        review: &reviews::Review,
        path: &Path,
        info: &MediaInfo,
        policy: &Policy,
        source: bool,
    ) -> Self {
        let verdict = policy.status(info);
        let facts = FileFacts::from_info(info);
        Self {
            id: review.id,
            name: path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into(),
            duration: facts.duration,
            quality: verdict.resolution.into(),
            audio: facts.audio,
            subtitles: facts.subtitles,
            status: if !policy.enabled {
                "Quality checks disabled"
            } else if verdict.target_met {
                "Target met"
            } else if verdict.minimum_met {
                "Minimum met"
            } else {
                "Requirements unmet"
            }
            .into(),
            reason: if source {
                review.reason.clone()
            } else {
                String::new()
            },
            comparison: String::new(),
            playable: info.duration_seconds.is_some_and(|seconds| seconds > 0.0),
            meets_minimum: policy.enabled && verdict.minimum_met,
        }
    }
}

pub(crate) struct FileFacts {
    pub duration: String,
    pub quality: String,
    pub audio: String,
    pub subtitles: String,
}

impl FileFacts {
    pub(crate) fn dialogue(info: &MediaInfo) -> std::collections::BTreeSet<&str> {
        info.audio
            .iter()
            .filter(|a| !a.commentary && !a.audio_description && a.channels != Some(0))
            .map(|a| language_name(a.language.as_deref().unwrap_or("Unknown language")))
            .collect()
    }

    pub(crate) fn selectable(info: &MediaInfo) -> std::collections::BTreeSet<&str> {
        info.subtitles
            .iter()
            .filter(|s| s.valid && !s.forced && !s.signs_only)
            .map(|s| language_name(s.language.as_deref().unwrap_or("Unknown language")))
            .collect()
    }

    pub(crate) fn from_info(info: &MediaInfo) -> Self {
        let names = |names: std::collections::BTreeSet<&str>, empty: &str| {
            if names.is_empty() {
                empty.to_string()
            } else {
                names.into_iter().collect::<Vec<_>>().join(", ")
            }
        };
        Self {
            duration: info
                .duration_seconds
                .map(|seconds| {
                    let seconds = seconds.round() as u64;
                    format!("{}:{:02}", seconds / 60, seconds % 60)
                })
                .unwrap_or_else(|| "Unknown".into()),
            quality: info
                .video
                .iter()
                .find(|stream| stream.default)
                .or_else(|| info.video.first())
                .and_then(|stream| Some((stream.width?, stream.height?)))
                .map(|(w, h)| format!("{w} × {h}"))
                .unwrap_or_else(|| "Unknown".into()),
            audio: names(Self::dialogue(info), "No dialogue tracks found"),
            subtitles: names(Self::selectable(info), "No full selectable tracks found"),
        }
    }
}

fn language_name(code: &str) -> &str {
    match code {
        "en" => "English",
        "ja" => "Japanese",
        "zh" => "Chinese",
        "ko" => "Korean",
        "de" => "German",
        "fr" => "French",
        "es" => "Spanish",
        "it" => "Italian",
        "pt" => "Portuguese",
        _ => code,
    }
}

fn unavailable(status: StatusCode, reason: &str) -> Response {
    (status, reason.to_string()).into_response()
}

#[derive(serde::Deserialize)]
pub struct Navigation {
    return_to: Option<String>,
    job: Option<String>,
}

fn review_return(value: Option<String>) -> Option<String> {
    let value = value?;
    if matches!(
        value.as_str(),
        "/review" | "/downloads?tab=seeding" | "/downloads?tab=storage"
    ) {
        return Some(value);
    }
    if !value.starts_with("/franchises/") {
        return None;
    }
    crate::handlers::library::groups::preview::safe_return_to(&value)
}

#[cfg(test)]
#[test]
fn review_queue_return_is_exact_and_internal() {
    let allowed = "/review";
    assert_eq!(
        review_return(Some(allowed.into())).as_deref(),
        Some(allowed)
    );
    let franchise = "/franchises/0123456789abcdef0123456789abcdef?tab=activity";
    assert_eq!(
        review_return(Some(franchise.into())).as_deref(),
        Some(franchise)
    );
    for denied in [
        "/review?next=https://example.com",
        "/downloads?tab=seeding&next=https://example.com",
        "/downloads?tab=storage&next=https://example.com",
        "//example.com/review",
        "/system",
    ] {
        assert!(review_return(Some(denied.into())).is_none());
    }
    for tab in ["/downloads?tab=seeding", "/downloads?tab=storage"] {
        assert_eq!(review_return(Some(tab.into())).as_deref(), Some(tab));
    }
}

pub async fn page(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<i64>,
    Query(navigation): Query<Navigation>,
) -> Response {
    show(
        &state,
        id,
        String::new(),
        review_return(navigation.return_to),
        super::review::progress_id(navigation.job),
    )
    .await
}

async fn show(
    state: &AppState,
    id: i64,
    message: String,
    return_to: Option<String>,
    job: Option<String>,
) -> Response {
    let Ok(Some(review)) = reviews::get_open(&state.db, id).await else {
        return unavailable(
            StatusCode::NOT_FOUND,
            "This edition review is closed or unavailable.",
        );
    };
    let Ok(Some(series)) = series::get_by_id(&state.db, review.series_id).await else {
        return unavailable(
            StatusCode::NOT_FOUND,
            "This release is no longer in the library.",
        );
    };
    let Ok(Some(cfg)) = config::get_config(&state.db).await else {
        return unavailable(
            StatusCode::SERVICE_UNAVAILABLE,
            "Ryokan settings are unavailable.",
        );
    };
    let Ok(cfg) =
        crate::services::language_preferences::effective_config(&state.db, &cfg, series.id).await
    else {
        return unavailable(
            StatusCode::SERVICE_UNAVAILABLE,
            "Media requirements are unavailable.",
        );
    };
    let policy = Policy::from_config(&cfg);
    let mut current = Candidate::unavailable(&review);
    let mut current_changed = false;
    let mut candidates = Vec::new();
    if let Ok((path, identity)) = checked_current(&review, &cfg, &series).await
        && let Ok(info) = media_info::inspect(&state.db, &path).await
        && info.identity.cache_key() == identity
    {
        current = Candidate::from_info(&review, &path, &info, &policy, false);
        current_changed = review.current_identity != identity;
        let rows = reviews::for_episode(&state.db, series.id, review.episode)
            .await
            .unwrap_or_default();
        for receipt in rows
            .into_iter()
            .filter(|other| other.current_path == review.current_path)
        {
            // The first receipt already established this path and identity.
            // Older baselines still need to prove the current file's episode.
            if receipt.current_identity != identity
                && receipt.current_identity != review.current_identity
                && !checked_current(&receipt, &cfg, &series).await.is_ok_and(
                    |(other_path, other_identity)| other_path == path && other_identity == identity,
                )
            {
                continue;
            }
            let Ok(source) = checked_source(&receipt, &cfg, &identity).await else {
                continue;
            };
            let Ok(info) = media_info::inspect(&state.db, &source).await else {
                continue;
            };
            if info.identity.cache_key() != receipt.source_identity {
                continue;
            }
            let mut candidate = Candidate::from_info(&receipt, &source, &info, &policy, true);
            candidate.comparison = comparison_token(&receipt, &identity);
            candidates.push(candidate);
            if candidates.len() == 5 {
                break;
            }
        }
    }
    if let Some(candidate) = candidates.first() {
        current.id = candidate.id;
        current.comparison = candidate.comparison.clone();
    } else {
        current.playable = false;
    }
    let view = Page {
        page: "system",
        title_language: cfg.title_language,
        title: series.title,
        series_id: series.id,
        episode: review.episode,
        current,
        candidates,
        current_changed,
        message,
        return_to: return_to.unwrap_or_default(),
        job,
        decision_pending: state
            .edition_decisions
            .is_pending(review.series_id, review.episode),
    };
    match view.render() {
        Ok(html) => Html(html).into_response(),
        Err(error) => {
            tracing::error!(%error, "Could not render edition review");
            unavailable(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not show the review.",
            )
        }
    }
}

#[derive(serde::Deserialize)]
pub struct Decision {
    decision: String,
    confirmed: Option<String>,
    comparison: Option<String>,
    dismiss_others: Option<String>,
    return_to: Option<String>,
    advance: Option<String>,
}

pub async fn decide(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    UrlPath(id): UrlPath<i64>,
    Form(form): Form<Decision>,
) -> Response {
    let (use_candidate, dismiss_others) = match form.decision.as_str() {
        "use" => (true, form.dismiss_others.is_some()),
        "keep" => (false, true),
        "dismiss" => (false, false),
        _ => return unavailable(StatusCode::BAD_REQUEST, "Select a file decision."),
    };
    let return_to = review_return(form.return_to);
    if use_candidate && form.confirmed.as_deref() != Some("yes") {
        return show(
            &state,
            id,
            "Confirm the replacement before using this file.".into(),
            return_to,
            None,
        )
        .await;
    }
    let review = match reviews::get_open(&state.db, id).await {
        Ok(Some(review)) => review,
        Ok(None) => {
            return unavailable(
                StatusCode::NOT_FOUND,
                "This edition review is closed or unavailable.",
            );
        }
        Err(error) => {
            tracing::error!(%error, id, "Could not read the edition review");
            return unavailable(
                StatusCode::SERVICE_UNAVAILABLE,
                "Could not load the edition review.",
            );
        }
    };
    let Some(reservation) = state
        .edition_decisions
        .reserve(review.series_id, review.episode)
    else {
        return show(
            &state,
            id,
            "A decision for this episode is already in progress.".into(),
            return_to,
            None,
        )
        .await;
    };

    if return_to.as_deref() == Some("/review") && form.advance.as_deref() == Some("yes") {
        let slot = (review.series_id, review.episode);
        let job = format!("review_{:032x}", rand::random::<u128>());
        let handle = state.progress.register(job.clone()).await;
        let owned_state = state.clone();
        crate::services::shutdown::spawn(async move {
            let target = series::get_by_id(&owned_state.db, review.series_id)
                .await
                .ok()
                .flatten()
                .map_or_else(
                    || format!("Episode {}", review.episode),
                    |series| format!("{} · Episode {}", series.title, review.episode),
                );
            handle
                .emit(
                    "queued",
                    "info",
                    "Review decision queued",
                    Some(target.clone()),
                    false,
                )
                .await;
            let result = tokio::spawn(async move {
                crate::services::post_processing::resolve_queued_edition(
                    &owned_state,
                    id,
                    use_candidate,
                    dismiss_others,
                    form.comparison.as_deref(),
                )
                .await
            })
            .await;
            drop(reservation);
            match result {
                Ok(Ok(())) => {
                    let title = match (use_candidate, dismiss_others) {
                        (true, _) => "Replacement installed",
                        (false, true) => "Current file kept",
                        (false, false) => "Candidate dismissed",
                    };
                    let message = if dismiss_others {
                        target
                    } else {
                        format!("{target}. Any other candidates stay in review.")
                    };
                    handle
                        .emit("done", "success", title, Some(message), true)
                        .await;
                }
                Ok(Err(error)) => {
                    tracing::warn!(%error, id, "Queued edition review could not be applied");
                    handle
                        .emit(
                            "error",
                            "error",
                            "Review needs attention",
                            Some(format!("{target}. {error}")),
                            true,
                        )
                        .await;
                }
                Err(error) => {
                    tracing::error!(%error, id, "Queued edition review task failed");
                    handle
                        .emit(
                            "error",
                            "error",
                            "Review decision could not finish",
                            Some(format!("{target}. Check the review queue and Activity.")),
                            true,
                        )
                        .await;
                }
            }
        });
        let next = super::review::next_edition_url(&state, slot, &job).await;
        return crate::handlers::responses::htmx_aware_redirect(is_htmx, &next);
    }

    let owned_state = state.clone();
    match crate::services::shutdown::spawn(async move {
        let _reservation = reservation;
        crate::services::post_processing::resolve_edition(
            &owned_state,
            id,
            use_candidate,
            dismiss_others,
            form.comparison.as_deref(),
        )
        .await
    })
    .await
    {
        Ok(Ok(())) => crate::handlers::responses::htmx_aware_redirect(
            is_htmx,
            return_to.as_deref().unwrap_or("/system?tab=review"),
        ),
        Ok(Err(error)) => show(&state, id, error, return_to, None).await,
        Err(error) => {
            tracing::error!(%error, "Edition review task failed");
            unavailable(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The decision could not finish. Check Activity.",
            )
        }
    }
}

#[derive(serde::Deserialize)]
pub struct PreviewComparison {
    comparison: Option<String>,
}

pub async fn preview(
    State(state): State<AppState>,
    UrlPath((id, part, sample)): UrlPath<(i64, String, String)>,
    Query(input): Query<PreviewComparison>,
    headers: HeaderMap,
) -> Response {
    if let Some(refused) = crate::handlers::auth::refuse_cross_site_get(&headers) {
        return refused;
    }
    let source = match part.as_str() {
        "candidate" => true,
        "current" => false,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let Ok(_slot) = CLIP_SLOTS.try_acquire() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let Ok(Some(mut review)) = reviews::get_open(&state.db, id).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let (Ok(Some(cfg)), Ok(Some(series))) = tokio::join!(
        config::get_config(&state.db),
        series::get_by_id(&state.db, review.series_id),
    ) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok((current_path, source_path, identity)) = checked_paths(&review, &cfg, &series).await
    else {
        return StatusCode::CONFLICT.into_response();
    };
    if !matches_comparison(&review, &identity, input.comparison.as_deref()) {
        return StatusCode::CONFLICT.into_response();
    }
    review.current_identity = identity;
    let (Ok(current_info), Ok(source_info)) = tokio::join!(
        media_info::inspect(&state.db, &current_path),
        media_info::inspect(&state.db, &source_path),
    ) else {
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    };
    if current_info.identity.cache_key() != review.current_identity
        || source_info.identity.cache_key() != review.source_identity
    {
        return StatusCode::CONFLICT.into_response();
    }
    let current_duration = current_info.duration_seconds.unwrap_or_default();
    let source_duration = source_info.duration_seconds.unwrap_or_default();
    let offset = match sample.as_str() {
        "start" => (current_duration.min(source_duration) - 12.0).clamp(0.0, 60.0),
        "end" => {
            let duration = if source {
                source_duration
            } else {
                current_duration
            };
            (duration - 30.0).max(0.0)
        }
        _ => return StatusCode::NOT_FOUND.into_response(),
    }
    .floor()
    .to_string();
    let (path, info) = if source {
        (source_path, source_info)
    } else {
        (current_path, current_info)
    };
    let Some(stream) = info
        .video
        .iter()
        .find(|v| v.default)
        .or_else(|| info.video.first())
    else {
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    };
    let Ok(dir) = tempfile::tempdir() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let out = dir.path().join("preview.mp4");
    let mut command = tokio::process::Command::new("ffmpeg");
    command
        .args([
            "-nostdin",
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            "matroska,webm,mov,mp4,m4a,3gp,3g2,mj2,mpegts,avi,mpeg,flv,asf",
            "-max_alloc",
            "134217728",
            "-threads",
            "1",
            "-ss",
            &offset,
            "-i",
        ])
        .arg(&path)
        .args([
            "-map",
            &format!("0:{}", stream.index),
            "-map",
            "0:a:0?",
            "-sn",
            "-dn",
            "-t",
            "12",
            "-filter_threads",
            "1",
            "-vf",
            "scale=640:360:force_original_aspect_ratio=decrease:force_divisible_by=2",
            "-c:v",
            "libx264",
            "-threads",
            "1",
            "-preset",
            "veryfast",
            "-pix_fmt",
            "yuv420p",
            "-b:v",
            "700k",
            "-maxrate",
            "900k",
            "-bufsize",
            "1800k",
            "-c:a",
            "aac",
            "-ac",
            "2",
            "-b:a",
            "96k",
            "-movflags",
            "+faststart",
            "-fs",
            "4194304",
        ])
        .arg(&out)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let Ok(Ok(status)) = tokio::time::timeout(Duration::from_secs(25), command.status()).await
    else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let Ok(size) = tokio::fs::metadata(&out).await.map(|meta| meta.len()) else {
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    };
    if !status.success()
        || size == 0
        || size > MAX_CLIP_BYTES
        || review.check_files().await.is_err()
    {
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    }
    let Ok(bytes) = tokio::fs::read(out).await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    (
        [
            (header::CONTENT_TYPE, "video/mp4"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from(bytes),
    )
        .into_response()
}
