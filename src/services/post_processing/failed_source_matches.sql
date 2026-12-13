WITH installed AS MATERIALIZED (
            SELECT a.series_id, a.provider_id, a.grab_id, r.grabbed_at, json_extract(CASE WHEN json_valid(a.detail) THEN a.detail END, '$.file') AS file, e.value AS episode, r.hash, r.client_content_path AS root,
                   (CASE WHEN json_valid(a.detail) THEN a.detail END)->>'$.installed_path' AS installed_path,
                   (CASE WHEN json_valid(a.detail) THEN a.detail END)->>'$.installed_identity' AS installed_identity,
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
            SELECT f.id, f.grabbed_at, f.series_id, f.torrent_name, f.hash, f.client_content_path AS root,
                   f.source_identity, f.source_url,
                   CASE WHEN json_valid(f.episode_numbers) THEN f.episode_numbers END AS slots,
                   max(julianday(f.grabbed_at,'auto'),
                       julianday(coalesce(f.completed_seen_at,f.grabbed_at),'auto'),
                       coalesce((SELECT max(julianday(a.occurred_at,'auto')) FROM library_activity a
                                 WHERE a.series_id=f.series_id AND a.grab_id=f.id AND a.action='Failed'),
                                julianday(f.grabbed_at,'auto'))) AS attempt
            FROM grabbed_torrents f JOIN download_clients d ON d.id=f.download_client_id
            WHERE (?1 IS NULL OR f.id=?1) AND f.state='failed' AND d.kind='nzbget' AND f.hash!=''
              AND f.client_content_path LIKE '/%' AND f.client_removed_at IS NULL
              AND NOT EXISTS (SELECT 1 FROM library_activity done WHERE done.operation_key='failed_source_cleaned:'||f.id||':'||f.grabbed_at||':'||f.hash
                    AND done.action='Failed download source cleaned' AND done.grab_id=f.id AND done.series_id=f.series_id
                    AND json_extract(CASE WHEN json_valid(done.detail) THEN done.detail END,'$.version')=1
                    AND json_extract(CASE WHEN json_valid(done.detail) THEN done.detail END,'$.source_root')=f.client_content_path)
              AND f.library_migration_bridge IS NULL AND f.misgrab_action IS NULL
              AND NOT EXISTS (SELECT 1 FROM grabbed_torrent_series WHERE grab_id=f.id)
              AND NOT EXISTS (SELECT 1 FROM grabbed_torrent_numbering WHERE grab_id=f.id)
              AND NOT EXISTS (SELECT 1 FROM reviewed_pack_plans WHERE grab_id=f.id)
              AND NOT EXISTS (SELECT 1 FROM source_numbering_decisions WHERE info_hash=f.hash COLLATE NOCASE)
              AND NOT EXISTS (SELECT 1 FROM series_metadata_mapping_holds WHERE series_id=f.series_id)
              AND NOT EXISTS (SELECT 1 FROM pending_grabs WHERE series_id=f.series_id OR info_hash=f.hash COLLATE NOCASE)
        ),
        matches AS (
            SELECT f.id AS failed_id,i.* FROM failures f JOIN json_each(f.slots) wanted
            JOIN installed i ON i.series_id=f.series_id AND i.episode=wanted.value
                  AND i.placed>f.attempt AND i.hash!=f.hash COLLATE NOCASE
                  AND i.torrent_name!=f.torrent_name COLLATE NOCASE
                  AND (nullif(f.source_identity,'') IS NULL OR coalesce(i.source_identity,'')!=f.source_identity)
                  AND (nullif(f.source_url,'') IS NULL OR coalesce(i.source_url,'')!=f.source_url)
                  AND i.root!=f.root AND instr(i.root,rtrim(f.root,'/')||'/')!=1
                  AND instr(f.root,rtrim(i.root,'/')||'/')!=1
        ), eligible AS (
            SELECT f.*,s.title
        FROM failures f JOIN series s ON s.id=f.series_id
        WHERE json_type(f.slots)='array' AND json_array_length(f.slots)>0
          AND json_array_length(f.slots)=(SELECT count(DISTINCT value) FROM json_each(f.slots)
                                          WHERE type='integer' AND value BETWEEN 1 AND 2147483647)
          AND NOT EXISTS (SELECT 1 FROM episode_edition_reviews v WHERE v.decision IS NULL
                          AND (v.grab_id=f.id OR v.source_root=f.root OR (v.series_id=f.series_id
                               AND v.episode IN (SELECT value FROM json_each(f.slots)))))
          AND NOT EXISTS (SELECT 1 FROM json_each(f.slots) wanted WHERE NOT EXISTS (
                SELECT 1 FROM matches i WHERE i.failed_id=f.id AND i.episode=wanted.value))
        )
