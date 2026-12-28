//! Offline evidence for mislabeled dialogue. Never alter the client file, cached
//! source facts, seeding verdict or language policy. Only a separate, re-probed
//! Matroska copy can satisfy the ordinary import gates.
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use tokio::process::Command;

use crate::models::config::{self, Config};
use crate::models::{
    grabbed_torrents::{self, GrabbedTorrent},
    library_activity,
    series::Series,
};
use crate::services::download_client::{DownloadClient, DownloadFile};
use crate::services::{
    language_preferences,
    media_info::{self, FileIdentity, MediaInfo},
    media_requirements::Policy,
};

const DETECTOR: &str = include_str!("../../../contrib/audio-language/detect.py");
pub(super) const HOLD: &str = "Import protection: audio language review. ";
pub(super) const UNCERTAIN: &str = "Could not verify the same dialogue language in three separate samples. Review the retained audio.";
pub(super) const TIMEOUT: &str =
    "The audio check timed out. The original file is retained for review.";
pub(super) const EXECUTION: &str = "The audio detector could not finish reading or processing the file. The original is retained for review.";
pub(super) const UNAVAILABLE: &str = "The audio detector is unavailable or returned invalid data. Check the offline model and media tools.";
pub(super) const INELIGIBLE: &str = "The file does not qualify for an audio tag correction. Normal recovery can try another source.";
pub(super) const MISMATCH: &str = "The retained dialogue does not match the required audio. Automatic search can try another source.";

pub(super) fn model_dir() -> Option<PathBuf> {
    #[cfg(test)]
    if MOCK.try_with(|_| ()).is_ok() {
        return Some(PathBuf::from("/fixture"));
    }
    std::env::var_os("RYOKAN_AUDIO_MODEL_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Sample {
    start: f64,
    speech: f64,
    language: String,
    score: f64,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct Evidence {
    #[serde(skip)]
    source: PathBuf,
    pub(super) identity: FileIdentity,
    stream: u32,
    subtitle: u32,
    declared: Option<String>,
    detected: String,
    samples: [Sample; 3],
    #[serde(skip_serializing_if = "Option::is_none")]
    retried_after: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    confirmed_hold: Option<i64>,
    #[serde(skip)]
    policy: Policy,
}

fn tag(language: &str) -> Option<&'static str> {
    Some(match language {
        "ja" => "jpn",
        "en" => "eng",
        "de" => "deu",
        "zh" => "zho",
        "es" => "spa",
        "fr" => "fra",
        "it" => "ita",
        "pt" => "por",
        "ko" => "kor",
        "ru" => "rus",
        "ar" => "ara",
        "pl" => "pol",
        _ => return None,
    })
}

fn candidate(info: &MediaInfo, policy: &Policy) -> Option<(u32, u32, f64)> {
    let [audio] = info.audio.as_slice() else {
        return None;
    };
    let duration = info.duration_seconds?;
    if !policy.enabled
        || policy.required_audio_languages.is_empty()
        || !policy.minimum_subtitle_check
        || policy.required_languages.is_empty()
        || policy.required_audio_languages.len() > 1 && policy.audio_language_match != "any"
        || !info
            .container
            .as_deref()?
            .split(',')
            .any(|f| f == "matroska")
        || info.video.len() != 1
        || audio.commentary
        || audio.audio_description
        || audio.forced
        || audio.channels.is_none_or(|n| n == 0)
        || !(54.0..=14400.0).contains(&duration)
        || policy.observe(info).audio_satisfied
    {
        return None;
    }
    // Require a genuine timed text track for sampling and preflight all the
    // other minimums before spending CPU on a suspect language declaration.
    let mut other = policy.clone();
    other.required_audio_languages.clear();
    other.validate_minimum(info).ok()?;
    let subtitle = info.subtitles.iter().find(|s| {
        s.valid
            && !s.external
            && !s.forced
            && !s.signs_only
            && matches!(s.codec.as_str(), "subrip" | "ass" | "ssa" | "webvtt")
            && policy
                .required_languages
                .iter()
                .any(|r| s.language.is_some() && media_info::normalize_language(r) == s.language)
    })?;
    Some((audio.index, subtitle.index?, duration))
}

fn consensus(samples: &[Sample; 3], duration: f64) -> Result<&str, &'static str> {
    let first = &samples[0].language;
    if tag(first).is_none()
        || samples.iter().any(|s| {
            s.language != *first
                || !(0.95..=1.0).contains(&s.score)
                || !(4.0..=18.0).contains(&s.speech)
                || !(0.0..=duration - 18.0).contains(&s.start)
        })
        || samples
            .windows(2)
            .any(|p| p[1].start - p[0].start < 18.0_f64.max(duration / 8.0))
        || samples[2].start - samples[0].start + 18.0 < duration / 2.0
    {
        return Err(UNCERTAIN);
    }
    Ok(first)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    Timeout,
    Execution,
    Unavailable,
    Uncertain,
}

