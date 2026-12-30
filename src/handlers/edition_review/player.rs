//! Read-only playback of a verified pair. The browser requests short MP4
//! segments on a shared timeline and overlapping windows of embedded text.
use std::{os::unix::fs::PermissionsExt, path::Path, process::Stdio, time::Duration};

use axum::{
    body::Body,
    extract::{Path as UrlPath, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use sha2::{Digest, Sha256};
use tokio::process::Command;

use super::{MediaInfo, language_name, media_info, reviews};
use crate::{
    AppState,
    models::{config, series},
    services::edition_review::{checked_paths, matches_comparison},
};

const MAX_CLIP_BYTES: u64 = 4 << 20;
pub(super) const SEGMENT_SECONDS: u32 = 8;
pub(super) const CAPTION_SECONDS: u32 = SEGMENT_SECONDS * 4;
const VIDEO_FORMATS: &str = "matroska,webm,mov,mp4,m4a,3gp,3g2,mj2,mpegts,avi,mpeg,flv,asf";
static CLIP_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

#[derive(Default)]
pub(super) struct Tracks {
    pub audio: Vec<Track>,
    pub subtitles: Vec<Track>,
}

pub(super) struct Track {
    pub id: String,
    pub label: String,
    pub image: bool,
}

pub(super) fn duration(info: &MediaInfo) -> f64 {
    info.duration_seconds
        .filter(|s| s.is_finite() && *s > 0.0 && !info.video.is_empty())
        .unwrap_or_default()
}

fn label(lang: Option<&str>, title: Option<&str>, suffix: &str) -> String {
    let name = language_name(lang.unwrap_or("Unknown language"));
    let mut parts = vec![name];
    if let Some(title) = title
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case(name))
    {
        parts.push(title);
    }
    if !suffix.is_empty() && !parts.iter().any(|s| s.eq_ignore_ascii_case(suffix)) {
        parts.push(suffix);
    }
    parts.join(" · ")
}

fn image_subtitle(codec: &str) -> bool {
    matches!(
        codec,
        "hdmv_pgs_subtitle" | "dvd_subtitle" | "dvb_subtitle" | "xsub"
    )
}

// Directory order can change. Identify sidecars by both name and file
// version, never by ordinal or a client-supplied path.
async fn sidecar_id(video: &Path, path: &Path) -> Option<String> {
    if path.parent() != video.parent() {
        return None;
    }
    let (_, identity) = reviews::Review::file_identity(path).await.ok()?;
    let mut digest = Sha256::new();
    digest.update(path.as_os_str().as_encoded_bytes());
    digest.update([0]);
    digest.update(identity);
    Some(format!("s{}", hex::encode(digest.finalize())))
}

impl Tracks {
    pub async fn for_file(info: &MediaInfo, video: &Path) -> Self {
        let mut tracks = Tracks::default();
        for a in info.audio.iter().filter(|a| a.channels != Some(0)) {
            let suffix = if a.commentary {
                "Commentary"
            } else if a.audio_description {
                "Audio description"
            } else {
                ""
            };
            tracks.audio.push(Track {
                id: a.index.to_string(),
                label: label(a.language.as_deref(), a.title.as_deref(), suffix),
                image: false,
            });
        }
        for sub in info.subtitles.iter().filter(|s| s.valid) {
            let id = if let Some(index) = sub.index {
                index.to_string()
            } else if let Some(path) = sub.path.as_deref()
                && let Some(id) = sidecar_id(video, Path::new(path)).await
            {
                id
            } else {
                continue;
            };
            let suffix = if sub.forced {
                "Forced"
            } else if sub.signs_only {
                "Signs"
            } else if sub.hearing_impaired {
                "SDH"
            } else if sub.external {
                "External"
            } else {
                ""
            };
            tracks.subtitles.push(Track {
                id,
                label: label(
                    sub.language.as_deref(),
                    sub.title.as_deref().filter(|_| !sub.external),
                    suffix,
                ),
                image: image_subtitle(&sub.codec),
            });
        }
        for items in [&mut tracks.audio, &mut tracks.subtitles] {
            let mut labels = std::collections::HashMap::new();
            for track in items {
                let count = labels.entry(track.label.clone()).or_insert(0);
                *count += 1;
                if *count > 1 {
                    track.label.push_str(&format!(" ({count})"));
                }
            }
        }
        tracks
    }
}

#[derive(serde::Deserialize)]
pub struct PreviewComparison {
    comparison: Option<String>,
    at: Option<f64>,
    seconds: Option<u32>,
    audio: Option<u32>,
    subtitle: Option<String>,
}

fn ffmpeg(formats: &str) -> Command {
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-nostdin",
        "-v",
        "error",
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        formats,
        "-max_alloc",
        "134217728",
        "-threads",
        "1",
    ]);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    cmd
}

