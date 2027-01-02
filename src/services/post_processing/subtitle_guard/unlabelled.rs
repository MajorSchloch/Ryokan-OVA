//! Recover a selectable English dialogue track when its language tag is absent.
//!
//! Analyse actual timed cues. Track titles, character script and the presence
//! of a subtitle stream alone cannot establish the language or dialogue.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdout, Command};
use whatlang::Lang;

use crate::services::media_info::{FileIdentity, MediaInfo, SubtitleStream};

const MAX_STREAMS: usize = 3;
const MAX_BYTES: usize = 512 * 1024;
const MAX_ASS_BYTES: usize = 32 * 1024 * 1024;
const MAX_FILTERED_ASS_SRT_BYTES: usize = 2 * 1024 * 1024;
const SIZE_LIMIT: &str = "the unlabelled subtitle track exceeded the inspection size limit";
const TIME_LIMIT: Duration = Duration::from_secs(20);
const RETRY_LIMIT: Duration = Duration::from_secs(90);
pub(in crate::services::post_processing) const TIMEOUT: &str =
    "unlabelled subtitle inspection timed out";
const RECHECK_DELAY: Duration = Duration::from_secs(300);
const MAX_HOLDS: usize = 512;

type HeldProbes = HashMap<String, (Instant, &'static str)>;
static HELD_PROBES: LazyLock<Mutex<HeldProbes>> = LazyLock::new(Default::default);

#[derive(Clone)]
pub(in crate::services::post_processing) struct EnglishDialogue {
    pub(super) stream_index: u32,
    pub(super) srt: String,
}

pub(in crate::services::post_processing) async fn verify(
    source: &Path,
    info: &MediaInfo,
    retained_retry: bool,
) -> Result<Option<EnglishDialogue>, &'static str> {
    let tracks: Vec<_> = info
        .subtitles
        .iter()
        .filter(|stream| unlabelled(stream))
        .collect();
    if tracks.is_empty() {
        return Ok(None);
    }
    let Some(duration) = info.duration_seconds.filter(|d| d.is_finite() && *d > 0.0) else {
        return Err("the video duration is unavailable for dialogue checks");
    };
    let source = tokio::fs::canonicalize(source)
        .await
        .map_err(|_| "the subtitle source is unavailable")?;
    check_identity(&source, &info.identity).await?;
    let key = info.identity.cache_key();
    let budget = inspection_budget(&key, retained_retry)?;
    let indices = tracks
        .iter()
        .filter_map(|stream| text_stream_index(stream).map(|index| (index, stream.codec.as_str())));
    let verification = tokio::time::timeout(budget, async {
        let mut readable = false;
        let mut last_error = "there are no supported unlabelled text tracks";
        for (index, codec) in indices.take(MAX_STREAMS) {
            let srt = extract_srt(&source, index).await;
            let srt = if matches!(srt, Err(SIZE_LIMIT)) && matches!(codec, "ass" | "ssa") {
                extract_ass_dialogue(&source, index).await
            } else {
                srt
            };
            match srt {
                Ok(srt) => {
                    readable = true;
                    let (srt, verified) = tokio::task::spawn_blocking(move || {
                        let verified = has_english_dialogue(&srt, duration);
                        (srt, verified)
                    })
                    .await
                    .map_err(|_| "dialogue analysis could not finish")?;
                    if verified {
                        return Ok(Some(EnglishDialogue {
                            stream_index: index,
                            srt,
                        }));
                    }
                }
                Err(error) => last_error = error,
            }
        }
        if readable {
            Err("the unlabelled text does not establish full English dialogue")
        } else {
            Err(last_error)
        }
    })
    .await
    .unwrap_or(Err(TIMEOUT));
    check_identity(&source, &info.identity).await?;
    if let Err(reason) = verification.as_ref() {
        remember_hold(key, reason);
    } else {
        HELD_PROBES.lock().unwrap().remove(&key);
    }
    verification
}

