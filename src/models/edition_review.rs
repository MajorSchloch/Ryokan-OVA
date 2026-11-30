//! Exact, local evidence for a deferred replacement of one episode.
use std::path::{Path, PathBuf};

use sqlx::SqlitePool;

use crate::services::media_info::FileIdentity;

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct Review {
    pub id: i64,
    pub grab_id: i64,
    pub grabbed_at: String,
    pub series_id: i64,
    pub provider_id: i64,
    pub episode: i32,
    pub source_root: String,
    pub source_path: String,
    pub source_identity: String,
    pub current_path: String,
    pub current_identity: String,
    pub reason: String,
}

#[derive(sqlx::FromRow)]
pub struct Summary {
    pub id: i64,
    pub series_id: i64,
    pub title: String,
    pub cover_url: String,
    pub episode: i32,
    pub candidates: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct OpenEpisode {
    pub id: i64,
    pub series_id: i64,
    pub episode: i32,
}

impl Review {
    pub(crate) async fn check_files(&self) -> Result<(), String> {
        self.checked_file(false).await?;
        self.checked_file(true).await?;
        Ok(())
    }

    pub(crate) async fn checked_file(&self, source: bool) -> Result<PathBuf, String> {
        let (path, expected) = if source {
            (&self.source_path, &self.source_identity)
        } else {
            (&self.current_path, &self.current_identity)
        };
        let (resolved, actual) = Self::file_identity(Path::new(path)).await?;
        if actual != *expected {
            return Err("The file changed. Reload the episode.".into());
        }
        Ok(resolved)
    }

    pub(crate) async fn file_identity(path: &Path) -> Result<(PathBuf, String), String> {
        let resolved = tokio::fs::canonicalize(path)
            .await
            .map_err(|_| "The file is unavailable. Reload the episode.".to_string())?;
        let meta = tokio::fs::symlink_metadata(path)
            .await
            .map_err(|_| "The file is unavailable. Reload the episode.".to_string())?;
        if resolved != path || !meta.is_file() {
            return Err("The file changed. Reload the episode.".into());
        }
        let identity = FileIdentity::from_metadata(&meta)
            .map_err(|e| e.to_string())?
            .cache_key();
        Ok((resolved, identity))
    }
}

pub async fn migrate(db: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS episode_edition_reviews (
            id INTEGER PRIMARY KEY,
            grab_id INTEGER NOT NULL REFERENCES grabbed_torrents(id) ON DELETE CASCADE,
            grabbed_at TEXT NOT NULL,
            series_id INTEGER NOT NULL REFERENCES series(id) ON DELETE CASCADE,
            provider_id INTEGER NOT NULL,
            episode INTEGER NOT NULL,
            source_root TEXT NOT NULL,
            source_path TEXT NOT NULL,
            source_identity TEXT NOT NULL,
            current_path TEXT NOT NULL,
            current_identity TEXT NOT NULL,
            reason TEXT NOT NULL,
            decision TEXT,
            UNIQUE(grab_id, grabbed_at)
        );
        CREATE INDEX IF NOT EXISTS episode_edition_slot
            ON episode_edition_reviews (series_id, episode, decision);",
    )
    .execute(db)
    .await?;
    Ok(())
}

pub async fn save(db: &SqlitePool, review: &Review) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT OR IGNORE INTO episode_edition_reviews
         (grab_id, grabbed_at, series_id, provider_id, episode, source_root, source_path, source_identity, current_path, current_identity, reason)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(review.grab_id)
    .bind(&review.grabbed_at)
    .bind(review.series_id)
    .bind(review.provider_id)
    .bind(review.episode)
    .bind(&review.source_root)
    .bind(&review.source_path)
    .bind(&review.source_identity)
    .bind(&review.current_path)
    .bind(&review.current_identity)
    .bind(&review.reason)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn get_open(db: &SqlitePool, id: i64) -> Result<Option<Review>, sqlx::Error> {
    sqlx::query_as(
        "SELECT r.* FROM episode_edition_reviews r
         JOIN series s ON s.id = r.series_id AND s.anilist_id = r.provider_id
         JOIN grabbed_torrents g ON g.id = r.grab_id AND g.grabbed_at = r.grabbed_at
         WHERE r.id = ? AND r.decision IS NULL AND g.state = 'failed'",
    )
    .bind(id)
    .fetch_optional(db)
    .await
}

