//! Narrow exceptions for a mapped, healthy Tdarr replacement. Normalize
//! comparison metadata in memory only. Never edit either media file.
use super::{FileIdentity, Inventory, Policy, no_errors, plain_language, tool};
use crate::services::{media_info, source_ffprobe};
use std::{collections::BTreeSet, path::Path};
use tokio::io::AsyncReadExt;

// Indices in video_shape. All other fields still go through compare_shape.
const RATE: usize = 3;
const FIELD_ORDER: usize = 10;

pub(super) fn prepare(
    old: &mut Inventory,
    new: &Inventory,
    policy: &Policy,
    selected: &BTreeSet<u64>,
) -> Result<(Vec<&'static str>, Option<u64>), String> {
    let mut changes = vec![];
    if old.video[FIELD_ORDER] != new.video[FIELD_ORDER] {
        if old.video[FIELD_ORDER] != "progressive" || !new.video[FIELD_ORDER].is_null() {
            return Err("Cannot verify a change of video field order".into());
        }
        old.video[FIELD_ORDER] = serde_json::Value::Null;
        changes.push("omitted progressive flag");
    }
    if old.video[RATE] != new.video[RATE] {
        if !close_rate(old.video[RATE].as_str(), new.video[RATE].as_str()) {
            return Err("Video frame rate changed".into());
        }
        old.video[RATE] = new.video[RATE].clone();
        changes.push("rounded frame rate");
    }
    let promoted = promote_subtitle(old, new, policy, selected);
    if promoted.is_some() {
        changes.push("required subtitle became default");
    }
    Ok((changes, promoted))
}

// A small reported rate difference can only trigger the full decode.
// It can never establish equivalent timing.
fn close_rate(a: Option<&str>, b: Option<&str>) -> bool {
    fn rate(text: Option<&str>) -> Option<f64> {
        let (num, den) = text?.split_once('/')?;
        let fps = num.parse::<u32>().ok()? as f64 / den.parse::<u32>().ok()? as f64;
        (1.0..=240.0).contains(&fps).then_some(fps)
    }
    matches!((rate(a),rate(b)),(Some(a),Some(b)) if (a-b).abs() <= a.min(b) * 0.0001)
}

fn promote_subtitle(
    old: &mut Inventory,
    new: &Inventory,
    policy: &Policy,
    selected: &BTreeSet<u64>,
) -> Option<u64> {
    if !(policy.minimum_subtitle_check || policy.target_subtitle_check)
        || old
            .tracks
            .iter()
            .any(|t| t.kind == "subtitle" && t.default != Some(false))
    {
        return None;
    }
    let mut defaults = new
        .tracks
        .iter()
        .filter(|t| t.kind == "subtitle" && t.default != Some(false));
    let output = defaults.next()?;
    if defaults.next().is_some() || output.default != Some(true) {
        return None;
    }
    let code = plain_language(&output.language)?;
    if !policy
        .required_languages
        .iter()
        .any(|v| media_info::normalize_language(v).as_ref() == Some(&code))
    {
        return None;
    }
    // A default flag must not disambiguate two same-language streams.
    let same = |t: &super::Track| t.kind == "subtitle" && t.same_language(output, true);
    if new.tracks.iter().filter(|t| same(t)).count() != 1 {
        return None;
    }
    let mut inputs = old.tracks.iter_mut().filter(|t| same(t));
    let input = inputs.next()?;
    if inputs.next().is_some()
        || !selected.contains(&input.index)
        || !input.matches(output, true, true)
    {
        return None;
    }
    input.default = Some(true);
    Some(output.index)
}

pub(super) async fn embedded_target(
    path: &Path,
    identity: &FileIdentity,
    policy: &Policy,
    promoted: Option<u64>,
) -> Result<(), String> {
    let raw = source_ffprobe::run_ffprobe(path)
        .await
        .map_err(|_| "Cannot inspect replacement streams")?;
    let info = media_info::parse_probe_json(&raw, identity.clone(), false)
        .map_err(|_| "Invalid replacement media information")?;
    check_target(&info, policy, promoted)
}

pub(super) fn check_target(
    info: &media_info::MediaInfo,
    policy: &Policy,
    promoted: Option<u64>,
) -> Result<(), String> {
    // A different stream can satisfy a language policy that allows alternatives.
    if let Some(index) = promoted
        && !info.subtitles.iter().any(|t| {
            t.index.map(u64::from) == Some(index)
                && t.default
                && t.valid
                && !t.external
                && !t.forced
                && !t.signs_only
                && t.language.as_ref().is_some_and(|code| {
                    policy
                        .required_languages
                        .iter()
                        .any(|v| media_info::normalize_language(v).as_ref() == Some(code))
                })
        })
    {
        return Err("The new default must be a required dialogue subtitle".into());
    }
    let status = policy.status(info);
    if !status.enabled || !status.minimum_met || !status.target_met {
        return Err("The replacement must meet the configured target using embedded tracks".into());
    }
    Ok(())
}

