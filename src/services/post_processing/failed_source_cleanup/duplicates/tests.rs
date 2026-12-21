use super::*;
use crate::models::{grabbed_torrents, series};
use crate::services::{
    download_client::{AddOutcome, DownloadClient, DownloadFile, DownloadItem, SelectiveOutcome},
    post_processing::{
        rejected_source, retained_cleanup::identity, tests::client_cleanup::NzbgetCleanupFixture,
    },
};
use std::{fs, path::PathBuf, sync::Arc};

// Only read-only inventory calls are allowed. Even a verified duplicate
// must not delete NZBGet history or invoke a client-side file operation.
struct History([(String, PathBuf); 2]);

#[async_trait::async_trait]
impl DownloadClient for History {
    fn sonarr_impl_name(&self) -> &'static str {
        "Nzbget"
    }
    async fn check_retained_source(
        &self,
        source: &str,
        _: &str,
        job: Option<&str>,
    ) -> Result<(), String> {
        if self
            .0
            .iter()
            .any(|(hash, file)| Some(hash.as_str()) == job && file == Path::new(source))
        {
            return Ok(());
        }
        Err("Missing source owner".into())
    }
    async fn verify_completed_cleanup(&self, hash: &str, root: &str) -> Result<i64, String> {
        self.0
            .iter()
            .position(|(key, file)| key == hash && file.parent() == Some(Path::new(root)))
            .map(|index| 1 + index as i64)
            .ok_or("Missing completed job".into())
    }
    async fn test(&self) -> Result<String, String> {
        unreachable!()
    }
    async fn add_torrent(&self, _: &str, _: &str) -> Result<AddOutcome, String> {
        unreachable!()
    }
    async fn add_torrent_with_file_filter(
        &self,
        _: &str,
        _: &str,
        _: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
    ) -> Result<SelectiveOutcome, String> {
        unreachable!()
    }
    async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
        unreachable!()
    }
    async fn get_files(&self, _: &str) -> Result<Vec<DownloadFile>, String> {
        unreachable!()
    }
    async fn pause(&self, _: &str) -> Result<(), String> {
        unreachable!()
    }
    async fn resume(&self, _: &str) -> Result<(), String> {
        unreachable!()
    }
    async fn delete(&self, _: &str, _: bool) -> Result<(), String> {
        unreachable!()
    }
    async fn set_file_wanted(&self, _: &str, _: &[usize], _: bool) -> Result<(), String> {
        unreachable!()
    }
}

async fn setup(different: bool) -> (NzbgetCleanupFixture, PathBuf, PathBuf) {
    setup_named(different, None).await
}

async fn setup_named(
    different: bool,
    name: Option<&str>,
) -> (NzbgetCleanupFixture, PathBuf, PathBuf) {
    let (f, _, keeper) = super::super::tests::setup(false).await;
    let filename = name.unwrap_or(&keeper.relative_path);
    let db = &f.state.db;
    migrate(db).await.unwrap();
    let root = f.source.parent().unwrap().parent().unwrap().to_owned();
    let job = root.join("Second release");
    fs::create_dir(&job).unwrap();
    let source = job.join(filename);
    let mut bytes = fs::read(&f.source).unwrap();
    if different {
        *bytes.last_mut().unwrap() ^= 1;
    }
    fs::write(&source, bytes).unwrap();
    let hash = format!("nzbget-1-{}", "b".repeat(96));
    let grab_id =
        grabbed_torrents::record_grab(db, &hash, &keeper.release, keeper.series_id, &[1], false)
            .await
            .unwrap()
            .unwrap();
    sqlx::query("UPDATE grabbed_torrents SET download_client_id=1,grabbed_at=?,completed_seen_at=?,client_content_path=? WHERE id=?")
        .bind(&keeper.grabbed_at).bind(&keeper.completed_seen_at).bind(job.to_str()).bind(grab_id).execute(db).await.unwrap();
    let grab = grabbed_torrents::get_by_id(db, grab_id)
        .await
        .unwrap()
        .unwrap();
    let target = series::get_by_id(db, keeper.series_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        rejected_source::record(
            db,
            &grab,
            &keeper.completed_seen_at,
            job.to_str().unwrap(),
            filename,
            &identity(&source).await.unwrap(),
            &target,
            &[1],
            "Confirmed missing English subtitles"
        )
        .await
        .unwrap()
    );
    sqlx::query("UPDATE grabbed_torrents SET state='failed', failure_reason='requirements_rejected' WHERE id=?")
        .bind(grab_id).execute(db).await.unwrap();
    let history = History([(keeper.job_key, f.source.clone()), (hash, source.clone())]);
    *f.state.download_clients.write().await = Arc::new(crate::DownloadClientPool {
        clients: [(1, Arc::new(history) as Arc<dyn DownloadClient>)].into(),
        default_torrent_id: None,
        default_usenet_id: Some(1),
    });
    (f, root, source)
}

