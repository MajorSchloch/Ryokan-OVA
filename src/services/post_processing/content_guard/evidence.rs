//! Never use titles, track labels or a shared opening to identify a video.
use std::{collections::HashSet, path::Path};
use tokio::io::AsyncReadExt;

use super::super::{
    preservation::{no_errors, thumbnail, tool},
    subtitle_guard::unlabelled::{extract_srt, timestamp_seconds},
};
use crate::services::media_info::MediaInfo;

pub(super) struct Tracks {
    video: Option<u32>,
    audio: u32,
    dialogue: u32,
}

impl Tracks {
    pub(super) fn select(info: &MediaInfo) -> Option<Self> {
        let audio = info
            .audio
            .iter()
            .find(|a| !a.commentary && !a.audio_description)?;
        let dialogue = info.subtitles.iter().find(|s| {
            s.valid
                && !s.external
                && !s.forced
                && !s.signs_only
                && matches!(s.codec.as_str(), "subrip" | "ass" | "ssa" | "srt")
        })?;
        Some(Self {
            video: match info.video.as_slice() {
                [video] => Some(video.index),
                _ => None,
            },
            audio: audio.index,
            dialogue: dialogue.index?,
        })
    }
}

// Hash the original compressed payload, so re-encoding a video doesn't
// invalidate an otherwise identical soundtrack. The prefix only prunes work.
pub(super) async fn audio(path: &Path, tracks: &Tracks, prefix: bool) -> Option<Vec<u8>> {
    let mut ff = tool("ffmpeg");
    ff.args(["-nostdin", "-xerror", "-i"])
        .arg(path)
        .arg("-map")
        .arg(format!("0:{}", tracks.audio));
    if prefix {
        ff.args(["-t", "12"]);
    }
    let mut child = ff
        .args(["-c", "copy", "-f", "hash", "-hash", "sha256", "pipe:1"])
        .spawn()
        .ok()?;
    let mut output = child.stdout.take()?.take(128);
    let mut hash = Vec::new();
    let read = async {
        output
            .read_to_end(&mut hash)
            .await
            .map_err(|e| e.to_string())
    };
    tokio::try_join!(read, no_errors(child.stderr.take())).ok()?;
    if !child.wait().await.ok()?.success() {
        return None;
    }
    let hex = hash.strip_prefix(b"SHA256=")?.strip_suffix(b"\n")?;
    (hex.len() == 64
        && hex.iter().all(u8::is_ascii_hexdigit)
        && hex != b"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        .then_some(hash)
}

pub(in crate::services::post_processing) fn distributed(text: &str, duration: f64) -> bool {
    let mut dialogue: [HashSet<&str>; 3] = Default::default();
    for cue in text.split("\n\n") {
        let mut lines = cue.lines();
        let Some((start, _)) = lines.nth(1).and_then(|line| line.split_once(" --> ")) else {
            continue;
        };
        let Some(at) = timestamp_seconds(start).map(|time| time / duration) else {
            continue;
        };
        if (0.05..0.95).contains(&at)
            && let Some(line) = lines.next()
            && line.chars().filter(|c| c.is_alphabetic()).count() >= 5
        {
            dialogue[(at * 3.0) as usize].insert(line);
        }
    }
    dialogue.iter().all(|cues| cues.len() >= 5)
}

fn picture_matches(left: &[u8], right: &[u8]) -> bool {
    // Reject blank transitions and dissimilar thumbnails across codecs.
    let detailed = |frame: &[u8]| {
        let mean = frame.iter().map(|&v| i32::from(v)).sum::<i32>() / 256;
        frame
            .iter()
            .map(|&v| (i32::from(v) - mean).abs())
            .sum::<i32>()
            >= 256 * 8
    };
    left.len() == 256
        && right.len() == 256
        && detailed(left)
        && detailed(right)
        && left
            .iter()
            .zip(right)
            .map(|(x, y)| usize::from(x.abs_diff(*y)))
            .sum::<usize>()
            <= 256 * 3
}

// A common opening is harmless. Once the entire audio matches, missing
// or conflicting evidence must hold the file rather than condemn it.
pub(super) async fn confirm(
    a: (&Path, &Tracks),
    b: (&Path, &Tracks),
    duration: f64,
) -> Option<bool> {
    if audio(a.0, a.1, false).await? != audio(b.0, b.1, false).await? {
        return Some(false);
    }
    let dialogue = extract_srt(a.0, a.1.dialogue).await.ok()?;
    if !distributed(&dialogue, duration) || extract_srt(b.0, b.1.dialogue).await.ok()? != dialogue {
        return None;
    }
    for fraction in [0.24, 0.49, 0.73] {
        let at = duration * fraction;
        let left = thumbnail(a.0, at, &format!("0:{}", a.1.video?))
            .await
            .ok()?;
        let right = thumbnail(b.0, at, &format!("0:{}", b.1.video?))
            .await
            .ok()?;
        if !picture_matches(&left, &right) {
            return None;
        }
    }
    Some(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn skip_cover_art_and_require_one_unambiguous_video() {
        let json = serde_json::json!({"streams":[
            {"index":0,"codec_type":"video","disposition":{"attached_pic":1}},
            {"index":1,"codec_type":"audio","codec_name":"aac"},
            {"index":2,"codec_type":"subtitle","codec_name":"ass","tags":{"language":"eng"}},
            {"index":3,"codec_type":"video","codec_name":"h264","width":1920,"height":1080}
        ]});
        let file = tempfile::NamedTempFile::new().unwrap();
        let id = crate::services::media_info::FileIdentity::from_metadata(
            &file.as_file().metadata().unwrap(),
        )
        .unwrap();
        let mut info =
            crate::services::media_info::parse_probe_json(&json.to_string(), id, true).unwrap();
        assert_eq!(Tracks::select(&info).unwrap().video, Some(3));
        info.video.push(info.video[0].clone());
        assert_eq!(Tracks::select(&info).unwrap().video, None);
    }

    #[test]
    fn plain_frames_and_a_shared_opening_are_insufficient() {
        assert!(!picture_matches(&[0; 256], &[0; 256]));
        let pixels: Vec<_> = (0..=255).collect();
        assert!(picture_matches(&pixels, &pixels));
        assert!(!picture_matches(
            &pixels,
            &pixels.iter().rev().copied().collect::<Vec<_>>()
        ));
        let mut subs = String::new();
        for n in 0..15 {
            let t = n / 5;
            subs += &format!("{n}\n00:0{t}:20,000 --> 00:0{t}:21,000\nLine of dialogue {n}\n\n");
        }
        assert!(distributed(&subs, 180.0));
        assert!(!distributed(&subs, 1200.0));
    }
}