impl Failure {
    fn reason(self) -> &'static str {
        match self {
            Self::Timeout => TIMEOUT,
            Self::Execution => EXECUTION,
            Self::Unavailable => UNAVAILABLE,
            Self::Uncertain => UNCERTAIN,
        }
    }

    fn from_exit(code: Option<i32>) -> Self {
        match code {
            Some(75) => Self::Timeout,
            Some(74) | None => Self::Execution,
            Some(65) => Self::Uncertain,
            _ => Self::Unavailable,
        }
    }
}

async fn detect(
    root: &Path,
    path: &Path,
    audio: u32,
    subtitle: u32,
    duration: f64,
    retry: bool,
) -> Result<[Sample; 3], Failure> {
    #[cfg(test)]
    if let Ok(result) = MOCK.try_with(|results| {
        let mut results = results.borrow_mut();
        if results.len() > 1 {
            results.remove(0)
        } else {
            results[0].clone()
        }
    }) {
        return result;
    }
    let mut child = Command::new("python3");
    child
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", "/nonexistent")
        .env("RYOKAN_AUDIO_RETRY", if retry { "1" } else { "0" })
        .args(["-I", "-B", "-c", DETECTOR])
        .arg(root)
        .arg(path)
        .arg(audio.to_string())
        .arg(subtitle.to_string())
        .arg(duration.to_string())
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let output = child.output().await.map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied => Failure::Unavailable,
        _ => Failure::Execution,
    })?;
    if !output.status.success() {
        return Err(Failure::from_exit(output.status.code()));
    }
    if output.stdout.len() > 2048 {
        return Err(Failure::Unavailable);
    }
    serde_json::from_slice(&output.stdout).map_err(|_| Failure::Unavailable)
}

async fn unchanged(path: &Path, expected: &FileIdentity) -> Result<(), &'static str> {
    let stat = tokio::fs::symlink_metadata(path)
        .await
        .map_err(|_| UNCERTAIN)?;
    if !stat.is_file() || FileIdentity::from_metadata(&stat).ok().as_ref() != Some(expected) {
        return Err("The inspected audio file changed.");
    }
    Ok(())
}

