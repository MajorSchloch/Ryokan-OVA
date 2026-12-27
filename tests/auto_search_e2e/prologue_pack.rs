//! A complete zero-based publication can prove a prologue plus seven regular
//! episodes even though MAL lists the regular episodes in fourteen segments.
use super::*;
use ryokan::services::{anibridge, post_processing, recent_episodes};
use serde_json::json;

fn pole_princess() -> Source {
    let title = "Pole Princess!!";
    let folder = format!("[Fixture] {title} #00-07+Specials [complete]");
    let prefix = format!("{folder}/[Fixture] {title} - ");
    let mut files: Vec<_> = (0..8)
        .map(|n| format!("{prefix}{n:02} [AB12F00D] (1080p_H264-AAC).mkv"))
        .collect();
    for kind in ["Self-introduction", "Special"] {
        files.extend(
            (1..=7)
                .map(|n| format!("{prefix}{kind} {n:02} (Name) [C0FFEE00] (1080p_H264-AAC).mkv")),
        );
    }
    files.push(format!(
        "{prefix}Special (01-06 Omnibus) [C0FFEE00] (1080p_H264-AAC) {{raw}}.mp4"
    ));
    Source {
        hash: "ac".repeat(20),
        view: 990091,
        title: folder,
        files,
        entries: vec![(157693, title.into(), 8, 0)],
        root: 157693,
        description: "Japanese audio and English subtitles",
    }
}

