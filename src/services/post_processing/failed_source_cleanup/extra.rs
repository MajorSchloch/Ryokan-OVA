//! Separate, explicitly opted-in download roots. An inventory entry is only
//! a lead. Never use a preview, filename or client job ID as a deletion grant.
mod files;
#[cfg(all(test, unix))]
mod tests;

use super::{Mode, collection, cross_client, intermediate};
use crate::{
    AppState,
    models::{config, library_activity},
    services::{paths, shutdown},
};
use serde::{Deserialize, Serialize};
use sqlx::{SqliteConnection, SqlitePool};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Plan {
    pub grab_id: i64,
    pub grabbed_at: String,
    pub series_id: i64,
    pub provider_id: i64,
    pub release: String,
    pub episode: i32,
    pub source: PathBuf,
    pub source_identity: String,
    pub keeper: PathBuf,
    pub keeper_identity: String,
    pub keeper_grab: i64,
    pub evidence: serde_json::Value,
}

pub(super) const DUPLICATE_KIND: &str = "Retired torrent duplicate";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Duplicate,
    Intermediate,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Duplicate => DUPLICATE_KIND,
            Self::Intermediate => "NZBGet intermediate files",
        }
    }

    fn settings(self) -> Option<Scope> {
        let (switch, path) = match self {
            Self::Duplicate => ("RYOKAN_CROSS_CLIENT_CLEANUP", "RYOKAN_RETIRED_QBIT_ROOT"),
            Self::Intermediate => (
                "RYOKAN_FAILED_NZBGET_INTERMEDIATE_CLEANUP",
                "RYOKAN_FAILED_NZBGET_INTERMEDIATE_ROOT",
            ),
        };
        let mode = Mode::from_setting(switch);
        let master = Mode::current();
        if master == Mode::Off || mode == Mode::Off {
            return None;
        }
        Some(Scope {
            kind: self,
            root: paths::env_nonblank(path)?.into(),
            completed: paths::env_nonblank("RYOKAN_FAILED_NZBGET_ROOT")?.into(),
            apply: master == Mode::Apply && mode == Mode::Apply,
            cut: Mode::from_setting("RYOKAN_RETIRED_QBIT_CUT_CLEANUP"),
        })
    }

    async fn native(self, state: &AppState, plan: &Plan) -> Result<(), String> {
        match self {
            Self::Duplicate if plan.evidence.get("installed").is_some() => {
                cross_client::installed::native(state, plan).await
            }
            Self::Duplicate => cross_client::native(state, plan).await,
            Self::Intermediate => intermediate::native(state, plan).await,
        }
    }
}

struct Scope {
    kind: Kind,
    root: PathBuf,
    completed: PathBuf,
    apply: bool,
    cut: Mode,
}

fn error(e: impl std::fmt::Display) -> String {
    e.to_string()
}

pub(super) async fn migrate(db: &SqlitePool) -> Result<(), sqlx::Error> {
    // No cascading foreign keys. A staging receipt must survive even if the
    // series or grab later disappears. A new attempt cannot inherit a claim.
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS download_residue (
          kind TEXT NOT NULL, grab INTEGER NOT NULL, attempt TEXT NOT NULL,
          status TEXT NOT NULL DEFAULT 'pending', reason TEXT NOT NULL DEFAULT '',
          due INTEGER NOT NULL DEFAULT 0, checked INTEGER NOT NULL DEFAULT 0,
          keeper INTEGER, bytes INTEGER NOT NULL DEFAULT 0,
          stage TEXT NOT NULL DEFAULT '', receipt TEXT NOT NULL DEFAULT '',
          PRIMARY KEY(kind,grab,attempt));
         CREATE INDEX IF NOT EXISTS download_residue_due ON download_residue(kind,status,due);
         CREATE INDEX IF NOT EXISTS download_residue_protected ON download_residue(keeper)
            WHERE status='interrupted';",
    )
    .execute(db)
    .await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
pub(crate) struct Outcome {
    pub kind: String,
    pub grab: i64,
    pub title: String,
    pub stage: String,
    pub status: String,
    pub reason: String,
    pub bytes: i64,
}

impl Outcome {
    pub fn size(&self) -> u64 {
        self.bytes.try_into().unwrap_or_default()
    }
}

