//! Explanations for Wanted. Never feed these strings back into retry pacing.
use std::collections::HashMap;

use sqlx::SqlitePool;

use super::pacing::{RetryStatus, RetryTiming};
use crate::models::{config::Config, grabbed_torrents::REQUIREMENTS_FAILURE};
use crate::services::{
    language_preferences, post_processing::REQUIREMENTS_REJECTED_REASON,
    upgrade::outcomes::ImportRejection,
};

#[derive(sqlx::FromRow)]
struct FailedCheck {
    series_id: i64,
    episode: i32,
    check_kind: Option<String>,
    legacy_reason: Option<String>,
    audio_hold: Option<String>,
}

// Rank attempts *before* selecting failures. A later grab, including one
// routed from another series, supersedes an old rejection for that slot.
// Older versions kept the exact check only in the two post-process warnings.
// For those single-episode grabs require one contiguous pair for this exact
// attempt, title and episode. Never expose a raw log message to the page.
async fn latest(db: &SqlitePool, ids: &[i64]) -> Result<Vec<FailedCheck>, sqlx::Error> {
    sqlx::query_as(
        "WITH scope AS (SELECT value FROM json_each(?1)),
        owners AS (
            SELECT id, series_id, episode_numbers, grabbed_at, 0 AS routed FROM grabbed_torrents g
             WHERE series_id IN scope AND NOT EXISTS (SELECT 1 FROM grabbed_torrent_series WHERE grab_id=g.id)
            UNION ALL
            SELECT g.id, r.series_id, r.episode_numbers, g.grabbed_at, 1
              FROM grabbed_torrent_series r JOIN grabbed_torrents g ON g.id=r.grab_id WHERE r.series_id IN scope
        ), ranked AS (
            SELECT o.*, e.value AS episode, row_number() OVER (
                PARTITION BY o.series_id,e.value ORDER BY o.grabbed_at DESC,o.id DESC) AS position
            FROM owners o JOIN json_each(CASE WHEN json_valid(o.episode_numbers) THEN o.episode_numbers END) e
            WHERE e.type='integer' AND e.value BETWEEN 1 AND 2147483647
        )
        SELECT r.series_id, r.episode,
            (SELECT review.reason FROM library_activity review WHERE review.grab_id=g.id
                 AND review.series_id=r.series_id AND review.action='Held'
                 AND review.operation_key IN ('audio-retry:'||a.id||':'||r.episode||':done',
                                              'audio-retry:'||a.id||':'||r.episode||':recheck')
                 ORDER BY review.id DESC LIMIT 1) AS audio_hold,
            CASE WHEN a.detail<>g.torrent_name AND json_valid(a.detail) THEN
                CASE WHEN json_extract(a.detail,'$.release')=g.torrent_name
                      AND json_extract(a.detail,'$.completed_at')=g.completed_seen_at
                THEN json_extract(a.detail,'$.checks.\"'||r.episode||'\"') END
            END AS check_kind,
            CASE WHEN r.routed=0 AND a.detail=g.torrent_name AND json_array_length(g.episode_numbers)=1 THEN (
                SELECT CASE WHEN count(*)=1 THEN max(i.detail) END
                  FROM logs i INDEXED BY idx_logs_timestamp CROSS JOIN logs f ON f.id=i.id+1 AND f.timestamp=i.timestamp
                 WHERE i.timestamp=a.occurred_at AND i.category='post_process' AND f.category=i.category
                   AND i.message=printf('Import of S01E%02d for ''%s'' refused: media requirements were not met',r.episode,a.title)
                   AND f.message=printf('Download rejected for ''%s'': verified media requirements were not met',g.torrent_name)
                   AND f.detail=printf('series_id=%d failed_episodes=[%d]; existing media was kept',r.series_id,r.episode)
            ) END AS legacy_reason
          FROM ranked r JOIN grabbed_torrents g ON g.id=r.id JOIN series s ON s.id=r.series_id
          JOIN library_activity a ON a.operation_key IN (
                'verification:'||g.id||':'||g.grabbed_at||':'||g.completed_seen_at||':'||s.id,
                'failed:'||g.id||':'||g.grabbed_at||':'||?2
          ) AND a.series_id=s.id AND a.provider_id=s.anilist_id AND a.grab_id=g.id AND a.action='Failed' AND a.reason=?2
         WHERE r.position=1 AND (
              (g.state='failed' AND g.failure_reason=?3 AND a.detail=g.torrent_name AND r.routed=0)
              OR (((g.state='imported' AND g.import_mode='partial') OR (g.state='failed' AND g.failure_reason=?3))
                  AND check_kind IS NOT NULL)
           )
           AND g.completed_seen_at IS NOT NULL AND a.occurred_at>=g.completed_seen_at
           AND NOT EXISTS (SELECT 1 FROM library_activity n
                JOIN json_each(CASE WHEN json_valid(n.detail) THEN n.detail END,'$.episodes') e
                WHERE n.id>a.id AND n.series_id=s.id AND n.provider_id=s.anilist_id
                  AND n.action IN ('Imported','Upgraded') AND e.value=r.episode)",
    )
    .bind(serde_json::json!(ids).to_string())
    .bind(REQUIREMENTS_FAILURE)
    .bind(REQUIREMENTS_REJECTED_REASON)
    .fetch_all(db).await
}