#[rstest::rstest]
#[case::complete((1..=8).collect(), false)]
#[case::only_wanted(vec![1, 8], false)]
#[case::wrong_subtitles(vec![1, 8], true)]
#[tokio::test]
async fn pole_princess_scheduled_prologue_pack(
    #[case] wanted: Vec<i32>,
    #[case] wrong_subtitles: bool,
) {
    let _gate = ENV_LOCK.lock().await;
    let server = MockServer::start().await;
    let pack = pole_princess();
    let page = published_page(&pack, &pack.hash, &pack.files);
    serve(&server, &pack, Some(page)).await;
    // The strict client takes one-based file positions. File 1 is raw 00.
    let positions: Vec<_> = wanted.iter().map(|n| *n as usize).collect();
    let (_temp, state, sid, client) = fixture(&pack, pack.root, &wanted, &positions).await;
    *client.proof_origin.lock().unwrap() = ProofOrigin::AutomaticProloguePack;
    season_pack_timeout::enable_season_checks(&state).await;
    sqlx::query("UPDATE series SET format='ONA',mal_id=53680 WHERE id=?")
        .bind(sid)
        .execute(&state.db)
        .await
        .unwrap();
    let mut detail = detail_for(pack.root, &pack.entries[0].1);
    detail.format = "ONA".into();
    detail.id_mal = Some(53680);
    detail.episodes = Some(8);
    detail.duration = Some(5);
    ryokan::models::metadata_cache::upsert(&state.db, sid, pack.root, detail.id_mal, &detail)
        .await
        .unwrap();
    // A held episode merge leaves the old snapshot in place. Only a fresh
    // response for this exact entry may establish the count for the pack.
    if wanted.len() == 8 {
        sqlx::query("INSERT INTO series_metadata_mapping_holds (series_id,provider_id,title_json,reason) VALUES (?,?,?,'unsupported ranges')")
            .bind(sid).bind(pack.root).bind(serde_json::to_string(&detail).unwrap())
            .execute(&state.db).await.unwrap();
        for statement in [
            "UPDATE series_metadata_cache SET cached_at=datetime('now','-30 days')",
            "UPDATE provider_metadata_cache SET cached_at=datetime('now','-30 days')",
        ] {
            sqlx::query(statement).execute(&state.db).await.unwrap();
        }
        Mock::given(method("POST"))
            .and(wiremock::matchers::body_partial_json(
                json!({"variables":{"id":pack.root}}),
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"data":{"Media":{
                    "id":pack.root,"idMal":53680,"title":{"romaji":"Pole Princess!!"},
                    "synonyms":[], "coverImage":{}, "format":"ONA","status":"FINISHED",
                    "episodes":8,"duration":5,"genres":[],"relations":{"edges":[]},
                    "streamingEpisodes":[]
                }}})),
            )
            .expect(1)
            .mount(&server)
            .await;
        // SAFETY: this test holds ENV_LOCK throughout the provider requests.
        unsafe { std::env::set_var("RYOKAN_ANILIST_API_BASE", server.uri()) };
    }
    anibridge::seed_mapping_data_for_tests(&json!({
        "mal:53680":{"anilist:157693":{"1-14":"2-8|2"}},
        "mal:53934":{"anilist:157693":{"1":"1"}},
        "anidb:12:R":{"anilist:157693":{"1-7":"2-8"}},
        "anidb:12:S":{"anilist:157693":{"1":"1"}},
        "tvdb_show:13:s1":{"anilist:157693":{"1-7":"2-8"}},
        "tvdb_show:13:s0":{"anilist:157693":{"1":"1"}}
    }))
    .await;

    let summary = recent_episodes::run_once(&state, &mut Default::default())
        .await
        .unwrap();
    if wanted.len() == 8 {
        // SAFETY: same ENV_LOCK as the setup above.
        unsafe { std::env::remove_var("RYOKAN_ANILIST_API_BASE") };
        assert!(
            ryokan::models::metadata_cache::get_by_series_id(&state.db, sid)
                .await
                .unwrap()
                .unwrap()
                .is_stale
        );
    }
    assert!(
        summary.contains("1 queued, 0 held, 0 errors"),
        "{summary}\n{}",
        dump_logs(&state.db).await
    );
    assert_eq!(client.adds.load(Ordering::SeqCst), 1);
    assert_eq!(client.resumes.load(Ordering::SeqCst), 1);
    let mapping = pending_mapping(&state, &wanted).await;
    assert_eq!(mapping.offset(), -1);
    assert_eq!(mapping.bound_source().unwrap().published_files.len(), 23);
    for &ep in &wanted {
        let file = &pack.files[(ep - 1) as usize];
        let slot = mapping.resolve_bound_file(file).unwrap();
        assert_eq!((slot.entry, slot.first, slot.last), (pack.root, ep, ep));
    }

    for path in complete_wanted_files(&client) {
        let sub = if wrong_subtitles && path.ends_with(&pack.files[7]) {
            "deu"
        } else {
            "eng"
        };
        let probe = json!({"format":{"duration":"300"},"streams":[
            {"index":0,"codec_type":"video","codec_name":"h264","width":1920,"height":1080},
            {"index":1,"codec_type":"audio","codec_name":"aac","tags":{"language":"jpn"}},
            {"index":2,"codec_type":"subtitle","codec_name":"ass","tags":{"language":sub,"title":"Full subtitles"},"disposition":{"forced":0}}
        ]});
        seed_probe(&state, &path, &probe).await;
    }
    post_processing::run_once(&state).await;
    sqlx::query("UPDATE series SET cumulative_prior_episodes=12 WHERE id=?")
        .bind(sid)
        .execute(&state.db)
        .await
        .unwrap();
    let conflict = ryokan::services::release_numbering::bound_mapping_for_source(
        &state.db, &pack.hash, pack.root,
    )
    .await;
    assert!(
        matches!(conflict, Err(ref reason) if reason.contains("conflicting prologue")),
        "{conflict:?}"
    );
    anibridge::seed_mapping_data_for_tests(&json!({})).await;
    let changed = ryokan::services::release_numbering::bound_mapping_for_source(
        &state.db, &pack.hash, pack.root,
    )
    .await;
    assert!(
        matches!(changed, Err(ref reason) if reason.contains("prologue provider ranges")),
        "{changed:?}"
    );
    unset_nyaa_base();
    anibridge::clear_cache_for_tests().await;
    let tags = episode_tags::get_for_series(&state.db, sid).await.unwrap();
    assert_eq!(tags.len(), wanted.len(), "{}", dump_logs(&state.db).await);
    for ep in wanted {
        let expected = if wrong_subtitles && ep == 8 {
            "failed"
        } else {
            "completed"
        };
        assert_eq!(
            tags[&ep].state,
            expected,
            "E{ep}\n{}",
            dump_logs(&state.db).await
        );
    }
}
