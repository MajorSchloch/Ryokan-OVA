use super::*;
use std::fs;
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{header, method, path},
};

#[tokio::test]
async fn companion_upgrade_waits_for_exact_ack_before_consuming_a_verified_source() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (root, downloads, media) = temp_dirs("companion-upgrade");
    let bin = root.join("recovery");
    let server = MockServer::start().await;
    let db = in_memory_pool().await;
    seed_config(&db, &media).await;
    sqlx::query("UPDATE config SET jellyfin_url=?,jellyfin_api_key='fixture',recycle_bin_path=?,required_subtitle_languages='en',post_processing_mode='move'")
        .bind(server.uri()).bind(bin.to_str().unwrap()).execute(&db).await.unwrap();
    let series = seed_series(&db, 9008, "Show").await;
    sqlx::query("INSERT INTO series_library_aliases(series_id,folder_name) VALUES(?, 'Alias')")
        .bind(series)
        .execute(&db)
        .await
        .unwrap();
    let (new_template, old_grab) = seed_imported_e05(&db, &media, series).await;
    let old = new_template.with_file_name("Show - 05.mkv");
    fs::rename(&new_template, &old).unwrap();
    fs::write(old.with_extension("nfo"), "old metadata").unwrap();
    fs::write(old.with_extension("en.srt"), "old dialogue").unwrap();
    fs::write(old.with_extension("de.ass"), "other cut").unwrap();
    let mut previous_handle = fs::File::open(&old).unwrap();
    let name = "Show - 05v2 (1080p).mkv";
    let source = downloads.join(name);
    let subtitle = source.with_extension("en.srt");
    fs::write(&source, b"new media bytes").unwrap();
    fs::write(
        &subtitle,
        "1\n00:00:00,000 --> 00:00:01,000\nNew dialogue\n",
    )
    .unwrap();
    let identity =
        crate::services::source_ffprobe::FileIdentity::from_metadata(&source.metadata().unwrap())
            .unwrap();
    crate::models::media_probe_cache::upsert_identified(&db,source.canonicalize().unwrap().to_str().unwrap(),&identity.cache_key(),identity.size as i64,
        r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"h264"},{"index":1,"codec_type":"audio","codec_name":"aac","tags":{"language":"jpn"}}]}"#).await;
    let grab = grabbed_torrents::record_grab(&db, "companion-upgrade", name, series, &[5], false)
        .await
        .unwrap()
        .unwrap();
    let client = Arc::new(BatchClient::new(
        complete_torrent("companion-upgrade", &downloads),
        vec![
            complete_file(name),
            complete_file(subtitle.file_name().unwrap().to_str().unwrap()),
        ],
    ));
    let state = build_test_app_state(db.clone(), Some(client.clone()));

    let original = old.clone();
    let attempts = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/RyokanCompanion/Replacement"))
        .and(header("Authorization", r#"MediaBrowser Token="fixture""#))
        .respond_with(move |req: &Request| {
            let body = req.body_json::<serde_json::Value>().unwrap();
            assert_eq!(body["alias"], "Alias");
            assert_eq!(body["sourceProviderId"], 9008);
            assert_eq!(body["episode"], 5);
            assert_eq!(body["previous"], "Season 01/Show - 05.mkv");
            assert_eq!(body["previousBytes"], 9);
            assert_eq!(body["stagedBytes"], 15);
            let staged = original
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join(body["staged"].as_str().unwrap());
            assert_eq!(fs::read(&staged).unwrap(), b"new media bytes");
            assert_eq!(fs::read(&original).unwrap(), b"old bytes");
            assert_eq!(
                fs::read(original.with_extension("en.srt")).unwrap(),
                b"old dialogue"
            );
            match attempts.fetch_add(1, Ordering::SeqCst) {
                0 => ResponseTemplate::new(409),
                1 => ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"status":"ready","nonce":"stale"})),
                2 | 4 => ResponseTemplate::new(503),
                _ => ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"status":"ready","nonce":body["nonce"]})),
            }
        })
        .expect(7)
        .mount(&server)
        .await;
    for expected in [1, 2, 3, 5] {
        post_processing::run_once(&state).await;
        let reason: Option<String> =
            sqlx::query_scalar("SELECT import_wait FROM grabbed_torrents WHERE id=?")
                .bind(grab)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            expected,
            "{reason:?}"
        );
        assert_eq!(grab_state(&db, grab).await, "pending");
        assert_eq!(grab_state(&db, old_grab).await, "imported");
        assert_eq!(client.deleted.load(Ordering::SeqCst), 0);
        assert!(source.exists() && subtitle.exists());
        assert_eq!(fs::read(&old).unwrap(), b"old bytes");
        assert!(!new_template.exists());
        assert!(
            crate::services::recycle::list_entries(bin.to_str().unwrap())
                .await
                .unwrap()
                .is_empty()
        );
        assert!(collect_files(&media, "ryokan-new").is_empty());
    }
    post_processing::run_once(&state).await;
    let reason: Option<String> =
        sqlx::query_scalar("SELECT import_wait FROM grabbed_torrents WHERE id=?")
            .bind(grab)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(
        grab_state(&db, grab).await,
        "imported",
        "last wait {reason:?} with {} requests",
        server.received_requests().await.unwrap().len()
    );
    assert_eq!(grab_state(&db, old_grab).await, "replaced");
    assert_eq!(fs::read(&old).unwrap(), b"new media bytes");
    assert!(
        fs::read_to_string(old.with_extension("en.srt"))
            .unwrap()
            .contains("New dialogue")
    );
    assert!(!old.with_extension("de.ass").exists());
    assert!(!new_template.exists() && !source.exists() && !subtitle.exists());
    assert!(collect_files(&media, "ryokan-new").is_empty());
    let saved = crate::services::recycle::list_entries(bin.to_str().unwrap())
        .await
        .unwrap();
    assert_eq!(saved.len(), 1);
    for (ext, bytes) in [
        ("mkv", "old bytes"),
        ("nfo", "old metadata"),
        ("en.srt", "old dialogue"),
        ("de.ass", "other cut"),
    ] {
        assert_eq!(
            fs::read_to_string(
                saved[0]
                    .dir
                    .join(old.with_extension(ext).file_name().unwrap())
            )
            .unwrap(),
            bytes
        );
    }
    // A stream that already opened the original retains its bytes.
    assert_eq!(
        std::io::read_to_string(&mut previous_handle).unwrap(),
        "old bytes"
    );
    let receipts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jellyfin_retirements")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(receipts, 0);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn companion_upgrade_retries_only_the_deferred_pack_slot() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (root, downloads, media) = temp_dirs("companion-pack");
    let server = MockServer::start().await;
    let db = in_memory_pool().await;
    seed_config(&db, &media).await;
    sqlx::query("UPDATE config SET jellyfin_url=?,jellyfin_api_key='fixture',post_processing_mode='hardlink'")
        .bind(server.uri()).execute(&db).await.unwrap();
    let series = seed_series(&db, 9008, "Show").await;
    sqlx::query("INSERT INTO series_library_aliases(series_id,folder_name) VALUES(?, 'Alias')")
        .bind(series)
        .execute(&db)
        .await
        .unwrap();
    let (first, old_grab) = seed_imported_e05(&db, &media, series).await;
    let second = first.with_file_name("Show - S01E06.mkv");
    fs::write(&second, "old second").unwrap();
    let names = ["Show - 05v2 (1080p).mkv", "Show - 06v2 (1080p).mkv"];
    for name in names {
        fs::write(downloads.join(name), name).unwrap();
    }
    let grab = grabbed_torrents::record_grab(
        &db,
        "companion-pack",
        "Show 05-06 pack",
        series,
        &[5, 6],
        true,
    )
    .await
    .unwrap()
    .unwrap();
    let client = Arc::new(BatchClient::new(
        complete_torrent("companion-pack", &downloads),
        names.iter().map(|n| complete_file(n)).collect(),
    ));
    let state = build_test_app_state(db.clone(), Some(client));
    let calls = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/RyokanCompanion/Replacement"))
        .respond_with(move |req: &Request| {
            let body = req.body_json::<serde_json::Value>().unwrap();
            let n = calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(body["episode"], if n == 0 { 5 } else { 6 });
            if n == 1 {
                return ResponseTemplate::new(409);
            }
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"status":"ready","nonce":body["nonce"]}))
        })
        .expect(3)
        .mount(&server)
        .await;
    post_processing::run_once(&state).await;
    assert_eq!(grab_state(&db, grab).await, "pending");
    assert_eq!(grab_state(&db, old_grab).await, "replaced");
    assert_eq!(fs::read_to_string(&first).unwrap(), names[0]);
    assert_eq!(fs::read_to_string(&second).unwrap(), "old second");
    for expected in [vec![5], vec![5, 6]] {
        if expected.len() == 2 {
            post_processing::run_once(&state).await;
        }
        let coverage: String =
            sqlx::query_scalar("SELECT imported_episode_coverage FROM grabbed_torrents WHERE id=?")
                .bind(grab)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&coverage).unwrap()[series.to_string()],
            serde_json::json!(expected)
        );
    }
    let reason: Option<String> =
        sqlx::query_scalar("SELECT import_wait FROM grabbed_torrents WHERE id=?")
            .bind(grab)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(
        grab_state(&db, grab).await,
        "imported",
        "last wait {reason:?} with {} requests",
        server.received_requests().await.unwrap().len()
    );
    assert_eq!(fs::read_to_string(&second).unwrap(), names[1]);
    assert!(collect_files(&media, "ryokan-new").is_empty());
    fs::remove_dir_all(root).unwrap();
}
