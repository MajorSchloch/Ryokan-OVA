//! Keep the complete season together during discovery and client metadata timeouts.
use super::*;
use ryokan::models::config;
use serde_json::json;

async fn iruma_season(server: &MockServer, alternate: bool) -> (Source, String) {
    let id = 139092;
    let title = "Welcome to Demon School! Iruma-kun Season 3";
    let pack = Source {
        hash: "af".repeat(20),
        view: 990061,
        title: format!("[Fixture] {title} (01-21) [BD 1080p] [Batch]"),
        files: (1..=21)
            .map(|ep| format!("[Fixture] {title} - {ep:02} [1080p].mkv"))
            .chain(std::iter::once("NCOP.mkv".into()))
            .collect(),
        entries: vec![(id, title.into(), 21, 44)],
        root: id,
        description: "Blu-ray with Japanese audio and English subtitles",
    };
    let mut preferred = pack.clone();
    preferred.hash = "be".repeat(20);
    preferred.view += 1;
    preferred.title = format!("[Fixture] {title} (01-21) [BD Remux 1080p] [Batch]");
    let mut rows = String::new();
    for candidate in [alternate.then_some(&preferred), Some(&pack)]
        .into_iter()
        .flatten()
    {
        rows += &nyaa_row(
            &candidate.hash,
            candidate.view,
            &candidate.title,
            "32 GiB",
            80,
        );
        Mock::given(method("GET"))
            .and(path(format!("/view/{}", candidate.view)))
            .respond_with(ResponseTemplate::new(200).set_body_string(published_page(
                candidate,
                &candidate.hash,
                &candidate.files,
            )))
            .mount(server)
            .await;
    }
    rows += &nyaa_row(
        &"cd".repeat(20),
        990063,
        &format!("[Other] {title} - 01 [720p].mkv"),
        "1 GiB",
        500,
    );
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page(&rows)))
        .mount(server)
        .await;
    set_nyaa_base(&server.uri());
    let first = if alternate {
        preferred.hash
    } else {
        pack.hash.clone()
    };
    (pack, first)
}

pub(super) async fn enable_season_checks(state: &AppState) {
    let mut cfg = config::get_config(&state.db).await.unwrap().unwrap();
    cfg.rss_master_enabled = true;
    cfg.recent_episode_search_enabled = true;
    cfg.media_requirements_enabled = true;
    cfg.minimum_resolution = "720".into();
    cfg.target_resolution = "1080".into();
    cfg.required_audio_languages = "ja".into();
    cfg.required_subtitle_languages = "en".into();
    cfg.minimum_subtitle_check = true;
    config::save_config(&state.db, &cfg).await.unwrap();
}

// A transient client timeout must not turn a finished season into 21 single grabs.
#[rstest::rstest]
#[case::retry_only_pack(false, false)]
#[case::prefer_next_verified_pack(true, false)]
#[case::edited_pack_stays_untouched(true, true)]
#[tokio::test]
async fn iruma_season_three_retries_the_pack_before_singles(
    #[case] alternate: bool,
    #[case] edited: bool,
) {
    let _gate = ENV_LOCK.lock().await;
    let server = MockServer::start().await;
    let (pack, first) = iruma_season(&server, alternate).await;
    let wanted = (1..=21).collect::<Vec<_>>();
    let (_temp, state, sid, client) =
        fixture(&pack, pack.root, &wanted, &(1..=21).collect::<Vec<_>>()).await;
    if edited {
        let mut item = client.item.lock().unwrap().clone();
        item.hash = first;
        let mut files = client.files.lock().unwrap().clone();
        files[0].wanted = false;
        *client.occupied.lock().unwrap() = Some((item, files));
    } else {
        *client.timeout_once.lock().unwrap() = Some(first);
    }
    enable_season_checks(&state).await;

    let summary = ryokan::services::recent_episodes::run_once(&state, &mut Default::default())
        .await
        .unwrap();
    assert!(
        summary.contains("1 queued, 0 held, 0 errors"),
        "{summary}\n{}",
        dump_logs(&state.db).await
    );
    assert_eq!(
        client.adds.load(Ordering::SeqCst),
        if edited { 1 } else { 2 }
    );
    if edited {
        assert!(!client.occupied.lock().unwrap().as_ref().unwrap().1[0].wanted);
    }
    assert_eq!(client.resumes.load(Ordering::SeqCst), 1);
    let mapping = pending_mapping(&state, &wanted).await;
    assert_eq!(mapping.bound_source().unwrap().info_hash, pack.hash);
    let checks: i64 = sqlx::query_scalar("SELECT count(*) FROM library_activity WHERE series_id=? AND action='Automatic season pack check started'")
        .bind(sid).fetch_one(&state.db).await.unwrap();
    assert_eq!(checks, 1);
    finish_with_probe(&state, &client, Some(&json!({"format":{"duration":"1440"},"streams":[
        {"index":0,"codec_type":"video","codec_name":"h264","width":1920,"height":1080},
        {"index":1,"codec_type":"audio","codec_name":"aac","tags":{"language":"jpn"}},
        {"index":2,"codec_type":"subtitle","codec_name":"ass","tags":{"language":"eng","title":"Full subtitles"},"disposition":{"forced":0}}
    ]}))).await;
    let tags = episode_tags::get_for_series(&state.db, sid).await.unwrap();
    assert_eq!(tags.len(), wanted.len());
    assert!(
        tags.values().all(|tag| tag.state == "completed"),
        "{}",
        dump_logs(&state.db).await
    );
    unset_nyaa_base();
}

