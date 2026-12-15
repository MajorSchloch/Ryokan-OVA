-- Deliberately excludes packs, numbered selections, current receipts,
-- replacement chains and anything outside a single completed episode.
SELECT g.import_mode,g.series_id,g.download_client_id AS client_id,d.kind,g.hash,g.grabbed_at,
       unixepoch(g.imported_at)*1000+CAST(substr(strftime('%f',g.imported_at),4) AS INTEGER) AS imported_ms,
       t.episode_number AS episode,
       g.imported_source_paths->>0 AS source,g.client_content_path AS source_root,
       a.detail->>'$.file' AS filename
FROM grabbed_torrents g
JOIN download_clients d ON d.id=g.download_client_id AND d.enabled=1
JOIN series s ON s.id=g.series_id
LEFT JOIN (SELECT id,grab_id,series_id,provider_id,operation_key,action,
      CASE WHEN json_valid(detail) THEN detail END AS detail
      FROM library_activity WHERE grab_id=?1 AND action IN ('Imported','Upgraded')) a ON a.grab_id=g.id
JOIN episode_quality_tags t ON t.series_id=g.series_id
    AND t.episode_number=(g.episode_numbers->>0)
    AND t.state='completed' AND t.needs_review=0 AND t.release_title=g.torrent_name
WHERE g.id=?1 AND g.state='imported' AND g.is_batch=0
    AND (g.import_mode='hardlink' OR (g.import_mode='copy' AND d.kind='nzbget'))
    AND julianday(g.imported_at)>=julianday(g.grabbed_at) AND g.hash!=''
    AND g.client_removed_at IS NULL AND g.nzbget_cleanup_receipt IS NULL
    AND json_array_length(g.imported_source_paths)=1
    AND json_type(g.imported_source_paths,'$[0]')='text'
    AND t.episode_number>0
    -- Missing activity can support a held comparison only. An existing
    -- malformed or contradictory activity must never look like an absent one.
    AND ((a.id IS NULL AND d.kind='nzbget') OR (
        a.series_id=g.series_id AND a.provider_id=s.anilist_id
        AND json_type(a.detail,'$.file')='text' AND length(a.detail->>'$.file')>0
        AND json_type(a.detail,'$.installed_identity') IS NULL
        AND json_type(a.detail,'$.installed_path') IS NULL
        AND (a.detail->>'$.release')=g.torrent_name
        AND a.operation_key='import:'||g.id||':'||g.grabbed_at||':'||g.series_id||':'||(a.detail->>'$.file')
        AND (a.detail->>'$.rules_at_import.quality_gates_enabled')=1
        AND (a.detail->'$.episodes')=json_array(t.episode_number)
    ))
    AND json(g.episode_numbers)=json_array(t.episode_number)
    AND json(g.imported_episode_coverage)=json_object(CAST(g.series_id AS TEXT),json_array(t.episode_number))
    AND NOT EXISTS (SELECT 1 FROM retained_download_files r WHERE r.grab_id=g.id OR r.source=(g.imported_source_paths->>0))
    AND NOT EXISTS (SELECT 1 FROM source_numbering_decisions WHERE info_hash=g.hash COLLATE NOCASE)
    AND NOT EXISTS (SELECT 1 FROM library_activity b WHERE b.grab_id=g.id AND b.id!=a.id AND b.action IN ('Imported','Upgraded'))
    AND (d.kind='nzbget' OR (d.kind='qbittorrent' AND g.verification='verified'
        AND EXISTS(SELECT 1 FROM torrent_seed_reviews r WHERE r.client_id=d.id AND r.hash=g.hash COLLATE NOCASE
              AND r.verdict='Accepted' AND r.retired_at IS NULL AND r.blocked_at IS NULL)))
LIMIT 2
