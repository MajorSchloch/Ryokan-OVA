use super::*;
use crate::services::post_processing::{
    self,
    preservation::fixture as media_fixture,
    tests::{POST_PROC_TEST_SERIALIZER, client_cleanup::nzbget_cleanup_fixture},
};
use serde_json::json;
use std::fs;

#[test]
fn historical_requires_explicit_bounded_ids_and_disjoint_roots() {
    let args = |s: &str| s.split_whitespace().map(str::to_string).collect::<Vec<_>>();
    let good = args("--verify-historical-sources /downloads 2 7");
    assert_eq!(selection(&good).unwrap().1, [2, 7]);
    for s in [
        "",
        "relative 1",
        "/ 1",
        "/downloads",
        "/downloads 0",
        "/downloads -1",
        "/downloads 1 1",
        "/downloads 2 --apply",
    ] {
        assert!(selection(&args(&format!("--verify-historical-sources {s}"))).is_err());
    }
    let many: Vec<_> = good[..2]
        .iter()
        .cloned()
        .chain((1..=33).map(|id| id.to_string()))
        .collect();
    assert!(selection(&many).is_err());
    let t = tempfile::tempdir().unwrap();
    let base = t.path().canonicalize().unwrap();
    let media = base.join("media");
    let downloads = base.join("downloads");
    fs::create_dir(&media).unwrap();
    fs::create_dir(&downloads).unwrap();
    assert!(check_roots(&downloads, &media, "").is_ok());
    assert!(check_roots(&base, &media, "").is_err());
    assert!(check_roots(&downloads, &media, downloads.to_str().unwrap()).is_err());
    assert!(check_roots(&downloads, &base, "").is_err());
}

#[tokio::test]
async fn historical_database_never_created_or_writable() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path().join("db");
    assert!(open(&p).await.is_err());
    assert!(!p.exists());
    fs::write(&p, []).unwrap();
    let db = open(&p).await.unwrap();
    assert!(
        sqlx::query("CREATE TABLE unexpected(n INTEGER)")
            .execute(&db)
            .await
            .is_err()
    );
    db.close().await;
    assert_eq!(fs::metadata(&p).unwrap().len(), 0);
}

#[test]
fn historical_rename_binds_series_name_and_identity_once() {
    let t = tempfile::tempdir().unwrap();
    let base = t.path().canonicalize().unwrap();
    let path = base.join("New.mkv");
    let before = base.join("Old.mkv");
    fs::write(&path, b"encoded").unwrap();
    let id = media_info::FileIdentity::from_metadata(&fs::metadata(&path).unwrap()).unwrap();
    let row = json!({"series_id":1,"before":before,"after":path,"identity":id.cache_key()});
    let read = |rows: serde_json::Value| {
        fs::write(base.join("renames.json"), rows.to_string()).unwrap();
        history::Archive::load(Some(base.clone())).unwrap()
    };
    let archive = read(json!([row]));
    assert_eq!(
        archive
            .resolve(&path, "Old.mkv", 1, &id)
            .unwrap()
            .unwrap()
            .0,
        before
    );
    assert!(archive.resolve(&path, "Old.mkv", 2, &id).is_err());
    assert!(archive.resolve(&path, "../Old.mkv", 1, &id).is_err());
    assert!(archive.resolve(&path, "Other.mkv", 1, &id).is_err());
    let mut stale = id.clone();
    stale.size += 1;
    assert!(archive.resolve(&path, "Old.mkv", 1, &stale).is_err());
    assert!(
        read(json!([row, row]))
            .resolve(&path, "Old.mkv", 1, &id)
            .is_err()
    );
    let mut next = row.clone();
    next["before"] = json!(path);
    next["after"] = json!(base.join("Later.mkv"));
    assert!(
        read(json!([row, next]))
            .resolve(&path, "Old.mkv", 1, &id)
            .is_err()
    );
    assert!(archive.recheck().is_err());
    let absent = history::Archive::default();
    assert!(absent.resolve(&path, "Old.mkv", 1, &id).is_err());
    assert!(absent.resolve(&path, "New.mkv", 1, &id).unwrap().is_none());
}

async fn simulate_pre_receipt(db: &SqlitePool, grab: i64) {
    for stmt in [
        "DELETE FROM retained_download_files WHERE grab_id=?",
        "UPDATE grabbed_torrents SET nzbget_cleanup_receipt=NULL WHERE id=?",
        "UPDATE library_activity SET detail=json_remove(detail,'$.installed_path','$.installed_identity') WHERE grab_id=? AND action='Imported'",
    ] {
        sqlx::query(stmt).bind(grab).execute(db).await.unwrap();
    }
}