fn inspection_budget(key: &str, retained_retry: bool) -> Result<Duration, &'static str> {
    let held = HELD_PROBES.lock().unwrap();
    if let Some(&(when, reason)) = held.get(key) {
        if when.elapsed() < RECHECK_DELAY && !(retained_retry && reason == TIMEOUT) {
            return Err(reason);
        }
        // A still-pending import may also need another pass on slow storage.
        if reason == TIMEOUT {
            return Ok(RETRY_LIMIT);
        }
    }
    Ok(if retained_retry {
        RETRY_LIMIT
    } else {
        TIME_LIMIT
    })
}

fn remember_hold(key: String, reason: &'static str) {
    let mut held = HELD_PROBES.lock().unwrap();
    if held.len() >= MAX_HOLDS {
        held.retain(|_, (when, _)| when.elapsed() < RECHECK_DELAY);
    }
    if held.len() < MAX_HOLDS {
        held.insert(key, (Instant::now(), reason));
    }
}

fn unlabelled(stream: &SubtitleStream) -> bool {
    !stream.external
        && stream.valid
        && !stream.forced
        && !stream.signs_only
        && stream.language.is_none()
        && stream
            .raw_language
            .as_deref()
            .is_none_or(|value| value.trim().eq_ignore_ascii_case("und"))
}

fn text_stream_index(stream: &SubtitleStream) -> Option<u32> {
    matches!(
        stream.codec.as_str(),
        "subrip" | "ass" | "ssa" | "mov_text" | "webvtt" | "text"
    )
    .then_some(stream.index)
    .flatten()
}

async fn check_identity(source: &Path, expected: &FileIdentity) -> Result<(), &'static str> {
    let meta = tokio::fs::metadata(source)
        .await
        .map_err(|_| "the subtitle source is unavailable")?;
    if !meta.is_file() || FileIdentity::from_metadata(&meta).ok().as_ref() != Some(expected) {
        return Err("the subtitle source changed during inspection");
    }
    Ok(())
}

pub(in crate::services::post_processing) async fn extract_srt(
    source: &Path,
    index: u32,
) -> Result<String, &'static str> {
    let srt = extract_track(source, index, "srt", "srt", MAX_BYTES).await?;
    String::from_utf8(srt).map_err(|_| "the unlabelled subtitle output is not valid UTF-8")
}

fn ffmpeg() -> Command {
    let mut command = Command::new("ffmpeg");
    command
        .args([
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-max_alloc",
            "67108864",
            "-threads",
            "1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    command
}

// Keep style and timestamps for edition checks. Do not retain subtitle text.
pub(in crate::services::post_processing) async fn extract_ass(
    source: &Path,
    index: u32,
) -> Option<String> {
    let data = extract_track(source, index, "copy", "ass", MAX_BYTES)
        .await
        .ok()?;
    String::from_utf8(data).ok()
}

async fn extract_track(
    source: &Path,
    index: u32,
    codec: &str,
    format: &str,
    limit: usize,
) -> Result<Vec<u8>, &'static str> {
    let mut child = ffmpeg()
        .args([
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            "matroska,webm,mov,mp4,m4a,3gp,3g2,mj2",
            "-i",
        ])
        .arg(source)
        .args([
            "-map",
            &format!("0:{index}"),
            "-c:s",
            codec,
            "-f",
            format,
            "-",
        ])
        .spawn()
        .map_err(|_| "FFmpeg is unavailable for unlabelled subtitle inspection")?;
    let data = read_bounded(take_stdout(&mut child)?, limit).await?;
    finish_extraction(&mut child).await?;
    Ok(data)
}

fn take_stdout(child: &mut Child) -> Result<ChildStdout, &'static str> {
    child
        .stdout
        .take()
        .ok_or("FFmpeg subtitle output is unavailable")
}

async fn read_bounded(stdout: ChildStdout, limit: usize) -> Result<Vec<u8>, &'static str> {
    let mut data = Vec::new();
    stdout
        .take((limit + 1) as u64)
        .read_to_end(&mut data)
        .await
        .map_err(|_| "FFmpeg could not read the unlabelled subtitle track")?;
    if data.len() > limit {
        return Err(SIZE_LIMIT);
    }
    Ok(data)
}

