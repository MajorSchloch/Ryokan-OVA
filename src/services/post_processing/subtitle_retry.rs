//! Revisit a specific retained file after a subtitle timeout or a recorded
//! dialogue audio rejection. Reuse the frozen selection, never reopen a job.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use sqlx::SqlitePool;

use super::audio_language;
use super::subtitle_guard::{self, unlabelled};
use super::{
    ImportOutcome, ImportUpdates, import_torrent, ready_wanted_video_indices,
    resolves_to_file_inside,
};
use crate::AppState;
use crate::models::{
    config, download_clients, grabbed_torrents as grabs, library_activity, pending_grabs,
};
use crate::services::{download_client, media_info};

const CLIENT_UNAVAILABLE: &str = "The original pack could not be read from the download client.";
type Coverage = BTreeMap<i64, Vec<i32>>;

#[derive(PartialEq, sqlx::FromRow)]
struct Hold {
    hold_id: i64,
    held_at: String,
    episode: i32,
    grab_id: i64,
    grabbed_at: String,
    series_id: i64,
    hash: String,
    client_id: i64,
    content_path: String,
    mapping: String,
    coverage: String,
    paths: String,
    attempt: i32,
    #[sqlx(default)]
    audio: bool,
    #[sqlx(default)]
    legacy_hold: Option<i64>,
}

async fn due(db: &SqlitePool, hold_id: Option<i64>) -> Result<Option<Hold>, String> {
    sqlx::query_as(include_str!("subtitle_retry.sql"))
        .bind(subtitle_guard::timeout_reason())
        .bind(hold_id)
        .fetch_optional(db)
        .await
        .map_err(|e| e.to_string())
}

async fn audio_due(
    db: &SqlitePool,
    slot: Option<(i64, i32)>,
    include_waiting: bool,
) -> Result<Option<Hold>, String> {
    sqlx::query_as(include_str!("audio_retry.sql"))
        .bind(slot.map(|s| s.0))
        .bind(slot.map(|s| s.1))
        .bind(grabs::REQUIREMENTS_FAILURE)
        .bind(include_waiting)
        .bind(audio_language::UNCERTAIN)
        .fetch_optional(db)
        .await
        .map_err(|e| e.to_string())
}

pub(crate) async fn checking_audio(
    db: &SqlitePool,
    cfg: &config::Config,
    sid: i64,
    ep: i32,
) -> Result<bool, String> {
    Ok(cfg.post_processing_enabled
        && matches!(cfg.post_processing_mode.as_str(), "hardlink" | "copy")
        && audio_language::model_dir().is_some()
        && audio_due(db, Some((sid, ep)), true).await?.is_some())
}

enum Inspection {
    Subtitle(unlabelled::EnglishDialogue),
    Audio(Box<audio_language::Evidence>),
}

pub(super) struct Verified {
    hold: Hold,
    source: PathBuf,
    identity: media_info::FileIdentity,
    inspection: Inspection,
}

impl Verified {
    pub(super) fn episode(&self) -> i32 {
        self.hold.episode
    }

    pub(super) async fn check_before_install(&self, db: &SqlitePool) -> Result<(), String> {
        if !self.hold.still_current(db).await? {
            return Err("The held episode changed during staging.".into());
        }
        Ok(())
    }

    pub(super) async fn dialogue_for(
        &self,
        source: &Path,
        identity: &media_info::FileIdentity,
    ) -> Result<unlabelled::EnglishDialogue, String> {
        if *identity != self.identity
            || !tokio::fs::canonicalize(source)
                .await
                .is_ok_and(|p| p == self.source)
        {
            return Err("The inspected subtitle source changed.".into());
        }
        match &self.inspection {
            Inspection::Subtitle(dialogue) => Ok(dialogue.clone()),
            Inspection::Audio(_) => Err("Audio evidence cannot verify subtitles.".into()),
        }
    }

    pub(super) fn audio(&self) -> Option<&audio_language::Evidence> {
        match &self.inspection {
            Inspection::Audio(evidence) => Some(evidence),
            _ => None,
        }
    }

