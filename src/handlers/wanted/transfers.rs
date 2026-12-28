//! Active grabs are informational. They never enter the Wanted search selection.
use super::{DateTime, HashMap, Utc, config, naming, recovery_episode_label, series};
use crate::services::post_processing::POLL_SECONDS;
use sqlx::SqlitePool;

#[derive(Default)]
pub(super) struct Transfers {
    pub rows: Vec<Transfer>,
    pub cadence: &'static str,
    pub next: Option<DateTime<Utc>>,
    pub unavailable: bool,
}

pub(super) struct Transfer {
    pub series_id: i64,
    pub anilist_id: i64,
    pub title: String,
    pub episodes: String,
    pub reason: String,
    pub review: bool,
}

#[derive(sqlx::FromRow)]
struct Pending {
    series_id: i64,
    episodes: String,
    reason: Option<String>,
    complete: bool,
    review: bool,
}

pub(super) async fn load(
    db: &SqlitePool,
    cfg: &config::Config,
    library: &[series::Series],
) -> Transfers {
    let pending = sqlx::query_as::<_, Pending>(
        "SELECT coalesce(r.series_id,g.series_id) AS series_id,
                coalesce(r.episode_numbers,g.episode_numbers) AS episodes,
                g.import_wait AS reason, g.completed_seen_at IS NOT NULL AS complete,
                coalesce(g.verification='misgrab',0) AS review
         FROM grabbed_torrents g LEFT JOIN grabbed_torrent_series r ON r.grab_id=g.id
         WHERE g.state='pending' ORDER BY g.grabbed_at,g.id,series_id",
    )
    .fetch_all(db)
    .await;
    let pending = match pending {
        Ok(pending) => pending,
        Err(error) => {
            tracing::warn!(%error, "Could not read active downloads for Wanted");
            return Transfers {
                unavailable: true,
                ..Default::default()
            };
        }
    };
    let releases: HashMap<_, _> = library.iter().map(|s| (s.id, s)).collect();
    let mut view = Transfers::default();
    for row in pending {
        let Some(s) = releases.get(&row.series_id) else {
            continue;
        };
        let mut episodes: Vec<i32> = serde_json::from_str(&row.episodes).unwrap_or_default();
        episodes.retain(|ep| *ep > 0);
        episodes.sort_unstable();
        episodes.dedup();
        let reason = if row.review {
            "Source identity needs review. Automatic import is on hold.".to_owned()
        } else {
            row.reason.unwrap_or_else(|| {
                if row.complete {
                    "Download complete. Waiting for import verification.".into()
                } else {
                    "Waiting for a status report from the download client".into()
                }
            })
        };
        view.rows.push(Transfer {
            series_id: s.id,
            anilist_id: s.anilist_id,
            episodes: recovery_episode_label(&episodes),
            title: naming::SeriesNames::from_series(s).preferred_title(&cfg.title_language),
            reason,
            review: row.review,
        });
    }
    if view.rows.iter().all(|row| row.review) {
        return view;
    }
    if !cfg.post_processing_enabled {
        view.cadence = "Automatic import is disabled.";
        return view;
    }
    if cfg.media_root.trim().is_empty() {
        view.cadence = "Choose a media folder to enable automatic import.";
        return view;
    }
    let run = sqlx::query_as::<_, (String, Option<i64>)>(
        "SELECT last_status, unixepoch(last_started_at) FROM scheduled_task_runs WHERE task_key='post_processing'",
    ).fetch_optional(db).await;
    match run {
        Ok(Some((status, _))) if status == "running" => view.cadence = "Import check in progress.",
        Ok(Some((_, Some(start)))) => {
            let next = DateTime::from_timestamp(start.saturating_add(POLL_SECONDS as i64), 0);
            if next.is_some_and(|time| time > Utc::now()) {
                view.cadence = "Next expected check";
                view.next = next;
            } else {
                view.cadence = "Next import check is due.";
            }
        }
        Ok(_) => view.cadence = "Waiting for the first import check.",
        Err(_) => view.cadence = "Next import check time unavailable.",
    }
    view
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{in_memory_pool, seed_grabbed_torrent, seed_series};

    #[tokio::test]
    async fn wanted_private_transfer_distinguishes_worker_retry_from_import_poll() {
        let db = in_memory_pool().await;
        let sid = seed_series(&db, 502, "Fixture").await;
        let key = format!("receive-{}", "b".repeat(32));
        let id = seed_grabbed_torrent(&db, sid, &key, "Private source", &[8]).await;
        let reason = "Receive-only · 0.0% of selected data verified. No data after 3 attempts. Retry eligible Dec 28 at 12:00 UTC.";
        sqlx::query(
            "UPDATE grabbed_torrents SET verification='unverifiable',import_wait=? WHERE id=?",
        )
        .bind(reason)
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
        let lib = series::get_all(&db).await.unwrap();
        let view = load(
            &db,
            &config::Config {
                post_processing_enabled: true,
                media_root: "/media".into(),
                ..Default::default()
            },
            &lib,
        )
        .await;
        assert_eq!(view.rows.len(), 1);
        assert_eq!(view.rows[0].reason, reason);
        assert!(!view.rows[0].review);
        assert!(view.cadence.contains("import check"));
    }

    #[tokio::test]
    async fn wanted_shows_the_routed_attempt_and_actual_worker_schedule() {
        let db = in_memory_pool().await;
        let parent = seed_series(&db, 501, "Parent").await;
        let child = seed_series(&db, 502, "Second release").await;
        let id = seed_grabbed_torrent(&db, parent, "some-hash", "Season pack", &[18]).await;
        sqlx::query("INSERT INTO grabbed_torrent_series(grab_id,series_id,episode_numbers) VALUES(?,?,'[8,9]')").bind(id).bind(child).execute(&db).await.unwrap();
        sqlx::query(
            "UPDATE grabbed_torrents SET import_wait='Waiting for the client file list' WHERE id=?",
        )
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
        let lib = series::get_all(&db).await.unwrap();
        let cfg = config::Config {
            post_processing_enabled: true,
            media_root: "/media".into(),
            ..Default::default()
        };
        crate::models::scheduled_tasks::touch_definition(
            &db,
            "post_processing",
            "Import",
            "Every minute",
            true,
        )
        .await
        .unwrap();
        crate::models::scheduled_tasks::mark_started(&db, "post_processing", "")
            .await
            .unwrap();
        let running = load(&db, &cfg, &lib).await;
        assert_eq!(running.rows.len(), 1);
        assert_eq!(running.rows[0].anilist_id, 502);
        assert_eq!(running.rows[0].episodes, "E08-E09");
        assert_eq!(running.rows[0].reason, "Waiting for the client file list");
        assert!(running.cadence.contains("in progress"));
        crate::models::scheduled_tasks::mark_finished(&db, "post_processing", "ok", "")
            .await
            .unwrap();
        assert!(load(&db, &cfg, &lib).await.next.is_some());
        sqlx::query("UPDATE grabbed_torrents SET verification='misgrab' WHERE id=?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        let review = load(&db, &cfg, &lib).await;
        assert!(review.rows[0].review);
        assert!(review.next.is_none());
        sqlx::query("UPDATE grabbed_torrents SET state='imported' WHERE id=?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        assert!(load(&db, &cfg, &lib).await.rows.is_empty());
    }
}
