use super::*;

#[tokio::test]
async fn selected_pack_import_preserves_exact_history_coverage_without_recaps() {
    use crate::models::{episode_tags, metadata_cache};
    use crate::services::anilist::AnimeDetail;

    let _guard = POST_PROC_TEST_SERIALIZER.lock().await;
    let temp = tempfile::tempdir().unwrap();
    let downloads = temp.path().join("downloads");
    let media = temp.path().join("media");
    std::fs::create_dir_all(&downloads).unwrap();
    std::fs::create_dir_all(&media).unwrap();
    let db = in_memory_pool().await;
    seed_config(&db, &media).await;
    let sid = seed_series(&db, 17074, "Monogatari Second Season").await;
    sqlx::query("UPDATE series SET format='TV',episodes=26 WHERE id=?")
        .bind(sid)
        .execute(&db)
        .await
        .unwrap();
    let detail = AnimeDetail {
        country_of_origin: None,
        release_date: None,
        is_adult: false,
        id: 17074,
        id_mal: None,
        title_romaji: "Monogatari Second Season".into(),
        title_english: "Monogatari Second Season".into(),
        title_native: String::new(),
        cover_url: String::new(),
        banner_url: String::new(),
        format: "TV".into(),
        status: "FINISHED".into(),
        status_display: "Finished".into(),
        episodes: Some(26),
        duration: Some(24),
        season: String::new(),
        season_year: Some(2013),
        end_year: Some(2013),
        description: String::new(),
        genres: Vec::new(),
        average_score: None,
        average_score_display: None,
        score_is_ten_point: false,
        score_class: String::new(),
        next_airing_episode: None,
        next_airing_at: None,
        synonyms: Vec::new(),
        streaming_episodes: Vec::new(),
        relations: Vec::new(),
    };
    metadata_cache::upsert(&db, sid, 17074, None, &detail)
        .await
        .unwrap();
    let selected: Vec<i32> = (1..=26).filter(|n| ![6, 11, 16].contains(n)).collect();
    let gid = grabbed_torrents::record_grab(
        &db,
        "selected-23-of-26",
        "[a-S_subs] Monogatari Second Season 1-26 (BDRip 1080p)",
        sid,
        &selected,
        true,
    )
    .await
    .unwrap()
    .unwrap();
    let files: Vec<_> = (1..=26)
        .map(|ep| {
            let name = format!("[a-s_subs]_monogatari_second_season_-_{ep:02}_-_arc_part_1.mkv");
            let mut file = complete_file(&name);
            file.wanted = ![6, 11, 16].contains(&ep);
            if file.wanted {
                std::fs::write(downloads.join(&name), format!("episode {ep}")).unwrap();
            } else {
                file.progress = 0.0;
            }
            file
        })
        .collect();
    let client = Arc::new(BatchClient::new(
        complete_torrent("selected-23-of-26", &downloads),
        files,
    ));
    let state = build_test_app_state(db.clone(), Some(client));
    post_processing::run_once(&state).await;
    assert_eq!(grab_state(&db, gid).await, "imported");
    let saved = grabbed_torrents::get_by_id(&db, gid)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        saved.episode_numbers, selected,
        "selected files own the batch history too"
    );
    assert_eq!(collect_files(&media, "mkv").len(), 23);
    let tags = episode_tags::get_for_series(&db, sid).await.unwrap();
    for ep in [6, 11, 16] {
        assert!(!tags.contains_key(&ep), "unwanted recap {ep} has no tag");
        let history: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM episode_grab_history WHERE series_id=? AND episode_number=?",
        )
        .bind(sid)
        .bind(ep)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(history, 0);
    }
    assert!(
        grabbed_torrents::get_series_routes(&db, gid)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn provider_episode_listing_with_a_season_pack_imports_only_the_unique_member() {
    use crate::services::release_numbering::ReleaseMapping;
    let _guard = POST_PROC_TEST_SERIALIZER.lock().await;
    let temp = tempfile::tempdir().unwrap();
    let downloads = temp.path().join("downloads");
    let media = temp.path().join("media");
    std::fs::create_dir_all(&downloads).unwrap();
    std::fs::create_dir_all(&media).unwrap();
    let db = in_memory_pool().await;
    seed_config(&db, &media).await;
    sqlx::query("UPDATE config SET post_processing_mode='hardlink'")
        .execute(&db)
        .await
        .unwrap();
    let sid = seed_series(&db, 9411, "North Sky Final Season").await;
    sqlx::query("UPDATE series SET format='TV',episodes=12 WHERE id=?")
        .bind(sid)
        .execute(&db)
        .await
        .unwrap();
    let hash = "9876543210987654321098765432109876543210";
    let gid = seed_grabbed_torrent(&db, sid, hash, "North Sky S04E08", &[8]).await;
    let mapping = ReleaseMapping::from_provider(9411, true, 4, 8, 8, "north sky".into()).unwrap();
    sqlx::query("UPDATE grabbed_torrents SET download_client_id=1,release_mapping=? WHERE id=?")
        .bind(serde_json::to_string(&mapping).unwrap())
        .bind(gid)
        .execute(&db)
        .await
        .unwrap();
    let names = [
        "North.Sky.S04E07.mkv",
        "North.Sky.S04E08.mkv",
        "North.Sky.S04E09.mkv",
    ];
    for name in names {
        std::fs::write(downloads.join(name), name).unwrap();
    }
    let client = Arc::new(BatchClient::new(
        complete_torrent(hash, &downloads),
        names.iter().map(|n| complete_file(n)).collect(),
    ));
    let state = build_test_app_state(db.clone(), Some(client.clone()));
    post_processing::run_once(&state).await;
    let result: (String,Option<String>,Option<String>,Option<String>)=sqlx::query_as("SELECT state,import_mode,imported_episode_coverage,import_wait FROM grabbed_torrents WHERE id=?").bind(gid).fetch_one(&db).await.unwrap();
    assert_eq!(result.0, "imported", "{result:?}");
    assert_eq!(result.1.as_deref(), Some("protected"));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&result.2.unwrap()).unwrap()[sid.to_string()],
        serde_json::json!([8])
    );
    assert_eq!(collect_files(&media, "mkv").len(), 1);
    assert!(names.iter().all(|name| downloads.join(name).is_file()));
    assert_eq!(client.deleted.load(Ordering::SeqCst), 0);
    let actual_shape: Vec<_> = (1..=30).map(|ep|format!(
        "North Sky S04e01-30 (1080p Ita Eng Jap h265 10bit Sub SPA) byGroup/North.Sky.S04e{ep:02}.Ita.Eng.Jap.1080p.h265.10bit.SubS.SPA-Group.mkv"
    )).collect();
    assert_eq!(
        mapping.provider_pack_member(actual_shape.iter().map(String::as_str), &[8]),
        Some(7)
    );
    for bad in [
        "North.Sky.S04E08v2.mkv",
        "North.Sky.S05E09.mkv",
        "Other.S04E09.mkv",
        "Side/North.Sky.S04E09.mkv",
        "North.Sky.S04E07-E09.mkv",
    ] {
        assert_eq!(
            mapping.provider_pack_member([names[1], bad].into_iter(), &[8]),
            None,
            "{bad}"
        );
    }
}

