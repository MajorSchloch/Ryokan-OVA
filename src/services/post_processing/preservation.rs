//! Evidence for retiring an original after a verified transcode. The caller
//! supplies the import/processing lineage and rechecks ownership at unlink.
use serde_json::Value;
use std::{collections::BTreeSet, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, BufReader},
    process::Command,
};

use crate::services::{
    media_info::normalize_language, media_requirements::Policy, source_ffprobe::FileIdentity,
};

mod coverage;
pub(super) mod cut;
mod packets;
mod target;
use packets::{PacketProof, read_hashes};

#[cfg(test)]
pub(super) mod fixture;
#[cfg(test)]
mod tests;

pub(crate) async fn verify(
    source: &Path,
    library: &Path,
    policy: &Policy,
    selected: Option<&BTreeSet<u64>>,
) -> Result<Vec<String>, String> {
    tokio::time::timeout(
        Duration::from_secs(900),
        verify_pair(source, library, policy, selected, Comparison::Transcode),
    )
    .await
    .map_err(|_| "Media preservation check timed out")?
}

/// A replacement from an independent release has no transcoding lineage.
pub(super) async fn verify_independent(
    source: &Path,
    library: &Path,
    policy: &Policy,
) -> Result<(), String> {
    tokio::time::timeout(
        Duration::from_secs(900),
        verify_pair(source, library, policy, None, Comparison::Independent),
    )
    .await
    .map_err(|_| "Media preservation check timed out")??;
    Ok(())
}

pub(super) async fn stamp(path: &Path) -> Result<FileIdentity, String> {
    let meta = tokio::fs::symlink_metadata(path)
        .await
        .map_err(|e| e.to_string())?;
    if !path.is_absolute() || !meta.is_file() || meta.len() == 0 {
        return Err("A nonempty local media file is required".into());
    }
    FileIdentity::from_metadata(&meta).map_err(|e| e.to_string())
}

enum Comparison<'a> {
    Transcode,
    Independent,
    Historical(&'a mut Vec<String>),
    Target(&'a mut Vec<&'static str>),
}

/// Supplemental media evidence only. Caller must have a verified Tdarr map
/// and must recheck the import, native ownership, file stamps and settings.
#[derive(Debug, serde::Serialize)]
pub(super) struct TargetEvidence {
    pub changes: Vec<&'static str>,
    pub omitted_tracks: Vec<String>,
}

pub(super) async fn verify_target(
    source: &Path,
    library: &Path,
    policy: &Policy,
    selected: &BTreeSet<u64>,
) -> Result<TargetEvidence, String> {
    let mut changes = Vec::new();
    let omitted_tracks = tokio::time::timeout(
        Duration::from_secs(900),
        verify_pair(
            source,
            library,
            policy,
            Some(selected),
            Comparison::Target(&mut changes),
        ),
    )
    .await
    .map_err(|_| "Target comparison timed out")??;
    Ok(TargetEvidence {
        changes,
        omitted_tracks,
    })
}

/// A historical inspection can report track preservation even if the video
/// headers disagree. Record every disagreement as a hold. Never use these
/// diagnostic results in the automatic retirement path.
pub(super) async fn inspect_historical(
    source: &Path,
    library: &Path,
    policy: &Policy,
    selected: Option<&BTreeSet<u64>>,
    holds: &mut Vec<String>,
) -> Result<Vec<String>, String> {
    tokio::time::timeout(
        Duration::from_secs(900),
        verify_pair(
            source,
            library,
            policy,
            selected,
            Comparison::Historical(holds),
        ),
    )
    .await
    .map_err(|_| "Historical media checks timed out")?
}

