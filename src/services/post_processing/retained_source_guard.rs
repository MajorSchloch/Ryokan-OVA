//! Ownership checks for one retained original. A client-scoped queue cannot
//! exclude another application's jobs, so cleanup requires native inventories.

use std::{collections::BTreeMap, path::Path};

use crate::{
    AppState,
    models::{config::Config, download_clients, grabbed_torrents, series},
    services::{
        download_client::nzbget, language_preferences, media, media_info, media_requirements,
        misgrab, receive_only, receive_only_client,
    },
};

use super::retained_cleanup::Candidate;

fn episodes(candidate: &Candidate) -> Result<Vec<i32>, String> {
    let episodes: Vec<i32> = serde_json::from_str(&candidate.episodes_json)
        .map_err(|_| "The import episode receipt is unreadable")?;
    if episodes.is_empty() || episodes[0] <= 0 || !episodes.windows(2).all(|pair| pair[0] < pair[1])
    {
        return Err("The import episode receipt is incomplete".into());
    }
    Ok(episodes)
}

pub(super) async fn database(db: &mut sqlx::SqliteConnection, c: &Candidate) -> Result<(), String> {
    database_for_removal(db, c, None).await
}

pub(super) async fn database_for_removal(
    db: &mut sqlx::SqliteConnection,
    c: &Candidate,
    snapshot: Option<i64>,
) -> Result<(), String> {
    match check_import(db, c, snapshot).await? {
        Route::Unchanged => Ok(()),
        Route::Changed => Err("Download client settings changed since import".into()),
    }
}

// Read-only historical comparisons may still explain the media when the route
// changed. Every removal caller above must require an unchanged client.
#[derive(Debug, PartialEq, Eq)]
#[must_use]
pub(super) enum Route {
    Unchanged,
    Changed,
}

