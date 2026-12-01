//! A user-approved plan for one existing native torrent. Old grab routes
//! remain available for history but do not control this import.
use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::models::grabbed_torrents::migration_replay::{ReplayFile, ReplayPlan};
use crate::services::download_client::DownloadFile;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub version: u32,
    pub parent: i64,
    pub parent_episode_count: i32,
    pub client_id: i64,
    pub hash: String,
    pub grabbed_at: String,
    pub manifest: BTreeMap<String, i64>,
    pub routes: ReplayPlan,
    pub sidecars: BTreeMap<String, String>,
    /// Existing files may change only if they still have this identity.
    pub incumbents: BTreeMap<String, String>,
    /// An explicit approval may replace an equal-quality movie edition.
    pub approved_movies: Vec<String>,
}

impl Plan {
    pub fn validate(&self) -> Result<(), String> {
        self.routes.validate()?;
        if self.version != 1
            || self.parent <= 0
            || !(1..=500).contains(&self.parent_episode_count)
            || self.client_id <= 0
            || self.hash.len() != 40
            || !self.hash.bytes().all(|b| b.is_ascii_hexdigit())
            || self.manifest.len() > 2000
            || !self.routes.files.iter().any(|f| f.series_id == self.parent)
            || self.routes.files.iter().any(|f| {
                self.manifest.get(&f.name).is_none_or(|&size| size <= 0)
                    || f.season != 1
                    || f.first != f.last
                    || (f.series_id == self.parent
                        && (f.first > self.parent_episode_count
                            || self.incumbents.contains_key(&f.name)))
            })
            || self
                .incumbents
                .keys()
                .any(|name| !self.routes.files.iter().any(|f| &f.name == name))
            || self
                .approved_movies
                .iter()
                .any(|name| !self.incumbents.contains_key(name))
            || self.sidecars.iter().any(|(name, video)| {
                self.manifest.get(name).is_none_or(|&size| size <= 0)
                    || !self.routes.files.iter().any(|f| &f.name == video)
                    || !crate::services::reviewed_pack::subtitle_companion(video, name)
            })
        {
            return Err("Episode mapping: invalid reviewed pack plan".into());
        }
        Ok(())
    }

    pub fn bind(&self, files: &[DownloadFile]) -> Result<HashMap<usize, &ReplayFile>, String> {
        self.validate()?;
        let current: BTreeMap<_, _> = files.iter().map(|f| (f.name.clone(), f.size)).collect();
        if current.len() != files.len() || current != self.manifest {
            return Err("Episode mapping: the reviewed pack manifest changed".into());
        }
        let current: Vec<_> = files
            .iter()
            .enumerate()
            .filter(|(_, f)| !self.sidecars.contains_key(&f.name))
            .map(|(i, f)| (i, f.name.as_str(), f.wanted))
            .collect();
        let selected = self.routes.bind_files(&current)?;
        if selected.len() != self.routes.files.len()
            || files
                .iter()
                .any(|file| self.sidecars.contains_key(&file.name) && !file.wanted)
        {
            return Err("Episode mapping: the reviewed pack selection changed".into());
        }
        Ok(selected)
    }
}

pub async fn migrate(db: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS reviewed_pack_plans (
             grab_id INTEGER PRIMARY KEY REFERENCES grabbed_torrents(id) ON DELETE CASCADE,
             plan TEXT NOT NULL
         )",
    )
    .execute(db)
    .await?;
    Ok(())
}

pub async fn get(db: &SqlitePool, grab_id: i64) -> Result<Option<Plan>, String> {
    let json: Option<String> =
        sqlx::query_scalar("SELECT plan FROM reviewed_pack_plans WHERE grab_id=?")
            .bind(grab_id)
            .fetch_optional(db)
            .await
            .map_err(|e| format!("Episode mapping: cannot read pack review: {e}"))?;
    json.map(|json| {
        let plan: Plan = serde_json::from_str(&json)
            .map_err(|e| format!("Episode mapping: invalid pack review: {e}"))?;
        plan.validate()?;
        Ok(plan)
    })
    .transpose()
}