#[rstest::rstest]
#[case::scheduled_pack_check(false, false, false)]
#[case::both_verified_packs_time_out(false, true, false)]
#[case::pack_found_while_comparing_a_single(true, false, false)]
#[case::existing_selection_after_timeout(false, false, true)]
#[tokio::test]
async fn iruma_season_three_persistent_timeout_keeps_the_first_single(
    #[case] recent_check: bool,
    #[case] alternate: bool,
    #[case] occupied: bool,
) {
    let _gate = ENV_LOCK.lock().await;
    let server = MockServer::start().await;
    let (pack, first) = iruma_season(&server, alternate).await;
    let (_temp, state, sid, fixture_client) = fixture(&pack, pack.root, &[1, 2], &[1, 2]).await;
    enable_season_checks(&state).await;
    if recent_check {
        let mut event = ryokan::models::library_activity::Event::new(
            "recent-check",
            "Automatic season pack check started",
            Some(sid),
            &pack.title,
            "Checked",
        );
        event.provider_id = Some(pack.root);
        ryokan::models::library_activity::append(&state.db, event).await;
    }
    let client = install_recording_default_torrent_client(&state).await;
    client.metadata_timeout.store(true, Ordering::SeqCst);
    if occupied {
        // This client exposes the existing selection only after the first add.
        client.supports_selection.store(true, Ordering::SeqCst);
        let mut files = fixture_client.files.lock().unwrap().clone();
        files[0].wanted = false;
        files[1].progress = 0.5;
        client
            .completed_for_import
            .lock()
            .unwrap()
            .push((fixture_client.item.lock().unwrap().clone(), files));
    }
    let summary = ryokan::services::recent_episodes::run_once(&state, &mut Default::default())
        .await
        .unwrap();
    assert!(
        summary.contains("1 queued, 1 held, 0 errors"),
        "{summary}\n{}",
        dump_logs(&state.db).await
    );
    let calls = client.add_calls();
    assert_eq!(calls.len(), if occupied { 2 } else { 3 }, "{calls:?}");
    assert_eq!(calls[0], ("metadata".into(), first));
    if occupied {
        let files = client.get_files(&calls[0].1).await.unwrap();
        assert!(!files[0].wanted);
        assert!(files[1].wanted);
        assert_eq!(files[1].progress, 0.5);
        assert!(files[2..].iter().all(|f| f.wanted));
    } else {
        assert_eq!(calls[1], ("metadata".into(), pack.hash));
    }
    assert_eq!(calls.last().unwrap().1, "cd".repeat(20));
    let pending = grabbed_torrents::get_all_pending(&state.db).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].episode_numbers, [1]);
    unset_nyaa_base();
}

