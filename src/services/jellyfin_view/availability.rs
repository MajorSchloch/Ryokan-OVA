//! Short-lived playback hints, separate from the durable layout and its
//! retirement receipts. A pending upgrade says nothing about the old copy.
//! Only Companion knows what Jellyfin can actually play for a viewer.
use super::{LOCK, STATE, State, error, media};
use crate::{models::monitoring, services::anilist::MAX_PLAUSIBLE_EPISODES};
use serde::Serialize;
use sqlx::SqlitePool;
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

const FILE: &str = ".ryokan-availability.json";
const TEMP: &str = ".ryokan-availability-";
const MAX_BYTES: usize = 8 * 1024 * 1024;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    kind: &'static str,
    schema_version: u8,
    generated_at: i64,
    releases: Vec<Release>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    seasons: Vec<Season>,
}

impl Snapshot {
    fn encode(mut self, limit: usize) -> Result<Vec<u8>, String> {
        let mut json = serde_json::to_vec(&self).map_err(error)?;
        // A display hint must never crowd out the playback boundaries.
        if json.len() > limit && !self.seasons.is_empty() {
            self.seasons.clear();
            json = serde_json::to_vec(&self).map_err(error)?;
        }
        if json.len() > limit {
            return Err("The Jellyfin episode availability exceeds its size limit".into());
        }
        Ok(json)
    }
}

// Display hints only. A standalone season can have no monitored slots.
// Neither the last monitored episode nor the last file defines its length.
#[derive(Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
struct Season {
    source_provider_id: i64,
    alias: String,
    total: Option<i32>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Release {
    source_provider_id: i64,
    alias: String,
    episodes: BTreeMap<i32, String>,
}

async fn snapshot(db: &SqlitePool) -> Result<Snapshot, String> {
    let now = chrono::Utc::now().timestamp();
    let mut tx = db.begin().await.map_err(error)?;
    // Read switches, dates and active ownership in one SQLite snapshot. A
    // routed pack replaces its parent claims completely. Ignore malformed
    // claims rather than guessing from the grab name or its episode range.
    // stamp_completed_seen starts the verification/import window. It does
    // not prove an episode has passed, even if its quality tags look good.
    let rows = sqlx::query_as::<_, (i64, String, i32, String)>(sqlx::AssertSqlSafe(format!(
        "WITH slots AS (
            SELECT series_id,episode_number,1 monitored FROM ({})
            UNION ALL
            SELECT series_id,episode_number,0 FROM ({}) WHERE monitored=0
         ), owners AS (
            SELECT coalesce(r.series_id,g.series_id) series_id,
                   coalesce(r.episode_numbers,g.episode_numbers) numbers,
                   CASE WHEN g.import_wait LIKE 'Import protection:%'
                          OR g.import_wait LIKE 'Episode mapping:%' THEN 1
                        WHEN g.completed_seen_at IS NOT NULL AND g.import_wait IS NULL THEN 3
                        ELSE 2 END phase
            FROM grabbed_torrents g LEFT JOIN grabbed_torrent_series r ON r.grab_id=g.id
            WHERE g.state='pending' AND coalesce(g.verification,'')!='misgrab'
         ), jobs AS (
            SELECT o.series_id,j.value episode_number,MAX(o.phase) phase
            FROM owners o, json_each(CASE WHEN json_valid(o.numbers) THEN o.numbers END) j
            WHERE j.type='integer' AND typeof(j.key)='integer'
            GROUP BY o.series_id,j.value
         )
         SELECT s.anilist_id,a.folder_name,m.episode_number,
                CASE WHEN m.monitored=0 THEN 'unmonitored'
                     WHEN j.phase=3 THEN 'validating'
                     WHEN j.phase=2 THEN 'pending'
                     WHEN j.phase=1 THEN 'held'
                     WHEN s.status IN ('NOT_YET_RELEASED','NOT_YET_AIRED','UPCOMING','UNRELEASED')
                       OR coalesce(t.airing_at,unixepoch(e.aired))>?1
                       THEN 'upcoming'
                     ELSE 'required' END
         FROM slots m JOIN series s ON s.id=m.series_id
         JOIN series_library_aliases a ON a.series_id=s.id
         LEFT JOIN jobs j ON j.series_id=s.id AND j.episode_number=m.episode_number
         LEFT JOIN episode_airings t ON t.series_id=s.id AND t.episode=m.episode_number
         LEFT JOIN series_episode_metadata e ON e.series_id=s.id AND e.episode_number=m.episode_number
         WHERE s.anilist_id BETWEEN -2147483647 AND 2147483647 AND s.anilist_id!=0
           AND m.episode_number BETWEEN 1 AND ?2
           AND (coalesce(s.episodes,0)<=0 OR m.episode_number<=s.episodes)",
        monitoring::monitored_slots(),
        monitoring::BOUNDED_STATES
    )))
    .bind(now)
    .bind(MAX_PLAUSIBLE_EPISODES)
    .fetch_all(&mut *tx)
    .await
    .map_err(error)?;