pub(super) async fn verify(
    root: &Path,
    source: &Path,
    info: &MediaInfo,
    cfg: &Config,
    legacy_hold: Option<i64>,
) -> Result<Option<Evidence>, &'static str> {
    let policy = Policy::from_config(cfg);
    let Some((stream, subtitle, duration)) = candidate(info, &policy) else {
        return Ok(None);
    };
    let source = tokio::fs::canonicalize(source)
        .await
        .map_err(|_| UNCERTAIN)?;
    // Keep the original overall wall-clock budget, including any retry or
    // confirmation. Never re-sample a low score to get a more favorable result.
    let mut retried_after = None;
    let mut confirmation: Option<[Sample; 3]> = None;
    let samples = tokio::time::timeout(Duration::from_secs(100), async {
        loop {
            unchanged(&source, &info.identity).await?;
            let retry = retried_after.is_some();
            let result = detect(root, &source, stream, subtitle, duration, retry).await;
            unchanged(&source, &info.identity).await?;
            let samples = match result {
                Ok(samples) => samples,
                Err(failure @ (Failure::Timeout | Failure::Execution)) if !retry => {
                    tracing::warn!(
                        ?failure,
                        "Retrying the offline audio check once on the same file"
                    );
                    retried_after = Some(match failure {
                        Failure::Timeout => "timeout",
                        _ => "execution",
                    });
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
                Err(failure) => return Err(failure.reason()),
            };
            consensus(&samples, duration)?;
            // Old releases grouped runtime errors and inconclusive speech
            // together. Require reproducibility on the exact same windows.
            if legacy_hold.is_some() {
                let Some(first) = &confirmation else {
                    confirmation = Some(samples);
                    continue;
                };
                if !first.iter().zip(&samples).all(|(a, b)| {
                    a.start == b.start && a.speech == b.speech && a.language == b.language
                }) {
                    return Err(UNCERTAIN);
                }
            }
            return Ok(samples);
        }
    })
    .await
    .map_err(|_| TIMEOUT)??;
    let detected = samples[0].language.clone();
    if !policy
        .required_audio_languages
        .iter()
        .any(|l| media_info::normalize_language(l).as_ref() == Some(&detected))
    {
        return Err(MISMATCH);
    }
    Ok(Some(Evidence {
        source,
        identity: info.identity.clone(),
        stream,
        subtitle,
        declared: info.audio[0].language.clone(),
        detected,
        samples,
        retried_after,
        confirmed_hold: legacy_hold,
        policy,
    }))
}

fn ffmpeg(input: &Path) -> Command {
    let mut c = Command::new("ffmpeg");
    c.args([
        "-nostdin",
        "-v",
        "error",
        "-xerror",
        "-n",
        "-max_alloc",
        "67108864",
        "-protocol_whitelist",
        "file,pipe",
        "-f",
        "matroska",
        "-i",
    ])
    .arg(input)
    .args(["-map", "0", "-c", "copy"])
    .stdin(Stdio::null())
    .stderr(Stdio::null())
    .kill_on_drop(true);
    c
}

const STAGING: &str = "The audio label could not be corrected and verified safely.";
async fn payload(path: &Path) -> Result<Vec<u8>, &'static str> {
    let result = ffmpeg(path)
        .args(["-f", "streamhash", "-hash", "sha256", "pipe:1"])
        .output()
        .await
        .map_err(|_| STAGING)?;
    if !result.status.success() || result.stdout.is_empty() {
        return Err(STAGING);
    }
    Ok(result.stdout)
}

/// A correction can take longer than an ordinary file operation. Bind it
/// to the caller's original attempt, native selection and destination.
pub(super) struct Import<'a> {
    pub grab: &'a GrabbedTorrent,
    pub completed: Option<&'a str>,
    pub client: &'a dyn DownloadClient,
    pub files: &'a [DownloadFile],
    pub series: &'a Series,
    pub folder: &'a str,
    pub episode: i32,
}