async fn finish_extraction(child: &mut Child) -> Result<(), &'static str> {
    if !child.wait().await.is_ok_and(|status| status.success()) {
        return Err("FFmpeg could not extract the unlabelled subtitle track");
    }
    Ok(())
}

/// A drawing-heavy ASS stream can exceed the SRT cap even when its complete
/// dialogue is small. Keep its timings and text events within a separate
/// bounded conversion and apply the original language checks.
async fn extract_ass_dialogue(source: &Path, index: u32) -> Result<String, &'static str> {
    let raw = extract_track(source, index, "copy", "ass", MAX_ASS_BYTES).await?;
    let dialogue = tokio::task::spawn_blocking(move || {
        let ass = std::str::from_utf8(&raw).map_err(|_| "the ASS subtitle track is not UTF-8")?;
        ass_dialogue_events(ass)
    })
    .await
    .map_err(|_| "the ASS subtitle events could not be inspected")??;
    let mut child = ffmpeg()
        .args([
            "-protocol_whitelist",
            "pipe",
            "-format_whitelist",
            "ass",
            "-f",
            "ass",
            "-i",
            "pipe:0",
            "-map",
            "0:s:0",
            "-c:s",
            "srt",
            "-f",
            "srt",
            "-",
        ])
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|_| "FFmpeg is unavailable for unlabelled subtitle inspection")?;
    let mut input = child
        .stdin
        .take()
        .ok_or("FFmpeg subtitle input is unavailable")?;
    let stdout = take_stdout(&mut child)?;
    let (_, srt) = tokio::try_join!(
        async move {
            input
                .write_all(dialogue.as_bytes())
                .await
                .map_err(|_| "FFmpeg could not read the filtered ASS subtitle track")
        },
        read_bounded(stdout, MAX_FILTERED_ASS_SRT_BYTES),
    )?;
    finish_extraction(&mut child).await?;
    String::from_utf8(srt).map_err(|_| "the unlabelled subtitle output is not valid UTF-8")
}

fn ass_dialogue_events(ass: &str) -> Result<String, &'static str> {
    let mut result = String::new();
    let mut in_events = false;
    let mut text_field = None;
    for line in ass.lines() {
        if line.starts_with('[') {
            in_events = line == "[Events]";
            text_field = None;
        }
        if in_events && let Some(format) = line.strip_prefix("Format:") {
            let fields: Vec<_> = format.split(',').map(str::trim).collect();
            if fields.last() == Some(&"Text") {
                text_field = Some(fields.len());
            } else {
                return Err("the ASS subtitle event layout is unsupported");
            }
        }
        if in_events && let Some(event) = line.strip_prefix("Dialogue:") {
            let text = text_field
                .and_then(|count| event.splitn(count, ',').nth(count - 1))
                .ok_or("the ASS subtitle event layout is unsupported")?;
            let Some(dialogue) = remove_ass_drawings(text) else {
                continue;
            };
            result.push_str(&line[..line.len() - text.len()]);
            result.push_str(&dialogue);
        } else {
            result.push_str(line);
        }
        result.push('\n');
    }
    Ok(result)
}

fn remove_ass_drawings(input: &str) -> Option<String> {
    let mut remaining = input;
    let mut text = String::new();
    let mut visible = false;
    let mut drawing = false;
    while let Some((before, opening)) = remaining.split_once('{') {
        if !drawing {
            text.push_str(before);
            visible |= visible_ass_text(before);
        }
        let Some((overrides, rest)) = opening.split_once('}') else {
            return Some(input.to_owned());
        };
        text.push('{');
        text.push_str(overrides);
        text.push('}');
        let mut depth = 0_usize;
        for tag in overrides.split('\\').skip(1) {
            // Top-level drawing mode switches affect the text after the block.
            if depth == 0 {
                let tag = tag.trim();
                if let Some(mode) = tag
                    .strip_prefix('p')
                    .and_then(|n| n.trim().parse::<u32>().ok())
                {
                    drawing = mode > 0;
                } else if tag.starts_with('r') {
                    drawing = false;
                }
            }
            for character in tag.bytes() {
                match character {
                    b'(' => depth += 1,
                    b')' => depth = depth.saturating_sub(1),
                    _ => {}
                }
            }
        }
        remaining = rest;
    }
    if !drawing {
        text.push_str(remaining);
        visible |= visible_ass_text(remaining);
    }
    visible.then_some(text)
}