    // Neither ordinary stamp is safe here. A one-file replay must preserve
    // both prior receipts and must never promote a partial job for cleanup.
    pub(super) async fn merge(
        &self,
        db: &SqlitePool,
        coverage: &Coverage,
        paths: &[String],
    ) -> Result<(), String> {
        let h = &self.hold;
        if coverage.len() != 1
            || coverage.get(&h.series_id).map(Vec::as_slice) != Some(&[h.episode][..])
            || paths.len() != 1
        {
            return Err("Unexpected retained import coverage.".into());
        }
        let (mut combined, mut sources) = h.receipts()?;
        let episodes = combined.entry(h.series_id).or_default();
        episodes.push(h.episode);
        episodes.sort_unstable();
        sources.extend_from_slice(paths);
        let result = sqlx::query(
            "UPDATE grabbed_torrents SET imported_episode_coverage=?, imported_source_paths=?
             WHERE id=? AND grabbed_at=? AND hash=? AND series_id=? AND download_client_id=?
               AND client_removed_at IS NULL AND state='imported' AND import_mode='partial'
               AND release_mapping=? AND imported_episode_coverage=? AND imported_source_paths=?",
        )
        .bind(serde_json::json!(combined).to_string())
        .bind(serde_json::json!(sources).to_string())
        .bind(h.grab_id)
        .bind(&h.grabbed_at)
        .bind(&h.hash)
        .bind(h.series_id)
        .bind(h.client_id)
        .bind(&h.mapping)
        .bind(&h.coverage)
        .bind(&h.paths)
        .execute(db)
        .await
        .map_err(|e| e.to_string())?;
        if result.rows_affected() != 1 {
            return Err("Retained download ownership changed while saving import receipts.".into());
        }
        Ok(())
    }
}

impl Hold {
    fn receipts(&self) -> Result<(Coverage, Vec<String>), String> {
        let coverage: Coverage = serde_json::from_str(&self.coverage).map_err(|e| e.to_string())?;
        let paths: Vec<String> = serde_json::from_str(&self.paths).map_err(|e| e.to_string())?;
        if coverage.len() != 1
            || !coverage.get(&self.series_id).is_some_and(|eps| {
                !eps.is_empty() && eps.iter().all(|n| *n > 0 && *n != self.episode)
            })
            || paths.is_empty()
        {
            return Err("Invalid or already imported episode coverage.".into());
        }
        Ok((coverage, paths))
    }

    async fn still_current(&self, db: &SqlitePool) -> Result<bool, String> {
        let current = if self.audio {
            audio_due(db, Some((self.series_id, self.episode)), false).await?
        } else {
            due(db, Some(self.hold_id)).await?
        };
        Ok(current.as_ref() == Some(self)
            && pending_grabs::get_by_hash(db, &self.hash).await?.is_none()
            && !grabs::is_blocklisted_for(db, &self.hash, Some(self.series_id))
                .await
                .map_err(|e| e.to_string())?
            && grabs::find_pending_for_episode(db, self.series_id, self.episode)
                .await
                .map_err(|e| e.to_string())?
                .is_empty())
    }

    async fn root(
        &self,
        db: &SqlitePool,
        cfg: &config::Config,
        client: &dyn download_client::DownloadClient,
    ) -> Result<String, String> {
        let settings = download_clients::get_by_id(db, self.client_id)
            .await
            .map_err(|e| e.to_string())?
            .filter(|s| s.enabled)
            .ok_or("Original download client unavailable.")?;
        let native = client
            .list_scoped_fresh()
            .await
            .map_err(|_| CLIENT_UNAVAILABLE)?
            .into_iter()
            .find(|j| j.hash == self.hash && j.state_kind.is_complete() && !j.save_path.is_empty())
            .ok_or(CLIENT_UNAVAILABLE)?;
        let local = if settings.download_path.is_empty() {
            download_client::per_client_download_path(cfg)
        } else {
            &settings.download_path
        };
        let translate =
            |p: &str| download_client::translate_client_path(p, &native.save_path, local);
        let root = translate(&native.save_path);
        if !Path::new(&root).is_absolute()
            || translate(if native.content_path.is_empty() {
                &native.save_path
            } else {
                &native.content_path
            }) != self.content_path
        {
            return Err("Original download location changed.".into());
        }
        Ok(root)
    }
}