impl Import<'_> {
    fn key(&self, completed: &str) -> String {
        format!(
            "audio-check:{}:{}:{completed}:{}:{}",
            self.grab.id, self.grab.grabbed_at, self.series.id, self.episode
        )
    }

    pub(super) async fn screen(
        &self,
        db: &SqlitePool,
        cfg: &Config,
        source: &Path,
    ) -> Result<Option<Evidence>, String> {
        let (Some(root), Some(completed)) = (model_dir(), self.completed) else {
            return Ok(None);
        };
        let info = media_info::inspect_with_sidecars(db, source, &[], None, 1)
            .await
            .map_err(|e| format!("Subtitle requirement: {e}"))?;
        if candidate(&info, &Policy::from_config(cfg)).is_none() {
            return Ok(None);
        }
        // A pending grab can be revisited every minute. Never repeatedly
        // run inference for the same unresolved attempt, even after restart.
        let prior: Option<(String, String)> =
            sqlx::query_as("SELECT action,reason FROM library_activity WHERE operation_key=?")
                .bind(self.key(completed))
                .fetch_optional(db)
                .await
                .map_err(|_| format!("{HOLD}{UNCERTAIN}"))?;
        if let Some((action, reason)) = prior {
            return if action == "Checked" {
                Ok(None)
            } else {
                Err(reason)
            };
        }
        match verify(&root, source, &info, cfg, None).await {
            Ok(found) => Ok(found),
            Err(MISMATCH) => {
                self.record(db, "Checked", MISMATCH).await;
                Ok(None)
            }
            Err(reason) => Err(format!("{HOLD}{reason}")),
        }
    }

    pub(super) async fn record(&self, db: &SqlitePool, action: &str, reason: &str) {
        let Some(completed) = self.completed else {
            return;
        };
        let mut event = library_activity::Event::new(
            self.key(completed),
            action,
            Some(self.series.id),
            &self.series.title,
            reason,
        );
        event.grab_id = Some(self.grab.id);
        event.detail =
            serde_json::json!({"episodes":[self.episode],"release":self.grab.torrent_name})
                .to_string();
        library_activity::append(db, event).await;
    }

    async fn still_current(&self, db: &SqlitePool, cfg: &Config) -> Result<(), &'static str> {
        const CHANGED: &str =
            "The download, episode or destination changed during audio verification.";
        let files = self
            .client
            .get_files(&self.grab.hash)
            .await
            .map_err(|_| CHANGED)?;
        fn selection(f: &DownloadFile) -> (&str, i64, bool) {
            (&f.name, f.size, f.wanted)
        }
        if !files
            .iter()
            .map(selection)
            .eq(self.files.iter().map(selection))
            || super::ready_wanted_video_indices(&files).is_err()
            || !crate::services::media::valid_library_location(
                Path::new(&cfg.media_root),
                self.folder,
            )
        {
            return Err(CHANGED);
        }
        if let Some(completed) = self.completed
            && !grabbed_torrents::pending_requirements_attempt_is_current(db, self.grab, completed)
                .await
                .map_err(|_| CHANGED)?
        {
            return Err(CHANGED);
        }
        let current: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM series s JOIN grabbed_torrents g ON g.id=?
             WHERE s.id=? AND s.anilist_id=? AND s.folder_name=? AND g.download_client_id IS ?
               AND g.client_removed_at IS NULL AND g.replaced_by_grab_id IS NULL
               AND NOT EXISTS(SELECT 1 FROM episode_quality_tags t WHERE t.series_id=s.id AND t.episode_number=?
                     AND (t.manual_override=1 OR t.state='completed')))"
        )
        .bind(self.grab.id)
        .bind(self.series.id)
        .bind(self.series.anilist_id)
        .bind(&self.series.folder_name)
        .bind(self.grab.download_client_id)
        .bind(self.episode)
        .fetch_one(db)
        .await
        .map_err(|_| CHANGED)?;
        current.then_some(()).ok_or(CHANGED)
    }
}

pub(super) struct Staged {
    _dir: tempfile::TempDir,
    pub path: PathBuf,
    pub identity: FileIdentity,
    pub evidence: Evidence,
}

impl Evidence {
    pub(super) fn explanation(&self) -> String {
        let prior = language_preferences::summary(
            self.declared.as_deref().unwrap_or_default(),
            "any",
            "unknown",
        );
        let language = language_preferences::summary(&self.detected, "any", "");
        format!(
            "Three speech samples agreed on {language}. Corrected the {prior} audio label on the library copy and preserved the original download."
        )
    }

