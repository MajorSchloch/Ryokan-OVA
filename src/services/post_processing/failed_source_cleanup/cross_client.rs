//! A rejected torrent that has already left qBittorrent can have an
//! independent, rejected NZBGet copy. Only the former is a removal target.
//! Neither a retirement nor matching filenames establish content equality.
use super::{
    AppState, Path, Rejection, SqliteConnection, SqlitePool, check_episode_number, config,
    download_clients, download_root, duplicates, exact_folder, extra::Plan, media, media_info,
    replacement_for, retained_cleanup::Candidate, retained_source_guard, transfer,
};
use crate::{
    models::{grabbed_torrents::REQUIREMENTS_FAILURE, removal_sources},
    services::download_client::normalize_info_hash,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::Duration;

pub(super) mod installed;
#[cfg(all(test, unix))]
mod tests;

fn error(e: sqlx::Error) -> String {
    format!("Cannot verify retired source ownership: {e}")
}

pub(super) async fn candidates(db: &SqlitePool) -> Result<Vec<i64>, String> {
    sqlx::query_scalar(
        "SELECT DISTINCT g.id FROM torrent_seed_reviews r
         JOIN grabbed_torrents g ON g.id=r.retirement_owner AND g.hash=r.hash
           AND g.grabbed_at=r.retirement_attempt AND g.download_client_id=r.client_id
         JOIN download_clients d ON d.id=r.client_id AND d.kind='qbittorrent'
         WHERE g.state='failed' AND g.failure_reason='requirements_rejected' AND g.is_batch=0
           AND g.client_removed_at IS NOT NULL AND r.verdict='Rejected'
           AND r.retired_at IS NOT NULL AND r.blocked_at IS NOT NULL AND r.unblocked_at IS NULL
         ORDER BY g.id",
    )
    .fetch_all(db)
    .await
    .map_err(error)
}

#[derive(sqlx::FromRow)]
struct Retired {
    id: i64,
    hash: String,
    series_id: i64,
    grabbed_at: String,
    client_id: i64,
    release: String,
    source: String,
    provider_id: i64,
    episodes: String,
    download_path: String,
    snapshot: String,
    blocked_at: String,
    retired_at: String,
    retirement_id: i64,
    failure_id: i64,
    identity: String,
    size: i64,
}

impl Retired {
    fn candidate(&self, root: &Path) -> Candidate {
        Candidate {
            id: 0,
            grab_id: self.id,
            hash: self.hash.clone(),
            grabbed_at: self.grabbed_at.clone(),
            series_id: self.series_id,
            client_id: self.client_id,
            episodes_json: self.episodes.clone(),
            source_root: root.display().to_string(),
            source: self.source.clone(),
            source_identity: self.identity.clone(),
            library: String::new(),
            library_identity: String::new(),
        }
    }

    fn validate(&self, root: &Path) -> Result<i32, String> {
        let [episode]: [i32; 1] = serde_json::from_str(&self.episodes)
            .map_err(|_| "The retired job does not identify a single episode")?;
        let snapshot: Value =
            serde_json::from_str(&self.snapshot).map_err(|_| "Unreadable source retirement")?;
        let owner = &snapshot["owner"];
        let item = &snapshot["item"];
        let file = &snapshot["files"][0];
        let name = file["name"].as_str().ok_or("Missing source name")?;
        let path = Path::new(&self.source);
        if !root.is_absolute()
            || root.parent().is_none()
            || !self.download_path.is_empty() && Path::new(&self.download_path) != root
            || item["save_path"].as_str().map(Path::new) != Some(root)
            || root.join(name).to_str() != Some(self.source.as_str())
            || path.file_name().and_then(|n| n.to_str()) != Some(name)
            || name.contains('\\')
            || name.starts_with('.')
            || !path
                .extension()
                .is_some_and(|s| s.eq_ignore_ascii_case("mkv"))
            || !media::parse_episode_span(&name.to_ascii_lowercase()).is_some_and(|s| {
                !s.special && episode > 0 && s.first == episode && s.last == episode
            })
        {
            return Err("The retired source must be a single matching episode directly in the authorized qBittorrent directory".into());
        }
        if normalize_info_hash(&self.hash).as_ref() != Some(&self.hash)
            || owner["id"] != self.id
            || owner["grabbed_at"] != self.grabbed_at
            || owner["download_client_id"] != self.client_id
            || owner["series_id"] != self.series_id
            || owner["state"] != "failed"
            || owner["failure_reason"] != "requirements_rejected"
            || owner["verification"] != "verified"
            || owner.get("import_mode") != Some(&Value::Null)
            || owner.get("imported_at") != Some(&Value::Null)
            || owner.get("imported_source_paths").is_none()
            || owner.get("imported_episode_coverage").is_none()
            || item["hash"] != self.hash
            || item["name"] != self.release
            || item["content_path"] != self.source
            || item["size"] != self.size
            || snapshot["files"]
                .as_array()
                .is_none_or(|files| files.len() != 1)
            || file["size"] != self.size
            || file["wanted"].as_bool() != Some(true)
            || file["progress"].as_f64() != Some(1.0)
        {
            return Err("The retired torrent's original owner or complete file manifest cannot be confirmed".into());
        }
        Ok(episode)
    }
}

#[derive(sqlx::FromRow)]
struct Keeper {
    rejection_id: i64,
    operation_key: String,
    detail: String,
    reserved: bool,
}

// An NZBGet rejection can have a second fingerprint for the installed
// replacement. Only the download's digest is comparable to the torrent.
// Validate both roles on every read and pin both in the retirement plan.
async fn fingerprints(
    db: &mut SqliteConnection,
    retired: &Retired,
    keeper: &Keeper,
    keep: &Rejection,
) -> Result<(Option<String>, Option<Value>), String> {
    let rows: Vec<(String, String, Vec<u8>)> = sqlx::query_as(
        "SELECT binding,identity,digest FROM failed_source_fingerprints
         WHERE rejection_id=? ORDER BY binding LIMIT 3",
    )
    .bind(keeper.rejection_id)
    .fetch_all(&mut *db)
    .await
    .map_err(error)?;
    if rows.is_empty() {
        return Ok((None, None));
    }
    let conflict = "The saved download and replacement fingerprints cannot be verified";
    let mut download = None;
    let mut installed = None;
    for (binding, identity, digest) in rows {
        if digest.len() != 32 {
            return Err(conflict.into());
        }
        if binding == keeper.operation_key {
            if identity != keep.source_identity {
                return Err(conflict.into());
            }
            download = Some(hex::encode(digest));
        } else {
            if installed.is_some()
                || identity == keep.source_identity
                || identity == retired.identity
            {
                return Err(conflict.into());
            }
            let file = replacement_for(
                db,
                keeper.rejection_id,
                keep,
                Some((retired.id, &retired.grabbed_at)),
            )
            .await?;
            if file.library_identity != identity
                || transfer::binding(db, keeper.rejection_id, keep, Some(&file), true).await?
                    != binding
            {
                return Err(conflict.into());
            }
            installed = Some(json!([binding, identity, hex::encode(digest)]));
        }
    }
    Ok((Some(download.ok_or(conflict)?), installed))
}

struct Pair {
    plan: Plan,
    rejection: Rejection,
    torrent: Candidate,
}

// Count independent receipts before comparing files. Never pick the first of
// several possible keepers or silently substitute another one during apply.
async fn shortlist(
    db: &mut SqliteConnection,
    id: i64,
    root: &Path,
) -> Result<(Retired, i32, Vec<Keeper>), String> {
    let query = format!(
        include_str!("cross_client/retired.sql"),
        since = download_clients::CLEANUP_ROUTE_SINCE
    );
    let mut rows = sqlx::query_as::<_, Retired>(sqlx::AssertSqlSafe(query))
        .bind(id)
        .bind(REQUIREMENTS_FAILURE)
        .fetch_all(&mut *db)
        .await
        .map_err(error)?;
    if rows.len() != 1 {
        return Err("Missing or conflicting failure, inspection, retirement or ownership records for this torrent".into());
    }
    let r = rows.remove(0);
    let episode = r.validate(root)?;
    let source = Path::new(&r.source);
    // A single-file torrent's ownership boundary is its file, not the
    // shared save directory containing unrelated jobs.
    removal_sources::guard_source(db, &r.hash, source, source, &r.identity, None).await?;
    let keepers = sqlx::query_as::<_, Keeper>(
        "SELECT c.rejection_id,a.operation_key,a.detail,
                EXISTS(SELECT 1 FROM download_residue o WHERE o.keeper=g.id
                    AND o.status='interrupted' AND (o.grab!=?5 OR o.attempt!=?6 OR o.kind!=?7)) reserved
         FROM failed_source_checks c
         JOIN library_activity a ON a.id=c.rejection_id AND a.action='Download file rejected'
         JOIN grabbed_torrents g ON g.id=a.grab_id AND g.state='failed'
           AND g.failure_reason='requirements_rejected' AND g.client_removed_at IS NULL
         JOIN download_clients d ON d.id=g.download_client_id AND d.kind='nzbget'
         WHERE c.status='held' AND c.stage='' AND a.series_id=?1 AND a.provider_id=?2
           AND CASE WHEN json_valid(a.detail) THEN
               a.detail->'$.episodes'=json_array(?3) AND a.detail->>'$.grabbed_at'=g.grabbed_at
               AND a.detail->>'$.job_key'=g.hash AND a.detail->>'$.failure'=a.reason
               AND a.detail->>'$.source_identity' LIKE 'v2:'||?4||':%' END
         LIMIT 2",
    )
    .bind(r.series_id)
    .bind(r.provider_id)
    .bind(episode)
    .bind(r.size)
    .bind(id)
    .bind(&r.grabbed_at)
    .bind(super::extra::DUPLICATE_KIND)
    .fetch_all(&mut *db)
    .await
    .map_err(error)?;
    Ok((r, episode, keepers))
}

async fn load(db: &mut SqliteConnection, id: i64, root: &Path) -> Result<Pair, String> {
    let (r, episode, mut keepers) = shortlist(db, id, root).await?;
    let source = Path::new(&r.source);
    if keepers.len() != 1 {
        return Err(
            "Expected one independent, held NZBGet rejection of the same episode and size".into(),
        );
    }
    let k = keepers.remove(0);
    if k.reserved {
        return Err("Another cleanup has reserved the rejected NZBGet copy".into());
    }
    let keep = Rejection::parse(&k.operation_key, &k.detail)?;
    if keep.recovered_from.is_some()
        || keep.source_identity == r.identity
        || keep.series_id != r.series_id
        || keep.provider_id != r.provider_id
        || keep.episodes != [episode]
        || keep.grab_id == id
        || keep.download_client_id == r.client_id
    {
        return Err("The rejected downloads do not establish two independent owners".into());
    }
    duplicates::owner(db, k.rejection_id, &keep).await?;
    check_episode_number(&keep)?;
    let (digest, installed) = fingerprints(db, &r, &k, &keep).await?;
    let keeper = Path::new(&keep.source_root).join(&keep.relative_path);
    for (path, identity) in [(source, &r.identity), (&keeper, &keep.source_identity)] {
        let valid: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM media_probe_cache p, json_each(p.probe_json,'$.streams') v
             WHERE p.path=? AND p.identity=? AND p.size=? AND v.type='object'
               AND v.value->>'$.codec_type'='video' AND json_type(v.value,'$.height')='integer'
               AND v.value->>'$.height'>0)",
        )
        .bind(path.to_str())
        .bind(identity)
        .bind(r.size)
        .fetch_one(&mut *db)
        .await
        .map_err(error)?;
        if !valid {
            return Err(
                "Both original download files need current matching video inspections".into(),
            );
        }
    }
    let torrent = r.candidate(root);
    let plan = Plan {
        grab_id: id,
        grabbed_at: r.grabbed_at,
        series_id: r.series_id,
        provider_id: r.provider_id,
        release: r.release,
        episode,
        source: r.source.into(),
        source_identity: r.identity,
        keeper,
        keeper_identity: keep.source_identity.clone(),
        keeper_grab: keep.grab_id,
        evidence: json!({
            "hash":r.hash,"client_id":r.client_id,"retirement_id":r.retirement_id,
            "blocked_at":r.blocked_at,"retired_at":r.retired_at,"failure_id":r.failure_id,
            "retirement_sha256":hex::encode(Sha256::digest(r.snapshot.as_bytes())),
            "rejection_id":k.rejection_id,"rejection_key":k.operation_key,
            "keeper_client":keep.download_client_id,"keeper_sha256":digest,
            "replacement_fingerprint":installed
        }),
    };
    Ok(Pair {
        plan,
        rejection: keep,
        torrent,
    })
}

