//! Recheck the effective release policy under the final SQLite write reservation.

use std::time::Duration;

use sqlx::SqlitePool;

use crate::models::config;
use crate::services::{language_preferences, media_requirements::Policy};

/// The caller holds BEGIN IMMEDIATE until unlink and commit. Existing settings
/// readers use the pool. They are read-only and can use another connection while
/// SQLite prevents a release, franchise, or app settings writer from committing.
pub(super) async fn confirm(
    db: &SqlitePool,
    series_id: i64,
    validated: &Policy,
) -> Result<(), String> {
    let check = async {
        let config = config::get_config(db)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("Cleanup settings are unavailable")?;
        if !config.post_processing_enabled {
            return Err("Post-processing was disabled during cleanup".into());
        }
        let current = language_preferences::effective_config(db, &config, series_id).await?;
        if &Policy::from_config(&current) != validated {
            return Err("The effective media requirements changed during cleanup".into());
        }
        Ok(())
    };
    tokio::time::timeout(Duration::from_secs(2), check)
        .await
        .map_err(|_| "Timed out checking the current media requirements")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{in_memory_pool, seed_series};

    #[tokio::test]
    async fn policy_edit_after_file_proof_blocks_the_cleanup() {
        let db = in_memory_pool().await;
        sqlx::query(
            "INSERT INTO config(id,post_processing_enabled,required_audio_languages) VALUES(1,1,'jpn') ON CONFLICT(id) DO UPDATE SET post_processing_enabled=1,required_audio_languages='jpn'",
        )
        .execute(&db)
        .await
        .unwrap();
        let series = seed_series(&db, 123, "Example").await;
        let config = config::get_config(&db).await.unwrap().unwrap();
        let checked = Policy::from_config(
            &language_preferences::effective_config(&db, &config, series)
                .await
                .unwrap(),
        );
        let writer = db.begin_with("BEGIN IMMEDIATE").await.unwrap();
        assert_eq!(confirm(&db, series, &checked).await, Ok(()));
        writer.rollback().await.unwrap();

        sqlx::query("INSERT INTO series_language_preferences (series_id,audio_languages,audio_match) VALUES(?,'deu','all')")
            .bind(series).execute(&db).await.unwrap();
        let writer = db.begin_with("BEGIN IMMEDIATE").await.unwrap();
        assert_eq!(
            confirm(&db, series, &checked).await.unwrap_err(),
            "The effective media requirements changed during cleanup",
        );
        writer.rollback().await.unwrap();
    }
}
