//! Immediate retries for a native NZBGet COPY. Only a single eligible
//! episode may be retried. Recheck the same demand under the dispatch locks.
use crate::AppState;
use crate::models::{config, edition_review, episode_tags, pending_grabs, series};
use crate::services::{
    language_preferences, media, media_info::FileIdentity, media_requirements::Policy,
    recent_episodes, upgrade::nzbget_duplicates::Duplicates,
};

#[derive(PartialEq, Eq)]
pub(crate) struct CopyRetry {
    grab_id: i64,
    series_id: i64,
    episode: i32,
    provider: i64,
    folder: std::path::PathBuf,
    incumbent: Option<FileIdentity>,
    allow_pt_upgrades: bool,
    nyaa_route: (bool, Option<i64>),
    requirements: Policy,
}

impl CopyRetry {
    pub(super) async fn capture(
        state: &AppState,
        grab_id: i64,
        series_id: i64,
        episode: i32,
    ) -> Result<Self, String> {
        let db = &state.db;
        let unavailable = |_| "Could not verify the current episode settings";
        let cfg = config::get_config(db)
            .await
            .map_err(unavailable)?
            .filter(|cfg| cfg.auto_redownload_failed && cfg.post_processing_enabled)
            .ok_or("Automatic retry or importing is disabled")?;
        let series = series::get_by_id(db, series_id)
            .await
            .map_err(unavailable)?
            .ok_or("Release removed")?;
        let retry = recent_episodes::retry_policy(db, &cfg, series_id, episode).await?;
        if retry.latest_grab_id != Some(grab_id) || retry.single_file_trial {
            return Err("A newer attempt or a scheduled retry owns this episode".into());
        }
        Duplicates::recorded(state, Some(series_id))
            .await?
            .check_retry(series_id, episode, grab_id)?;
        if recent_episodes::has_pending(db, series_id, episode).await?
            || pending_grabs::has_selection_for_series(db, series_id)
                .await
                .map_err(unavailable)?
            || episode_tags::get_for_series(db, series_id)
                .await
                .map_err(unavailable)?
                .get(&episode)
                .is_some_and(|tag| tag.manual_override || tag.state == "grabbed")
            || !edition_review::for_episode(db, series_id, episode)
                .await
                .map_err(unavailable)?
                .is_empty()
        {
            return Err("A download, selection, override or review protects this episode".into());
        }
        let cfg = language_preferences::effective_config(db, &cfg, series_id).await?;
        let requirements = Policy::from_config(&cfg);
        let folder = std::path::Path::new(&cfg.media_root).join(&series.folder_name);
        let files = media::scan_series_folder_for_import(&cfg.media_root, (&series).into()).await?;
        let mut owners = files
            .iter()
            .filter(|f| f.is_own_season() && f.holds(episode));
        let incumbent = if let Some(file) = owners.next() {
            if !series.allow_upgrades
                || !requirements.enabled
                || file.is_multi_episode()
                || owners.next().is_some()
            {
                return Err("Existing media is protected from automatic replacement".into());
            }
            let meta = tokio::fs::symlink_metadata(folder.join(&file.filename))
                .await
                .map_err(|_| "Existing file could not be verified")?;
            if !meta.is_file() {
                return Err("Existing file is not a regular video".into());
            }
            Some(
                FileIdentity::from_metadata(&meta)
                    .map_err(|_| "Existing file identity is unavailable")?,
            )
        } else {
            if !recent_episodes::monitored_aired_episodes(db, series_id, series.anilist_id)
                .await
                .map_err(unavailable)?
                .contains(&episode)
            {
                return Err("Episode is unmonitored or has not aired".into());
            }
            None
        };
        Ok(Self {
            grab_id,
            series_id,
            episode,
            provider: series.anilist_id,
            folder,
            incumbent,
            allow_pt_upgrades: series.allow_pt_upgrades,
            nyaa_route: (cfg.nyaa_enabled, cfg.nyaa_download_client_id),
            requirements,
        })
    }

    pub(crate) fn matches(
        &self,
        provider: i64,
        episode: i32,
        is_upgrade: bool,
        requirements: &Policy,
    ) -> bool {
        self.provider == provider
            && self.episode == episode
            && self.incumbent.is_some() == is_upgrade
            && &self.requirements == requirements
    }

    pub(crate) async fn recheck(&self, state: &AppState) -> Result<(), String> {
        let current = Self::capture(state, self.grab_id, self.series_id, self.episode).await?;
        if &current != self {
            return Err("Episode, file or requirements changed during search".into());
        }
        Ok(())
    }
}
