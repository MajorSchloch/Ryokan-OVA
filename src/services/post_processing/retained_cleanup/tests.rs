use super::*;
use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};
use serde_json::json;
use std::fs;

async fn retained_import(db: &SqlitePool) -> (i64, i64) {
    let series = seed_series(db, 100, "Fixture").await;
    sqlx::query("INSERT INTO download_clients(id,name,kind,url) VALUES(9,'NZB','nzbget','http://example.invalid')")
        .execute(db).await.unwrap();
    let grab = sqlx::query("INSERT INTO grabbed_torrents(hash,series_id,grabbed_at,download_client_id,state,import_mode,imported_at)
        VALUES('fixture',?,'attempt',9,'imported','hardlink',CURRENT_TIMESTAMP)")
        .bind(series).execute(db).await.unwrap().last_insert_rowid();
    (series, grab)
}

#[tokio::test]
async fn retained_legacy_backfill_requires_an_unambiguous_pair_and_is_idempotent() {
    let db = in_memory_pool().await;
    let (series, grab) = retained_import(&db).await;
    let source = "/downloads/job/E01.mkv";
    let library = "/library/Example/E01.mkv";
    let copy = json!({"paths":{"source":source,"library":library},"source_identity":"original","library_identity":"original"});
    let receipt = json!({"grabbed_at":"attempt","source_root":"/downloads/job","files":[copy]});
    let coverage = json!({series.to_string():[1]});
    for (r, c, paths) in [
        (
            "{".to_owned(),
            coverage.to_string(),
            json!([source]).to_string(),
        ),
        (
            receipt.to_string(),
            "{".to_owned(),
            json!([source]).to_string(),
        ),
        (
            receipt.to_string(),
            json!({series.to_string():"unknown"}).to_string(),
            json!([source]).to_string(),
        ),
        (receipt.to_string(), coverage.to_string(), "{".to_owned()),
        (
            receipt.to_string(),
            coverage.to_string(),
            json!([source, "/downloads/job/E02.mkv"]).to_string(),
        ),
        (
            receipt.to_string(),
            coverage.to_string(),
            json!(["/a/different/file.mkv"]).to_string(),
        ),
    ] {
        sqlx::query("UPDATE grabbed_torrents SET nzbget_cleanup_receipt=?,imported_episode_coverage=?,imported_source_paths=? WHERE id=?")
            .bind(r).bind(c).bind(paths).bind(grab).execute(&db).await.unwrap();
        migrate(&db).await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM retained_download_files")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(count, 0);
    }
    sqlx::query("UPDATE grabbed_torrents SET imported_source_paths=? WHERE id=?")
        .bind(json!([source]).to_string())
        .bind(grab)
        .execute(&db)
        .await
        .unwrap();
    migrate(&db).await.unwrap();
    migrate(&db).await.unwrap();
    let rows: Vec<Candidate> = sqlx::query_as("SELECT * FROM retained_download_files")
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].library, library);
    assert_eq!(rows[0].episodes_json, "[1]");
    assert_eq!(rows[0].source_identity, "original");
}

#[cfg(unix)]
#[tokio::test]
async fn retained_file_rejects_an_extra_hardlink_and_changed_source_after_proof() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let root = base.join("downloads");
    let media = base.join("media");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&media).unwrap();
    let source = root.join("E01.mkv");
    let library = media.join("E01.mkv");
    fs::write(&source, b"original video").unwrap();
    fs::hard_link(&source, &library).unwrap();
    let before = identity(&source).await.unwrap();
    let pair = Observation::capture(&source, &library, 44, 1..=2, &before, true)
        .await
        .unwrap();
    assert_eq!(pair.episodes, vec![1, 2]);
    fs::remove_file(&library).unwrap();
    fs::write(&library, b"original video").unwrap();
    let other = root.join("shared.mkv");
    fs::hard_link(&source, &other).unwrap();
    assert!(snapshot_retained(&root, &media, pair.pair.clone(), &before.cache_key()).is_err());
    fs::remove_file(other).unwrap();
    let (proof, _) = snapshot_retained(&root, &media, pair.pair, &before.cache_key()).unwrap();
    fs::write(&source, b"unrelated replacement").unwrap();
    assert!(proof.remove().await.is_err());
    assert!(
        Observation::capture(&source, &library, 44, 1..=2, &before, true)
            .await
            .is_none()
    );
    assert_eq!(fs::read(&source).unwrap(), b"unrelated replacement");
    assert_eq!(fs::read(&library).unwrap(), b"original video");
}