async fn verify_pair(
    source: &Path,
    library: &Path,
    policy: &Policy,
    selected: Option<&BTreeSet<u64>>,
    comparison: Comparison<'_>,
) -> Result<Vec<String>, String> {
    let before = (stamp(source).await?, stamp(library).await?);
    let mut old = inspect(source).await?;
    let new = inspect(library).await?;
    let require_same_video = matches!(comparison, Comparison::Independent);
    let film = target::film_rates(&old, &new);
    let mut target_changes = None;
    let mut promoted = None;
    match comparison {
        Comparison::Historical(holds) => old.compare_historical(&new, holds)?,
        Comparison::Target(changes) => {
            (*changes, promoted) = target::prepare(
                &mut old,
                &new,
                policy,
                selected.ok_or("Missing Tdarr selection")?,
            )?;
            target_changes = Some(changes);
            old.compare_shape(&new)?;
        }
        _ => old.compare_shape(&new)?,
    }
    if require_same_video {
        old.compare_video_codec(&new)?;
    }
    if selected.is_some_and(|indices| {
        !indices.contains(&old.video_index) || !indices.is_subset(&old.stream_indices)
    }) {
        return Err("The Tdarr stream map does not match the original stream inventory".into());
    }
    // Reject known mismatches before scanning either complete file.
    match_tracks(&old.tracks, &new.tracks, None, policy, selected)?;
    if target_changes.as_ref().is_some_and(|c| !c.is_empty()) {
        target::embedded_target(library, &before.1, policy, promoted).await?;
    }
    for seconds in [
        0.0,
        new.duration * 0.5,
        new.duration - (new.duration * 0.3).min(2.0),
    ] {
        tokio::time::timeout(Duration::from_secs(30), decode_frame(library, seconds))
            .await
            .map_err(|_| "Library playback check timed out")??;
    }
    let mut source_hashes = packet_hashes(
        source,
        &old.tracks,
        require_same_video.then_some(old.video_index),
    )
    .await?;
    let mut library_hashes = packet_hashes(
        library,
        &new.tracks,
        require_same_video.then_some(new.video_index),
    )
    .await?;
    if require_same_video && source_hashes.pop() != library_hashes.pop() {
        return Err("The replacement has different video packets or timing".into());
    }
    let hashes = Some((source_hashes.as_slice(), library_hashes.as_slice()));
    let matched = match_tracks(&old.tracks, &new.tracks, hashes, policy, selected);
    // Retry only a mapped target comparison. Never feed an exception to
    // independent comparisons or the ordinary cleanup worker.
    let omitted = if let Some(changes) = target_changes {
        let omitted = match matched {
            Ok(omitted) => omitted,
            Err(_) => {
                let omitted =
                    match_tracks_inner(&old.tracks, &new.tracks, hashes, policy, selected, true)?;
                if changes.is_empty() {
                    target::embedded_target(library, &before.1, policy, promoted).await?;
                }
                changes.push("verified AAC sample clock");
                omitted
            }
        };
        if !changes.is_empty() {
            if omitted.len() + new.tracks.len() != old.tracks.len() {
                return Err("The replacement has unexpected audio or subtitle tracks".into());
            }
            if let Some(proof) =
                target::compare_frames(source, library, old.duration, new.duration, film).await?
            {
                changes.push(proof);
            }
        }
        omitted
    } else {
        matched?
    };
    if before != (stamp(source).await?, stamp(library).await?) {
        return Err("A media file changed during the preservation check".into());
    }
    Ok(omitted)
}

