use super::*;
use crate::models::{config, episode_tags, media_probe_cache};
use crate::services::media_info::FileIdentity;
use crate::services::post_processing::audio_language;
use crate::services::post_processing::subtitle_guard::unlabelled;
use crate::services::release_numbering::ReleaseMapping;
use crate::services::source_numbering::{DomainEntry, prepare_review, tests::domain};

const TITLE: &str = "Quiet Horizon";
const PACK: &str = "Quiet Horizon Complete";
const HASH: &str = "84e45958ef207c4d12b513c9c325d4e5787a0761";

struct Fixture {
    _temp: tempfile::TempDir,
    state: crate::AppState,
    client: Arc<BatchClient>,
    library: PathBuf,
    sid: i64,
}

async fn receipts(db: &sqlx::SqlitePool) -> (String, String) {
    sqlx::query_as(
        "SELECT imported_episode_coverage,imported_source_paths FROM grabbed_torrents
        WHERE state='imported' AND import_mode='partial'",
    )
    .fetch_one(db)
    .await
    .unwrap()
}

async fn fixture(real_track: bool) -> Fixture {
    pack(real_track, false).await
}

async fn pack(real_track: bool, audio: bool) -> Fixture {
    make_pack(real_track, audio.then_some(2)).await
}

async fn make_pack(real_track: bool, mislabeled_from: Option<i32>) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let downloads = root.join("downloads");
    let library = root.join("library");
    std::fs::create_dir(&downloads).unwrap();
    std::fs::create_dir(&library).unwrap();
    let db = in_memory_pool().await;
    config::save_config(
        &db,
        &config::Config {
            post_processing_enabled: true,
            post_processing_mode: "hardlink".into(),
            media_root: library.to_string_lossy().into_owned(),
            media_requirements_enabled: true,
            required_audio_languages: "ja".into(),
            required_subtitle_languages: "en".into(),
            minimum_subtitle_check: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let provider = 9_000_123;
    let sid = seed_series(&db, provider, TITLE).await;
    sqlx::query("UPDATE series SET format='TV', status='FINISHED', episodes=3")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO download_clients(id,name,kind,url) VALUES(1,'Original','qbittorrent','http://localhost')").execute(&db).await.unwrap();
    let names: Vec<_> = (1..=3).map(|ep| format!("{TITLE} - {ep:02}.mkv")).collect();
    let proof = prepare_review(
        domain(
            provider,
            TITLE,
            3,
            vec![DomainEntry {
                anilist_id: provider,
                title: TITLE.into(),
                format: "TV".into(),
                episodes: Some(3),
                provider_episodes: None,
            }],
        ),
        HASH,
        &names,
        provider,
    )
    .unwrap()
    .confirm(&names)
    .unwrap();
    crate::models::source_numbering::save_reviewed(&db, &proof)
        .await
        .unwrap();
    let mapping = ReleaseMapping::from_bound_source(&proof)
        .unwrap()
        .into_missing_backfill()
        .unwrap();
    grabbed_torrents::record_grab_with_release_mapping(
        &db,
        HASH,
        PACK,
        sid,
        &[1, 2, 3],
        true,
        Some(&mapping),
    )
    .await
    .unwrap()
    .unwrap();
    sqlx::query("UPDATE grabbed_torrents SET verification='verified',download_client_id=1,grabbed_at=datetime('now','-15 minutes')").execute(&db).await.unwrap();
    let mut files = vec![];
    for (index, name) in names.iter().enumerate() {
        let ep = index as i32 + 1;
        let quality = crate::services::source::classify_release_sync(PACK, None);
        episode_tags::record_grab(&db, sid, ep, &quality, PACK, "", 100, true)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO episode_monitor_state(series_id,episode_number,monitored) VALUES(?,?,1)",
        )
        .bind(sid)
        .bind(ep)
        .execute(&db)
        .await
        .unwrap();
        let path = downloads.join(name);
        let mislabeled = mislabeled_from.is_some_and(|first| ep >= first);
        if real_track && ep == 2 || mislabeled {
            let text = root.join("dialogue.srt");
            std::fs::write(&text, unlabelled::tests::english()).unwrap();
            assert!(
                std::process::Command::new("ffmpeg")
                    .args([
                        "-nostdin",
                        "-v",
                        "error",
                        "-f",
                        "lavfi",
                        "-i",
                        "color=s=1280x720:r=1/15:d=1440",
                        "-f",
                        "lavfi",
                        "-i",
                        "anullsrc=r=8000:cl=mono:d=1440",
                        "-i"
                    ])
                    .arg(text)
                    .args([
                        "-map",
                        "0:v",
                        "-map",
                        "1:a",
                        "-map",
                        "2:s",
                        "-threads",
                        "1",
                        "-c:v",
                        "mpeg4",
                        "-c:a",
                        "aac",
                        "-c:s",
                        "ass",
                        "-metadata:s:a:0",
                        if mislabeled {
                            "language=zho"
                        } else {
                            "language=jpn"
                        },
                        "-metadata:s:s:0",
                        if mislabeled {
                            "language=eng"
                        } else {
                            "language=und"
                        }
                    ])
                    .arg(&path)
                    .status()
                    .unwrap()
                    .success()
            );
        } else {
            std::fs::write(&path, [ep as u8; 100]).unwrap();
        }
        let identity = FileIdentity::from_metadata(&path.metadata().unwrap()).unwrap();
        let language = if ep == 2 { "und" } else { "eng" };
        let facts = serde_json::json!({"streams":[
            {"index":0,"codec_type":"video","codec_name":"mpeg4","width":1280,"height":720},
            {"index":1,"codec_type":"audio","codec_name":"aac","tags":{"language":"jpn"}},
            {"index":2,"codec_type":"subtitle","codec_name":"ass","tags":{"language":language}}
        ],"format":{"duration":"1440"}});
        media_probe_cache::upsert_identified(
            &db,
            &path.to_string_lossy(),
            &identity.cache_key(),
            identity.size as i64,
            &facts.to_string(),
        )
        .await;
        if mislabeled {
            // Use real probe data and real media for both stream-copy passes.
            sqlx::query("DELETE FROM media_probe_cache WHERE path=?")
                .bind(path.to_string_lossy())
                .execute(&db)
                .await
                .unwrap();
        } else if ep == 2 {
            unlabelled::tests::timed_out(&identity);
        }
        files.push(DownloadFile {
            size: identity.size as i64,
            ..complete_file(name)
        });
    }
    let client = Arc::new(BatchClient::new(complete_torrent(HASH, &downloads), files));
    let state = build_test_app_state(db.clone(), Some(client.clone()));
    post_processing::run_once(&state).await;
    if mislabeled_from.is_some() {
        return Fixture {
            _temp: temp,
            state,
            client,
            library,
            sid,
        };
    }
    assert_eq!(receipts(&db).await.0, format!("{{\"{sid}\":[1,3]}}"));
    let reason: String = sqlx::query_scalar(
        "SELECT reason FROM library_activity WHERE operation_key GLOB 'subtitle-hold:*'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(reason, post_processing::subtitle_guard::timeout_reason());
    post_processing::run_once(&state).await;
    assert_eq!(collect_files(&library, "mkv").len(), 2);
    sqlx::raw_sql(
        "UPDATE episode_grab_history SET grabbed_at=datetime('now','-14 minutes');
        UPDATE media_probe_cache SET cached_at=datetime('now','-12 minutes');
        UPDATE library_activity SET occurred_at=datetime('now','-10 minutes') WHERE action='Held';",
    )
    .execute(&db)
    .await
    .unwrap();
    Fixture {
        _temp: temp,
        state,
        client,
        library,
        sid,
    }
}

fn ffmpeg_available() -> bool {
    std::process::Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success())
}