async fn unchanged(db: &mut SqliteConnection, plan: &Plan) -> Result<Pair, String> {
    let root = plan
        .source
        .parent()
        .ok_or("Missing torrent source directory")?;
    let pair = load(db, plan.grab_id, root).await?;
    if pair.plan != *plan {
        return Err("The retirement or rejected download receipt changed during comparison".into());
    }
    Ok(pair)
}

async fn standalone(path: &Path) -> Result<(), String> {
    let root = path.parent().ok_or("Missing torrent source directory")?;
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or("Unusable torrent file name")?
        .to_lowercase();
    let mut entries = tokio::fs::read_dir(root).await.map_err(|e| e.to_string())?;
    while let Some(entry) = entries.next_entry().await.map_err(|e| e.to_string())? {
        if entry.path() == path {
            continue;
        }
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| "Unreadable torrent directory entry")?;
        if name
            .to_lowercase()
            .strip_prefix(&stem)
            .is_some_and(|s| s.is_empty() || s.starts_with(['.', '-', ' ']))
        {
            return Err("A companion or another copy shares the retired torrent's filename".into());
        }
    }
    Ok(())
}

pub(super) async fn inspect(
    state: &AppState,
    id: i64,
    root: &Path,
    completed: &Path,
) -> Result<Plan, String> {
    let pair = load(&mut *state.db.acquire().await.map_err(error)?, id, root).await?;
    let keep = &pair.rejection;
    let route = download_clients::get_by_id(&state.db, keep.download_client_id)
        .await
        .map_err(error)?
        .ok_or("NZBGet client unavailable")?;
    download_root(keep, Some(completed), &route.download_path)?;
    let cfg = config::get_config(&state.db)
        .await
        .map_err(error)?
        .ok_or("Settings unavailable")?;
    exact_folder(keep, &cfg, completed).await?;
    standalone(&pair.plan.source).await?;
    for candidate in [&pair.torrent, &keep.source_owner()] {
        retained_source_guard::verify_source_title(&state.db, candidate, true).await?;
        let file = Path::new(&candidate.source);
        if tokio::fs::canonicalize(file).await.ok().as_deref() != Some(file) {
            return Err("A rejected source is missing or aliased".into());
        }
        let info = media_info::inspect_cached_source(&state.db, file, &[], 1).await?;
        if info.identity.cache_key() != candidate.source_identity {
            return Err("The original inspected download changed".into());
        }
    }
    Ok(pair.plan)
}

