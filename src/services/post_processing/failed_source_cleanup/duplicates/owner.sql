-- Reuse the failure guards in failed_source_matches.sql, but a second
-- rejected download is never an installed episode or a quality upgrade.
SELECT EXISTS (
    SELECT 1 FROM failures f
    JOIN grabbed_torrents g ON g.id=f.id JOIN download_clients d ON d.id=g.download_client_id
    JOIN series s ON s.id=g.series_id AND s.anilist_id=?8
    JOIN library_activity a ON a.id=?2 AND a.series_id=s.id AND a.provider_id=s.anilist_id
        AND a.grab_id=g.id AND a.action='Download file rejected' AND a.operation_key=?15 AND a.detail=?16
    JOIN failed_source_checks c ON c.rejection_id=a.id
    WHERE f.id=?1 AND f.series_id=?3 AND f.hash=?4 AND g.grabbed_at=?5 AND g.completed_seen_at=?6
      AND g.download_client_id=?7 AND d.enabled=1 AND d.remove_completed=1
      AND {since} <= unixepoch(g.grabbed_at) AND g.failure_reason='requirements_rejected'
      AND g.replaced_by_grab_id IS NULL AND g.imported_at IS NULL AND g.is_batch=0
      AND coalesce(g.verification,'')!='misgrab' AND g.nzbget_cleanup_receipt IS NULL
      AND coalesce(g.imported_source_paths,'[]')='[]'
      AND coalesce(g.imported_episode_coverage,json_object())=json_object()
      AND json(f.slots)=?9 AND f.root=?10 AND f.torrent_name=?11
      AND ((?17 IS NULL AND c.status NOT IN ('removed','interrupted'))
           OR (c.status='interrupted' AND c.stage=?17))
      AND NOT EXISTS(SELECT 1 FROM grabbed_torrents o WHERE o.id!=g.id
          AND (o.hash=g.hash COLLATE NOCASE OR EXISTS(SELECT 1 FROM json_each(o.imported_source_paths) WHERE value=?12)
           OR (coalesce(o.client_content_path,'')!='' AND
           (o.client_content_path=f.root OR instr(?12,rtrim(o.client_content_path,'/')||'/')=1
            OR instr(o.client_content_path,rtrim(f.root,'/')||'/')=1))))
      -- A moved duplicate still needs the two independent records of the
      -- original attempt. Never refresh the historical probe from today's file.
      AND (?18 IS NULL OR EXISTS(
          SELECT 1 FROM media_probe_cache p JOIN library_activity b
            ON b.grab_id=g.id AND b.series_id=s.id AND b.provider_id=s.anilist_id AND b.id>a.id
              AND b.action='Failed' AND b.reason=?19
              AND ((b.operation_key='failed:'||g.id||':'||g.grabbed_at||':'||?19 AND b.detail=g.torrent_name)
                OR (b.operation_key='verification:'||g.id||':'||g.grabbed_at||':'||g.completed_seen_at||':'||s.id
                  AND CASE WHEN json_valid(b.detail) THEN b.detail->>'$.release'=g.torrent_name
                    AND b.detail->>'$.completed_at'=g.completed_seen_at END))
          WHERE p.path=?12 AND p.identity=?13
            AND EXISTS(SELECT 1 FROM json_each(CASE WHEN json_valid(p.probe_json)
                  THEN p.probe_json END,'$.streams') stream
                WHERE CASE WHEN stream.type='object' THEN stream.value->>'$.codec_type'='video'
                  AND json_type(stream.value,'$.height')='integer' AND stream.value->>'$.height'>0 END)
            AND p.size=CAST(substr(?13,4) AS INTEGER)
            AND julianday(g.completed_seen_at,'auto')>=julianday(g.grabbed_at,'auto')
            AND julianday(p.cached_at,'auto') BETWEEN julianday(g.completed_seen_at,'auto') AND julianday(a.occurred_at,'auto')
            AND julianday(b.occurred_at,'auto')>=julianday(a.occurred_at,'auto')))
      AND NOT EXISTS(SELECT 1 FROM retained_download_files o WHERE o.source=?12 OR o.library=?12
                     OR o.source_identity IN (?13,?18) OR o.library_identity IN (?13,?18))
      AND NOT EXISTS(SELECT 1 FROM episode_edition_reviews v WHERE v.decision IS NULL AND
          (v.grab_id=f.id OR v.source_root=f.root OR (v.series_id=f.series_id AND v.episode=json_extract(?9,'$[0]'))
           OR v.source_path=?12 OR v.current_path=?12 OR v.source_identity IN (?13,?18) OR v.current_identity IN (?13,?18)))
      AND NOT EXISTS(SELECT 1 FROM torrent_seed_reviews WHERE hash=f.hash COLLATE NOCASE AND blocked_at IS NOT NULL AND unblocked_at IS NULL)
      AND NOT EXISTS(SELECT 1 FROM library_activity other WHERE other.action='Download file rejected'
          AND other.grab_id=g.id AND other.id!=a.id AND
              (CASE WHEN json_valid(other.detail) THEN other.detail->>'$.grabbed_at'=g.grabbed_at ELSE 1 END))
      AND NOT EXISTS(SELECT 1 FROM library_activity b WHERE b.operation_key=?14)
)
