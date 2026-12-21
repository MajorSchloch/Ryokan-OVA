-- One last comparison per download, never one extra storage row per pair.
-- Both records must still refer to the same failed attempts.
SELECT 'Last duplicate check against job #' || other.grab_id || ' · ' || pair.reason
FROM failed_source_duplicates pair
JOIN failed_source_checks keeper ON keeper.rejection_id=pair.survivor_id
JOIN library_activity other ON other.id=keeper.rejection_id AND other.action='Download file rejected'
JOIN grabbed_torrents job ON job.id=other.grab_id AND job.state='failed'
WHERE pair.rejection_id=c.rejection_id AND pair.status IN ('preview','held','different')
  AND c.status NOT IN ('removed','interrupted') AND keeper.status NOT IN ('removed','interrupted')
  AND job.client_removed_at IS NULL AND job.replaced_by_grab_id IS NULL
  AND CASE WHEN json_valid(other.detail) THEN
        other.detail->>'$.grabbed_at'=job.grabbed_at AND other.detail->>'$.job_key'=job.hash END
ORDER BY pair.status='preview' DESC, pair.next_check DESC, pair.survivor_id
LIMIT 1
