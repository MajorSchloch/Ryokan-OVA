//! Refresh stream facts without reclassifying the source or changing any tags.
//! This runs after the import lock is released, never on a page request.
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use crate::{
    models::config::Config,
    services::source_ffprobe::{self, FileIdentity},
};

use super::LibraryClassifyReport;

pub(super) struct Rechecks {
    root: PathBuf,
    recovery: PathBuf,
    paths: Vec<PathBuf>,
}

impl Rechecks {
    pub(super) fn new(cfg: &Config) -> Self {
        Self {
            root: cfg.media_root.clone().into(),
            recovery: cfg.recycle_bin_path.clone().into(),
            paths: Vec::new(),
        }
    }

    pub(super) fn push(&mut self, folder: &str, filename: &str) {
        self.paths.push(Path::new(folder).join(filename));
    }

    // One stat pass and one narrow query instead of loading every cached
    // stream list or making a database round trip per unchanged file.
    fn identities(self) -> std::io::Result<BTreeMap<String, String>> {
        let root = self.root.canonicalize()?;
        let recovery = if !self.recovery.as_os_str().is_empty() && self.recovery.try_exists()? {
            Some(self.recovery.canonicalize()?)
        } else {
            None
        };
        let mut files = BTreeMap::new();
        for relative in self.paths {
            let path = root.join(relative);
            // Never follow a compatibility link or a link into another title.
            if !path.starts_with(&root)
                || recovery.as_ref().is_some_and(|bin| path.starts_with(bin))
                || path.canonicalize().as_ref().ok() != Some(&path)
            {
                continue;
            }
            if let Some(name) = path.to_str()
                && let Ok(meta) = path.metadata()
                && meta.is_file()
                && let Ok(identity) = FileIdentity::from_metadata(&meta)
            {
                files.insert(name.to_owned(), identity.cache_key());
            }
        }
        Ok(files)
    }

