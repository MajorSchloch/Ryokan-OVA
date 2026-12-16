//! Historical diagnostics only. Equal snapshots cannot rule out a client
//! being changed and changed back between saves.
use super::{Path, PathBuf, SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
use crate::services::source_ffprobe::FileIdentity;

pub(super) struct Snapshots {
    before: Snapshot,
    after: Snapshot,
}

struct Snapshot {
    path: PathBuf,
    stamp: FileIdentity,
    pool: SqlitePool,
}

const INVALID: &str = "Need stable, standalone Ryokan backups in before.sqlite and after.sqlite";

fn identity(path: &Path) -> Result<FileIdentity, String> {
    let meta = path
        .symlink_metadata()
        .map_err(|_| "Cannot read Ryokan backup metadata")?;
    if !path.is_absolute()
        || !meta.is_file()
        || path.canonicalize().ok().as_deref() != Some(path)
        || ["sqlite-wal", "sqlite-journal"].iter().any(|suffix| {
            match path.with_extension(suffix).symlink_metadata() {
                Ok(m) => !m.is_file() || m.len() != 0,
                Err(e) => e.kind() != std::io::ErrorKind::NotFound,
            }
        })
    {
        return Err("Backup path is redirected, missing or has a pending journal".into());
    }
    FileIdentity::from_metadata(&meta).map_err(|_| INVALID.into())
}

impl Snapshot {
    async fn open(path: PathBuf) -> Result<Self, String> {
        let stamp = identity(&path)?;
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&path)
                    .create_if_missing(false)
                    .read_only(true)
                    .immutable(true)
                    .pragma("trusted_schema", "OFF")
                    .pragma("query_only", "ON"),
            )
            .await
            .map_err(|_| "Cannot open standalone Ryokan backup")?;
        Ok(Self { path, stamp, pool })
    }

    fn recheck(&self) -> Result<(), String> {
        if identity(&self.path)? != self.stamp {
            return Err(INVALID.into());
        }
        Ok(())
    }
}

// Includes sensitive fields. Never serialize or log the rows.
#[derive(sqlx::FromRow, PartialEq)]
struct Evidence {
    saved: i64,
    grabbed: i64,
    imported: i64,
    route: String,
    grab: String,
    activity: String,
}

async fn evidence<'a>(
    db: impl sqlx::Executor<'a, Database = sqlx::Sqlite>,
    id: i64,
) -> Result<Option<Evidence>, String> {
    let mut rows: Vec<Evidence> = sqlx::query_as(
        "SELECT d.updated_at AS saved, unixepoch(g.grabbed_at) AS grabbed,
            unixepoch(g.imported_at) AS imported,
            json_array(d.id,d.created_at,d.name,d.kind,d.url,d.username,d.password,d.label,
              d.download_path,d.enabled,d.is_default,d.remove_completed,d.remove_failed) AS route,
            json_array(g.id,g.hash,g.torrent_name,g.series_id,g.episode_numbers,g.state,g.grabbed_at,
              g.imported_at,g.is_batch,g.client_type,g.replaced_by_grab_id,g.client_content_path,
              g.indexer_id,g.download_client_id,g.imported_source_paths,g.verification,
              g.failure_reason,g.misgrab_action,g.client_removed_at,g.import_mode,g.release_mapping,
              g.imported_episode_coverage,g.source_identity,g.library_migration_bridge,g.nzbget_cleanup_receipt) AS grab,
            json_array(a.id,a.operation_key,a.occurred_at,a.action,a.series_id,a.provider_id,
              a.franchise_id,a.title,a.reason,a.detail,a.note,a.grab_id,a.recycle_entry_id) AS activity
         FROM grabbed_torrents g
         JOIN download_clients d ON d.id=g.download_client_id AND d.enabled=1 AND d.kind='nzbget'
         JOIN library_activity a ON a.grab_id=g.id AND a.action IN ('Imported','Upgraded')
         WHERE g.id=? AND g.state='imported' LIMIT 2"
    ).bind(id).fetch_all(db).await.map_err(|_| "Cannot compare archived import evidence")?;
    Ok(if rows.len() == 1 { rows.pop() } else { None })
}

impl Snapshots {
    pub(super) async fn load(dir: Option<PathBuf>) -> Result<Option<Self>, String> {
        let Some(dir) = dir else { return Ok(None) };
        let before = Snapshot::open(dir.join("before.sqlite")).await?;
        let after = Snapshot::open(dir.join("after.sqlite")).await?;
        Ok(Some(Self { before, after }))
    }

    pub(super) async fn correlates<'a>(
        &self,
        db: impl sqlx::Executor<'a, Database = sqlx::Sqlite>,
        id: i64,
    ) -> Result<bool, String> {
        self.before.recheck()?;
        self.after.recheck()?;
        let before = evidence(&self.before.pool, id).await?;
        let after = evidence(&self.after.pool, id).await?;
        let live = evidence(db, id).await?;
        self.before.recheck()?;
        self.after.recheck()?;
        let (Some(b), Some(a), Some(live)) = (before, after, live) else {
            return Ok(false);
        };
        // A save in the same second as a grab/import is ambiguous.
        Ok(0 < b.saved
            && b.saved < b.grabbed
            && b.grabbed <= b.imported
            && b.imported < a.saved
            && a == live
            && b.route == a.route
            && b.grab == a.grab
            && b.activity == a.activity)
    }
}