pub(super) fn tool(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.args([
        "-v",
        "error",
        "-max_alloc",
        "67108864",
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        "matroska,webm",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    cmd
}

// Input seeking starts decoding at the preceding keyframe. One grayscale
// thumbnail proves the decoder delivered a frame at each requested position.
async fn decode_frame(path: &Path, seconds: f64) -> Result<(), String> {
    thumbnail(path, seconds, "0:v:0").await.map(|_| ())
}

pub(super) async fn thumbnail(path: &Path, seconds: f64, stream: &str) -> Result<Vec<u8>, String> {
    let mut child = tool("ffmpeg")
        .args(["-nostdin", "-xerror", "-threads", "1", "-ss"])
        .arg(format!("{seconds:.6}"))
        .arg("-i")
        .arg(path)
        .args([
            "-map",
            stream,
            "-frames:v",
            "1",
            "-filter_threads",
            "1",
            "-vf",
            "scale=16:16",
            "-pix_fmt",
            "gray",
            "-threads",
            "1",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .spawn()
        .map_err(|_| "Cannot start FFmpeg for the playback check")?;
    let mut frame = Vec::with_capacity(257);
    let mut output = child
        .stdout
        .take()
        .ok_or("Missing video decoder output")?
        .take(257);
    let read = async {
        output
            .read_to_end(&mut frame)
            .await
            .map_err(|_| "Cannot read decoded frame".to_owned())
    };
    let (size, ()) = tokio::try_join!(read, no_errors(child.stderr.take()))?;
    if size != 256 || !child.wait().await.is_ok_and(|s| s.success()) {
        return Err(format!("Library video could not play at {seconds:.1}s"));
    }
    Ok(frame)
}

async fn inspect(path: &Path) -> Result<Inventory, String> {
    inventory(&inspect_streams(path).await?)
}

async fn inspect_streams(path: &Path) -> Result<Value, String> {
    let mut child = tool("ffprobe")
        .args([
            "-show_streams",
            "-show_format",
            "-show_chapters",
            "-show_data_hash",
            "sha256",
            "-of",
            "json",
            "-i",
        ])
        .arg(path)
        .spawn()
        .map_err(|_| "Cannot start ffprobe for media preservation")?;
    const LIMIT: u64 = 4 << 20;
    let mut output = child
        .stdout
        .take()
        .ok_or("Missing ffprobe output")?
        .take(LIMIT + 1);
    let read = async {
        let mut bytes = Vec::new();
        output
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| "Cannot read media metadata".to_owned())?;
        if bytes.len() as u64 > LIMIT {
            return Err("Media metadata exceeds the verification limit".into());
        }
        Ok(bytes)
    };
    let (bytes, ()) = tokio::try_join!(read, no_errors(child.stderr.take()))?;
    if !child.wait().await.is_ok_and(|s| s.success()) {
        return Err("Cannot verify complete Matroska metadata".into());
    }
    serde_json::from_slice(&bytes).map_err(|_| "Invalid media metadata".into())
}

// Both tools run at log level error. Even a successful exit can accompany
// a corrupt packet report. Do not retain arbitrary subprocess diagnostics.
pub(super) async fn no_errors(pipe: Option<tokio::process::ChildStderr>) -> Result<(), String> {
    let n = pipe
        .ok_or("Missing media tool diagnostics")?
        .read(&mut [0; 1])
        .await
        .map_err(|_| "Cannot inspect media tool diagnostics")?;
    if n != 0 {
        return Err("Media tool reported a read or decoding error".into());
    }
    Ok(())
}

fn text<'a>(v: &'a Value, key: &str) -> Result<&'a str, String> {
    v[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("Missing media field {key}"))
}

fn number(v: &Value, key: &str) -> Result<f64, String> {
    text(v, key)?
        .parse::<f64>()
        .ok()
        .filter(|n| n.is_finite())
        .ok_or_else(|| format!("Invalid media time {key}"))
}

fn sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn extra(s: &Value) -> Result<Option<&str>, String> {
    match (s.get("extradata_size"), s.get("extradata_hash")) {
        (None, None) => Ok(None),
        (Some(size), Some(hash)) if size.as_u64().is_some_and(|n| n > 0) => hash
            .as_str()
            .and_then(|v| v.strip_prefix("SHA256:"))
            .filter(|v| sha256(v))
            .map(Some)
            .ok_or("Invalid codec or attachment digest".into()),
        _ => Err("Codec data or attachment bytes could not be verified".into()),
    }
}

// Some ffprobe builds omit the AAC profile. For a missing profile only,
// prove the complete two-byte MPEG-4 AudioSpecificConfig using the digest
// we already collected. Never infer the profile from rate or channels.
fn aac_lc_rate(stream: &Value, private: Option<&str>) -> Option<u32> {
    let digest = private?;
    if stream["codec_type"] != "audio"
        || stream["codec_name"] != "aac"
        || stream["extradata_size"] != 2
    {
        return None;
    }
    let rate = stream["sample_rate"].as_str()?.parse().ok()?;
    if let Some(profile) = stream.get("profile") {
        return (profile == "LC").then_some(rate);
    }
    if stream["channels"] != 2 || stream.get("channel_layout").is_some_and(|v| v != "stereo") {
        return None;
    }
    stereo_clock(rate, digest)
}

fn stereo_clock(rate: u32, digest: &str) -> Option<u32> {
    use sha2::{Digest, Sha256};
    // Object type 2 (LC), frequency index 4 or 3, channel configuration 2,
    // 1024-sample frames, no core dependency and no extension flag.
    let config: [u8; 2] = match rate {
        44100 => [0x12, 0x10],
        48000 => [0x11, 0x90],
        _ => return None,
    };
    (digest == hex::encode(Sha256::digest(config))).then_some(rate)
}

#[derive(Debug)]
struct Track {
    index: u64,
    kind: String,
    codec: String,
    language: String,
    default: Option<bool>,
    label: String,
    properties: Value,
    aac_lc_rate: Option<u32>,
    sample_clock: Option<u32>,
}

struct Inventory {
    video: Value,
    video_index: u64,
    video_codec: Value,
    stream_indices: BTreeSet<u64>,
    depth: u8,
    duration: f64,
    chapters: Vec<(f64, f64, Value)>,
    attachments: Vec<Value>,
    tracks: Vec<Track>,
}

fn inventory(doc: &Value) -> Result<Inventory, String> {
    stream_inventory(doc, false)
}

fn stream_inventory(doc: &Value, allow_library_cover: bool) -> Result<Inventory, String> {
    if text(&doc["format"], "format_name")? != "matroska,webm" {
        return Err("Only Matroska media can be compared after transcoding".into());
    }
    let duration = number(&doc["format"], "duration")?;
    if duration <= 0.0 {
        return Err("Missing runtime".into());
    }
    let mut chapters = Vec::new();
    for c in doc["chapters"]
        .as_array()
        .ok_or("Missing chapter inventory")?
    {
        chapters.push((
            number(c, "start_time")?,
            number(c, "end_time")?,
            c["tags"].clone(),
        ));
    }
    let streams = doc["streams"]
        .as_array()
        .ok_or("Missing stream inventory")?;
    if streams.len() > 128 {
        return Err("Too many streams to verify".into());
    }
    let mut video = None;
    let mut ids = BTreeSet::new();
    let mut attachments = Vec::new();
    let mut tracks = Vec::new();
    for s in streams {
        let index = s["index"].as_u64().ok_or("Missing stream index")?;
        if !ids.insert(index) {
            return Err("Duplicate stream index".into());
        }
        let kind = text(s, "codec_type")?;
        match kind {
            "video" if video.is_none() && s["disposition"]["attached_pic"] == 0 => {
                let codec = text(s, "codec_name")?;
                let codec_data =
                    serde_json::json!([codec, s["extradata_size"], s["extradata_hash"]]);
                video = Some((index, video_shape(s)?, codec_data));
            }
            // Only the retained library copy in the independent-cut check
            // may have extra cover art. Require the real video first so
            // v:0 and V:0 address the same stream on both decoders.
            "video"
                if allow_library_cover
                    && video.is_some()
                    && s["disposition"]["attached_pic"] == 1
                    && matches!(s["codec_name"].as_str(), Some("mjpeg" | "png")) => {}
            "audio" | "subtitle" => {
                let codec = text(s, "codec_name")?;
                let disposition = s["disposition"]
                    .as_object()
                    .ok_or("Missing track dispositions")?;
                let mut roles = disposition.clone();
                let default = roles
                    .remove("default")
                    .map(|v| match v.as_u64() {
                        Some(0) => Ok(false),
                        Some(1) => Ok(true),
                        _ => Err("Invalid default-track flag"),
                    })
                    .transpose()?;
                let lang = s["tags"]["language"].as_str().unwrap_or("und");
                let title = s["tags"]["title"].as_str().unwrap_or("");
                if kind == "audio" && s["channels"].as_u64().unwrap_or(0) == 0 {
                    return Err("Missing audio channel count".into());
                }
                let codec_private = extra(s)?;
                let properties = serde_json::json!([
                    title
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .to_lowercase(),
                    roles,
                    codec_private,
                    s["channels"],
                    s["channel_layout"],
                    s["sample_rate"],
                    s["bits_per_raw_sample"]
                ]);
                let aac_lc_rate = aac_lc_rate(s, codec_private);
                let sample_clock = aac_lc_rate
                    .filter(|_| {
                        s["channels"] == 2 && s.get("channel_layout").is_none_or(|v| v == "stereo")
                    })
                    .and_then(|rate| stereo_clock(rate, codec_private?));
                tracks.push(Track {
                    index,
                    kind: kind.to_owned(),
                    codec: codec.to_owned(),
                    language: lang.to_owned(),
                    default,
                    label: format!("{lang} {kind} {title}").trim_end().to_owned(),
                    properties,
                    aac_lc_rate,
                    sample_clock,
                });
            }
            "attachment" => {
                let name = text(&s["tags"], "filename")?;
                let mime = text(&s["tags"], "mimetype")?;
                // Older FFprobe leaves codec_name absent for font/ttf and font/otf.
                // The exact filename, byte count and SHA-256 must still match.
                let (codec, mime) = match (s["codec_name"].as_str(), mime) {
                    (None | Some("ttf"), "application/x-truetype-font" | "font/ttf") => {
                        ("ttf", "font/ttf")
                    }
                    (None | Some("otf"), "application/vnd.ms-opentype" | "font/otf") => {
                        ("otf", "font/otf")
                    }
                    (Some(codec), mime) => (codec, mime),
                    (None, _) => return Err(format!("Unknown attachment format for {name}")),
                };
                let bytes = extra(s)?.ok_or("Missing attachment payload digest")?;
                attachments.push(serde_json::json!([
                    name,
                    mime,
                    codec,
                    s["extradata_size"],
                    bytes
                ]));
            }
            _ => return Err(format!("Unsupported stream for automatic cleanup: {kind}")),
        }
    }
    if tracks.is_empty() || !streams.iter().any(|s| s["codec_type"] == "audio") {
        return Err("Missing audio stream".into());
    }
    let (video_index, (video, depth), video_codec) = video.ok_or("Missing primary video")?;
    Ok(Inventory {
        video,
        video_index,
        video_codec,
        stream_indices: ids,
        depth,
        duration,
        chapters,
        attachments,
        tracks,
    })
}

fn positive_ratio(value: &str) -> bool {
    value.split_once('/').is_some_and(|(a, b)| {
        a.parse::<u32>().is_ok_and(|n| n > 0) && b.parse::<u32>().is_ok_and(|n| n > 0)
    })
}

fn video_shape(s: &Value) -> Result<(Value, u8), String> {
    let pixel = text(s, "pix_fmt")?;
    let p = [
        "yuv420p", "yuv422p", "yuv444p", "yuvj420p", "yuvj422p", "yuvj444p",
    ]
    .into_iter()
    .find(|p| pixel.starts_with(p))
    .ok_or("Unsupported video pixel format")?;
    let depth = match &pixel[p.len()..] {
        "" => 8,
        "10le" | "10be" => 10,
        "12le" | "12be" => 12,
        "16le" | "16be" => 16,
        _ => return Err("Unsupported video bit depth".into()),
    };
    if ["width", "height"]
        .iter()
        .any(|k| s[k].as_u64().unwrap_or(0) == 0)
    {
        return Err("Missing video dimensions".into());
    }
    // A stream header alone cannot prove preservation of dynamic HDR metadata.
    if matches!(
        s["color_transfer"].as_str(),
        Some("smpte2084" | "arib-std-b67")
    ) || s["side_data_list"]
        .as_array()
        .is_some_and(|data| !data.is_empty())
    {
        return Err("HDR or video side data requires review".into());
    }
    let rate = text(s, "avg_frame_rate")?;
    if !positive_ratio(rate) {
        return Err("Missing average video frame rate".into());
    }
    Ok((
        serde_json::json!([
            p,
            s["width"],
            s["height"],
            rate,
            s["start_time"],
            s["sample_aspect_ratio"],
            s["color_range"],
            s["color_space"],
            s["color_transfer"],
            s["color_primaries"],
            s["field_order"]
        ]),
        depth,
    ))
}

impl Inventory {
    fn compare_video_codec(&self, new: &Self) -> Result<(), String> {
        // Intraframe codecs can omit CodecPrivate, but scope automatic removal
        // to codecs with an explicit, verifiable decoder initialization payload.
        if self.video_codec != new.video_codec
            || self.video_codec[1].as_u64().unwrap_or(0) == 0
            || !self.video_codec[2]
                .as_str()
                .and_then(|v| v.strip_prefix("SHA256:"))
                .is_some_and(sha256)
        {
            return Err(
                "The replacement has different or unverified video codec initialization".into(),
            );
        }
        Ok(())
    }
    fn compare_historical(&self, new: &Self, holds: &mut Vec<String>) -> Result<(), String> {
        // Positions follow video_shape. Even an absent field is a difference.
        let labels = [
            "pixel format",
            "width",
            "height",
            "frame rate",
            "start time",
            "aspect ratio",
            "color range",
            "color space",
            "color transfer",
            "color primaries",
            "field order",
        ];
        if self.video != new.video {
            let fields = labels
                .iter()
                .enumerate()
                .filter_map(|(i, label)| (self.video[i] != new.video[i]).then_some(*label))
                .collect::<Vec<_>>();
            holds.push(format!("Video metadata differs ({})", fields.join(", ")));
        }
        if self.depth > new.depth {
            holds.push("Video bit depth decreased".into());
        }
        self.compare_timeline_and_attachments(new)
    }

    fn compare_shape(&self, new: &Self) -> Result<(), String> {
        if self.video != new.video || self.depth > new.depth {
            return Err("Video dimensions, frame rate, color, or bit depth changed".into());
        }
        self.compare_timeline_and_attachments(new)
    }

    fn compare_timeline_and_attachments(&self, new: &Self) -> Result<(), String> {
        if (self.duration - new.duration).abs() > 0.1 {
            return Err("Runtime changed".into());
        }
        if self.chapters.len() != new.chapters.len()
            || !self
                .chapters
                .iter()
                .zip(&new.chapters)
                .all(|(a, b)| (a.0 - b.0).abs() <= 0.01 && (a.1 - b.1).abs() <= 0.01 && a.2 == b.2)
        {
            return Err("Chapter timing or titles changed".into());
        }
        let mut remaining = new.attachments.clone();
        for attachment in &self.attachments {
            let at = remaining
                .iter()
                .position(|v| v == attachment)
                .ok_or_else(|| {
                    format!(
                        "Library copy lacks matching attachment {}",
                        attachment[0].as_str().unwrap_or("")
                    )
                })?;
            remaining.swap_remove(at);
        }
        Ok(())
    }
}

// Plain ISO language aliases may change in a remux. Regional, compound and
// unknown labels need an exact match and cannot authorize a missing track.
fn plain_language(raw: &str) -> Option<String> {
    // A media tag "lat" can mean Latin. The shared release-title parser also
    // recognizes it as shorthand for Latin American Spanish.
    if raw.eq_ignore_ascii_case("lat")
        || raw.eq_ignore_ascii_case("jp")
        || !(2..=3).contains(&raw.len())
        || !raw.bytes().all(|c| c.is_ascii_alphabetic())
    {
        return None;
    }
    normalize_language(raw)
}

impl Track {
    fn can_omit(&self, policy: &Policy, selected: Option<&BTreeSet<u64>>) -> bool {
        if selected.is_none_or(|kept| kept.contains(&self.index)) {
            return false;
        }
        let Some(code) = plain_language(&self.language) else {
            return false;
        };
        if !policy.enabled {
            return false;
        }
        let optional = |languages: &[String]| {
            languages
                .iter()
                .all(|v| normalize_language(v).is_some_and(|required| required != code))
        };
        match self.kind.as_str() {
            "audio" => {
                matches!(policy.audio_language_match.as_str(), "any" | "all")
                    && optional(&policy.target_audio_languages)
                    && optional(&policy.required_audio_languages)
            }
            "subtitle" if policy.minimum_subtitle_check || policy.target_subtitle_check => {
                matches!(policy.language_match.as_str(), "any" | "all")
                    && optional(&policy.required_languages)
            }
            "subtitle" => true,
            _ => false,
        }
    }

    fn same_language(&self, other: &Self, mapped: bool) -> bool {
        self.language == other.language
            || mapped
                && plain_language(&self.language)
                    .is_some_and(|code| plain_language(&other.language).as_ref() == Some(&code))
    }

    fn matches(&self, other: &Self, mapped: bool, allow_promotion: bool) -> bool {
        self.kind == other.kind
            && self.codec == other.codec
            && self.properties == other.properties
            && self.same_language(other, mapped)
            && (self.default == other.default
                || allow_promotion && self.default == Some(false) && other.default == Some(true))
    }
}

// A muxer may promote a surviving track to default when it drops the old
// default. Allow only this one flag change when the old default language is
// entirely absent. Keep forced, commentary and accessibility roles exact.
fn promoted_kinds<'a>(
    old: &'a [Track],
    new: &[Track],
    policy: &Policy,
    selected: Option<&BTreeSet<u64>>,
) -> BTreeSet<&'a str> {
    let mut kinds = BTreeSet::new();
    if selected.is_none() {
        return kinds;
    }
    for track in old
        .iter()
        .filter(|t| t.default == Some(true) && t.can_omit(policy, selected))
    {
        let kind = &track.kind;
        if old
            .iter()
            .filter(|t| &t.kind == kind && t.default == Some(true))
            .count()
            == 1
            && new
                .iter()
                .filter(|t| &t.kind == kind && t.default == Some(true))
                .count()
                == 1
            && !new
                .iter()
                .any(|t| &t.kind == kind && track.same_language(t, true))
        {
            kinds.insert(kind.as_str());
        }
    }
    kinds
}

