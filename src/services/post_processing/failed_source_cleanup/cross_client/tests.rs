use super::super::{
    Mode,
    extra::exercise_mode,
    tests::{Variant, other_encode, setup_files},
};
use super::*;
use crate::{
    models::{library_activity, seed_policy},
    services::{
        download_client::{DownloadClient, nzbget::NzbgetClient, qbittorrent::QbitClient},
        post_processing::{
            failed_source_cleanup::{extra::exercise, tests::setup},
            retained_cleanup::identity,
            tests::client_cleanup::NzbgetCleanupFixture,
        },
    },
};
use std::{fs, path::PathBuf, sync::Arc};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_partial_json, method, path},
};

struct Fixture {
    f: NzbgetCleanupFixture,
    server: MockServer,
    id: i64,
    source: PathBuf,
    root: PathBuf,
    completed: PathBuf,
}

impl Fixture {
    async fn save_fingerprints(&self) {
        let db = &self.f.state.db;
        let pair = load(&mut db.acquire().await.unwrap(), self.id, &self.root)
            .await
            .unwrap();
        let id = pair.plan.evidence["rejection_id"].as_i64().unwrap();
        let keep = &pair.rejection;
        let file = super::super::replacement(&mut db.acquire().await.unwrap(), id, keep)
            .await
            .unwrap();
        let cfg = config::get_config(db).await.unwrap().unwrap();
        let _ = transfer::verify(db, id, keep, &file, Path::new(&cfg.media_root))
            .await
            .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM failed_source_fingerprints")
                .fetch_one(db)
                .await
                .unwrap(),
            2
        );
    }

    async fn run(&self, apply: bool) -> Result<String, String> {
        exercise(
            &self.f.state,
            self.id,
            &self.root,
            &self.completed,
            apply,
            false,
        )
        .await
    }
}

async fn fixture(different: bool) -> Fixture {
    build_fixture(different, None).await
}

