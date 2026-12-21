-- Retirement proves the original path and complete manifest. The probe made
-- during this failed attempt supplies the file identity missing from that
-- manifest. Never refresh it from the candidate on disk.
SELECT g.id, g.hash, g.series_id, g.grabbed_at, g.download_client_id AS client_id,
       g.torrent_name AS release, g.client_content_path AS source, s.anilist_id AS provider_id,
       g.episode_numbers AS episodes, d.download_path, r.retirement_snapshot AS snapshot,
       r.blocked_at, r.retired_at, a.id AS retirement_id, p.identity, p.size, f.id AS failure_id
FROM grabbed_torrents g
JOIN series s ON s.id=g.series_id
JOIN download_clients d ON d.id=g.download_client_id AND d.kind='qbittorrent'
     AND d.enabled=1 AND {since} <= unixepoch(g.grabbed_at)
JOIN torrent_seed_reviews r ON r.client_id=d.id AND r.hash=g.hash
     AND r.retirement_owner=g.id AND r.retirement_attempt=g.grabbed_at
     AND r.verdict='Rejected' AND r.unblocked_at IS NULL
     AND r.reason=r.retirement_reason AND r.name=g.torrent_name
     AND r.retirement_snapshot->>'$.item.category'=d.label AND d.label!=''
     AND r.retirement_snapshot->>'$.owner.imported_source_paths' IS g.imported_source_paths
     AND r.retirement_snapshot->>'$.owner.imported_episode_coverage' IS g.imported_episode_coverage
JOIN library_activity a ON a.grab_id=g.id AND a.action='Source retired'
     AND a.operation_key='source-retirement:'||d.id||':'||r.hash||':'||g.id||':'||g.grabbed_at
     AND a.series_id=g.series_id AND a.provider_id=s.anilist_id
     AND a.detail=r.retirement_snapshot AND a.title=r.name AND a.reason=r.retirement_reason
JOIN library_activity f ON f.grab_id=g.id AND f.series_id=g.series_id AND f.provider_id=s.anilist_id
     AND f.action='Failed' AND f.reason=?2 AND f.id<a.id
     AND ((f.operation_key='failed:'||g.id||':'||g.grabbed_at||':'||?2 AND f.detail=g.torrent_name)
       OR (f.operation_key='verification:'||g.id||':'||g.grabbed_at||':'||g.completed_seen_at||':'||s.id
           AND CASE WHEN json_valid(f.detail) THEN f.detail->>'$.release'=g.torrent_name
           AND f.detail->>'$.completed_at'=g.completed_seen_at
           AND (SELECT json_group_array(key) FROM json_each(f.detail,'$.checks'))
                   =json_array(CAST(g.episode_numbers->>'$[0]' AS TEXT)) END))
JOIN media_probe_cache p ON p.path=g.client_content_path AND p.size>0 AND p.identity IS NOT NULL
     AND julianday(p.cached_at,'auto') BETWEEN julianday(g.completed_seen_at,'auto') AND julianday(f.occurred_at,'auto')
WHERE g.id=?1 AND g.state='failed' AND g.failure_reason='requirements_rejected' AND g.is_batch=0
  AND g.verification='verified' AND g.misgrab_action IS NULL
  AND julianday(g.completed_seen_at,'auto')>=julianday(g.grabbed_at,'auto')
  AND julianday(r.blocked_at,'auto')>=julianday(f.occurred_at,'auto')
  AND julianday(r.retired_at,'auto')>=julianday(r.blocked_at,'auto')
  AND julianday(g.client_removed_at,'auto') BETWEEN julianday(r.retired_at,'auto') AND julianday(a.occurred_at,'auto')
  AND g.replaced_by_grab_id IS NULL AND g.library_migration_bridge IS NULL
  AND g.import_mode IS NULL AND g.imported_at IS NULL AND g.nzbget_cleanup_receipt IS NULL
  AND coalesce(g.imported_source_paths,'[]')='[]'
  AND coalesce(g.imported_episode_coverage,json_object())=json_object()
  AND NOT EXISTS(SELECT 1 FROM pending_grabs WHERE info_hash=g.hash COLLATE NOCASE OR series_id=g.series_id)
  AND NOT EXISTS(SELECT 1 FROM grabbed_torrent_series WHERE grab_id=g.id)
  AND NOT EXISTS(SELECT 1 FROM grabbed_torrent_numbering WHERE grab_id=g.id)
  AND NOT EXISTS(SELECT 1 FROM reviewed_pack_plans WHERE grab_id=g.id)
  AND NOT EXISTS(SELECT 1 FROM source_numbering_decisions WHERE info_hash=g.hash COLLATE NOCASE)
  AND NOT EXISTS(SELECT 1 FROM torrent_seed_reviews o WHERE
      (o.client_id!=d.id OR o.hash!=g.hash) AND (o.hash=g.hash COLLATE NOCASE OR o.retirement_owner=g.id
       OR o.retirement_snapshot->>'$.item.content_path'=g.client_content_path))
  AND NOT EXISTS(SELECT 1 FROM grabbed_torrents o WHERE o.id!=g.id
      AND (o.hash=g.hash COLLATE NOCASE OR EXISTS(SELECT 1 FROM json_each(o.imported_source_paths)
           WHERE value=g.client_content_path)
        OR (coalesce(o.client_content_path,'')!='' AND
           (rtrim(o.client_content_path,'/')=g.client_content_path
            OR instr(g.client_content_path,rtrim(o.client_content_path,'/')||'/')=1
            OR instr(o.client_content_path,g.client_content_path||'/')=1))))
  AND NOT EXISTS(SELECT 1 FROM retained_download_files o WHERE o.grab_id=g.id
       OR o.source=g.client_content_path OR o.library=g.client_content_path
       OR o.source_identity=p.identity OR o.library_identity=p.identity)
  AND NOT EXISTS(SELECT 1 FROM episode_edition_reviews v WHERE v.decision IS NULL
       AND (v.grab_id=g.id OR v.source_root=g.client_content_path OR v.source_path=g.client_content_path
         OR v.current_path=g.client_content_path OR v.source_identity=p.identity OR v.current_identity=p.identity))
LIMIT 2