fn visible_ass_text(input: &str) -> bool {
    let mut characters = input.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\\' && matches!(characters.peek(), Some('N' | 'n' | 'h')) {
            characters.next();
        } else if !character.is_whitespace() {
            return true;
        }
    }
    false
}

pub(in crate::services::post_processing) fn has_english_dialogue(srt: &str, duration: f64) -> bool {
    // Distinct sentence-like cues across the programme rule out sparse signs,
    // credits and most theme songs. A multilingual detector must identify
    // English independently in each third, with enough text for confidence.
    let mut windows: [(BTreeSet<String>, usize); 3] = Default::default();
    let normalized = srt.replace("\r\n", "\n");
    for block in normalized.split("\n\n") {
        let mut lines = block.lines();
        let Some(time) = lines.nth(1) else {
            continue;
        };
        let Some((start, end)) = time.split_once(" --> ") else {
            continue;
        };
        let Some(start) = timestamp_seconds(start) else {
            continue;
        };
        let at = start / duration;
        if !(0.05..0.95).contains(&at)
            || !timestamp_seconds(end).is_some_and(|end| end > start)
            || lines.clone().any(|text| text.contains(['♪', '♫', '♬']))
        {
            continue;
        }
        let text = cue_text(lines);
        if text.chars().filter(|c| c.is_alphabetic()).take(8).count() < 8 {
            continue;
        }
        let dialogue_like = text.split_whitespace().take(4).count() == 4
            && text.split_whitespace().any(|word| {
                matches!(
                    word,
                    "i" | "you"
                        | "he"
                        | "she"
                        | "we"
                        | "they"
                        | "me"
                        | "us"
                        | "him"
                        | "her"
                        | "them"
                )
            });
        let (lines, dialogue_count) = &mut windows[(at * 3.0) as usize];
        if lines.insert(text) && dialogue_like {
            *dialogue_count += 1;
        }
    }
    // A quiet section can still provide language evidence. Require dense
    // dialogue in at least two thirds and independent English in all three.
    let mut dense_windows = 0;
    let english_in_every_window = windows.into_iter().all(|(lines, dialogue_count)| {
        let text_bytes = lines.iter().map(String::len).sum::<usize>();
        if dialogue_count < 3 || text_bytes < 120 {
            return false;
        }
        if dialogue_count >= 8 && text_bytes >= 200 {
            dense_windows += 1;
        }
        let text: Vec<_> = lines.into_iter().collect();
        whatlang::detect(&text.join(". "))
            .is_some_and(|guess| guess.lang() == Lang::Eng && guess.is_reliable())
    });
    english_in_every_window && dense_windows >= 2
}

