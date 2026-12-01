use super::*;
use crate::models::grabbed_torrents::migration_replay::{ReplayFile, ReplayPlan};
use crate::models::{config, media_probe_cache, reviewed_pack};
use crate::services::{media, media_info};

#[tokio::test]
async fn reviewed_pack_holds_the_tv_run_until_every_file_passes() {
    let _guard = POST_PROC_TEST_SERIALIZER.lock().await;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let downloads = root.join("downloads");
    let library = root.join("library");
    std::fs::create_dir(&downloads).unwrap();
    std::fs::create_dir(&library).unwrap();
    let filenames = ["Example Series - 01.mkv", "Example Series - 02'.mkv"];
    for name in filenames {
        std::fs::write(downloads.join(name), [0; 100]).unwrap();
    }
    let db = in_memory_pool().await;
    let cfg = config::Config {
        post_processing_enabled: true,
        post_processing_mode: "hardlink".into(),
        media_root: library.to_string_lossy().into_owned(),
        media_requirements_enabled: true,
        required_audio_languages: "ja".into(),
        required_subtitle_languages: "en".into(),
        ..config::Config::default()
    };
    config::save_config(&db, &cfg).await.unwrap();
    let sid = seed_series(&db, 101, "Example Series").await;
    sqlx::query("UPDATE series SET episodes=2,format='TV' WHERE id=?")
        .bind(sid)
        .execute(&db)
        .await
        .unwrap();
    let hash = "a".repeat(40);
    let gid = grabbed_torrents::record_grab(&db, &hash, "Example pack", sid, &[1], true)
        .await
        .unwrap()
        .unwrap();
    sqlx::query(
        "UPDATE grabbed_torrents SET download_client_id=1,verification='verified' WHERE id=?",
    )
    .bind(gid)
    .execute(&db)
    .await
    .unwrap();
    let grab = grabbed_torrents::get_by_id(&db, gid)
        .await
        .unwrap()
        .unwrap();
    let mut native: Vec<_> = filenames.iter().map(|name| complete_file(name)).collect();
    native.push(DownloadFile {
        wanted: false,
        ..complete_file("Separate movie.mkv")
    });
    let routes = filenames
        .iter()
        .enumerate()
        .map(|(index, name)| ReplayFile {
            name: (*name).into(),
            series_id: sid,
            anilist_id: 101,
            season: 1,
            first: index as i32 + 1,
            last: index as i32 + 1,
            title: String::new(),
            resolution: "1080p".into(),
            source: String::new(),
            release_group: String::new(),
        })
        .collect();
    let plan = reviewed_pack::Plan {
        version: 1,
        parent: sid,
        parent_episode_count: 2,
        client_id: 1,
        hash: hash.clone(),
        grabbed_at: grab.grabbed_at,
        manifest: native.iter().map(|f| (f.name.clone(), f.size)).collect(),
        routes: ReplayPlan {
            version: 1,
            files: routes,
        },
        sidecars: Default::default(),
        incumbents: Default::default(),
        approved_movies: Vec::new(),
    };
    reviewed_pack::save(&db, gid, &plan).await.unwrap();
    let client: Arc<dyn DownloadClient> = Arc::new(BatchClient::new(
        complete_torrent(&hash, &downloads),
        native,
    ));
    let state = build_test_app_state(db.clone(), Some(client));
    for ready in [false, true] {
        for (index, name) in filenames.iter().enumerate() {
            let path = downloads.join(name);
            let info = media_info::FileIdentity::from_metadata(&path.metadata().unwrap()).unwrap();
            let language = if index == 0 || ready { "eng" } else { "jpn" };
            let facts = serde_json::json!({
                "streams":[
                    {"index":0,"codec_type":"video","codec_name":"h264","width":1920,"height":1080},
                    {"index":1,"codec_type":"audio","codec_name":"aac","tags":{"language":"jpn"}},
                    {"index":2,"codec_type":"subtitle","codec_name":"ass","tags":{"language":language}}
                ],
                "format":{"duration":"1440"}
            });
            media_probe_cache::upsert_identified(
                &db,
                &path.to_string_lossy(),
                &info.cache_key(),
                100,
                &facts.to_string(),
            )
            .await;
        }
        post_processing::run_once(&state).await;
        let files = media::scan_series_folder(&cfg.media_root, "Example Series").await;
        if ready {
            assert_eq!(grab_state(&db, gid).await, "imported");
            assert_eq!(
                files
                    .iter()
                    .map(|f| f.episode_number)
                    .collect::<std::collections::BTreeSet<_>>(),
                [1, 2].into()
            );
        } else {
            assert_eq!(grab_state(&db, gid).await, "pending");
            assert!(files.is_empty());
            let reason: String = sqlx::query_scalar(
                "SELECT reason FROM library_activity WHERE action='Held' AND grab_id=?",
            )
            .bind(gid)
            .fetch_one(&db)
            .await
            .unwrap();
            assert!(reason.contains("TV episode 2 did not pass"));
        }
    }
}
