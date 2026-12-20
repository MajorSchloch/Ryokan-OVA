use super::{episodes, recycle};
use crate::models::{config, episode_tags, grabbed_torrents, metadata_cache};
use crate::services::anilist::AnimeDetail;
use crate::services::recycle::{
    self as bin, RecycleKind, RecycleOutcome, test_support::PausedCopy,
};
use crate::services::shutdown;
use crate::test_support::{
    build_test_app_state, in_memory_pool, seed_grabbed_torrent, seed_series,
};
use axum::extract::{Path, State};
use axum_htmx::HxRequest;
use sqlx::SqlitePool;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const HASH: &str = "0123456789abcdef0123456789abcdef01234567";
const VIDEO: &[u8] = b"small video fixture";

struct Fixture {
    _tmp: tempfile::TempDir,
    db: SqlitePool,
    series_id: i64,
    grab_id: i64,
    video: PathBuf,
    nfo: PathBuf,
    subtitle: PathBuf,
    neighbor: PathBuf,
    bin: String,
}

impl Fixture {
    async fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let season = root.join("media/Show/Season 01");
        std::fs::create_dir_all(&season).unwrap();
        let video = season.join("Show - S01E06-E07 [1080p WEB].mkv");
        let nfo = video.with_extension("nfo");
        let subtitle = video.with_extension("en.srt");
        let neighbor = season.join("Show - S01E70.mkv");
        for (path, bytes) in [
            (&video, VIDEO),
            (&nfo, b"nfo".as_slice()),
            (&subtitle, b"English captions".as_slice()),
            (&neighbor, b"keep neighbor".as_slice()),
        ] {
            std::fs::write(path, bytes).unwrap();
        }
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 1519, "Show").await;
        config::save_config(
            &db,
            &config::Config {
                media_root: root.join("media").display().to_string(),
                recycle_bin_path: root.join("bin").display().to_string(),
                recycle_bin_age_days: 0,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        // Keep the handler entirely offline, including its metadata lookup.
        let detail: AnimeDetail = serde_json::from_value(serde_json::json!({
            "id": 1519, "title_romaji": "Show", "title_english": "Show",
            "title_native": "Show", "cover_url": "", "banner_url": "",
            "format": "TV", "status": "FINISHED", "status_display": "Finished",
            "episodes": 12, "duration": 24, "season": "", "description": "",
            "genres": [], "score_is_ten_point": false, "score_class": "",
            "synonyms": [], "streaming_episodes": [], "relations": []
        }))
        .unwrap();
        metadata_cache::upsert(&db, series_id, 1519, None, &detail)
            .await
            .unwrap();
        for ep in [6, 7] {
            sqlx::query("INSERT INTO episode_quality_tags (series_id, episode_number, quality_tag, state) VALUES (?, ?, 'WEBDL-1080p', 'completed')")
                .bind(series_id).bind(ep).execute(&db).await.unwrap();
            sqlx::query("INSERT INTO episode_grab_history (series_id, episode_number, quality_tag, release_title, state) VALUES (?, ?, 'WEBDL-1080p', 'Show', 'completed')")
                .bind(series_id).bind(ep).execute(&db).await.unwrap();
        }
        let grab_id = seed_grabbed_torrent(&db, series_id, HASH, "Show", &[6, 7]).await;
        grabbed_torrents::mark_imported(&db, grab_id).await.unwrap();
        Self {
            _tmp: tmp,
            db,
            series_id,
            grab_id,
            video,
            nfo,
            subtitle,
            neighbor,
            bin: root.join("bin").display().to_string(),
        }
    }

    async fn wait_for_log(&self, message: &str) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let finished: bool =
                    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM logs WHERE message = ?)")
                        .bind(message)
                        .fetch_one(&self.db)
                        .await
                        .unwrap();
                if finished {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("owned operation must finish after request cancellation");
    }

    fn assert_library_bytes(&self) {
        assert_eq!(std::fs::read(&self.video).unwrap(), VIDEO);
        assert_eq!(std::fs::read(&self.nfo).unwrap(), b"nfo");
        assert_eq!(std::fs::read(&self.subtitle).unwrap(), b"English captions");
        assert_eq!(std::fs::read(&self.neighbor).unwrap(), b"keep neighbor");
    }
}

