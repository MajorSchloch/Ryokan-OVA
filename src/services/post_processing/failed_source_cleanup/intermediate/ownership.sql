-- Only the terminal transfer failure is eligible. A completed file that failed
-- import has its own, stricter preservation workflow.
WITH failed AS (
    SELECT g.*, s.anilist_id AS provider_id, d.label AS category,
           a.id AS failure_event, unixepoch(a.occurred_at,'auto') AS failed_at,
           json_extract(g.episode_numbers,'$[0]') AS episode
    FROM grabbed_torrents g
    JOIN series s ON s.id=g.series_id
    JOIN download_clients d ON d.id=g.download_client_id AND d.enabled=1 AND d.kind='nzbget'
    JOIN library_activity a ON a.operation_key='failed:'||g.id||':'||g.grabbed_at||':client_error'
        AND a.action='Failed' AND a.reason='client_error' AND a.detail=g.torrent_name
        AND a.grab_id=g.id AND a.series_id=g.series_id AND a.provider_id=s.anilist_id
    WHERE ?2 IS NULL AND g.id=?1 AND g.state='failed' AND g.failure_reason='client_error'
        AND {since} <= unixepoch(g.grabbed_at,'auto')
        AND g.is_batch=0 AND g.torrent_name!='' AND g.hash!=''
        AND json_type(g.episode_numbers)='array' AND json_array_length(g.episode_numbers)=1
        AND json_type(g.episode_numbers,'$[0]')='integer'
        AND json_extract(g.episode_numbers,'$[0]') BETWEEN 1 AND 2147483647
        AND g.misgrab_action IS NULL AND coalesce(g.verification,'')!='misgrab'
        AND g.replaced_by_grab_id IS NULL AND g.library_migration_bridge IS NULL
        AND g.completed_seen_at IS NULL AND g.client_removed_at IS NULL
        AND g.imported_at IS NULL AND g.import_mode IS NULL AND g.nzbget_cleanup_receipt IS NULL
        AND coalesce(g.imported_source_paths,'[]')='[]'
        AND coalesce(g.imported_episode_coverage,json_object())=json_object()
        AND NOT EXISTS(SELECT 1 FROM retained_download_files WHERE grab_id=g.id)
        AND NOT EXISTS(SELECT 1 FROM library_activity WHERE grab_id=g.id AND
            action IN ('Download file rejected','Failed download source cleaned','Imported','Upgraded'))
        AND NOT EXISTS(SELECT 1 FROM grabbed_torrents o WHERE o.id!=g.id
            AND (o.hash=g.hash COLLATE NOCASE OR (o.state='pending' AND
                 (o.series_id=g.series_id OR o.torrent_name=g.torrent_name COLLATE NOCASE))))
        AND NOT EXISTS(SELECT 1 FROM release_removal_requests WHERE series_id=g.series_id)
        AND NOT EXISTS(SELECT 1 FROM series_metadata_mapping_holds WHERE series_id=g.series_id)
        AND NOT EXISTS(SELECT 1 FROM source_numbering_decisions WHERE info_hash=g.hash COLLATE NOCASE)
    UNION ALL
    -- This branch takes the exact failure event from the fully validated
    -- torrent retirement. Its own hash must stay blocked. The replacement's
    -- hash may never be blocked, regardless of which client failed.
    SELECT g.*, s.anilist_id, d.label, a.id, unixepoch(a.occurred_at,'auto'),
           json_extract(g.episode_numbers,'$[0]')
    FROM grabbed_torrents g
    JOIN series s ON s.id=g.series_id
    JOIN download_clients d ON d.id=g.download_client_id AND d.enabled=1 AND d.kind='qbittorrent'
    JOIN library_activity a ON a.id=?2 AND a.grab_id=g.id AND a.series_id=g.series_id AND a.action='Failed'
    WHERE g.id=?1 AND g.state='failed' AND g.failure_reason='requirements_rejected'
        AND NOT EXISTS(SELECT 1 FROM grabbed_torrents o WHERE o.state='pending' AND
            (o.series_id=g.series_id OR o.torrent_name=g.torrent_name COLLATE NOCASE))
        AND NOT EXISTS(SELECT 1 FROM release_removal_requests WHERE series_id=g.series_id)
        AND NOT EXISTS(SELECT 1 FROM series_metadata_mapping_holds WHERE series_id=g.series_id)
), placements AS MATERIALIZED (
    SELECT id, series_id, provider_id, grab_id, occurred_at, operation_key,
           CASE WHEN json_valid(detail) THEN detail END AS detail
    FROM library_activity
    WHERE action IN ('Imported','Upgraded') AND series_id IN (SELECT series_id FROM failed)
)
SELECT f.id AS grab_id, f.series_id, f.provider_id, f.torrent_name AS release,
    f.grabbed_at, unixepoch(f.grabbed_at,'auto') AS grabbed_time, f.failed_at, f.failure_event,
    f.episode, f.hash AS job_key, f.category, f.download_client_id AS client_id,
    f.client_content_path AS recorded_path, r.id AS keeper_grab, r.grabbed_at AS keeper_attempt,
    r.hash AS keeper_key, unixepoch(r.imported_at,'auto') AS imported_time,
    i.id AS import_event, r.torrent_name AS keeper_release, i.detail->>'$.file' AS file,
    coalesce(i.detail->>'$.installed_path',rf.library) AS installed_path,
    coalesce(i.detail->>'$.installed_identity',rf.library_identity) AS installed_identity
