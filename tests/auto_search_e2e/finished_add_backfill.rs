use super::*;
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use ryokan::models::{config, metadata_cache, series};
use serde_json::json;
use tower::ServiceExt;

#[rstest::rstest]
#[case::provider_numbering(false, false)]
#[case::part_relative_numbering(true, false)]
#[case::search_existing_partial_season(false, true)]
#[tokio::test]
async fn add_completed_split_season_imports_the_next_verified_pack(
    #[case] part_relative: bool,
    #[case] existing_series: bool,
) {
    let _gate = ENV_LOCK.lock().await;
    let title = "Example Walls Season 3 Part 2";
    let heading = if part_relative {
        format!("{title} - 01 ~ 10")
    } else {
        format!("{title} (13-22)")
    };
    let files = if part_relative {
        let folder = format!("[Fixture] {heading} [1080p]");
        (1..=10)
            .map(|episode| format!("{folder}/[Fixture] {title} - {episode:02} [1080p].mkv"))
            .chain(std::iter::once(format!("{folder}/NCOP.mkv")))
            .collect()
    } else {
        (13..=22)
            .map(|episode| format!("[Fixture] Example Walls S03E{episode:02} [1080p].mkv"))
            .chain(std::iter::once("NCOP.mkv".into()))
            .collect()
    };
    let source = Source {
        hash: "8484848484848484848484848484848484848484".into(),
        view: 990041,
        title: format!("[Fixture] {heading} [BD 1080p] [Batch]"),
        files,
        entries: vec![
            (16498, "Example Walls".into(), 25, 0),
            (20958, "Example Walls Season 2".into(), 12, 25),
            (99147, "Example Walls Season 3".into(), 12, 37),
            (104578, title.into(), 10, 49),
            (110277, "Example Walls Final Season".into(), 16, 59),
            (131681, "Example Walls Final Season Part 2".into(), 12, 75),
        ],
        root: 16498,
        description: "Blu-ray with Japanese audio and English subtitles",
    };
    let mut occupied = source.clone();
    occupied.hash = "8383838383838383838383838383838383838383".into();
    occupied.view = 990040;
    occupied.title = format!("[Fixture] {heading} [BD Remux 1080p] [Batch]");
    let mut below_target = source.clone();
    below_target.hash = "8585858585858585858585858585858585858585".into();
    below_target.view = 990042;
    below_target.title = format!("[Fixture] {heading} [BD Remux 720p] [Batch]");
    below_target.files = source
        .files
        .iter()
        .map(|name| name.replace("1080p", "720p"))
        .collect();
    let server = MockServer::start().await;
    let rows = nyaa_row(
        &occupied.hash,
        occupied.view,
        &occupied.title,
        "40 GiB",
        500,
    ) + &nyaa_row(
        &below_target.hash,
        below_target.view,
        &below_target.title,
        "10 GiB",
        990,
    ) + &nyaa_row(
        "8686868686868686868686868686868686868686",
        990043,
        &source.title,
        "15 GiB",
        0,
    ) + &nyaa_row(&source.hash, source.view, &source.title, "14 GiB", 30);
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page(&rows)))
        .mount(&server)
        .await;
    for candidate in [&occupied, &source, &below_target] {
        Mock::given(method("GET"))
            .and(path(format!("/view/{}", candidate.view)))
            .respond_with(ResponseTemplate::new(200).set_body_string(published_page(
                candidate,
                &candidate.hash,
                &candidate.files,
            )))
            .mount(&server)
            .await;
    }
    let provider_id = 104578;
    let media = json!({
        "id":provider_id, "type":"ANIME", "format":"TV", "status":"FINISHED", "episodes":10,
        "duration":24, "seasonYear":2024, "title":{"english":title,"romaji":title},
        "startDate":{"year":2024,"month":4,"day":1},
        "endDate":{"year":2024,"month":6,"day":3}
    });
    Mock::given(method("POST"))
        .and(wiremock::matchers::body_partial_json(
            json!({"variables":{"id":provider_id}}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":{"Media":media}})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(wiremock::matchers::body_partial_json(
            json!({"variables":{"ids":[provider_id]}}),
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"data":{"Page":{"media":[]}}})),
        )
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());
    ryokan::services::anilist::reset_state_for_tests();
    unsafe { std::env::set_var("RYOKAN_ANILIST_API_BASE", server.uri()) };

    let temp = tempfile::tempdir().unwrap();
    let state = build_state().await;
    let library = temp.path().join("library");
    std::fs::create_dir(&library).unwrap();
    let mut cfg = default_config();
    cfg.media_root = library.to_str().unwrap().into();
    cfg.auto_grab_on_add = !existing_series;
    cfg.default_allow_upgrades = false;
    cfg.post_processing_enabled = true;
    cfg.post_processing_mode = "copy".into();
    cfg.recent_episode_search_enabled = false;
    cfg.media_requirements_enabled = true;
    cfg.minimum_torrent_seeders = 1;
    cfg.minimum_resolution = "720".into();
    cfg.target_resolution = "1080".into();
    cfg.required_audio_languages = "ja".into();
    cfg.required_subtitle_languages = "en".into();
    cfg.minimum_subtitle_check = true;
    config::save_config(&state.db, &cfg).await.unwrap();
    for (id, name, count, _) in &source.entries {
        if *id != provider_id {
            let mut detail = detail_for(*id, name);
            detail.episodes = Some(*count);
            metadata_cache::upsert_provider(&state.db, *id, None, &detail)
                .await
                .unwrap();
        }
    }
    let first_wanted = if existing_series { 2 } else { 1 };
    let wanted: Vec<i32> = (first_wanted..=10).collect();
    let client = install_client(
        &state,
        &temp,
        &source,
        provider_id,
        &wanted,
        &(first_wanted as usize..=10).collect::<Vec<_>>(),
    )
    .await;
    let mut existing = client.item.lock().unwrap().clone();
    existing.hash = occupied.hash.clone();
    existing.name = occupied.title.clone();
    let mut existing_files = client.files.lock().unwrap().clone();
    for (index, file) in existing_files.iter_mut().enumerate() {
        file.wanted = index == 0;
        file.progress = if file.wanted { 0.5 } else { 0.0 };
    }
    *client.occupied.lock().unwrap() = Some((existing, existing_files));

    let response = ryokan::handlers::library::detail::routes()
        .with_state(state.clone())
        .oneshot(
            Request::post("/library/add")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "provider_id={provider_id}&q=&source=al&monitor_mode=all&search_now={}",
                    !existing_series
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let owner = series::get_by_anilist_id(&state.db, provider_id)
        .await
        .unwrap()
        .expect("Add Anime created the split-season entry");
    let season = library.join(&owner.folder_name).join("Season 01");
    let existing_name = "Example Walls - E01.mkv";
    if existing_series {
        std::fs::create_dir_all(&season).unwrap();
        std::fs::write(season.join(existing_name), b"existing copy").unwrap();
        // Add Anime's background scan may run either side of the write.
        // Establish the existing episode's own tag before searching for 2–10.
        ryokan::services::post_processing::scan_series_for_unclassified(&state, owner.id).await;
        let before = episode_tags::get_for_series(&state.db, owner.id)
            .await
            .unwrap();
        assert_eq!(before.len(), 1);
        assert_eq!(before[&1].release_title, existing_name);
        let report = auto_search_series(
            axum::extract::State(state.clone()),
            axum::extract::Path(owner.id),
            axum::extract::Query(AutoSearchQuery::default()),
        )
        .await
        .unwrap();
        assert!(!report.grabbed.is_empty(), "{:?}", report.skipped);
    }
    let search_finished = tokio::time::timeout(std::time::Duration::from_secs(12), async {
        loop {
            let done: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM logs WHERE message LIKE 'Auto search complete:%')",
            )
            .fetch_one(&state.db)
            .await
            .unwrap();
            if done {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await;
    assert!(search_finished.is_ok(), "{}", dump_logs(&state.db).await);
    assert_eq!(
        client.adds.load(Ordering::SeqCst),
        1,
        "{}",
        dump_logs(&state.db).await
    );
    assert_eq!(client.resumes.load(Ordering::SeqCst), 1);
    let occupied_attempts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM logs WHERE message='Source already in client' AND detail=?",
    )
    .bind(&occupied.title)
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert_eq!(occupied_attempts, 1, "{}", dump_logs(&state.db).await);
    let existing_files = client.get_files(&occupied.hash).await.unwrap();
    assert_eq!(existing_files.iter().filter(|file| file.wanted).count(), 1);
    assert!(existing_files[0].wanted);
    assert_eq!(existing_files[0].progress, 0.5);
    let occupied_recorded: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM grabbed_torrents WHERE hash=?)")
            .bind(&occupied.hash)
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert!(!occupied_recorded);
    let mapping = pending_mapping(&state, &wanted).await;
    assert_eq!(
        serde_json::to_value(&mapping).unwrap()["missing_backfill"],
        true
    );
    let proof = mapping.bound_source().unwrap();
    assert_eq!(proof.published_files.len(), 11);
    let source_first = if part_relative { 1 } else { 13 };
    assert_eq!(
        proof.selected_files[0].source_first,
        source_first + first_wanted - 1
    );
    assert_eq!(
        proof.selected_files.last().unwrap().source_first,
        source_first + 9
    );

    finish_with_probe(&state, &client, Some(&json!({"format":{"duration":"1440"},"streams":[
        {"index":0,"codec_type":"video","codec_name":"h264","width":1920,"height":1080},
        {"index":1,"codec_type":"audio","codec_name":"aac","tags":{"language":"jpn"}},
        {"index":2,"codec_type":"subtitle","codec_name":"ass","tags":{"language":"eng","title":"Full subtitles"},"disposition":{"forced":0}}
    ]}))).await;
    let imported: String = sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE hash=?")
        .bind(&source.hash)
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(imported, "imported", "{}", dump_logs(&state.db).await);
    let tags = episode_tags::get_for_series(&state.db, owner.id)
        .await
        .unwrap();
    assert_eq!(tags.len(), 10);
    if existing_series {
        assert_eq!(tags[&1].release_title, existing_name);
        assert_eq!(tags[&1].state, "completed");
        assert_eq!(
            std::fs::read(season.join(existing_name)).unwrap(),
            b"existing copy"
        );
    }
    for episode in &wanted {
        assert_eq!(tags[episode].state, "completed");
    }
    assert_eq!(
        structural_season_numbering::library_videos(&library).len(),
        10
    );

    unset_nyaa_base();
    unsafe { std::env::remove_var("RYOKAN_ANILIST_API_BASE") };
    ryokan::services::anilist::reset_state_for_tests();
}
