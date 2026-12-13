//! Catalog-only preview of failed NZBGet grabs with later episode imports.
//! A job's requested episodes do not identify its source files or authorize cleanup.
use sqlx::SqlitePool;

#[derive(Default)]
pub(crate) struct Overview {
    pub total: i64,
    pub rows: Vec<ReportRow>,
}

#[derive(sqlx::FromRow)]
pub(crate) struct ReportRow {
    pub grab_id: i64,
    pub series_id: i64,
    pub title: String,
    pub release_name: String,
    pub episodes: String,
    matches: i64,
}

pub(crate) async fn overview(db: &SqlitePool) -> Result<Overview, sqlx::Error> {
    // Successful packs can include protected slots in imported_episode_coverage.
    // Only the activity written for a file actually placed records that import.
    let rows = sqlx::query_as::<_, ReportRow>(
        r#"WITH installed AS MATERIALIZED (
            SELECT a.series_id, e.value AS episode, r.hash, r.client_content_path AS root,
                   r.source_identity, r.source_url, r.torrent_name,
                   min(julianday(a.occurred_at, 'auto'), julianday(r.imported_at, 'auto')) AS placed
            FROM library_activity a
            JOIN grabbed_torrents r ON r.id=a.grab_id AND r.state='imported'
            JOIN json_each(CASE WHEN json_valid(a.detail) THEN a.detail END, '$.episodes') e
            JOIN episode_quality_tags t ON t.series_id=a.series_id AND t.episode_number=e.value
                AND t.state='completed' AND t.needs_review=0 AND t.release_title=r.torrent_name
            WHERE a.action IN ('Imported','Upgraded') AND e.type='integer'
              AND r.imported_at IS NOT NULL AND r.hash!='' AND r.client_content_path LIKE '/%'
              AND a.operation_key='import:'||r.id||':'||r.grabbed_at||':'||a.series_id||':'||
                    json_extract(CASE WHEN json_valid(a.detail) THEN a.detail END, '$.file')
              AND json_type(CASE WHEN json_valid(a.detail) THEN a.detail END, '$.episodes')='array'
              AND json_extract(CASE WHEN json_valid(a.detail) THEN a.detail END,
                               '$.rules_at_import.quality_gates_enabled')=1
        ), failures AS (
            SELECT f.id, f.series_id, f.torrent_name, f.hash, f.client_content_path AS root,
                   f.source_identity, f.source_url,
                   CASE WHEN json_valid(f.episode_numbers) THEN f.episode_numbers END AS slots,
                   max(julianday(f.grabbed_at,'auto'),
                       julianday(coalesce(f.completed_seen_at,f.grabbed_at),'auto'),
                       coalesce((SELECT max(julianday(a.occurred_at,'auto')) FROM library_activity a
                                 WHERE a.series_id=f.series_id AND a.grab_id=f.id AND a.action='Failed'),
                                julianday(f.grabbed_at,'auto'))) AS attempt
            FROM grabbed_torrents f JOIN download_clients d ON d.id=f.download_client_id
            WHERE f.state='failed' AND d.kind='nzbget' AND f.hash!=''
              AND f.client_content_path LIKE '/%' AND f.client_removed_at IS NULL
              AND f.library_migration_bridge IS NULL AND f.misgrab_action IS NULL
              AND NOT EXISTS (SELECT 1 FROM grabbed_torrent_series WHERE grab_id=f.id)
              AND NOT EXISTS (SELECT 1 FROM grabbed_torrent_numbering WHERE grab_id=f.id)
              AND NOT EXISTS (SELECT 1 FROM reviewed_pack_plans WHERE grab_id=f.id)
              AND NOT EXISTS (SELECT 1 FROM source_numbering_decisions WHERE info_hash=f.hash COLLATE NOCASE)
              AND NOT EXISTS (SELECT 1 FROM series_metadata_mapping_holds WHERE series_id=f.series_id)
              AND NOT EXISTS (SELECT 1 FROM pending_grabs WHERE series_id=f.series_id OR info_hash=f.hash COLLATE NOCASE)
        )
        SELECT f.id AS grab_id, f.series_id, s.title, f.torrent_name AS release_name,
               (SELECT group_concat(value, ', ' ORDER BY value) FROM json_each(f.slots)) AS episodes,
               count(*) OVER () AS matches
        FROM failures f JOIN series s ON s.id=f.series_id
        WHERE json_type(f.slots)='array' AND json_array_length(f.slots)>0
          AND json_array_length(f.slots)=(SELECT count(DISTINCT value) FROM json_each(f.slots)
                                          WHERE type='integer' AND value BETWEEN 1 AND 2147483647)
          AND NOT EXISTS (SELECT 1 FROM episode_edition_reviews v WHERE v.decision IS NULL
                          AND (v.grab_id=f.id OR v.source_root=f.root OR (v.series_id=f.series_id
                               AND v.episode IN (SELECT value FROM json_each(f.slots)))))
          AND NOT EXISTS (SELECT 1 FROM json_each(f.slots) wanted WHERE NOT EXISTS (
                SELECT 1 FROM installed i WHERE i.series_id=f.series_id AND i.episode=wanted.value
                  AND i.placed>f.attempt AND i.hash!=f.hash COLLATE NOCASE
                  AND i.torrent_name!=f.torrent_name COLLATE NOCASE
                  AND (nullif(f.source_identity,'') IS NULL OR coalesce(i.source_identity,'')!=f.source_identity)
                  AND (nullif(f.source_url,'') IS NULL OR coalesce(i.source_url,'')!=f.source_url)
                  AND i.root!=f.root AND instr(i.root,rtrim(f.root,'/')||'/')!=1
                  AND instr(f.root,rtrim(i.root,'/')||'/')!=1))
        ORDER BY f.attempt DESC, f.id DESC LIMIT 25"#,
    )
    .fetch_all(db)
    .await?;
    Ok(Overview {
        total: rows.first().map_or(0, |row| row.matches),
        rows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{in_memory_pool, seed_series};

    async fn rejected(db: &SqlitePool, series: i64, episodes: &str) -> i64 {
        sqlx::query(
            "INSERT INTO grabbed_torrents(series_id,download_client_id,state,hash,torrent_name,
                        episode_numbers,client_content_path,grabbed_at,completed_seen_at)
                     VALUES(?,91,'failed','failed-key','Original',?,'/downloads/original',
                            '2026-03-10 10:00:00','2026-03-10 10:30:00')",
        )
        .bind(series)
        .bind(episodes)
        .execute(db)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    async fn installed(db: &SqlitePool, series: i64, episode: i32, placed: &str) {
        let title = format!("Replacement {episode}");
        let date = "2026-03-10 10:00:00";
        let grab = sqlx::query(
            "INSERT INTO grabbed_torrents(series_id,state,hash,torrent_name,
                                  client_content_path,grabbed_at,imported_at)
                                VALUES(?,'imported',?,?, '/downloads/replacement',?,?)",
        )
        .bind(series)
        .bind(format!("{series}-{episode}"))
        .bind(&title)
        .bind(date)
        .bind(placed)
        .execute(db)
        .await
        .unwrap()
        .last_insert_rowid();
        sqlx::query(
            "INSERT INTO episode_quality_tags(series_id,episode_number,release_title,state)
                     VALUES(?,?,?,'completed')",
        )
        .bind(series)
        .bind(episode)
        .bind(&title)
        .execute(db)
        .await
        .unwrap();
        let file = format!("E{episode}.mkv");
        let detail = serde_json::json!({"file":file,"episodes":[episode],"rules_at_import":{"quality_gates_enabled":true}});
        sqlx::query("INSERT INTO library_activity(operation_key,occurred_at,action,series_id,grab_id,title,reason,detail,note)
                     VALUES(?,?,'Imported',?,?,'Example','Imported',?,'')")
            .bind(format!("import:{grab}:{date}:{series}:{file}")).bind(placed).bind(series)
            .bind(grab).bind(detail.to_string()).execute(db).await.unwrap();
    }

    async fn setup() -> (SqlitePool, i64) {
        let db = in_memory_pool().await;
        sqlx::query(
            "INSERT INTO download_clients(id,name,kind,url) VALUES(91,'News','nzbget','local')",
        )
        .execute(&db)
        .await
        .unwrap();
        let series = seed_series(&db, 901, "Example").await;
        (db, series)
    }

    #[tokio::test]
    async fn preview_requires_actual_later_placement_of_every_current_slot() {
        let (db, series) = setup().await;
        rejected(&db, series, "[1,2]").await;
        let other = seed_series(&db, 902, "Other").await;
        installed(&db, other, 2, "2026-03-10T11:00:00Z").await;
        installed(&db, series, 1, "2026-03-10T11:00:00Z").await;
        assert_eq!(overview(&db).await.unwrap().total, 0);
        // An earlier placement on the same calendar day uses another timestamp format.
        installed(&db, series, 2, "2026-03-10T10:29:00Z").await;
        assert_eq!(overview(&db).await.unwrap().total, 0);
        sqlx::query("UPDATE library_activity SET occurred_at='2026-03-10T11:31:00+01:00' WHERE series_id=? AND detail LIKE '%E2.mkv%'")
            .bind(series).execute(&db).await.unwrap();
        sqlx::query("UPDATE grabbed_torrents SET imported_at='2026-03-10T11:31:00+01:00' WHERE series_id=? AND torrent_name='Replacement 2'")
            .bind(series).execute(&db).await.unwrap();
        let found = overview(&db).await.unwrap();
        assert_eq!(found.total, 1);
        assert_eq!(found.rows[0].episodes, "1, 2");
        sqlx::query(
            "UPDATE episode_quality_tags SET needs_review=1 WHERE series_id=? AND episode_number=2",
        )
        .bind(series)
        .execute(&db)
        .await
        .unwrap();
        assert_eq!(overview(&db).await.unwrap().total, 0);
    }

    #[tokio::test]
    async fn another_job_for_the_same_source_is_not_a_replacement() {
        let (db, series) = setup().await;
        installed(&db, series, 1, "2026-03-10 11:00:00").await;
        rejected(&db, series, "[1]").await;
        sqlx::query("UPDATE grabbed_torrents SET source_url='https://example.invalid/same'")
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(overview(&db).await.unwrap().total, 0);
    }

    #[tokio::test]
    async fn invalid_episode_lists_and_open_decisions_stay_out_of_preview() {
        let (db, series) = setup().await;
        installed(&db, series, 1, "2026-03-10 11:00:00").await;
        for invalid in [
            "[]",
            "[1,1]",
            "[1,0]",
            "[1,\"1\"]",
            "bad json",
            "{\"ep\":1}",
        ] {
            rejected(&db, series, invalid).await;
        }
        let grab = rejected(&db, series, "[1]").await;
        assert_eq!(overview(&db).await.unwrap().total, 1);
        sqlx::query("INSERT INTO episode_edition_reviews
                    (grab_id,grabbed_at,series_id,provider_id,episode,source_root,source_path,source_identity,current_path,current_identity,reason)
                    VALUES(?,'2026-03-10 10:00:00',?,901,1,'/downloads/original','old','a','new','b','compare')")
            .bind(grab).bind(series).execute(&db).await.unwrap();
        assert_eq!(overview(&db).await.unwrap().total, 0);
    }
}
