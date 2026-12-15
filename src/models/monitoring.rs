use sqlx::{Row, SqlitePool};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorMode {
    All,
    Future,
    Missing,
    Existing,
    None,
}

impl MonitorMode {
    pub fn as_str(self) -> &'static str {
        match self {
            MonitorMode::All => "all",
            MonitorMode::Future => "future",
            MonitorMode::Missing => "missing",
            MonitorMode::Existing => "existing",
            MonitorMode::None => "none",
        }
    }

    pub fn from_str(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "all" => MonitorMode::All,
            "missing" => MonitorMode::Missing,
            "existing" => MonitorMode::Existing,
            "none" => MonitorMode::None,
            _ => MonitorMode::Future,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            MonitorMode::All => "All Episodes",
            MonitorMode::Future => "Future Episodes",
            MonitorMode::Missing => "Missing Episodes",
            MonitorMode::Existing => "Existing Episodes",
            MonitorMode::None => "None",
        }
    }
}

#[derive(Debug, Clone)]
pub struct EpisodeMonitorState {
    pub episode_number: i32,
    pub monitored: bool,
}

pub async fn replace_series_states(
    db: &SqlitePool,
    series_id: i64,
    states: &[EpisodeMonitorState],
) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    sqlx::query("DELETE FROM episode_monitor_state WHERE series_id = ?")
        .bind(series_id)
        .execute(&mut *tx)
        .await?;

    for state in states {
        sqlx::query(
            "INSERT INTO episode_monitor_state (series_id, episode_number, monitored) VALUES (?, ?, ?)",
        )
        .bind(series_id)
        .bind(state.episode_number)
        .bind(if state.monitored { 1 } else { 0 })
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok(())
}

/// A confirmed total supersedes sparse calendar slots above that total.
/// Preserve dormant switches in case the provider later corrects the count.
pub(crate) const BOUNDED_STATES: &str =
    "SELECT m.series_id,m.episode_number,m.monitored FROM episode_monitor_state m
     JOIN series s ON s.id=m.series_id
     WHERE s.monitor_mode!='all' OR coalesce(s.episodes,0)<=0 OR m.episode_number<=s.episodes";

pub async fn get_series_states(
    db: &SqlitePool,
    series_id: i64,
) -> Result<Vec<EpisodeMonitorState>, sqlx::Error> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT episode_number,monitored FROM ({BOUNDED_STATES}) WHERE series_id=? ORDER BY episode_number"
    )))
    .bind(series_id)
    .fetch_all(db)
    .await?;

    Ok(rows
        .into_iter()
        .map(|row| EpisodeMonitorState {
            episode_number: row.get("episode_number"),
            monitored: row.get::<i64, _>("monitored") != 0,
        })
        .collect())
}

pub async fn set_episode_monitored(
    db: &SqlitePool,
    series_id: i64,
    episode_number: i32,
    monitored: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"INSERT INTO episode_monitor_state (series_id, episode_number, monitored)
           VALUES (?, ?, ?)
           ON CONFLICT(series_id, episode_number) DO UPDATE SET monitored = excluded.monitored"#,
    )
    .bind(series_id)
    .bind(episode_number)
    .bind(if monitored { 1i64 } else { 0i64 })
    .execute(db)
    .await?;
    Ok(())
}

// A release can have a confirmed schedule before it has an episode count.
// Only exact, already aired calendar entries can supply missing monitor rows.
// A sparse schedule is never evidence for a 1..=max range.
pub(crate) fn calendar_slots() -> String {
    format!(
        "SELECT a.series_id,a.episode AS episode_number
         FROM episode_airings a JOIN series s ON s.id=a.series_id
         WHERE s.monitor_mode='all' AND (s.episodes IS NULL OR s.episodes=0)
           AND s.status NOT IN('NOT_YET_RELEASED','NOT_YET_AIRED','UNRELEASED','UPCOMING')
           AND s.format IN('TV','TV_SHORT','ONA','OVA','MOVIE','SPECIAL','MUSIC')
           AND (s.format!='MOVIE' OR a.episode=1)
           AND a.episode BETWEEN 1 AND {} AND a.airing_at BETWEEN 1 AND unixepoch('now')",
        crate::services::anilist::MAX_PLAUSIBLE_EPISODES
    )
}

fn new_calendar_slots() -> String {
    format!(
        "SELECT c.series_id,c.episode_number FROM ({}) c
         WHERE NOT EXISTS (SELECT 1 FROM episode_monitor_state m
                           WHERE m.series_id=c.series_id AND m.episode_number=c.episode_number)",
        calendar_slots()
    )
}

/// Read-only consumers see a newly aired slot even before the next worker tick.
/// A saved episode switch (including off) always wins.
pub(crate) fn monitored_slots() -> String {
    format!(
        "SELECT series_id,episode_number FROM ({BOUNDED_STATES}) WHERE monitored=1
         UNION ALL {}",
        new_calendar_slots()
    )
}

/// Fill in missing rows without resetting the user's episode switches.
pub(crate) async fn reconcile_all(
    db: &SqlitePool,
    tracked: &super::series::Series,
    missing: &[i32],
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO episode_monitor_state(series_id,episode_number,monitored)
         SELECT s.id,j.value,1 FROM series s,json_each(?1) j
         WHERE s.id=?2 AND s.monitor_mode='all' AND s.episodes IS ?3 AND s.anilist_id=?4
         ON CONFLICT(series_id,episode_number) DO NOTHING",
    )
    .bind(serde_json::to_string(missing).map_err(|e| sqlx::Error::Encode(Box::new(e)))?)
    .bind(tracked.id)
    .bind(tracked.episodes)
    .bind(tracked.anilist_id)
    .execute(db)
    .await?;
    Ok(())
}

pub(crate) async fn record_aired_slots(db: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO episode_monitor_state(series_id,episode_number,monitored)
         SELECT series_id,episode_number,1 FROM ({})",
        new_calendar_slots()
    )))
    .execute(db)
    .await?;
    Ok(())
}

/// Every series' monitored episode numbers in one query, for the
/// Wanted page's library-wide missing list.
pub async fn get_monitored_all_series(
    db: &SqlitePool,
) -> Result<std::collections::HashMap<i64, std::collections::HashSet<i32>>, sqlx::Error> {
    let rows: Vec<(i64, i32)> = sqlx::query_as(sqlx::AssertSqlSafe(monitored_slots()))
        .fetch_all(db)
        .await?;
    let mut out: std::collections::HashMap<i64, std::collections::HashSet<i32>> =
        std::collections::HashMap::new();
    for (sid, ep) in rows {
        out.entry(sid).or_default().insert(ep);
    }
    Ok(out)
}

pub async fn get_monitored_episode_numbers(
    db: &SqlitePool,
    series_id: i64,
) -> Result<Vec<i32>, sqlx::Error> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT episode_number FROM ({}) WHERE series_id=? ORDER BY episode_number",
        monitored_slots()
    )))
    .bind(series_id)
    .fetch_all(db)
    .await?;

    Ok(rows
        .into_iter()
        .map(|row| row.get("episode_number"))
        .collect())
}
