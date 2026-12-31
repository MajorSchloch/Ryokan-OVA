//! A client job is not a release identity. Publish provenance and a reviewed
//! replay decision in the same transaction as the pending job.
use super::migration_replay::{self, ReplayPlan};
use sha2::{Digest, Sha256};
use sqlx::{Row, SqliteConnection, SqlitePool};

#[derive(Clone, Copy, Default)]
pub struct SourceRef<'a> {
    pub url: &'a str,
    pub guid: &'a str,
    pub indexer_id: Option<i64>,
    pub client_id: Option<i64>,
    pub required_replay: bool,
}

impl<'a> From<&'a crate::services::nyaa::SearchResult> for SourceRef<'a> {
    fn from(result: &'a crate::services::nyaa::SearchResult) -> Self {
        Self {
            url: if result.magnet.is_empty() {
                &result.torrent
            } else {
                &result.magnet
            },
            guid: &result.source_guid,
            indexer_id: result.indexer_id,
            ..Default::default()
        }
    }
}

/// Compare a listing with its recorded indexer identity. URL equality is
/// only a fallback for older records or listings with no usable GUID.
#[derive(Clone, sqlx::FromRow)]
pub(crate) struct IndexedSource {
    pub indexer_id: Option<i64>,
    indexer_kind: Option<String>,
    indexer_url: Option<String>,
    source_identity: Option<String>,
    source_url: Option<String>,
}

impl IndexedSource {
    pub(crate) fn matches(&self, candidate: SourceRef<'_>) -> bool {
        let Some(id) = self
            .indexer_id
            .filter(|&id| candidate.indexer_id == Some(id))
        else {
            return false;
        };
        if let Some(identity) = &self.source_identity
            && !candidate.guid.trim().is_empty()
        {
            let (Some(kind), Some(url)) = (&self.indexer_kind, &self.indexer_url) else {
                return false;
            };
            return indexer_identity(id, kind, url, candidate.guid)
                .is_ok_and(|key| key.as_ref() == Some(identity));
        }
        !candidate.url.is_empty() && self.source_url.as_deref() == Some(candidate.url)
    }
}

pub struct SavedGrab {
    pub id: i64,
    pub episodes: Vec<i32>,
    pub replayed: bool,
}

fn fail(message: &str) -> sqlx::Error {
    sqlx::Error::Decode(format!("Episode mapping: {message}").into())
}

async fn identity(
    db: &mut SqliteConnection,
    source: SourceRef<'_>,
) -> Result<Option<String>, sqlx::Error> {
    if source.guid.trim().is_empty() {
        return Ok(None);
    }
    let Some(indexer) = source.indexer_id else {
        return Ok(None);
    };
    let row = sqlx::query("SELECT kind,url FROM indexers WHERE id=?")
        .bind(indexer)
        .fetch_optional(&mut *db)
        .await?
        .ok_or_else(|| fail("the source indexer no longer exists"))?;
    indexer_identity(indexer, row.get("kind"), row.get("url"), source.guid)
}

pub(crate) fn indexer_identity(
    id: i64,
    kind: &str,
    url: &str,
    guid: &str,
) -> Result<Option<String>, sqlx::Error> {
    if guid.trim().is_empty() {
        return Ok(None);
    }
    // Preserve the opaque configured endpoint. Never strip credentials or
    // reconstruct a Prowlarr/Jackett URL. Only the digest is stored/exported.
    let input =
        serde_json::to_vec(&(1, id, kind, url, guid)).map_err(|e| sqlx::Error::Decode(e.into()))?;
    Ok(Some(format!(
        "indexer-guid-v1:{}",
        hex::encode(Sha256::digest(input))
    )))
}

fn exact_url(url: &str) -> &str {
    if reqwest::Url::parse(url).is_ok_and(|u| matches!(u.scheme(), "http" | "https" | "magnet")) {
        url
    } else {
        ""
    }
}

struct Reviewed {
    row: sqlx::sqlite::SqliteRow,
    plan: ReplayPlan,
}

