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
        tdarr: Some(&work.path().join("absent.db")),
        history: &history::Archive::default(),
        snapshots: None,
    };
    let mut out = Report {
        grab_id: f.grab_id,
        ..Default::default()
    };
    audit.check(&mut out).await.unwrap();
    assert_eq!(
        out.series_id,
        Some(receipt(db, f.grab_id).await.unwrap().series_id)
    );
    assert!(out.target_comparison.is_none());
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
        tdarr: Some(&job),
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

#[tokio::test]
async fn historical_copy_requires_independent_media_and_separate_ownership_proof() {
    if !media_fixture::tools_available() {
        return;
    }
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // VACUUM INTO needs an on-disk main database.
    let work = tempfile::tempdir().unwrap();
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(work.path().join("live.sqlite"))
            .create_if_missing(true),
    )
    .await
    .unwrap();
    crate::models::migrations::migrate(&pool).await.unwrap();
    sqlx::query("UPDATE library_path_policy SET enabled=0 WHERE id=1")
        .execute(&pool)
        .await
        .unwrap();
    let f = post_processing::tests::client_cleanup::nzbget_cleanup_fixture_with_db(pool).await;
    media_fixture::original(work.path(), &f.source);
    post_processing::run_once(&f.state).await;
    let db = &f.state.db;
    simulate_pre_receipt(db, f.grab_id).await;
    sqlx::query("UPDATE grabbed_torrents SET import_mode='copy' WHERE id=?")
        .bind(f.grab_id)
        .execute(db)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE download_clients SET updated_at=1, cleanup_saved_at=NULL, cleanup_route_since=NULL",
    )
    .execute(db)
    .await
    .unwrap();
    let cfg = config::get_config(db).await.unwrap().unwrap();
    let clients = download_clients::list_all(db).await.unwrap();
    f.verify_native_cleanup();
    let audit = Audit {
        db,
        clients: &f.state.download_clients,
        client_rows: &clients,
        root: f.source.parent().unwrap().parent().unwrap(),
        cfg: &cfg,
        tdarr: None,
        history: &history::Archive::default(),
        snapshots: None,
    };
    let inspect = || async {
        let mut out = Report {
            grab_id: f.grab_id,
            ..Default::default()
        };
        if let Err(e) = audit.check(&mut out).await {
            out.holds.push(e);
        }
        out
    };
    // A shared inode is never an independent replacement.
    assert!(!inspect().await.holds.is_empty());
    let original = fs::read(&f.source).unwrap();
    fs::remove_file(&f.library_file).unwrap();
    fs::copy(&f.source, &f.library_file).unwrap();
    let good = inspect().await;
    assert!(good.holds.is_empty(), "{:?}", good.holds);
    assert!(good.import_checked && good.activity_matched && good.client_checks_passed);
    assert!(good.independent_media_verified && good.track_and_playback_checks_passed);
    assert!(good.current_requirements.unwrap().target_met && !good.tdarr_checked);

    // A successful client lookup cannot establish the route at import time.
    assert!(good.archived_route_correlated.is_none());
    let dir = work.path().canonicalize().unwrap();
    let snapshot = |filename: &str| {
        let path = dir.join(filename).to_str().unwrap().to_string();
        async move {
            sqlx::query("VACUUM INTO ?")
                .bind(path)
                .execute(db)
                .await
                .unwrap();
        }
    };
    snapshot("before.sqlite").await;
    assert!(routes::Snapshots::load(Some(dir.clone())).await.is_err());
    sqlx::query("UPDATE download_clients SET updated_at=unixepoch('now')+10")
        .execute(db)
        .await
        .unwrap();
    snapshot("after.sqlite").await;
    let snapshots = routes::Snapshots::load(Some(dir.clone()))
        .await
        .unwrap()
        .unwrap();
    let changed_rows = download_clients::list_all(db).await.unwrap();
    let changed_route = Audit {
        snapshots: Some(&snapshots),
        client_rows: &changed_rows,
        ..audit
    };
    let mut held = Report {
        grab_id: f.grab_id,
        ..Default::default()
    };
    changed_route.check(&mut held).await.unwrap();
    assert!(held.independent_media_verified && held.client_checks_passed);
    assert_eq!(held.archived_route_correlated, Some(true));
    for statement in [
        "UPDATE download_clients SET url=url||'/changed'",
        "UPDATE download_clients SET updated_at=updated_at+1",
        "UPDATE library_activity SET detail='{}'",
        "UPDATE grabbed_torrents SET imported_source_paths='[]'",
        "DELETE FROM library_activity",
    ] {
        let mut tx = db.begin().await.unwrap();
        sqlx::query(statement).execute(&mut *tx).await.unwrap();
        assert!(!snapshots.correlates(&mut *tx, f.grab_id).await.unwrap());
        tx.rollback().await.unwrap();
    }
    fs::write(dir.join("after.sqlite-wal"), b"pending").unwrap();
    let mut stale = Report {
        grab_id: f.grab_id,
        ..Default::default()
    };
    changed_route.check(&mut stale).await.unwrap();
    assert!(stale.archived_route_correlated.is_none());
    assert!(stale.holds.len() > held.holds.len());
    assert!(stale.independent_media_verified && stale.client_checks_passed);
    assert!(stale.current_requirements.unwrap().target_met);
    assert!(
        held.holds
            .iter()
            .any(|h| h.contains("settings changed since import"))
    );
    sqlx::query("UPDATE download_clients SET updated_at=1")
        .execute(db)
        .await
        .unwrap();

    let extra = f.source.with_file_name("Another episode.mkv");
    fs::write(&extra, b"other video").unwrap();
    let extra_file = inspect().await;
    assert!(!extra_file.holds.is_empty() && !extra_file.independent_media_verified);
    fs::remove_file(extra).unwrap();
    // A current setting that the video does not satisfy blocks the comparison.
    sqlx::query("UPDATE config SET required_audio_languages='zh'")
        .execute(db)
        .await
        .unwrap();
    let missing_audio = inspect().await;
    assert!(!missing_audio.holds.is_empty() && !missing_audio.independent_media_verified);
    assert!(
        !missing_audio
            .current_requirements
            .unwrap()
            .audio_languages_satisfied
    );
    sqlx::query("UPDATE config SET required_audio_languages='ja'")
        .execute(db)
        .await
        .unwrap();

    // A populated, conflicting activity must not drop into the missing-record path.
    for update in [
        "UPDATE library_activity SET detail='invalid' WHERE action='Imported'",
        "UPDATE library_activity SET series_id=NULL WHERE action='Imported'",
        "UPDATE library_activity SET detail=json_remove(detail,'$.file') WHERE action='Imported'",
        "UPDATE library_activity SET detail=json_set(detail,'$.file','../x.mkv'),operation_key='invalid' WHERE action='Imported'",
    ] {
        let mut tx = db.begin().await.unwrap();
        sqlx::query(update).execute(&mut *tx).await.unwrap();
        assert!(receipt(&mut *tx, f.grab_id).await.is_err(), "{update}");
        tx.rollback().await.unwrap();
    }
    // Internally consistent activity at another filename still needs a rename record.
    sqlx::query("UPDATE library_activity SET operation_key=replace(operation_key,detail->>'$.file','Before.mkv'),
        detail=json_set(detail,'$.file','Before.mkv') WHERE grab_id=? AND action='Imported'")
        .bind(f.grab_id).execute(db).await.unwrap();
    let unlinked = inspect().await;
    assert!(
        !unlinked.activity_matched
            && !unlinked.import_checked
            && unlinked.independent_media_verified
    );
    assert!(
        unlinked
            .holds
            .iter()
            .any(|h| h.contains("No rename record"))
    );

    sqlx::query("DELETE FROM library_activity WHERE grab_id=?")
        .bind(f.grab_id)
        .execute(db)
        .await
        .unwrap();
    let missing = inspect().await;
    assert!(
        missing.independent_media_verified && !missing.import_checked && !missing.activity_matched,
        "{:?}",
        missing.holds
    );
    assert!(
        missing
            .holds
            .iter()
            .any(|reason| reason.contains("No original import activity"))
    );
    assert_eq!(fs::read(&f.library_file).unwrap(), original);

    // Re-encoding can still meet the target. Without lineage the packets must match.
    media_fixture::transcode(&f.source, &f.library_file, &[]);
    let encoded = fs::read(&f.library_file).unwrap();
    let changed = inspect().await;
    assert!(changed.current_requirements.unwrap().target_met);
    assert!(!changed.independent_media_verified && !changed.track_and_playback_checks_passed);
    assert!(
        changed.holds.iter().any(|r| r.contains("video")),
        "{:?}",
        changed.holds
    );
    assert_eq!(fs::read(&f.library_file).unwrap(), encoded);
    assert_eq!(fs::read(&f.source).unwrap(), original);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM retained_download_files")
            .fetch_one(db)
            .await
            .unwrap(),
        0
    );
}