impl FailedCheck {
    fn describe(&self, cfg: Option<&Config>) -> String {
        let legacy = self
            .legacy_reason
            .as_deref()
            .filter(|s| s.starts_with("Media rejected: "))
            .and_then(|reason| ImportRejection::from_probe_failure(reason, true))
            .map(ImportRejection::storage);
        let kind = self.check_kind.as_deref().or(legacy);
        let mut text = match kind {
            Some("subtitles") => {
                "Ryokan could not verify selectable subtitles in the last download."
            }
            Some("dialogue_audio") => "The last download failed the dialogue audio check.",
            Some("resolution") => "The last download was below the minimum resolution.",
            Some("wrong_episode") => "The last download matched an episode from another series.",
            Some("target_audio") => "The last download failed the good enough audio check.",
            _ => "The last download failed media verification.",
        }
        .to_owned();
        if let Some(c) = cfg {
            let languages: Option<(&str, &str, &str)> = match kind {
                Some("subtitles") if !c.media_requirements_enabled || c.minimum_subtitle_check => {
                    Some((
                        &c.required_subtitle_languages,
                        &c.subtitle_language_match,
                        "selectable subtitles",
                    ))
                }
                Some("dialogue_audio") => Some((
                    &c.required_audio_languages,
                    &c.audio_language_match,
                    "dialogue audio",
                )),
                Some("target_audio") if c.media_requirements_enabled => {
                    Some((&c.target_audio_languages, "all", "target audio"))
                }
                _ => None,
            };
            if let Some((codes, mode, label)) = languages
                && !codes.is_empty()
            {
                let names = language_preferences::summary(codes, mode, "");
                text.push_str(&format!(" Current rules require {label} in {names}."));
            } else if kind == Some("resolution") && c.media_requirements_enabled {
                text.push_str(&format!(
                    " The current minimum is {}p.",
                    c.minimum_resolution
                ));
            }
        }
        text
    }
}

pub(super) async fn explain(
    db: &SqlitePool,
    cfg: &Config,
    ids: &[i64],
    statuses: &mut HashMap<(i64, i32), RetryStatus>,
) -> Result<(), sqlx::Error> {
    let failures = latest(db, ids).await?;
    if failures.is_empty() {
        return Ok(());
    }
    let affected: Vec<_> = failures.iter().map(|f| f.series_id).collect();
    let settings = language_preferences::resolve_snapshot(db, cfg, &affected)
        .await
        .unwrap_or_default();
    for failure in failures {
        let Some(status) = statuses.get_mut(&(failure.series_id, failure.episode)) else {
            continue;
        };
        if status.timing == RetryTiming::Checking
            || (status.timing == RetryTiming::Blocked && status.reason != super::RETRY_DISABLED)
        {
            continue;
        }
        if let Some(reason) = failure.audio_hold {
            status.timing = RetryTiming::Blocked;
            status.reason = reason;
            continue;
        }
        if !cfg.auto_redownload_failed {
            status.timing = RetryTiming::Blocked;
            status.reason = super::RETRY_DISABLED.to_string();
        }
        let current = settings
            .get(&failure.series_id)
            .and_then(|r| r.as_ref().ok());
        let mut description = failure.describe(current.map(|p| &p.config));
        if !status.reason.is_empty() && !status.reason.contains("release queued; awaiting download")
        {
            description.push(' ');
            description.push_str(&status.reason);
        }
        status.reason = description;
    }
    Ok(())
}
