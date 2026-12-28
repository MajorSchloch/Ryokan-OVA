//! Commit at the already indexed path. No code in this branch unlinks
//! that video, including the rollback path.
use super::{Config, FileIdentity, Replacement, RequiredSubtitleImport, SqlitePool, recycle};
use crate::models::grabbed_torrents::GrabbedTorrent;
use crate::services::media::EpisodeSpan;
use std::path::Path;
use std::{collections::HashMap, path::PathBuf};
use tokio::fs;

const FAILED: &str = "Import protection: could not safely publish the Jellyfin replacement";

fn track(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "srt"
            | "ass"
            | "ssa"
            | "vtt"
            | "sup"
            | "sub"
            | "idx"
            | "smi"
            | "mka"
            | "aac"
            | "ac3"
            | "eac3"
            | "flac"
            | "mp3"
            | "opus"
            | "wav"
    )
}

type Tracks = HashMap<PathBuf, FileIdentity>;

impl RequiredSubtitleImport {
    // All tracks owned by this stem plus verified staging files. Re-scan
    // after the HTTP wait so a late sidecar cannot join another edition.
    pub(super) async fn tracks(&self, path: &Path) -> Result<Tracks, String> {
        let path = path.to_owned();
        let paths = tokio::task::spawn_blocking(move || recycle::helpers::companions(&path))
            .await
            .map_err(|_| FAILED)?;
        let mut ids = Tracks::new();
        for path in paths
            .iter()
            .filter(|p| track(p))
            .chain(self.sidecars.iter().map(|(p, _)| p))
        {
            ids.insert(path.clone(), super::replacement::identity(path).await?);
        }
        Ok(ids)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn publish(
        &mut self,
        db: &SqlitePool,
        cfg: &Config,
        plan: &Replacement,
        staged: &FileIdentity,
        tracks: &Tracks,
        series_id: i64,
        title: &str,
        reason: &str,
    ) -> Result<(), String> {
        // Staged subtitle filenames use today's naming template. The live
        // filename may predate it. Rebind the suffix to the registered stem.
        let stem = self
            .dest_video
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or(FAILED)?;
        for (_, to) in &mut self.sidecars {
            let suffix = to
                .file_name()
                .and_then(|s| s.to_str())
                .and_then(|s| s.strip_prefix(stem))
                .filter(|s| s.starts_with('.'))
                .ok_or(FAILED)?;
            let mut name = plan.previous.file_stem().ok_or(FAILED)?.to_owned();
            name.push(suffix);
            *to = plan.previous.with_file_name(name);
            if !track(to) {
                return Err(FAILED.into());
            }
        }
        let old_stem = plan.previous.with_extension("");
        let belongs = |path: &Path| {
            path.file_name()
                .and_then(|s| s.to_str())
                .and_then(|s| s.strip_prefix(old_stem.file_name()?.to_str()?))
                .is_some_and(|tail| tail.starts_with(['.', '-']))
        };
        // Do not touch another episode, a custom image, or the NFO that
        // proves this episode's identity to Companion during a scan.
        let stale: Vec<_> = self
            .backups
            .iter()
            .filter(|(_, path)| {
                track(path) && belongs(path) && !self.sidecars.iter().any(|(_, to)| to == path)
            })
            .map(|(_, p)| p.clone())
            .collect();
        for (_, to) in &self.sidecars {
            if !self.backups.iter().any(|(_, p)| p == to)
                && !matches!(fs::symlink_metadata(to).await,Err(e) if e.kind()==std::io::ErrorKind::NotFound)
            {
                return Err(FAILED.into());
            }
        }

        let backup = recycle::preserve_episode(
            db,
            &cfg.recycle_bin_path,
            series_id,
            title,
            &plan.previous,
            reason,
        )
        .await
        .map_err(|e| format!("{FAILED}: {e}"))?;
        // A recovery copy can take minutes on another volume. Reconfirm
        // after that work before publishing the private recovery entry.
        if !cfg.recycle_bin_path.trim().is_empty() && !plan.ready(cfg, staged).await? {
            return Err(FAILED.into());
        }
        plan.recheck(db, staged).await?;
        self.check_placement(&plan.staged).await?;
        if self.tracks(&plan.previous).await? != *tracks {
            return Err(format!("{FAILED}: external tracks changed"));
        }
        let commit = async {
            self.commit_sidecars(false).await?;
            for path in stale {
                fs::remove_file(&path).await.map_err(|e| e.to_string())?;
                self.installed.push(path);
            }
            plan.recheck(db, staged).await?;
            backup
                .commit(db)
                .await
                .map_err(|e| format!("{FAILED}: {e}"))?;
            plan.recheck(db, staged).await?;
            fs::rename(&plan.staged, &plan.previous)
                .await
                .map_err(|e| e.to_string())
        }
        .await;
        if let Err(error) = commit {
            for path in self.installed.iter().rev() {
                let ours = match self.sidecars.iter().find(|(_, to)| to == path) {
                    Some((from, _)) => {
                        super::replacement::identity(path).await.ok().as_ref() == tracks.get(from)
                    }
                    None => {
                        matches!(fs::symlink_metadata(path).await,Err(e) if e.kind()==std::io::ErrorKind::NotFound)
                    }
                };
                if !ours {
                    let dir = self.dir.take().unwrap().keep();
                    return Err(format!(
                        "{FAILED}: external track changed. Recovery copies remain in {}",
                        dir.display()
                    ));
                }
                let restored = match self.backups.iter().find(|(_, p)| p == path) {
                    Some((backup, _)) => fs::rename(backup, path).await,
                    None => fs::remove_file(path).await,
                };
                if let Err(recovery) = restored {
                    let dir = self.dir.take().unwrap().keep();
                    return Err(format!(
                        "{FAILED}: {error}. Restore tracks from {}: {recovery}",
                        dir.display()
                    ));
                }
            }
            return Err(format!("{FAILED}: {error}"));
        }
        self.dest_video = plan.previous.clone();
        Ok(())
    }
}

#[derive(serde::Deserialize)]
pub(in crate::services::post_processing) struct Completed {
    #[serde(skip)]
    series: i64,
    pack_source: PathBuf,
    pack_source_identity: Option<String>,
    episodes: Vec<i32>,
    installed_path: PathBuf,
    installed_identity: String,
}

impl Completed {
    pub(in crate::services::post_processing) async fn matches(
        &self,
        series: i64,
        old: &[(PathBuf, EpisodeSpan)],
        first: i32,
        last: i32,
        source: &Path,
    ) -> bool {
        let [(current, span)] = old else { return false };
        if self.series != series
            || &self.installed_path != current
            || span.first != first
            || span.last != last
            || !self.episodes.iter().copied().eq(first..=last)
            || !super::replacement::identity(current)
                .await
                .is_ok_and(|id| id.cache_key() == self.installed_identity)
        {
            return false;
        }
        match &self.pack_source_identity {
            Some(key) => super::replacement::identity(source)
                .await
                .is_ok_and(|id| &id.cache_key() == key),
            None => {
                matches!(fs::symlink_metadata(source).await,Err(e) if e.kind()==std::io::ErrorKind::NotFound)
            }
        }
    }
}

pub(in crate::services::post_processing) async fn completed_files(
    db: &SqlitePool,
    grab: &GrabbedTorrent,
) -> Result<HashMap<PathBuf, Completed>, String> {
    let mut files = HashMap::new();
    let prefix = format!("import:{}:{}:", grab.id, grab.grabbed_at);
    let rows: Vec<(i64,String)> = sqlx::query_as(
        "SELECT series_id,detail FROM library_activity WHERE grab_id=? AND operation_key GLOB ?
         AND action IN ('Imported','Upgraded') AND json_valid(detail) AND json_type(detail,'$.pack_source')='text'")
        .bind(grab.id).bind(format!("{prefix}*")).fetch_all(db).await.map_err(|e|format!("{FAILED}: cannot verify earlier pack imports: {e}"))?;
    for (series, detail) in rows {
        let mut file: Completed = serde_json::from_str(&detail).map_err(|_| FAILED)?;
        file.series = series;
        if files.insert(file.pack_source.clone(), file).is_some() {
            return Err(FAILED.into());
        }
    }
    Ok(files)
}