#[tokio::test]
async fn missing_native_file_list_retries_without_importing_unrelated_downloads() {
    let _guard = POST_PROC_TEST_SERIALIZER.lock().await;
    let temp = tempfile::tempdir().unwrap();
    let downloads = temp.path().join("downloads");
    let media = temp.path().join("media");
    std::fs::create_dir_all(&downloads).unwrap();
    std::fs::create_dir_all(&media).unwrap();
    let db = in_memory_pool().await;
    seed_config(&db, &media).await;
    let sid = seed_series(&db, 9410, "North Sky").await;
    let hash = "98fa543210987654321098765432109876543213";
    let gid = seed_grabbed_torrent(&db, sid, hash, "North Sky - 08", &[8]).await;
    let filename = "North Sky - 08.mkv";
    std::fs::write(downloads.join(filename), b"selected file").unwrap();
    std::fs::write(downloads.join("Other Show - 08.mkv"), b"another job").unwrap();
    for (unavailable, expected) in [
        (true, "Waiting for the client file list"),
        (false, "Waiting for the selected video files to be ready"),
    ] {
        let client = Arc::new(BatchClient {
            file_list_unavailable: unavailable,
            ..BatchClient::new(complete_torrent(hash, &downloads), vec![])
        });
        let state = build_test_app_state(db.clone(), Some(client.clone()));
        post_processing::run_once(&state).await;
        let wait: String = sqlx::query_scalar(
            "SELECT import_wait FROM grabbed_torrents WHERE id=? AND state='pending'",
        )
        .bind(gid)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(wait, expected);
        assert!(collect_files(&media, "mkv").is_empty());
        assert_eq!(client.deleted.load(Ordering::SeqCst), 0);
    }
    let client = Arc::new(BatchClient::new(
        complete_torrent(hash, &downloads),
        vec![complete_file(filename)],
    ));
    post_processing::run_once(&build_test_app_state(db.clone(), Some(client))).await;
    assert_eq!(grab_state(&db, gid).await, "imported");
    assert_eq!(collect_files(&media, "mkv").len(), 1);
    assert!(downloads.join("Other Show - 08.mkv").is_file());
}
