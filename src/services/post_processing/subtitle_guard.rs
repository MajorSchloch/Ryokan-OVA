//! Required subtitle import transaction. New subtitle files and rollback
//! copies live outside recycle's `<old stem>.` companion sweep.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use sqlx::SqlitePool;
use tempfile::TempDir;

use crate::models::config::Config;
use crate::services::jellyfin::replacement::{self, Replacement};
use crate::services::jellyfin_view::retirements;
use crate::services::media::EpisodeSpan;
use crate::services::media_info::{self, FileIdentity};
use crate::services::recycle;

use super::{audio_language, do_file_op, extras};

mod publish;
pub(super) use publish::completed_files;
pub(super) mod unlabelled;

/// A readable source that cannot meet the configured content rules gets this
/// tag, including absent required language declarations. Probe, configuration,
/// staging and rollback errors remain reviewable import failures.
const CONTENT_REJECTION_PREFIX: &str = "Media rejected: ";
const UNLABELLED_HOLD_PREFIX: &str = "Import protection: unlabelled English subtitle review: ";

pub(crate) fn is_content_rejection(reason: &str) -> bool {
    reason.starts_with(CONTENT_REJECTION_PREFIX)
}

pub(super) fn is_unlabelled_hold(reason: &str) -> bool {
    reason.starts_with(UNLABELLED_HOLD_PREFIX)
}

pub(super) fn timeout_reason() -> String {
    format!("{UNLABELLED_HOLD_PREFIX}{}.", unlabelled::TIMEOUT)
}

pub(super) fn is_target_audio_rejection(reason: &str) -> bool {
    reason
        .strip_prefix(CONTENT_REJECTION_PREFIX)
        .is_some_and(|reason| reason == crate::services::media_requirements::TARGET_AUDIO_REJECTION)
}

pub(crate) struct RequiredSubtitleImport {
    dir: Option<TempDir>,
    source: PathBuf,
    source_identity: FileIdentity,
    observed_source: Option<crate::services::media_requirements::Observed>,
    dest_video: PathBuf,
    sidecars: Vec<(PathBuf, PathBuf)>,
    source_sidecars: Vec<(PathBuf, FileIdentity)>,
    backups: Vec<(PathBuf, PathBuf)>,
    installed: Vec<PathBuf>,
}