fn cue_text<'a>(lines: impl Iterator<Item = &'a str>) -> String {
    let mut markup = false;
    let mut visible = String::new();
    for line in lines {
        for c in line.chars() {
            match c {
                '<' | '[' => markup = true,
                '>' | ']' => markup = false,
                _ if !markup && c.is_alphabetic() => visible.extend(c.to_lowercase()),
                _ if !markup => visible.push(' '),
                _ => {}
            }
        }
        visible.push(' ');
    }
    visible.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(in crate::services::post_processing) fn timestamp_seconds(raw: &str) -> Option<f64> {
    let (hours, rest) = raw.split_once(':')?;
    let (minutes, seconds) = rest.split_once(':')?;
    let hours = hours.parse::<u32>().ok()?;
    let minutes = minutes.parse::<u8>().ok()?;
    let seconds = seconds.replace(',', ".").parse::<f64>().ok()?;
    (minutes < 60 && (0.0..60.0).contains(&seconds))
        .then_some(f64::from(hours) * 3600.0 + f64::from(minutes) * 60.0 + seconds)
}

#[cfg(test)]
pub(in crate::services::post_processing) mod tests {
    use super::*;
    use std::fmt::Write;

    pub(in crate::services::post_processing) fn timed_out(identity: &FileIdentity) {
        remember_hold(identity.cache_key(), TIMEOUT);
    }

    pub(in crate::services::post_processing) fn english() -> String {
        fixture([ENGLISH; 3])
    }

    #[test]
    fn only_a_due_timeout_gets_the_longer_budget() {
        let key = "retained-subtitle-test";
        assert_eq!(inspection_budget(key, false), Ok(TIME_LIMIT));
        remember_hold(key.into(), TIMEOUT);
        assert_eq!(inspection_budget(key, false), Err(TIMEOUT));
        assert_eq!(inspection_budget(key, true), Ok(RETRY_LIMIT));
        remember_hold(key.into(), SIZE_LIMIT);
        assert_eq!(inspection_budget(key, true), Err(SIZE_LIMIT));
        HELD_PROBES.lock().unwrap().remove(key);
    }

    const ENGLISH: &[&str] = &[
        "You already know what happened the last time we went there.",
        "I brought the other bag and left it behind the front door.",
        "What did you tell them when they found out about the plan?",
        "We can wait here until the rain stops and the road is clear.",
        "She told me that she was going to be home before dinner.",
        "Would you like to come along when I get the next train?",
        "He might be able to help us with the engine in the morning.",
        "They said the shop would still be open when we got there.",
        "If I had known you were coming I could have made more coffee.",
        "Will you call me when you are ready to leave the station?",
        "You should tell them that we are already halfway to the bridge.",
        "We went through the old gate because the other one was locked.",
    ];

    const SPANISH: &[&str] = &[
        "Ella me dijo ayer que nadie quería esperar hasta mañana.",
        "No me acuerdo de lo que pasó después de la tormenta.",
        "Su hermana me dio la llave antes de salir de la casa.",
        "Me gustaría saber por qué todavía no han llegado los vecinos.",
        "Tu amigo me contó que estaba buscando una casa más pequeña.",
        "No me parece buena idea dejar el coche fuera esta noche.",
        "Si tú me puedes esperar aquí, volveré en cinco minutos.",
        "No me digas eso sin escuchar primero lo que pasó después.",
        "Ellos me preguntaron si yo había visto a su abuelo por aquí.",
        "A mí no me gusta que dejen abierta la puerta del jardín.",
        "Me dijo que iba a preparar algo para comer con nosotros.",
        "Esta mañana me acordé de lo que dijiste durante la comida.",
    ];

    fn fixture(windows: [&[&str]; 3]) -> String {
        let stamp = |time: usize| format!("00:{:02}:{:02},000", time / 60, time % 60);
        let mut srt = String::new();
        let mut index = 1;
        for (start, cues) in [120, 560, 1_040].into_iter().zip(windows) {
            for (slot, cue) in cues.iter().enumerate() {
                let start = start + slot * 8;
                writeln!(
                    srt,
                    "{index}\n{} --> {}\n{cue}\n",
                    stamp(start),
                    stamp(start + 3)
                )
                .unwrap();
                index += 1;
            }
        }
        srt
    }

    #[test]
    fn ass_dialogue_filter_keeps_timed_text_and_mixed_events() {
        let mut ass = "[Script Info]\nScriptType: v4.00+\n\n[Events]\n\
            Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n"
            .to_owned();
        let drawing = "m 0 0 l 10 20".to_owned() + &" 100.2 -30".repeat(1_000);
        for _ in 0..60 {
            writeln!(
                ass,
                r"Dialogue: 0,0:01:00.00,0:01:01.00,Default,,0,0,0,,{{\p1}}{drawing}{{\p0}}"
            )
            .unwrap();
        }
        let plain = "Dialogue: 0,0:02:00.00,0:02:03.00,Default,,0,0,0,,You can stay, if you want.";
        let mixed = r"Dialogue: 0,0:10:00.00,0:10:03.00,Default,,0,0,0,,{\p1}m 0 0 l 10 20{\p0}We can wait here.";
        let invisible = r"Dialogue: 0,0:11:00.00,0:11:03.00,Default,,0,0,0,,{\fad(100,100)}\N\h";
        writeln!(ass, "{plain}\n{mixed}\n{invisible}").unwrap();
        assert!(ass.len() > MAX_BYTES);
        let filtered = ass_dialogue_events(&ass).unwrap();
        let events = filtered
            .lines()
            .filter(|line| line.starts_with("Dialogue:"))
            .collect::<Vec<_>>();
        assert_eq!(
            events,
            [
                plain,
                r"Dialogue: 0,0:10:00.00,0:10:03.00,Default,,0,0,0,,{\p1}{\p0}We can wait here."
            ]
        );
        for visible in [
            r"{\pbo2}You can stay here.",
            r"{\t(0,200,\p1\an8)}m 0 0 l 10 20",
            r"{\p1\r}m 0 0 l 10 20",
        ] {
            assert_eq!(remove_ass_drawings(visible).as_deref(), Some(visible));
        }
        assert!(ass_dialogue_events("[Events]\nFormat: Text, End\n").is_err());
    }

    #[test]
    fn full_english_dialogue_needs_content_and_coverage_in_each_third() {
        assert!(has_english_dialogue(&fixture([ENGLISH; 3]), 1_440.0));
        assert!(has_english_dialogue(
            &fixture([ENGLISH, ENGLISH, &ENGLISH[..3]]),
            1_440.0,
        ));
        assert!(!has_english_dialogue(
            &fixture([ENGLISH, &ENGLISH[..3], &ENGLISH[..3]]),
            1_440.0,
        ));
        assert!(!has_english_dialogue(&fixture([SPANISH; 3]), 1_440.0));
        assert!(!has_english_dialogue(
            &fixture([ENGLISH, SPANISH, ENGLISH]),
            1_440.0,
        ));
        assert!(!has_english_dialogue(
            &fixture([ENGLISH, ENGLISH, &ENGLISH[..2]]),
            1_440.0,
        ));
    }

    #[test]
    fn empty_repeated_songs_and_english_signs_cannot_qualify() {
        let signs = ["<i>Emergency exit</i>", "You must be this tall to enter"];
        let repeated = ["You must be this tall to enter the station"; 12];
        assert!(!has_english_dialogue("", 1_440.0));
        assert!(!has_english_dialogue(&fixture([&signs; 3]), 1_440.0));
        assert!(!has_english_dialogue(&fixture([&repeated; 3]), 1_440.0));
        let songs: Vec<_> = ENGLISH.iter().map(|line| format!("♪ {line} ♪")).collect();
        let songs: Vec<_> = songs.iter().map(String::as_str).collect();
        assert!(!has_english_dialogue(&fixture([&songs; 3]), 1_440.0));
    }

    #[test]
    fn wolf_pack_pattern_only_selects_the_unlabelled_unforced_text_track() {
        let raw = serde_json::json!({"format": {"duration": "1440"}, "streams": [
            {"index": 0, "codec_type": "video", "codec_name": "hevc"},
            {"index": 1, "codec_type": "subtitle", "codec_name": "ass", "tags": {"title": "Styled"}, "disposition": {"forced": 1}},
            {"index": 2, "codec_type": "subtitle", "codec_name": "ass", "tags": {"title": "Unstyled"}},
            {"index": 3, "codec_type": "subtitle", "codec_name": "ass", "tags": {"language": "eng", "title": "Signs"}},
            {"index": 4, "codec_type": "subtitle", "codec_name": "hdmv_pgs_subtitle", "tags": {"language": "und"}},
            {"index": 5, "codec_type": "subtitle", "codec_name": "subrip", "tags": {"language": "mul"}}
        ]});
        let identity = FileIdentity {
            size: 1,
            mtime_ns: "1".into(),
            device: None,
            inode: None,
        };
        let info = crate::services::media_info::parse_probe_json(&raw.to_string(), identity, false)
            .unwrap();
        let indices: Vec<_> = info
            .subtitles
            .iter()
            .filter(|stream| unlabelled(stream))
            .filter_map(text_stream_index)
            .collect();
        assert_eq!(indices, [2]);
        assert!(
            !crate::services::media_info::evaluate_subtitle_requirements(
                &info,
                &["en".into()],
                "all"
            )
            .satisfied
        );
    }

    #[tokio::test]
    async fn ffmpeg_imports_synthetic_pack_dialogue_as_a_sidecar_when_available() {
        // Fixture generation is optional on hosts without FFmpeg. The
        // deterministic language and track-selection tests always run.
        if !Command::new("ffmpeg")
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .is_ok_and(|status| status.success())
        {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("Example - 01.mkv");
        let english = temp.path().join("dialogue.srt");
        let signs = temp.path().join("signs.srt");
        tokio::fs::write(&english, fixture([ENGLISH; 3]))
            .await
            .unwrap();
        tokio::fs::write(&signs, fixture([&["Emergency exit"]; 3]))
            .await
            .unwrap();
        assert!(
            Command::new("ffmpeg")
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=s=960x720:r=1/15:d=1440",
                    "-i"
                ])
                .arg(&english)
                .arg("-i")
                .arg(&signs)
                .args([
                    "-map",
                    "0:v",
                    "-map",
                    "1:s",
                    "-map",
                    "2:s",
                    "-c:v",
                    "mpeg4",
                    "-threads",
                    "1",
                    "-c:s",
                    "srt",
                    "-metadata:s:s:0",
                    "language=und",
                    "-metadata:s:s:1",
                    "language=eng",
                    "-metadata:s:s:1",
                    "title=Signs"
                ])
                .arg(&source)
                .status()
                .await
                .unwrap()
                .success()
        );
        let source = tokio::fs::canonicalize(source).await.unwrap();
        let identity =
            FileIdentity::from_metadata(&tokio::fs::metadata(&source).await.unwrap()).unwrap();
        // Supply the known container metadata on hosts without ffprobe.
        let probe = serde_json::json!({"format":{"duration":"1440"},"streams":[
            {"index":0,"codec_type":"video","codec_name":"mpeg4","width":960,"height":720},
            {"index":1,"codec_type":"subtitle","codec_name":"subrip","tags":{"language":"und"}},
            {"index":2,"codec_type":"subtitle","codec_name":"subrip","tags":{"language":"eng","title":"Signs"}}
        ]});
        let db = crate::test_support::in_memory_pool().await;
        crate::models::media_probe_cache::upsert_identified(
            &db,
            source.to_str().unwrap(),
            &identity.cache_key(),
            identity.size as i64,
            &probe.to_string(),
        )
        .await;
        let cfg = crate::models::config::Config {
            media_requirements_enabled: true,
            minimum_resolution: "720".into(),
            target_resolution: "1080".into(),
            minimum_subtitle_check: true,
            required_subtitle_languages: "en".into(),
            ..Default::default()
        };
        let dest = temp.path().join("library").join("Example S01E01.mkv");
        super::super::import_required(
            &db,
            &cfg,
            "hardlink",
            &source,
            &dest,
            &[],
            1,
            "Example",
            &[],
            None,
            1,
            false,
        )
        .await
        .unwrap();
        let dialogue = tokio::fs::read_to_string(dest.with_extension("en.srt"))
            .await
            .unwrap();
        assert!(has_english_dialogue(&dialogue, 1_440.0));
        assert_eq!(
            FileIdentity::from_metadata(&tokio::fs::metadata(&source).await.unwrap()).unwrap(),
            identity
        );
        assert_eq!(
            FileIdentity::from_metadata(&tokio::fs::metadata(&dest).await.unwrap()).unwrap(),
            identity
        );
        assert!(!source.with_extension("en.srt").exists());
    }
}