async fn expect(db: &SqlitePool, status: &str) {
    let row: (String, String) =
        sqlx::query_as("SELECT status,reason FROM failed_source_duplicates")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(row.0, status, "{}", row.1);
}

#[tokio::test]
async fn preview_then_apply_keeps_one_original_both_notes_and_library() {
    let (f, root, source) = setup(false).await;
    let db = &f.state.db;
    let old = identity(&f.source).await;
    let library = identity(&f.library_file).await;
    let notes = [f.source.with_extension("nfo"), source.with_extension("nfo")];
    for note in &notes {
        fs::write(note, "Release note").unwrap();
    }
    tick(&f.state, false, &root).await.unwrap();
    expect(db, "preview").await;
    let note = concat!(
        "SELECT (",
        include_str!("notes.sql"),
        ") FROM failed_source_checks c"
    );
    let comparisons = || async {
        sqlx::query_scalar::<_, Option<String>>(note)
            .fetch_all(db)
            .await
            .unwrap()
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
    };
    let messages = comparisons().await;
    assert_eq!(messages.len(), 1);
    assert!(messages[0].contains("Byte-identical"));
    sqlx::query("UPDATE grabbed_torrents SET state='imported' WHERE id=?")
        .bind(f.grab_id)
        .execute(db)
        .await
        .unwrap();
    assert!(comparisons().await.is_empty());
    sqlx::query("UPDATE grabbed_torrents SET state='failed' WHERE id=?")
        .bind(f.grab_id)
        .execute(db)
        .await
        .unwrap();
    assert!(source.is_file());
    tick(&f.state, true, &root).await.unwrap();
    expect(db, "removed").await;
    assert!(comparisons().await.is_empty());
    tick(&f.state, true, &root).await.unwrap();
    assert!(!source.exists());
    for note in &notes {
        assert_eq!(fs::read_to_string(note).unwrap(), "Release note");
    }
    assert_eq!(identity(&f.source).await, old);
    assert_eq!(identity(&f.library_file).await, library);
    let activity:Vec<i64>=sqlx::query_scalar("SELECT detail->>'$.survivor_grab' FROM library_activity WHERE action='Failed download source cleaned'")
        .fetch_all(db).await.unwrap();
    assert_eq!(activity, [f.grab_id]);
}

#[tokio::test]
async fn edition_labels_are_harmless_only_for_byte_identical_copies_of_the_same_episode() {
    for (name, different, expected) in [
        (
            "Example Anime S01E01 UNCENSORED SUBFRENCH 1080p.mkv",
            false,
            "removed",
        ),
        (
            "Example.Anime.S01E01.episode.1.720p.UNCENSORED.OV.mkv",
            false,
            "removed",
        ),
        (
            "Example Anime S01E01 UNCENSORED SUBFRENCH 1080p.mkv",
            true,
            "different",
        ),
        (
            "Example Anime S02E01 UNCENSORED SUBFRENCH 1080p.mkv",
            false,
            "held",
        ),
        (
            "Example Anime S01E02 UNCENSORED SUBFRENCH 1080p.mkv",
            false,
            "held",
        ),
    ] {
        let (f, root, source) = setup_named(different, Some(name)).await;
        let note = source.with_extension("nfo");
        fs::write(&note, "Release note").unwrap();
        let original = identity(&f.source).await;
        let library = identity(&f.library_file).await;
        tick(&f.state, true, &root).await.unwrap();
        expect(&f.state.db, expected).await;
        assert_eq!(source.is_file(), expected != "removed");
        assert_eq!(fs::read_to_string(note).unwrap(), "Release note");
        assert_eq!(identity(&f.source).await, original);
        assert_eq!(identity(&f.library_file).await, library);
    }
}

#[tokio::test]
async fn same_size_is_not_proof_and_a_hold_yields_the_queue() {
    let (f, root, source) = setup(true).await;
    tick(&f.state, true, &root).await.unwrap();
    let db = &f.state.db;
    expect(db, "different").await;
    sqlx::query("UPDATE failed_source_duplicates SET next_check=0")
        .execute(db)
        .await
        .unwrap();
    let due: Option<(i64, i64)> = sqlx::query_as(include_str!("pairs.sql"))
        .bind(true)
        .fetch_optional(db)
        .await
        .unwrap();
    assert!(due.is_none());
    assert!(source.is_file() && f.source.is_file());
}