#[tokio::test]
async fn iruma_season_three_rechecks_the_disk_before_falling_back_to_a_single() {
    let _gate = ENV_LOCK.lock().await;
    let server = MockServer::start().await;
    let (pack, _) = iruma_season(&server, false).await;
    let (temp, state, sid, _) = fixture(&pack, pack.root, &[1, 2], &[1, 2]).await;
    enable_season_checks(&state).await;
    let owner = ryokan::models::series::get_by_id(&state.db, sid)
        .await
        .unwrap()
        .unwrap();
    let folder = temp
        .path()
        .join("library")
        .join(owner.folder_name)
        .join("Season 01");
    std::fs::create_dir_all(&folder).unwrap();
    let client = install_recording_default_torrent_client(&state).await;
    client.metadata_timeout.store(true, Ordering::SeqCst);
    let gate = Arc::new(AddTorrentGate {
        started: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    *client.add_gate.lock().unwrap() = Some(gate.clone());
    let search = auto_search_series(
        axum::extract::State(state.clone()),
        axum::extract::Path(sid),
        axum::extract::Query(AutoSearchQuery::default()),
    );
    let arrival = async {
        gate.started.notified().await;
        *client.add_gate.lock().unwrap() = Some(gate.clone());
        gate.release.notify_one();
        gate.started.notified().await;
        std::fs::write(folder.join("Iruma-kun - E01.mkv"), b"new library file").unwrap();
        gate.release.notify_one();
    };
    let (report, ()) = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::join!(search, arrival)
    })
    .await
    .unwrap();
    let report = report.unwrap();
    assert!(report.grabbed.is_empty());
    assert!(
        report
            .skipped
            .iter()
            .any(|s| s.contains("already available on disk")),
        "{:?}",
        report.skipped
    );
    assert_eq!(client.add_calls(), vec![("metadata".into(), pack.hash); 2]);
    unset_nyaa_base();
}

// The partial remuxes score higher. Without a separate inspection order they
// use every lookup, and the complete pack is never even examined.
#[rstest::rstest]
#[case::complete("(01-23)", true)]
#[case::season_label("S01", true)]
#[case::misleading_range("(01-23)", false)]
#[tokio::test]
async fn iruma_season_one_inspects_full_packs_before_partials(
    #[case] heading: &str,
    #[case] complete: bool,
) {
    let _gate = ENV_LOCK.lock().await;
    let server = MockServer::start().await;
    let title = "Welcome to Demon School! Iruma-kun";
    let pack = Source {
        hash: "af".repeat(20),
        view: 990071,
        title: format!("[Fixture] {title} {heading} [BD 1080p] [Batch]"),
        files: (1..=23)
            .map(|ep| format!("[Fixture] {title} - {ep:02} [1080p].mkv"))
            .chain(std::iter::once("NCOP.mkv".into()))
            .collect(),
        entries: vec![(107693, title.into(), 23, 0)],
        root: 107693,
        description: "Blu-ray with Japanese audio and English subtitles",
    };
    let mut rows = String::new();
    for i in 1..=4 {
        let mut candidate = pack.clone();
        if i < 4 {
            candidate.view += i;
            candidate.hash = format!("b{i}").repeat(20);
            candidate.title = format!("[Other{i}] {title} (01-12) [BD Remux 1080p] [Batch]");
        }
        if i < 4 || !complete {
            candidate.files = (1..=12)
                .map(|ep| format!("{title} - {ep:02}.mkv"))
                .collect();
        }
        rows += &nyaa_row(
            &candidate.hash,
            candidate.view,
            &candidate.title,
            "32 GiB",
            500 - i as i32,
        );
        Mock::given(method("GET"))
            .and(path(format!("/view/{}", candidate.view)))
            .respond_with(ResponseTemplate::new(200).set_body_string(published_page(
                &candidate,
                &candidate.hash,
                &candidate.files,
            )))
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page(&rows)))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());
    let wanted = (1..=23).collect::<Vec<_>>();
    let (_temp, state, _sid, client) =
        fixture(&pack, pack.root, &wanted, &(1..=23).collect::<Vec<_>>()).await;
    enable_season_checks(&state).await;
    let summary = ryokan::services::recent_episodes::run_once(&state, &mut Default::default())
        .await
        .unwrap();
    let views: Vec<_> = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.url.path().to_string())
        .filter(|p| p.starts_with("/view/"))
        .collect();
    assert_eq!(views.first(), Some(&format!("/view/{}", pack.view)));
    if !complete {
        let log = dump_logs(&state.db).await;
        assert!(
            log.contains("Release packs for 107693 · 3/3 lookups"),
            "{log}"
        );
        assert!(
            log.contains("automatic source evidence budget reached"),
            "{log}"
        );
        assert_eq!(client.adds.load(Ordering::SeqCst), 0);
        unset_nyaa_base();
        return;
    }
    assert!(views.len() <= 3, "{views:?}");
    assert!(
        summary.contains("1 queued, 0 held, 0 errors"),
        "{summary} {views:?}\n{}",
        dump_logs(&state.db).await
    );
    assert_eq!(client.adds.load(Ordering::SeqCst), 1);
    assert_eq!(client.resumes.load(Ordering::SeqCst), 1);
    let mapping = pending_mapping(&state, &wanted).await;
    assert_eq!(mapping.bound_source().unwrap().info_hash, pack.hash);
    unset_nyaa_base();
}