    pub(super) async fn stage(
        self,
        db: &SqlitePool,
        cfg: &Config,
        source: &Path,
        dest: &Path,
    ) -> Result<Staged, &'static str> {
        if self.policy != Policy::from_config(cfg)
            || tokio::fs::canonicalize(source).await.ok().as_ref() != Some(&self.source)
        {
            return Err("Audio source or requirements changed.");
        }
        unchanged(&self.source, &self.identity).await?;
        let parent = dest.parent().ok_or(STAGING)?;
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|_| STAGING)?;
        let dir = tempfile::Builder::new()
            .prefix(".ryokan-audio-")
            .tempdir_in(parent)
            .map_err(|_| STAGING)?;
        let path = dir.path().join("corrected.ryokan-new");
        let before = media_info::inspect_with_sidecars(db, &self.source, &[], None, 1)
            .await
            .map_err(|_| STAGING)?;
        let (audio, subtitle, duration) = candidate(&before, &self.policy).ok_or(STAGING)?;
        if (audio, subtitle) != (self.stream, self.subtitle) || before.identity != self.identity {
            return Err(STAGING);
        }
        let copy = async {
            let status = ffmpeg(&self.source)
                .args([
                    "-map_metadata",
                    "0",
                    "-map_chapters",
                    "0",
                    "-metadata:s:a:0",
                ])
                .arg(format!("language={}", tag(&self.detected).ok_or(STAGING)?))
                .args(["-f", "matroska"])
                .arg(&path)
                .status()
                .await
                .map_err(|_| STAGING)?;
            if !status.success() || payload(&self.source).await? != payload(&path).await? {
                return Err(STAGING);
            }
            Ok(())
        };
        tokio::time::timeout(Duration::from_secs(180), copy)
            .await
            .map_err(|_| STAGING)??;
        unchanged(&self.source, &self.identity).await?;
        let after = media_info::inspect_with_sidecars(db, &path, &[], None, 1)
            .await
            .map_err(|_| STAGING)?;
        if after.audio.len() != 1
            || after.audio[0].language.as_ref() != Some(&self.detected)
            || after.audio[0].index != self.stream
            || after.video.len() != 1
            || after.subtitles.len() != before.subtitles.len()
            || after
                .duration_seconds
                .is_none_or(|d| (duration - d).abs() > 0.25)
            || self.policy.validate_minimum(&after).is_err()
        {
            return Err(STAGING);
        }
        Ok(Staged {
            _dir: dir,
            path,
            identity: after.identity,
            evidence: self,
        })
    }
}

impl Staged {
    pub(super) async fn recheck(
        &self,
        db: &SqlitePool,
        guard: &Import<'_>,
        original: &Config,
        source: &Path,
        landing: &Path,
    ) -> Result<(), String> {
        guard.still_current(db, original).await?;
        let cfg = config::get_config(db)
            .await
            .map_err(|_| STAGING)?
            .ok_or(STAGING)?;
        let current = language_preferences::effective_config(db, &cfg, guard.series.id).await?;
        if current.media_root != original.media_root
            || !current.post_processing_enabled
            || !matches!(current.post_processing_mode.as_str(), "copy" | "hardlink")
            || Policy::from_config(&current) != self.evidence.policy
            || tokio::fs::canonicalize(source).await.ok().as_ref() != Some(&self.evidence.source)
        {
            return Err("Audio source or requirements changed during import.".into());
        }
        unchanged(&self.evidence.source, &self.evidence.identity).await?;
        unchanged(landing, &self.identity).await?;
        Ok(())
    }
}

#[cfg(test)]
tokio::task_local! {
    static MOCK: std::cell::RefCell<Vec<Result<[Sample; 3], Failure>>>;
}

#[cfg(test)]
pub(super) async fn simulate<T>(language: Option<&str>, action: impl Future<Output = T>) -> T {
    simulate_checks(&[language.ok_or(UNCERTAIN)], Box::pin(action)).await
}