    let mut seasons = sqlx::query_as::<_, Season>(
        "SELECT s.anilist_id AS source_provider_id, a.folder_name AS alias,
                CASE WHEN s.episodes BETWEEN 1 AND ?1 THEN s.episodes END AS total
         FROM series s JOIN series_library_aliases a ON a.series_id=s.id
         WHERE s.anilist_id BETWEEN -2147483647 AND 2147483647 AND s.anilist_id!=0
           AND s.format IN ('TV','TV_SHORT','ONA','OVA')
         ORDER BY s.anilist_id",
    )
    .bind(MAX_PLAUSIBLE_EPISODES)
    .fetch_all(&mut *tx)
    .await
    .map_err(error)?;
    tx.commit().await.map_err(error)?;
    let usable = |alias: &str| {
        media::usable_folder_name(alias) && alias.trim() == alias && !alias.starts_with('.')
    };
    seasons.retain(|season| usable(&season.alias));
    let mut releases = BTreeMap::new();
    for (source_provider_id, alias, episode, status) in rows {
        if !usable(&alias) {
            continue;
        }
        let release = releases
            .entry(source_provider_id)
            .or_insert_with(|| Release {
                source_provider_id,
                alias,
                episodes: BTreeMap::new(),
            });
        release.episodes.insert(episode, status);
    }
    Ok(Snapshot {
        kind: "ryokan-availability",
        schema_version: 1,
        generated_at: now,
        releases: releases.into_values().collect(),
        seasons,
    })
}

// The caller has already checked that this is a regular file. Do not let
// an interrupted heartbeat strand the rest of the compatibility view.
pub(super) fn managed(path: &Path) -> Result<bool, String> {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return Ok(false);
    };
    if name != FILE {
        return Ok(name.strip_prefix(TEMP).is_some_and(|suffix| {
            suffix.len() == 12 && suffix.bytes().all(|c| c.is_ascii_alphanumeric())
        }));
    }
    const HEADER: &[u8] = br#"{"kind":"ryokan-availability","schemaVersion":1,"#;
    let mut prefix = [0; HEADER.len()];
    Ok(fs::File::open(path)
        .map_err(error)?
        .read_exact(&mut prefix)
        .is_ok()
        && prefix == HEADER)
}

pub(super) async fn publish(db: &SqlitePool, view: PathBuf) -> Result<(), String> {
    let data = snapshot(db).await?;
    tokio::task::spawn_blocking(move || {
        let path = view.join(FILE);
        let exists = match fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() && managed(&path)? => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            _ => return Err("The Jellyfin availability path is not a managed file".into()),
        };
        let json = data.encode(MAX_BYTES)?;
        let mut file = tempfile::Builder::new()
            .prefix(TEMP)
            .rand_bytes(12)
            .tempfile_in(view)
            .map_err(error)?;
        file.write_all(&json).map_err(error)?;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o644))
            .map_err(error)?;
        if exists {
            file.persist(path).map_err(error)?;
        } else {
            file.persist_noclobber(path).map_err(error)?;
        }
        Ok(())
    })
    .await
    .map_err(error)?
}

/// A monitoring change or download can happen without any catalog write.
/// Never rebuild the guide, scan media or create a missing view on this tick.
pub async fn refresh_companion_availability(db: &SqlitePool) -> Result<(), String> {
    let (Some(view), Some(source)) = (
        crate::services::paths::env_nonblank("RYOKAN_JELLYFIN_VIEW_ROOT"),
        crate::services::paths::env_nonblank("RYOKAN_JELLYFIN_VIEW_SOURCE"),
    ) else {
        return Ok(());
    };
    let Ok(_lock) = LOCK.try_lock() else {
        return Ok(()); // A view sync publishes availability itself.
    };
    refresh_view(db, view.into(), Path::new(&source)).await
}