pub(crate) async fn holds_source(
    db: &SqlitePool,
    grab_id: i64,
    grabbed_at: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM episode_edition_reviews
                        WHERE grab_id = ? AND grabbed_at = ? AND decision IS NULL)",
    )
    .bind(grab_id)
    .bind(grabbed_at)
    .fetch_one(db)
    .await
}

pub async fn for_episode(
    db: &SqlitePool,
    series_id: i64,
    episode: i32,
) -> Result<Vec<Review>, sqlx::Error> {
    sqlx::query_as(
        "SELECT r.* FROM episode_edition_reviews r
         JOIN series s ON s.id = r.series_id AND s.anilist_id = r.provider_id
         JOIN grabbed_torrents g ON g.id = r.grab_id AND g.grabbed_at = r.grabbed_at
         WHERE r.series_id = ? AND r.episode = ? AND r.decision IS NULL AND g.state = 'failed'
         ORDER BY r.id DESC LIMIT 12",
    )
    .bind(series_id)
    .bind(episode)
    .fetch_all(db)
    .await
}

pub async fn summaries(db: &SqlitePool) -> Result<Vec<Summary>, sqlx::Error> {
    sqlx::query_as(
        "SELECT MAX(r.id) AS id, s.id AS series_id, s.title, COALESCE(s.cover_url, '') AS cover_url,
                r.episode, COUNT(*) AS candidates
         FROM episode_edition_reviews r
         JOIN series s ON s.id = r.series_id AND s.anilist_id = r.provider_id
         JOIN grabbed_torrents g ON g.id = r.grab_id AND g.grabbed_at = r.grabbed_at
         WHERE r.decision IS NULL AND g.state = 'failed'
         GROUP BY r.series_id, r.episode ORDER BY id DESC LIMIT 100",
    )
    .fetch_all(db)
    .await
}

pub(crate) async fn open_source_cases(
    db: &SqlitePool,
) -> Result<Vec<(i64, String, i64)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT g.download_client_id, lower(g.hash), MAX(r.id)
         FROM episode_edition_reviews r
         JOIN series s ON s.id = r.series_id AND s.anilist_id = r.provider_id
         JOIN grabbed_torrents g ON g.id = r.grab_id AND g.grabbed_at = r.grabbed_at
         WHERE r.decision IS NULL AND g.state = 'failed' AND g.download_client_id IS NOT NULL
         GROUP BY g.download_client_id, lower(g.hash) HAVING COUNT(*) = 1",
    )
    .fetch_all(db)
    .await
}

/// The newest current review for each episode, newest first.
pub(crate) async fn open_episodes(db: &SqlitePool) -> Result<Vec<OpenEpisode>, sqlx::Error> {
    sqlx::query_as(
        "SELECT MAX(r.id) AS id, r.series_id, r.episode
         FROM episode_edition_reviews r
         JOIN series s ON s.id = r.series_id AND s.anilist_id = r.provider_id
         JOIN grabbed_torrents g ON g.id = r.grab_id AND g.grabbed_at = r.grabbed_at
         WHERE r.decision IS NULL AND g.state = 'failed'
         GROUP BY r.series_id, r.episode ORDER BY id DESC",
    )
    .fetch_all(db)
    .await
}

/// Close one candidate, or all candidates for the same episode and release
/// identity. Different saved file versions can belong to the same decision.
pub async fn dismiss(db: &SqlitePool, review: &Review, all: bool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE episode_edition_reviews SET decision = 'kept'
         WHERE decision IS NULL AND (id = ? OR (? AND series_id = ? AND provider_id = ?
                AND episode = ?))",
    )
    .bind(review.id)
    .bind(all)
    .bind(review.series_id)
    .bind(review.provider_id)
    .bind(review.episode)
    .execute(db)
    .await?;
    Ok(())
}