pub(super) async fn confirm(db: &mut SqliteConnection, plan: &Plan) -> Result<(), String> {
    unchanged(db, plan).await?;
    standalone(&plan.source).await
}

pub(super) async fn native(state: &AppState, plan: &Plan) -> Result<(), String> {
    let pair = unchanged(&mut *state.db.acquire().await.map_err(error)?, plan).await?;
    let keep = &pair.rejection;
    let completed = Path::new(&keep.source_root)
        .parent()
        .ok_or("Missing NZBGet directory")?;
    let cfg = config::get_config(&state.db)
        .await
        .map_err(error)?
        .ok_or("Settings unavailable")?;
    exact_folder(keep, &cfg, completed).await?;
    // Require one successful owned NZBGet history item, no competing job
    // using that video, and an independent exclusion for the retired file.
    retained_source_guard::native(state, &keep.source_owner()).await?;
    exclude_retired(state, &pair.torrent).await
}

async fn exclude_retired(state: &AppState, torrent: &Candidate) -> Result<(), String> {
    let rows = download_clients::list_all(&state.db).await.map_err(error)?;
    let pool = state.download_clients.read().await.clone();
    tokio::time::timeout(Duration::from_secs(15), async {
        for row in rows {
            let client = pool
                .clients
                .get(&row.id)
                .filter(|c| row.enabled && c.sonarr_impl_name().eq_ignore_ascii_case(&row.kind))
                .ok_or("Cannot confirm all configured native clients")?;
            if row.kind == "qbittorrent" {
                client
                    .check_retired_torrent(&torrent.source, &row.download_path, &torrent.hash)
                    .await?;
            } else {
                client
                    .check_retained_source(&torrent.source, &row.download_path, None)
                    .await?;
            }
        }
        Ok(())
    })
    .await
    .map_err(|_| "Timed out checking the retired torrent inventory")?
}