async fn attempt(
    state: &AppState,
    cfg: &config::Config,
    hold: Hold,
    updates: &mut ImportUpdates,
) -> Result<ImportOutcome, String> {
    let db = &state.db;
    let (_, paths) = hold.receipts()?;
    let grab = grabs::get_by_id(db, hold.grab_id)
        .await
        .map_err(|e| e.to_string())?
        .filter(|g| {
            g.hash == hold.hash
                && g.grabbed_at == hold.grabbed_at
                && g.series_id == hold.series_id
                && g.download_client_id == Some(hold.client_id)
                && g.episode_numbers.contains(&hold.episode)
        })
        .ok_or("Original download attempt changed.")?;
    let mapping = grabs::get_release_mapping(db, grab.id)
        .await?
        .filter(|m| {
            m.missing_backfill() && m.bound_source().is_some() && m.usenet_mirror().is_none()
        })
        .ok_or("No exact backfill mapping.")?;
    let client = state
        .client_by_id(hold.client_id)
        .await
        .filter(|c| c.protocol() == "torrent")
        .ok_or(CLIENT_UNAVAILABLE)?;
    let root = hold.root(db, cfg, client.as_ref()).await?;
    let files = client
        .get_files(&grab.hash)
        .await
        .map_err(|_| CLIENT_UNAVAILABLE)?;
    if files.is_empty() {
        return Err(CLIENT_UNAVAILABLE.into());
    }
    mapping.validate_bound_files(
        &grab.hash,
        &files
            .iter()
            .map(|f| (f.name.as_str(), f.wanted))
            .collect::<Vec<_>>(),
    )?;
    let mut matched = None;
    for index in ready_wanted_video_indices(&files)? {
        let f = &files[index];
        let span = mapping.resolve_bound_file(&f.name)?;
        if (span.first..=span.last).contains(&hold.episode) {
            if span.first != span.last || matched.is_some() {
                return Err("Retained retry requires one file for one episode.".into());
            }
            matched = Some(f);
        }
    }
    let file = matched.ok_or("Episode absent from the selected files.")?;
    super::validate_relative_path_fragment(&file.name)?;
    let source = Path::new(&root).join(&file.name);
    if !resolves_to_file_inside(&source, Path::new(&root))
        || paths.iter().any(|p| Path::new(p) == source)
    {
        return Err("Invalid or already imported source.".into());
    }
    let source = tokio::fs::canonicalize(source)
        .await
        .map_err(|e| e.to_string())?;
    let info = media_info::inspect_cached_source(db, &source, &[], files.len()).await?;
    let original: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM media_probe_cache
        WHERE path=? AND identity=? AND cached_at BETWEEN ? AND ?)",
    )
    .bind(source.to_string_lossy())
    .bind(info.identity.cache_key())
    .bind(&hold.grabbed_at)
    .bind(&hold.held_at)
    .fetch_one(db)
    .await
    .map_err(|e| e.to_string())?;
    if !original
        || file.size <= 0
        || file.size as u64 != info.identity.size
        || !hold.still_current(db).await?
    {
        return Err("Original file or episode ownership changed.".into());
    }

    // Slow extraction precedes the import lock. Re-read the owner, settings
    // and client after it. import_torrent revalidates the full manifest and
    // selection before restricting the ordinary import to the one held slot.
    let inspection = if hold.audio {
        let root = audio_language::model_dir().ok_or(audio_language::UNCERTAIN)?;
        let effective =
            crate::services::language_preferences::effective_config(db, cfg, hold.series_id)
                .await?;
        let evidence = audio_language::verify(&root, &source, &info, &effective, hold.legacy_hold)
            .await?
            .ok_or(audio_language::INELIGIBLE)?;
        Inspection::Audio(Box::new(evidence))
    } else {
        Inspection::Subtitle(
            unlabelled::verify(&source, &info, true)
                .await?
                .ok_or("Unlabelled dialogue unavailable.")?,
        )
    };
    let fresh = config::get_config(db)
        .await
        .map_err(|e| e.to_string())?
        .filter(|c| {
            c.post_processing_enabled
                && c.media_root == cfg.media_root
                && matches!(c.post_processing_mode.as_str(), "hardlink" | "copy")
        })
        .ok_or("Post-processing settings changed.")?;
    if !state
        .client_by_id(hold.client_id)
        .await
        .is_some_and(|c| std::sync::Arc::ptr_eq(&c, &client))
        || !hold.still_current(db).await?
        || hold.root(db, &fresh, client.as_ref()).await? != root
    {
        return Err("Original download or monitoring changed.".into());
    }
    let verified = Verified {
        hold,
        source,
        identity: info.identity,
        inspection,
    };
    import_torrent(
        state,
        &fresh,
        &grab,
        &grab.hash,
        &root,
        &client,
        None,
        None,
        Some(&verified),
        updates,
    )
    .await
}