fn segment(
    path: &Path,
    info: &MediaInfo,
    at: f64,
    seconds: u32,
    audio: Option<u32>,
    image: Option<u32>,
) -> Result<Command, StatusCode> {
    if !at.is_finite() || at < 0.0 || at >= duration(info) {
        return Err(StatusCode::RANGE_NOT_SATISFIABLE);
    }
    let video = info
        .video
        .iter()
        .find(|v| v.default)
        .or_else(|| info.video.first())
        .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    let mut cmd = ffmpeg(VIDEO_FORMATS);
    cmd.arg("-ss").arg(format!("{at:.3}")).arg("-i").arg(path);
    let scale = "scale=640:360:force_original_aspect_ratio=decrease:force_divisible_by=2";
    if let Some(index) = image {
        if !info
            .subtitles
            .iter()
            .any(|s| s.valid && s.index == Some(index) && image_subtitle(&s.codec))
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        cmd.args([
            "-filter_complex_threads",
            "1",
            "-filter_complex",
            &format!(
                "[0:{}][0:{index}]overlay=eof_action=pass,{scale}[out]",
                video.index
            ),
            "-map",
            "[out]",
        ]);
    } else {
        cmd.args([
            "-map",
            &format!("0:{}", video.index),
            "-filter_threads",
            "1",
            "-vf",
            scale,
        ]);
    }
    if let Some(index) = audio {
        if !info
            .audio
            .iter()
            .any(|a| a.index == index && a.channels != Some(0))
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        cmd.args(["-map", &format!("0:{index}")]);
    } else {
        cmd.args(["-map", "0:a:0?"]);
    }
    cmd.args([
        "-sn",
        "-dn",
        "-t",
        &seconds.to_string(),
        "-map_metadata",
        "-1",
        "-map_chapters",
        "-1",
        "-c:v",
        "libx264",
        "-threads",
        "1",
        "-preset",
        "superfast",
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
    ]);
    Ok(cmd)
}

// Output -t can read all the way to the next subtitle packet on a sparse
// track. A single input with an outpoint stops on video packets too. Only
// the fixed filename below is parsed as ffconcat syntax. The inner demuxer
// is restricted to regular media, even if the file itself is a playlist.
async fn caption_window(
    dir: &Path,
    path: &Path,
    origin: f64,
    at: f64,
) -> Result<Command, StatusCode> {
    let from = (at - 12.0).max(0.0);
    let start = origin + from;
    // A video's DTS can cross the outpoint just before the final
    // interleaved subtitle. Read a tail but only advertise the inner window.
    let end = origin + at + f64::from(CAPTION_SECONDS) + 2.0;
    let manifest = dir.join("window.ffconcat");
    tokio::fs::symlink(path, dir.join("media"))
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    tokio::fs::write(&manifest, format!(
        "ffconcat version 1.0\nfile media\noption format_whitelist {VIDEO_FORMATS}\noption protocol_whitelist file\ninpoint {start:.6}\noutpoint {end:.6}\n"
    )).await.map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    // The concat demuxer subtracts its inpoint. Restore episode time, not
    // the first keyframe's timestamp, including when playback is aligned.
    let mut cmd = ffmpeg("concat");
    cmd.args([
        "-copyts",
        "-itsoffset",
        &format!("{from:.6}"),
        "-f",
        "concat",
        // Required for the two fixed inner whitelist options.
        "-safe",
        "0",
        "-i",
    ])
    .arg(manifest);
    Ok(cmd)
}

async fn captions<'a>(
    dir: &Path,
    path: &Path,
    info: &'a MediaInfo,
    id: &str,
    at: Option<f64>,
) -> Result<(Command, Option<&'a Path>), StatusCode> {
    if at.is_some_and(|t| !t.is_finite() || t < 0.0 || t >= duration(info)) {
        return Err(StatusCode::RANGE_NOT_SATISFIABLE);
    }
    for sub in info
        .subtitles
        .iter()
        .filter(|s| s.valid && !image_subtitle(&s.codec))
    {
        let (mut command, sidecar, map) = if let Some(index) = sub.index {
            if index.to_string() != id {
                continue;
            }
            let cmd = if let Some(at) = at {
                caption_window(dir, path, info.start_seconds, at).await?
            } else {
                // Older clients expect the full text track.
                let mut cmd = ffmpeg(VIDEO_FORMATS);
                cmd.arg("-i").arg(path);
                cmd
            };
            (cmd, None, format!("0:{index}"))
        } else if let Some(file) = sub.path.as_deref().map(Path::new)
            && sidecar_id(path, file).await.as_deref() == Some(id)
        {
            let mut cmd = ffmpeg("srt,ass,webvtt");
            cmd.arg("-i").arg(file);
            (cmd, Some(file), "0:s:0".to_string())
        } else {
            continue;
        };
        command.args(["-map", &map, "-c:s", "webvtt", "-f", "webvtt"]);
        return Ok((command, sidecar));
    }
    Err(if id.starts_with('s') {
        StatusCode::CONFLICT
    } else {
        StatusCode::BAD_REQUEST
    })
}

