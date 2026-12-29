//! Local cache of AniList airing schedules.
//!
//! Each row is one upcoming-or-recent episode for a Ryokan series,
//! stamped from AL's `Page.airingSchedules` query. The
//! `services::airing_refresh` supervised task writes these every
//! 12h; the `services::calendar` reader joins them against `series`
//! to render the in-app calendar + the iCal feed without round-
//! tripping to AL per-request.
//!
//! Schema lives in `models/migrations/mod.rs` (the table + the
//! `idx_episode_airings_at` range-scan index). FK on `series_id`
//! is `ON DELETE CASCADE` so deleting a series automatically purges
//! its stamped airings.
//!
//! ## Why a local table
//!
//! Sonarr's `Episode.AirDateUtc` shape: refresh once, serve from
//! the DB forever (until the next refresh tick). Saves the per-
//! request AL cost — load-bearing because AL's degraded
//! airingSchedules budget is 30/min, easy for a popping-off iCal
//! poller fleet to drain.

use std::collections::{BTreeSet, HashMap};

use crate::services::anilist::plausible_episode_count;
use sqlx::{QueryBuilder, SqlitePool};

#[derive(Default)]
pub(crate) struct Schedule {
    pub(crate) aired: BTreeSet<i32>,
    pub(crate) upcoming: BTreeSet<i32>,
    pub(crate) next_known: Option<(i64, i32, bool)>,
    // Keep the provider's day for a non-exact next_known. Its timestamp
    // may represent either the end of that day or a cached timestamp.
    pub(crate) next_date: Option<chrono::NaiveDate>,
    pub(crate) future_frontier: Option<i32>,
}

/// Shared by the library and Companion so sparse calendar rows and the
/// provider's next episode have the same meaning on both screens.
pub(crate) async fn schedules<'e>(
    db: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
    now: i64,
) -> Result<HashMap<i64, Schedule>, sqlx::Error> {
    // Prefer the calendar's exact timestamp over a date for the same slot.
    // A date without a time establishes that it aired once that UTC day ends.
    let dates = sqlx::query_as::<_, (i64, i32, i64, Option<String>, bool)>(
        "WITH detail AS (
             SELECT series_id, json_extract(detail_json,'$.next_airing_episode') AS episode,
                    json_extract(detail_json,'$.next_airing_at') AS stamp
             FROM series_metadata_cache WHERE json_valid(detail_json)
         ), facts(series_id,episode,stamp,source_date,frontier) AS (
             SELECT series_id, episode, airing_at, NULL, 0 FROM episode_airings
             UNION ALL
             SELECT d.series_id,d.episode,coalesce(a.airing_at,d.stamp),NULL,1
             FROM detail d LEFT JOIN episode_airings a USING(series_id,episode)
             UNION ALL
             SELECT e.series_id, e.episode_number,
                    CASE WHEN length(e.aired)=10 THEN unixepoch(e.aired,'+1 day')
                         ELSE unixepoch(e.aired) END, substr(e.aired,1,10), 0
             FROM series_episode_metadata e WHERE length(e.aired)>=10
             AND NOT EXISTS (SELECT 1 FROM episode_airings a
                 WHERE a.series_id=e.series_id AND a.episode=e.episode_number)
             AND NOT EXISTS (SELECT 1 FROM detail d
                 WHERE d.series_id=e.series_id AND d.episode=e.episode_number AND d.stamp>0)
         ) SELECT series_id,episode,stamp,CASE WHEN stamp>?1 THEN source_date END,frontier
           FROM facts WHERE stamp>0 AND episode>0",
    )
    .bind(now)
    .fetch_all(db)
    .await?;
    let mut schedules = HashMap::<i64, Schedule>::new();
    for (id, ep, at, source_date, frontier) in dates {
        if plausible_episode_count(ep.into()).is_none() {
            continue;
        }
        let schedule = schedules.entry(id).or_default();
        // Only AniList's designated next episode establishes a frontier.
        // Calendar results can contain an arbitrary subset of future slots.
        if frontier {
            schedule.aired.extend(1..ep);
        }
        if at <= now {
            schedule.aired.insert(ep);
        } else {
            schedule.upcoming.insert(ep);
            let candidate = (at, ep, source_date.is_none());
            if schedule.next_known.is_none_or(|next| candidate < next) {
                schedule.next_known = Some(candidate);
                schedule.next_date = source_date
                    .and_then(|date| chrono::NaiveDate::parse_from_str(&date, "%Y-%m-%d").ok());
            }
            if frontier {
                schedule.future_frontier = Some(ep);
            }
        }
    }

    Ok(schedules)
}

/// One upserted row. Mirrors the columns 1:1.
#[derive(Debug, Clone)]
pub struct EpisodeAiring {
    pub series_id: i64,
    pub episode: i32,
    pub airing_at: i64,
    pub duration_minutes: i32,
}

