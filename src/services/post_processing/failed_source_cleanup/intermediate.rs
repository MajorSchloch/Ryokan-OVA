//! A terminal native transfer failure has no successful output to compare.
//! Prove a later, independently imported episode before retiring its partial
//! files. The explicit local cleanup opt-in never removes NZBGet history.
mod ownership;

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::Duration,
};

use serde_json::{Value, json};
use sqlx::SqliteConnection;

use super::extra::Plan;
use crate::{
    AppState,
    models::{config, download_clients, series},
    services::{
        download_client::nzbget::FailedIntermediate,
        language_preferences, media, media_info,
        media_requirements::Policy,
        post_processing::{content_guard, retained_cleanup},
    },
};
pub(super) use ownership::Receipt;

fn error(e: impl std::fmt::Display) -> String {
    e.to_string()
}

// Discovery only. Re-read full native inventories for each eligible
// candidate and before applying. Keep jobs lacking a replacement visible.
pub(super) async fn candidates(state: &AppState, root: &Path) -> Result<Vec<i64>, String> {
    if !root.is_absolute() || root.parent().is_none() {
        return Err("Choose a dedicated absolute NZBGet intermediate directory".into());
    }
    let attempts: Vec<(i64, i64, String)> = sqlx::query_as(
        "SELECT g.id, d.id, g.hash FROM grabbed_torrents g
         JOIN download_clients d ON d.id=g.download_client_id AND d.enabled=1 AND d.kind='nzbget'
         WHERE g.state='failed' AND g.failure_reason='client_error'
           AND g.client_removed_at IS NULL AND g.imported_at IS NULL
         ORDER BY g.id",
    )
    .fetch_all(&state.db)
    .await
    .map_err(error)?;
    let clients: HashSet<_> = attempts.iter().map(|(_, client, _)| *client).collect();
    let mut keys = HashSet::new();
    for id in clients {
        let client = state
            .client_by_id(id)
            .await
            .ok_or("NZBGet client unavailable")?;
        for (key, path) in client.failed_intermediate_paths(root).await? {
            if tokio::fs::try_exists(path).await.map_err(error)? {
                keys.insert((id, key));
            }
        }
    }
    Ok(attempts
        .into_iter()
        .filter_map(|(id, client, key)| keys.contains(&(client, key)).then_some(id))
        .collect())
}

pub(super) struct Library {
    config: config::Config,
    folder: String,
    files: Vec<media::EpisodeFile>,
    pub keeper: PathBuf,
    pub identity: String,
    pub policy: Policy,
}

impl Library {
    pub(super) async fn read(state: &AppState, receipt: &Receipt) -> Result<Self, String> {
        let cfg = config::get_config(&state.db)
            .await
            .map_err(error)?
            .filter(|cfg| cfg.post_processing_enabled)
            .ok_or("Post-processing disabled")?;
        let series = series::get_by_id(&state.db, receipt.series_id)
            .await
            .map_err(error)?
            .filter(|s| s.anilist_id == receipt.provider_id && !s.folder_name.is_empty())
            .ok_or("The imported release has changed")?;
        let files = media::scan_series_folder_checked(&cfg.media_root, &series).await?;
        let mut matches = files.iter().filter(|file| file.holds(receipt.episode));
        let found = matches.next().ok_or("The imported episode is missing")?;
        let root = Path::new(&cfg.media_root);
        let keeper = root.join(&series.folder_name).join(&found.filename);
        if matches.next().is_some()
            || !found.is_own_season()
            || found.is_special
            || !found.episodes().eq([receipt.episode])
            || media::is_stream_stub(&found.filename)
            || keeper.file_name().and_then(|s| s.to_str()) != Some(&receipt.file)
            || !keeper.starts_with(root)
            || tokio::fs::canonicalize(&keeper).await.as_ref().ok() != Some(&keeper)
        {
            return Err("Cannot confirm one current file for the imported episode".into());
        }
        let identity = retained_cleanup::identity(&keeper)
            .await
            .ok_or("Missing imported file identity")?
            .cache_key();
        if keeper.to_str() != Some(&receipt.installed_path) {
            return Err("The installed path changed since import".into());
        }
        if identity != receipt.installed_identity {
            super::extra::tdarr(
                receipt.imported_time,
                &keeper,
                &receipt.installed_identity,
                &identity,
            )
            .await?;
        }
        let policy = Policy::from_config(
            &language_preferences::effective_config(&state.db, &cfg, series.id).await?,
        );
        if !policy.enabled {
            return Err("Configured file checks are disabled".into());
        }
        Ok(Self {
            config: cfg,
            folder: series.folder_name,
            files,
            keeper,
            identity,
            policy,
        })
    }

    pub(super) async fn inspect(&self, state: &AppState, episode: i32) -> Result<(), String> {
        let mut info = media_info::inspect(&state.db, &self.keeper)
            .await
            .map_err(error)?;
        if info.identity.cache_key() != self.identity
            || info
                .duration_seconds
                .is_none_or(|d| !d.is_finite() || d <= 0.)
        {
            return Err("The replacement changed or has no verifiable duration".into());
        }
        // External subtitles can change without altering the keeper's identity.
        info.subtitles.retain(|t| !t.external);
        self.policy.validate_minimum(&info)?;
        let slot = content_guard::Slot {
            folder: &self.folder,
            files: &self.files,
            episode,
            allow_repair: true,
            replacement: None,
        };
        if slot
            .inspect(
                &state.db,
                &self.config,
                &self.keeper,
                &info.identity,
                info.duration_seconds,
            )
            .await?
            .is_some()
        {
            return Err("The replacement's episode identity is disputed".into());
        }
        Ok(())
    }