pub(super) async fn check_import(
    db: &mut sqlx::SqliteConnection,
    c: &Candidate,
    snapshot: Option<i64>,
) -> Result<Route, String> {
    crate::models::removal_sources::guard_source(
        db,
        &c.hash,
        Path::new(&c.source_root),
        Path::new(&c.source),
        &c.source_identity,
        snapshot,
    )
    .await?;
    let wanted = episodes(c)?;
    let sql = format!(
        "SELECT g.imported_episode_coverage, COALESCE({since} <= unixepoch(g.grabbed_at),0) FROM grabbed_torrents g
         JOIN download_clients d ON d.id=g.download_client_id
         WHERE g.id=?1 AND g.hash=?2 AND g.grabbed_at=?3 AND g.series_id=?4
           AND d.id=?5 AND d.enabled=1 AND g.state='imported' AND g.imported_at IS NOT NULL
           AND g.import_mode IN ('copy','hardlink') AND g.client_removed_at IS NULL
           AND g.library_migration_bridge IS NULL AND g.replaced_by_grab_id IS NULL
           AND coalesce(g.failure_reason,'')='' AND g.misgrab_action IS NULL
           AND coalesce(g.verification,'')!='misgrab'
           AND g.client_content_path=?6 AND g.imported_episode_coverage IS NOT NULL
           AND (SELECT count(*) FROM json_each(g.imported_source_paths) WHERE value=?7)=1
           AND NOT EXISTS (SELECT 1 FROM grabbed_torrents o WHERE o.id!=g.id
             AND (o.hash=g.hash COLLATE NOCASE
               OR EXISTS (SELECT 1 FROM json_each(o.imported_source_paths) WHERE value=?7)
               OR (coalesce(o.client_content_path,'')!='' AND
                 (o.client_content_path=?7 OR instr(?7,rtrim(o.client_content_path,'/')||'/')=1))))
           AND NOT EXISTS(SELECT 1 FROM pending_grabs WHERE info_hash=g.hash COLLATE NOCASE OR series_id=g.series_id)
           AND NOT EXISTS(SELECT 1 FROM reviewed_pack_plans WHERE grab_id=g.id)
           AND NOT EXISTS(SELECT 1 FROM grabbed_torrent_numbering WHERE grab_id=g.id)
           AND NOT EXISTS(SELECT 1 FROM series_metadata_mapping_holds WHERE series_id=g.series_id)
           AND NOT EXISTS(SELECT 1 FROM grabbed_torrent_series WHERE grab_id=g.id AND series_id!=g.series_id)
           AND NOT EXISTS(SELECT 1 FROM episode_edition_reviews WHERE decision IS NULL AND
                (grab_id=g.id OR source_path IN (?7,?8) OR current_path IN (?7,?8)
                 OR (series_id=?4 AND episode IN (SELECT value FROM json_each(?9)))))
           AND NOT EXISTS(SELECT 1 FROM json_each(?9) e WHERE NOT EXISTS(
                SELECT 1 FROM episode_quality_tags t WHERE t.series_id=?4 AND t.episode_number=e.value
                  AND t.state='completed' AND t.needs_review=0))
           AND NOT EXISTS(SELECT 1 FROM torrent_seed_reviews WHERE hash=g.hash COLLATE NOCASE
                           AND blocked_at IS NOT NULL AND unblocked_at IS NULL)",
        since = download_clients::CLEANUP_ROUTE_SINCE,
    );
    let receipt: Option<(String, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(c.grab_id)
        .bind(&c.hash)
        .bind(&c.grabbed_at)
        .bind(c.series_id)
        .bind(c.client_id)
        .bind(&c.source_root)
        .bind(&c.source)
        .bind(&c.library)
        .bind(&c.episodes_json)
        .fetch_optional(&mut *db)
        .await
        .map_err(|e| format!("Cannot verify cleanup ownership: {e}"))?;
    let (coverage, route) =
        receipt.ok_or("Import ownership, review status or episode tags changed")?;
    let coverage: BTreeMap<i64, Vec<i32>> = serde_json::from_str(&coverage)
        .map_err(|_| "The imported episode coverage is unreadable")?;
    if coverage.len() != 1
        || !coverage
            .get(&c.series_id)
            .is_some_and(|available| wanted.iter().all(|n| available.contains(n)))
    {
        return Err("The import receipt does not cover these episodes".into());
    }
    Ok(if route {
        Route::Unchanged
    } else {
        Route::Changed
    })
}

pub(super) async fn verify_title(db: &sqlx::SqlitePool, c: &Candidate) -> Result<(), String> {
    verify_source_title(db, c, false).await
}

pub(super) async fn verify_source_title(
    db: &sqlx::SqlitePool,
    c: &Candidate,
    require_filename: bool,
) -> Result<(), String> {
    if receive_only::job_id(&c.hash).is_none() {
        let grab = grabbed_torrents::get_by_id(db, c.grab_id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("The import owner was removed")?;
        if require_filename
            || !matches!(
                grab.verification.as_deref(),
                Some("verified" | "whitelisted")
            )
        {
            // Usenet can be labelled "unverifiable" before unpack, while its
            // article names are still the only available evidence. Check the
            // actual unpacked filename without changing the historical verdict.
            let name = Path::new(&c.source)
                .strip_prefix(&c.source_root)
                .ok()
                .and_then(Path::to_str)
                .ok_or("Invalid imported source location")?;
            let names = vec![name.to_owned()];
            let aliases = misgrab::aliases_for_grab(db, &grab, &names)
                .await
                .ok_or("Cannot verify source title")?;
            // The release matcher represents an unnumbered title as 0.
            // Treat it as S01 for strict filename checks only. The series-row
            // fallback also uses 0 when a later season is explicit in the
            // title but its provider details are absent. Keep that case held.
            let expected_season = if require_filename && aliases.expected_season == 0 {
                if aliases
                    .own
                    .iter()
                    .any(|title| crate::services::auto_search::parse_release_season(title) > 1)
                {
                    return Err("The rejected episode season could not be confirmed".into());
                }
                1
            } else {
                aliases.expected_season
            };
            if require_filename
                && media::parse_episode_span(&name.to_ascii_lowercase())
                    .and_then(|span| span.season)
                    .is_some_and(|n| n != expected_season)
            {
                return Err("The rejected episode season could not be confirmed".into());
            }
            let verdict = misgrab::assess(&misgrab::VerdictInput {
                own_aliases: &aliases.own,
                sibling_aliases: &[],
                filenames: &names,
                expected_season,
            });
            if !matches!(verdict,misgrab::Verdict::Verified{ref notes,..} if notes.is_empty()) {
                return Err(
                    "The original media file does not establish its release identity".into(),
                );
            }
        }
    }
    Ok(())
}

pub(super) async fn requirements(
    state: &AppState,
    cfg: &Config,
    c: &Candidate,
) -> Result<media_requirements::Policy, String> {
    let series = series::get_by_id(&state.db, c.series_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("The imported release has been removed")?;
    let library = Path::new(&c.library);
    let release_root = Path::new(&cfg.media_root).join(&series.folder_name);
    let wanted = episodes(c)?;
    verify_title(&state.db, c).await?;
    let files = media::scan_series_folder_checked(&cfg.media_root, &series).await?;
    let mut matched = false;
    for file in files
        .iter()
        .filter(|f| wanted.iter().any(|ep| f.holds(*ep)))
    {
        if matched
            || release_root.join(&file.filename) != library
            || !file.episodes().eq(wanted.iter().copied())
        {
            return Err("The release has conflicting episode files or changed numbering".into());
        }
        matched = true;
    }
    if !matched {
        return Err("The current library scan cannot confirm the imported episode path".into());
    }
    let effective = language_preferences::effective_config(&state.db, cfg, c.series_id).await?;
    let policy = media_requirements::Policy::from_config(&effective);
    if !policy.enabled {
        return Err("Current media requirements are disabled".into());
    }
    let info = media_info::inspect(&state.db, library)
        .await
        .map_err(|e| e.to_string())?;
    policy.validate_minimum(&info)?;
    Ok(policy)
}

pub(super) async fn native(state: &AppState, c: &Candidate) -> Result<(), String> {
    tokio::time::timeout(std::time::Duration::from_secs(15), check_clients(state, c))
        .await
        .map_err(|_| "Timed out checking all native download owners")?
}

async fn check_clients(state: &AppState, c: &Candidate) -> Result<(), String> {
    let rows = download_clients::list_all(&state.db)
        .await
        .map_err(|e| e.to_string())?;
    let pool = state.download_clients.read().await.clone();
    let owner = rows
        .iter()
        .find(|r| r.id == c.client_id && r.enabled)
        .ok_or("The original download client is unavailable")?;
    let client = pool
        .clients
        .get(&owner.id)
        .ok_or("The original download client is offline")?;
    let receiver = receive_only::job_id(&c.hash).is_some();
    if receiver && owner.kind == "qbittorrent" {
        let mapping = grabbed_torrents::get_release_mapping(&state.db, c.grab_id)
            .await?
            .ok_or("The receive-only episode mapping is unavailable")?;
        let current_provider: i64 = sqlx::query_scalar("SELECT anilist_id FROM series WHERE id=?")
            .bind(c.series_id)
            .fetch_one(&state.db)
            .await
            .map_err(|e| e.to_string())?;
        if receive_only_client::proof_for(&c.hash, &mapping)?.target_anilist_id != current_provider
        {
            return Err("The receive-only proof belongs to a different release".into());
        }
        receive_only_client::cleanup_selection(
            &c.hash,
            &mapping,
            Path::new(&c.source_root),
            Path::new(&c.source),
            &episodes(c)?,
        )
        .await?;
    } else if owner.kind != "nzbget"
        || !owner.remove_completed
        || !nzbget::owns_job_key(&c.hash, c.client_id)
    {
        return Err(
            "The source has no eligible client cleanup receipt. Native torrents stay retained"
                .into(),
        );
    }
    for row in rows {
        let client = pool
            .clients
            .get(&row.id)
            .filter(|_| row.enabled)
            .ok_or("A configured download client is unavailable for the ownership check")?;
        if !client.sonarr_impl_name().eq_ignore_ascii_case(&row.kind) {
            return Err("The native client in memory differs from the configured route".into());
        }
        let verified_job = (row.id == c.client_id && !receiver).then_some(c.hash.as_str());
        client
            .check_retained_source(&c.source, &row.download_path, verified_job)
            .await?;
    }
    if !receiver {
        client.verify_completed_cleanup(&c.hash, &c.source_root).await
            .map_err(|_| "NZBGet could not verify a unique successful history item and its original output directory")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{in_memory_pool, seed_series};
    use serde_json::json;

    async fn retained_original() -> (sqlx::SqlitePool, Candidate) {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 601, "Example").await;
        sqlx::query("INSERT INTO download_clients(id,name,kind,url,updated_at) VALUES(14,'Example','nzbget','http://example.invalid',1)")
            .execute(&db).await.unwrap();
        let candidate = Candidate {
            id: 1,
            grab_id: 31,
            hash: "test-owner".into(),
            grabbed_at: "2026-01-02".into(),
            client_id: 14,
            series_id,
            source_root: "/downloads/episode".into(),
            source: "/downloads/episode/one.mkv".into(),
            library: "/library/Example/one.mkv".into(),
            episodes_json: "[1,2]".into(),
            source_identity: "a".into(),
            library_identity: "b".into(),
        };
        sqlx::query("INSERT INTO grabbed_torrents
            (id,hash,grabbed_at,download_client_id,state,series_id,imported_at,client_content_path,imported_source_paths,imported_episode_coverage,import_mode)
            VALUES(31,?,'2026-01-02',14,'imported',?,CURRENT_TIMESTAMP,?,?,?,'hardlink')")
            .bind(&candidate.hash).bind(series_id).bind(&candidate.source_root)
            .bind(json!([candidate.source]).to_string()).bind(json!({series_id.to_string():[1,2]}).to_string())
            .execute(&db).await.unwrap();
        sqlx::query("INSERT INTO episode_quality_tags(series_id,episode_number,state) VALUES(?1,1,'completed'),(?1,2,'completed')")
            .bind(series_id).execute(&db).await.unwrap();
        (db, candidate)
    }

    #[tokio::test]
    async fn cleanup_route_keeps_unknown_edits_held_across_later_settings_saves() {
        let (db, c) = retained_original().await;
        let route = || async {
            let mut conn = db.acquire().await.unwrap();
            check_import(&mut conn, &c, None).await.unwrap()
        };
        download_clients::set_default(&db, c.client_id)
            .await
            .unwrap();
        assert_eq!(route().await, Route::Unchanged);
        // An older writer advances the general save time without recording
        // which fields it changed. A subsequent preference cannot clear this.
        sqlx::query("UPDATE download_clients SET updated_at=unixepoch('2026-01-03')")
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(route().await, Route::Changed);
        download_clients::set_remove_failed(&db, c.client_id, false)
            .await
            .unwrap();
        assert_eq!(route().await, Route::Changed);
    }

    #[tokio::test]
    async fn cleanup_route_catches_a_route_change_even_without_a_new_save_timestamp() {
        let (db, mut c) = retained_original().await;
        download_clients::set_default(&db, c.client_id)
            .await
            .unwrap();
        let mut conn = db.acquire().await.unwrap();
        let saved: i64 = sqlx::query_scalar("SELECT updated_at FROM download_clients WHERE id=14")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        for url in ["http://other.invalid", "http://example.invalid"] {
            sqlx::query("UPDATE download_clients SET url=?,updated_at=? WHERE id=14")
                .bind(url)
                .bind(saved)
                .execute(&mut *conn)
                .await
                .unwrap();
            assert_eq!(
                check_import(&mut conn, &c, None).await.unwrap(),
                Route::Changed
            );
        }
        for (offset, expected) in [(-1, Route::Changed), (0, Route::Unchanged)] {
            c.grabbed_at = sqlx::query_scalar("UPDATE grabbed_torrents SET grabbed_at=datetime(
                (SELECT cleanup_route_since FROM download_clients WHERE id=14)+?, 'unixepoch') WHERE id=31 RETURNING grabbed_at")
                .bind(offset).fetch_one(&mut *conn).await.unwrap();
            assert_eq!(check_import(&mut conn, &c, None).await.unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn retained_original_requires_exact_completed_attempt_and_no_other_claims() {
        let (db, candidate) = retained_original().await;
        download_clients::update(
            &db,
            candidate.client_id,
            download_clients::DownloadClientForm {
                name: "Renamed",
                kind: "nzbget",
                url: "http://example.invalid",
                username: "",
                password: "",
                label: "",
                download_path: "",
                enabled: true,
                is_default: false,
            },
        )
        .await
        .unwrap();
        let mut connection = db.acquire().await.unwrap();
        database(&mut connection, &candidate).await.unwrap();
        for change in [
            "UPDATE grabbed_torrents SET grabbed_at='2026-01-03'",
            "UPDATE grabbed_torrents SET imported_episode_coverage='{}'",
            "UPDATE grabbed_torrents SET imported_source_paths='[]'",
            "UPDATE grabbed_torrents SET import_mode='move'",
            "UPDATE grabbed_torrents SET client_removed_at=CURRENT_TIMESTAMP",
            "INSERT INTO grabbed_torrent_numbering(grab_id,snapshot) VALUES(31,'{}')",
            "UPDATE grabbed_torrents SET verification='misgrab'",
            "UPDATE episode_quality_tags SET needs_review=1 WHERE episode_number=2",
            "UPDATE episode_quality_tags SET state='grabbed' WHERE episode_number=2",
            "UPDATE download_clients SET enabled=0 WHERE id=14",
            "UPDATE download_clients SET updated_at=unixepoch('2026-01-03') WHERE id=14",
            "INSERT INTO pending_grabs(preview_id,info_hash,created_at,heartbeat_at) VALUES('p','test-owner',1,1)",
            "INSERT INTO reviewed_pack_plans(grab_id,plan) VALUES(31,'{}')",
            "INSERT INTO grabbed_torrents(series_id,client_content_path) SELECT series_id,'/downloads/episode' FROM grabbed_torrents WHERE id=31",
            "INSERT INTO grabbed_torrents(series_id,imported_source_paths) SELECT series_id,imported_source_paths FROM grabbed_torrents WHERE id=31",
            "INSERT INTO episode_edition_reviews(grab_id,grabbed_at,series_id,provider_id,episode,source_root,source_path,source_identity,current_path,current_identity,reason) SELECT 31,grabbed_at,series_id,601,1,'/other','/other/a','a','/other/b','b','compare' FROM grabbed_torrents WHERE id=31",
        ] {
            sqlx::query("SAVEPOINT change")
                .execute(&mut *connection)
                .await
                .unwrap();
            sqlx::query(sqlx::AssertSqlSafe(change))
                .execute(&mut *connection)
                .await
                .unwrap();
            assert!(
                database(&mut connection, &candidate).await.is_err(),
                "{change}"
            );
            sqlx::query("ROLLBACK TO change")
                .execute(&mut *connection)
                .await
                .unwrap();
            sqlx::query("RELEASE change")
                .execute(&mut *connection)
                .await
                .unwrap();
        }
    }
}