FROM failed f
JOIN episode_quality_tags t ON t.series_id=f.series_id AND t.episode_number=f.episode
    AND t.state='completed' AND t.needs_review=0
JOIN grabbed_torrents r ON r.series_id=f.series_id AND r.state='imported'
    AND r.hash!='' AND r.hash!=f.hash COLLATE NOCASE
    AND r.torrent_name=t.release_title AND r.torrent_name!='' AND r.torrent_name!=f.torrent_name COLLATE NOCASE
    AND (nullif(f.source_identity,'') IS NULL OR coalesce(r.source_identity,'')!=f.source_identity)
    AND (nullif(f.source_url,'') IS NULL OR coalesce(r.source_url,'')!=f.source_url)
    AND r.replaced_by_grab_id IS NULL AND r.library_migration_bridge IS NULL
    AND coalesce(r.failure_reason,'')='' AND r.misgrab_action IS NULL AND coalesce(r.verification,'')!='misgrab'
    AND unixepoch(r.grabbed_at,'auto')>f.failed_at
    AND unixepoch(r.imported_at,'auto')>=unixepoch(r.grabbed_at,'auto')
    AND json(CASE WHEN json_valid(r.imported_episode_coverage) THEN r.imported_episode_coverage END)
        =json_object(CAST(f.series_id AS TEXT),json(f.episode_numbers))
JOIN placements i ON i.series_id=f.series_id AND i.provider_id=f.provider_id
    AND i.grab_id=r.id
    AND i.operation_key='import:'||r.id||':'||r.grabbed_at||':'||f.series_id||':'||(i.detail->>'$.file')
    AND i.detail->>'$.release'=r.torrent_name AND i.detail->'$.episodes'=json(f.episode_numbers)
    AND i.detail->>'$.rules_at_import.quality_gates_enabled'=1
    AND unixepoch(i.occurred_at,'auto')>=unixepoch(r.grabbed_at,'auto')
LEFT JOIN retained_download_files rf ON rf.grab_id=r.id AND rf.grabbed_at=r.grabbed_at
WHERE (rf.id IS NULL OR (rf.hash=r.hash AND rf.series_id=f.series_id AND rf.client_id=r.download_client_id
       AND rf.status!='interrupted' AND rf.episodes_json=json(f.episode_numbers)))
    AND ((json_type(i.detail,'$.installed_path') IS NULL AND json_type(i.detail,'$.installed_identity') IS NULL
            AND rf.library LIKE '/%' AND rf.library_identity!='')
        OR (i.detail->>'$.installed_path' LIKE '/%' AND i.detail->>'$.installed_identity'!=''
            AND (rf.id IS NULL OR (rf.library=i.detail->>'$.installed_path'
                                   AND rf.library_identity=i.detail->>'$.installed_identity'))))
    AND NOT EXISTS(SELECT 1 FROM placements newer
        WHERE newer.series_id=f.series_id AND newer.id!=i.id
            AND (newer.id>i.id OR julianday(newer.occurred_at,'auto')>=julianday(i.occurred_at,'auto'))
            AND (newer.detail IS NULL OR json_type(newer.detail,'$.episodes') IS NOT 'array'
                 OR EXISTS(SELECT 1 FROM json_each(newer.detail,'$.episodes') WHERE value=f.episode)))
    AND NOT EXISTS(SELECT 1 FROM pending_grabs WHERE series_id=f.series_id OR info_hash COLLATE NOCASE IN (f.hash,r.hash))
    AND NOT EXISTS(SELECT 1 FROM grabbed_torrent_series WHERE grab_id IN (f.id,r.id))
    AND NOT EXISTS(SELECT 1 FROM grabbed_torrent_numbering WHERE grab_id IN (f.id,r.id))
    AND NOT EXISTS(SELECT 1 FROM reviewed_pack_plans WHERE grab_id IN (f.id,r.id))
    AND NOT EXISTS(SELECT 1 FROM episode_edition_reviews WHERE decision IS NULL AND
        (grab_id IN (f.id,r.id) OR (series_id=f.series_id AND episode=f.episode)))
    AND NOT EXISTS(SELECT 1 FROM torrent_seed_reviews WHERE
        (hash=r.hash COLLATE NOCASE OR (?2 IS NULL AND hash=f.hash COLLATE NOCASE))
        AND blocked_at IS NOT NULL AND unblocked_at IS NULL)
LIMIT 2
