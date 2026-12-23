//! Resolve one current copy for the entire retired episode span. A file in
//! another season or a second cut in a different directory is not a match.
use super::{RecycleEntry, RecycleKind, config, media, series};
use crate::services::{language_preferences, media_requirements::Policy};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub(super) struct Current {
    pub path: Result<PathBuf, &'static str>,
    pub policy: Option<Policy>,
}

const MISSING: &str = "No matching episode was found in the tracked release.";
const UNKNOWN: &str = "Could not check the entire release folder.";
const UNTRACKED: &str = "The original release is no longer tracked.";
const UNCLEAR: &str = "The episode could not be matched to one current file.";

pub(super) async fn lookup(
    db: &sqlx::SqlitePool,
    cfg: &config::Config,
    entries: &[RecycleEntry],
) -> HashMap<String, Current> {
    let ids: HashSet<_> = entries
        .iter()
        .filter(|e| e.manifest.kind == RecycleKind::Episode)
        .filter_map(|e| e.manifest.series_id)
        .collect();
    if ids.is_empty() {
        return HashMap::new();
    }
    let Ok(all) = series::get_all(db).await else {
        return HashMap::new();
    };
    let selected: HashMap<_, _> = all
        .iter()
        .filter(|s| ids.contains(&s.id))
        .map(|s| (s.id, media::LibraryFolder::from(s)))
        .collect();
    let folders = selected
        .iter()
        .filter(|(id, folder)| {
            !all.iter().any(|other| {
                other.id != **id && media::library_paths_overlap(&other.folder_name, &folder.name)
            })
        })
        .map(|(id, folder)| (*id, folder.clone()))
        .collect();
    let ids: Vec<_> = selected.keys().copied().collect();
    let (scans, settings) = tokio::join!(
        media::checked_library(cfg.media_root.clone(), folders, true),
        language_preferences::resolve_snapshot(db, cfg, &ids)
    );
    let settings = settings.unwrap_or_default();
    let root = PathBuf::from(&cfg.media_root);
    let inputs: Vec<_> = entries
        .iter()
        .filter(|e| e.manifest.kind == RecycleKind::Episode)
        .map(|e| {
            (
                e.entry_id.clone(),
                e.manifest.series_id,
                PathBuf::from(&e.manifest.original_path),
            )
        })
        .collect();
    tokio::task::spawn_blocking(move || {
        let mut results = HashMap::new();
        // Parse each release's candidates once, even for an entire retired season.
        let mut files = HashMap::new();
        for (id, folder) in &selected {
            let Some(paths) = scans.get(id).and_then(|s| s.media_paths.as_ref()) else {
                continue;
            };
            let base = root.join(&folder.name);
            if !base
                .canonicalize()
                .is_ok_and(|p| root.canonicalize().is_ok_and(|r| p == r.join(&folder.name)))
            {
                continue;
            }
            files.insert(
                *id,
                paths
                    .iter()
                    .filter_map(|p| media::parse_tracked_episode_file(&base.join(p), &base, folder))
                    .collect::<Vec<_>>(),
            );
        }
        for (key, id, old) in inputs {
            let policy = id
                .and_then(|id| settings.get(&id)?.as_ref().ok())
                .map(|p| Policy::from_config(&p.config));
            let path = match id {
                None => Err("The original release was not recorded."),
                Some(id) => match (selected.get(&id), files.get(&id)) {
                    (None, _) => Err(UNTRACKED),
                    (_, None) => Err(UNKNOWN),
                    (Some(folder), Some(current)) => match_current(&root, folder, current, &old),
                },
            };
            results.insert(key, Current { path, policy });
        }
        results
    })
    .await
    .unwrap_or_default()
}

fn match_current(
    root: &Path,
    folder: &media::LibraryFolder,
    files: &[media::EpisodeFile],
    original: &Path,
) -> Result<PathBuf, &'static str> {
    let base = root.join(&folder.name);
    if !original.strip_prefix(&base).is_ok_and(|p| {
        p.components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
    }) {
        return Err("The original location no longer matches this release folder.");
    }
    let retired = media::parse_tracked_episode_file(original, &base, folder).ok_or(UNCLEAR)?;
    let mut found = None;
    for current in files {
        if retired.season_number.unwrap_or(1) != current.season_number.unwrap_or(1)
            || retired.is_special != current.is_special
            || current.episode_last < retired.episode_number
            || current.episode_number > retired.episode_last
        {
            continue;
        }
        let path = base.join(&current.filename);
        // A bare E06 in Extras or Season 02 cannot stand in for Season 01.
        // Count cross-directory overlaps as ambiguous even if one is local.
        if path.parent() != original.parent()
            || found.is_some()
            || media::is_stream_stub(&current.filename)
            || retired.episodes() != current.episodes()
            || !path.symlink_metadata().is_ok_and(|m| m.is_file())
            || !path.canonicalize().is_ok_and(|p| {
                root.canonicalize()
                    .is_ok_and(|r| p == r.join(&folder.name).join(&current.filename))
            })
        {
            return Err(UNCLEAR);
        }
        found = Some(path);
    }
    found.ok_or(MISSING)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn compares_renamed_episodes_and_refuses_overlapping_editions() {
        let tmp = tempfile::tempdir().unwrap();
        let folder = "Franchise/Season Two";
        let release = media::LibraryFolder::from(folder);
        let dir = tmp.path().join(folder).join("Season 01");
        std::fs::create_dir_all(&dir).unwrap();
        let old = dir.join("Example - S01E06 - Original.mkv");
        let new = dir.join("Example - E06 - New.mkv");
        std::fs::write(&new, b"video").unwrap();
        let files = || {
            std::fs::read_dir(&dir)
                .unwrap()
                .filter_map(|e| {
                    media::parse_tracked_episode_file(
                        &e.unwrap().path(),
                        &tmp.path().join(folder),
                        &release,
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            match_current(tmp.path(), &release, &files(), &old).unwrap(),
            new
        );
        std::fs::write(dir.join("Example - S01E05-E06.mkv"), b"other").unwrap();
        assert!(match_current(tmp.path(), &release, &files(), &old).is_err());
        assert!(
            match_current(
                tmp.path(),
                &release,
                &files(),
                &tmp.path().join("Other/Example - E06.mkv")
            )
            .is_err()
        );
    }
}