pub(super) enum EditionReview<'a> {
    None,
    Capture(&'a mut Option<EditionEvidence>),
    Confirm(&'a crate::models::edition_review::Review),
    PackMovie {
        current_identity: &'a str,
        allow_equal: bool,
    },
    PackBackfill(Option<&'a super::subtitle_retry::Verified>),
}

pub(super) struct EditionEvidence {
    pub(super) reason: String,
    pub(super) source_identity: String,
    pub(super) current_identity: String,
}

pub(crate) fn required_languages(cfg: &Config) -> Vec<String> {
    cfg.required_subtitle_languages
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

pub(crate) fn required(cfg: &Config) -> bool {
    cfg.media_requirements_enabled
        || !required_languages(cfg).is_empty()
        || !cfg.required_audio_languages.trim().is_empty()
}

/// Preflight the actual video and the exact sidecars the importer will
/// name. Required sidecars travel even when optional extra import is off.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn prepare(
    db: &SqlitePool,
    cfg: &Config,
    source: &Path,
    dest_video: &Path,
    candidates: &[PathBuf],
    span: Option<EpisodeSpan>,
    videos_in_download: usize,
    rejected_identity: &mut Option<FileIdentity>,
) -> Result<Option<RequiredSubtitleImport>, String> {
    prepare_with_retry(
        db,
        cfg,
        source,
        dest_video,
        candidates,
        span,
        videos_in_download,
        rejected_identity,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn prepare_with_retry(
    db: &SqlitePool,
    cfg: &Config,
    source: &Path,
    dest_video: &Path,
    candidates: &[PathBuf],
    span: Option<EpisodeSpan>,
    videos_in_download: usize,
    rejected_identity: &mut Option<FileIdentity>,
    retry: Option<&super::subtitle_retry::Verified>,
) -> Result<Option<RequiredSubtitleImport>, String> {
    *rejected_identity = None;
    if !self::required(cfg) {
        return Ok(None);
    }
    let policy = crate::services::media_requirements::Policy::from_config(cfg);
    let enforce_subtitles = !policy.enabled || policy.minimum_subtitle_check;
    let required = if enforce_subtitles || policy.target_subtitle_check {
        required_languages(cfg)
    } else {
        Vec::new()
    };
    let info = media_info::inspect_with_sidecars(db, source, candidates, span, videos_in_download)
        .await
        .map_err(|e| format!("Subtitle requirement: {e}"))?;
    let mut reject_minimum = |reason: &str| {
        // An undeclared audio language permits a retry even if another check
        // also fails. Only record a definite failure for later source review.
        let uncertain_audio = !policy.required_audio_languages.is_empty()
            && info.audio.iter().any(|stream| stream.language.is_none())
            && !media_info::evaluate_audio_requirements(
                &info,
                &policy.required_audio_languages,
                &policy.audio_language_match,
            )
            .satisfied;
        if !uncertain_audio && policy.minimum_failure_is_content_rejection(&info) {
            *rejected_identity = Some(info.identity.clone());
        }
        if policy.minimum_failure_allows_retry(&info) {
            format!("{CONTENT_REJECTION_PREFIX}{reason}")
        } else {
            reason.to_string()
        }
    };
    let minimum_failure = policy.validate_minimum(&info).err();
    if let Some(reason) = minimum_failure.as_deref()
        && reason != crate::services::media_requirements::MINIMUM_SUBTITLE_REJECTION
    {
        return Err(reject_minimum(reason));
    }
    let verdict =
        media_info::evaluate_subtitle_requirements(&info, &required, &cfg.subtitle_language_match);
    let needs_dialogue = !verdict.satisfied
        && verdict.missing_languages.iter().any(|lang| lang == "en")
        && (verdict.match_mode == "any" || verdict.missing_languages.len() == 1);
    let recovered = if let Some(retry) = retry {
        if !needs_dialogue || !enforce_subtitles || !policy.enabled {
            return Err("The subtitle requirements or available tracks changed.".into());
        }
        Some(retry.dialogue_for(source, &info.identity).await?)
    } else if needs_dialogue {
        match unlabelled::verify(source, &info, false).await {
            Ok(result) => result,
            Err(reason) if enforce_subtitles => {
                return Err(format!("{UNLABELLED_HOLD_PREFIX}{reason}."));
            }
            Err(reason) => {
                tracing::debug!(
                    reason,
                    "Could not verify an unlabelled English subtitle target"
                );
                None
            }
        }
    } else {
        None
    };
    if let Some(reason) = minimum_failure.as_deref().filter(|_| recovered.is_none()) {
        return Err(reject_minimum(reason));
    }
    if enforce_subtitles && !verdict.satisfied && recovered.is_none() {
        return Err(format!(
            "Subtitle requirement: {}",
            verdict.reasons.join("; ")
        ));
    }
    let wanted: BTreeSet<_> = required
        .iter()
        .filter_map(|language| media_info::normalize_language(language))
        .collect();
    let source_sidecar_paths: Vec<PathBuf> = info
        .subtitles
        .iter()
        .filter(|s| s.external && s.valid && !s.forced && !s.signs_only)
        .filter(|s| {
            s.language
                .as_ref()
                .is_some_and(|language| wanted.contains(language))
        })
        .filter_map(|s| s.path.as_ref().map(PathBuf::from))
        .collect();
    let mut source_sidecars = Vec::new();
    for path in &source_sidecar_paths {
        let meta = tokio::fs::metadata(path)
            .await
            .map_err(|e| format!("Subtitle requirement: cannot snapshot subtitle identity: {e}"))?;
        source_sidecars.push((
            path.clone(),
            FileIdentity::from_metadata(&meta).map_err(|e| e.to_string())?,
        ));
    }
    let parent = dest_video
        .parent()
        .ok_or_else(|| "Subtitle requirement: destination has no parent".to_string())?;
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|e| format!("Subtitle requirement: cannot create destination: {e}"))?;
    let parent = parent.to_path_buf();
    let dir = tokio::task::spawn_blocking(move || {
        tempfile::Builder::new()
            .prefix(".ryokan-subtitle-import-")
            .tempdir_in(parent)
    })
    .await
    .map_err(|e| format!("Subtitle requirement: cannot prepare staging: {e}"))?
    .map_err(|e| format!("Subtitle requirement: cannot prepare staging: {e}"))?;
    let staged_video = dir.path().join(dest_video.file_name().unwrap_or_default());
    let mut report = extras::import_subtitles(
        "copy",
        source,
        &staged_video,
        span,
        &source_sidecar_paths,
        videos_in_download,
    )
    .await;
    if !report.errors.is_empty() {
        return Err(format!(
            "Subtitle requirement: cannot stage required subtitle files: {}",
            report.errors.join("; ")
        ));
    }
    if let Some(track) = recovered {
        let mut name = staged_video.file_stem().unwrap_or_default().to_os_string();
        name.push(".en.srt");
        let path = dir.path().join(name);
        if report.imported.contains(&path) {
            return Err(
                "Subtitle requirement: verified English subtitle name is already in use".into(),
            );
        }
        tokio::fs::write(&path, track.srt).await.map_err(|error| {
            format!("Subtitle requirement: cannot stage verified English dialogue: {error}")
        })?;
        tracing::info!(
            stream_index = track.stream_index,
            "Verified English dialogue in an unlabelled subtitle track"
        );
        report.imported.push(path);
    }
    // Stage names can differ after renumbering. This explicit, isolated
    // list belongs only to this video, so single-video fallback is safe.
    let staged = media_info::inspect_with_sidecars(db, source, &report.imported, None, 1)
        .await
        .map_err(|e| format!("Subtitle requirement: {e}"))?;
    if staged.identity != info.identity {
        return Err("Subtitle requirement: source video changed during staging".into());
    }
    let verdict = media_info::evaluate_subtitle_requirements(
        &staged,
        &required,
        &cfg.subtitle_language_match,
    );
    if enforce_subtitles && !verdict.satisfied {
        return Err(format!(
            "Subtitle requirement: required subtitle files could not be imported and verified: {}",
            verdict.reasons.join("; ")
        ));
    }
    for (path, expected) in &source_sidecars {
        let meta = tokio::fs::metadata(path)
            .await
            .map_err(|e| format!("Subtitle requirement: subtitle changed during staging: {e}"))?;
        if FileIdentity::from_metadata(&meta).map_err(|e| e.to_string())? != *expected {
            return Err("Subtitle requirement: subtitle file changed while staging; existing media was kept".to_string());
        }
    }
    let sidecars = report
        .imported
        .into_iter()
        .map(|path| {
            let dest = dest_video.parent().unwrap().join(path.file_name().unwrap());
            (path, dest)
        })
        .collect();
    Ok(Some(RequiredSubtitleImport {
        dir: Some(dir),
        source: source.to_path_buf(),
        source_identity: info.identity,
        observed_source: Some(policy.observe(&staged)),
        dest_video: dest_video.to_path_buf(),
        sidecars,
        source_sidecars,
        backups: Vec::new(),
        installed: Vec::new(),
    }))
}

impl RequiredSubtitleImport {
    // Configurations with no media requirements still need copy-on-move
    // and identity checks. Do not silently turn on ffprobe or a policy.
    async fn without_policy(source: &Path, dest: &Path) -> Result<Self, String> {
        let parent = dest.parent().ok_or("Missing episode directory")?.to_owned();
        let dir = tokio::task::spawn_blocking(move || {
            tempfile::Builder::new()
                .prefix(".ryokan-subtitle-import-")
                .tempdir_in(parent)
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        let meta = tokio::fs::metadata(source)
            .await
            .map_err(|e| e.to_string())?;
        Ok(Self {
            dir: Some(dir),
            source: source.to_owned(),
            source_identity: FileIdentity::from_metadata(&meta).map_err(|e| e.to_string())?,
            observed_source: None,
            dest_video: dest.to_owned(),
            sidecars: Vec::new(),
            source_sidecars: Vec::new(),
            backups: Vec::new(),
            installed: Vec::new(),
        })
    }

    async fn finish_or_warn(&self, db: &SqlitePool, mode: &str) {
        if let Err(reason) = self.finish(mode).await {
            // A source cleanup failure does not undo a valid library file.
            crate::services::logger::warn(
                db,
                crate::models::log::LogCategory::PostProcess,
                "Imported video and required subtitles; source cleanup needs attention",
                &reason,
            )
            .await;
        }
    }

    /// Keep complete old video + sidecars even when recycle is disabled.
    /// A backup failure stops the operation before any old file is touched.
    pub(crate) async fn snapshot(&mut self, old_videos: &[PathBuf]) -> Result<(), String> {
        let old_videos = old_videos.to_vec();
        let mut paths = tokio::task::spawn_blocking(move || {
            let mut paths = BTreeSet::new();
            for video in old_videos {
                paths.extend(recycle::helpers::companions(&video));
                paths.insert(video);
            }
            paths
        })
        .await
        .map_err(|e| format!("Subtitle requirement: cannot prepare rollback copies: {e}"))?;
        for (_, dest) in &self.sidecars {
            match tokio::fs::symlink_metadata(dest).await {
                Ok(meta) if meta.is_file() => {
                    paths.insert(dest.clone());
                }
                Ok(_) => {
                    return Err(format!(
                        "Subtitle requirement: subtitle destination is not a regular file: {}",
                        dest.display()
                    ));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(format!(
                        "Subtitle requirement: cannot check subtitle destination: {e}"
                    ));
                }
            }
        }
        let backup_dir = self.dir.as_ref().unwrap().path().join("old");
        for (index, original) in paths.into_iter().enumerate() {
            let backup = backup_dir.join(index.to_string());
            do_file_op("hardlink", &original, &backup).await
                .map_err(|e| format!("Subtitle requirement: cannot preserve existing media before replacement: {e}"))?;
            self.backups.push((backup, original));
        }
        Ok(())
    }

    /// Required move imports use copy staging so a failed transaction
    /// never consumes the source. Successful copy plus stable source
    /// identity establishes that the inspected bytes were placed.
    pub(crate) async fn check_placement(&self, landing: &Path) -> Result<(), String> {
        let source_meta = tokio::fs::metadata(&self.source)
            .await
            .map_err(|e| format!("Subtitle requirement: source changed during import: {e}"))?;
        if FileIdentity::from_metadata(&source_meta).map_err(|e| e.to_string())?
            != self.source_identity
        {
            return Err("Subtitle requirement: source video changed after inspection; existing media was kept".to_string());
        }
        let placed = tokio::fs::metadata(landing)
            .await
            .map_err(|e| format!("Subtitle requirement: cannot verify placed video: {e}"))?;
        if !placed.is_file() || placed.len() != self.source_identity.size {
            return Err(
                "Subtitle requirement: placed video is incomplete; existing media was kept"
                    .to_string(),
            );
        }
        Ok(())
    }

    async fn commit_sidecars(&mut self, no_replace: bool) -> Result<(), String> {
        for (staged, dest) in &self.sidecars {
            let installed = if no_replace {
                tokio::fs::hard_link(staged, dest).await
            } else {
                tokio::fs::rename(staged, dest).await
            };
            installed.map_err(|e| {
                format!(
                    "Subtitle requirement: cannot install required subtitles at {}: {e}",
                    dest.display()
                )
            })?;
            self.installed.push(dest.clone());
        }
        Ok(())
    }

    /// On any commit failure restore original paths, including companion
    /// files which recycle may already have removed. Keep recovery copies
    /// on disk if even rollback is refused by the filesystem.
    async fn rollback(
        &mut self,
        new_video_installed: bool,
        no_replace: bool,
    ) -> Result<(), String> {
        let mut errors = Vec::new();
        for path in &self.installed {
            if let Err(e) = tokio::fs::remove_file(path).await
                && e.kind() != std::io::ErrorKind::NotFound
            {
                errors.push(format!("cannot remove {}: {e}", path.display()));
            }
        }
        if new_video_installed
            && let Err(e) = tokio::fs::remove_file(&self.dest_video).await
            && e.kind() != std::io::ErrorKind::NotFound
        {
            errors.push(format!("cannot remove replacement video: {e}"));
        }
        for (backup, original) in &self.backups {
            // An outside writer may have recreated the retired pathname.
            // Never replace it with an older snapshot after a repair failed.
            let restored = if no_replace {
                tokio::fs::hard_link(backup, original).await
            } else {
                do_file_op("hardlink", backup, original).await
            };
            if let Err(e) = restored {
                errors.push(format!("cannot restore {}: {e}", original.display()));
            }
        }
        if errors.is_empty() {
            return Ok(());
        }
        let recovery = self.dir.take().unwrap().keep();
        Err(format!(
            "Subtitle import rollback needs recovery from {}: {}",
            recovery.display(),
            errors.join("; ")
        ))
    }

    pub(crate) async fn finish(&self, mode: &str) -> Result<(), String> {
        if mode != "move" {
            return Ok(());
        }
        let mut source_paths = self.source_sidecars.clone();
        source_paths.push((self.source.clone(), self.source_identity.clone()));
        for (path, expected) in source_paths {
            // A re-import whose source already is the final media must
            // never unlink that final copy.
            if path == self.dest_video || self.sidecars.iter().any(|(_, dest)| *dest == path) {
                continue;
            }
            let Ok(meta) = tokio::fs::metadata(&path).await else {
                continue;
            };
            if FileIdentity::from_metadata(&meta).map_err(|e| e.to_string())? == expected {
                tokio::fs::remove_file(&path).await.map_err(|e| {
                    format!(
                        "Imported media is safe, but could not remove source {}: {e}",
                        path.display()
                    )
                })?;
            }
        }
        Ok(())
    }
}

/// Complete a required-subtitle import as one recoverable bundle. No
/// accepted source is consumed and no old client/history is changed until
/// the new video and its verified subtitles are installed together.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn import_required(
    db: &SqlitePool,
    cfg: &Config,
    mode: &str,
    source: &Path,
    dest: &Path,
    old_videos: &[PathBuf],
    series_id: i64,
    series_title: &str,
    candidates: &[PathBuf],
    span: Option<EpisodeSpan>,
    videos_in_download: usize,
    automatic: bool,
) -> Result<(), String> {
    import_slot(
        db,
        cfg,
        mode,
        source,
        dest,
        old_videos,
        series_id,
        series_title,
        candidates,
        span,
        videos_in_download,
        automatic,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn import_slot(
    db: &SqlitePool,
    cfg: &Config,
    mode: &str,
    source: &Path,
    dest: &Path,
    old_videos: &[PathBuf],
    series_id: i64,
    series_title: &str,
    candidates: &[PathBuf],
    span: Option<EpisodeSpan>,
    videos_in_download: usize,
    automatic: bool,
    replacement: Option<&mut Replacement>,
) -> Result<(), String> {
    import_required_with_edition(
        db,
        cfg,
        mode,
        source,
        dest,
        old_videos,
        series_id,
        series_title,
        candidates,
        span,
        videos_in_download,
        automatic,
        EditionReview::None,
        None,
        None,
        &mut None,
        replacement,
    )
    .await
    .map(|_| ())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn import_required_with_edition(
    db: &SqlitePool,
    cfg: &Config,
    mode: &str,
    source: &Path,
    dest: &Path,
    old_videos: &[PathBuf],
    series_id: i64,
    series_title: &str,
    candidates: &[PathBuf],
    span: Option<EpisodeSpan>,
    videos_in_download: usize,
    automatic: bool,
    mut edition: EditionReview<'_>,
    slot: Option<super::content_guard::Slot<'_>>,
    audio: Option<&audio_language::Import<'_>>,
    rejected_identity: &mut Option<FileIdentity>,
    replacement: Option<&mut Replacement>,
) -> Result<Option<audio_language::Evidence>, String> {
    let retry = match &edition {
        EditionReview::PackBackfill(retry) => *retry,
        _ => None,
    };
    let original = prepare_with_retry(
        db,
        cfg,
        source,
        dest,
        candidates,
        span,
        videos_in_download,
        rejected_identity,
        retry.filter(|r| r.audio().is_none()),
    )
    .await;
    // Keep the normal success path to a single inspection. Only a failed
    // minimum check can trigger a speech check on a new download.
    let evidence = match (retry, audio) {
        (Some(retry), _) => retry.audio().cloned(),
        (None, Some(guard)) if original.is_err() => guard.screen(db, cfg, source).await?,
        _ => None,
    };
    let correction = if let Some(evidence) = evidence {
        if !automatic
            || !old_videos.is_empty()
            || !matches!(mode, "hardlink" | "copy")
            || slot.is_none()
            || audio.is_none()
        {
            return Err(format!(
                "{}The episode is no longer an empty slot.",
                audio_language::HOLD
            ));
        }
        Some(
            evidence
                .stage(db, cfg, source, dest)
                .await
                .map_err(|e| format!("{}{e}", audio_language::HOLD))?,
        )
    } else {
        None
    };
    // Verify the exact bytes that will be installed. An audio correction must
    // have its own selectable subtitles and may never borrow a different file.
    let inspected = if let Some(c) = &correction {
        *rejected_identity = None;
        prepare_with_retry(db, cfg, &c.path, dest, &[], span, 1, &mut None, None)
            .await
            .map_err(|e| format!("{}{e}", audio_language::HOLD))?
    } else {
        original?
    };
    let mut transaction = match inspected {
        Some(transaction) => transaction,
        None if replacement.is_some() && !required(cfg) => {
            RequiredSubtitleImport::without_policy(source, dest).await?
        }
        None => return Err("Subtitle requirement: policy is disabled".into()),
    };
    let mut repair = None;
    if automatic && cfg.media_requirements_enabled {
        let after = transaction
            .observed_source
            .as_ref()
            .ok_or("Missing source inspection")?;
        if let Some(slot) = &slot
            && let Some(conflict) = slot
                .inspect(
                    db,
                    cfg,
                    source,
                    correction
                        .as_ref()
                        .map_or(&transaction.source_identity, |c| &c.evidence.identity),
                    after.duration_seconds,
                )
                .await?
        {
            return Err(format!(
                "{CONTENT_REJECTION_PREFIX}{}",
                conflict.explanation()
            ));
        }
        let policy = crate::services::media_requirements::Policy::from_config(cfg);
        for old in old_videos {
            let info = media_info::inspect(db, old)
                .await
                .map_err(|e| format!("Media requirement: cannot verify existing file: {e}"))?;
            let before = policy.observe(&info);
            let reviewed = matches!(&edition, EditionReview::Confirm(_));
            if let EditionReview::Confirm(review) = &edition
                && (info.identity.cache_key() != review.current_identity
                    || transaction.source_identity.cache_key() != review.source_identity)
            {
                return Err("The files changed. Return to the episode before replacing it.".into());
            }
            let comparison = if let Some(slot) = &slot
                && slot.allow_repair
                && old_videos.len() == 1
                && !cfg.recycle_bin_path.trim().is_empty()
                && let Some(conflict) = slot
                    .inspect(db, cfg, old, &info.identity, before.duration_seconds)
                    .await?
            {
                if !conflict.fits(source, after, slot).await {
                    return Err(format!(
                        "{}. The replacement title or runtime is inconsistent with this release. {}. Existing media was kept.",
                        super::content_guard::HOLD,
                        conflict.explanation()
                    ));
                }
                let validation = if conflict.different_runtime() {
                    policy.validate_runtime_repair(&before, after)
                } else {
                    policy.validate_pack_replacement(&before, after)
                };
                repair = Some(conflict);
                validation
            } else if let EditionReview::PackMovie {
                current_identity,
                allow_equal,
            } = &edition
            {
                if info.identity.cache_key() != *current_identity {
                    return Err("The current movie changed after the pack review.".into());
                }
                if *allow_equal {
                    policy.validate_pack_replacement(&before, after)
                } else {
                    policy.validate_replacement(&before, after)
                }
            } else {
                if let EditionReview::Capture(hold) = &mut edition
                    && let Some(conflict) =
                        crate::services::media_requirements::edition_conflict(&before, after)
                    && policy
                        .validate_replacement_with_edition(&before, after, true)
                        .is_ok()
                {
                    let reason = conflict.reason();
                    **hold = Some(EditionEvidence {
                        reason: reason.clone(),
                        source_identity: transaction.source_identity.cache_key(),
                        current_identity: info.identity.cache_key(),
                    });
                    return Err(format!(
                        "Media requirement: {reason}; existing media was kept"
                    ));
                }
                policy.validate_replacement_with_edition(&before, after, reviewed)
            };
            comparison.map_err(|reason| {
                if reason == crate::services::media_requirements::TARGET_AUDIO_REJECTION {
                    format!("{CONTENT_REJECTION_PREFIX}{reason}")
                } else {
                    format!("Media requirement: {reason}; existing media was kept")
                }
            })?;
        }
    }
    let retained_retry = matches!(edition, EditionReview::PackBackfill(Some(_)));
    let no_replace = retained_retry || correction.is_some();
    if no_replace {
        if !old_videos.is_empty() {
            return Err("The missing episode already has a library file.".into());
        }
    } else {
        transaction.snapshot(old_videos).await?;
    }
    let landing = match (&correction, &replacement) {
        (Some(c), _) => c.path.clone(),
        (_, Some(plan)) => plan.staged.clone(),
        _ => super::staging_path(dest),
    };
    // Copy mode for a move request keeps the source recoverable until
    // the complete video/subtitle bundle has committed.
    let placement_mode = if mode == "move" { "copy" } else { mode };
    let staged = async {
        if correction.is_none() {
            do_file_op(placement_mode, source, &landing)
                .await
                .map_err(|e| format!("Subtitle requirement: could not stage video: {e}"))?;
        }
        transaction.check_placement(&landing).await?;
        if let EditionReview::PackBackfill(Some(retry)) = &edition {
            retry.check_before_install(db).await?;
        }
        if let EditionReview::Confirm(review) = &edition {
            review.check_files().await?;
            if tokio::fs::symlink_metadata(dest).await.is_ok()
                && !tokio::fs::canonicalize(dest)
                    .await
                    .is_ok_and(|path| path == Path::new(&review.current_path))
            {
                return Err("The replacement destination is occupied. Reload the review.".into());
            }
        }
        if let EditionReview::PackMovie {
            current_identity, ..
        } = &edition
        {
            let [old] = old_videos else {
                return Err("The current movie changed after the pack review.".into());
            };
            if !super::pack_review::current_movie_matches(old, current_identity).await
                || (tokio::fs::symlink_metadata(dest).await.is_ok()
                    && tokio::fs::canonicalize(dest).await.ok()
                        != tokio::fs::canonicalize(old).await.ok())
            {
                return Err(
                    "The current movie or its destination changed after the pack review.".into(),
                );
            }
        }
        Ok::<_, String>(())
    }
    .await;
    if let Err(reason) = staged {
        let _ = tokio::fs::remove_file(&landing).await;
        return Err(reason);
    }
    // No original was retired yet. Never roll back over a concurrently
    // replaced file merely because the proof expired while staging.
    if let Some(conflict) = &repair
        && (!conflict.still_current(&old_videos[0]).await
            || (dest != old_videos[0]
                && !matches!(tokio::fs::symlink_metadata(dest).await, Err(e) if e.kind()==std::io::ErrorKind::NotFound)))
    {
        let _ = tokio::fs::remove_file(&landing).await;
        return Err(format!(
            "{}. The content comparison changed. Existing media was kept.",
            super::content_guard::HOLD
        ));
    }
    let reason = if let Some(conflict) = &repair {
        conflict.recovery_reason()
    } else {
        match &edition {
            EditionReview::Confirm(_) => "You selected another edition in Review.",
            EditionReview::PackMovie { .. } => {
                "Retired for a movie replacement from a reviewed pack."
            }
            _ => "Retired for a replacement that passed the import checks.",
        }
    };
    if let Some(plan) = replacement {
        let staged = replacement::identity(&landing).await?;
        let result = async {
            plan.recheck(db, &staged).await?;
            let tracks = transaction.tracks(&plan.previous).await?;
            let ready = plan.ready(cfg, &staged).await?;
            plan.recheck(db, &staged).await?;
            transaction.check_placement(&landing).await?;
            if ready {
                if old_videos != std::slice::from_ref(&plan.previous) {
                    return Err("Import protection: the replacement slot changed".into());
                }
                // A different container needs a new Jellyfin path and the
                // existing playback-transfer receipt, but only after readiness.
                if !dest.extension().zip(plan.previous.extension()).is_some_and(|(a,b)|a.eq_ignore_ascii_case(b)) {
                    return Ok(());
                }
                if super::files_share_inode(&landing, &plan.previous) {
                    // rename(2) is a no-op on two names for one inode.
                    // Reuse only an exact video with no new external tracks.
                    if !transaction.sidecars.is_empty() {
                        return Err("Import protection: this video is already linked with different external tracks".into());
                    }
                    tokio::fs::remove_file(&landing).await.map_err(|_| replacement::HOLD)?;
                    plan.published = true;
                    transaction.dest_video = plan.previous.clone();
                    return Ok(());
                }
                transaction
                    .publish(
                        db,
                        cfg,
                        plan,
                        &staged,
                        &tracks,
                        series_id,
                        series_title,
                        reason,
                    )
                    .await?;
                plan.published = true;
            }
            Ok::<_, String>(())
        }
        .await;
        if let Err(reason) = result {
            if replacement::identity(&landing).await.as_ref() == Ok(&staged) {
                let _ = tokio::fs::remove_file(&landing).await;
            }
            return Err(reason);
        }
        if plan.published {
            transaction.finish_or_warn(db, mode).await;
            return Ok(None);
        }
    }
    let mut retirement = retirements::capture(
        db,
        series_id,
        &cfg.media_root,
        retirements::Change::Upgrade(old_videos, dest),
    )
    .await;
    let outcome = async {
        for old in old_videos {
            let retired = recycle::recycle_with_reason(
                db,
                &cfg.recycle_bin_path,
                recycle::RecycleKind::Episode,
                Some(series_id),
                series_title,
                old,
                reason,
            )
            .await
            .map_err(|e| format!("Subtitle requirement: could not retire existing media: {e}"))?;
            if repair.is_some() && !matches!(retired, recycle::RecycleOutcome::Recycled{..}) {
                return Err(format!("{}. The current file could not be moved to recovery.", super::content_guard::HOLD));
            }
            if matches!(retired, recycle::RecycleOutcome::Missing) {
                retirement = None;
            }
        }
        if let (Some(c),Some(guard)) = (&correction, audio) {
            c.recheck(db,guard,cfg,source,&landing).await.map_err(|e|format!("{}{e}",audio_language::HOLD))?;
        }
        if repair.is_some() || no_replace || matches!(&edition, EditionReview::PackBackfill(_)) {
            tokio::fs::hard_link(&landing, dest).await.map_err(|e| {
                if repair.is_some() {
                    format!("{}. The replacement could not be installed safely: {e}", super::content_guard::HOLD)
                } else {
                    format!("Subtitle requirement: could not install the missing pack file: {e}")
                }
            })?;
            if let Err(error) = tokio::fs::remove_file(&landing).await {
                tracing::warn!(%error, path=%landing.display(), "Could not remove pack staging link");
            }
        } else {
            tokio::fs::rename(&landing, dest).await.map_err(|e| {
                format!("Subtitle requirement: could not install replacement video: {e}")
            })?;
        }
        Ok::<_, String>(())
    }
    .await;
    if let Err(reason) = outcome {
        let rollback = transaction.rollback(false, repair.is_some()).await;
        let _ = tokio::fs::remove_file(&landing).await;
        return Err(match rollback {
            Ok(()) => reason,
            Err(recovery) => format!("{reason}; {recovery}"),
        });
    }
    if let Err(reason) = transaction.commit_sidecars(no_replace).await {
        let rollback = transaction.rollback(true, repair.is_some()).await;
        return Err(match rollback {
            Ok(()) => reason,
            Err(recovery) => format!("{reason}; {recovery}"),
        });
    }
    if let Some(receipt) = retirement {
        receipt.commit(db).await;
    }
    transaction.finish_or_warn(db, mode).await;
    Ok(correction.map(|c| c.evidence))
}

/// Safe same-download walk for manual import and client-less imports.
pub(crate) async fn nearby_candidates(
    source: &Path,
    configured_extensions: &str,
) -> (Vec<PathBuf>, usize) {
    let Some(parent) = source.parent() else {
        return (Vec::new(), usize::MAX);
    };
    let parent = parent.to_path_buf();
    let mut extensions = extras::parse_extensions(configured_extensions);
    for extension in ["srt", "ass", "ssa"] {
        if !extensions.iter().any(|e| e == extension) {
            extensions.push(extension.to_string());
        }
    }
    tokio::task::spawn_blocking(move || extras::walk_extras_with_video_count(&parent, &extensions))
        .await
        .unwrap_or_else(|_| (Vec::new(), usize::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn seed_probe(db: &SqlitePool, path: &Path, subtitles: bool) {
        seed_probe_dimensions(db, path, subtitles, 1280, 720).await;
    }

    async fn seed_audio_probe(
        db: &SqlitePool,
        path: &Path,
        language: &str,
        width: u32,
        height: u32,
    ) {
        let canonical = tokio::fs::canonicalize(path).await.unwrap();
        let identity =
            FileIdentity::from_metadata(&tokio::fs::metadata(&canonical).await.unwrap()).unwrap();
        crate::models::media_probe_cache::upsert_identified(db, canonical.to_str().unwrap(), &identity.cache_key(), identity.size as i64,
            &serde_json::json!({"streams":[
                {"index":0,"codec_type":"video","codec_name":"h264","width":width,"height":height},
                {"index":1,"codec_type":"audio","codec_name":"aac","channels":2,"tags":{"language":language}}
            ]}).to_string()).await;
    }

    #[tokio::test]
    async fn audio_requirement_refuses_missing_or_unknown_dub_before_retirement() {
        for language in ["eng", "jpn", "und", "deu"] {
            let db = crate::test_support::in_memory_pool().await;
            let temp = tempfile::tempdir().unwrap();
            let source = temp.path().join("Release German Dub [1080p].mkv");
            let old = temp.path().join("old.mkv");
            let old_subtitle = temp.path().join("old.de.srt");
            tokio::fs::write(&source, "new video bundle").await.unwrap();
            tokio::fs::write(&old, "original German video")
                .await
                .unwrap();
            tokio::fs::write(
                &old_subtitle,
                "1\n00:00:01,000 --> 00:00:02,000\nOriginal\n",
            )
            .await
            .unwrap();
            seed_audio_probe(&db, &old, "deu", 1280, 720).await;
            seed_audio_probe(&db, &source, language, 1920, 1080).await;
            let cfg = Config {
                media_requirements_enabled: true,
                required_audio_languages: "de".into(),
                required_subtitle_languages: String::new(),
                ..Default::default()
            };
            let mut failed_identity = None;
            let result = import_required_with_edition(
                &db,
                &cfg,
                "copy",
                &source,
                &old,
                std::slice::from_ref(&old),
                34,
                "Release",
                &[],
                None,
                1,
                true,
                EditionReview::None,
                None,
                None,
                &mut failed_identity,
                None,
            )
            .await;
            assert_eq!(failed_identity.is_some(), matches!(language, "eng" | "jpn"));
            if language == "deu" {
                result.unwrap();
                assert_eq!(
                    tokio::fs::read_to_string(&old).await.unwrap(),
                    "new video bundle"
                );
            } else {
                let reason = result.unwrap_err();
                assert!(reason.contains("audio"), "{reason}");
                assert!(
                    is_content_rejection(&reason),
                    "a successful probe must declare the required dialogue language"
                );
                assert_eq!(
                    tokio::fs::read_to_string(&old).await.unwrap(),
                    "original German video"
                );
                assert!(old_subtitle.exists());
            }
            assert_eq!(
                tokio::fs::read_to_string(&source).await.unwrap(),
                "new video bundle"
            );
        }
    }

    #[tokio::test]
    async fn audio_only_rule_applies_without_enabling_resolution_gates() {
        let db = crate::test_support::in_memory_pool().await;
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source.mkv");
        let dest = temp.path().join("dest.mkv");
        tokio::fs::write(&source, "Spanish audio fixture")
            .await
            .unwrap();
        seed_audio_probe(&db, &source, "spa", 854, 480).await;
        let cfg = Config {
            media_requirements_enabled: false,
            required_audio_languages: "es".into(),
            ..Default::default()
        };
        assert!(required(&cfg));
        import_required(
            &db,
            &cfg,
            "copy",
            &source,
            &dest,
            &[],
            1,
            "Release",
            &[],
            None,
            1,
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            tokio::fs::read_to_string(&dest).await.unwrap(),
            "Spanish audio fixture"
        );
    }

    #[tokio::test]
    async fn routed_release_language_rule_is_independent_of_parent_subtitles() {
        use crate::models::series_language_preferences::{self, LanguagePreferences};
        let db = crate::test_support::in_memory_pool().await;
        let parent = crate::test_support::seed_series(&db, 100, "Parent").await;
        let sibling = crate::test_support::seed_series(&db, 101, "Sibling").await;
        series_language_preferences::save(
            &db,
            sibling,
            &LanguagePreferences {
                audio_languages: Some("de".into()),
                audio_match: Some("all".into()),
                subtitle_languages: Some(String::new()),
                subtitle_match: Some("all".into()),
            },
        )
        .await
        .unwrap();
        let global = Config {
            media_requirements_enabled: true,
            required_subtitle_languages: "en".into(),
            ..Default::default()
        };
        let parent_cfg =
            crate::services::language_preferences::effective_config(&db, &global, parent)
                .await
                .unwrap();
        let sibling_cfg =
            crate::services::language_preferences::effective_config(&db, &global, sibling)
                .await
                .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source.mkv");
        let dest = temp.path().join("old.mkv");
        tokio::fs::write(&source, "German source").await.unwrap();
        tokio::fs::write(&dest, "Old German source").await.unwrap();
        seed_audio_probe(&db, &source, "deu", 1920, 1080).await;
        seed_audio_probe(&db, &dest, "deu", 1280, 720).await;
        assert!(
            import_required(
                &db,
                &parent_cfg,
                "copy",
                &source,
                &dest,
                std::slice::from_ref(&dest),
                parent,
                "Parent",
                &[],
                None,
                1,
                true
            )
            .await
            .is_err()
        );
        assert_eq!(
            tokio::fs::read_to_string(&dest).await.unwrap(),
            "Old German source"
        );
        import_required(
            &db,
            &sibling_cfg,
            "copy",
            &source,
            &dest,
            std::slice::from_ref(&dest),
            sibling,
            "Sibling",
            &[],
            None,
            1,
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            tokio::fs::read_to_string(&dest).await.unwrap(),
            "German source"
        );
    }

    async fn seed_probe_dimensions(
        db: &SqlitePool,
        path: &Path,
        subtitles: bool,
        width: u32,
        height: u32,
    ) {
        let canonical = tokio::fs::canonicalize(path).await.unwrap();
        let identity =
            FileIdentity::from_metadata(&tokio::fs::metadata(&canonical).await.unwrap()).unwrap();
        let mut streams = vec![
            serde_json::json!({"index":0,"codec_type":"video","codec_name":"h264","width":width,"height":height}),
        ];
        if subtitles {
            streams.push(serde_json::json!({"index":1,"codec_type":"subtitle","codec_name":"ass","tags":{"language":"eng"}}));
        }
        crate::models::media_probe_cache::upsert_identified(
            db,
            canonical.to_str().unwrap(),
            &identity.cache_key(),
            identity.size as i64,
            &serde_json::json!({"streams":streams}).to_string(),
        )
        .await;
    }

    async fn seed_probe_duration(
        db: &SqlitePool,
        path: &Path,
        width: u32,
        height: u32,
        duration: f64,
    ) {
        seed_probe_dimensions(db, path, true, width, height).await;
        let canonical = tokio::fs::canonicalize(path).await.unwrap();
        let identity =
            FileIdentity::from_metadata(&tokio::fs::metadata(&canonical).await.unwrap()).unwrap();
        let raw = crate::models::media_probe_cache::get_identified(
            db,
            canonical.to_str().unwrap(),
            &identity.cache_key(),
        )
        .await
        .unwrap();
        let mut probe: serde_json::Value = serde_json::from_str(&raw).unwrap();
        probe["format"] = serde_json::json!({"duration":duration.to_string()});
        crate::models::media_probe_cache::upsert_identified(
            db,
            canonical.to_str().unwrap(),
            &identity.cache_key(),
            identity.size as i64,
            &probe.to_string(),
        )
        .await;
    }

    #[tokio::test]
    async fn shorter_cut_holds_real_import_bundle_until_explicit_replacement() {
        let db = crate::test_support::in_memory_pool().await;
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("new.mkv");
        let old = temp.path().join("old.mkv");
        let old_sub = temp.path().join("old.en.srt");
        tokio::fs::write(&source, "shorter1080video").await.unwrap();
        tokio::fs::write(&old, "full720video").await.unwrap();
        tokio::fs::write(
            &old_sub,
            "1\n00:00:01,000 --> 00:00:02,000\nOriginal subtitle\n",
        )
        .await
        .unwrap();
        seed_probe_duration(&db, &source, 1920, 1080, 720.0).await;
        seed_probe_duration(&db, &old, 1280, 720, 1340.0).await;
        let cfg = Config {
            media_requirements_enabled: true,
            required_subtitle_languages: "en".into(),
            ..Default::default()
        };
        let reason = import_required(
            &db,
            &cfg,
            "copy",
            &source,
            &old,
            std::slice::from_ref(&old),
            1,
            "Show",
            &[],
            None,
            1,
            true,
        )
        .await
        .unwrap_err();
        assert!(reason.contains("shorter"), "{reason}");
        assert!(
            !is_content_rejection(&reason),
            "a different cut needs review, not repeated downloads"
        );
        assert_eq!(
            tokio::fs::read_to_string(&old).await.unwrap(),
            "full720video"
        );
        assert!(old_sub.exists());
        assert_eq!(
            tokio::fs::read_to_string(&source).await.unwrap(),
            "shorter1080video"
        );
        import_required(
            &db,
            &cfg,
            "copy",
            &source,
            &old,
            std::slice::from_ref(&old),
            1,
            "Show",
            &[],
            None,
            1,
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            tokio::fs::read_to_string(&old).await.unwrap(),
            "shorter1080video"
        );
        assert!(
            !old_sub.exists(),
            "old cut's subtitles must not be reused for a different cut"
        );
        assert!(source.exists());
    }

    #[tokio::test]
    async fn missing_required_subtitles_preserves_old_video_sidecars_and_source() {
        let db = crate::test_support::in_memory_pool().await;
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("download/Show - 06.mkv");
        let old = temp.path().join("library/Show - S01E06.mkv");
        let old_sub = old.with_extension("en.srt");
        tokio::fs::create_dir_all(source.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::create_dir_all(old.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&source, "new video").await.unwrap();
        tokio::fs::write(&old, "old video").await.unwrap();
        tokio::fs::write(&old_sub, "old subtitles").await.unwrap();
        seed_probe(&db, &source, false).await;
        let cfg = Config {
            required_subtitle_languages: "en".to_string(),
            ..Config::default()
        };
        let error = import_required(
            &db,
            &cfg,
            "move",
            &source,
            &old,
            std::slice::from_ref(&old),
            1,
            "Show",
            &[],
            Some(EpisodeSpan::single(None, 6)),
            1,
            false,
        )
        .await
        .unwrap_err();
        assert!(error.starts_with("Subtitle requirement:"));
        assert_eq!(
            tokio::fs::read_to_string(&source).await.unwrap(),
            "new video"
        );
        assert_eq!(tokio::fs::read_to_string(&old).await.unwrap(), "old video");
        assert_eq!(
            tokio::fs::read_to_string(&old_sub).await.unwrap(),
            "old subtitles"
        );
    }

    #[tokio::test]
    async fn required_sidecars_are_verified_and_imported_even_when_optional_extras_are_off() {
        for mode in ["copy", "hardlink", "move"] {
            let db = crate::test_support::in_memory_pool().await;
            let temp = tempfile::tempdir().unwrap();
            let source = temp.path().join("download/Show - 06.mkv");
            let subtitle = source.with_extension("eng.srt");
            let dest = temp.path().join("library/Show - S01E06.mkv");
            tokio::fs::create_dir_all(source.parent().unwrap())
                .await
                .unwrap();
            tokio::fs::write(&source, "new video").await.unwrap();
            tokio::fs::write(&subtitle, "1\n00:00:01,000 --> 00:00:02,000\nHello\n")
                .await
                .unwrap();
            seed_probe(&db, &source, false).await;
            let cfg = Config {
                required_subtitle_languages: "en".to_string(),
                import_extra_files: false,
                ..Config::default()
            };
            import_required(
                &db,
                &cfg,
                mode,
                &source,
                &dest,
                &[],
                1,
                "Show",
                std::slice::from_ref(&subtitle),
                Some(EpisodeSpan::single(None, 6)),
                12,
                false,
            )
            .await
            .unwrap();
            assert_eq!(tokio::fs::read_to_string(&dest).await.unwrap(), "new video");
            assert!(dest.with_extension("en.srt").exists());
            assert_eq!(source.exists(), mode != "move");
            assert_eq!(subtitle.exists(), mode != "move");
        }
    }

    #[tokio::test]
    async fn disabled_subtitle_gates_leave_sidecars_to_optional_import() {
        let db = crate::test_support::in_memory_pool().await;
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("download/Show - 06.mkv");
        let subtitle = source.with_extension("eng.srt");
        let dest = temp.path().join("library/Show - S01E06.mkv");
        tokio::fs::create_dir_all(source.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&source, "new video").await.unwrap();
        tokio::fs::write(&subtitle, "1\n00:00:01,000 --> 00:00:02,000\nHello\n")
            .await
            .unwrap();
        seed_probe(&db, &source, false).await;
        let mut cfg = Config {
            media_requirements_enabled: true,
            minimum_subtitle_check: false,
            required_subtitle_languages: "en".into(),
            import_extra_files: false,
            ..Config::default()
        };

        for target in [false, true] {
            cfg.target_subtitle_check = target;
            let guard = prepare(
                &db,
                &cfg,
                &source,
                &dest,
                std::slice::from_ref(&subtitle),
                Some(EpisodeSpan::single(None, 6)),
                1,
                &mut None,
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(guard.sidecars.len(), usize::from(target));
        }
    }

    #[tokio::test]
    async fn failed_sidecar_commit_restores_old_bundle_with_recycle_disabled() {
        let db = crate::test_support::in_memory_pool().await;
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("download/Show - 06.mkv");
        let subtitle = source.with_extension("en.srt");
        let old = temp.path().join("library/Show - S01E06.mkv");
        let old_sub = old.with_extension("en.srt");
        let old_nfo = old.with_extension("nfo");
        tokio::fs::create_dir_all(source.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::create_dir_all(old.parent().unwrap())
            .await
            .unwrap();
        for (path, bytes) in [
            (&source, "new video"),
            (&subtitle, "1\n00:00:01,000 --> 00:00:02,000\nHello\n"),
            (&old, "old video"),
            (&old_sub, "old subtitles"),
            (&old_nfo, "old metadata"),
        ] {
            tokio::fs::write(path, bytes).await.unwrap();
        }
        seed_probe(&db, &source, false).await;
        let cfg = Config {
            required_subtitle_languages: "en".to_string(),
            ..Config::default()
        };
        let mut transaction = prepare(
            &db,
            &cfg,
            &source,
            &old,
            &[subtitle],
            Some(EpisodeSpan::single(None, 6)),
            1,
            &mut None,
        )
        .await
        .unwrap()
        .unwrap();
        transaction
            .snapshot(std::slice::from_ref(&old))
            .await
            .unwrap();
        let landing = super::super::staging_path(&old);
        do_file_op("copy", &source, &landing).await.unwrap();
        transaction.check_placement(&landing).await.unwrap();
        recycle::recycle(
            &db,
            "",
            recycle::RecycleKind::Episode,
            Some(1),
            "Show",
            &old,
        )
        .await
        .unwrap();
        tokio::fs::rename(&landing, &old).await.unwrap();
        // Deterministically fail the final subtitle rename after retire.
        tokio::fs::remove_file(&transaction.sidecars[0].0)
            .await
            .unwrap();
        assert!(transaction.commit_sidecars(false).await.is_err());
        transaction.rollback(true, false).await.unwrap();
        assert_eq!(tokio::fs::read_to_string(&old).await.unwrap(), "old video");
        assert_eq!(
            tokio::fs::read_to_string(&old_sub).await.unwrap(),
            "old subtitles"
        );
        assert_eq!(
            tokio::fs::read_to_string(&old_nfo).await.unwrap(),
            "old metadata"
        );
        assert_eq!(
            tokio::fs::read_to_string(&source).await.unwrap(),
            "new video"
        );
    }

    #[tokio::test]
    async fn empty_or_invalid_sidecars_cannot_satisfy_import_requirements() {
        let db = crate::test_support::in_memory_pool().await;
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("Show - 06.mkv");
        let subtitle = source.with_extension("en.ass");
        tokio::fs::write(&source, "video").await.unwrap();
        tokio::fs::write(&subtitle, "[Script Info]\nTitle: no dialogue\n[Events]")
            .await
            .unwrap();
        seed_probe(&db, &source, false).await;
        let cfg = Config {
            required_subtitle_languages: "en".to_string(),
            ..Config::default()
        };
        let dest = temp.path().join("library/Show - 06.mkv");
        assert!(
            import_required(
                &db,
                &cfg,
                "copy",
                &source,
                &dest,
                &[],
                1,
                "Show",
                &[subtitle],
                Some(EpisodeSpan::single(None, 6)),
                1,
                false,
            )
            .await
            .is_err()
        );
        assert!(!dest.exists());
    }
    #[tokio::test]
    async fn minimum_resolution_rejection_preserves_source_and_existing_files() {
        let db = crate::test_support::in_memory_pool().await;
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("new.mkv");
        let old = temp.path().join("old.mkv");
        tokio::fs::write(&source, "source video").await.unwrap();
        tokio::fs::write(&old, "existing video").await.unwrap();
        seed_probe_dimensions(&db, &source, true, 854, 480).await;
        let cfg = Config {
            media_requirements_enabled: true,
            required_subtitle_languages: "en".into(),
            ..Default::default()
        };
        let error = import_required(
            &db,
            &cfg,
            "move",
            &source,
            &old,
            std::slice::from_ref(&old),
            1,
            "Show",
            &[],
            None,
            1,
            true,
        )
        .await
        .unwrap_err();
        assert!(error.contains("below the 720p minimum"));
        assert_eq!(
            tokio::fs::read_to_string(&old).await.unwrap(),
            "existing video"
        );
        assert_eq!(
            tokio::fs::read_to_string(&source).await.unwrap(),
            "source video"
        );
    }

    #[tokio::test]
    async fn actual_upgrade_gates_keep_target_met_and_non_improving_files() {
        for (old_resolution, old_subs, new_resolution, new_subs, should_replace) in [
            (720, true, 1080, true, true),
            (1080, true, 2160, true, false),
            (1080, false, 1080, false, false),
            (1080, false, 720, true, false),
            (720, true, 1080, false, false),
            (1080, false, 1080, true, true),
        ] {
            let db = crate::test_support::in_memory_pool().await;
            let temp = tempfile::tempdir().unwrap();
            let source = temp.path().join("new.mkv");
            let dest = temp.path().join("old.mkv");
            tokio::fs::write(&source, "new video data").await.unwrap();
            tokio::fs::write(&dest, "old video data").await.unwrap();
            let width = |height| match height {
                2160 => 3840,
                1080 => 1920,
                _ => 1280,
            };
            seed_probe_dimensions(
                &db,
                &source,
                new_subs,
                width(new_resolution),
                new_resolution,
            )
            .await;
            seed_probe_dimensions(&db, &dest, old_subs, width(old_resolution), old_resolution)
                .await;
            let cfg = Config {
                media_requirements_enabled: true,
                minimum_subtitle_check: false,
                required_subtitle_languages: "en".into(),
                ..Default::default()
            };
            let result = import_required(
                &db,
                &cfg,
                "copy",
                &source,
                &dest,
                std::slice::from_ref(&dest),
                1,
                "Show",
                &[],
                None,
                1,
                true,
            )
            .await;
            assert_eq!(
                result.is_ok(),
                should_replace,
                "{old_resolution}/{old_subs} -> {new_resolution}/{new_subs}: {result:?}"
            );
            assert_eq!(
                tokio::fs::read_to_string(&dest).await.unwrap(),
                if should_replace {
                    "new video data"
                } else {
                    "old video data"
                }
            );
            assert!(source.exists());
        }
    }

    #[tokio::test]
    async fn overgeared_imports_japanese_first_and_waits_for_verified_dual_audio() {
        let db = crate::test_support::in_memory_pool().await;
        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("Overgeared - S01E09.mkv");
        let cfg = Config {
            media_requirements_enabled: true,
            minimum_resolution: "720".into(),
            target_resolution: "1080".into(),
            required_audio_languages: "ja".into(),
            target_audio_languages: "ja,en".into(),
            required_subtitle_languages: "en".into(),
            ..Default::default()
        };
        let policy = crate::services::media_requirements::Policy::from_config(&cfg);
        let mut expected_file = "";
        // The English commentary candidate claims dual audio, but the real
        // dialogue streams are the only facts used for replacement.
        for (file, width, height, english_title, accept, target_met) in [
            ("720p Japanese", 1280, 720, None, true, false),
            ("1080p Japanese", 1920, 1080, None, true, false),
            (
                "1080p Dual Audio label only",
                1920,
                1080,
                Some("Commentary"),
                false,
                false,
            ),
            (
                "1080p Japanese and English",
                1920,
                1080,
                Some("English Dialogue"),
                true,
                true,
            ),
            (
                "2160p Japanese and English",
                3840,
                2160,
                Some("English Dialogue"),
                false,
                true,
            ),
        ] {
            let source = temp.path().join(format!("Overgeared - {file}.mkv"));
            tokio::fs::write(&source, file).await.unwrap();
            let source = tokio::fs::canonicalize(source).await.unwrap();
            let identity =
                FileIdentity::from_metadata(&tokio::fs::metadata(&source).await.unwrap()).unwrap();
            let mut streams = vec![
                serde_json::json!({"index":0,"codec_type":"video","codec_name":"h264","width":width,"height":height}),
                serde_json::json!({"index":1,"codec_type":"audio","codec_name":"aac","channels":2,"tags":{"language":"jpn"}}),
                serde_json::json!({"index":2,"codec_type":"subtitle","codec_name":"ass","tags":{"language":"eng"}}),
            ];
            if let Some(title) = english_title {
                streams.push(serde_json::json!({"index":3,"codec_type":"audio","codec_name":"aac","channels":2,"tags":{"language":"eng","title":title}}));
            }
            let probe_json = serde_json::json!({"streams":streams}).to_string();
            crate::models::media_probe_cache::upsert_identified(
                &db,
                source.to_str().unwrap(),
                &identity.cache_key(),
                identity.size as i64,
                &probe_json,
            )
            .await;
            let old = if expected_file.is_empty() {
                &[][..]
            } else {
                std::slice::from_ref(&dest)
            };
            let result = import_required(
                &db,
                &cfg,
                "copy",
                &source,
                &dest,
                old,
                1,
                "Overgeared",
                &[],
                None,
                1,
                true,
            )
            .await;
            assert_eq!(result.is_ok(), accept, "{file}: {result:?}");
            if english_title == Some("Commentary") {
                let reason = result.as_ref().unwrap_err();
                assert!(
                    is_content_rejection(reason) && is_target_audio_rejection(reason),
                    "{reason}"
                );
            }
            if accept {
                expected_file = file;
                // These test bytes stand in for video. Reuse the source's
                // probe facts at the new file identity after the copy.
                let canonical = tokio::fs::canonicalize(&dest).await.unwrap();
                let installed =
                    FileIdentity::from_metadata(&tokio::fs::metadata(&canonical).await.unwrap())
                        .unwrap();
                crate::models::media_probe_cache::upsert_identified(
                    &db,
                    canonical.to_str().unwrap(),
                    &installed.cache_key(),
                    installed.size as i64,
                    &probe_json,
                )
                .await;
            }
            assert_eq!(
                tokio::fs::read_to_string(&dest).await.unwrap(),
                expected_file
            );
            assert!(source.exists());
            let installed = media_info::inspect(&db, &dest).await.unwrap();
            assert!(policy.minimum_met(&policy.observe(&installed)));
            assert_eq!(
                policy.target_met(&policy.observe(&installed)),
                target_met,
                "{file}"
            );
        }
    }

    #[tokio::test]
    async fn explicit_unverified_minimum_accepts_fallback_without_fabricating_subtitles() {
        let db = crate::test_support::in_memory_pool().await;
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source.mkv");
        let dest = temp.path().join("library/episode.mkv");
        tokio::fs::write(&source, "video with unverified captions")
            .await
            .unwrap();
        seed_probe(&db, &source, false).await;
        let cfg = Config {
            media_requirements_enabled: true,
            minimum_subtitle_check: false,
            required_subtitle_languages: "es".into(),
            ..Default::default()
        };
        import_required(
            &db,
            &cfg,
            "copy",
            &source,
            &dest,
            &[],
            1,
            "Show",
            &[],
            None,
            1,
            true,
        )
        .await
        .unwrap();
        assert!(dest.exists());
        assert!(!dest.with_extension("es.srt").exists());
        let info = media_info::inspect(&db, &source).await.unwrap();
        let policy = crate::services::media_requirements::Policy::from_config(&cfg);
        assert!(policy.minimum_met(&policy.observe(&info)));
        assert!(!policy.target_met(&policy.observe(&info)));
        assert!(info.subtitles.is_empty());
    }

    #[tokio::test]
    async fn explicit_manual_replacement_obeys_minimum_without_automatic_target_stop() {
        let db = crate::test_support::in_memory_pool().await;
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("new.mkv");
        let dest = temp.path().join("old.mkv");
        tokio::fs::write(&source, "new video").await.unwrap();
        tokio::fs::write(&dest, "old video").await.unwrap();
        seed_probe_dimensions(&db, &source, true, 1920, 1080).await;
        seed_probe_dimensions(&db, &dest, true, 1920, 1080).await;
        let cfg = Config {
            media_requirements_enabled: true,
            required_subtitle_languages: "en".into(),
            ..Default::default()
        };
        import_required(
            &db,
            &cfg,
            "copy",
            &source,
            &dest,
            std::slice::from_ref(&dest),
            1,
            "Show",
            &[],
            None,
            1,
            false,
        )
        .await
        .unwrap();
        assert_eq!(tokio::fs::read_to_string(dest).await.unwrap(), "new video");
    }
}
