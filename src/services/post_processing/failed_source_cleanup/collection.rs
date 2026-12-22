//! Background discovery is separate from retirement. Only the original
//! failed-source worker can act, after its normal native and media checks.
mod legacy;
#[cfg(any(target_os = "linux", test))]
mod mounts;
mod walk;
pub(super) use legacy::revalidate;
#[cfg(target_os = "linux")]
pub(super) use walk::mount;
pub(super) use walk::{check_location, validate};

use super::super::historical;
use crate::{models::config, services::paths};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Report {
    pub checked: String,
    pub scanned: u64,
    pub unmatched: u64,
    pub unmatched_bytes: u64,
    pub skipped: u64,
    pub queued: u64,
    pub held: Vec<Hold>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Hold {
    pub grab: i64,
    #[serde(skip)]
    pub title: String,
    pub bytes: u64,
    pub reason: String,
}

impl Report {
    pub fn groups(&self) -> std::collections::BTreeMap<&str, Vec<&Hold>> {
        let mut groups = std::collections::BTreeMap::new();
        for row in &self.held {
            groups
                .entry(row.reason.as_str())
                .or_insert_with(Vec::new)
                .push(row);
        }
        groups
    }
}

fn roots() -> Option<Vec<PathBuf>> {
    // Additional roots are inventory only. Never infer a deletion scope
    // from a client's default path, which other apps may share.
    let mut list = vec![PathBuf::from(paths::env_nonblank(
        "RYOKAN_FAILED_NZBGET_ROOT",
    )?)];
    if let Some(extra) = paths::env_nonblank("RYOKAN_GC_REPORT_ROOTS") {
        list.extend(std::env::split_paths(&extra));
    }
    Some(list)
}

fn error(e: impl std::fmt::Display) -> String {
    e.to_string()
}

pub(super) async fn scan(
    db: &SqlitePool,
    roots: Vec<PathBuf>,
    enqueue: bool,
) -> Result<Report, String> {
    let cfg = config::get_config(db)
        .await
        .map_err(error)?
        .ok_or("Missing settings")?;
    if enqueue && !cfg.post_processing_enabled {
        return Err("Post-processing disabled".into());
    }
    let root = roots.first().ok_or("Missing cleanup root")?.clone();
    let folders = tokio::task::spawn_blocking(move || {
        walk::inventory(roots, cfg.media_root, cfg.recycle_bin_path)
    })
    .await
    .map_err(error)??;
    let mut owners: HashMap<PathBuf, usize> = HashMap::new();
    let mut conn = db.acquire().await.map_err(error)?;
    let paths: Vec<String> = sqlx::query_scalar(
        "SELECT client_content_path FROM grabbed_torrents
        WHERE client_content_path LIKE '/%' UNION ALL SELECT content_path FROM removed_release_downloads
        WHERE content_path LIKE '/%'",
    ).fetch_all(&mut *conn).await.map_err(error)?;
    for path in paths {
        *owners.entry(path.into()).or_default() += 1;
    }
    // A visible failed job can also be outside the one supported recovery
    // path (e.g. torrent, disabled client, or no requirements rejection).
    let remaining: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id,client_content_path FROM grabbed_torrents
         WHERE state='failed' AND client_content_path LIKE '/%' ORDER BY id",
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(error)?;
    let attempts = legacy::attempts(&mut conn, None).await.map_err(error)?;
    // Prefilter all replacement candidates in one read. Admission still
    // repeats the exact ownership checks under the write lock.
    let eligible = legacy::eligible(&mut conn).await.map_err(error)?;
    drop(conn);
    let mut report = Report {
        checked: Utc::now().format("%b %-d, %H:%M UTC").to_string(),
        ..Default::default()
    };
    for (path, folder) in &folders {
        report.scanned += folder.videos;
        report.skipped += folder.skipped;
        if !owners.contains_key(path) {
            report.unmatched += folder.videos;
            report.unmatched_bytes += folder.bytes;
        }
    }
    let mut classified = std::collections::HashSet::new();
    for a in attempts {
        let path = Path::new(&a.root);
        if path.parent() != Some(root.as_path()) {
            continue;
        }
        classified.insert(a.id);
        if a.has_receipt {
            continue;
        }
        let Some(folder) = folders.get(path) else {
            continue;
        };
        if folder.videos == 0 && folder.skipped == 0 {
            continue;
        }
        let reason = if a.prior_receipt {
            "Prior receipt conflicts with this attempt"
        } else if owners.get(path) != Some(&1) {
            "Multiple jobs refer to the same folder"
        } else if let Some((name, identity)) = folder.single() {
            let mut conn = db.acquire().await.map_err(error)?;
            let evidence = legacy::evidence(&mut conn, &a, name, identity)
                .await
                .map_err(error)?;
            drop(conn);
            if let legacy::Evidence::Held(reason) = evidence {
                reason
            } else if !eligible.contains(&a.id) {
                "No eligible replacement receipt"
            } else if !enqueue {
                "Needs live ownership and replacement checks"
            } else if report.queued >= 16 {
                "Waiting for the next collection pass"
            } else if legacy::enqueue(db, &a, name, identity)
                .await
                .map_err(error)?
            {
                report.queued += 1;
                continue;
            } else {
                "No unique replacement receipt or another operation owns this download"
            }
        } else {
            super::sidecar::OTHER
        };
        report.held.push(Hold {
            grab: a.id,
            title: a.title,
            bytes: folder.bytes,
            reason: reason.into(),
        });
    }
    for (grab, path) in remaining {
        if !classified.contains(&grab)
            && let Some(folder) = folders.get(Path::new(&path))
            && (folder.videos != 0 || folder.skipped != 0)
        {
            report.held.push(Hold {
                grab,
                bytes: folder.bytes,
                title: String::new(),
                reason: "Outside automatic NZBGet rejection recovery".into(),
            });
        }
    }
    Ok(report)
}

pub async fn collect(db: &SqlitePool) -> Result<(), String> {
    let Some(roots) = roots().filter(|_| super::enabled()) else {
        return Ok(());
    };
    let report = scan(db, roots, true).await?;
    let body = serde_json::to_string(&report).map_err(error)?;
    sqlx::query(
        "INSERT INTO download_collection(id,report) VALUES(1,?)
        ON CONFLICT(id) DO UPDATE SET report=excluded.report",
    )
    .bind(body)
    .execute(db)
    .await
    .map_err(error)?;
    tracing::info!(
        videos = report.scanned,
        unmatched = report.unmatched,
        queued = report.queued,
        held = report.held.len(),
        "Download inventory reconciled"
    );
    Ok(())
}

pub(crate) async fn latest(db: &SqlitePool) -> Option<Report> {
    if !super::enabled() || roots().is_none() {
        return None;
    }
    let body: String = sqlx::query_scalar("SELECT report FROM download_collection WHERE id=1")
        .fetch_optional(db)
        .await
        .ok()??;
    let mut report: Report = serde_json::from_str(&body).ok()?;
    // Resolve display labels only in the authenticated view. Keep the
    // audit JSON free of media titles and paths.
    let jobs: Vec<(i64, String)> = sqlx::query_as(
        "SELECT g.id, s.title FROM grabbed_torrents g JOIN series s ON s.id=g.series_id WHERE g.state='failed'",
    ).fetch_all(db).await.ok()?;
    let titles: HashMap<_, _> = jobs.into_iter().collect();
    for row in &mut report.held {
        row.title = titles.get(&row.grab).cloned().unwrap_or_default();
    }
    Some(report)
}

/// Private rehearsal. No migration, probes, client actions, or DB writes.
pub async fn audit() -> Result<(), String> {
    let roots = roots().ok_or("Set RYOKAN_FAILED_NZBGET_ROOT to a dedicated category directory")?;
    let db = historical::open(&paths::live_db_path()).await?;
    let report = scan(&db, roots, false).await?;
    println!("{}", serde_json::to_string(&report).map_err(error)?);
    Ok(())
}