async fn refresh_view(db: &SqlitePool, view: PathBuf, source: &Path) -> Result<(), String> {
    let path = view.join(STATE);
    if !view.is_absolute() || view.is_symlink() || path.is_symlink() || !path.is_file() {
        return Ok(());
    }
    let root: Option<String> = sqlx::query_scalar("SELECT media_root FROM config WHERE id=1")
        .fetch_optional(db)
        .await
        .map_err(error)?;
    let Some(root) = root.filter(|v| !v.is_empty()) else {
        return Ok(());
    };
    let state: State =
        serde_json::from_slice(&tokio::fs::read(path).await.map_err(error)?).map_err(error)?;
    if state.version != 1
        || state.pending.is_some()
        || state.source_root != source
        || state.media_root != tokio::fs::canonicalize(root).await.map_err(error)?
    {
        return Err("Jellyfin availability requires a synchronized view".into());
    }
    publish(db, view).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        services::jellyfin_view::{COMPANION_CATALOG, sync_with_paths, tests::setup},
        test_support::seed_series,
    };
    use serde_json::{Value, json};

    fn read(view: &Path) -> Value {
        serde_json::from_slice(&fs::read(view.join(FILE)).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn season_lengths_are_independent_of_monitoring_and_exclude_movies() {
        let (_temp, db, root, view, source, id) = setup().await;
        sqlx::query("UPDATE series SET episodes=12,format='TV',monitor_mode='none'")
            .execute(&db)
            .await
            .unwrap();
        sync_with_paths(&db, root, view.clone(), source)
            .await
            .unwrap();
        let data = read(&view);
        assert_eq!(
            data["seasons"],
            json!([{"sourceProviderId":1,"alias":"Original release (2020)","total":12}])
        );
        assert_eq!(data["releases"], json!([]));
        let bytes = snapshot(&db).await.unwrap().encode(100).unwrap();
        let bounded: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(bounded.get("seasons").is_none());
        assert_eq!(bounded["releases"], data["releases"]);
        assert!(snapshot(&db).await.unwrap().encode(1).is_err());
        monitoring::set_episode_monitored(&db, id, 3, true)
            .await
            .unwrap();
        sqlx::query("UPDATE series SET episodes=0,format='ONA'")
            .execute(&db)
            .await
            .unwrap();
        publish(&db, view.clone()).await.unwrap();
        assert_eq!(read(&view)["seasons"][0]["total"], Value::Null);
        sqlx::query("UPDATE series SET episodes=1,format='MOVIE'")
            .execute(&db)
            .await
            .unwrap();
        publish(&db, view.clone()).await.unwrap();
        assert!(read(&view).get("seasons").is_none());
    }

    #[tokio::test]
    async fn switched_off_recaps_are_explicit_and_never_derived_from_gaps() {
        let (_temp, db, root, view, source, id) = setup().await;
        sqlx::query("UPDATE series SET episodes=20, monitor_mode='all'")
            .execute(&db)
            .await
            .unwrap();
        for n in [5, 6, 7, 10, 11, 12, 15, 16, 17, 20, 21] {
            monitoring::set_episode_monitored(&db, id, n, !matches!(n, 6 | 11 | 16 | 21))
                .await
                .unwrap();
        }
        sqlx::query(
            "INSERT INTO episode_airings(series_id,episode,airing_at)VALUES(?,20,unixepoch()+3600)",
        )
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
        sync_with_paths(&db, root.clone(), view.clone(), source.clone())
            .await
            .unwrap();
        let data = read(&view);
        assert_eq!(data["schemaVersion"], 1);
        assert_eq!(data["kind"], "ryokan-availability");
        assert!(
            (chrono::Utc::now().timestamp() - data["generatedAt"].as_i64().unwrap()).abs() < 60
        );
        assert_eq!(
            data["releases"],
            json!([{"sourceProviderId":1,"alias":"Original release (2020)",
             "episodes":{"5":"required","6":"unmonitored","7":"required","10":"required","11":"unmonitored",
                         "12":"required","15":"required","16":"unmonitored","17":"required","20":"upcoming"}}])
        );
        let guide = fs::read(view.join(COMPANION_CATALOG)).unwrap();
        monitoring::set_episode_monitored(&db, id, 6, true)
            .await
            .unwrap();
        sqlx::query("INSERT OR REPLACE INTO config(id,media_root) VALUES(1,?)")
            .bind(root.to_str())
            .execute(&db)
            .await
            .unwrap();
        assert!(refresh_view(&db, view.clone(), &root).await.is_err());
        assert_eq!(read(&view)["releases"][0]["episodes"]["6"], "unmonitored");
        refresh_view(&db, view.clone(), &source).await.unwrap();
        assert_eq!(read(&view)["releases"][0]["episodes"]["6"], "required");
        assert_eq!(fs::read(view.join(COMPANION_CATALOG)).unwrap(), guide);
        assert_eq!(
            fs::metadata(view.join(FILE)).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }

    #[tokio::test]
    async fn unknown_total_never_fills_inferred_slots_between_airings() {
        let (_temp, db, root, view, source, id) = setup().await;
        sqlx::query(
            "UPDATE series SET episodes=0,monitor_mode='all',format='TV',status='RELEASING'",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO episode_airings(series_id,episode,airing_at)
                     VALUES(?1,1,unixepoch()-2400),(?1,3,unixepoch()-1200),(?1,4,unixepoch()+3600)",
        )
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
        monitoring::set_episode_monitored(&db, id, 1, false)
            .await
            .unwrap();
        sync_with_paths(&db, root, view.clone(), source)
            .await
            .unwrap();
        assert_eq!(
            read(&view)["releases"][0]["episodes"],
            json!({"1":"unmonitored","3":"required"})
        );
    }

    #[tokio::test]
    async fn pack_claims_follow_their_actual_owner_without_exposing_download_details() {
        let (_temp, db, root, view, source, id) = setup().await;
        let other = seed_series(&db, -2, "Second").await;
        for series in [id, other] {
            for n in 2..=4 {
                monitoring::set_episode_monitored(&db, series, n, n != 4)
                    .await
                    .unwrap();
            }
        }
        let grab:i64 = sqlx::query_scalar("INSERT INTO grabbed_torrents(series_id,episode_numbers,is_batch) VALUES(?, '[2,3,4]',1) RETURNING id")
            .bind(id).fetch_one(&db).await.unwrap();
        sqlx::query("INSERT INTO grabbed_torrent_series(grab_id,series_id,episode_numbers) VALUES(?,?,'[3]'),(?,?,'[2,4]')")
            .bind(grab).bind(id).bind(grab).bind(other).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO grabbed_torrents(series_id,episode_numbers) VALUES(?, 'broken'),(?, '{\"x\":3}')")
            .bind(id).bind(other).execute(&db).await.unwrap();
        sync_with_paths(&db, root, view.clone(), source)
            .await
            .unwrap();
        let data = read(&view);
        assert_eq!(data["releases"][0]["sourceProviderId"], -2);
        assert_eq!(
            data["releases"][0]["episodes"],
            json!({"2":"pending","3":"required","4":"unmonitored"})
        );
        assert_eq!(
            data["releases"][1]["episodes"],
            json!({"2":"required","3":"pending","4":"unmonitored"})
        );
        for (wait, state, phase) in [
            (None, "pending", "validating"),
            (Some("Episode mapping: private data"), "pending", "held"),
            (None, "imported", "required"),
        ] {
            sqlx::query("UPDATE grabbed_torrents SET completed_seen_at=CURRENT_TIMESTAMP, import_wait=?, state=? WHERE id=?")
                .bind(wait).bind(state).bind(grab).execute(&db).await.unwrap();
            publish(&db, view.clone()).await.unwrap();
            let data = read(&view);
            assert_eq!(data["releases"][0]["episodes"]["2"], phase);
            assert_eq!(data["releases"][1]["episodes"]["3"], phase);
            assert!(!data.to_string().contains("private"));
        }
    }

    #[tokio::test]
    async fn interrupted_write_never_stalls_sync_or_overwrites_a_foreign_file() {
        let (_temp, db, root, view, source, _) = setup().await;
        sync_with_paths(&db, root.clone(), view.clone(), source.clone())
            .await
            .unwrap();
        let temp = view.join(format!("{TEMP}abcdefghijkl"));
        fs::write(&temp, b"partial").unwrap();
        assert!(
            !sync_with_paths(&db, root.clone(), view.clone(), source.clone())
                .await
                .unwrap()
        );
        assert_eq!(fs::read(&temp).unwrap(), b"partial");
        let path = view.join(FILE);
        fs::write(&path, b"foreign").unwrap();
        assert!(publish(&db, view.clone()).await.is_err());
        assert!(
            sync_with_paths(&db, root.clone(), view.clone(), source.clone())
                .await
                .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), b"foreign");
        let outside = root.join("foreign");
        fs::rename(&path, &outside).unwrap();
        std::os::unix::fs::symlink(&outside, &path).unwrap();
        assert!(publish(&db, view.clone()).await.is_err());
        assert!(sync_with_paths(&db, root, view, source).await.is_err());
        assert!(path.is_symlink());
        assert_eq!(fs::read(&outside).unwrap(), b"foreign");
    }
}