fn match_tracks(
    old: &[Track],
    new: &[Track],
    hashes: Option<(&[PacketProof], &[PacketProof])>,
    policy: &Policy,
    selected: Option<&BTreeSet<u64>>,
) -> Result<Vec<String>, String> {
    match_tracks_inner(old, new, hashes, policy, selected, false)
}

fn match_tracks_inner(
    old: &[Track],
    new: &[Track],
    hashes: Option<(&[PacketProof], &[PacketProof])>,
    policy: &Policy,
    selected: Option<&BTreeSet<u64>>,
    sample_clock: bool,
) -> Result<Vec<String>, String> {
    let mut used = vec![false; new.len()];
    let mut omitted = Vec::new();
    let mut omitted_kinds = BTreeSet::new();
    let promoted = promoted_kinds(old, new, policy, selected);
    let mut order: Vec<_> = old
        .iter()
        .enumerate()
        .map(|(i, track)| (track.can_omit(policy, selected), i))
        .collect();
    // An optional duplicate must never consume the only copy of a selected track.
    order.sort_unstable();
    for (optional, i) in order {
        let track = &old[i];
        let found = new.iter().enumerate().position(|(j, other)| {
            !used[j]
                && track.matches(
                    other,
                    selected.is_some(),
                    selected.is_some_and(|keep| keep.contains(&track.index))
                        && promoted.contains(track.kind.as_str()),
                )
                && hashes.is_none_or(|(a, b)| {
                    a[i].matches(
                        &b[j],
                        selected.is_some_and(|ids| ids.contains(&track.index)),
                        track
                            .aac_lc_rate
                            .filter(|_| track.aac_lc_rate == other.aac_lc_rate),
                    ) || (sample_clock
                        && selected.is_some_and(|ids| ids.contains(&track.index))
                        && track.sample_clock.is_some_and(|rate| {
                            other.sample_clock == Some(rate) && a[i].matches_clock(&b[j], rate)
                        }))
                })
        });
        if let Some(j) = found {
            used[j] = true;
        } else if optional {
            omitted.push(format!("{} {}", track.language, track.kind));
            omitted_kinds.insert(track.kind.as_str());
        } else {
            return Err(format!(
                "Library copy lacks matching {} track{}",
                track.label,
                if hashes.is_some() {
                    " payload or timing"
                } else {
                    ""
                }
            ));
        }
    }
    // A changed, relabelled or newly added track could be the unmatched
    // original of that kind. A new stereo mix cannot be an omitted subtitle.
    if new
        .iter()
        .enumerate()
        .any(|(i, track)| !used[i] && omitted_kinds.contains(track.kind.as_str()))
    {
        return Err("Output has an unmatched track; cannot verify the Tdarr omissions".into());
    }
    Ok(omitted)
}