async fn build_fixture(different: bool, variant: Option<Variant>) -> Fixture {
    let (f, rejection_id, keep) = if let Some(v) = variant {
        setup_files(true, |f| other_encode(f, v)).await
    } else {
        setup(false).await
    };
    let db = &f.state.db;
    if variant.is_some() {
        media_info::inspect(db, &f.source).await.unwrap();
    }
    let completed = f.source.parent().unwrap().parent().unwrap().to_path_buf();
    let root = completed.parent().unwrap().join("torrents");
    fs::create_dir(&root).unwrap();
    // Different names, identical data. Neither resembles the library copy.
    let name = "Example Anime S01E01 1080p.mkv";
    let source = root.join(name);
    let mut bytes = fs::read(&f.source).unwrap();
    if different {
        bytes[0] ^= 1;
    }
    fs::write(&source, &bytes).unwrap();
    let identity = identity(&source).await.unwrap();
    let server = MockServer::start().await;
    let hash = "a".repeat(40);
    let release = "[Other] Example Anime 01";
    let reason = "Import state: failed. requirements_rejected";
    sqlx::query(
        "INSERT INTO download_clients(id,name,kind,url,label,updated_at,remove_completed)
                 VALUES(2,'torrent','qbittorrent',?,'example',1,0)",
    )
    .bind(server.uri())
    .execute(db)
    .await
    .unwrap();
    let id = sqlx::query("INSERT INTO grabbed_torrents(series_id,state,hash,torrent_name,
        client_content_path,grabbed_at,completed_seen_at,download_client_id,verification,episode_numbers,
        failure_reason,imported_episode_coverage)
        VALUES(?,'failed',?,?,?,?,?,2,'verified','[1]','requirements_rejected','{}')")
        .bind(keep.series_id).bind(&hash).bind(release).bind(source.to_str())
        .bind(&keep.grabbed_at).bind(&keep.completed_seen_at).execute(db).await.unwrap().last_insert_rowid();
    sqlx::query("UPDATE failed_source_checks SET status='held' WHERE rejection_id=?")
        .bind(rejection_id)
        .execute(db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO media_probe_cache(path,mtime,size,identity,probe_json,cached_at)
        SELECT ?,0,size,?,probe_json,? FROM media_probe_cache WHERE path=?",
    )
    .bind(source.to_str())
    .bind(identity.cache_key())
    .bind(&keep.completed_seen_at)
    .bind(f.source.to_str())
    .execute(db)
    .await
    .unwrap();
    let mut event = library_activity::Event::new(
        format!(
            "verification:{id}:{}:{}:{}",
            keep.grabbed_at, keep.completed_seen_at, keep.series_id
        ),
        "Failed",
        Some(keep.series_id),
        release,
        REQUIREMENTS_FAILURE,
    );
    event.grab_id = Some(id);
    event.provider_id = Some(keep.provider_id);
    event.detail =
        json!({"release":release,"completed_at":keep.completed_seen_at,"checks":{"1":"subtitles"}})
            .to_string();
    library_activity::try_append(db, event).await.unwrap();
    let snapshot = json!({
        "owner":{"id":id,"series_id":keep.series_id,"grabbed_at":keep.grabbed_at,
            "state":"failed","failure_reason":"requirements_rejected","download_client_id":2,
            "verification":"verified","imported_at":null,"import_mode":null,
            "imported_source_paths":null,"imported_episode_coverage":"{}"},
        "item":{"name":release,"size":identity.size,"hash":hash,
            "content_path":source,"save_path":root,"category":"example"},
        "files":[{"name":name,"size":identity.size,"progress":1.0,"wanted":true}]
    })
    .to_string();
    seed_policy::save(
        db,
        &seed_policy::Review {
            client_id: 2,
            hash: hash.clone(),
            name: release.into(),
            verdict: "Rejected".into(),
            reason: reason.into(),
            control: "Removal requested".into(),
            checked_at: String::new(),
        },
    )
    .await
    .unwrap();
    seed_policy::request_retirement(db, 2, &hash, id, &keep.grabbed_at, reason, &snapshot)
        .await
        .unwrap();
    seed_policy::finish_retirement(db, &seed_policy::retirements(db).await.unwrap()[0])
        .await
        .unwrap();

    if variant.is_some() {
        later_placement(db).await;
    }
    let completed_job = json!({"NZBID":11,"NZBName":keep.release,"Kind":"NZB","Category":"anime",
        "DupeKey":keep.job_key,"Status":"SUCCESS/PAR","DeleteStatus":"NONE",
        "ParStatus":"SUCCESS","UnpackStatus":"NONE","DestDir":keep.source_root});
    for (name, result) in [
        ("history", json!([completed_job])),
        ("listgroups", json!([])),
    ] {
        Mock::given(body_partial_json(json!({"method":name})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"result":result})))
            .mount(&server)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/api/v2/auth/login"))
        .respond_with(ResponseTemplate::new(200).set_body_string("Ok."))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    let nzb = NzbgetClient::new(
        1,
        &server.uri(),
        "",
        "",
        "anime",
        completed.to_str().unwrap(),
    );
    let qbit = QbitClient::new(&server.uri(), "", "", "example");
    *f.state.download_clients.write().await = Arc::new(crate::DownloadClientPool {
        clients: [
            (1, Arc::new(nzb) as Arc<dyn DownloadClient>),
            (2, Arc::new(qbit)),
        ]
        .into(),
        default_torrent_id: Some(2),
        default_usenet_id: Some(1),
    });
    Fixture {
        f,
        server,
        id,
        source,
        root,
        completed,
    }
}