#[tokio::test]
async fn delete_holds_duplicate_slots_across_the_whole_file_span() {
    let f = Fixture::new().await;
    let other = f.video.with_file_name("Show - E07 - 3 on Three.mkv");
    std::fs::write(&other, b"other edition").unwrap();
    let state = build_test_app_state(f.db.clone(), None);

    // E06 itself is unique, but deleting E06-E07 would also clear E07.
    for ep in [6, 7] {
        let response =
            episodes::delete_episode_file(State(state.clone()), HxRequest(true), Path((1519, ep)))
                .await;
        assert_eq!(response.status(), axum::http::StatusCode::CONFLICT);
        let trigger = response.headers()["HX-Trigger"].to_str().unwrap();
        assert!(trigger.contains("Multiple library files cover E07"));
    }

    f.assert_library_bytes();
    assert_eq!(std::fs::read(&other).unwrap(), b"other edition");
    assert!(bin::list_entries(&f.bin).await.unwrap().is_empty());
    let tags = episode_tags::get_for_series(&f.db, f.series_id)
        .await
        .unwrap();
    assert_eq!(tags[&6].state, "completed");
    assert_eq!(tags[&7].state, "completed");
    let state: String = sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
        .bind(f.grab_id)
        .fetch_one(&f.db)
        .await
        .unwrap();
    assert_eq!(state, "imported");
}

#[tokio::test]
async fn delete_keeps_the_other_season_when_episode_numbers_repeat() {
    let f = Fixture::new().await;
    let other = f.video.with_file_name("Show - S02E06.mkv");
    std::fs::write(&other, b"next season").unwrap();
    let state = build_test_app_state(f.db.clone(), None);
    let response =
        episodes::delete_episode_file(State(state), HxRequest(false), Path((1519, 6))).await;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    assert!(!f.video.exists());
    assert_eq!(std::fs::read(&other).unwrap(), b"next season");
}

#[tokio::test]
async fn delete_finishes_catalog_and_client_cleanup_after_request_disconnect() {
    disconnected_delete(false).await;
}