pub(super) async fn compare_frames(
    source: &Path,
    library: &Path,
    old_duration: f64,
    new_duration: f64,
) -> Result<(), String> {
    let original = decode(source, old_duration).await?;
    let replacement = decode(library, new_duration).await?;
    compare_times(&original, &replacement)
}

fn compare_times(a: &[u64], b: &[u64]) -> Result<(), String> {
    // At most one Matroska millisecond at each presentation time. Require
    // equal frame counts and exact first and last times to exclude drift.
    if a.len() < 2
        || a.len() != b.len()
        || a.first() != b.first()
        || a.last() != b.last()
        || !a.iter().zip(b).all(|(x, y)| x.abs_diff(*y) <= 1000)
    {
        return Err("Decoded video frame count or timing changed".into());
    }
    Ok(())
}

async fn decode(path: &Path, duration: f64) -> Result<Vec<u64>, String> {
    let mut child = tool("ffprobe")
        .args([
            "-threads",
            "1",
            "-select_streams",
            "v:0",
            "-show_frames",
            "-show_entries",
            "frame=pts_time,interlaced_frame:frame_side_data=",
            "-of",
            "compact=p=0:nk=0",
            "-i",
        ])
        .arg(path)
        .spawn()
        .map_err(|_| "Cannot start the video timeline check")?;
    const LIMIT: u64 = 32 << 20;
    let mut stdout = child
        .stdout
        .take()
        .ok_or("Missing decoded frames")?
        .take(LIMIT + 1);
    let read = async {
        let mut bytes = Vec::new();
        stdout
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| "Cannot read the video timeline".to_owned())?;
        if bytes.len() as u64 > LIMIT {
            return Err("Video timeline exceeds the comparison limit".to_owned());
        }
        Ok(bytes)
    };
    let (data, ()) = tokio::try_join!(read, no_errors(child.stderr.take()))?;
    if !child.wait().await.is_ok_and(|s| s.success()) {
        return Err("Video timeline decode failed".into());
    }
    parse_times(
        std::str::from_utf8(&data).map_err(|_| "Invalid timeline encoding")?,
        duration,
    )
}

fn parse_times(data: &str, duration: f64) -> Result<Vec<u64>, String> {
    let mut times = vec![];
    for line in data.lines().filter(|s| !s.is_empty()) {
        let (sec, us) = line
            .trim_end_matches('|')
            .strip_prefix("pts_time=")
            .and_then(|s| s.strip_suffix("|interlaced_frame=0"))
            .and_then(|s| s.split_once('.'))
            .filter(|(s, u)| u.len() == 6 && s.bytes().chain(u.bytes()).all(|b| b.is_ascii_digit()))
            .ok_or("Missing progressive frame or presentation time")?;
        let time = sec
            .parse::<u64>()
            .ok()
            .and_then(|s| s.checked_mul(1_000_000))
            .and_then(|s| s.checked_add(us.parse().ok()?))
            .ok_or("Invalid video timestamp")?;
        if times
            .last()
            .is_some_and(|&last| last >= time || time - last > 250_000)
        {
            return Err("Video timeline has a gap or repeated timestamp".into());
        }
        times.push(time);
    }
    if times.first().is_none_or(|t| *t > 100_000)
        || times
            .last()
            .is_none_or(|t| (duration - *t as f64 / 1e6).abs() > 0.25)
    {
        return Err("Decoded video does not cover the full runtime".into());
    }
    Ok(times)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_complete_progressive_timelines_with_matching_frames_qualify() {
        let clip = "pts_time=0.000000|interlaced_frame=0|\n\npts_time=0.100000|interlaced_frame=0\npts_time=0.200000|interlaced_frame=0\n";
        let a = parse_times(clip, 0.3).unwrap();
        assert_eq!(a, [0, 100000, 200000]);
        assert!(compare_times(&a, &[0, 101000, 200000]).is_ok());
        for b in [
            &[][..],
            &[0, 200000],
            &[0, 102000, 200000],
            &[1, 100000, 200000],
            &[0, 100000, 201000],
        ] {
            assert!(compare_times(&a, b).is_err());
        }
        for bad in [
            clip.replace("frame=0", "frame=1"),
            clip.replace("0.100", "0.200"),
            clip.replace("0.100", "0.0999"),
            clip.replace("0.200", "0.500"),
            clip.replace("0.100000", "N/A"),
            String::new(),
        ] {
            assert!(parse_times(&bad, 0.3).is_err());
        }
        assert!(parse_times(clip, 22.0).is_err());
    }
}