#[tokio::test]
async fn preview_and_apply_only_remove_the_retired_copy() {
    let t = fixture(false).await;
    let db = &t.f.state.db;
    let keeper = identity(&t.f.source).await.unwrap();
    let library = identity(&t.f.library_file).await.unwrap();
    assert_eq!(t.run(false).await.unwrap(), "preview");
    assert!(t.source.is_file());
    assert_eq!(t.cut(Mode::Apply).await.unwrap(), "removed");
    assert!(!t.source.exists());
    assert_eq!(identity(&t.f.source).await, Some(keeper));
    assert_eq!(identity(&t.f.library_file).await, Some(library));
    assert_eq!(seed_policy::retirements(db).await.unwrap().len(), 1);
    let saved: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM grabbed_torrents WHERE state='failed'),
         (SELECT count(*) FROM failed_source_checks WHERE status='held'),
         (SELECT count(*) FROM library_activity WHERE action='Failed download source cleaned')",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(saved, (2, 1, 1));
    for request in t.server.received_requests().await.unwrap() {
        match request.url.path() {
            "/jsonrpc" => {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                assert!(matches!(
                    body["method"].as_str(),
                    Some("history" | "listgroups")
                ));
            }
            "/api/v2/auth/login" | "/api/v2/torrents/info" => {}
            path => panic!("Unexpected native action: {path}"),
        }
    }
}

#[tokio::test]
async fn installed_fingerprint_does_not_hide_an_identical_download() {
    let t = fixture(false).await;
    t.save_fingerprints().await;
    let keeper = identity(&t.f.source).await.unwrap();
    let library = identity(&t.f.library_file).await.unwrap();
    assert_eq!(t.run(false).await.unwrap(), "preview");
    assert!(t.source.is_file());
    assert_eq!(t.run(true).await.unwrap(), "removed");
    assert!(!t.source.exists());
    assert_eq!(identity(&t.f.source).await.unwrap(), keeper);
    assert_eq!(identity(&t.f.library_file).await.unwrap(), library);
}

#[tokio::test]
async fn conflicting_or_changed_fingerprint_roles_keep_both_downloads() {
    let t = fixture(false).await;
    t.save_fingerprints().await;
    let plan = inspect(&t.f.state, t.id, &t.root, &t.completed)
        .await
        .unwrap();
    let mut db = t.f.state.db.acquire().await.unwrap();
    confirm(&mut db, &plan).await.unwrap();
    for sql in [
        "DELETE FROM failed_source_fingerprints WHERE binding LIKE 'download_file_rejected:%'",
        "UPDATE failed_source_fingerprints SET identity='wrong' WHERE binding LIKE 'download_file_rejected:%'",
        "UPDATE failed_source_fingerprints SET binding=lower(hex(zeroblob(32))) WHERE length(binding)=64",
        "UPDATE failed_source_fingerprints SET identity='wrong' WHERE length(binding)=64",
        "UPDATE library_activity SET detail=json_set(detail,'$.changed',1) WHERE action='Imported'",
        "INSERT INTO failed_source_fingerprints SELECT rejection_id,'unknown',identity,stamp,digest
         FROM failed_source_fingerprints WHERE length(binding)=64",
    ] {
        sqlx::query("SAVEPOINT change")
            .execute(&mut *db)
            .await
            .unwrap();
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&mut *db)
            .await
            .unwrap();
        assert!(load(&mut db, t.id, &t.root).await.is_err(), "{sql}");
        sqlx::query("ROLLBACK TO change")
            .execute(&mut *db)
            .await
            .unwrap();
        sqlx::query("RELEASE change")
            .execute(&mut *db)
            .await
            .unwrap();
    }
    sqlx::query(
        "UPDATE failed_source_fingerprints SET digest=zeroblob(32) WHERE length(binding)=64",
    )
    .execute(&mut *db)
    .await
    .unwrap();
    assert!(confirm(&mut db, &plan).await.is_err());
    sqlx::query("UPDATE failed_source_fingerprints SET digest=zeroblob(32) WHERE binding LIKE 'download_file_rejected:%'")
        .execute(&mut *db).await.unwrap();
    drop(db);
    let reason = t.run(true).await.unwrap_err();
    assert!(reason.contains("disagrees with current bytes"), "{reason}");
    assert!(t.source.is_file() && t.f.source.is_file() && t.f.library_file.is_file());
}

