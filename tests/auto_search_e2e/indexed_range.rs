use super::*;
use ryokan::services::indexers::torznab::TorznabIndexer;

#[tokio::test]
async fn indexed_range_checks_the_manifest_and_imports_only_the_requested_episode() {
    let _gate = ENV_LOCK.lock().await;
    let server = MockServer::start().await;
    let id = 9000001;
    let occupied = "abababababababababababababababababababab";
    let title = "Quiet Horizon";
    let trackers = "&tr=udp://one.test:80/announce&tr=udp://two.test:80/announce";
    let escaped = trackers.replace('&', "&amp;");
    let source = Source {
        hash: "7070707070707070707070707070707070707070".into(),
        view: 0,
        title: format!("{title} E01-E11 WEB-DL 1080p"),
        files: (1..=11)
            .map(|n| format!("{title} E01-E11 WEB-DL 1080p/{title} - {n:02}.mkv"))
            .collect(),
        entries: vec![(id, title.into(), 12, 0)],
        root: id,
        description: "",
    };
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page("")))
        .mount(&server)
        .await;
    Mock::given(method("GET")).and(path("/api"))
        .respond_with(ResponseTemplate::new(200).set_body_string(format!(
            r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>
            <item><title>{title} E01-E11 WEB-DL 1080p</title><guid>occupied</guid>
            <enclosure url="magnet:?xt=urn:btih:{occupied}{escaped}" length="3307124817" type="application/x-bittorrent"/>
            <torznab:attr name="seeders" value="512"/><torznab:attr name="infohash" value="{occupied}"/>
            </item>
            <item><title>{}</title><guid>opaque-pack</guid>
            <enclosure url="{}/fixture.torrent" length="3307124817" type="application/x-bittorrent"/>
            <torznab:attr name="seeders" value="36"/><torznab:attr name="infohash" value="{}"/>
            </item></channel></rss>"#, source.title,server.uri(),source.hash)))
        .mount(&server).await;
    Mock::given(method("GET"))
        .and(path("/fixture.torrent"))
        .respond_with(ResponseTemplate::new(302).insert_header(
            "Location",
            format!("magnet:?xt=urn:btih:{}{trackers}", source.hash),
        ))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());
    for (bracketed, complete, audio, subtitles, height, accepted) in [
        (false, true, "jpn", "eng", 1080, true),
        (true, false, "jpn", "eng", 1080, false),
        (true, true, "jpn", "eng", 1080, true),
        (true, true, "eng", "eng", 1080, false),
        (true, true, "jpn", "fre", 1080, false),
        (true, true, "jpn", "eng", 480, false),
    ] {
        let mut source = source.clone();
        if bracketed {
            source.files = (1..=11)
                .map(|n| format!("[Group] {title} [WEB-DL 1080p]/Quiet_Horizon_[{n:02}].mkv"))
                .collect();
        }
        let (temp, state, sid, client) = fixture(&source, id, &[11], &[11]).await;
        *client.proof_origin.lock().unwrap() = ProofOrigin::AutomaticEntryPack;
        sqlx::query("INSERT INTO indexers(id,name,kind,url,is_private_tracker) VALUES(195,'Fixture','torznab',?,1)")
            .bind(format!("{}/api", server.uri()))
            .execute(&state.db)
            .await
            .unwrap();
        let row = ryokan::models::indexers::get_by_id(&state.db, 195)
            .await
            .unwrap()
            .unwrap();
        *state.indexers.write().await = Arc::new(vec![TorznabIndexer::from_row_arc(&row).unwrap()]);
        let mut detail = detail_for(id, title);
        detail.status = "RELEASING".into();
        detail.format = "TV_SHORT".into();
        ryokan::models::metadata_cache::upsert(&state.db, sid, id, None, &detail)
            .await
            .unwrap();
        sqlx::query("UPDATE series SET status='RELEASING',format='TV_SHORT' WHERE id=?")
            .bind(sid)
            .execute(&state.db)
            .await
            .unwrap();
        let mut cfg = ryokan::models::config::get_config(&state.db)
            .await
            .unwrap()
            .unwrap();
        cfg.rss_master_enabled = true;
        cfg.recent_episode_search_enabled = true;
        cfg.auto_redownload_failed = true;
        cfg.media_requirements_enabled = true;
        cfg.minimum_resolution = "720".into();
        cfg.target_resolution = "1080".into();
        cfg.required_audio_languages = "ja".into();
        cfg.required_subtitle_languages = "en".into();
        cfg.minimum_subtitle_check = true;
        ryokan::models::config::save_config(&state.db, &cfg)
            .await
            .unwrap();
        sqlx::query("INSERT INTO episode_airings(series_id,episode,airing_at) VALUES(?,11,unixepoch()-3600)")
            .bind(sid).execute(&state.db).await.unwrap();
        // A new manifest may earn a single retry after the media failure
        // budget. The occupied and incomplete manifests must not spend it.
        for n in 0..ryokan::services::redownload::LOOP_BREAKER {
            sqlx::query("INSERT INTO grabbed_torrents(hash,torrent_name,series_id,episode_numbers,state,failure_reason,grabbed_at)
                VALUES(?,?,?,'[11]','failed',?,datetime('now','-2 hours'))")
                .bind(format!("{n:040x}")).bind(format!("Earlier attempt {n}")).bind(sid)
                .bind(ryokan::services::post_processing::REQUIREMENTS_REJECTED_REASON)
                .execute(&state.db).await.unwrap();
        }
        let mut existing = client.item.lock().unwrap().clone();
        existing.hash = occupied.to_ascii_uppercase();
        *client.occupied.lock().unwrap() = Some((existing, client.files.lock().unwrap().clone()));
        if !complete {
            client.files.lock().unwrap().remove(4);
        }
        let mut turn = ryokan::services::recent_episodes::SearchTurn::default();
        let summary = ryokan::services::recent_episodes::run_once(&state, &mut turn)
            .await
            .unwrap();
        let logs = dump_logs(&state.db).await;
        assert!(logs.contains("pack held"), "{summary}: {logs}");
        assert_eq!(client.occupied_reads.load(Ordering::SeqCst), 0);
        assert_eq!(client.adds.load(Ordering::SeqCst), 1, "{summary}: {logs}");
        let trials: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM library_activity WHERE series_id=? AND action='Automatic source retry attempted'",
        ).bind(sid).fetch_one(&state.db).await.unwrap();
        assert_eq!(trials, i64::from(complete), "{summary}: {logs}");
        if !complete {
            assert!(client.paused.load(Ordering::SeqCst));
            assert_eq!(client.resumes.load(Ordering::SeqCst), 0);
            assert!(
                episode_tags::get_for_series(&state.db, sid)
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert!(
                summary.contains("0 queued, 1 held, 0 errors"),
                "{summary}: {logs}"
            );
            continue;
        }
        assert!(
            summary.contains("1 queued, 0 held, 0 errors"),
            "{summary}: {logs}"
        );
        assert_eq!(client.resumes.load(Ordering::SeqCst), 1);
        let mapping = pending_mapping(&state, &[11]).await;
        assert_eq!(
            mapping
                .bound_source()
                .unwrap()
                .selected_indices(&source.files)
                .unwrap(),
            [10]
        );
        let probe = serde_json::json!({"format":{"duration":"1400"},"streams":[
            {"index":0,"codec_type":"video","codec_name":"h264","width":if height==480 {854} else {1920},"height":height},
            {"index":1,"codec_type":"audio","codec_name":"aac","tags":{"language":audio}},
            {"index":2,"codec_type":"subtitle","codec_name":"ass","tags":{"language":subtitles,"title":"Full subtitles"},"disposition":{"forced":0}}
        ]});
        finish_with_probe(&state, &client, Some(&probe)).await;
        let videos = structural_season_numbering::library_videos(&temp.path().join("library"));
        assert_eq!(
            videos.len(),
            usize::from(accepted),
            "{}",
            dump_logs(&state.db).await
        );
        if accepted {
            assert!(videos[0].to_string_lossy().contains("E11"));
        }
    }
    unset_nyaa_base();
}