    pub(super) fn policy_stamp(&self) -> Value {
        let p = &self.policy;
        json!({
            "minimum":p.minimum_resolution.as_str(), "target":p.target_resolution.as_str(),
            "minimum_subtitles":p.minimum_subtitle_check, "target_subtitles":p.target_subtitle_check,
            "subtitles":p.required_languages, "subtitle_match":p.language_match,
            "audio":p.required_audio_languages, "audio_match":p.audio_language_match,
            "target_audio":p.target_audio_languages,
        })
    }
}

async fn owner(
    state: &AppState,
    client_id: i64,
    key: &str,
    root: &Path,
) -> Result<FailedIntermediate, String> {
    state
        .client_by_id(client_id)
        .await
        .ok_or("NZBGet client unavailable")?
        .failed_intermediate(key, root)
        .await
}

pub(super) async fn inspect(state: &AppState, id: i64, root: &Path) -> Result<Plan, String> {
    let receipt = {
        let mut db = state.db.acquire().await.map_err(error)?;
        Receipt::read(&mut db, id).await?
    };
    let job = owner(state, receipt.client_id, &receipt.job_key, root).await?;
    let library = Library::read(state, &receipt).await?;
    {
        let mut db = state.db.acquire().await.map_err(error)?;
        receipt.guard(&mut db, &job, &library).await?;
    }
    library.inspect(state, receipt.episode).await?;
    let mut evidence = json!(job);
    evidence["receipt"] = json!(receipt);
    evidence["policy"] = library.policy_stamp();
    Ok(Plan {
        grab_id: id,
        grabbed_at: receipt.grabbed_at,
        series_id: receipt.series_id,
        provider_id: receipt.provider_id,
        release: receipt.release,
        episode: receipt.episode,
        source: job.dest_dir.into(),
        source_identity: String::new(),
        keeper: library.keeper,
        keeper_identity: library.identity,
        keeper_grab: receipt.keeper_grab,
        evidence,
    })
}

fn job(plan: &Plan) -> Result<FailedIntermediate, String> {
    serde_json::from_value(plan.evidence.clone())
        .map_err(|_| "Invalid intermediate evidence".into())
}

pub(super) async fn native(state: &AppState, plan: &Plan) -> Result<(), String> {
    let expected = job(plan)?;
    let source = plan.source.to_str().ok_or("Invalid intermediate path")?;
    let root = plan.source.parent().ok_or("Invalid intermediate root")?;
    let id = plan.evidence["receipt"]["client_id"]
        .as_i64()
        .ok_or("Missing NZBGet owner")?;
    tokio::time::timeout(Duration::from_secs(30), async {
        let rows = download_clients::list_all(&state.db).await.map_err(error)?;
        if !rows.iter().any(|r| {
            r.id == id && r.enabled && r.kind == "nzbget" && r.label.trim() == expected.category
        }) {
            return Err("The owning NZBGet route changed".to_owned());
        }
        for row in rows.iter().filter(|r| r.id != id) {
            let client = state
                .client_by_id(row.id)
                .await
                .filter(|c| row.enabled && c.sonarr_impl_name().eq_ignore_ascii_case(&row.kind))
                .ok_or("A configured download client is unavailable")?;
            client
                .check_retained_source(source, &row.download_path, None)
                .await?;
        }
        if source != expected.dest_dir
            || owner(state, id, &expected.job_key, root).await? != expected
        {
            return Err("The native failure or its folder changed".into());
        }
        Ok(())
    })
    .await
    .map_err(|_| "Timed out checking download ownership")?
}

// The caller holds BEGIN IMMEDIATE. Use a second connection only for the
// existing read-only settings and folder resolution, as in retained_policy.
// Never refresh the probe cache while holding SQLite's writer lease.
pub(super) async fn confirm(
    state: &AppState,
    db: &mut SqliteConnection,
    plan: &Plan,
) -> Result<(), String> {
    let receipt = Receipt::read(db, plan.grab_id).await?;
    let job = job(plan)?;
    if json!(receipt) != plan.evidence["receipt"]
        || receipt.keeper_grab != plan.keeper_grab
        || receipt.episode != plan.episode
        || receipt.grabbed_at != plan.grabbed_at
        || receipt.series_id != plan.series_id
        || receipt.provider_id != plan.provider_id
        || receipt.release != plan.release
        || plan.source.to_str() != Some(&job.dest_dir)
    {
        return Err("Transfer or replacement ownership changed".into());
    }
    let library = tokio::time::timeout(Duration::from_secs(5), Library::read(state, &receipt))
        .await
        .map_err(|_| "Timed out rechecking the library")??;
    if plan.keeper != library.keeper
        || plan.keeper_identity != library.identity
        || library.policy_stamp() != plan.evidence["policy"]
    {
        return Err("The replacement file or effective requirements changed".into());
    }
    receipt.guard(db, &job, &library).await
}

#[cfg(test)]
mod tests;
