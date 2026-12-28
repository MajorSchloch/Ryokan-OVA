-- Exact retained pack attempts only. Several failures can share one activity
-- row, so the retry key includes the episode. Never claim an older attempt.
SELECT a.id AS hold_id, a.occurred_at AS held_at, t.episode_number AS episode,
       g.id AS grab_id, g.grabbed_at, g.series_id, g.hash, g.download_client_id AS client_id,
       g.client_content_path AS content_path, g.release_mapping AS mapping,
       g.imported_episode_coverage AS coverage, g.imported_source_paths AS paths,
       1 AS audio, prior.id AS legacy_hold,
       CASE WHEN prior.id IS NULL AND first.id IS NULL THEN 1
            WHEN prior.id IS NOT NULL AND delayed.id IS NULL THEN 1 ELSE 2 END AS attempt
FROM grabbed_torrents g
JOIN series s ON s.id=g.series_id AND s.monitor_mode!='none'
JOIN download_clients c ON c.id=g.download_client_id AND c.enabled=1
    AND c.kind IN ('qbittorrent','transmission','deluge','rtorrent')
JOIN library_activity a ON a.operation_key='verification:'||g.id||':'||g.grabbed_at||':'||g.completed_seen_at||':'||s.id
    AND a.grab_id=g.id AND a.series_id=s.id AND a.provider_id=s.anilist_id
JOIN json_each(CASE WHEN json_valid(a.detail) THEN a.detail END,'$.checks') bad
JOIN episode_quality_tags t ON t.series_id=g.series_id AND t.release_title=g.torrent_name
    AND CAST(t.episode_number AS TEXT)=bad.key
JOIN episode_monitor_state m ON m.series_id=g.series_id AND m.episode_number=t.episode_number
JOIN episode_grab_history h ON h.id=(SELECT h2.id FROM episode_grab_history h2
    WHERE h2.series_id=g.series_id AND h2.episode_number=t.episode_number ORDER BY h2.id DESC LIMIT 1)
LEFT JOIN library_activity first ON first.operation_key='audio-retry:'||a.id||':'||bad.key||':1'
LEFT JOIN library_activity prior ON prior.operation_key='audio-retry:'||a.id||':'||bad.key||':done'
LEFT JOIN library_activity delayed ON delayed.operation_key='audio-retry:'||a.id||':'||bad.key||':recheck-wait'
WHERE g.state='imported' AND g.import_mode='partial' AND g.is_batch=1 AND g.verification='verified'
  AND g.hash NOT LIKE 'receive-%' AND g.client_removed_at IS NULL AND g.client_content_path!=''
  AND g.replacement_episode IS NULL AND g.replaced_by_grab_id IS NULL AND g.library_migration_bridge IS NULL
  AND g.imported_episode_coverage IS NOT NULL AND g.imported_source_paths IS NOT NULL
  AND CASE WHEN json_valid(g.release_mapping) THEN json_extract(g.release_mapping,'$.missing_backfill')=1
       AND json_type(g.release_mapping,'$.bound_source')='object'
       AND json_extract(g.release_mapping,'$.usenet_mirror') IS NULL END
  AND (?1 IS NULL OR g.series_id=?1) AND (?2 IS NULL OR t.episode_number=?2)
  AND a.action='Failed' AND a.reason=?3 AND a.occurred_at BETWEEN g.grabbed_at AND g.imported_at
  AND CASE WHEN json_valid(a.detail) THEN json_extract(a.detail,'$.release')=g.torrent_name
       AND json_extract(a.detail,'$.completed_at')=g.completed_seen_at END
  AND bad.value='dialogue_audio' AND t.state='failed' AND t.manual_override=0 AND m.monitored=1
  AND t.episode_number BETWEEN 1 AND s.episodes
  AND h.state='failed' AND h.is_batch=1 AND h.release_title=g.torrent_name
  AND h.grabbed_at BETWEEN g.grabbed_at AND a.occurred_at
  AND NOT EXISTS(SELECT 1 FROM episode_edition_reviews r WHERE r.grab_id=g.id
                 AND r.grabbed_at=g.grabbed_at AND r.series_id=g.series_id AND r.episode=t.episode_number)
  AND NOT EXISTS(SELECT 1 FROM library_activity fresh WHERE fresh.operation_key=
                 'audio-check:'||g.id||':'||g.grabbed_at||':'||g.completed_seen_at||':'||s.id||':'||bad.key)
  -- The old detector could report an execution failure as uncertain speech.
  -- Only its exact, unversioned hold qualifies for a single confirmation.
  AND (prior.id IS NULL OR (
       prior.id>a.id AND prior.action='Held' AND prior.reason=?5 AND prior.provider_id=s.anilist_id
       AND prior.grab_id=g.id AND prior.series_id=g.series_id
       AND CASE WHEN json_valid(prior.detail) THEN
           json_type(prior.detail,'$.audio_check_version') IS NULL
           AND json_type(prior.detail,'$.verification')='integer' AND json_extract(prior.detail,'$.verification')=a.id
           AND json_extract(prior.detail,'$.episodes')=json_array(t.episode_number)
           AND json_type(prior.detail,'$.attempt')='integer'
           AND json_extract(prior.detail,'$.attempt')=CASE WHEN first.id IS NULL THEN 1 ELSE 2 END
       END))
  AND NOT EXISTS(SELECT 1 FROM library_activity done WHERE done.operation_key='audio-retry:'||a.id||':'||bad.key||':recheck')
  AND (delayed.id IS NULL OR prior.id IS NOT NULL)
  AND (?4 OR delayed.id IS NULL OR CURRENT_TIMESTAMP>=datetime(delayed.occurred_at,'+15 minutes'))
  AND (?4 OR first.id IS NULL OR CURRENT_TIMESTAMP>=datetime(first.occurred_at,'+15 minutes'))
ORDER BY a.id, t.episode_number LIMIT 1