#[tokio::test]
async fn a_conflicting_fingerprint_cannot_hide_a_second_possible_keeper() {
    let t = fixture(false).await;
    let db = &t.f.state.db;
    let other = sqlx::query(
        "INSERT INTO library_activity(operation_key,occurred_at,action,series_id,provider_id,grab_id,title,reason,detail,note)
         SELECT 'conflicting',occurred_at,action,series_id,provider_id,grab_id,title,reason,detail,note
         FROM library_activity WHERE action='Download file rejected'",
    ).execute(db).await.unwrap().last_insert_rowid();
    sqlx::query("INSERT INTO failed_source_checks(rejection_id,status) VALUES(?,'held')")
        .bind(other)
        .execute(db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO failed_source_fingerprints VALUES(?,'unknown','wrong','',zeroblob(32))",
    )
    .bind(other)
    .execute(db)
    .await
    .unwrap();
    let reason = t.run(true).await.unwrap_err();
    assert!(reason.contains("Expected one independent"), "{reason}");
    assert!(t.source.is_file() && t.f.source.is_file());
}

#[tokio::test]
async fn same_size_is_only_a_shortlist() {
    let t = fixture(true).await;
    let reason = t.run(true).await.unwrap_err();
    assert!(reason.contains("different file contents"), "{reason}");
    assert!(t.source.is_file() && t.f.source.is_file());
}

#[tokio::test]
async fn changed_owners_missing_inspections_and_companions_are_held() {
    let t = fixture(false).await;
    let plan = inspect(&t.f.state, t.id, &t.root, &t.completed)
        .await
        .unwrap();
    let mut db = t.f.state.db.acquire().await.unwrap();
    confirm(&mut db, &plan).await.unwrap();
    for sql in [
        "UPDATE torrent_seed_reviews SET verdict='Accepted'",
        "UPDATE torrent_seed_reviews SET unblocked_at=CURRENT_TIMESTAMP",
        "UPDATE torrent_seed_reviews SET retirement_attempt='other'",
        "UPDATE grabbed_torrents SET verification='misgrab' WHERE download_client_id=2",
        "UPDATE grabbed_torrents SET client_removed_at=NULL WHERE download_client_id=2",
        "UPDATE grabbed_torrents SET is_batch=1 WHERE download_client_id=2",
        "UPDATE grabbed_torrents SET imported_source_paths='[]' WHERE download_client_id=2",
        "UPDATE download_clients SET updated_at=unixepoch() WHERE id=2",
        "UPDATE library_activity SET detail='{}' WHERE action='Source retired'",
        "UPDATE library_activity SET detail='{}' WHERE action='Failed'",
        "UPDATE failed_source_checks SET status='interrupted'",
        "UPDATE failed_source_checks SET stage='claimed'",
        "INSERT INTO download_residue(kind,grab,attempt,keeper,status)
         SELECT 'test',12345,'other',grab_id,'interrupted' FROM library_activity WHERE action='Download file rejected'",
        "INSERT INTO download_residue(kind,grab,attempt,keeper,status)
         SELECT 'other kind',g.id,g.grabbed_at,a.grab_id,'interrupted' FROM library_activity a
         JOIN grabbed_torrents g ON g.download_client_id=2 WHERE a.action='Download file rejected'",
        "UPDATE media_probe_cache SET cached_at='2000-01-01'",
        "UPDATE media_probe_cache SET probe_json='{}'",
        "INSERT INTO pending_grabs(preview_id,info_hash,created_at,heartbeat_at) SELECT 'a',hash,1,1 FROM torrent_seed_reviews",
        "INSERT INTO grabbed_torrents(series_id,client_content_path) SELECT series_id,client_content_path FROM grabbed_torrents WHERE download_client_id=2",
    ] {
        sqlx::query("SAVEPOINT change")
            .execute(&mut *db)
            .await
            .unwrap();
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&mut *db)
            .await
            .unwrap();
        assert!(confirm(&mut db, &plan).await.is_err(), "{sql}");
        sqlx::query("ROLLBACK TO change")
            .execute(&mut *db)
            .await
            .unwrap();
        sqlx::query("RELEASE change")
            .execute(&mut *db)
            .await
            .unwrap();
    }
    fs::write(t.source.with_extension("en.srt"), "subtitle").unwrap();
    assert!(confirm(&mut db, &plan).await.is_err());
    assert!(t.source.is_file() && t.f.source.is_file());
}