pub(super) async fn run_due(state: &AppState, cfg: &config::Config, updates: &mut ImportUpdates) {
    if !matches!(cfg.post_processing_mode.as_str(), "hardlink" | "copy") {
        return;
    }
    if audio_language::model_dir().is_some() {
        match audio_due(&state.db, None, false).await {
            Ok(Some(hold)) => run_one(state, cfg, updates, hold).await,
            Ok(None) => (),
            Err(e) => tracing::warn!(%e,"Could not check retained audio retries"),
        }
    }
    let hold = match due(&state.db, None).await {
        Ok(Some(hold)) => hold,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(%e,"Could not check retained subtitle retries");
            return;
        }
    };
    run_one(state, cfg, updates, hold).await;
}

async fn run_one(state: &AppState, cfg: &config::Config, updates: &mut ImportUpdates, hold: Hold) {
    let audio = hold.audio;
    let legacy_hold = hold.legacy_hold;
    let (id, grab, series, episode, n) = (
        hold.hold_id,
        hold.grab_id,
        hold.series_id,
        hold.episode,
        hold.attempt,
    );
    let error = match attempt(state, cfg, hold, updates).await {
        Ok(ImportOutcome::Imported(_) | ImportOutcome::WaitingForManualImport) => return,
        Ok(ImportOutcome::WaitingForFileList | ImportOutcome::NotReady) => {
            CLIENT_UNAVAILABLE.into()
        }
        Ok(_) => "The original pack could not be imported safely.".to_string(),
        Err(e) => e,
    };
    if audio {
        let (suffix, action, reason) = match (error.as_str(), n) {
            (CLIENT_UNAVAILABLE, 1) => (
                "1",
                "Held",
                "The original client is unavailable. Retrying the retained audio check in 15 minutes.",
            ),
            (audio_language::TIMEOUT, _) => ("done", "Held", audio_language::TIMEOUT),
            (audio_language::EXECUTION, _) => ("done", "Held", audio_language::EXECUTION),
            (audio_language::UNAVAILABLE, _) => ("done", "Held", audio_language::UNAVAILABLE),
            (audio_language::INELIGIBLE | audio_language::MISMATCH, _) if legacy_hold.is_some() => {
                (
                    "done",
                    "Held",
                    "The retained audio recheck could not confirm the required language. Review the original file.",
                )
            }
            (audio_language::INELIGIBLE, _) => ("done", "Checked", audio_language::INELIGIBLE),
            (audio_language::MISMATCH, _) => ("done", "Checked", audio_language::MISMATCH),
            (audio_language::UNCERTAIN, _) => ("done", "Held", audio_language::UNCERTAIN),
            _ => (
                "done",
                "Held",
                "The retained file, selection or requirements could not be verified safely. Review the download.",
            ),
        };
        let suffix = match (legacy_hold, suffix) {
            (Some(_), "1") => "recheck-wait",
            (Some(_), _) => "recheck",
            _ => suffix,
        };
        tracing::info!(grab_id=grab,episode,attempt=n,%error,"Retained audio check finished without import");
        let mut event = library_activity::Event::new(
            format!("audio-retry:{id}:{episode}:{suffix}"),
            action,
            Some(series),
            "",
            reason,
        );
        event.grab_id = Some(grab);
        event.detail =
            serde_json::json!({"episodes":[episode],"attempt":n,"verification":id,"audio_check_version":2,"prior_hold":legacy_hold}).to_string();
        library_activity::append(&state.db, event).await;
        return;
    }
    let (suffix, reason) = match (
        matches!(error.as_str(), unlabelled::TIMEOUT | CLIENT_UNAVAILABLE),
        n,
    ) {
        (true, 1) => (
            "1",
            "The subtitle check was interrupted. Retrying the retained file in 15 minutes.",
        ),
        (true, 2) => (
            "2",
            "The subtitle check was interrupted. Retrying the retained file in one hour.",
        ),
        _ => (
            "done",
            "The retained subtitle check could not complete safely. Review the episode before another download.",
        ),
    };
    tracing::warn!(grab_id=grab,episode,attempt=n,%error,"Retained subtitle check held");
    let mut event = library_activity::Event::new(
        format!("subtitle-retry:{id}:{suffix}"),
        "Held",
        Some(series),
        "",
        reason,
    );
    event.grab_id = Some(grab);
    event.detail = serde_json::json!({"episodes":[episode],"attempt":n,"hold":id}).to_string();
    library_activity::append(&state.db, event).await;
}
