use super::{FailedIntermediate, Library, SqliteConnection, download_clients, error};
use crate::{models::removal_sources, services::download_client::nzbget};
use std::path::Path;

#[derive(sqlx::FromRow, serde::Serialize)]
pub(in super::super) struct Receipt {
    pub grab_id: i64,
    pub series_id: i64,
    pub provider_id: i64,
    pub release: String,
    pub grabbed_at: String,
    grabbed_time: i64,
    failed_at: i64,
    failure_event: i64,
    pub episode: i32,
    pub job_key: String,
    category: String,
    pub client_id: i64,
    recorded_path: Option<String>,
    pub keeper_grab: i64,
    pub keeper_release: String,
    keeper_attempt: String,
    keeper_key: String,
    pub imported_time: i64,
    import_event: i64,
    pub file: String,
    pub installed_path: String,
    pub installed_identity: String,
}

impl Receipt {
    pub(super) async fn read(db: &mut SqliteConnection, id: i64) -> Result<Self, String> {
        Self::lookup(db, id, None).await
    }

    pub(in super::super) async fn lookup(
        db: &mut SqliteConnection,
        id: i64,
        retired_failure: Option<i64>,
    ) -> Result<Self, String> {
        let sql = format!(
            include_str!("ownership.sql"),
            since = download_clients::CLEANUP_ROUTE_SINCE
        );
        let mut rows = sqlx::query_as::<_, Self>(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .bind(retired_failure)
            .fetch_all(db)
            .await
            .map_err(error)?;
        if rows.len() != 1 {
            return Err(
                "No unique later import of this episode, or another operation owns the download"
                    .into(),
            );
        }
        let receipt = rows.remove(0);
        if (retired_failure.is_none() && !nzbget::owns_job_key(&receipt.job_key, receipt.client_id))
            || receipt.installed_identity.is_empty()
            || receipt.file.is_empty()
        {
            return Err("Incomplete transfer or replacement evidence".into());
        }
        Ok(receipt)
    }

    pub(super) async fn guard(
        &self,
        db: &mut SqliteConnection,
        job: &FailedIntermediate,
        library: &Library,
    ) -> Result<(), String> {
        // NZBGet can sanitize punctuation when constructing the directory.
        // This is an additional check only: never select an owner by name.
        let compact = |name: &str| {
            name.chars()
                .filter(|c| c.is_alphanumeric())
                .collect::<String>()
                .to_lowercase()
        };
        let name = compact(&job.name);
        let path = Path::new(&job.dest_dir);
        if job.job_key != self.job_key
            || job.category != self.category.trim()
            || !(self.grabbed_time..=self.failed_at).contains(&job.history_time)
            || name.is_empty()
            || name != compact(&self.release)
            || self
                .recorded_path
                .as_deref()
                .is_some_and(|p| !p.is_empty() && p != job.dest_dir)
            || path.starts_with(&library.keeper)
            || library.keeper.starts_with(path)
        {
            return Err("The native failure does not match the recorded transfer attempt".into());
        }
        removal_sources::guard_source(db, &self.job_key, path, path, "", None).await?;
        let conflict:bool = sqlx::query_scalar(
            "WITH paths(p) AS (
                SELECT client_content_path FROM grabbed_torrents WHERE id!=?1
                UNION ALL SELECT j.value FROM grabbed_torrents g, json_each(g.imported_source_paths) j
                UNION ALL SELECT source_root FROM retained_download_files
                UNION ALL SELECT source FROM retained_download_files
                UNION ALL SELECT library FROM retained_download_files
                UNION ALL SELECT source_root FROM episode_edition_reviews WHERE decision IS NULL
                UNION ALL SELECT source_path FROM episode_edition_reviews WHERE decision IS NULL
                UNION ALL SELECT current_path FROM episode_edition_reviews WHERE decision IS NULL
             ) SELECT EXISTS(SELECT 1 FROM paths WHERE coalesce(p,'')!='' AND
                 (rtrim(p,'/')=?2 OR instr(?2,rtrim(p,'/')||'/')=1 OR instr(p,?2||'/')=1))
                OR EXISTS(SELECT 1 FROM episode_edition_reviews WHERE decision IS NULL AND
                  (source_path=?3 OR current_path=?3 OR source_identity=?4 OR current_identity=?4))"
        ).bind(self.grab_id).bind(&job.dest_dir).bind(library.keeper.to_str()).bind(&library.identity)
         .fetch_one(db).await.map_err(error)?;
        if conflict {
            return Err("Another download or open review may use these files".into());
        }
        Ok(())
    }
}
