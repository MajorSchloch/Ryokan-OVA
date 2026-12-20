//! A different encode cannot use track equality as playback evidence.
//! Count only streams that actually cover the library episode.
use super::super::{
    content_guard,
    subtitle_guard::unlabelled::{extract_srt, has_english_dialogue},
};
use super::{Policy, no_errors, stamp, target, tool};
use crate::services::{media_info, source_ffprobe};
use std::path::Path;
use tokio::io::AsyncReadExt;

#[derive(Default)]
struct Clock {
    end: f64,
    gap: bool,
    audible: [bool; 3],
}

impl Clock {
    fn push(&mut self, start: f64, samples: u32, checksum: u32, duration: f64) {
        let tolerance = if self.end == 0.0 { 0.1 } else { 0.003 };
        self.gap |= !start.is_finite() || samples == 0 || (self.end - start).abs() > tolerance;
        self.end = start + f64::from(samples) / 48_000.0;
        // framecrc emits a zero checksum for all-zero PCM. Do not
        // mistake a silent placeholder for a complete soundtrack.
        if checksum != 0 && (0.0..duration).contains(&start) {
            self.audible[((start / duration * 3.0) as usize).min(2)] = true;
        }
    }

    fn complete(&self, duration: f64) -> bool {
        !self.gap
            && self.audible.iter().all(|v| *v)
            && self.end > 0.0
            && (self.end - duration).abs() <= 0.25
    }
}

async fn audio(path: &Path) -> Result<Vec<u8>, String> {
    // Decode every audio track in input order. The bundled metadata
    // probe does not include every audio decoder. Use one explicit PCM
    // clock for FFmpeg's output frames and retain the original timestamps.
    let mut child = tool("ffmpeg")
        .args(["-nostdin", "-xerror", "-threads", "1", "-copyts", "-i"])
        .arg(path)
        .args([
            "-map",
            "0:a",
            "-c:a",
            "pcm_s16le",
            "-ar",
            "48000",
            "-f",
            "framecrc",
            "pipe:1",
        ])
        .spawn()
        .map_err(|_| "Cannot decode library audio")?;
    const LIMIT: u64 = 48 << 20;
    let mut pipe = child
        .stdout
        .take()
        .ok_or("Missing audio output")?
        .take(LIMIT + 1);
    let mut bytes = vec![];
    let read = async {
        pipe.read_to_end(&mut bytes)
            .await
            .map_err(|_| "Audio coverage check failed".to_owned())
    };
    tokio::try_join!(read, no_errors(child.stderr.take()))?;
    if bytes.len() as u64 > LIMIT || !child.wait().await.is_ok_and(|s| s.success()) {
        return Err("Library audio decode failed or exceeded its limit".into());
    }
    Ok(bytes)
}

fn check_audio(info: &mut media_info::MediaInfo, data: &[u8], duration: f64) -> Option<()> {
    if !info.audio.windows(2).all(|a| a[0].index < a[1].index) {
        return None;
    }
    let mut clocks = (0..info.audio.len())
        .map(|_| Clock::default())
        .collect::<Vec<_>>();
    let mut bases = 0;
    for line in std::str::from_utf8(data).ok()?.lines() {
        if line.starts_with("#tb ") {
            if line != format!("#tb {bases}: 1/48000") {
                return None;
            }
            bases += 1;
        }
        if line.starts_with('#') {
            continue;
        }
        let mut fields = line.split(',').map(str::trim);
        let id = fields.next()?.parse::<usize>().ok()?;
        let clock = clocks.get_mut(id)?;
        let dts = fields.next()?;
        let pts = fields.next()?;
        if dts != pts {
            return None;
        }
        let samples = fields.next()?.parse().ok()?;
        let size = fields.next()?.parse::<u64>().ok()?;
        let checksum = u32::from_str_radix(fields.next()?.strip_prefix("0x")?, 16).ok()?;
        if size == 0 {
            return None;
        }
        clock.push(
            pts.parse::<i64>().ok()? as f64 / 48_000.0,
            samples,
            checksum,
            duration,
        );
    }
    if bases != clocks.len() {
        return None;
    }
    let mut tracks = clocks.iter();
    info.audio
        .retain(|_| tracks.next().is_some_and(|c| c.complete(duration)));
    Some(())
}

pub(super) async fn verify(path: &Path, duration: f64, policy: &Policy) -> Result<(), String> {
    let raw = source_ffprobe::run_ffprobe(path)
        .await
        .map_err(|_| "Cannot inspect library streams")?;
    let mut info = media_info::parse_probe_json(&raw, stamp(path).await?, false)
        .map_err(|_| "Invalid library media information")?;
    target::check_target(&info, policy, None)?;
    let bytes = audio(path).await?;
    let mut info = tokio::task::spawn_blocking(move || {
        check_audio(&mut info, &bytes, duration)?;
        Some(info)
    })
    .await
    .map_err(|_| "Audio verification stopped")?
    .ok_or("Incomplete decoded audio evidence")?;
    if !info
        .audio
        .iter()
        .any(|a| !a.commentary && !a.audio_description)
    {
        return Err("No continuous dialogue audio across the library episode".into());
    }
    if policy.minimum_subtitle_check || policy.target_subtitle_check {
        for track in &mut info.subtitles {
            if track.valid
                && !track.forced
                && !track.signs_only
                && !track.external
                && track.language.as_ref().is_some_and(|lang| {
                    policy
                        .required_languages
                        .iter()
                        .any(|v| media_info::normalize_language(v).as_ref() == Some(lang))
                })
            {
                let english = track.language.as_deref() == Some("en");
                track.valid = if let Some(index) = track.index
                    && let Ok(text) = extract_srt(path, index).await
                {
                    tokio::task::spawn_blocking(move || {
                        if english {
                            has_english_dialogue(&text, duration)
                        } else {
                            content_guard::distributed(&text.replace("\r\n", "\n"), duration)
                        }
                    })
                    .await
                    .map_err(|_| "Subtitle verification stopped")?
                } else {
                    false
                };
            }
        }
    }
    target::check_target(&info, policy, None).map_err(|_| {
        "Required library audio or selectable dialogue does not cover the episode".into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn different_encode_needs_continuous_audio() {
        let mut clock = Clock::default();
        let mut silent = Clock::default();
        for n in 0..100 {
            clock.push(f64::from(n) * 0.02, 960, 1, 2.0);
            silent.push(f64::from(n) * 0.02, 960, 0, 2.0);
        }
        assert!(clock.complete(2.0));
        assert!(!silent.complete(2.0));
        assert!(!clock.complete(24.0));
        clock.push(2.5, 960, 1, 2.0);
        assert!(!clock.complete(2.52));
    }
}