#[tokio::test]
async fn unsupported_pack_numbering_reaches_the_episode_hold_without_a_grab() {
    let _gate = ENV_LOCK.lock().await;
    let server = MockServer::start().await;
    let (pack, _) = iruma_season(&server, false).await;
    let wanted = (6..=13).collect::<Vec<_>>();
    let (_temp, state, sid, client) =
        fixture(&pack, pack.root, &wanted, &(6..=13).collect::<Vec<_>>()).await;
    enable_season_checks(&state).await;
    ryokan::services::anibridge::seed_mapping_data_for_tests(&json!({
        "mal:44444":{"anilist:139092":{"1-42":"1-21|2"}}
    }))
    .await;
    sqlx::query("UPDATE series SET mal_id=44444 WHERE id=?")
        .bind(sid)
        .execute(&state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE series_metadata_cache SET detail_json=json_set(detail_json,'$.id_mal',44444) WHERE series_id=?")
        .bind(sid).execute(&state.db).await.unwrap();
    let summary = ryokan::services::recent_episodes::run_once(&state, &mut Default::default())
        .await
        .unwrap();
    let reasons:Vec<String>=sqlx::query_scalar("SELECT reason FROM library_activity WHERE series_id=? AND action='Automatic episode check finished'")
        .bind(sid).fetch_all(&state.db).await.unwrap();
    let views = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path() == format!("/view/{}", pack.view))
        .count();
    assert_eq!(views, 1, "Share only the unsupported pack verdict");
    assert_eq!(client.adds.load(Ordering::SeqCst), 0);
    assert_eq!(client.resumes.load(Ordering::SeqCst), 0);
    assert_eq!(reasons.len(), wanted.len(), "{summary} {reasons:?}");
    assert!(
        reasons
            .iter()
            .all(|r| r.contains("pack numbering") && !r.contains("no matching release")),
        "{summary} {reasons:?} {}",
        dump_logs(&state.db).await
    );

    // The failed proof lives for one recovery pass. A corrected mapping can
    // reach the ordinary pack selection immediately on the next due pass.
    ryokan::services::anibridge::seed_mapping_data_for_tests(&json!({
        "mal:44444":{"anilist:139092":{"1-21":"1-21"}}
    }))
    .await;
    let retry = ryokan::services::recent_episodes::run_once(&state, &mut Default::default())
        .await
        .unwrap();
    assert!(
        retry.contains("1 queued"),
        "{retry}\n{}",
        dump_logs(&state.db).await
    );
    assert_eq!(client.adds.load(Ordering::SeqCst), 1);
    let mapping = pending_mapping(&state, &wanted).await;
    assert_eq!(mapping.bound_source().unwrap().info_hash, pack.hash);
    unset_nyaa_base();
    ryokan::services::anibridge::clear_cache_for_tests().await;
}