pub async fn save(db: &SqlitePool, grab_id: i64, plan: &Plan) -> Result<(), String> {
    plan.validate()?;
    let json = serde_json::to_string(plan).map_err(|e| e.to_string())?;
    let mut tx = db.begin().await.map_err(|e| e.to_string())?;
    let row = sqlx::query(
        "INSERT INTO reviewed_pack_plans (grab_id,plan)
         SELECT id,?1 FROM grabbed_torrents
         WHERE id=?2 AND state='pending' AND is_batch=1 AND lower(hash)=?3
             AND series_id=?4 AND download_client_id=?5 AND grabbed_at=?6 AND client_removed_at IS NULL
             AND verification='verified' AND release_mapping IS NULL AND library_migration_bridge IS NULL
         ON CONFLICT(grab_id) DO NOTHING",
    )
    .bind(&json)
    .bind(grab_id)
    .bind(&plan.hash)
    .bind(plan.parent)
    .bind(plan.client_id)
    .bind(&plan.grabbed_at)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    if row.rows_affected() != 1 {
        return Err("The download changed. Reload the pack preview.".into());
    }
    let episodes =
        serde_json::to_string(&plan.routes.episodes(plan.parent)).map_err(|e| e.to_string())?;
    sqlx::query("UPDATE grabbed_torrents SET episode_numbers=? WHERE id=?")
        .bind(episodes)
        .bind(grab_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, wanted: bool) -> DownloadFile {
        DownloadFile {
            name: name.into(),
            size: 100,
            progress: 1.0,
            wanted,
        }
    }

    fn plan() -> (Plan, Vec<DownloadFile>) {
        let video = "Pack/Show - 01.mkv";
        let subtitle = "Pack/Show - 01.en.srt";
        let files = vec![
            file(video, true),
            file(subtitle, true),
            file("Pack/Movie.mkv", false),
        ];
        let plan = Plan {
            version: 1,
            parent: 4,
            parent_episode_count: 1,
            client_id: 1,
            hash: "a".repeat(40),
            grabbed_at: "now".into(),
            manifest: files.iter().map(|f| (f.name.clone(), f.size)).collect(),
            routes: ReplayPlan {
                version: 1,
                files: vec![ReplayFile {
                    name: video.into(),
                    series_id: 4,
                    anilist_id: 9,
                    season: 1,
                    first: 1,
                    last: 1,
                    resolution: "1080p".into(),
                    source: String::new(),
                    title: String::new(),
                    release_group: String::new(),
                }],
            },
            sidecars: [(subtitle.into(), video.into())].into(),
            incumbents: BTreeMap::new(),
            approved_movies: Vec::new(),
        };
        (plan, files)
    }

    #[test]
    fn reviewed_pack_requires_the_complete_manifest_and_exact_native_selection() {
        let (plan, mut files) = plan();
        assert_eq!(plan.bind(&files).unwrap().len(), 1);
        files.swap(0, 2);
        assert_eq!(plan.bind(&files).unwrap()[&2].first, 1);
        files[0].wanted = true;
        assert!(plan.bind(&files).is_err());
        files[0].wanted = false;
        files[1].wanted = false;
        assert!(plan.bind(&files).is_err());
        files[1].wanted = true;
        files[0].size += 1;
        assert!(plan.bind(&files).is_err());
    }

    #[tokio::test]
    async fn reviewed_pack_plan_is_save_once_and_bound_to_the_grab_generation() {
        let db = crate::test_support::in_memory_pool().await;
        let parent = crate::test_support::seed_series(&db, 9, "Show").await;
        let (mut plan, _) = plan();
        plan.parent = parent;
        plan.routes.files[0].series_id = parent;
        let id = crate::models::grabbed_torrents::record_grab(
            &db,
            &plan.hash,
            "Pack",
            parent,
            &[],
            true,
        )
        .await
        .unwrap()
        .unwrap();
        sqlx::query(
            "UPDATE grabbed_torrents SET download_client_id=1,verification='verified' WHERE id=?",
        )
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
        assert!(save(&db, id, &plan).await.is_err());
        let grab = crate::models::grabbed_torrents::get_by_id(&db, id)
            .await
            .unwrap()
            .unwrap();
        plan.grabbed_at = grab.grabbed_at;
        save(&db, id, &plan).await.unwrap();
        assert_eq!(
            get(&db, id).await.unwrap().unwrap().routes.episodes(parent),
            vec![1]
        );
        assert!(save(&db, id, &plan).await.is_err());
        assert!(
            crate::models::grabbed_torrents::record_grab(
                &db,
                &plan.hash,
                "Other pack",
                parent,
                &[],
                true
            )
            .await
            .is_err()
        );
    }
}