    pub(super) async fn refresh(
        self,
        db: &sqlx::SqlitePool,
        report: &mut LibraryClassifyReport,
    ) -> Result<(), sqlx::Error> {
        if self.paths.is_empty() {
            return Ok(());
        }
        let identities = tokio::task::spawn_blocking(move || self.identities())
            .await
            .map_err(|e| sqlx::Error::Protocol(e.to_string()))??;
        let stale: Vec<String> = sqlx::query_scalar(
            "SELECT j.key FROM json_each(?) j LEFT JOIN media_probe_cache c ON c.path=j.key
             WHERE c.identity IS NOT j.value",
        )
        .bind(serde_json::to_string(&identities).map_err(|e| sqlx::Error::Encode(Box::new(e)))?)
        .fetch_all(db)
        .await?;

        // One child at a time. Revalidate each path after waiting for earlier
        // probes. probe_cached also checks identity before and after ffprobe.
        for path in stale {
            if crate::services::shutdown::stopping() {
                report.recheck_incomplete = true;
                break;
            }
            let video = Path::new(&path);
            if tokio::fs::canonicalize(video).await.as_deref().ok() != Some(video) {
                continue;
            }
            match source_ffprobe::probe_cached(db, video).await {
                Ok(probe) if !probe.cache_hit => {
                    // Probe writes are best effort. Count only facts actually
                    // published for the inspected identity.
                    let saved: bool = sqlx::query_scalar(
                        "SELECT EXISTS(SELECT 1 FROM media_probe_cache WHERE path=? AND identity=?)"
                    ).bind(&path).bind(probe.identity.cache_key()).fetch_one(db).await?;
                    if saved {
                        report.probes_refreshed += 1;
                    } else {
                        report.probes_failed += 1;
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    report.probes_failed += 1;
                    tracing::warn!(%error, %path, "Library file inspection failed");
                    // Missing ffprobe affects every remaining file.
                    if error.code == "spawn_failed" {
                        report.recheck_incomplete = true;
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        models::{config, media_probe_cache},
        services::post_processing::{preservation::fixture, scan_library_for_unclassified},
        test_support::{build_test_app_state, in_memory_pool, seed_series},
    };

    #[test]
    fn rechecks_only_include_local_library_paths_once() {
        let root = tempfile::tempdir().unwrap();
        let series = root.path().join("Show");
        let bin = series.join("recovery");
        std::fs::create_dir_all(&bin).unwrap();
        let video = series.join("E01.mkv");
        std::fs::write(&video, b"example").unwrap();
        std::fs::write(bin.join("E02.mkv"), b"retired").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&video, series.join("E03.mkv")).unwrap();
        let mut batch = Rechecks::new(&Config {
            media_root: root.path().display().to_string(),
            recycle_bin_path: bin.display().to_string(),
            ..Default::default()
        });
        for name in [
            "E01.mkv",
            "E01.mkv",
            "recovery/E02.mkv",
            "E03.mkv",
            "E04.mkv",
        ] {
            batch.push("Show", name);
        }
        let paths = batch.identities().unwrap();
        assert_eq!(paths.len(), 1);
        assert!(paths.contains_key(video.canonicalize().unwrap().to_str().unwrap()));
    }

    #[tokio::test]
    async fn failed_recheck_stays_unverified_and_does_not_replace_cached_evidence() {
        if !fixture::tools_available() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("Show");
        std::fs::create_dir(&folder).unwrap();
        let video = folder.canonicalize().unwrap().join("E02.mkv");
        std::fs::write(&video, b"incomplete video").unwrap();
        let db = in_memory_pool().await;
        media_probe_cache::upsert_identified(&db, video.to_str().unwrap(), "old", 1, "{}").await;
        let mut batch = Rechecks::new(&Config {
            media_root: root.path().display().to_string(),
            ..Default::default()
        });
        batch.push("Show", "E02.mkv");
        let mut report = LibraryClassifyReport::default();
        batch.refresh(&db, &mut report).await.unwrap();
        assert_eq!(
            (
                report.probes_refreshed,
                report.probes_failed,
                report.status()
            ),
            (0, 1, "warn")
        );
        let current = FileIdentity::from_metadata(&video.metadata().unwrap()).unwrap();
        assert!(
            media_probe_cache::get_identified(&db, video.to_str().unwrap(), &current.cache_key())
                .await
                .is_none()
        );
        assert!(
            media_probe_cache::get_identified(&db, video.to_str().unwrap(), "old")
                .await
                .is_some()
        );
    }

    #[tokio::test]
    async fn stale_probe_refreshes_with_upgrades_off_and_preserves_a_manual_override() {
        if !fixture::tools_available() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let series = root.path().join("Show");
        std::fs::create_dir(&series).unwrap();
        let path = series.canonicalize().unwrap().join("Show - E01.mkv");
        let db = in_memory_pool().await;
        config::save_config(
            &db,
            &Config {
                media_root: root.path().display().to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let id = seed_series(&db, 500, "Show").await;
        sqlx::query("UPDATE series SET folder_name='Show', allow_upgrades=0 WHERE id=?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO episode_quality_tags(series_id,episode_number,source,state,manual_override)
                    VALUES (?,1,'bluray','completed',1)").bind(id).execute(&db).await.unwrap();
        media_probe_cache::upsert_identified(&db, path.to_str().unwrap(), "stale", 1, "{}").await;
        fixture::original(root.path(), &path);
        let state = build_test_app_state(db.clone(), None);
        let report = scan_library_for_unclassified(&state).await;
        assert_eq!(
            (
                report.files_classified,
                report.probes_refreshed,
                report.probes_failed
            ),
            (0, 1, 0)
        );
        let current = FileIdentity::from_metadata(&path.metadata().unwrap()).unwrap();
        let raw =
            media_probe_cache::get_identified(&db, path.to_str().unwrap(), &current.cache_key())
                .await
                .unwrap();
        let streams = serde_json::from_str::<serde_json::Value>(&raw).unwrap();
        assert_eq!(streams["streams"][0]["height"], 1080);
        assert_eq!(streams["streams"][1]["tags"]["language"], "jpn");
        assert_eq!(streams["streams"][2]["tags"]["language"], "eng");
        let tag: (String, String, bool) = sqlx::query_as(
            "SELECT source,state,manual_override FROM episode_quality_tags WHERE series_id=?",
        )
        .bind(id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(tag, ("bluray".to_owned(), "completed".to_owned(), true));
        let next = scan_library_for_unclassified(&state).await;
        assert_eq!((next.probes_refreshed, next.probes_failed), (0, 0));
    }
}
