-- Size is a cheap shortlist only. A preview is never proof for a later apply.
WITH live AS MATERIALIZED (
    SELECT a.id, a.series_id, a.provider_id, g.download_client_id AS client,
           unixepoch(a.occurred_at,'auto') AS created, a.detail->'$.episodes' AS episodes,
           CAST(substr(a.detail->>'$.source_identity',4) AS INTEGER) AS bytes
    FROM failed_source_checks c
    JOIN library_activity a ON a.id=c.rejection_id AND a.action='Download file rejected'
    JOIN grabbed_torrents g ON g.id=a.grab_id AND g.state='failed'
         AND g.failure_reason='requirements_rejected' AND g.is_batch=0
         AND g.client_removed_at IS NULL AND g.replaced_by_grab_id IS NULL
    WHERE c.status NOT IN ('removed','interrupted')
      AND EXISTS (SELECT 1 FROM config WHERE id=1 AND post_processing_enabled=1)
      AND NOT EXISTS (SELECT 1 FROM library_activity done WHERE done.operation_key=
                       'failed_source_cleaned:'||g.id||':'||g.grabbed_at||':'||g.hash)
      AND CASE WHEN json_valid(a.detail) THEN
          g.grabbed_at=a.detail->>'$.grabbed_at' AND g.hash=a.detail->>'$.job_key'
          AND a.detail->>'$.recovered_from' IS NULL
          AND json_array_length(a.detail,'$.episodes')=1
          AND a.detail->>'$.source_identity' LIKE 'v2:%' END
      AND NOT EXISTS (SELECT 1 FROM failed_source_duplicates d
                      WHERE d.survivor_id=a.id AND d.status='interrupted')
)
SELECT newer.id, older.id
FROM live newer JOIN live older USING(series_id,provider_id,client,episodes,bytes)
LEFT JOIN failed_source_duplicates d ON d.rejection_id=newer.id AND d.survivor_id=older.id
WHERE newer.id>older.id AND newer.bytes>0
  AND NOT EXISTS (SELECT 1 FROM download_residue p JOIN library_activity a ON a.grab_id=p.keeper
                  WHERE a.id=newer.id AND p.status IN ('interrupted','removed'))
  AND NOT EXISTS (SELECT 1 FROM failed_source_duplicates p
                  WHERE p.survivor_id=newer.id AND p.status='removed')
  AND (d.status IS NULL OR (d.status IN ('held','preview') AND
       (d.next_check<=unixepoch() OR (?1 AND d.status='preview'))))
-- Merge new pairs and due retries in time order. Switching from preview
-- to apply makes a preview due as of its check time, without starving retries.
ORDER BY CASE WHEN ?1 AND d.status='preview' THEN d.next_check-86400
              ELSE coalesce(d.next_check,newer.created,0) END,
         newer.id,older.id LIMIT 1