#[tokio::test]
async fn apply_rechecks_both_identities_route_and_competing_downloads() {
    for case in [
        "keeper",
        "candidate",
        "route",
        "hardlink",
        "other job",
        "review",
        "partial import",
        "tampered",
        "fingerprint",
        "sidecar",
    ] {
        let (f, root, source) = setup(false).await;
        tick(&f.state, false, &root).await.unwrap();
        let db = &f.state.db;
        expect(db, "preview").await;
        match case {
            "keeper" | "candidate" => {
                let file = if case == "keeper" { &f.source } else { &source };
                let tmp = root.join("swap");
                fs::copy(file, &tmp).unwrap();
                fs::rename(&tmp, file).unwrap();
            }
            "route" => {
                sqlx::query("UPDATE download_clients SET updated_at=unixepoch()+100000000,cleanup_saved_at=NULL,cleanup_route_since=NULL")
                .execute(db).await.unwrap();
            }
            "hardlink" => fs::hard_link(&source, root.join("link")).unwrap(),
            "other job" => {
                sqlx::query("INSERT INTO grabbed_torrents(hash,torrent_name,series_id,client_content_path)
                SELECT 'other','Other',series_id,client_content_path FROM grabbed_torrents WHERE id=?")
                .bind(f.grab_id).execute(db).await.unwrap();
            }
            "review" => {
                sqlx::query("INSERT INTO episode_edition_reviews(grab_id,grabbed_at,series_id,provider_id,episode,
                    source_root,source_path,source_identity,current_path,current_identity,reason)
                    SELECT g.id,g.grabbed_at,g.series_id,s.anilist_id,1,g.client_content_path,'old','a','current','b','wait'
                    FROM grabbed_torrents g JOIN series s ON s.id=g.series_id WHERE g.id=?")
                    .bind(f.grab_id).execute(db).await.unwrap();
            }
            "partial import" => {
                sqlx::query("UPDATE grabbed_torrents SET imported_episode_coverage=json_object(series_id||'',json_array(1)) WHERE id=?")
                    .bind(f.grab_id).execute(db).await.unwrap();
            }
            "fingerprint" => {
                sqlx::query("INSERT INTO failed_source_fingerprints(rejection_id,binding,identity,stamp,digest)
                      SELECT id,operation_key,detail->>'$.source_identity','stamp',zeroblob(32) FROM library_activity
                      WHERE action='Download file rejected' AND grab_id=?")
                    .bind(f.grab_id).execute(db).await.unwrap();
            }
            "tampered" => {
                let stamp = fs::metadata(&source).unwrap().modified().unwrap();
                let mut bytes = fs::read(&source).unwrap();
                *bytes.last_mut().unwrap() ^= 1;
                fs::write(&source, bytes).unwrap();
                fs::File::open(&source)
                    .unwrap()
                    .set_modified(stamp)
                    .unwrap();
            }
            _ => fs::write(f.source.with_extension("srt"), "test").unwrap(),
        }
        tick(&f.state, true, &root).await.unwrap();
        // The tampered file retains its old identity but fails the full
        // comparison. The other cases are still potentially transient.
        expect(
            db,
            if case == "tampered" {
                "different"
            } else {
                "held"
            },
        )
        .await;
        assert!(source.is_file() && f.source.is_file());
    }
}

#[tokio::test]
async fn interrupted_journal_holds_both_receipts_across_restart() {
    let (f, root, source) = setup(false).await;
    let db = &f.state.db;
    sqlx::query("CREATE TRIGGER broken_receipt BEFORE INSERT ON library_activity
        WHEN NEW.action='Failed download source cleaned' BEGIN SELECT RAISE(ABORT,'disk error'); END")
        .execute(db).await.unwrap();
    tick(&f.state, true, &root).await.unwrap();
    expect(db, "interrupted").await;
    assert!(!source.exists() && f.source.is_file());
    migrate(db).await.unwrap();
    tick(&f.state, true, &root).await.unwrap();
    expect(db, "interrupted").await;
    let held: (String, String) = sqlx::query_as(
        "SELECT c.status,c.stage FROM failed_source_checks c
        JOIN failed_source_duplicates d ON d.rejection_id=c.rejection_id",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(held.0, "interrupted");
    assert!(Path::new(&held.1).starts_with(&root));
    let mut db = db.acquire().await.unwrap();
    let keeper:(i64,String,String)=sqlx::query_as("SELECT id,operation_key,detail FROM library_activity WHERE action='Download file rejected' AND grab_id=?")
        .bind(f.grab_id).fetch_one(&mut *db).await.unwrap();
    let r = Rejection::parse(&keeper.1, &keeper.2).unwrap();
    assert!(
        super::super::replacement(&mut db, keeper.0, &r)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn changed_survivor_attempt_after_claim_stops_before_unlink() {
    let (f, root, source) = setup(false).await;
    let db = &f.state.db;
    sqlx::query(
        "CREATE TRIGGER changed_attempt AFTER UPDATE OF status ON failed_source_checks
         WHEN NEW.status='interrupted' BEGIN
           UPDATE grabbed_torrents SET completed_seen_at='2026-03-12 11:00:00'
           WHERE id=(SELECT a.grab_id FROM failed_source_duplicates d
                     JOIN library_activity a ON a.id=d.survivor_id
                     WHERE d.rejection_id=NEW.rejection_id AND d.status='interrupted');
         END",
    )
    .execute(db)
    .await
    .unwrap();
    tick(&f.state, true, &root).await.unwrap();
    expect(db, "interrupted").await;
    assert!(source.is_file() && f.source.is_file() && f.library_file.is_file());
    let cleaned: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM library_activity WHERE action='Failed download source cleaned')",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert!(!cleaned);
}

#[tokio::test]
async fn paused_processing_never_marks_a_pair_held_or_delays_reactivation() {
    let (f, root, source) = setup(false).await;
    let db = &f.state.db;
    sqlx::query("UPDATE config SET post_processing_enabled=0 WHERE id=1")
        .execute(db)
        .await
        .unwrap();
    tick(&f.state, true, &root).await.unwrap();
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM failed_source_duplicates")
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(rows, 0);
    assert!(source.is_file() && f.source.is_file());
    sqlx::query("UPDATE config SET post_processing_enabled=1 WHERE id=1")
        .execute(db)
        .await
        .unwrap();
    tick(&f.state, false, &root).await.unwrap();
    expect(db, "preview").await;
}

// Model two original NZBGet failures moved together, before fingerprint
// capture existed. Both current paths and all comparisons use real files.
async fn migrated_pair(different: bool) -> (NzbgetCleanupFixture, PathBuf, PathBuf) {
    use sha2::{Digest, Sha256};
    let (f, root, source) = setup_named(
        different,
        Some("Example.Anime.S01E01.episode.1.720p.UNCENSORED.OV.mkv"),
    )
    .await;
    let db = &f.state.db;
    let records: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id,detail FROM library_activity WHERE action='Download file rejected' ORDER BY id",
    )
    .fetch_all(db)
    .await
    .unwrap();
    assert_eq!(records.len(), 2);
    for (id, value) in records {
        let mut detail: serde_json::Value = serde_json::from_str(&value).unwrap();
        let path = Path::new(detail["source_root"].as_str().unwrap())
            .join(detail["relative_path"].as_str().unwrap());
        let mut old = identity(&path).await.unwrap();
        old.device = Some(old.device.unwrap() ^ 1);
        old.inode = Some(100 + id as u64);
        detail["source_identity"] = old.cache_key().into();
        let detail = detail.to_string();
        let key = format!(
            "download_file_rejected:{}",
            hex::encode(Sha256::digest(&detail))
        );
        sqlx::query("UPDATE library_activity SET operation_key=?,detail=? WHERE id=?")
            .bind(key)
            .bind(detail)
            .bind(id)
            .execute(db)
            .await
            .unwrap();
        sqlx::query(
            "INSERT OR REPLACE INTO media_probe_cache(path,mtime,size,identity,probe_json,cached_at)
            SELECT ?,0,?,?,json_object('streams',json_array(json_object('codec_type','video','height',720))),occurred_at
            FROM library_activity WHERE id=?",
        )
        .bind(path.to_str())
        .bind(old.size as i64)
        .bind(old.cache_key())
        .bind(id)
        .execute(db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO library_activity(operation_key,action,title,reason,detail,grab_id,series_id,provider_id,note)
             SELECT 'failed:'||g.id||':'||g.grabbed_at||':'||?1,'Failed',a.title,?1,g.torrent_name,g.id,a.series_id,a.provider_id,''
             FROM library_activity a JOIN grabbed_torrents g ON g.id=a.grab_id WHERE a.id=?2")
            .bind(grabbed_torrents::REQUIREMENTS_FAILURE).bind(id).execute(db).await.unwrap();
    }
    (f, root, source)
}

#[tokio::test]
async fn retries_a_migrated_pair_without_fabricating_a_transfer_receipt() {
    let (f, root, source) = migrated_pair(false).await;
    let db = &f.state.db;
    let library = identity(&f.library_file).await;
    let keeper = identity(&f.source).await.unwrap();
    let duplicate = identity(&source).await.unwrap();
    sqlx::query("INSERT INTO failed_source_duplicates
        SELECT max(rejection_id),min(rejection_id),'held','Original identity changed',0 FROM failed_source_checks")
        .execute(db).await.unwrap();
    run(&f.state, true, &root, false).await.unwrap();
    expect(db, "held").await;
    assert!(source.is_file() && f.source.is_file());
    sqlx::query("UPDATE failed_source_duplicates SET next_check=0")
        .execute(db)
        .await
        .unwrap();
    run(&f.state, false, &root, true).await.unwrap();
    expect(db, "preview").await;
    assert!(source.is_file() && f.source.is_file());
    run(&f.state, true, &root, true).await.unwrap();
    expect(db, "removed").await;
    assert!(!source.exists());
    assert_eq!(identity(&f.source).await, Some(keeper.clone()));
    assert_eq!(identity(&f.library_file).await, library);
    let event: String = sqlx::query_scalar(
        "SELECT detail FROM library_activity WHERE action='Failed download source cleaned'",
    )
    .fetch_one(db)
    .await
    .unwrap();
    let receipt: serde_json::Value = serde_json::from_str(&event).unwrap();
    assert_eq!(receipt["compared_after_move"], true);
    assert_eq!(receipt["current_source_identity"], duplicate.cache_key());
    assert_eq!(receipt["current_survivor_identity"], keeper.cache_key());
    assert_ne!(
        receipt["source_identity"],
        receipt["current_source_identity"]
    );
    let done: bool = sqlx::query_scalar("SELECT EXISTS(
        SELECT 1 FROM failed_source_duplicates d
        JOIN failed_source_checks c ON c.rejection_id=d.rejection_id
        JOIN failed_source_checks k ON k.rejection_id=d.survivor_id
        WHERE d.status='removed' AND c.status='removed' AND k.status NOT IN ('removed','interrupted'))
        AND NOT EXISTS(SELECT 1 FROM failed_source_fingerprints)")
        .fetch_one(db).await.unwrap();
    assert!(done);
}

#[tokio::test]
async fn matching_size_after_a_move_still_needs_both_original_attempts_and_fresh_identical_bytes() {
    for case in [
        "bytes",
        "probe",
        "empty probe",
        "failure",
        "mtime",
        "fingerprint",
        "during claim",
    ] {
        let (f, root, source) = migrated_pair(case == "bytes").await;
        let db = &f.state.db;
        match case {
            "bytes" => (),
            "probe" => {
                sqlx::query("UPDATE media_probe_cache SET cached_at='2000-01-01' WHERE path=?")
                    .bind(f.source.to_str())
                    .execute(db)
                    .await
                    .unwrap();
            }
            "empty probe" => {
                sqlx::query("UPDATE media_probe_cache SET probe_json='{}'")
                    .execute(db)
                    .await
                    .unwrap();
            }
            "failure" => {
                sqlx::query("UPDATE library_activity SET detail='reused' WHERE action='Failed'")
                    .execute(db)
                    .await
                    .unwrap();
            }
            "mtime" => fs::File::open(&source)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH)
                .unwrap(),
            "fingerprint" => {
                sqlx::query("INSERT INTO failed_source_fingerprints(rejection_id,binding,identity,stamp,digest)
                    SELECT id,operation_key,detail->>'$.source_identity','stamp',zeroblob(32) FROM library_activity
                    WHERE action='Download file rejected' AND grab_id=?")
                    .bind(f.grab_id).execute(db).await.unwrap();
            }
            _ => {
                sqlx::query(
                    "CREATE TRIGGER lose_evidence AFTER UPDATE OF status ON failed_source_checks
                    WHEN NEW.status='interrupted' BEGIN DELETE FROM media_probe_cache; END",
                )
                .execute(db)
                .await
                .unwrap();
            }
        }
        run(&f.state, true, &root, true).await.unwrap();
        expect(
            db,
            match case {
                "bytes" => "different",
                "during claim" => "interrupted",
                _ => "held",
            },
        )
        .await;
        assert!(source.is_file() && f.source.is_file() && f.library_file.is_file());
    }
}