/// Upsert a batch of airings for a single series. Caller is
/// responsible for chunking by series — this lets us run one
/// transaction per series so a partial-failure on series N+1 leaves
/// series 1..N already-stamped rows intact.
///
/// On conflict (series_id, episode) the existing row is overwritten
/// — AL is the source of truth and the new row's `airing_at` /
/// `duration_minutes` may differ (a series shifted its air date).
pub async fn upsert_for_series(
    db: &SqlitePool,
    series_id: i64,
    rows: &[EpisodeAiring],
) -> Result<(), sqlx::Error> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut tx = db.begin().await?;
    for r in rows {
        sqlx::query(
            "INSERT INTO episode_airings \
                (series_id, episode, airing_at, duration_minutes, refreshed_at) \
             VALUES (?, ?, ?, ?, strftime('%s','now')) \
             ON CONFLICT(series_id, episode) DO UPDATE SET \
                airing_at = excluded.airing_at, \
                duration_minutes = excluded.duration_minutes, \
                refreshed_at = excluded.refreshed_at",
        )
        .bind(series_id)
        .bind(r.episode)
        .bind(r.airing_at)
        .bind(r.duration_minutes)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

/// Drop airings whose `airing_at` is more than `older_than_secs`
/// seconds in the past. Called from the refresh task to keep the
/// table from growing unbounded. For shows without a total the calendar
/// may be the only airing evidence. Keep it while monitoring all so an
/// unresolved episode does not silently age out of Wanted and retries.
pub async fn prune_older_than(db: &SqlitePool, older_than_unix: i64) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(sqlx::AssertSqlSafe(format!(
        "DELETE FROM episode_airings WHERE airing_at < ?
         AND (series_id,episode) NOT IN ({})",
        super::monitoring::calendar_slots()
    )))
    .bind(older_than_unix)
    .execute(db)
    .await?;
    Ok(result.rows_affected())
}

/// A calendar timestamp takes precedence over date-only metadata, even
/// when only a few episode numbers have been cached. A missing key
/// leaves the caller's fallback in effect. The search menu can scope this
/// query to one series, while the library can load all timestamps once.
pub(crate) async fn aired_by_episode(
    db: &SqlitePool,
    series_id: Option<i64>,
) -> Result<HashMap<(i64, i32), bool>, sqlx::Error> {
    let mut query = QueryBuilder::new(
        "SELECT series_id, episode, airing_at BETWEEN 1 AND unixepoch('now') FROM episode_airings",
    );
    if let Some(series_id) = series_id {
        query.push(" WHERE series_id = ").push_bind(series_id);
    }
    query.push(
        " UNION ALL SELECT m.series_id, m.episode_number,
           unixepoch(substr(m.aired,1,10)) <= unixepoch('now')
         FROM series_episode_metadata m
         WHERE unixepoch(substr(m.aired,1,10)) IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM episode_airings a
               WHERE a.series_id=m.series_id AND a.episode=m.episode_number)",
    );
    if let Some(series_id) = series_id {
        query.push(" AND m.series_id = ").push_bind(series_id);
    }
    let rows = query
        .build_query_as::<(i64, i32, bool)>()
        .fetch_all(db)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(series_id, episode, aired)| ((series_id, episode), aired))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pool() -> SqlitePool {
        crate::test_support::in_memory_pool().await
    }

    async fn add_series(pool: &SqlitePool, anilist_id: i64, title: &str) -> i64 {
        sqlx::query_scalar::<_, i64>(
            "INSERT INTO series (anilist_id, title, monitor_mode) \
             VALUES (?, ?, 'all') RETURNING id",
        )
        .bind(anilist_id)
        .bind(title)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn upsert_inserts_then_overwrites_on_conflict() {
        let pool = pool().await;
        let series_id = add_series(&pool, 1, "Test").await;

        let rows = vec![EpisodeAiring {
            series_id,
            episode: 1,
            airing_at: 1_700_000_000,
            duration_minutes: 24,
        }];
        upsert_for_series(&pool, series_id, &rows).await.unwrap();

        // Same (series_id, episode) but a shifted airing_at — the
        // upsert must overwrite, not duplicate or fail.
        let rows = vec![EpisodeAiring {
            series_id,
            episode: 1,
            airing_at: 1_700_000_000 + 86_400,
            duration_minutes: 25,
        }];
        upsert_for_series(&pool, series_id, &rows).await.unwrap();

        let row: (i64, i64) = sqlx::query_as(
            "SELECT airing_at, duration_minutes FROM episode_airings \
             WHERE series_id = ? AND episode = ?",
        )
        .bind(series_id)
        .bind(1)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, 1_700_000_000 + 86_400);
        assert_eq!(row.1, 25);

        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM episode_airings WHERE series_id = ?")
                .bind(series_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn series_delete_cascades_to_airings() {
        let pool = pool().await;
        // FK enforcement is opt-in per-connection in SQLite.
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&pool)
            .await
            .unwrap();
        let series_id = add_series(&pool, 1, "Test").await;
        upsert_for_series(
            &pool,
            series_id,
            &[EpisodeAiring {
                series_id,
                episode: 1,
                airing_at: 1_700_000_000,
                duration_minutes: 24,
            }],
        )
        .await
        .unwrap();

        sqlx::query("DELETE FROM series WHERE id = ?")
            .bind(series_id)
            .execute(&pool)
            .await
            .unwrap();

        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM episode_airings")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0, "FK cascade should clear airings");
    }

    #[tokio::test]
    async fn prune_drops_only_past_rows() {
        let pool = pool().await;
        let series_id = add_series(&pool, 1, "Test").await;
        upsert_for_series(
            &pool,
            series_id,
            &[
                EpisodeAiring {
                    series_id,
                    episode: 1,
                    airing_at: 1_000,
                    duration_minutes: 24,
                },
                EpisodeAiring {
                    series_id,
                    episode: 2,
                    airing_at: 2_000,
                    duration_minutes: 24,
                },
                EpisodeAiring {
                    series_id,
                    episode: 3,
                    airing_at: 3_000,
                    duration_minutes: 24,
                },
            ],
        )
        .await
        .unwrap();

        let dropped = prune_older_than(&pool, 2_500).await.unwrap();
        assert_eq!(dropped, 2);
        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM episode_airings")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(remaining, 1);
    }
}