async fn disconnected_delete(stopping: bool) {
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let f = Fixture::new().await;
    let server = MockServer::start().await;
    Mock::given(path("/api/v2/auth/login"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("Ok.")
                .insert_header("set-cookie", "SID=test; HttpOnly; path=/"),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v2/torrents/delete"))
        .and(body_string_contains(format!("hashes={HASH}")))
        .and(body_string_contains("deleteFiles=true"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let client = crate::services::download_client::qbittorrent::QbitClient::new(
        &server.uri(),
        "test",
        "test",
        "ryokan",
    );
    let state = build_test_app_state(f.db.clone(), Some(Arc::new(client)));
    let copy = PausedCopy::at(&f.video);
    let request = tokio::spawn(episodes::delete_episode_file(
        State(state),
        HxRequest(true),
        Path((1519, 6)),
    ));
    tokio::time::timeout(Duration::from_secs(10), copy.wait())
        .await
        .unwrap();
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    // The real copy path has run; the move and all catalog work still
    // need to finish after the HTTP future has been dropped.
    assert!(f.video.is_file());
    if stopping {
        stop_with_copy_pending(&f, "-TERM").await;
    }
    copy.release();
    if stopping {
        shutdown::drain().await;
    }
    f.wait_for_log(&format!(
        "Deleted episode 6 file: Season 01/{}",
        f.video.file_name().unwrap().to_str().unwrap()
    ))
    .await;

    assert!(!f.video.exists());
    assert!(!f.nfo.exists());
    assert!(!f.subtitle.exists());
    assert_eq!(std::fs::read(&f.neighbor).unwrap(), b"keep neighbor");
    assert!(
        episode_tags::get_for_series(&f.db, f.series_id)
            .await
            .unwrap()
            .is_empty()
    );
    for ep in [6, 7] {
        let history = episode_tags::get_grab_history(&f.db, f.series_id, ep)
            .await
            .unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].state, "removed");
    }
    let state: String = sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
        .bind(f.grab_id)
        .fetch_one(&f.db)
        .await
        .unwrap();
    assert_eq!(state, "removed");
    let entries = bin::list_entries(&f.bin).await.unwrap();
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(entry.manifest.files.len(), 3);
    for (original, expected) in [
        (&f.video, VIDEO),
        (&f.nfo, b"nfo".as_slice()),
        (&f.subtitle, b"English captions".as_slice()),
    ] {
        assert_eq!(
            std::fs::read(entry.dir.join(original.file_name().unwrap())).unwrap(),
            expected
        );
    }
    assert_eq!(entry.manifest.original_path, f.video.to_str().unwrap());
    let events = crate::models::library_activity::recent(&f.db, &[f.series_id], None)
        .await
        .unwrap();
    assert_eq!(events.iter().filter(|e| e.action == "Recycled").count(), 1);
    assert!(events.iter().any(|e| e.reason.contains("Manually")));

    server.verify().await;
}

#[tokio::test]
async fn delete_with_disabled_client_retires_import_provenance_before_restore() {
    let f = Fixture::new().await;
    sqlx::query("INSERT INTO series_library_aliases(series_id,folder_name) VALUES(?, 'Alias')")
        .bind(f.series_id)
        .execute(&f.db)
        .await
        .unwrap();
    let source = f._tmp.path().join("download.mkv");
    std::fs::write(&source, VIDEO).unwrap();
    sqlx::query("INSERT INTO download_clients (id, name, kind, url, enabled) VALUES (7, 'Held client', 'qbittorrent', 'http://127.0.0.1:1', 0)")
        .execute(&f.db).await.unwrap();
    sqlx::query("UPDATE grabbed_torrents SET download_client_id = 7, torrent_name = 'Wrong reboot (2020)', imported_source_paths = ? WHERE id = ?")
        .bind(serde_json::to_string(&[source.to_str().unwrap()]).unwrap())
        .bind(f.grab_id).execute(&f.db).await.unwrap();
    let unrelated =
        seed_grabbed_torrent(&f.db, f.series_id, "unrelated", "Keep episode 70", &[70]).await;
    grabbed_torrents::mark_imported(&f.db, unrelated)
        .await
        .unwrap();

    let state = build_test_app_state(f.db.clone(), None);
    let response =
        episodes::delete_episode_file(State(state.clone()), HxRequest(false), Path((1519, 6)))
            .await;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    assert!(!f.video.exists());
    assert_eq!(
        std::fs::read(&source).unwrap(),
        VIDEO,
        "disabled client payload must remain intact"
    );
    let states: Vec<(i64, String)> =
        sqlx::query_as("SELECT id, state FROM grabbed_torrents ORDER BY id")
            .fetch_all(&f.db)
            .await
            .unwrap();
    assert_eq!(
        states,
        vec![
            (f.grab_id, "removed".into()),
            (unrelated, "imported".into())
        ]
    );

    let entries = bin::list_entries(&f.bin).await.unwrap();
    assert_eq!(entries.len(), 1);
    let (alias, paths): (String, String) = sqlx::query_as(
        "SELECT alias, paths FROM jellyfin_retirements
         WHERE source_provider_id=1519 AND whole_release=0 AND replacement IS NULL",
    )
    .fetch_one(&f.db)
    .await
    .unwrap();
    assert_eq!(alias, "Alias");
    assert_eq!(
        serde_json::from_str::<Vec<String>>(&paths).unwrap(),
        ["Season 01/Show - S01E06-E07 [1080p WEB].mkv"]
    );
    let response = recycle::restore(State(state), Path(entries[0].entry_id.clone())).await;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM jellyfin_retirements")
            .fetch_one(&f.db)
            .await
            .unwrap(),
        0
    );
    f.assert_library_bytes();
    assert_eq!(std::fs::read(&source).unwrap(), VIDEO);
    for ep in [6, 7] {
        let history = episode_tags::get_grab_history(&f.db, f.series_id, ep)
            .await
            .unwrap();
        let restored = history.iter().find(|h| h.state == "completed").unwrap();
        assert_eq!(
            restored.file_name,
            f.video.file_name().unwrap().to_str().unwrap()
        );
        assert_eq!(
            restored.release_title,
            format!(
                "Season 01/{}",
                f.video.file_name().unwrap().to_str().unwrap()
            )
        );
        assert!(history.iter().any(|h| h.state == "removed"));
    }
}

#[tokio::test]
async fn cancel_disabled_client_upgrade_preserves_existing_file_and_completed_history() {
    for pending_tag in [false, true] {
        let f = Fixture::new().await;
        let candidate =
            seed_grabbed_torrent(&f.db, f.series_id, "candidate", "Wrong reboot", &[6]).await;
        sqlx::query("INSERT INTO episode_grab_history (series_id, episode_number, quality_tag, release_title, state) VALUES (?, 6, 'WEBDL-1080p', 'Wrong reboot', 'grabbed')")
            .bind(f.series_id).execute(&f.db).await.unwrap();
        if pending_tag {
            sqlx::query("UPDATE episode_quality_tags SET state = 'grabbed', release_title = 'Wrong reboot' WHERE series_id = ? AND episode_number = 6")
                .bind(f.series_id).execute(&f.db).await.unwrap();
        }
        let state = build_test_app_state(f.db.clone(), None);
        let (status, body) = episodes::cancel_pending_episode(State(state), Path((1519, 6))).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(body.0["cancelled"], 1);
        f.assert_library_bytes();
        let states: Vec<(i64, String)> =
            sqlx::query_as("SELECT id, state FROM grabbed_torrents ORDER BY id")
                .fetch_all(&f.db)
                .await
                .unwrap();
        assert_eq!(
            states,
            vec![
                (f.grab_id, "imported".into()),
                (candidate, "removed".into())
            ]
        );
        let history = episode_tags::get_grab_history(&f.db, f.series_id, 6)
            .await
            .unwrap();
        assert!(
            history
                .iter()
                .any(|h| h.release_title == "Show" && h.state == "completed")
        );
        assert!(
            history
                .iter()
                .any(|h| h.release_title == "Wrong reboot" && h.state == "removed")
        );
        let tags = episode_tags::get_for_series(&f.db, f.series_id)
            .await
            .unwrap();
        assert_eq!(tags[&7].state, "completed");
        if pending_tag {
            assert!(!tags.contains_key(&6));
        } else {
            assert_eq!(tags[&6].state, "completed");
        }
    }
}

#[tokio::test]
async fn cancel_without_pending_owner_still_repairs_imported_tag_drift() {
    let f = Fixture::new().await;
    sqlx::query("UPDATE episode_quality_tags SET state = 'grabbed' WHERE series_id = ? AND episode_number = 6")
        .bind(f.series_id).execute(&f.db).await.unwrap();
    let state = build_test_app_state(f.db.clone(), None);
    let (status, body) = episodes::cancel_pending_episode(State(state), Path((1519, 6))).await;
    assert_eq!(status, axum::http::StatusCode::OK);
    assert_eq!(body.0["cancelled"], 1);
    f.assert_library_bytes();
    let state: String = sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
        .bind(f.grab_id)
        .fetch_one(&f.db)
        .await
        .unwrap();
    assert_eq!(state, "removed");
    assert!(
        !episode_tags::get_for_series(&f.db, f.series_id)
            .await
            .unwrap()
            .contains_key(&6)
    );
}

#[tokio::test]
async fn restore_retains_import_locks_and_retags_after_request_disconnect() {
    disconnected_restore(false).await;
}

async fn disconnected_restore(stopping: bool) {
    let f = Fixture::new().await;
    let outcome = bin::recycle(
        &f.db,
        &f.bin,
        RecycleKind::Episode,
        Some(f.series_id),
        "Show",
        &f.video,
    )
    .await
    .unwrap();
    let RecycleOutcome::Recycled { entry_id } = outcome else {
        panic!("expected recoverable entry");
    };
    for ep in [6, 7] {
        episode_tags::clear_episode_tag(&f.db, f.series_id, ep)
            .await
            .unwrap();
        episode_tags::mark_grab_history_removed(&f.db, f.series_id, ep)
            .await
            .unwrap();
    }
    let entry = bin::find_entry(&f.bin, &entry_id).await.unwrap().unwrap();
    let copy = PausedCopy::at(&entry.dir.join(f.video.file_name().unwrap()));
    let state = build_test_app_state(f.db.clone(), None);
    let request = tokio::spawn(recycle::restore(State(state), Path(entry_id.clone())));
    tokio::time::timeout(Duration::from_secs(10), copy.wait())
        .await
        .unwrap();
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    if stopping {
        stop_with_copy_pending(&f, "-INT").await;
    }
    assert!(
        crate::services::post_processing::POST_PROC_LOCK
            .try_lock()
            .is_err(),
        "restore must retain post-processing lock after disconnect"
    );
    assert!(
        crate::services::manual_import::import::IMPORT_LOCK
            .try_lock()
            .is_err(),
        "restore must retain manual-import lock after disconnect"
    );
    copy.release();
    if stopping {
        shutdown::drain().await;
    }
    f.wait_for_log("Restored from recycle bin").await;

    // Reacquiring both locks also waits for the complete owned task.
    let _post_proc = crate::services::post_processing::POST_PROC_LOCK
        .lock()
        .await;
    let _manual_import = crate::services::manual_import::import::IMPORT_LOCK
        .lock()
        .await;
    f.assert_library_bytes();
    let events = crate::models::library_activity::recent(&f.db, &[f.series_id], None)
        .await
        .unwrap();
    assert_eq!(events.iter().filter(|e| e.action == "Restored").count(), 1);
    assert!(bin::find_entry(&f.bin, &entry_id).await.unwrap().is_none());
    let tags = episode_tags::get_for_series(&f.db, f.series_id)
        .await
        .unwrap();
    for ep in [6, 7] {
        assert_eq!(tags[&ep].state, "completed");
        let history = episode_tags::get_grab_history(&f.db, f.series_id, ep)
            .await
            .unwrap();
        assert!(history.iter().any(|h| h.state == "completed"));
        assert!(history.iter().any(|h| h.state == "removed"));
    }
}

// Signal handling and closing admission are process-wide. Always isolate
// them from other tests, including under cargo test's shared runtime.
#[tokio::test]
async fn shutdown_drains_disconnected_delete_and_restore() {
    let (_, module) = module_path!().split_once("::").unwrap();
    let test = format!("{module}::signal_during_copy");
    for operation in ["delete", "restore", "tick"] {
        let output = tokio::time::timeout(
            Duration::from_secs(30),
            tokio::process::Command::new(std::env::current_exe().unwrap())
                .args(["--ignored", "--exact", &test, "--nocapture"])
                .env("RYOKAN_TEST_SHUTDOWN_COPY", operation)
                .kill_on_drop(true)
                .output(),
        )
        .await
        .expect("shutdown stalled")
        .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{operation} failed with {}\n{stdout}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[ignore = "subprocess of shutdown_drains_disconnected_delete_and_restore"]
#[tokio::test]
async fn signal_during_copy() {
    match std::env::var("RYOKAN_TEST_SHUTDOWN_COPY").as_deref() {
        Ok("tick") => {
            shutdown::listen().unwrap();
            let tick = shutdown::admit().unwrap();
            send_stop("-TERM").await;
            assert!(futures_util::poll!(std::pin::pin!(shutdown::drain())).is_pending());
            // Work that was already admitted can hand off its final writes
            // to a child even when the signal arrived just before the spawn.
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            drop(shutdown::spawn(rx));
            drop(tick);
            assert!(futures_util::poll!(std::pin::pin!(shutdown::drain())).is_pending());
            tx.send(()).unwrap();
            shutdown::drain().await;
        }
        Ok("delete") => disconnected_delete(true).await,
        Ok("restore") => disconnected_restore(true).await,
        _ => panic!("run via shutdown_drains_disconnected_delete_and_restore"),
    }
}

async fn stop_with_copy_pending(f: &Fixture, signal: &str) {
    use axum::response::IntoResponse;
    shutdown::listen().unwrap();
    let state = build_test_app_state(f.db.clone(), None);
    let _job = state.progress.register("idle".into()).await;
    let response = crate::handlers::progress::stream_progress(State(state), Path("idle".into()))
        .await
        .unwrap()
        .into_response();
    let mut stream = std::pin::pin!(axum::body::to_bytes(response.into_body(), 4096));
    assert!(futures_util::poll!(&mut stream).is_pending());

    send_stop(signal).await;
    assert!(stream.await.unwrap().is_empty(), "idle progress must close");
    // Only the disconnected operation is keeping shutdown open now.
    assert!(futures_util::poll!(std::pin::pin!(shutdown::drain())).is_pending());
}

async fn send_stop(signal: &str) {
    assert!(
        tokio::process::Command::new("kill")
            .args([signal, &std::process::id().to_string()])
            .status()
            .await
            .unwrap()
            .success()
    );
    shutdown::requested().await;
    assert!(shutdown::admit().is_none());
}