pub(crate) async fn report(db: &SqlitePool) -> Result<Vec<Outcome>, sqlx::Error> {
    sqlx::query_as(
        "SELECT CASE WHEN json_type(CASE WHEN json_valid(r.receipt) THEN r.receipt END,'$.plan.evidence.installed') IS NOT NULL
                    THEN 'Retired torrent with verified library replacement' ELSE r.kind END kind,
                r.grab,r.status,r.reason,r.bytes,coalesce(s.title,'') title,
                CASE WHEN r.status='interrupted' THEN r.stage ELSE '' END stage
         FROM download_residue r LEFT JOIN grabbed_torrents g ON g.id=r.grab AND g.grabbed_at=r.attempt
         LEFT JOIN series s ON s.id=g.series_id
         WHERE r.status IN ('interrupted','held','preview','observing')
            OR (r.status='removed' AND r.checked>=unixepoch()-604800)
         ORDER BY r.status='interrupted' DESC,r.status='removed',r.checked DESC,r.grab",
    )
    .fetch_all(db)
    .await
}

pub async fn tick(state: &AppState, refresh: bool) {
    for kind in [Kind::Duplicate, Kind::Intermediate] {
        let Some(scope) = kind.settings() else {
            continue;
        };
        if shutdown::stopping() {
            break;
        }
        if let Err(error) = scope.run(state, refresh).await {
            tracing::warn!(%error, scope=kind.name(), "Download cleanup unavailable");
        }
    }
}

// Only a directly attested post-import transcode at this same library
// path can explain a changed installed identity. Never modify the torrent.
pub(super) async fn tdarr(
    imported_time: i64,
    library: &Path,
    original: &str,
    current: &str,
) -> Result<(), String> {
    let db = paths::env_nonblank("RYOKAN_TDARR_DB")
        .ok_or("Replacement changed and no Tdarr history is configured")?;
    use super::super::{retained_cleanup, tdarr_attestation};
    let identity = retained_cleanup::identity(library)
        .await
        .filter(|v| v.cache_key() == current)
        .ok_or("The inspected Tdarr output changed")?;
    tdarr_attestation::verify_intermediate(
        Path::new(&db),
        library,
        original,
        &identity,
        imported_time
            .checked_mul(1000)
            .ok_or("Invalid import time")?,
    )
    .await
}

#[derive(sqlx::FromRow)]
struct Due {
    grab: i64,
    attempt: String,
    receipt: String,
    status: String,
    checked: i64,
}

