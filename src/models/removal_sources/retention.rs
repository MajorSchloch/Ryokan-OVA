use std::path::Path;

/// A retired library entry can still own a download. Check both snapshots under
/// the same database lease as the unlink. Only the removal that proved its own
/// exact snapshot may exclude that single row.
pub(crate) async fn guard_source(
    db: &mut sqlx::SqliteConnection,
    hash: &str,
    root: &Path,
    source: &Path,
    identity: &str,
    own_snapshot: Option<i64>,
) -> Result<(), String> {
    let root = root.to_str().ok_or("Invalid download folder")?;
    let source = source.to_str().ok_or("Invalid download file")?;
    let overlap: bool = sqlx::query_scalar(
        "WITH cases AS (
            SELECT hash,content_path,evidence,final_evidence FROM removed_release_downloads
            WHERE status IN ('captured','held','protected') AND id IS NOT ?1
         ), records(body) AS (
            SELECT evidence FROM cases UNION ALL SELECT final_evidence FROM cases WHERE final_evidence IS NOT NULL
         ), paths(path) AS (
            SELECT content_path FROM cases UNION ALL SELECT body->>'$.content_path' FROM records
            UNION ALL SELECT j.value FROM records,json_each(CASE WHEN json_valid(body->>'$.source_paths')
                THEN body->>'$.source_paths' END) j WHERE j.type='text'
            UNION ALL SELECT json_extract(body->>'$.cleanup_receipt','$.source_root') FROM records
                WHERE json_valid(body->>'$.cleanup_receipt')
            UNION ALL SELECT j.value->>'$.source' FROM records,json_each(body,'$.source_files') j
            UNION ALL SELECT j.value->>'$.source' FROM records,json_each(body,'$.review_files') j
         ) SELECT EXISTS(SELECT 1 FROM cases WHERE hash=?2 COLLATE NOCASE)
            OR EXISTS(SELECT 1 FROM paths WHERE coalesce(path,'')!='' AND
               (rtrim(path,'/') IN (?3,?4) OR instr(?4,rtrim(path,'/')||'/')=1 OR instr(path,rtrim(?3,'/')||'/')=1))
            OR EXISTS(SELECT 1 FROM records,json_each(body,'$.source_files') j WHERE j.value->>'$.source_identity'=?5)
            OR EXISTS(SELECT 1 FROM records,json_each(body,'$.review_files') j WHERE j.value->>'$.source_identity'=?5)",
    ).bind(own_snapshot).bind(hash).bind(root).bind(source).bind(identity)
        .fetch_one(db).await.map_err(|e| format!("Cannot check removed download ownership: {e}"))?;
    if overlap {
        return Err(
            "Another removal still claims this download. Review its saved source ownership.".into(),
        );
    }
    Ok(())
}
