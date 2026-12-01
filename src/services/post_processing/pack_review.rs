//! Verify every TV source in a reviewed pack before the first file operation.
use std::collections::HashMap;
use std::path::Path;

use crate::AppState;
use crate::models::{
    config::Config, grabbed_torrents::migration_replay::ReplayFile, reviewed_pack::Plan, series,
};
use crate::services::download_client::DownloadFile;
use crate::services::{language_preferences, media, media_info};

use super::{resolves_to_file_inside, subtitle_guard};

pub(super) async fn preflight(
    state: &AppState,
    cfg: &Config,
    plan: &Plan,
    bound: &HashMap<usize, &ReplayFile>,
    files: &[DownloadFile],
    source_base: &Path,
) -> Result<HashMap<usize, media_info::FileIdentity>, String> {
    let root = tempfile::Builder::new()
        .prefix("ryokan-pack-check-")
        .tempdir()
        .map_err(|e| format!("Import protection: cannot stage pack checks: {e}"))?;
    let mut identities = HashMap::new();
    let mut owners = HashMap::new();
    let parent = plan.parent;
    for (&index, route) in bound {
        if let std::collections::hash_map::Entry::Vacant(slot) = owners.entry(route.series_id) {
            let owner = series::get_by_id(&state.db, route.series_id)
                .await
                .map_err(|e| format!("Episode mapping: cannot read pack owner: {e}"))?
                .ok_or("Episode mapping: pack owner is no longer in the library")?;
            slot.insert(owner);
        }
        let owner = &owners[&route.series_id];
        if route.anilist_id != owner.anilist_id
            || (owner.id == parent
                && (!media::is_tv_format(&owner.format)
                    || owner.episodes != Some(plan.parent_episode_count)))
            || (owner.id != parent && (owner.format != "MOVIE" || route.first != 1))
        {
            return Err("Episode mapping: the reviewed pack release identity changed".into());
        }
        if route.series_id != parent {
            continue;
        }
        let source = source_base.join(&route.name);
        if !resolves_to_file_inside(&source, source_base) {
            return Err(
                "Import protection: a reviewed TV file is not available in its download folder"
                    .into(),
            );
        }
        let metadata = tokio::fs::metadata(&source).await.map_err(|e| {
            format!(
                "Import protection: cannot read TV episode {}: {e}",
                route.first
            )
        })?;
        if metadata.len() != files[index].size as u64 {
            return Err(format!(
                "Import protection: TV episode {} size changed",
                route.first
            ));
        }
        let identity = media_info::FileIdentity::from_metadata(&metadata).map_err(|e| {
            format!(
                "Import protection: cannot identify TV episode {}: {e}",
                route.first
            )
        })?;
        identities.insert(index, identity);
    }

    let mut episodes: Vec<_> = identities.keys().copied().collect();
    episodes.sort_by_key(|index| bound[index].first);
    let parent_release = &owners[&parent];
    let library = media::library_slots(
        cfg.media_root.clone(),
        [parent_release.folder_name.clone()].into(),
    )
    .await;
    let present = library
        .get(&parent_release.folder_name)
        .ok_or("Import protection: the reviewed TV library folder could not be checked")?;
    let chosen: std::collections::HashSet<_> = episodes.iter().map(|i| bound[i].first).collect();
    if (1..=plan.parent_episode_count).any(|ep| !present.contains(&ep) && !chosen.contains(&ep)) {
        return Err("Import protection: the pack no longer covers every missing TV episode".into());
    }
    let effective = language_preferences::effective_config(&state.db, cfg, parent)
        .await
        .map_err(|e| format!("Import protection: cannot resolve pack requirements: {e}"))?;
    if !effective.media_requirements_enabled {
        return Err(
            "Import protection: the reviewed TV release needs active media requirements".into(),
        );
    }
    for index in episodes {
        let route = bound[&index];
        let source = source_base.join(&route.name);
        let placeholder = root.path().join(format!("episode-{}.mkv", route.first));
        let candidates: Vec<_> = files
            .iter()
            .filter(|file| {
                plan.sidecars.get(&file.name) == Some(&route.name)
                    && file.wanted
                    && file.progress == 1.0
            })
            .map(|file| source_base.join(&file.name))
            .filter(|path| resolves_to_file_inside(path, source_base))
            .collect();
        let total_videos = files
            .iter()
            .filter(|file| super::is_video_file(&file.name))
            .count();
        subtitle_guard::prepare(
            &state.db,
            &effective,
            &source,
            &placeholder,
            &candidates,
            None,
            total_videos,
        )
        .await
        .map_err(|e| {
            format!(
                "Import protection: TV episode {} did not pass the pack check. {e}",
                route.first
            )
        })?;
    }
    // The check must still refer to the same data when the import starts.
    for (&index, expected) in &identities {
        let source = source_base.join(&bound[&index].name);
        if !same_file(&source, expected).await {
            return Err(
                "Import protection: a reviewed TV file changed during pack verification".into(),
            );
        }
    }
    Ok(identities)
}

pub(super) async fn same_file(path: &Path, expected: &media_info::FileIdentity) -> bool {
    tokio::fs::metadata(path)
        .await
        .ok()
        .and_then(|metadata| media_info::FileIdentity::from_metadata(&metadata).ok())
        .is_some_and(|current| current == *expected)
}

pub(super) async fn current_movie_matches(path: &Path, expected: &str) -> bool {
    tokio::fs::metadata(path)
        .await
        .ok()
        .and_then(|metadata| media_info::FileIdentity::from_metadata(&metadata).ok())
        .is_some_and(|identity| identity.cache_key() == expected)
}
