//! One notification batch per import pass. Record placements, not grab claims:
//! a pack can contain skipped files, failed checks and several releases.
use super::{Links, media, sync_layout};
use crate::AppState;
use crate::models::log::LogCategory;
use crate::services::jellyfin::{MediaUpdate, UpdateType};
use crate::services::{logger, paths};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

#[derive(Default)]
pub(crate) struct ImportUpdates(BTreeMap<PathBuf, (String, UpdateType)>);

impl ImportUpdates {
    pub(crate) fn installed(
        &mut self,
        folder: &str,
        installed: &Path,
        previous: &[(PathBuf, media::EpisodeSpan)],
    ) {
        for (old, _) in previous {
            self.0
                .insert(old.clone(), (folder.into(), UpdateType::Deleted));
        }
        let kind = if self.0.contains_key(installed) {
            UpdateType::Modified
        } else {
            UpdateType::Created
        };
        self.0.insert(installed.to_owned(), (folder.into(), kind));
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn project(&self, root: &Path, visible: &Path, links: Option<&Links>) -> Vec<MediaUpdate> {
        if !visible.is_absolute() || visible.components().any(|c| c == Component::ParentDir) {
            return Vec::new();
        }
        // Reverse the committed view once for an entire pack or bulk import.
        // Missing and ambiguous aliases are both unsafe to guess.
        let aliases = links.map(|links| {
            let mut by_release = BTreeMap::new();
            for (alias, folder) in links {
                by_release
                    .entry(folder.as_str())
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some(alias.as_str()));
            }
            by_release
        });
        self.0
            .iter()
            .filter_map(|(path, (folder, kind))| {
                if !media::usable_library_path(folder) {
                    return None;
                }
                let suffix = path.strip_prefix(root.join(folder)).ok()?;
                if suffix.as_os_str().is_empty()
                    || !suffix
                        .components()
                        .all(|p| matches!(p, Component::Normal(_)))
                {
                    return None;
                }
                let release = match &aliases {
                    None => folder.as_str(),
                    Some(index) => index
                        .get(folder.as_str())?
                        .filter(|alias| media::usable_folder_name(alias))?,
                };
                let target = visible.join(release).join(suffix);
                Some(MediaUpdate {
                    path: target.to_str()?.into(),
                    update_type: *kind,
                })
            })
            .collect()
    }

    /// The view and companion catalog must be ready before Jellyfin looks up
    /// any path. Keep synchronizing them even without a configured API key.
    pub(crate) async fn publish(self, state: &AppState, media_root: &str) {
        let db = &state.db;
        let links = match sync_layout(db, media_root).await {
            Ok((_, links)) => links,
            Err(e) => {
                logger::error(
                    db,
                    LogCategory::PostProcess,
                    "Jellyfin view synchronization failed after import",
                    &e,
                )
                .await;
                return;
            }
        };
        let Some(client) = state.jellyfin.read().await.clone() else {
            return;
        };
        if self.is_empty() {
            return;
        }
        let visible = paths::env_nonblank("RYOKAN_JELLYFIN_LIBRARY_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(media_root));
        let updates = self.project(Path::new(media_root), &visible, links.as_ref());
        if updates.len() < self.0.len() {
            logger::warn(
                db,
                LogCategory::PostProcess,
                "Some imported paths could not be mapped to Jellyfin",
                &format!(
                    "Skipped {} paths. Check the Jellyfin library mount and view aliases.",
                    self.0.len() - updates.len()
                ),
            )
            .await;
        }
        if updates.is_empty() {
            return;
        }
        match client.report_updates(&updates).await {
            Ok(()) => {
                logger::info(
                    db,
                    LogCategory::PostProcess,
                    "Jellyfin accepted media updates",
                    &format!("{} changed video paths", updates.len()),
                )
                .await
            }
            Err(e) => {
                logger::warn(
                    db,
                    LogCategory::PostProcess,
                    "Jellyfin media update failed after import",
                    &format!("{e}. Check Jellyfin and run a manual refresh if needed."),
                )
                .await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::series;
    use crate::services::jellyfin_view::{sync_layout_with_paths, sync_with_paths, tests::setup};

    #[tokio::test]
    async fn jellyfin_uses_committed_alias_and_visible_mount_even_if_links_did_not_change() {
        let (_temp, db, root, view, source, id) = setup().await;
        sync_with_paths(&db, root.clone(), view.clone(), source.clone())
            .await
            .unwrap();
        std::fs::create_dir(root.join("Group")).unwrap();
        let folder = "Group/Release";
        std::fs::rename(root.join("Original release (2020)"), root.join(folder)).unwrap();
        series::update_folder(&db, id, folder).await.unwrap();
        let path = root.join(folder).join("Season 01/S01E01.mkv");
        let mut updates = ImportUpdates::default();
        updates.installed(
            folder,
            &path,
            &[(path.clone(), media::EpisodeSpan::single(None, 1))],
        );
        let visible = Path::new("/jellyfin/anime");
        for expected_change in [true, false] {
            let (changed, links) =
                sync_layout_with_paths(&db, root.clone(), view.clone(), source.clone())
                    .await
                    .unwrap();
            assert_eq!(changed, expected_change);
            let projected = updates.project(&root, visible, Some(&links));
            assert_eq!(projected.len(), 1);
            assert_eq!(
                projected[0].path,
                "/jellyfin/anime/Original release (2020)/Season 01/S01E01.mkv"
            );
            assert_eq!(projected[0].update_type, UpdateType::Modified);
        }
        let direct = updates.project(&root, visible, None);
        assert_eq!(
            direct[0].path,
            "/jellyfin/anime/Group/Release/Season 01/S01E01.mkv"
        );
    }

    #[test]
    fn jellyfin_never_guesses_an_alias_or_sends_paths_outside_the_release() {
        let root = Path::new("/media");
        let mut updates = ImportUpdates::default();
        for path in [
            "/downloads/Show/E01.mkv",
            "/media/Show/../Other/E02.mkv",
            "/media/Show 2/E03.mkv",
        ] {
            updates.installed("Show", Path::new(path), &[]);
        }
        assert!(updates.project(root, root, None).is_empty());
        updates.installed("Show", Path::new("/media/Show/Specials/特別.mkv"), &[]);
        assert!(
            updates
                .project(root, Path::new("/library/../downloads"), None)
                .is_empty()
        );
        assert!(updates.project(root, root, Some(&Links::new())).is_empty());
        let ambiguous = Links::from([("A".into(), "Show".into()), ("B".into(), "Show".into())]);
        assert!(updates.project(root, root, Some(&ambiguous)).is_empty());
        let direct = updates.project(root, root, None);
        assert_eq!(direct.len(), 1);
        assert_eq!(direct[0].path, "/media/Show/Specials/特別.mkv");
    }
}