impl Scope {
    async fn refresh(&self, state: &AppState) -> Result<(), String> {
        let ids = match self.kind {
            Kind::Duplicate => cross_client::candidates(&state.db).await?,
            Kind::Intermediate => intermediate::candidates(state, &self.root).await?,
        };
        let mut tx = state
            .db
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(error)?;
        // Expire only observations, never interrupted claims or completed receipts.
        let ids = serde_json::json!(ids).to_string();
        sqlx::query("DELETE FROM download_residue WHERE kind=? AND status NOT IN ('removed','interrupted')
                    AND NOT EXISTS(SELECT 1 FROM grabbed_torrents g JOIN json_each(?) j ON g.id=j.value
                        WHERE g.state='failed' AND g.id=download_residue.grab AND g.grabbed_at=download_residue.attempt)")
            .bind(self.kind.name()).bind(&ids).execute(&mut *tx).await.map_err(error)?;
        sqlx::query("INSERT OR IGNORE INTO download_residue(kind,grab,attempt)
                    SELECT ?,g.id,g.grabbed_at FROM json_each(?) j JOIN grabbed_torrents g ON g.id=j.value WHERE g.state='failed'")
            .bind(self.kind.name()).bind(ids).execute(&mut *tx).await.map_err(error)?;
        tx.commit().await.map_err(error)
    }

    async fn next(&self, db: &SqlitePool) -> Result<Option<Due>, String> {
        sqlx::query_as(
            "SELECT grab,attempt,status,receipt,checked FROM download_residue
            WHERE kind=? AND status NOT IN ('removed','interrupted')
             AND (due<=unixepoch() OR (? AND status='preview' AND
                  (? OR json_type(CASE WHEN json_valid(receipt) THEN receipt END,'$.plan.evidence.installed') IS NULL)))
            ORDER BY CASE WHEN status='preview' AND ? THEN checked ELSE due END,grab LIMIT 1",
        )
        .bind(self.kind.name())
        .bind(self.apply)
        .bind(self.cut == Mode::Apply)
        .bind(self.apply)
        .fetch_optional(db)
        .await
        .map_err(error)
    }

    async fn run(&self, state: &AppState, refresh: bool) -> Result<(), String> {
        let cfg = config::get_config(&state.db)
            .await
            .map_err(error)?
            .ok_or("Settings unavailable")?;
        if !cfg.post_processing_enabled {
            return Ok(());
        }
        collection::validate(
            &[self.root.clone(), self.completed.clone()],
            &cfg.media_root,
            &cfg.recycle_bin_path,
        )?;
        if refresh {
            self.refresh(state).await?;
        }
        let Some(job) = self.next(&state.db).await? else {
            return Ok(());
        };
        if let Err(reason) = self.check(state, &cfg, &job).await {
            if shutdown::stopping() {
                return Ok(());
            }
            // A durable claim always wins, even after an I/O or commit error.
            sqlx::query("UPDATE download_residue SET status='held',reason=?,checked=unixepoch(),due=unixepoch()+86400,bytes=0,receipt='',keeper=NULL
                    WHERE kind=? AND grab=? AND attempt=? AND status NOT IN ('interrupted','removed')")
                .bind(&reason).bind(self.kind.name()).bind(job.grab).bind(&job.attempt)
                .execute(&state.db).await.map_err(error)?;
            tracing::info!(grab=job.grab,scope=self.kind.name(),%reason,"Download cleanup held");
        }
        Ok(())
    }

    async fn check(&self, state: &AppState, cfg: &config::Config, job: &Due) -> Result<(), String> {
        let mut policy = None;
        let plan = match self.kind {
            Kind::Duplicate => {
                if self.cut != Mode::Off
                    && let Some((plan, current)) =
                        cross_client::installed::inspect(state, job.grab, &self.root).await?
                {
                    policy = Some(current);
                    plan
                } else {
                    cross_client::inspect(state, job.grab, &self.root, &self.completed).await?
                }
            }
            Kind::Intermediate => intermediate::inspect(state, job.grab, &self.root).await?,
        };
        if plan.grab_id != job.grab
            || plan.grabbed_at != job.attempt
            || plan.episode <= 0
            || plan.keeper_grab == plan.grab_id
            || plan.source.parent() != Some(&self.root)
            || plan
                .source
                .file_name()
                .is_none_or(|s| s.to_string_lossy().starts_with('.'))
            || plan.keeper_identity.is_empty()
            || plan.source.to_str().is_none()
        {
            return Err("The job, attempt or download location changed".into());
        }
        self.kind.native(state, &plan).await?;
        let apply = self.apply && (policy.is_none() || self.cut == Mode::Apply);
        let proof =
            files::Proof::prepare(self, &plan, Path::new(&cfg.media_root), policy.as_ref()).await?;
        let receipt =
            serde_json::json!({"version":1,"plan":plan,"files":proof.detail()}).to_string();
        let bytes = i64::try_from(proof.bytes()).map_err(error)?;
        if shutdown::stopping() {
            return Ok(());
        }
        // Do the slow second client inventory before reserving either job.
        // A temporary network error remains retryable with both files in place.
        let _guards = if apply {
            Some(tokio::select! {
                _=shutdown::requested()=>return Ok(()),
                result=async {
                    let importers=super::super::lock_importers().await;
                    let settings=crate::handlers::settings::CONFIG_WRITE_LOCK.lock().await;
                    let sources=crate::services::download_client::source_guard::SOURCE_ACTION_LOCK.write().await;
                    self.kind.native(state,&plan).await?;
                    Ok::<_,String>((importers,settings,sources))
                }=>result?,
            })
        } else {
            None
        };
        let mut tx = state
            .db
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(error)?;
        self.confirm(state, &mut tx, cfg, &plan).await?;
        proof.recheck(&plan)?;
        let ready = apply
            && (self.kind == Kind::Duplicate
                || (matches!(job.status.as_str(), "observing" | "preview")
                    && job.receipt == receipt
                    && chrono::Utc::now().timestamp().saturating_sub(job.checked) >= 300));
        let stage = self
            .root
            .join(format!(".ryokan-review-{:032x}", rand::random::<u128>()))
            .join("original");
        let (status, reason, delay) = if ready {
            (
                "interrupted",
                "Cleanup started. Check the original and the private staging path before taking further action.",
                0,
            )
        } else if apply {
            (
                "observing",
                "Waiting for a second unchanged inspection of the failed job.",
                300,
            )
        } else if policy.is_some() {
            (
                "preview",
                "Verified the library episode, cut and required tracks. Only the retired download would be removed.",
                86400,
            )
        } else {
            (
                "preview",
                "Passed cleanup preview. Ryokan will repeat the checks before removal.",
                86400,
            )
        };
        let claim=sqlx::query("UPDATE download_residue SET status=?,reason=?,due=unixepoch()+?,checked=unixepoch(),keeper=?,bytes=?,stage=?,receipt=?
                    WHERE kind=? AND grab=? AND attempt=? AND status=? AND checked=? AND receipt=?")
            .bind(status).bind(reason).bind(delay).bind(plan.keeper_grab).bind(bytes)
            .bind(if ready {stage.to_str().ok_or("Invalid staging path")?}else{""}).bind(&receipt)
            .bind(self.kind.name()).bind(job.grab).bind(&job.attempt).bind(&job.status).bind(job.checked).bind(&job.receipt)
            .execute(&mut *tx).await.map_err(error)?;
        if claim.rows_affected() != 1 {
            return Err("Cleanup reservation changed".into());
        }
        tx.commit().await.map_err(error)?;
        if !ready {
            return Ok(());
        }
        // Never wait on a download client while holding SQLite's write lock.
        let mut tx = state
            .db
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(error)?;
        self.confirm(state, &mut tx, cfg, &plan).await?;
        let reason = match self.kind {
            Kind::Duplicate if policy.is_some() => format!(
                "Removed a retired torrent file after verifying the same episode and cut in library import #{}.",
                plan.keeper_grab
            ),
            Kind::Duplicate => format!(
                "Removed a byte-identical retired torrent file. Kept download #{} for review.",
                plan.keeper_grab
            ),
            Kind::Intermediate => format!(
                "Removed failed NZBGet work files after verifying replacement #{}. Kept the client history.",
                plan.keeper_grab
            ),
        };
        let changed=sqlx::query("UPDATE download_residue SET status='removed',reason=?,checked=unixepoch()
              WHERE kind=? AND grab=? AND attempt=? AND stage=? AND receipt=? AND status='interrupted'")
            .bind(&reason).bind(self.kind.name()).bind(job.grab).bind(&job.attempt)
            .bind(stage.to_str()).bind(&receipt).execute(&mut *tx).await.map_err(error)?;
        if changed.rows_affected() != 1 {
            return Err("Cleanup no longer owns this download".into());
        }
        let mut event = library_activity::Event::new(
            format!(
                "download_residue:{}:{}:{}",
                self.kind.name(),
                job.grab,
                job.attempt
            ),
            "Failed download source cleaned",
            Some(plan.series_id),
            &plan.release,
            &reason,
        );
        event.grab_id = Some(job.grab);
        event.provider_id = Some(plan.provider_id);
        event.detail = receipt;
        if !library_activity::insert_event(&mut *tx, event)
            .await
            .map_err(error)?
        {
            return Err("Cleanup already recorded".into());
        }
        // The committed claim is never replayed if staging or journaling fails.
        proof.recheck(&plan)?;
        proof.retire(&plan, &stage)?;
        tx.commit().await.map_err(error)
    }

    async fn confirm(
        &self,
        state: &AppState,
        db: &mut SqliteConnection,
        cfg: &config::Config,
        plan: &Plan,
    ) -> Result<(), String> {
        let enabled:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM config WHERE id=1 AND post_processing_enabled=1 AND media_root=? AND recycle_bin_path=?)")
            .bind(&cfg.media_root).bind(&cfg.recycle_bin_path).fetch_one(&mut *db).await.map_err(error)?;
        if !enabled {
            return Err("Download or library settings changed".into());
        }
        collection::validate(
            &[self.root.clone(), self.completed.clone()],
            &cfg.media_root,
            &cfg.recycle_bin_path,
        )?;
        match self.kind {
            Kind::Duplicate if plan.evidence.get("installed").is_some() => {
                cross_client::installed::confirm(state, db, plan).await
            }
            Kind::Duplicate => cross_client::confirm(db, plan).await,
            Kind::Intermediate => intermediate::confirm(state, db, plan).await,
        }
    }
}

#[cfg(all(test, unix))]
pub(super) async fn exercise(
    state: &AppState,
    id: i64,
    root: &Path,
    completed: &Path,
    apply: bool,
    intermediate: bool,
) -> Result<String, String> {
    exercise_mode(state, id, root, completed, apply, intermediate, Mode::Off).await
}

#[cfg(all(test, unix))]
pub(super) async fn exercise_mode(
    state: &AppState,
    id: i64,
    root: &Path,
    completed: &Path,
    apply: bool,
    intermediate: bool,
    cut: Mode,
) -> Result<String, String> {
    let kind = if intermediate {
        Kind::Intermediate
    } else {
        Kind::Duplicate
    };
    let scope = Scope {
        kind,
        root: root.into(),
        completed: completed.into(),
        apply,
        cut,
    };
    scope.run(state, true).await?;
    let (status, reason): (String, String) =
        sqlx::query_as("SELECT status,reason FROM download_residue WHERE grab=? AND kind=?")
            .bind(id)
            .bind(kind.name())
            .fetch_one(&state.db)
            .await
            .map_err(error)?;
    if status == "held" {
        return Err(reason);
    }
    Ok(status)
}