async fn reviewed(
    db: &mut SqliteConnection,
    source: SourceRef<'_>,
    key: Option<&str>,
) -> Result<Option<Reviewed>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT * FROM grabbed_torrents WHERE library_migration_bridge IS NOT NULL
        AND ((?1 != '' AND source_url = ?1) OR (?2 IS NOT NULL AND source_identity = ?2)
             OR source_identity IN (SELECT source_identity FROM grabbed_torrents
                WHERE ?1 != '' AND source_url = ?1 AND library_migration_bridge IS NOT NULL))
        ORDER BY (state='imported') DESC, id DESC",
    )
    .bind(exact_url(source.url))
    .bind(key)
    .fetch_all(&mut *db)
    .await?;
    let mut selected: Option<Reviewed> = None;
    let mut established_key = key.map(str::to_owned);
    for row in rows {
        if let Some(old) = row.get::<Option<String>, _>("source_identity") {
            if established_key.as_ref().is_some_and(|new| *new != old) {
                return Err(fail(
                    "the source URL now names a different release identity",
                ));
            }
            established_key = Some(old);
        }
        if let (Some(old), Some(new)) = (row.get::<Option<i64>, _>("indexer_id"), source.indexer_id)
            && old != new
        {
            return Err(fail("the source URL belongs to another indexer"));
        }
        let plan = migration_replay::decode_bridge(row.get("library_migration_bridge"))
            .map_err(|e| sqlx::Error::Decode(e.into()))?;
        migration_replay::validate_owners(&mut *db, &plan)
            .await
            .map_err(|e| sqlx::Error::Decode(e.into()))?;
        if selected.as_ref().is_some_and(|old| old.plan != plan) {
            return Err(fail(
                "this source has conflicting reviewed file assignments",
            ));
        }
        if selected.is_none() {
            selected = Some(Reviewed { row, plan });
        }
    }
    Ok(selected)
}

/// Search/RSS may use this canonical projection before selecting a wanted slot.
/// Commit rechecks the full decision under the writer lock.
pub async fn episodes_for_source(
    db: &SqlitePool,
    source: SourceRef<'_>,
    anilist_id: i64,
) -> Result<Option<Vec<i32>>, String> {
    let mut conn = db.acquire().await.map_err(|e| e.to_string())?;
    let key = identity(&mut conn, source)
        .await
        .map_err(|e| e.to_string())?;
    let saved = reviewed(&mut conn, source, key.as_deref())
        .await
        .map_err(|e| e.to_string())?;
    saved
        .map(|saved| {
            let sid = saved
                .plan
                .files
                .iter()
                .find(|f| f.anilist_id == anilist_id)
                .ok_or_else(|| {
                    "Episode mapping: reviewed source belongs to another entry".to_string()
                })?
                .series_id;
            Ok(saved.plan.episodes(sid))
        })
        .transpose()
}

#[allow(clippy::too_many_arguments)]
pub async fn record(
    db: &SqlitePool,
    hash: &str,
    title: &str,
    series_id: i64,
    episodes: &[i32],
    is_batch: bool,
    mapping: Option<&crate::services::release_numbering::ReleaseMapping>,
    replacement: Option<i32>,
    source: SourceRef<'_>,
) -> Result<Option<SavedGrab>, sqlx::Error> {
    record_inner(
        db,
        hash,
        title,
        series_id,
        episodes,
        is_batch,
        mapping,
        replacement,
        source,
        None,
    )
    .await
}

/// Atomically hand the exact same upgrade slots to an independently proved
/// receive-only job. A dry request must be parked under the worker lock.
/// A rejected transfer is already terminal and its files stay untouched.
pub(crate) async fn rotate(
    db: &SqlitePool,
    old: &super::GrabbedTorrent,
    check: crate::services::upgrade::rejected::Check,
    hash: &str,
    title: &str,
    mapping: &crate::services::release_numbering::ReleaseMapping,
    source: SourceRef<'_>,
) -> Result<SavedGrab, sqlx::Error> {
    record_inner(
        db,
        hash,
        title,
        old.series_id,
        &old.episode_numbers,
        true,
        Some(mapping),
        None,
        source,
        Some((old, check)),
    )
    .await?
    .ok_or_else(|| fail("the alternative transfer was not recorded"))
}