#[tokio::test]
async fn historical_requires_uncontested_single_import() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let f = nzbget_cleanup_fixture().await;
    post_processing::run_once(&f.state).await;
    let db = &f.state.db;
    let id = f.grab_id;
    assert!(receipt(db, id).await.is_err());
    simulate_pre_receipt(db, id).await;
    let r = receipt(db, id).await.unwrap();
    assert_eq!(r.source, f.source.to_str().unwrap());
    assert_eq!(r.episode, 1);
    for stmt in [
        "UPDATE grabbed_torrents SET is_batch=1",
        "UPDATE grabbed_torrents SET nzbget_cleanup_receipt='{}'",
        "UPDATE library_activity SET detail=json_set(detail,'$.installed_identity','other') WHERE action='Imported'",
        "UPDATE episode_quality_tags SET needs_review=1",
        "UPDATE grabbed_torrents SET imported_episode_coverage='{}'",
        "UPDATE grabbed_torrents SET episode_numbers='[1,2]'",
        "UPDATE grabbed_torrents SET imported_source_paths='[\"a\",\"b\"]'",
        "UPDATE library_activity SET operation_key='conflicting' WHERE action='Imported'",
    ] {
        let mut tx = db.begin().await.unwrap();
        sqlx::query(stmt).execute(&mut *tx).await.unwrap();
        assert!(receipt(&mut *tx, id).await.is_err(), "{stmt}");
        tx.rollback().await.unwrap();
    }
    assert_eq!(receipt(db, id).await.unwrap(), r);
}

#[tokio::test]
async fn historical_media_without_job_evidence_is_held_without_mutation() {
    if !media_fixture::tools_available() {
        return;
    }
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let f = nzbget_cleanup_fixture().await;
    let work = tempfile::tempdir().unwrap();
    media_fixture::original(work.path(), &f.source);
    post_processing::run_once(&f.state).await;
    assert!(post_processing::files_share_inode(
        &f.source,
        &f.library_file
    ));
    let db = &f.state.db;
    simulate_pre_receipt(db, f.grab_id).await;
    let replacement = work.path().join("encoded.mkv");
    media_fixture::transcode(&f.source, &replacement, &[]);
    fs::rename(replacement, &f.library_file).unwrap();
    let old = fs::read(&f.source).unwrap();
    let new = fs::read(&f.library_file).unwrap();
    let cfg = config::get_config(db).await.unwrap().unwrap();
    f.verify_native_cleanup();
    // This grab predates both client route tracking and import receipts.
    sqlx::query(
        "UPDATE download_clients SET updated_at=1, cleanup_saved_at=NULL, cleanup_route_since=NULL",
    )
    .execute(db)
    .await
    .unwrap();
    let clients = download_clients::list_all(db).await.unwrap();
    let audit = Audit {
        db,
        clients: &f.state.download_clients,
        client_rows: &clients,
        root: f.source.parent().unwrap().parent().unwrap(),
        cfg: &cfg,
        tdarr: &work.path().join("absent.db"),
        history: &history::Archive::default(),
    };
    let mut out = Report {
        grab_id: f.grab_id,
        ..Default::default()
    };
    audit.check(&mut out).await.unwrap();
    assert!(out.import_checked && out.requirements_met && out.track_and_playback_checks_passed);
    assert!(!out.tdarr_checked);
    assert!(
        out.holds
            .iter()
            .any(|message| message.contains("Tdarr database"))
    );
    let job = tdarr_attestation::write_historical_test_job(
        &work.path().canonicalize().unwrap(),
        &f.library_file,
        &retained_cleanup::identity(&f.source).await.unwrap(),
        &retained_cleanup::identity(&f.library_file).await.unwrap(),
        receipt(db, f.grab_id).await.unwrap().imported_ms + 1,
    )
    .await;
    let complete = Audit {
        tdarr: &job,
        ..audit
    };
    let mut verified = Report {
        grab_id: f.grab_id,
        ..Default::default()
    };
    complete.check(&mut verified).await.unwrap();
    assert!(verified.tdarr_checked && verified.track_and_playback_checks_passed);
    assert!(verified.client_checks_passed);
    assert!(verified.holds.is_empty(), "{:?}", verified.holds);
    assert_eq!(fs::read(&f.source).unwrap(), old);
    assert_eq!(fs::read(&f.library_file).unwrap(), new);
    assert!(receipt(db, f.grab_id).await.is_ok());
    sqlx::query("UPDATE download_clients SET url='https://changed.invalid'")
        .execute(db)
        .await
        .unwrap();
    assert!(
        audit
            .owners(&receipt(db, f.grab_id).await.unwrap())
            .await
            .unwrap_err()
            .contains("settings changed")
    );
}