/// Hash compressed packets with their PTS, DTS, duration and side data. FFmpeg
/// numbers output streams in the explicit -map order. Keep a digest per stream
/// so interleaving and harmless track reordering do not change the result.
async fn packet_hashes(
    path: &Path,
    tracks: &[Track],
    video: Option<u64>,
) -> Result<Vec<PacketProof>, String> {
    let mut cmd = tool("ffmpeg");
    cmd.args(["-nostdin", "-xerror", "-copyts", "-i"]).arg(path);
    for index in tracks.iter().map(|t| t.index).chain(video) {
        cmd.arg("-map").arg(format!("0:{index}"));
    }
    let mut child = cmd
        .args([
            "-c",
            "copy",
            "-copytb",
            "1",
            "-avoid_negative_ts",
            "disabled",
            "-f",
            "framehash",
            "-hash",
            "sha256",
            "pipe:1",
        ])
        .spawn()
        .map_err(|_| "Cannot start FFmpeg for track comparison")?;
    let reader = BufReader::new(child.stdout.take().ok_or("Missing FFmpeg output")?);
    let aac: Vec<_> = tracks
        .iter()
        .map(|t| t.kind == "audio" && t.codec == "aac")
        .chain(video.map(|_| false))
        .collect();
    let (digests, ()) =
        tokio::try_join!(read_hashes(reader, &aac), no_errors(child.stderr.take()))?;
    if !child.wait().await.is_ok_and(|s| s.success()) {
        return Err("FFmpeg could not read every track".into());
    }
    Ok(digests)
}