#[allow(clippy::too_many_arguments)]
async fn record_inner(
    db: &SqlitePool,
    hash: &str,
    title: &str,
    series_id: i64,
    episodes: &[i32],
    is_batch: bool,
    mapping: Option<&crate::services::release_numbering::ReleaseMapping>,
    replacement: Option<i32>,
    source: SourceRef<'_>,
    rotating: Option<(
        &super::GrabbedTorrent,
        crate::services::upgrade::rejected::Check,
    )>,
) -> Result<Option<SavedGrab>, sqlx::Error> {
    if mapping.is_some_and(|map| map.usenet_mirror().is_some())
        && (source.client_id.is_none()
            || source.client_id != crate::services::usenet_mirror::client_id(hash))
    {
        return Err(fail(
            "the verified Usenet job belongs to a different client",
        ));
    }
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    if let Some((old, check)) = rotating {
        let saved: Option<String> = sqlx::query_scalar(
            "SELECT release_mapping FROM grabbed_torrents WHERE id=?1 AND hash=?2 AND grabbed_at=?3
            AND state=?4 AND (state='failed' OR completed_seen_at IS NULL) AND coalesce(verification,'') IN ('','unverifiable')
            AND NOT EXISTS(SELECT 1 FROM grabbed_torrent_series WHERE grab_id=?1)
            AND NOT EXISTS(SELECT 1 FROM episode_edition_reviews WHERE grab_id=?1)
            AND NOT EXISTS(SELECT 1 FROM reviewed_pack_plans WHERE grab_id=?1)",
        )
        .bind(old.id).bind(&old.hash).bind(&old.grabbed_at).bind(&old.state)
        .fetch_optional(&mut *tx)
        .await?
        .flatten();
        let decision: crate::services::release_numbering::ReleaseMapping = serde_json::from_str(
            saved
                .as_deref()
                .ok_or_else(|| fail("old selection changed"))?,
        )
        .map_err(|e| fail(&e.to_string()))?;
        let proof = crate::services::receive_only_client::proof_for(&old.hash, &decision)
            .map_err(|e| fail(&e))?;
        let client_id = old
            .download_client_id
            .ok_or_else(|| fail("no previous client"))?;
        if !decision.stranded_upgrade()
            || source.client_id != Some(client_id)
            || !hash.starts_with("receive-")
            || mapping.is_none_or(|m| !m.stranded_upgrade() || m.episodes() != episodes)
            || proof.episodes() != episodes
        {
            return Err(fail("old upgrade selection changed"));
        }
        let released = if old.state == "failed" {
            crate::services::upgrade::rejected::current(&mut tx, old, check).await?
        } else {
            old.state == "pending"
                && crate::services::receive_only::stranded::available(
                    &mut tx,
                    series_id,
                    client_id,
                    &decision,
                    Some(old.id),
                )
                .await
                .map_err(|e| fail(&e))?
                && super::finish_failed_in(&mut tx, old, super::stalled::REASON).await?
        };
        if !released {
            return Err(fail("old upgrade is no longer safe to rotate"));
        }
    }
    if hash.starts_with("receive-") {
        let decision = mapping.ok_or_else(|| fail("receive-only job has no source decision"))?;
        let proof = crate::services::receive_only_client::proof_for(hash, decision)
            .map_err(|e| fail(&e))?;
        let client_id = source
            .client_id
            .ok_or_else(|| fail("missing receive-only client"))?;
        if decision.stranded_upgrade() {
            if episodes != proof.episodes()
                || !crate::services::receive_only::stranded::available(
                    &mut tx, series_id, client_id, decision, None,
                )
                .await
                .map_err(|e| fail(&e))?
            {
                return Err(fail(
                    "the stranded pack or upgrade slots have another claim",
                ));
            }
        } else if crate::services::receive_only::parent(&mut tx, proof, true)
            .await
            .map_err(|e| fail(&e))?
            != Some(client_id)
        {
            return Err(fail(
                "receive-only job no longer has its original stopped parent",
            ));
        }
    }
    let key = identity(&mut tx, source).await?;
    let prior = reviewed(&mut tx, source, key.as_deref()).await?;
    let finite_reviewed =
        crate::models::source_numbering::has_bound_history_in_connection(&mut tx, hash).await?;
    if finite_reviewed
        && (prior.is_some() || mapping.is_none_or(|mapping| mapping.bound_source().is_none()))
    {
        return Err(fail(
            "this exact source requires its saved finite numbering decision",
        ));
    }
    if prior.is_some() && mapping.is_some_and(|mapping| mapping.bound_source().is_some()) {
        return Err(fail(
            "the source URL already has library migration assignments",
        ));
    }
    // Restore may only know an old URL. Retain the identity learned from the
    // saved row when checking for another active job and recording this one.
    let key = key.or_else(|| {
        prior
            .as_ref()
            .and_then(|saved| saved.row.get::<Option<String>, _>("source_identity"))
    });
    if source.required_replay && prior.is_none() {
        return Err(fail(
            "the reviewed decision changed before the job could be saved",
        ));
    }
    let same_job: Option<(i64, Option<String>)> = sqlx::query_as("SELECT id,library_migration_bridge FROM grabbed_torrents WHERE hash=? COLLATE NOCASE AND hash!='' AND (state IN ('pending','imported') OR library_migration_bridge IS NOT NULL)")
        .bind(hash).fetch_optional(&mut *tx).await?;
    let has_reviewed_hash: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM grabbed_torrents WHERE hash=? COLLATE NOCASE AND hash!='' AND library_migration_bridge IS NOT NULL)")
        .bind(hash).fetch_one(&mut *tx).await?;
    if prior.is_none() && has_reviewed_hash {
        return Err(fail(
            "the client job's reviewed source identity does not match this request",
        ));
    }
    let (id, replayed, canonical) = if let Some(saved) = prior {
        let canonical = saved.plan.episodes(series_id);
        if hash.is_empty()
            || !saved.plan.files.iter().any(|f| f.series_id == series_id)
            || replacement.is_some_and(|ep| !canonical.contains(&ep))
            || ((source.required_replay || mapping.is_some())
                && episodes.iter().any(|ep| !canonical.contains(ep)))
        {
            return Err(fail(
                "the requested entry or replacement is outside the reviewed source",
            ));
        }
        let parent: i64 = saved.row.get("series_id");
        if replacement.is_some() && parent != series_id {
            return Err(fail(
                "replacement of a routed sibling requires a separate reviewed request",
            ));
        }
        // Never turn an unrelated/pending job into a replay by a late setter.
        if let Some((_, Some(bridge))) = &same_job {
            let plan = migration_replay::decode_bridge(bridge)
                .map_err(|e| sqlx::Error::Decode(e.into()))?;
            if plan != saved.plan {
                return Err(fail("the client job already has another reviewed decision"));
            }
        } else if same_job.is_some() {
            return Err(fail(
                "the client job already exists without this reviewed decision",
            ));
        }
        let busy: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM grabbed_torrents WHERE state='pending' AND hash!=?1 COLLATE NOCASE AND library_migration_bridge IS NOT NULL AND ((?2!='' AND source_url=?2) OR (?3 IS NOT NULL AND source_identity=?3)))")
            .bind(hash).bind(exact_url(source.url)).bind(key.as_deref()).fetch_one(&mut *tx).await?;
        if busy {
            return Err(fail("this reviewed source already has an active download"));
        }
        let id = if same_job.is_some() {
            super::record_grab_in_connection(
                &mut tx,
                hash,
                title,
                series_id,
                &canonical,
                is_batch,
                None,
                replacement,
            )
            .await?
        } else {
            let status: String = saved.row.get("state");
            if !matches!(status.as_str(), "imported" | "removed" | "failed") {
                return Err(fail(
                    "the reviewed source cannot be replayed from its current state",
                ));
            }
            let bridge: String = saved.row.get("library_migration_bridge");
            let mut audit: serde_json::Value =
                serde_json::from_str(&bridge).map_err(|e| sqlx::Error::Decode(e.into()))?;
            audit["replay_parent_grab_id"] = serde_json::json!(saved.row.get::<i64, _>("id"));
            Some(sqlx::query_scalar("INSERT INTO grabbed_torrents
                (hash,torrent_name,series_id,episode_numbers,state,is_batch,library_migration_bridge,
                 imported_episode_coverage,imported_source_paths,source_identity,replacement_episode)
                SELECT ?,torrent_name,series_id,episode_numbers,'pending',is_batch,?,
                 imported_episode_coverage,imported_source_paths,source_identity,? FROM grabbed_torrents WHERE id=? RETURNING id")
                .bind(hash).bind(audit.to_string()).bind(replacement).bind(saved.row.get::<i64,_>("id"))
                .fetch_one(&mut *tx).await?)
        };
        (id, true, canonical)
    } else {
        // A standalone film can be numbered among its franchise's specials.
        // Publish its local claim with the decision that validates the actual file.
        let movie = if mapping.is_none() && !is_batch {
            crate::services::release_numbering::ReleaseMapping::movie_for_listing(
                &mut tx, series_id, title, episodes,
            )
            .await?
        } else {
            None
        };
        let mapping = mapping.or(movie.as_ref());
        let canonical = mapping
            .map(|m| m.episodes())
            .unwrap_or_else(|| episodes.to_vec());
        let requested = if movie.is_some() {
            &canonical
        } else {
            episodes
        };
        if replacement.is_some_and(|ep| !(1..=5000).contains(&ep) || !requested.contains(&ep)) {
            return Err(fail("replacement episode is outside the request"));
        }
        // A hash-bound replay must not acquire a different source identity.
        if same_job
            .as_ref()
            .is_some_and(|(_, bridge)| bridge.is_some())
        {
            return Err(fail(
                "the client job's reviewed source identity does not match this request",
            ));
        }
        let id = super::record_grab_in_connection(
            &mut tx,
            hash,
            title,
            series_id,
            episodes,
            is_batch,
            mapping,
            replacement,
        )
        .await?;
        (id, false, canonical)
    };
    if let Some(id) = id {
        sqlx::query("UPDATE grabbed_torrents SET source_url=?,source_identity=COALESCE(?,source_identity),download_client_id=?,indexer_id=? WHERE id=?")
            .bind(source.url).bind(&key).bind(source.client_id).bind(source.indexer_id).bind(id).execute(&mut *tx).await?;
    }
    if rotating.is_some() && (id.is_none() || replayed || canonical != episodes) {
        return Err(fail("the alternative would change the selection"));
    }
    tx.commit().await?;
    Ok(id.map(|id| SavedGrab {
        id,
        episodes: canonical,
        replayed,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{in_memory_pool, seed_series};
    fn source(url: &str) -> SourceRef<'_> {
        SourceRef {
            url,
            guid: "release-123",
            indexer_id: Some(1),
            client_id: Some(1),
            required_replay: false,
        }
    }
    #[test]
    fn indexed_source_uses_scoped_guid_then_exact_legacy_url() {
        let mut listing = IndexedSource {
            indexer_id: Some(1),
            indexer_kind: Some("newznab".into()),
            indexer_url: Some("https://index.invalid".into()),
            source_identity: indexer_identity(1, "newznab", "https://index.invalid", "release-123")
                .unwrap(),
            source_url: Some("https://index.invalid/original".into()),
        };
        let original = source("https://index.invalid/original");
        let rotated = source("https://index.invalid/rotated");
        assert!(listing.matches(rotated));
        assert!(!listing.matches(SourceRef {
            guid: "another",
            ..original
        }));
        assert!(!listing.matches(SourceRef {
            indexer_id: Some(2),
            ..original
        }));
        assert!(listing.matches(SourceRef {
            guid: "",
            ..original
        }));
        listing.source_identity = None;
        assert!(listing.matches(original));
        assert!(!listing.matches(rotated));
        assert!(!listing.matches(SourceRef {
            indexer_id: Some(2),
            ..original
        }));
        listing.source_url = None;
        assert!(!listing.matches(source("")));
    }

    #[tokio::test]
    async fn receive_only_claim_requires_the_same_stopped_client_and_disjoint_missing_slots() {
        use crate::services::{
            receive_only::receipt_key,
            release_numbering::ReleaseMapping,
            source_numbering::tests::{lagoon_files, lagoon_proof},
        };
        let db = in_memory_pool().await;
        let full = lagoon_proof();
        let sid = seed_series(&db, full.target_anilist_id, "Series").await;
        crate::models::source_numbering::save_reviewed(&db, &full)
            .await
            .unwrap();
        sqlx::query("INSERT INTO download_clients(id,name,kind,url) VALUES(1,'Original','qbittorrent','http://localhost')").execute(&db).await.unwrap();
        let names = lagoon_files();
        let old = full.narrow_to(&names[13..14]).unwrap();
        let mapping = ReleaseMapping::from_bound_source(&old).unwrap();
        let source = SourceRef {
            client_id: Some(1),
            ..Default::default()
        };
        let original = record(
            &db,
            &full.info_hash,
            "Pack",
            sid,
            &old.episodes(),
            true,
            Some(&mapping),
            None,
            source,
        )
        .await
        .unwrap()
        .unwrap();
        sqlx::query("UPDATE grabbed_torrents SET state='imported',verification='verified',imported_at=CURRENT_TIMESTAMP,imported_episode_coverage=? WHERE id=?")
            .bind(serde_json::json!({sid.to_string():old.episodes()}).to_string()).bind(original.id).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO torrent_seed_reviews(client_id,hash,name,verdict,reason,control) VALUES(1,?,'Pack','unverified','Skipped files','Already paused; never resumed')").bind(&full.info_hash).execute(&db).await.unwrap();
        let selected = full.narrow_to(&names[14..16]).unwrap();
        let selected_mapping = ReleaseMapping::from_bound_source(&selected)
            .unwrap()
            .into_missing_backfill()
            .unwrap();
        let key = receipt_key(&selected).unwrap();
        let wrong = SourceRef {
            client_id: Some(2),
            ..source
        };
        assert!(
            record(
                &db,
                &key,
                "Pack",
                sid,
                &selected.episodes(),
                true,
                Some(&selected_mapping),
                None,
                wrong
            )
            .await
            .is_err()
        );
        assert!(
            super::super::record_grab_with_policy(
                &db,
                &key,
                "Pack",
                sid,
                &selected.episodes(),
                true,
                Some(&selected_mapping),
                None
            )
            .await
            .is_err()
        );
        let overlapping = full.narrow_to(&names[13..15]).unwrap();
        let overlap = ReleaseMapping::from_bound_source(&overlapping)
            .unwrap()
            .into_missing_backfill()
            .unwrap();
        assert!(
            record(
                &db,
                &receipt_key(&overlapping).unwrap(),
                "Pack",
                sid,
                &overlapping.episodes(),
                true,
                Some(&overlap),
                None,
                source
            )
            .await
            .is_err()
        );
        let accepted = record(
            &db,
            &key,
            "Pack",
            sid,
            &selected.episodes(),
            true,
            Some(&selected_mapping),
            None,
            source,
        )
        .await
        .unwrap()
        .unwrap();
        assert_ne!(accepted.id, original.id);
        let rows: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT hash,state,download_client_id FROM grabbed_torrents ORDER BY id",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![
                (full.info_hash, "imported".into(), 1),
                (key, "pending".into(), 1)
            ]
        );
    }

    async fn fixture(db: &SqlitePool) -> (i64, i64) {
        sqlx::query("INSERT INTO indexers (id,name,kind,url) VALUES (1,'Example','newznab','https://indexer.example/api')").execute(db).await.unwrap();
        sqlx::query("INSERT INTO download_clients (id,name,kind,url) VALUES (1,'SAB','sabnzbd','http://sab.example')").execute(db).await.unwrap();
        let sid = seed_series(db, 9601, "Show").await;
        sqlx::query("UPDATE series SET episodes=2 WHERE id=?")
            .bind(sid)
            .execute(db)
            .await
            .unwrap();
        let saved = record(
            db,
            "SABnzbd_nzo_old",
            "Original pack",
            sid,
            &[91, 92],
            true,
            None,
            None,
            source("https://proxy.example/old"),
        )
        .await
        .unwrap()
        .unwrap();
        let files: Vec<_> = [0, 1]
            .into_iter()
            .map(|n| migration_replay::ReplayFile {
                name: format!("Pack/Show - {n:02}.mkv"),
                series_id: sid,
                anilist_id: 9601,
                season: 1,
                first: n + 1,
                last: n + 1,
                title: String::new(),
                resolution: "1080p".into(),
                source: "BluRay".into(),
                release_group: "Group".into(),
            })
            .collect();
        let bridge = serde_json::json!({"version":2,"replay_policy":"verified_files","replay": ReplayPlan{version:1, files}}).to_string();
        sqlx::query("UPDATE grabbed_torrents SET state='imported',library_migration_bridge=?,imported_episode_coverage=? WHERE id=?")
            .bind(bridge).bind(serde_json::json!({sid.to_string():[1,2]}).to_string()).bind(saved.id).execute(db).await.unwrap();
        (sid, saved.id)
    }

    #[tokio::test]
    async fn new_sab_jobs_follow_guid_across_proxy_urls_and_preserve_history() {
        let db = in_memory_pool().await;
        let (sid, old) = fixture(&db).await;
        for (job, url) in [
            ("SABnzbd_nzo_new", "https://proxy.example/new"),
            ("SABnzbd_nzo_again", "https://proxy.example/again"),
        ] {
            let saved = record(
                &db,
                job,
                "Changed title",
                sid,
                &[99],
                false,
                None,
                None,
                source(url),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(saved.replayed);
            assert_ne!(saved.id, old);
            assert_eq!(saved.episodes, vec![1, 2]);
            let row = sqlx::query("SELECT * FROM grabbed_torrents WHERE id=?")
                .bind(saved.id)
                .fetch_one(&db)
                .await
                .unwrap();
            assert_eq!(row.get::<String, _>("hash"), job);
            assert_eq!(row.get::<String, _>("episode_numbers"), "[91,92]");
            assert_eq!(row.get::<String, _>("torrent_name"), "Original pack");
            assert_eq!(row.get::<Option<i64>, _>("download_client_id"), Some(1));
            assert!(
                migration_replay::get_migration_replay(&db, saved.id)
                    .await
                    .unwrap()
                    .is_some()
            );
            sqlx::query("UPDATE grabbed_torrents SET state='imported' WHERE id=?")
                .bind(saved.id)
                .execute(&db)
                .await
                .unwrap();
        }
        let row = sqlx::query("SELECT hash,source_url,state FROM grabbed_torrents WHERE id=?")
            .bind(old)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(row.get::<String, _>("hash"), "SABnzbd_nzo_old");
        assert_eq!(
            row.get::<String, _>("source_url"),
            "https://proxy.example/old"
        );
        assert_eq!(row.get::<String, _>("state"), "imported");
    }

    #[tokio::test]
    async fn same_reviewed_job_reuses_removed_and_failed_records() {
        let db = in_memory_pool().await;
        let (sid, old) = fixture(&db).await;
        for state in ["failed", "removed", "imported"] {
            sqlx::query("UPDATE grabbed_torrents SET state=? WHERE id=?")
                .bind(state)
                .bind(old)
                .execute(&db)
                .await
                .unwrap();
            let saved = record(
                &db,
                "SABnzbd_nzo_old",
                "Changed title",
                sid,
                &[99],
                true,
                None,
                None,
                source("https://proxy.example/old"),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(saved.id, old);
            assert_eq!(saved.episodes, vec![1, 2]);
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM grabbed_torrents")
                .fetch_one(&db)
                .await
                .unwrap();
            assert_eq!(count, 1);
        }
    }

    #[tokio::test]
    async fn legacy_exact_url_can_gain_a_guid_but_a_title_cannot_select_a_mapping() {
        let db = in_memory_pool().await;
        let (sid, old) = fixture(&db).await;
        sqlx::query("UPDATE grabbed_torrents SET source_identity=NULL WHERE id=?")
            .bind(old)
            .execute(&db)
            .await
            .unwrap();
        let saved = record(
            &db,
            "SABnzbd_nzo_legacy",
            "Same title is irrelevant",
            sid,
            &[0],
            true,
            None,
            None,
            source("https://proxy.example/old"),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(saved.replayed);
        sqlx::query("UPDATE grabbed_torrents SET state='imported' WHERE id=?")
            .bind(saved.id)
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(
            episodes_for_source(&db, source("https://proxy.example/rotated"), 9601)
                .await
                .unwrap(),
            Some(vec![1, 2])
        );
        let unknown = SourceRef {
            guid: "different-release",
            ..source("https://proxy.example/other")
        };
        let other = record(
            &db,
            "SABnzbd_nzo_other",
            "Original pack",
            sid,
            &[1],
            false,
            None,
            None,
            unknown,
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!other.replayed);
        assert!(
            migration_replay::get_migration_replay(&db, other.id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn conflicting_identity_busy_source_and_late_setters_cannot_overwrite_a_decision() {
        let db = in_memory_pool().await;
        let (sid, old) = fixture(&db).await;
        let wrong = SourceRef {
            guid: "another-release",
            ..source("https://proxy.example/old")
        };
        assert!(
            record(
                &db,
                "SABnzbd_nzo_stale",
                "Pack",
                sid,
                &[1],
                true,
                None,
                None,
                SourceRef {
                    guid: "unknown",
                    required_replay: true,
                    ..source("https://proxy.example/new")
                }
            )
            .await
            .is_err()
        );
        assert!(
            record(
                &db,
                "SABnzbd_nzo_bad",
                "Original pack",
                sid,
                &[1],
                true,
                None,
                None,
                wrong
            )
            .await
            .is_err()
        );
        assert!(
            super::super::set_source_url(&db, old, "https://proxy.example/other")
                .await
                .is_err()
        );
        let first = record(
            &db,
            "SABnzbd_nzo_first",
            "Pack",
            sid,
            &[1],
            true,
            None,
            None,
            source("https://proxy.example/new"),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            record(
                &db,
                "SABnzbd_nzo_second",
                "Pack",
                sid,
                &[1],
                true,
                None,
                None,
                source("https://proxy.example/second")
            )
            .await
            .is_err()
        );
        assert!(
            record(
                &db,
                "SABnzbd_nzo_restore",
                "Pack",
                sid,
                &[1],
                true,
                None,
                None,
                SourceRef {
                    guid: "",
                    ..source("https://proxy.example/old")
                }
            )
            .await
            .is_err(),
            "an old URL without a GUID must still detect the active job at a new URL"
        );
        assert!(
            record(
                &db,
                "SABnzbd_nzo_first",
                "Pack",
                sid,
                &[1],
                true,
                None,
                Some(1),
                source("https://proxy.example/new")
            )
            .await
            .unwrap()
            .is_none()
        );
        assert_eq!(
            super::super::get_replacement_episode(&db, first.id)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM grabbed_torrents")
                .fetch_one(&db)
                .await
                .unwrap(),
            2
        );
    }

    #[tokio::test]
    async fn corrupt_mapping_changed_owner_and_commit_failure_leave_no_pending_job() {
        for failure in ["owner", "bridge", "write"] {
            let db = in_memory_pool().await;
            let (sid, old) = fixture(&db).await;
            match failure {
                "owner" => {
                    sqlx::query("UPDATE series SET anilist_id=9602 WHERE id=?")
                        .bind(sid)
                        .execute(&db)
                        .await
                        .unwrap();
                }
                "bridge" => {
                    sqlx::query(
                        "UPDATE grabbed_torrents SET library_migration_bridge='broken' WHERE id=?",
                    )
                    .bind(old)
                    .execute(&db)
                    .await
                    .unwrap();
                }
                _ => {
                    sqlx::query("CREATE TRIGGER refuse_source BEFORE UPDATE OF source_url ON grabbed_torrents BEGIN SELECT RAISE(ABORT,'injected failure'); END").execute(&db).await.unwrap();
                }
            }
            assert!(
                record(
                    &db,
                    "SABnzbd_nzo_new",
                    "Pack",
                    sid,
                    &[1],
                    true,
                    None,
                    None,
                    source("https://proxy.example/new")
                )
                .await
                .is_err(),
                "{failure}"
            );
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM grabbed_torrents")
                    .fetch_one(&db)
                    .await
                    .unwrap(),
                1
            );
            assert_eq!(
                sqlx::query_scalar::<_, String>("SELECT state FROM grabbed_torrents WHERE id=?")
                    .bind(old)
                    .fetch_one(&db)
                    .await
                    .unwrap(),
                "imported"
            );
        }
    }

    #[tokio::test]
    async fn indexer_scope_and_endpoint_changes_do_not_reuse_a_guid() {
        let db = in_memory_pool().await;
        fixture(&db).await;
        sqlx::query("INSERT INTO indexers (id,name,kind,url) VALUES (2,'Other','newznab','https://indexer.example/api')").execute(&db).await.unwrap();
        assert!(
            episodes_for_source(
                &db,
                SourceRef {
                    indexer_id: Some(2),
                    ..source("https://proxy.example/new")
                },
                9601
            )
            .await
            .unwrap()
            .is_none()
        );
        sqlx::query("UPDATE indexers SET url='https://other.example/api' WHERE id=1")
            .execute(&db)
            .await
            .unwrap();
        assert!(
            episodes_for_source(&db, source("https://proxy.example/new"), 9601)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            episodes_for_source(&db, source("https://proxy.example/old"), 9601)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn automatic_gate_uses_source_identity_before_the_requested_slot() {
        let db = in_memory_pool().await;
        fixture(&db).await;
        let detail = serde_json::from_value(serde_json::json!({
            "id":9601,"title_romaji":"Show","title_english":"Show","title_native":"",
            "cover_url":"","banner_url":"","format":"TV","status":"FINISHED","status_display":"Finished",
            "episodes":2,"season":"","description":"","genres":[],"score_is_ten_point":false,
            "score_class":"","synonyms":[],"streaming_episodes":[],"relations":[]
        })).unwrap();
        let candidate = crate::services::indexers::Release {
            indexer_id: 1,
            indexer_priority: 1,
            indexer_name: "Example".into(),
            title: "Show - 00".into(),
            guid: "release-123".into(),
            link: "https://proxy.example/new".into(),
            magnet: String::new(),
            publish_date: 0,
            size_bytes: 1,
            seeders: 1,
            leechers: 0,
            info_hash: String::new(),
            categories: vec![5070],
            download_volume_factor: None,
            upload_volume_factor: None,
            extra: Default::default(),
        }
        .into_search_result();
        use crate::services::{
            auto_search::SearchTarget, release_numbering::filter_automatic_candidates,
        };
        let accepted = filter_automatic_candidates(
            &db,
            &detail,
            999,
            &SearchTarget::Episode(1),
            vec![candidate.clone()],
        )
        .await;
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0].replay_episodes, Some(vec![1, 2]));
        assert!(accepted[0].release_mapping.is_none());
        let mut stale = accepted[0].clone();
        assert!(
            filter_automatic_candidates(
                &db,
                &detail,
                999,
                &SearchTarget::Episode(3),
                vec![candidate.clone()]
            )
            .await
            .is_empty()
        );
        let mut other = candidate;
        other.source_guid = "another-release".into();
        assert!(
            filter_automatic_candidates(&db, &detail, 999, &SearchTarget::Episode(1), vec![other])
                .await
                .is_empty()
        );
        sqlx::query("UPDATE grabbed_torrents SET library_migration_bridge=NULL")
            .execute(&db)
            .await
            .unwrap();
        stale.title = "Show - 01".into();
        assert!(
            filter_automatic_candidates(&db, &detail, 0, &SearchTarget::Episode(1), vec![stale])
                .await
                .is_empty(),
            "a removed reviewed decision must not fall back to title numbering"
        );
    }
}