#[tokio::test]
async fn retained_worker_leaves_uncertain_and_interrupted_sources_alone() {
    let db = in_memory_pool().await;
    let (series, grab) = retained_import(&db).await;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let source = root.join("one.mkv");
    fs::write(&source, b"original").unwrap();
    sqlx::query("INSERT INTO retained_download_files(grab_id,hash,grabbed_at,client_id,series_id,episodes_json,source_root,source,library,source_identity,library_identity)
        VALUES(?,'fixture','attempt',9,?,'[1]',?,?,'/retained/example.mkv','source','installed')")
        .bind(grab).bind(series).bind(root.to_str()).bind(source.to_str()).execute(&db).await.unwrap();
    let app = build_test_app_state(db.clone(), None);
    let cfg = config::Config::default();
    for mode in [Mode::Preview, Mode::Apply] {
        sqlx::query("UPDATE retained_download_files SET next_check=0")
            .execute(&db)
            .await
            .unwrap();
        check_next(&app, &cfg, mode, Mode::Off, None).await.unwrap();
        let view = overview(&db).await;
        assert_eq!(view.rows.len(), 1);
        assert_eq!(view.rows[0].status, "held");
        assert!(view.rows[0].reason.contains("TDARR_DB"));
        assert_eq!(fs::read(&source).unwrap(), b"original");
    }
    sqlx::query("UPDATE retained_download_files SET status='interrupted',reason='Needs review',next_check=0").execute(&db).await.unwrap();
    check_next(&app, &cfg, Mode::Apply, Mode::Apply, None)
        .await
        .unwrap();
    assert_eq!(overview(&db).await.rows[0].reason, "Needs review");
    assert!(source.exists());
    // Keep an interrupted operation visible even after newer checks fill
    // the recent history window.
    sqlx::query("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<51)
        INSERT INTO retained_download_files(grab_id,hash,grabbed_at,client_id,series_id,episodes_json,source_root,source,library,source_identity,library_identity,status,checked_at)
        SELECT grab_id,hash,grabbed_at,client_id,series_id,episodes_json,source_root,source||i,library,source_identity,library_identity,'waiting',checked_at+i
        FROM retained_download_files CROSS JOIN n WHERE status='interrupted'").execute(&db).await.unwrap();
    let rows = overview(&db).await.rows;
    assert_eq!(rows.len(), 51);
    assert_eq!(rows[0].status, "interrupted");
}

#[tokio::test]
async fn native_torrent_is_protected_before_directory_checks_but_receiver_still_needs_proof() {
    let db = in_memory_pool().await;
    let (series, grab) = retained_import(&db).await;
    sqlx::query("UPDATE download_clients SET kind='qbittorrent' WHERE id=9")
        .execute(&db)
        .await
        .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("episode.mkv");
    fs::write(&source, b"torrent").unwrap();
    sqlx::query("INSERT INTO retained_download_files(grab_id,hash,grabbed_at,client_id,series_id,episodes_json,source_root,source,library,source_identity,library_identity)
        VALUES(?,'fixture','attempt',9,?,'[1]',?,?,'/library/episode.mkv','source','installed')")
        .bind(grab).bind(series).bind(tmp.path().to_str()).bind(source.to_str()).execute(&db).await.unwrap();
    let app = build_test_app_state(db.clone(), None);
    let cfg = config::Config::default();
    for (hash, status) in [
        ("a".repeat(40), "protected"),
        (format!("receive-{}", "a".repeat(32)), "held"),
    ] {
        sqlx::query("UPDATE grabbed_torrents SET hash=? WHERE id=?")
            .bind(&hash)
            .bind(grab)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("UPDATE retained_download_files SET hash=?, next_check=0")
            .bind(hash)
            .execute(&db)
            .await
            .unwrap();
        check_next(&app, &cfg, Mode::Apply, Mode::Apply, None)
            .await
            .unwrap();
        assert_eq!(overview(&db).await.rows[0].status, status);
        assert_eq!(fs::read(&source).unwrap(), b"torrent");
    }
}

#[cfg(unix)]
mod workflow;

#[cfg(unix)]
#[tokio::test]
async fn retained_copy_needs_matching_bytes_on_both_paths() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let downloads = base.join("downloads");
    let media = base.join("library");
    fs::create_dir(&downloads).unwrap();
    fs::create_dir(&media).unwrap();
    let source = downloads.join("original.mkv");
    let library = media.join("installed.mkv");
    fs::write(&source, b"first").unwrap();
    fs::write(&library, b"other").unwrap();
    let before = identity(&source).await.unwrap();
    assert!(
        Observation::capture(&source, &library, 1, 1..=1, &before, true)
            .await
            .is_none()
    );
    fs::copy(&source, &library).unwrap();
    assert!(
        Observation::capture(&source, &library, 1, 1..=1, &before, true)
            .await
            .is_some()
    );
    assert!(
        Observation::capture(&source, &library, 1, 1..=1, &before, false)
            .await
            .is_none()
    );
}

#[tokio::test]
async fn retained_source_with_separate_tracks_stays_for_review() {
    let job = tempfile::tempdir().unwrap();
    let subs = job.path().join("Subs");
    fs::create_dir(&subs).unwrap();
    fs::write(job.path().join("Episode.mkv"), b"episode").unwrap();
    assert!(ensure_self_contained(job.path()).await.is_ok());
    fs::write(subs.join("Commentary.SRT"), b"subtitles").unwrap();
    assert!(
        ensure_self_contained(job.path())
            .await
            .unwrap_err()
            .contains("separate audio or subtitle")
    );
}