#[tokio::test]
async fn retained_retry_imports_only_the_gap_and_preserves_receipts() {
    if !ffmpeg_available() {
        return;
    }
    let _guard = POST_PROC_TEST_SERIALIZER.lock().await;
    let Fixture {
        _temp,
        state,
        client,
        library,
        sid,
    } = fixture(true).await;
    let before = receipts(&state.db).await;
    let old: Vec<String> = serde_json::from_str(&before.1).unwrap();
    let restarted = build_test_app_state(state.db.clone(), Some(client.clone()));
    let server = crate::services::jellyfin::tests::capture_updates(&restarted, 204).await;
    post_processing::run_once(&restarted).await;
    let after = receipts(&state.db).await;
    assert_eq!(
        after.0,
        format!("{{\"{sid}\":[1,2,3]}}"),
        "{:?}",
        sqlx::query_as::<_, (String, String)>("SELECT action,reason FROM library_activity")
            .fetch_all(&state.db)
            .await
            .unwrap()
    );
    let sources: Vec<String> = serde_json::from_str(&after.1).unwrap();
    assert_eq!(sources.len(), 3);
    assert!(sources.starts_with(&old));
    assert!(sources[2].ends_with("Quiet Horizon - 02.mkv"));
    assert!(sources.iter().all(|p| Path::new(p).is_file()));
    assert_eq!(collect_files(&library, "mkv").len(), 3);
    let tracks = collect_files(&library, "srt");
    assert_eq!(tracks.len(), 1);
    assert!(tracks[0].ends_with(".en.srt"));
    let states: Vec<String> = sqlx::query_scalar("SELECT state FROM episode_quality_tags")
        .fetch_all(&state.db)
        .await
        .unwrap();
    assert_eq!(states, ["completed"; 3]);
    post_processing::run_once(&restarted).await;
    assert_eq!(receipts(&state.db).await, after);
    let history:Vec<i32>=sqlx::query_scalar("SELECT episode_number FROM episode_grab_history WHERE state='completed' ORDER BY episode_number").fetch_all(&state.db).await.unwrap();
    assert_eq!(history, [1, 2, 3]);
    assert_eq!(client.writes.load(Ordering::SeqCst), 0);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "the next idle pass must send nothing");
    assert_eq!(requests[0].url.path(), "/jf/Library/Media/Updated");
    let body = requests[0].body_json::<serde_json::Value>().unwrap();
    let path = Path::new(body["Updates"][0]["Path"].as_str().unwrap());
    assert!(path.starts_with(library.join(TITLE)) && path.is_file());
    assert!(path.with_extension("en.srt").is_file());
    assert_eq!(
        body,
        serde_json::json!({"Updates":[{"Path":path,"UpdateType":"Created"}]})
    );
}