#[tokio::test]
async fn incomplete_or_nested_retirement_manifest_cannot_identify_a_source() {
    let t = fixture(false).await;
    let mut db = t.f.state.db.acquire().await.unwrap();
    let snapshot: String =
        sqlx::query_scalar("SELECT retirement_snapshot FROM torrent_seed_reviews")
            .fetch_one(&mut *db)
            .await
            .unwrap();
    for (field, change) in [
        ("/owner/download_client_id", json!(1)),
        ("/owner/series_id", json!(-1)),
        ("/item/save_path", json!(t.completed)),
        ("/item/hash", json!("b".repeat(40))),
        ("/item/size", json!(1)),
        (
            "/files/0/name",
            json!("nested/Example Anime S01E01 1080p.mkv"),
        ),
        ("/files/0/wanted", json!(false)),
        ("/files/0/progress", json!(0.9)),
        ("/files/0/size", json!(1)),
        ("/files", json!([{}, {}])),
    ] {
        let mut edited: Value = serde_json::from_str(&snapshot).unwrap();
        *edited.pointer_mut(field).unwrap() = change;
        sqlx::query("UPDATE torrent_seed_reviews SET retirement_snapshot=?")
            .bind(edited.to_string())
            .execute(&mut *db)
            .await
            .unwrap();
        sqlx::query("UPDATE library_activity SET detail=? WHERE action='Source retired'")
            .bind(edited.to_string())
            .execute(&mut *db)
            .await
            .unwrap();
        assert!(load(&mut db, t.id, &t.root).await.is_err(), "{field}");
    }
}

impl Fixture {
    async fn cut(&self, mode: Mode) -> Result<String, String> {
        exercise_mode(
            &self.f.state,
            self.id,
            &self.root,
            &self.completed,
            true,
            false,
            mode,
        )
        .await
    }
}

#[tokio::test]
async fn retired_cut_requires_opt_in_and_only_removes_rejected_source() {
    if !super::super::preservation::fixture::tools_available() {
        return;
    }
    let t = build_fixture(false, Some(Variant::Standard)).await;
    let db = &t.f.state.db;
    let seed = t.root.join("protected.mkv");
    fs::hard_link(&t.f.library_file, &seed).unwrap();
    let before = fs::read(&seed).unwrap();
    assert!(t.cut(Mode::Off).await.is_err());
    sqlx::query("UPDATE download_residue SET due=0")
        .execute(db)
        .await
        .unwrap();
    assert_eq!(t.cut(Mode::Preview).await.unwrap(), "preview");
    assert!(t.source.is_file());
    // An enabled duplicate sweep must not spin on preview-only video checks.
    sqlx::query("UPDATE download_residue SET checked=42")
        .execute(db)
        .await
        .unwrap();
    assert_eq!(t.cut(Mode::Preview).await.unwrap(), "preview");
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT checked FROM download_residue")
            .fetch_one(db)
            .await
            .unwrap(),
        42
    );
    assert_eq!(t.cut(Mode::Apply).await.unwrap(), "removed");
    assert!(!t.source.exists());
    assert_eq!(fs::read(&seed).unwrap(), before);
    assert_eq!(fs::read(&t.f.library_file).unwrap(), before);
    assert!(t.f.source.is_file());
    assert_eq!(sqlx::query_scalar::<_,i64>("SELECT detail->>'$.files.comparison.cut.frames' FROM library_activity WHERE action='Failed download source cleaned'").fetch_one(db).await.unwrap(),50);
}

#[tokio::test]
async fn retired_cut_holds_an_edit_with_the_same_duration() {
    if !super::super::preservation::fixture::tools_available() {
        return;
    }
    let t = build_fixture(false, Some(Variant::Edit)).await;
    let reason = t.cut(Mode::Apply).await.unwrap_err();
    assert!(reason.contains("frame 38"), "{reason}");
    assert!(t.source.is_file() && t.f.library_file.is_file());
}

