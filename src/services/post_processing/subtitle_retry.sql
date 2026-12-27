-- Only a single, timed-out slot of this exact imported attempt. The original
-- hold stays intact, including while a retry is waiting for its turn.
SELECT a.id AS hold_id, a.occurred_at AS held_at, t.episode_number AS episode,
       g.id AS grab_id, g.grabbed_at, g.series_id, g.hash, g.download_client_id AS client_id,
       g.client_content_path AS content_path, g.release_mapping AS mapping,
       g.imported_episode_coverage AS coverage, g.imported_source_paths AS paths,
       CASE WHEN second.id IS NOT NULL THEN 3 WHEN first.id IS NOT NULL THEN 2 ELSE 1 END AS attempt
FROM library_activity a
CROSS JOIN grabbed_torrents g ON g.id=a.grab_id AND g.series_id=a.series_id
JOIN download_clients c ON c.id=g.download_client_id AND c.enabled=1
JOIN series s ON s.id=g.series_id AND s.anilist_id=a.provider_id
JOIN episode_quality_tags t ON t.series_id=g.series_id AND t.release_title=g.torrent_name
    AND t.episode_number=CASE WHEN json_valid(a.detail) THEN json_extract(a.detail,'$.episodes[0]') END
JOIN episode_monitor_state m ON m.series_id=g.series_id AND m.episode_number=t.episode_number
JOIN episode_grab_history h ON h.id=(SELECT h2.id FROM episode_grab_history h2
    WHERE h2.series_id=g.series_id AND h2.episode_number=t.episode_number ORDER BY h2.id DESC LIMIT 1)
LEFT JOIN library_activity first ON first.operation_key='subtitle-retry:'||a.id||':1'
LEFT JOIN library_activity second ON second.operation_key='subtitle-retry:'||a.id||':2'
WHERE a.operation_key GLOB 'subtitle-hold:*' AND a.action='Held' AND a.reason=?1
  AND (?2 IS NULL OR a.id=?2)
  AND a.operation_key='subtitle-hold:'||g.id||':'||g.grabbed_at||':'||g.series_id||':['||t.episode_number||']'
  AND a.occurred_at BETWEEN g.grabbed_at AND g.imported_at
  AND CASE WHEN json_valid(a.detail) THEN json_extract(a.detail,'$.episodes')=json_array(t.episode_number)
      AND json_extract(a.detail,'$.release')=g.torrent_name END
  AND g.state='imported' AND g.import_mode='partial' AND g.is_batch=1 AND g.verification='verified'
  AND g.client_removed_at IS NULL AND g.download_client_id IS NOT NULL AND g.client_content_path!=''
  AND g.replacement_episode IS NULL AND g.replaced_by_grab_id IS NULL AND g.library_migration_bridge IS NULL
  AND g.imported_episode_coverage IS NOT NULL AND g.imported_source_paths IS NOT NULL
  AND CASE WHEN json_valid(g.release_mapping) THEN json_extract(g.release_mapping,'$.missing_backfill')=1 END
  AND t.state='failed' AND t.manual_override=0 AND m.monitored=1
  AND (s.monitor_mode!='all' OR coalesce(s.episodes,0)<=0 OR m.episode_number<=s.episodes)
  AND h.state='failed' AND h.is_batch=1 AND h.release_title=g.torrent_name
  AND h.grabbed_at BETWEEN g.grabbed_at AND a.occurred_at
  AND NOT EXISTS(SELECT 1 FROM episode_edition_reviews r WHERE r.grab_id=g.id
                 AND r.grabbed_at=g.grabbed_at AND r.series_id=g.series_id AND r.episode=t.episode_number)
  AND NOT EXISTS(SELECT 1 FROM library_activity done WHERE done.operation_key='subtitle-retry:'||a.id||':done')
  AND CURRENT_TIMESTAMP >= CASE WHEN second.id IS NOT NULL THEN datetime(second.occurred_at,'+60 minutes')
    WHEN first.id IS NOT NULL THEN datetime(first.occurred_at,'+15 minutes')
    ELSE datetime(a.occurred_at,'+5 minutes') END
ORDER BY a.id LIMIT 1