pub(crate) async fn finish(
    db: &SqlitePool,
    review: &Review,
    dismiss_others: bool,
) -> Result<(), String> {
    let mut tx = db.begin().await.map_err(|e| e.to_string())?;
    let changed = sqlx::query(
        "UPDATE grabbed_torrents SET state = 'imported', imported_at = CURRENT_TIMESTAMP,
                import_mode = 'protected', failure_reason = ''
         WHERE id = ? AND grabbed_at = ? AND state = 'failed'",
    )
    .bind(review.grab_id)
    .bind(&review.grabbed_at)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?
    .rows_affected();
    if changed != 1 {
        return Err(
            "The source record changed while the library file was installed. Check Activity."
                .into(),
        );
    }
    sqlx::query(
        "UPDATE episode_edition_reviews SET decision = CASE WHEN id = ? THEN 'used' ELSE 'kept' END
         WHERE decision IS NULL AND (id = ? OR (? AND series_id = ? AND provider_id = ?
                AND episode = ?))",
    )
    .bind(review.id)
    .bind(review.id)
    .bind(dismiss_others)
    .bind(review.series_id)
    .bind(review.provider_id)
    .bind(review.episode)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        models::grabbed_torrents,
        test_support::{in_memory_pool, seed_grabbed_torrent, seed_series},
    };

    #[tokio::test]
    async fn close_episode_resolves_changed_file_baselines_in_the_same_slot() {
        let db = in_memory_pool().await;
        let series = seed_series(&db, 10, "Edition review").await;
        let other_series = seed_series(&db, 11, "Another release").await;
        let mut reviews = Vec::new();
        for (source, series_id, provider_id, episode) in [
            ("dismissed", series, 10, 1),
            ("kept", series, 10, 1),
            ("keep-sibling", series, 10, 1),
            ("replace-one", series, 10, 2),
            ("replace-episode", series, 10, 2),
            ("replace-sibling", series, 10, 2),
            ("different-episode", series, 10, 3),
            ("different-provider", series, 12, 2),
            ("different-series", other_series, 11, 2),
        ] {
            let grab_id = seed_grabbed_torrent(&db, series_id, source, source, &[episode]).await;
            sqlx::query("UPDATE grabbed_torrents SET state='failed' WHERE id=?")
                .bind(grab_id)
                .execute(&db)
                .await
                .unwrap();
            let grab = grabbed_torrents::get_by_id(&db, grab_id)
                .await
                .unwrap()
                .unwrap();
            save(
                &db,
                &Review {
                    id: 0,
                    grab_id,
                    grabbed_at: grab.grabbed_at,
                    series_id,
                    provider_id,
                    episode,
                    source_root: "/downloads".into(),
                    source_path: format!("/downloads/{source}.mkv"),
                    source_identity: source.into(),
                    current_path: format!("/library/{source}.mkv"),
                    current_identity: format!("library:{source}"),
                    reason: "Shorter edition".into(),
                },
            )
            .await
            .unwrap();
            reviews.push(
                sqlx::query_as::<_, Review>(
                    "SELECT * FROM episode_edition_reviews WHERE grab_id=?",
                )
                .bind(grab_id)
                .fetch_one(&db)
                .await
                .unwrap(),
            );
        }

        dismiss(&db, &reviews[0], false).await.unwrap();
        assert!(get_open(&db, reviews[1].id).await.unwrap().is_some());
        dismiss(&db, &reviews[1], true).await.unwrap();
        finish(&db, &reviews[3], false).await.unwrap();
        assert!(get_open(&db, reviews[4].id).await.unwrap().is_some());
        finish(&db, &reviews[4], true).await.unwrap();

        let decisions = sqlx::query_scalar::<_, Option<String>>(
            "SELECT decision FROM episode_edition_reviews ORDER BY id",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(
            decisions.iter().map(Option::as_deref).collect::<Vec<_>>(),
            [
                Some("kept"),
                Some("kept"),
                Some("kept"),
                Some("used"),
                Some("used"),
                Some("kept"),
                None,
                None,
                None,
            ],
        );
        let imported = sqlx::query_scalar::<_, i64>(
            "SELECT id FROM grabbed_torrents WHERE state='imported' ORDER BY id",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(imported, [reviews[3].grab_id, reviews[4].grab_id]);
    }
}