#[tokio::test]
async fn retired_cut_rechecks_ownership_policy_and_native_inventory() {
    if !super::super::preservation::fixture::tools_available() {
        return;
    }
    let t = build_fixture(false, Some(Variant::Standard)).await;
    let state = &t.f.state;
    let (plan, _) = installed::inspect(state, t.id, &t.root)
        .await
        .unwrap()
        .unwrap();
    let mut conn = state.db.acquire().await.unwrap();
    installed::confirm(state, &mut conn, &plan).await.unwrap();
    for sql in [
        "UPDATE episode_quality_tags SET needs_review=1",
        "UPDATE library_activity SET detail=json_set(detail,'$.episodes',json('[2]')) WHERE action='Imported'",
        "UPDATE failed_source_checks SET status='held'",
        "UPDATE torrent_seed_reviews SET unblocked_at=CURRENT_TIMESTAMP",
    ] {
        sqlx::query("SAVEPOINT change")
            .execute(&mut *conn)
            .await
            .unwrap();
        sqlx::query(sql).execute(&mut *conn).await.unwrap();
        assert!(
            installed::confirm(state, &mut conn, &plan).await.is_err(),
            "{sql}"
        );
        sqlx::raw_sql("ROLLBACK TO change; RELEASE change;")
            .execute(&mut *conn)
            .await
            .unwrap();
    }
    drop(conn);
    sqlx::query("UPDATE config SET target_resolution='2160'")
        .execute(&state.db)
        .await
        .unwrap();
    assert!(
        installed::confirm(state, &mut state.db.acquire().await.unwrap(), &plan)
            .await
            .is_err()
    );
    sqlx::query("UPDATE config SET target_resolution='1080'")
        .execute(&state.db)
        .await
        .unwrap();
    Mock::given(method("GET")).and(path("/api/v2/torrents/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"hash":"a".repeat(40),"save_path":t.root,"content_path":t.source,"name":"returned"}])))
        .with_priority(1).mount(&t.server).await;
    assert!(installed::native(state, &plan).await.is_err());
    assert!(t.source.is_file() && t.f.library_file.is_file());
}

#[tokio::test]
async fn retired_cut_unknown_audio_alone_is_not_a_confirmed_rejection() {
    let t = fixture(false).await;
    let db = &t.f.state.db;
    later_placement(db).await;
    sqlx::query("UPDATE media_probe_cache SET probe_json=json_remove(probe_json,'$.streams[1].tags.language');").execute(db).await.unwrap();
    let reason = t.cut(Mode::Apply).await.unwrap_err();
    assert!(reason.contains("no confirmed minimum failure"), "{reason}");
    assert!(t.source.is_file() && t.f.library_file.is_file());
}

async fn later_placement(db: &SqlitePool) {
    sqlx::raw_sql("UPDATE library_activity SET occurred_at='2026-03-10 11:00:00' WHERE action='Failed';
           UPDATE grabbed_torrents SET imported_episode_coverage=json_object(CAST(series_id AS TEXT),json('[1]')) WHERE state='imported';
           UPDATE library_activity SET detail=json_set(detail,'$.release','New release') WHERE action='Imported';
           UPDATE failed_source_checks SET status='removed';").execute(db).await.unwrap();
}

#[tokio::test]
async fn retired_cut_requires_the_failure_to_still_exist_after_retagging() {
    if !super::super::preservation::fixture::tools_available() {
        return;
    }
    let t = build_fixture(false, Some(Variant::Standard)).await;
    // Keep size, name, inode and mtime identical to the rejected file.
    let before = fs::metadata(&t.source).unwrap();
    let mut data = fs::read(&t.source).unwrap();
    let start = data.windows(3).position(|w| w == b"deu").unwrap();
    data[start..start + 3].copy_from_slice(b"eng");
    fs::write(&t.source, data).unwrap();
    fs::File::open(&t.source)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(before.modified().unwrap()))
        .unwrap();
    let reason = t.cut(Mode::Apply).await.unwrap_err();
    assert!(reason.contains("current streams"), "{reason}");
    assert!(t.source.is_file() && t.f.library_file.is_file());
}