#[cfg(test)]
pub(super) async fn simulate_checks<T>(
    checks: &[Result<&str, &str>],
    action: impl Future<Output = T>,
) -> T {
    let results = checks
        .iter()
        .map(|check| match *check {
            Ok(l) => Ok([80., 500., 1000.].map(|start| Sample {
                start,
                speech: 10.,
                language: l.into(),
                score: 0.99,
            })),
            Err(TIMEOUT) => Err(Failure::Timeout),
            Err(EXECUTION) => Err(Failure::Execution),
            Err(UNCERTAIN) => Err(Failure::Uncertain),
            _ => Err(Failure::Unavailable),
        })
        .collect();
    MOCK.scope(std::cell::RefCell::new(results), Box::pin(action))
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_single_suspect_dialogue_track_is_eligible() {
        let mut policy = Policy::from_config(&Config {
            media_requirements_enabled: true,
            required_audio_languages: "ja".into(),
            required_subtitle_languages: "en".into(),
            minimum_subtitle_check: true,
            ..Default::default()
        });
        let info = media_info::parse_probe_json(
            &serde_json::json!({"format":{"format_name":"matroska,webm","duration":"360.1"},
            "streams":[
                {"index":0,"codec_type":"video","codec_name":"h264","width":1920,"height":1080},
                {"index":1,"codec_type":"audio","codec_name":"aac","channels":2,"tags":{"language":"zho"}},
                {"index":2,"codec_type":"subtitle","codec_name":"subrip","tags":{"language":"eng"}}
            ]}).to_string(),
            FileIdentity{size:1,mtime_ns:"1".into(),device:None,inode:None},true
        ).unwrap();
        assert_eq!(candidate(&info, &policy), Some((1, 2, 360.1)));
        for change in [
            "audio",
            "commentary",
            "description",
            "forced",
            "signs",
            "multiple",
            "missing",
            "external",
        ] {
            let mut other = info.clone();
            match change {
                "audio" => other.audio[0].language = Some("ja".into()),
                "commentary" => other.audio[0].commentary = true,
                "description" => other.audio[0].audio_description = true,
                "forced" => other.subtitles[0].forced = true,
                "signs" => other.subtitles[0].signs_only = true,
                "multiple" => other.audio.push(info.audio[0].clone()),
                "missing" => other.subtitles.clear(),
                "external" => other.subtitles[0].external = true,
                _ => unreachable!(),
            }
            assert!(candidate(&other, &policy).is_none(), "{change}");
        }
        policy.required_audio_languages.push("de".into());
        policy.audio_language_match = "all".into();
        assert!(candidate(&info, &policy).is_none());
        policy.audio_language_match = "any".into();
        assert!(candidate(&info, &policy).is_some());
        policy.enabled = false;
        assert!(candidate(&info, &policy).is_none());
    }

    #[test]
    fn speech_consensus_is_unanimous_and_spread_out() {
        let good = [20.0, 170.0, 280.0].map(|start| Sample {
            start,
            speech: 7.,
            language: "ja".into(),
            score: 0.98,
        });
        assert_eq!(consensus(&good, 360.), Ok("ja"));
        for bad in [
            Sample {
                language: "zh".into(),
                ..good[1].clone()
            },
            Sample {
                start: 22.,
                ..good[1].clone()
            },
            Sample {
                start: 350.,
                ..good[1].clone()
            },
            Sample {
                speech: 3.9,
                ..good[1].clone()
            },
            Sample {
                score: 0.9499,
                ..good[1].clone()
            },
            Sample {
                score: f64::NAN,
                ..good[1].clone()
            },
        ] {
            let mut cases = good.clone();
            cases[1] = bad;
            assert_eq!(consensus(&cases, 360.), Err(UNCERTAIN));
        }
        assert_eq!(consensus(&good, 720.), Err(UNCERTAIN));
        for (code, _) in language_preferences::CHOICES {
            assert_eq!(
                media_info::normalize_language(tag(code).unwrap()).as_deref(),
                Some(*code)
            );
        }
    }
}