pub async fn preview(
    State(state): State<AppState>,
    UrlPath((id, part, sample)): UrlPath<(i64, String, String)>,
    Query(input): Query<PreviewComparison>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    if let Some(refused) = crate::handlers::auth::refuse_cross_site_get(&headers) {
        return Ok(refused);
    }
    let source = match part.as_str() {
        "candidate" => true,
        "current" => false,
        _ => return Err(StatusCode::NOT_FOUND),
    };
    if !matches!(sample.as_str(), "start" | "end" | "captions") {
        return Err(StatusCode::NOT_FOUND);
    }
    if (input.at.is_some()
        || input.audio.is_some()
        || input.subtitle.is_some()
        || sample == "captions")
        && input.comparison.is_none()
    {
        return Err(StatusCode::CONFLICT);
    }
    let Ok(Ok(_slot)) = tokio::time::timeout(Duration::from_secs(3), CLIP_SLOTS.acquire()).await
    else {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    };
    let Ok(Some(mut review)) = reviews::get_open(&state.db, id).await else {
        return Err(StatusCode::NOT_FOUND);
    };
    let (Ok(Some(cfg)), Ok(Some(series))) = tokio::join!(
        config::get_config(&state.db),
        series::get_by_id(&state.db, review.series_id),
    ) else {
        return Err(StatusCode::NOT_FOUND);
    };
    let Ok((current_path, source_path, identity)) = checked_paths(&review, &cfg, &series).await
    else {
        return Err(StatusCode::CONFLICT);
    };
    if !matches_comparison(&review, &identity, input.comparison.as_deref()) {
        return Err(StatusCode::CONFLICT);
    }
    review.current_identity = identity;
    // Validate both files on every request. Only an external caption
    // request needs to walk a directory and inspect adjacent subtitles.
    let external = sample == "captions"
        && input
            .subtitle
            .as_deref()
            .is_some_and(|id| id.starts_with('s'));
    let inspect = async |path: &Path, selected: bool| {
        if selected && external {
            media_info::inspect(&state.db, path).await
        } else {
            media_info::inspect_with_sidecars(&state.db, path, &[], None, usize::MAX).await
        }
    };
    let (Ok(current_info), Ok(source_info)) = tokio::join!(
        inspect(&current_path, !source),
        inspect(&source_path, source),
    ) else {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    };
    if current_info.identity.cache_key() != review.current_identity
        || source_info.identity.cache_key() != review.source_identity
    {
        return Err(StatusCode::CONFLICT);
    }
    let (path, info) = if source {
        (&source_path, &source_info)
    } else {
        (&current_path, &current_info)
    };
    let dir = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let (mut command, sidecar, mime, filename) = if sample == "captions" {
        let id = input.subtitle.as_deref().ok_or(StatusCode::BAD_REQUEST)?;
        let (command, sidecar) = captions(dir.path(), path, info, id, input.at).await?;
        (command, sidecar, "text/vtt", "subtitles.vtt")
    } else {
        // Keep old start/end bookmarks. The new timeline supplies an absolute offset.
        let at = input.at.unwrap_or_else(|| {
            if sample == "end" {
                (duration(info) - 30.0).max(0.0).floor()
            } else {
                (duration(&current_info).min(duration(&source_info)) - 12.0)
                    .clamp(0.0, 60.0)
                    .floor()
            }
        });
        let image = input
            .subtitle
            .as_deref()
            .map(str::parse::<u32>)
            .transpose()
            .map_err(|_| StatusCode::BAD_REQUEST)?;
        // Pages already open during an update still advance by 12 seconds.
        let seconds = match input.seconds {
            None | Some(12) => 12,
            Some(SEGMENT_SECONDS) => SEGMENT_SECONDS,
            _ => return Err(StatusCode::BAD_REQUEST),
        };
        (
            segment(path, info, at, seconds, input.audio, image)?,
            None,
            "video/mp4",
            "preview.mp4",
        )
    };
    let out = dir.path().join(filename);
    command.arg("-fs").arg(MAX_CLIP_BYTES.to_string()).arg(&out);
    let status = tokio::time::timeout(Duration::from_secs(25), command.status())
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let size = tokio::fs::metadata(&out)
        .await
        .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?
        .len();
    if !status.success() || size == 0 || size >= MAX_CLIP_BYTES {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let Ok(Some(open)) = reviews::get_open(&state.db, id).await else {
        return Err(StatusCode::CONFLICT);
    };
    if open.grab_id != review.grab_id
        || open.grabbed_at != review.grabbed_at
        || open.source_identity != review.source_identity
        || open.source_path != review.source_path
        || open.current_path != review.current_path
        || review.check_files().await.is_err()
    {
        return Err(StatusCode::CONFLICT);
    }
    if let Some(file) = sidecar
        && sidecar_id(path, file).await != input.subtitle
    {
        return Err(StatusCode::CONFLICT);
    }
    let bytes = tokio::fs::read(out)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok((
        [
            (header::CONTENT_TYPE, mime),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from(bytes),
    )
        .into_response())
}

#[cfg(test)]
mod tests;