async fn attempts(db: &sqlx::SqlitePool) -> Vec<String> {
    sqlx::query_scalar("SELECT operation_key FROM library_activity WHERE operation_key GLOB 'subtitle-retry:*' ORDER BY id")
        .fetch_all(db).await.unwrap()
}

#[tokio::test]
async fn retained_retry_backs_off_across_client_outages_and_stops() {
    let _guard = POST_PROC_TEST_SERIALIZER.lock().await;
    let f = fixture(false).await;
    let db = &f.state.db;
    let before = receipts(db).await;
    let unavailable = Arc::new(BatchClient {
        file_list_unavailable: true,
        ..BatchClient::new(f.client.torrent.clone(), f.client.files.clone())
    });
    let state = build_test_app_state(db.clone(), Some(unavailable.clone()));
    for (number, suffix) in [":1", ":2", ":done"].into_iter().enumerate() {
        post_processing::run_once(&state).await;
        post_processing::run_once(&state).await;
        let keys = attempts(db).await;
        assert_eq!(keys.len(), number + 1);
        assert!(keys[number].ends_with(suffix));
        sqlx::query("UPDATE library_activity SET occurred_at=datetime('now','-61 minutes') WHERE operation_key GLOB 'subtitle-retry:*'").execute(db).await.unwrap();
    }
    post_processing::run_once(&state).await;
    assert_eq!(attempts(db).await.len(), 3);
    assert_eq!(receipts(db).await, before);
    assert_eq!(unavailable.writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn retained_retry_honors_user_choices_and_rejects_changed_selection_or_source() {
    let _guard = POST_PROC_TEST_SERIALIZER.lock().await;
    for change_selection in [true, false] {
        let f = fixture(false).await;
        let db = &f.state.db;
        let before = receipts(db).await;
        sqlx::query("UPDATE episode_monitor_state SET monitored=0")
            .execute(db)
            .await
            .unwrap();
        post_processing::run_once(&f.state).await;
        sqlx::raw_sql("UPDATE episode_monitor_state SET monitored=1;UPDATE episode_quality_tags SET manual_override=1;").execute(db).await.unwrap();
        post_processing::run_once(&f.state).await;
        assert!(attempts(db).await.is_empty());
        sqlx::query("UPDATE episode_quality_tags SET manual_override=0")
            .execute(db)
            .await
            .unwrap();
        let mut files = f.client.files.clone();
        if change_selection {
            files[0].wanted = false;
        } else {
            let path = Path::new(&f.client.torrent.save_path).join(&files[1].name);
            std::fs::remove_file(&path).unwrap();
            std::fs::write(&path, [7u8; 100]).unwrap();
        }
        let changed = Arc::new(BatchClient::new(f.client.torrent.clone(), files));
        let state = build_test_app_state(db.clone(), Some(changed.clone()));
        post_processing::run_once(&state).await;
        assert!(matches!(attempts(db).await.as_slice(),[key] if key.ends_with(":done")));
        assert_eq!(receipts(db).await, before);
        assert_eq!(collect_files(&f.library, "mkv").len(), 2);
        assert_eq!(changed.writes.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn retained_retry_preserves_new_files_and_applies_current_audio_and_quality() {
    if !ffmpeg_available() {
        return;
    }
    let _guard = POST_PROC_TEST_SERIALIZER.lock().await;
    for conflict in ["mkv", "en.srt", "audio", "quality"] {
        let f = fixture(true).await;
        let db = &f.state.db;
        let before = receipts(db).await;
        let season = f.library.join(TITLE).join("Season 01");
        let target = season.join(
            collect_files(&season, "mkv")
                .into_iter()
                .find(|p| p.contains("E01"))
                .unwrap()
                .replace("E01", "E02"),
        );
        let path = target.with_extension(conflict);
        if conflict == "audio" {
            sqlx::query("UPDATE config SET required_audio_languages='de'")
                .execute(db)
                .await
                .unwrap();
        } else if conflict == "quality" {
            sqlx::query("UPDATE config SET minimum_resolution='1080'")
                .execute(db)
                .await
                .unwrap();
        } else {
            std::fs::write(&path, "my existing file").unwrap();
        }
        post_processing::run_once(&f.state).await;
        if matches!(conflict, "mkv" | "en.srt") {
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "my existing file");
        }
        if conflict != "mkv" {
            assert!(!target.exists());
        }
        assert!(matches!(attempts(db).await.as_slice(),[key] if key.ends_with(":done")));
        assert_eq!(receipts(db).await, before);
        assert_eq!(f.client.writes.load(Ordering::SeqCst), 0);
    }
}

async fn verification_events(db: &sqlx::SqlitePool) -> Vec<(String, String)> {
    sqlx::query_as("SELECT action,reason FROM library_activity ORDER BY id")
        .fetch_all(db)
        .await
        .unwrap()
}

#[tokio::test]
async fn retained_audio_checks_one_failed_slot_at_a_time_without_client_writes() {
    if !ffmpeg_available() {
        return;
    }
    let _guard = POST_PROC_TEST_SERIALIZER.lock().await;
    let f = pack(true, true).await;
    let db = &f.state.db;
    let sid = f.sid;
    let (coverage, paths) = receipts(db).await;
    assert_eq!(
        coverage,
        format!("{{\"{sid}\":[1]}}"),
        "{:?}",
        verification_events(db).await
    );
    let sources: Vec<String> = serde_json::from_str(&paths).unwrap();
    let original = Path::new(&f.client.torrent.save_path).join(&f.client.files[1].name);
    let before = std::fs::read(&original).unwrap();
    let cfg = config::get_config(db).await.unwrap().unwrap();
    let retry = || post_processing::run_once(&f.state);
    audio_language::simulate(Some("ja"), async {
        assert!(
            post_processing::checking_audio(db, &cfg, sid, 2)
                .await
                .unwrap()
        );
        assert!(
            crate::services::recent_episodes::retry_policy(db, &cfg, sid, 2)
                .await
                .err()
                .unwrap()
                .contains("audio language check")
        );
        retry().await;
    })
    .await;
    assert_eq!(
        receipts(db).await.0,
        format!("{{\"{sid}\":[1,2]}}"),
        "{:?}",
        verification_events(db).await
    );
    let installed:String=sqlx::query_scalar("SELECT json_extract(detail,'$.installed_path') FROM library_activity WHERE action='Imported' AND json_extract(detail,'$.audio_verification.detected')='ja'").fetch_one(db).await.unwrap();
    let info = crate::services::media_info::inspect(db, Path::new(&installed))
        .await
        .unwrap();
    assert_eq!(info.audio[0].language.as_deref(), Some("ja"));
    assert_eq!(info.subtitles[0].language.as_deref(), Some("en"));
    assert_eq!(std::fs::read(&original).unwrap(), before);
    assert_ne!(
        info.identity,
        FileIdentity::from_metadata(&original.metadata().unwrap()).unwrap()
    );
    audio_language::simulate(Some("ja"), retry()).await;
    let after = receipts(db).await;
    assert_eq!(after.0, format!("{{\"{sid}\":[1,2,3]}}"));
    let merged: Vec<String> = serde_json::from_str(&after.1).unwrap();
    assert_eq!(merged.len(), 3);
    assert!(merged.starts_with(&sources));
    audio_language::simulate(None, retry()).await;
    assert_eq!(receipts(db).await, after);
    assert_eq!(collect_files(&f.library, "mkv").len(), 3);
    let history: Vec<i32>=sqlx::query_scalar("SELECT episode_number FROM episode_grab_history WHERE state='completed' ORDER BY episode_number").fetch_all(db).await.unwrap();
    assert_eq!(history, [1, 2, 3]);
    assert_eq!(f.client.writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn retained_audio_ambiguity_stays_held_but_real_mismatch_allows_another_source() {
    if !ffmpeg_available() {
        return;
    }
    let _guard = POST_PROC_TEST_SERIALIZER.lock().await;
    let f = pack(true, true).await;
    let db = &f.state.db;
    let cfg = config::get_config(db).await.unwrap().unwrap();
    let before = receipts(db).await;
    for lang in [None, Some("zh"), Some("ja")] {
        audio_language::simulate(lang, post_processing::run_once(&f.state)).await;
    }
    assert_eq!(receipts(db).await, before);
    assert_eq!(collect_files(&f.library, "mkv").len(), 1);
    let events = verification_events(db).await;
    assert!(
        events
            .iter()
            .any(|(a, r)| a == "Held" && r == audio_language::UNCERTAIN),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|(a, r)| a == "Checked" && r == audio_language::MISMATCH),
        "{events:?}"
    );
    assert!(
        crate::services::recent_episodes::retry_policy(db, &cfg, f.sid, 2)
            .await
            .is_err()
    );
    assert!(
        crate::services::recent_episodes::retry_policy(db, &cfg, f.sid, 3)
            .await
            .is_ok()
    );
    assert_eq!(f.client.writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn fresh_audio_correction_keeps_originals_out_of_cleanup_and_unverified_seeding() {
    if !ffmpeg_available() {
        return;
    }
    let _guard = POST_PROC_TEST_SERIALIZER.lock().await;
    let f = audio_language::simulate(Some("ja"), pack(true, true)).await;
    let db = &f.state.db;
    assert_eq!(
        collect_files(&f.library, "mkv").len(),
        3,
        "{:?}",
        verification_events(db).await
    );
    let mode: String = sqlx::query_scalar("SELECT import_mode FROM grabbed_torrents")
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(mode, "protected");
    assert_eq!(f.client.writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn fresh_audio_unresolved_pack_stops_after_one_check_per_slot() {
    if !ffmpeg_available() {
        return;
    }
    let _guard = POST_PROC_TEST_SERIALIZER.lock().await;
    let f = audio_language::simulate(None, make_pack(true, Some(1))).await;
    let db = &f.state.db;
    // A second pass would resolve every file if the detector ran again.
    audio_language::simulate(Some("ja"), post_processing::run_once(&f.state)).await;
    assert!(collect_files(&f.library, "mkv").is_empty());
    let count:i64=sqlx::query_scalar("SELECT COUNT(*) FROM library_activity WHERE operation_key GLOB 'audio-check:*' AND action='Held'").fetch_one(db).await.unwrap();
    assert_eq!(count, 3, "{:?}", verification_events(db).await);
    let status: String = sqlx::query_scalar("SELECT state FROM grabbed_torrents")
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(status, "pending");
    assert_eq!(f.client.writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn retained_audio_ineligible_minimum_does_not_block_replacement() {
    if !ffmpeg_available() {
        return;
    }
    let _guard = POST_PROC_TEST_SERIALIZER.lock().await;
    let f = pack(true, true).await;
    let db = &f.state.db;
    let before = receipts(db).await;
    sqlx::query("UPDATE config SET minimum_resolution='1080'")
        .execute(db)
        .await
        .unwrap();
    audio_language::simulate(Some("ja"), post_processing::run_once(&f.state)).await;
    assert_eq!(receipts(db).await, before);
    let events = verification_events(db).await;
    assert!(
        events
            .iter()
            .any(|(a, r)| a == "Checked" && r == audio_language::INELIGIBLE),
        "{events:?}"
    );
    let cfg = config::get_config(db).await.unwrap().unwrap();
    assert!(
        crate::services::recent_episodes::retry_policy(db, &cfg, f.sid, 2)
            .await
            .is_ok()
    );
    assert_eq!(f.client.writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn retained_audio_transient_failure_retries_once_but_exhaustion_stays_held() {
    if !ffmpeg_available() {
        return;
    }
    use audio_language::{EXECUTION, TIMEOUT, simulate_checks};
    let _guard = POST_PROC_TEST_SERIALIZER.lock().await;
    let f = pack(true, true).await;
    let db = &f.state.db;
    let run = || post_processing::run_once(&f.state);
    simulate_checks(&[Err(TIMEOUT), Ok("ja")], run()).await;
    let retry: String = sqlx::query_scalar(
        "SELECT json_extract(detail,'$.audio_verification.retried_after') FROM library_activity
         WHERE action='Imported' AND json_extract(detail,'$.episodes[0]')=2",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(retry, "timeout");
    let imported = receipts(db).await;
    assert_eq!(imported.0, format!("{{\"{}\":[1,2]}}", f.sid));
    simulate_checks(&[Err(EXECUTION), Err(TIMEOUT), Ok("ja")], run()).await;
    audio_language::simulate(Some("ja"), run()).await;
    assert_eq!(receipts(db).await, imported);
    assert!(
        verification_events(db)
            .await
            .iter()
            .any(|(a, r)| a == "Held" && r == TIMEOUT)
    );
    let cfg = config::get_config(db).await.unwrap().unwrap();
    assert!(
        crate::services::recent_episodes::retry_policy(db, &cfg, f.sid, 3)
            .await
            .is_err()
    );
    assert_eq!(f.client.writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn retained_audio_legacy_hold_requires_two_confirmations_and_is_never_erased() {
    if !ffmpeg_available() {
        return;
    }
    let _guard = POST_PROC_TEST_SERIALIZER.lock().await;
    let f = pack(true, true).await;
    let db = &f.state.db;
    let run = || post_processing::run_once(&f.state);
    for _ in 0..2 {
        audio_language::simulate(None, run()).await;
    }
    // Reproduce the unversioned receipts written by the previous detector.
    let old = sqlx::query("UPDATE library_activity SET detail=json_remove(detail,'$.audio_check_version','$.prior_hold')
        WHERE operation_key LIKE 'audio-retry:%:done' AND action='Held'").execute(db).await.unwrap();
    assert_eq!(old.rows_affected(), 2);
    let read = || {
        sqlx::query_as::<_,(i64,String)>("SELECT id,detail FROM library_activity WHERE operation_key LIKE 'audio-retry:%:done' ORDER BY id").fetch_all(db)
    };
    let prior = read().await.unwrap();
    let before = receipts(db).await;
    audio_language::simulate_checks(&[Ok("ja"), Ok("zh")], run()).await;
    assert_eq!(receipts(db).await, before);
    // A client outage before the second episode's confirmation has its
    // own wait marker. It must not consume the recheck or replace the hold.
    let offline = Arc::new(BatchClient {
        file_list_unavailable: true,
        ..BatchClient::new(f.client.torrent.clone(), f.client.files.clone())
    });
    let state = build_test_app_state(db.clone(), Some(offline.clone()));
    audio_language::simulate(Some("ja"), post_processing::run_once(&state)).await;
    audio_language::simulate(Some("ja"), run()).await;
    assert_eq!(offline.writes.load(Ordering::SeqCst), 0);
    assert_eq!(receipts(db).await, before);
    let delayed = sqlx::query(
        "UPDATE library_activity SET occurred_at=datetime('now','-16 minutes')
         WHERE operation_key LIKE 'audio-retry:%:3:recheck-wait'",
    )
    .execute(db)
    .await
    .unwrap();
    assert_eq!(delayed.rows_affected(), 1);
    audio_language::simulate_checks(&[Ok("ja"), Ok("ja")], run()).await;
    audio_language::simulate(Some("ja"), run()).await;
    assert_eq!(receipts(db).await.0, format!("{{\"{}\":[1,3]}}", f.sid));
    let confirmed:i64=sqlx::query_scalar("SELECT json_extract(detail,'$.audio_verification.confirmed_hold') FROM library_activity WHERE action='Imported' AND json_extract(detail,'$.episodes[0]')=3").fetch_one(db).await.unwrap();
    assert_eq!(confirmed, prior[1].0);
    assert_eq!(read().await.unwrap(), prior);
    assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM library_activity WHERE operation_key LIKE 'audio-retry:%:recheck' AND action='Held'").fetch_one(db).await.unwrap(),1);
    assert_eq!(f.client.writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn fresh_audio_retries_execution_but_never_retries_uncertain_speech() {
    if !ffmpeg_available() {
        return;
    }
    let _guard = POST_PROC_TEST_SERIALIZER.lock().await;
    let f = audio_language::simulate_checks(
        &[
            Err(audio_language::EXECUTION),
            Ok("ja"),
            Err(audio_language::UNCERTAIN),
            Ok("ja"),
        ],
        pack(true, true),
    )
    .await;
    audio_language::simulate(Some("ja"), post_processing::run_once(&f.state)).await;
    assert_eq!(collect_files(&f.library, "mkv").len(), 2);
    let retry:String=sqlx::query_scalar("SELECT json_extract(detail,'$.audio_verification.retried_after') FROM library_activity WHERE action='Imported' AND json_extract(detail,'$.episodes[0]')=2").fetch_one(&f.state.db).await.unwrap();
    assert_eq!(retry, "execution");
    assert_eq!(f.client.writes.load(Ordering::SeqCst), 0);
}
