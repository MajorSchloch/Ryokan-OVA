//! A completed season can use an independent source after repeated client failures.
use super::*;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// The fixture holds ENV_LOCK. Restore the previous setting even if a check fails.
struct SpoolSetting(Option<std::ffi::OsString>);

impl SpoolSetting {
    fn set(path: &std::path::Path) -> Self {
        let old = std::env::var_os("RYOKAN_RECEIVE_ONLY_DIR");
        unsafe {
            std::env::set_var("RYOKAN_RECEIVE_ONLY_DIR", path);
        }
        Self(old)
    }
}

impl Drop for SpoolSetting {
    fn drop(&mut self) {
        unsafe {
            match &self.0 {
                Some(value) => std::env::set_var("RYOKAN_RECEIVE_ONLY_DIR", value),
                None => std::env::remove_var("RYOKAN_RECEIVE_ONLY_DIR"),
            }
        }
    }
}

fn torrent_fixture(id: i64, title: &str) -> (Source, Vec<u8>) {
    named_torrent_fixture(id, title, "Fixture")
}

fn named_torrent_fixture(id: i64, title: &str, group: &str) -> (Source, Vec<u8>) {
    sized_torrent_fixture(id, title, group, 12)
}

fn sized_torrent_fixture(id: i64, title: &str, group: &str, count: u8) -> (Source, Vec<u8>) {
    pack_fixture(id, title, group, count, Some("1080p"))
}

fn pack_fixture(
    id: i64,
    title: &str,
    group: &str,
    count: u8,
    quality: Option<&str>,
) -> (Source, Vec<u8>) {
    pack_with_data(id, title, group, count, quality, None, title)
}

fn pack_with_data(
    id: i64,
    title: &str,
    group: &str,
    count: u8,
    quality: Option<&str>,
    header: Option<&[u8]>,
    folder: &str,
) -> (Source, Vec<u8>) {
    let names: Vec<_> = (1..=count)
        .map(|n| match quality {
            Some(label) if id == 2025 && count > 25 => {
                format!(
                    "[{group}]{}_-_{n:02}_(Dual Audio_10bit_BD{label}_x265).mkv",
                    title.replace(' ', "_")
                )
            }
            Some(label) => format!("[{group}] {title} - {n:02} [{label}].mkv"),
            None => format!("[{group}]_{title}_Ep{n:02}_(1A2B3C4D).mkv"),
        })
        .collect();
    let length = header.map_or(100, |bytes| bytes.len() * 2);
    let piece = header.map_or(length, <[u8]>::len);
    let mut info = b"d5:filesl".to_vec();
    for name in &names {
        info.extend(format!("d6:lengthi{length}e4:pathl{}:{name}ee", name.len()).bytes());
    }
    let pieces: Vec<_> = (1..=count)
        .flat_map(|ep| {
            let mut payload = vec![ep; length];
            if ep == 1
                && let Some(prefix) = header
            {
                payload[..prefix.len()].copy_from_slice(prefix);
            }
            payload
                .chunks_exact(piece)
                .flat_map(|b| sha1_smol::Sha1::from(b).digest().bytes())
                .collect::<Vec<_>>()
        })
        .collect();
    info.extend(
        format!(
            "e4:name{}:{folder}12:piece lengthi{piece}e6:pieces{}:",
            folder.len(),
            pieces.len()
        )
        .bytes(),
    );
    info.extend(pieces);
    info.push(b'e');
    let hash = sha1_smol::Sha1::from(&info).digest().to_string();
    let mut torrent = b"d4:info".to_vec();
    torrent.extend(info);
    torrent.push(b'e');
    (
        Source {
            hash,
            view: id as u64,
            title: match quality {
                Some(label) => format!("[{group}] {title} (01-{count:02}) [BD {label}] [Batch]"),
                None => format!("[{group}] {title} [Dual Audio]"),
            },
            files: names.into_iter().map(|n| format!("{folder}/{n}")).collect(),
            entries: vec![(id, title.into(), i32::from(count), 0)],
            root: id,
            description: "Blu-ray with Japanese audio and English subtitles",
        },
        torrent,
    )
}

async fn paused_episode_six(
    state: &AppState,
    client: &StrictAutomaticClient,
    sid: i64,
    source: &Source,
    base: &str,
) -> (i64, String) {
    let decision = automatic_decision(state, source, base).await;
    let mapping =
        ReleaseMapping::from_bound_source(&decision.narrow_to(&source.files[5..6]).unwrap())
            .unwrap();
    let id = grabbed_torrents::record_grab_with_release_mapping(
        &state.db,
        &source.hash,
        &source.title,
        sid,
        &[6],
        true,
        Some(&mapping),
    )
    .await
    .unwrap()
    .unwrap();
    sqlx::query("UPDATE grabbed_torrents SET state='imported',verification='verified',imported_at=CURRENT_TIMESTAMP,import_mode='partial',download_client_id=1,imported_episode_coverage=? WHERE id=?")
        .bind(json!({sid.to_string():[6]}).to_string()).bind(id).execute(&state.db).await.unwrap();
    sqlx::query("INSERT INTO torrent_seed_reviews(client_id,hash,name,verdict,reason,control) VALUES(1,?,?,'unverified','Partial pack','Already paused; never resumed')")
        .bind(&source.hash).bind(&source.title).execute(&state.db).await.unwrap();
    let mut item = client.item.lock().unwrap().clone();
    item.hash = source.hash.clone();
    item.name = source.title.clone();
    item.state_kind = DownloadItemState::PausedComplete;
    item.state = "stoppedUP".into();
    item.progress = 1.0;
    let mut files = client.files.lock().unwrap().clone();
    for (i, f) in files.iter_mut().enumerate() {
        f.name = source.files[i].clone();
        f.wanted = i == 5;
        f.progress = if f.wanted { 1.0 } else { 0.0 };
    }
    *client.occupied.lock().unwrap() = Some((item, files));
    (id, existing_bound_sources::old_snapshot(state, id).await)
}

async fn complete_receive_only(
    state: &AppState,
    dir: &std::path::Path,
    source: &Source,
    request: &Value,
) {
    let mut files = Vec::new();
    let probe = json!({"format":{"duration":"1440"},"streams":[
        {"index":0,"codec_type":"video","codec_name":"h264","width":1920,"height":1080},
        {"index":1,"codec_type":"audio","codec_name":"aac","tags":{"language":"jpn"}},
        {"index":2,"codec_type":"subtitle","codec_name":"ass","tags":{"language":"eng","title":"Full subtitles"},"disposition":{"forced":0}}]});
    for file in request["files"].as_array().unwrap() {
        let path = dir.join("output").join(file["name"].as_str().unwrap());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let data = [file["index"].as_u64().unwrap() as u8 + 1; 100];
        std::fs::write(&path, data).unwrap();
        seed_probe(state, &path, &probe).await;
        let mut receipt = file.clone();
        receipt["sha256"] = json!(hex::encode(Sha256::digest(data)));
        files.push(receipt);
    }
    std::fs::write(
        dir.join("result.json"),
        json!({"uploaded_bytes":0,"info_hash":source.hash,"files":files}).to_string(),
    )
    .unwrap();
}

#[rstest::rstest]
#[case::three_failed_nzbs_allow_the_torrent(true, false, false)]
#[case::paused_import_keeps_its_own_selection(true, true, false)]
#[case::receive_only_metadata_recovers_before_publishing(true, true, true)]
#[case::three_failed_torrents_keep_the_torrent_on_hold(false, false, false)]
#[tokio::test]
async fn scheduled_season_pack_respects_the_failed_transport(
    #[case] failed_usenet: bool,
    #[case] paused_parent: bool,
    #[case] interrupted: bool,
) {
    let _gate = ENV_LOCK.lock().await;
    let id = 99_839;
    let title = "Harbor Crossings";
    let (source, metainfo) = torrent_fixture(id, title);
    let server = MockServer::start().await;
    serve(
        &server,
        &source,
        Some(published_page(&source, &source.hash, &source.files)),
    )
    .await;
    let wanted = [1, 3, 4, 5, 7, 9, 10, 11, 12];
    let raw = wanted.map(|n| n as usize);
    let (temp, state, sid, client) = fixture(&source, id, &wanted, &raw).await;
    let folder: String = sqlx::query_scalar("SELECT folder_name FROM series WHERE id=?")
        .bind(sid)
        .fetch_one(&state.db)
        .await
        .unwrap();
    let season = temp.path().join("library").join(folder).join("Season 01");
    std::fs::create_dir_all(&season).unwrap();
    for ep in [2, 6, 8] {
        ryokan::models::monitoring::set_episode_monitored(&state.db, sid, ep, true)
            .await
            .unwrap();
        std::fs::write(
            season.join(format!("{title} - S01E{ep:02}.mkv")),
            b"existing episode",
        )
        .unwrap();
    }
    sqlx::query("UPDATE config SET accepted_only_seeding=1,rss_master_enabled=1,recent_episode_search_enabled=1,auto_redownload_failed=1,media_requirements_enabled=1,minimum_resolution='720',target_resolution='1080',required_audio_languages='ja',required_subtitle_languages='en',minimum_subtitle_check=1").execute(&state.db).await.unwrap();
    sqlx::query("INSERT INTO download_clients(id,name,kind,url) VALUES(1,'Torrent','qbittorrent','test'),(3,'News','nzbget','test')")
        .execute(&state.db).await.unwrap();
    for ep in [3, 5, 7] {
        // Historically client_type defaulted to qBittorrent even on a routed NZBGet job.
        let (client_id, key) = if failed_usenet {
            (3, format!("nzbget-3-{ep:096x}"))
        } else {
            (1, format!("{ep:040x}"))
        };
        sqlx::query("INSERT INTO grabbed_torrents(hash,series_id,torrent_name,episode_numbers,state,download_client_id,client_type,failure_reason,completed_seen_at)
                     VALUES(?,?,?,?,'failed',?,'qbittorrent',?,CURRENT_TIMESTAMP)")
            .bind(key).bind(sid).bind(if ep==3 {source.title.clone()}else{format!("{title} source {ep}")}).bind(format!("[{ep}]")).bind(client_id).bind(if ep==3 {"client_error"} else {"source_video_unverified"}).execute(&state.db).await.unwrap();
    }
    let spool = temp.path().canonicalize().unwrap().join("receive");
    let _worker_setting = paused_parent.then(|| SpoolSetting::set(&spool));
    let prior = if paused_parent {
        std::fs::create_dir(&spool).unwrap();
        if interrupted {
            Mock::given(method("GET"))
                .and(path(format!("/download/{}.torrent", source.view)))
                .respond_with(ResponseTemplate::new(503))
                .with_priority(1)
                .up_to_n_times(1)
                .expect(1)
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path(format!("/download/{}.torrent", source.view)))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(metainfo))
            .expect(1)
            .mount(&server)
            .await;
        Some(paused_episode_six(&state, &client, sid, &source, &server.uri()).await)
    } else {
        None
    };
    let summary = ryokan::services::recent_episodes::run_once(&state, &mut Default::default())
        .await
        .unwrap();
    if !failed_usenet {
        assert!(summary.contains("0 queued"), "{summary}");
        assert_eq!(client.adds.load(Ordering::SeqCst), 0);
        assert!(
            grabbed_torrents::get_all_pending(&state.db)
                .await
                .unwrap()
                .is_empty()
        );
        unset_nyaa_base();
        return;
    }
    assert!(
        summary.contains("1 queued, 0 held, 0 errors"),
        "{summary}\n{}",
        dump_logs(&state.db).await
    );
    let pending = grabbed_torrents::get_all_pending(&state.db).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].episode_numbers, wanted);
    if let Some((id, original)) = prior {
        assert_eq!(client.adds.load(Ordering::SeqCst), 0);
        assert_eq!(client.resumes.load(Ordering::SeqCst), 0);
        assert_eq!(
            existing_bound_sources::old_snapshot(&state, id).await,
            original
        );
        let wanted_native: Vec<_> = client
            .get_files(&source.hash)
            .await
            .unwrap()
            .into_iter()
            .enumerate()
            .filter(|(_, f)| f.wanted)
            .map(|(i, _)| i + 1)
            .collect();
        assert_eq!(wanted_native, [6]);
        let job = spool.join("jobs").join(
            pending[0]
                .hash
                .strip_prefix("receive-")
                .expect("isolated job ID"),
        );
        let request: serde_json::Value =
            serde_json::from_slice(&std::fs::read(job.join("request.json")).unwrap()).unwrap();
        assert_eq!(request["info_hash"], source.hash);
        let selected = request["files"].as_array().unwrap();
        assert_eq!(selected.len(), wanted.len());
        for (slot, file) in wanted.iter().zip(selected) {
            let index = *slot as usize - 1;
            assert_eq!(file["index"], index);
            assert_eq!(file["name"], source.files[index]);
        }
        complete_receive_only(&state, &job, &source, &request).await;
        let receipt_path = job.join("result.json");
        let original_receipt = std::fs::read(&receipt_path).unwrap();
        let mut invalid: Value = serde_json::from_slice(&original_receipt).unwrap();
        invalid["uploaded_bytes"] = json!(1);
        std::fs::write(&receipt_path, invalid.to_string()).unwrap();
        ryokan::services::post_processing::run_once(&state).await;
        assert_eq!(
            grabbed_torrents::get_all_pending(&state.db)
                .await
                .unwrap()
                .len(),
            1
        );
        let tags = episode_tags::get_for_series(&state.db, sid).await.unwrap();
        assert!(wanted.iter().all(|ep| tags[ep].state != "completed"));
        std::fs::write(&receipt_path, original_receipt).unwrap();
        ryokan::services::post_processing::run_once(&state).await;
        let result = grabbed_torrents::get_by_id(&state.db, pending[0].id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.state, "imported", "{}", dump_logs(&state.db).await);
        let tags = episode_tags::get_for_series(&state.db, sid).await.unwrap();
        for ep in wanted {
            assert_eq!(tags[&ep].state, "completed");
        }
        for ep in [2, 6, 8] {
            assert_eq!(
                std::fs::read(season.join(format!("{title} - S01E{ep:02}.mkv"))).unwrap(),
                b"existing episode"
            );
        }
        assert_eq!(
            existing_bound_sources::old_snapshot(&state, id).await,
            original
        );
        assert_eq!(client.resumes.load(Ordering::SeqCst), 0);
    } else {
        assert_eq!(client.adds.load(Ordering::SeqCst), 1);
        assert_eq!(client.resumes.load(Ordering::SeqCst), 1);
        saved(&state, &source, &wanted).await;
    }
    unset_nyaa_base();
}

async fn automatic_decision(
    state: &AppState,
    source: &Source,
    base: &str,
) -> ryokan::services::source_numbering::BoundSourceProof {
    use ryokan::services::source_numbering::{
        automatic::{DomainCandidate, resolve_unique},
        load_domain,
    };
    let domain = load_domain(&state.db, source.root).await.unwrap();
    let decision = resolve_unique(
        &source.hash,
        &source.files,
        &[source.root],
        &[DomainCandidate {
            root_anilist_id: source.root,
            domain: Ok(domain),
        }],
    )
    .unwrap()
    .build_proof_for_owner(source.root, &format!("{base}/view/{}", source.view))
    .unwrap()
    .unwrap();
    ryokan::models::source_numbering::save_automatic(&state.db, &decision)
        .await
        .unwrap();
    decision
}

#[rstest::rstest]
#[case::singleton(&[8], "verified")]
#[case::dry_alternate(&[8], "rotate")]
#[case::stopped_disjoint(&[8], "parent")]
#[case::stopped_priorities_changed(&[8], "priority")]
#[case::parent_disappears(&[8], "gone")]
#[case::changed_on_restart(&[8], "restart")]
#[case::unmarked_with_redirected_special(&[1,2,8,10,12,20], "redirect")]
#[case::unmarked_waits_for_exact_proof(&[1,2,8,10,12,20], "unmarked")]
#[case::next_scheduled_window(&[1,2,8,10,12,20], "next")]
#[case::previously_checked(&[1,2,8,10,12,20], "legacy")]
#[case::rejected_selection(&[1,2,5,7,10,12], "retry")]
#[case::rejected_cooldown(&[1,2,5,7,10,12], "cooldown")]
#[case::changed_result(&[1,2,5,7,10,12], "receipt")]
#[case::rejected_before_update(&[1,2,5,7,10,12], "historic")]
#[case::newer_outcome_wins(&[1,2,5,7,10,12], "newer")]
#[case::download_resumed(&[8], "race")]
#[case::rollback_republishes_original(&[8], "rollback")]
#[case::scattered_partial(&[1,2,5,7,10,12], "partial")]
#[case::scattered(&[1,2,5,7,10,12], "verified")]
#[case::missing_dialogue(&[1,2], "subtitles")]
#[case::unknown_audio(&[1,2], "unverified")]
#[case::below_target(&[1,2], "resolution")]
#[case::early_resolution(&[1,2,8,10,12,20], "measure_header")]
#[case::unlabelled_verified(&[1,2,8,10,12,20], "measure")]
#[case::unlabelled_below_target(&[1,2,8,10,12,20], "measure_low")]
#[case::unlabelled_missing_dialogue(&[1,2,8,10,12,20], "measure_subs")]
#[case::prior_claim(&[1,2], "occupied")]
#[case::legacy_filename(&[1,2,8,10,12,20], "unsafe_path")]
#[case::filename_receipt_changes(&[1,2,8,10,12,20], "unsafe_path_race")]
#[tokio::test]
async fn stranded_pack_upgrade_only_receives_verified_slots(
    #[case] wanted: &[i32],
    #[case] case: &str,
) {
    let good = matches!(
        case,
        "verified"
            | "rotate"
            | "partial"
            | "race"
            | "rollback"
            | "parent"
            | "priority"
            | "gone"
            | "restart"
    );
    let _gate = ENV_LOCK.lock().await;
    // Curated source 2025 sends absolute episode 26 to entry 4182.
    let id = if case == "redirect" { 2025 } else { 99_839 };
    let title = "Harbor Crossings";
    let count = if case.starts_with("measure")
        || case.starts_with("unsafe_path")
        || matches!(case, "next" | "legacy" | "unmarked" | "redirect")
    {
        25
    } else {
        12
    };
    let (mut source, metainfo) = if case.starts_with("unsafe_path") {
        pack_with_data(id, title, "Fixture", count, None, None, "Harbor: Crossings")
    } else {
        sized_torrent_fixture(id, title, "Fixture", count)
    };
    if case == "redirect" {
        source.entries.push((4182, "Harbor Extra".into(), 1, 25));
    }
    let server = MockServer::start().await;
    serve(
        &server,
        &source,
        Some(published_page(&source, &source.hash, &source.files)),
    )
    .await;
    let raw: Vec<_> = wanted.iter().map(|n| *n as usize).collect();
    let (temp, state, sid, client) = fixture(&source, id, wanted, &raw).await;
    let full = automatic_decision(&state, &source, &server.uri()).await;
    let spool = temp.path().canonicalize().unwrap().join("receive");
    let _worker_setting = SpoolSetting::set(&spool);
    std::fs::create_dir(&spool).unwrap();
    let folder: String =
        sqlx::query_scalar("UPDATE series SET allow_upgrades=1 WHERE id=? RETURNING folder_name")
            .bind(sid)
            .fetch_one(&state.db)
            .await
            .unwrap();
    sqlx::query("UPDATE config SET media_requirements_enabled=1,minimum_resolution='720',target_resolution='1080',required_audio_languages='ja',required_subtitle_languages='en',minimum_subtitle_check=1,target_subtitle_check=1").execute(&state.db).await.unwrap();
    sqlx::query(
        "INSERT INTO download_clients(id,name,kind,url) VALUES(1,'Torrent','qbittorrent','test')",
    )
    .execute(&state.db)
    .await
    .unwrap();
    let season = temp.path().join("library").join(folder).join("Season 01");
    std::fs::create_dir_all(&season).unwrap();
    for ep in 1..=i32::from(count) {
        sqlx::query("INSERT INTO episode_quality_tags(series_id,episode_number,quality_tag,release_title,state) VALUES(?,?,'WEB-720p','Installed','completed')")
            .bind(sid).bind(ep).execute(&state.db).await.unwrap();
        let height = if wanted.contains(&ep) { 720 } else { 1080 };
        let path = season.join(format!("{title} - S01E{ep:02}.mkv"));
        std::fs::write(&path, b"existing").unwrap();
        seed_probe(&state,&path,&json!({"format":{"duration":"1440"},"streams":[
            {"index":0,"codec_type":"video","codec_name":"h264","width":height*16/9,"height":height},
            {"index":1,"codec_type":"audio","codec_name":"aac","tags":{"language":"jpn"}},
            {"index":2,"codec_type":"subtitle","codec_name":"ass","tags":{"language":"eng","title":"Full subtitles"}}]})).await;
    }
    *client.occupied.lock().unwrap() = Some((
        client.item.lock().unwrap().clone(),
        client.files.lock().unwrap().clone(),
    ));
    if case.starts_with("unsafe_path") {
        use std::fs;
        let names: Vec<_> = wanted
            .iter()
            .map(|ep| source.files[*ep as usize - 1].clone())
            .collect();
        let proof = full.narrow_to(&names).unwrap();
        let (id, key, request) = ryokan::test_support::seed_private_upgrade(
            &state.db,
            sid,
            &source.title,
            &proof,
            &metainfo,
        )
        .await;
        let job = spool
            .join("jobs")
            .join(key.strip_prefix("receive-").unwrap());
        fs::create_dir_all(&job).unwrap();
        fs::write(job.join("request.json"), &request).unwrap();
        fs::write(job.join("source.torrent"), &metainfo).unwrap();
        let error = job.join("error.json");
        let hold =
            json!({"reason":"unsafe native filename","info_hash":source.hash,"retryable":false})
                .to_string();
        fs::write(&error, &hold).unwrap();
        sqlx::query("UPDATE config SET upgrade_search_enabled=1,auto_redownload_failed=1")
            .execute(&state.db)
            .await
            .unwrap();
        server.reset().await;
        let poll = || async {
            Box::pin(ryokan::services::post_processing::run_once(&state)).await;
            ryokan::services::upgrade::wait_for_pack_rotation().await;
        };
        poll().await;
        let grab = grabbed_torrents::get_by_id(&state.db, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(grab.state, "failed", "{}", dump_logs(&state.db).await);
        // A stale event, changed receipt, or any sign of a transfer cannot authorize a search.
        fs::write(&error, hold.replace(&source.hash, &"a".repeat(40))).unwrap();
        poll().await;
        fs::write(&error, &hold).unwrap();
        fs::write(job.join("selection.json"), &request).unwrap();
        poll().await;
        // An overlapping scheduled sweep cannot reclaim a held private selection.
        let scan = Box::pin(ryokan::services::upgrade::run_once(&state))
            .await
            .unwrap();
        assert_eq!(scan.upgrades_submitted, 0);
        fs::remove_file(job.join("selection.json")).unwrap();
        assert!(server.received_requests().await.unwrap().is_empty());
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM episode_upgrade_outcomes WHERE grab_id=? AND outcome='pack_failed' AND import_rejection IS NULL").bind(id).fetch_one(&state.db).await.unwrap(),6);
        *client.stranded.lock().unwrap() = Some(metainfo);
        next_after_rejection(&state, &server, &grab, &job, &source, case).await;
        assert_eq!(client.adds.load(Ordering::SeqCst), 0);
        assert_eq!(client.resumes.load(Ordering::SeqCst), 0);
        return;
    }
    *client.stranded.lock().unwrap() = Some(metainfo);
    if case == "occupied" {
        sqlx::query("INSERT INTO interrupted_pack_adds(client_id,info_hash,marker,isolated,attempts) VALUES(1,?,'spent',0,1)")
            .bind(&source.hash).execute(&state.db).await.unwrap();
    }
    let result = Box::pin(ryokan::services::upgrade::run_once(&state))
        .await
        .unwrap();
    if case == "occupied" {
        assert_eq!(result.upgrades_submitted, 0);
        assert!(
            grabbed_torrents::get_all_pending(&state.db)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(!spool.join("jobs").exists());
        assert_eq!(client.adds.load(Ordering::SeqCst), 0);
        assert_eq!(client.resumes.load(Ordering::SeqCst), 0);
        return;
    }
    assert_eq!(
        result.upgrades_submitted,
        1,
        "{}",
        dump_logs(&state.db).await
    );
    let pending = grabbed_torrents::get_all_pending(&state.db).await.unwrap();
    assert_eq!(pending.len(), 1);
    let grab = &pending[0];
    assert!(grab.is_batch);
    assert_eq!(grab.episode_numbers, wanted);
    let dir = spool
        .join("jobs")
        .join(grab.hash.strip_prefix("receive-").unwrap());
    let request: Value =
        serde_json::from_slice(&std::fs::read(dir.join("request.json")).unwrap()).unwrap();
    assert_eq!(
        request["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["index"].as_i64().unwrap() as i32 + 1)
            .collect::<Vec<_>>(),
        wanted
    );
    std::fs::remove_file(dir.join("request.json")).unwrap();
    Box::pin(ryokan::services::post_processing::run_once(&state)).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&std::fs::read(dir.join("request.json")).unwrap()).unwrap(),
        request
    );
    let original_hash = source.hash.clone();
    let mut dir = dir;
    let mut request = request;
    let mut grab = grab.clone();
    let parent = matches!(case, "parent" | "priority" | "gone" | "restart");
    let mut previous = None;
    if parent || matches!(case, "rotate" | "partial" | "race" | "rollback") {
        sqlx::query("UPDATE config SET upgrade_search_enabled=1,auto_redownload_failed=1")
            .execute(&state.db)
            .await
            .unwrap();
        sqlx::query("UPDATE grabbed_torrents SET verification='unverifiable' WHERE id=?")
            .bind(grab.id)
            .execute(&state.db)
            .await
            .unwrap();
        if case == "rollback" {
            sqlx::query("CREATE TRIGGER reject_handoff BEFORE INSERT ON grabbed_torrents BEGIN SELECT RAISE(ABORT,'simulated conflict'); END").execute(&state.db).await.unwrap();
        }
        server.reset().await;
        let (mut second, metadata) = named_torrent_fixture(id, title, "Alternate");
        second.view += 1;
        if parent {
            previous = Some(paused_episode_six(&state, &client, sid, &second, &server.uri()).await);
            if case == "priority" {
                client.occupied.lock().unwrap().as_mut().unwrap().1[7].wanted = true;
            }
        } else {
            automatic_decision(&state, &second, &server.uri()).await;
        }
        let (mut broken, _) = named_torrent_fixture(id, title, "Broken");
        broken.view += 2;
        automatic_decision(&state, &broken, &server.uri()).await;
        let rows = nyaa_row(&source.hash, source.view, &source.title, "40 GiB", 50)
            + &nyaa_row(&broken.hash, broken.view, &broken.title, "40 GiB", 40)
            + &nyaa_row(&second.hash, second.view, &second.title, "40 GiB", 20);
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page(&rows)))
            .mount(&server)
            .await;
        for pack in [&source, &broken, &second] {
            Mock::given(method("GET"))
                .and(path(format!("/view/{}", pack.view)))
                .respond_with(ResponseTemplate::new(200).set_body_string(published_page(
                    pack,
                    &pack.hash,
                    &pack.files,
                )))
                .mount(&server)
                .await;
        }
        // Completed installed tags must not allow a second native upgrade.
        let again = Box::pin(ryokan::services::upgrade::run_once(&state))
            .await
            .unwrap();
        assert_eq!(again.episodes_checked, 0);
        assert!(server.received_requests().await.unwrap().is_empty());
        let staging = dir.join("staging");
        std::fs::create_dir(&staging).unwrap();
        let data = staging.join("partial");
        let race = case == "race";
        let changed = data.clone();
        Mock::given(method("GET"))
            .and(path(format!("/download/{}.torrent", second.view)))
            .respond_with(move |_: &wiremock::Request| {
                if race {
                    std::fs::write(&changed, b"late piece").unwrap();
                }
                ResponseTemplate::new(200).set_body_bytes(metadata.clone())
            })
            .mount(&server)
            .await;
        std::fs::write(dir.join("selection.json"), request.to_string()).unwrap();
        let t = chrono::Utc::now().timestamp();
        let partial = case == "partial";
        let report = json!({"request":request,"checked":if partial{350}else{0},"sampled_at":t,"idle_turns":3,"retry_at":t+3600,"partial":partial});
        std::fs::write(dir.join("progress.json"), report.to_string()).unwrap();
        Box::pin(ryokan::services::post_processing::run_once(&state)).await;
        let wait: String =
            sqlx::query_scalar("SELECT import_wait FROM grabbed_torrents WHERE id=?")
                .bind(grab.id)
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert!(wait.contains("Retry eligible"), "{wait}");
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            ryokan::services::upgrade::wait_for_pack_rotation(),
        )
        .await
        .unwrap();
        let pending = grabbed_torrents::get_all_pending(&state.db).await.unwrap();
        assert_eq!(pending.len(), 1);
        if matches!(case, "rotate" | "parent" | "gone" | "restart") {
            let downloads = server
                .received_requests()
                .await
                .unwrap()
                .into_iter()
                .map(|r| r.url.path().to_string())
                .filter(|p| p.starts_with("/download/"))
                .collect::<Vec<_>>();
            assert_eq!(
                downloads,
                vec![
                    format!("/download/{}.torrent", broken.view),
                    format!("/download/{}.torrent", second.view)
                ]
            );
            assert_ne!(
                pending[0].id,
                grab.id,
                "{} {:?}",
                dump_logs(&state.db).await,
                server
                    .received_requests()
                    .await
                    .unwrap()
                    .iter()
                    .map(|r| r.url.path())
                    .collect::<Vec<_>>()
            );
            assert!(dir.join("parked-request.json").is_file() && staging.is_dir());
            assert!(!dir.join("request.json").exists());
            assert_eq!(
                grabbed_torrents::get_by_id(&state.db, grab.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .state,
                "failed"
            );
            grab = pending[0].clone();
            assert_eq!(grab.episode_numbers, wanted);
            dir = spool
                .join("jobs")
                .join(grab.hash.strip_prefix("receive-").unwrap());
            request =
                serde_json::from_slice(&std::fs::read(dir.join("request.json")).unwrap()).unwrap();
            assert_eq!(request["info_hash"], second.hash);
            assert_eq!(request["files"].as_array().unwrap().len(), 1);
            assert_eq!(request["files"][0]["index"], 7);
            if matches!(case, "gone" | "restart") {
                if case == "restart" {
                    client.occupied.lock().unwrap().as_mut().unwrap().1[7].wanted = true;
                } else {
                    let (id, _) = previous.unwrap();
                    sqlx::query(
                    "UPDATE grabbed_torrents SET client_removed_at=CURRENT_TIMESTAMP WHERE id=?",
                )
                .bind(id)
                .execute(&state.db)
                .await
                .unwrap();
                }
                std::fs::remove_file(dir.join("request.json")).unwrap();
                Box::pin(ryokan::services::post_processing::run_once(&state)).await;
                assert!(!dir.join("request.json").exists());
                assert_eq!(
                    grabbed_torrents::get_all_pending(&state.db)
                        .await
                        .unwrap()
                        .len(),
                    1
                );
                return;
            }
            source = second;
        } else {
            if case == "rollback" {
                assert!(
                    dir.join("parked-request.json").is_file() && !dir.join("request.json").exists()
                );
                Box::pin(ryokan::services::post_processing::run_once(&state)).await;
                assert_eq!(
                    serde_json::from_slice::<Value>(
                        &std::fs::read(dir.join("request.json")).unwrap()
                    )
                    .unwrap(),
                    request
                );
            } else if case == "priority" {
                assert!(dir.join("request.json").exists());
            } else if race {
                assert_eq!(std::fs::read(&data).unwrap(), b"late piece");
            } else {
                assert!(wait.contains("58.3%") && wait.contains("Partial download kept"));
                assert!(!dir.join("last-alternate").exists());
            }
            assert_eq!(pending[0].id, grab.id);
            assert!(dir.join("request.json").exists());
        }
    }
    complete_receive_only(&state, &dir, &source, &request).await;
    if !good {
        let last = dir.join("output").join(&source.files[1]);
        let audio = if case == "unverified" { "und" } else { "jpn" };
        let subtitle = if case.starts_with("measure")
            || matches!(
                case,
                "subtitles"
                    | "unmarked"
                    | "redirect"
                    | "next"
                    | "legacy"
                    | "retry"
                    | "historic"
                    | "newer"
                    | "cooldown"
                    | "receipt"
            ) {
            "ita"
        } else {
            "eng"
        };
        let height = if case == "resolution" { 720 } else { 1080 };
        seed_probe(
            &state,
            &last,
            &json!({"format":{"duration":"1440"},"streams":[
            {"index":0,"codec_type":"video","codec_name":"h264","width":height*16/9,"height":height},
            {"index":1,"codec_type":"audio","codec_name":"aac","tags":{"language":audio}},
            {"index":2,"codec_type":"subtitle","codec_name":"ass","tags":{"language":subtitle}}]}),
        )
        .await;
    }
    Box::pin(ryokan::services::post_processing::run_once(&state)).await;
    let after = grabbed_torrents::get_by_id(&state.db, grab.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        after.state,
        match case {
            _ if good => "imported",
            "unverified" => "pending",
            _ => "failed",
        },
        "{:?} {}",
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT import_wait FROM grabbed_torrents WHERE id=?"
        )
        .bind(grab.id)
        .fetch_one(&state.db)
        .await
        .unwrap(),
        dump_logs(&state.db).await
    );
    let tags = episode_tags::get_for_series(&state.db, sid).await.unwrap();
    if case == "subtitles" {
        let rejection: String = sqlx::query_scalar(
            "SELECT import_rejection FROM episode_upgrade_outcomes WHERE series_id=? AND episode=2",
        )
        .bind(sid)
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!(rejection, "subtitles");
    }
    for ep in 1..=i32::from(count) {
        assert_eq!(tags[&ep].state, "completed");
        if good && wanted.contains(&ep) {
            assert_eq!(tags[&ep].release_title, source.title);
        } else {
            assert_eq!(tags[&ep].release_title, "Installed");
            assert_eq!(
                std::fs::read(season.join(format!("{title} - S01E{ep:02}.mkv"))).unwrap(),
                b"existing"
            );
        }
    }
    if let Some((id, old)) = previous {
        assert_eq!(old, existing_bound_sources::old_snapshot(&state, id).await);
        assert!(client.occupied_reads.load(Ordering::SeqCst) > 0);
        let owned = client.occupied.lock().unwrap();
        let (item, files) = owned.as_ref().unwrap();
        assert_eq!(item.state_kind, DownloadItemState::PausedComplete);
        for (i, file) in files.iter().enumerate() {
            assert_eq!(file.wanted, i == 5 || (case == "priority" && i == 7));
        }
    }
    if case.starts_with("measure")
        || matches!(
            case,
            "next"
                | "legacy"
                | "unmarked"
                | "redirect"
                | "retry"
                | "historic"
                | "newer"
                | "cooldown"
                | "receipt"
        )
    {
        Box::pin(rejected_retry(
            &state, &server, sid, &grab, &source, &dir, &spool, case,
        ))
        .await;
    }
    assert_eq!(client.adds.load(Ordering::SeqCst), 0);
    assert_eq!(client.resumes.load(Ordering::SeqCst), 0);
    assert!(
        client
            .get_files(&original_hash)
            .await
            .unwrap()
            .iter()
            .all(|f| f.wanted && f.progress == 0.0)
    );
}

#[allow(clippy::too_many_arguments)]
async fn rejected_retry(
    state: &AppState,
    server: &MockServer,
    sid: i64,
    grab: &grabbed_torrents::GrabbedTorrent,
    first: &Source,
    dir: &std::path::Path,
    spool: &std::path::Path,
    case: &str,
) {
    let old = std::fs::read(dir.join("result.json")).unwrap();
    let outcomes: Vec<(i32,String,Option<String>)> = sqlx::query_as(
        "SELECT episode,outcome,import_rejection FROM episode_upgrade_outcomes WHERE grab_id=? ORDER BY episode")
        .bind(grab.id).fetch_all(&state.db).await.unwrap();
    assert_eq!(outcomes.len(), 6);
    for (number, status, reason) in outcomes {
        assert_eq!(status, "pack_rejected");
        assert_eq!(reason.as_deref(), (number == 2).then_some("subtitles"));
    }
    if case == "historic" {
        sqlx::query("UPDATE episode_upgrade_outcomes SET outcome='queued' WHERE grab_id=?")
            .bind(grab.id)
            .execute(&state.db)
            .await
            .unwrap();
    } else if case == "receipt" {
        let mut altered: Value = serde_json::from_slice(&old).unwrap();
        altered["uploaded_bytes"] = json!(1);
        std::fs::write(dir.join("result.json"), altered.to_string()).unwrap();
    } else if case == "cooldown" {
        for prior in 1..ryokan::services::redownload::LOOP_BREAKER {
            sqlx::query("INSERT INTO grabbed_torrents(hash,series_id,torrent_name,episode_numbers,state,failure_reason)
                VALUES(?,?,'Prior failure','[11]','failed','receive_only_rejected')")
                .bind(format!("receive-{prior:032x}")).bind(sid).execute(&state.db).await.unwrap();
        }
    } else if case == "newer" {
        sqlx::query("UPDATE episode_upgrade_outcomes SET outcome='policy_hold',grab_id=NULL WHERE grab_id=? AND episode=5")
            .bind(grab.id).execute(&state.db).await.unwrap();
    }
    sqlx::query("UPDATE config SET upgrade_search_enabled=1,auto_redownload_failed=1")
        .execute(&state.db)
        .await
        .unwrap();
    server.reset().await;
    let count = first.files.len() as u8;
    let measure = case.starts_with("measure");
    if measure {
        // The rejected selection already had its immediate check. Exercise
        // the next scheduled search, including discovery after a restart.
        sqlx::query(
            "UPDATE episode_upgrade_outcomes SET outcome='pack_retry_checked' WHERE grab_id=?",
        )
        .bind(grab.id)
        .execute(&state.db)
        .await
        .unwrap();
    }
    let mut header = b"\x1a\x45\xdf\xa3\x80\x18\x53\x80\x67\xff\x16\x54\xae\x6b\x8f\xae\x8d\x83\x81\x01\xe0\x88\xb0\x82\x02\xd0\xba\x82\x01\xe0".to_vec();
    header.resize(16384, 0);
    let early = cfg!(unix) && case == "measure_header";
    let (mut second, metadata) = pack_with_data(
        first.root,
        "Harbor Crossings",
        "Alternate",
        count + u8::from(case == "redirect"),
        (!measure).then_some("1080p"),
        early.then_some(&header),
        "Harbor Crossings",
    );
    second.view += 1;
    let mut rows = nyaa_row(&first.hash, first.view, &first.title, "40 GiB", 80);
    if case == "unmarked" {
        // This release needs a preliminary file-list check to recognize it as
        // a pack, and a separate exact proof before a private transfer.
        second.title = "[Alternate] Harbor Crossings (1080p)".into();
    }
    let extra = if case == "redirect" {
        // Two titles but no explicit batch marker. A higher-seeded copy
        // has one more file outside every known numbering domain.
        let mut extra = sized_torrent_fixture(first.root, "Harbor Crossings", "Extra", count + 2).0;
        extra.view += 2;
        for (pack, group) in [(&mut second, "Alternate"), (&mut extra, "Extra")] {
            pack.title = format!(
                "[{group}] Harbor Crossings | Harbor Crossings [Dual Audio 10bit BD1080p][HEVC-x265]"
            );
        }
        rows += &nyaa_row(&extra.hash, extra.view, &extra.title, "42 GiB", 85);
        Mock::given(method("GET"))
            .and(path(format!("/view/{}", extra.view)))
            .respond_with(ResponseTemplate::new(200).set_body_string(published_page(
                &extra,
                &extra.hash,
                &extra.files,
            )))
            .mount(server)
            .await;
        Some(extra)
    } else {
        None
    };
    let scheduled = matches!(case, "next" | "legacy" | "unmarked");
    if scheduled || early {
        rows += &unmapped_packs(server, first.root, count).await;
    }
    if !scheduled && case != "redirect" {
        automatic_decision(state, &second, &server.uri()).await;
    }
    if measure {
        let (low, _) = pack_fixture(first.root, "Harbor Crossings", "Same", count, Some("720p"));
        let (dead, _) = sized_torrent_fixture(first.root, "Harbor Crossings", "Dry", count);
        rows += &nyaa_row(&low.hash, second.view + 1, &low.title, "20 GiB", 90);
        rows += &nyaa_row(&dead.hash, second.view + 2, &dead.title, "50 GiB", 0);
        sqlx::query("UPDATE config SET minimum_torrent_seeders=1")
            .execute(&state.db)
            .await
            .unwrap();
    }
    rows += &nyaa_row(&second.hash, second.view, &second.title, "40 GiB", 20);
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page(&rows)))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/view/{}", second.view)))
        .respond_with(ResponseTemplate::new(200).set_body_string(published_page(
            &second,
            &second.hash,
            &second.files,
        )))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/download/{}.torrent", second.view)))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(metadata))
        .mount(server)
        .await;
    Box::pin(ryokan::services::post_processing::run_once(state)).await;
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        ryokan::services::upgrade::wait_for_pack_rotation(),
    )
    .await
    .unwrap();
    if scheduled {
        let recent: String = sqlx::query_scalar(
            "SELECT recent FROM upgrade_pack_discovery WHERE series_id=? AND retry_grab=?",
        )
        .bind(sid)
        .bind(grab.id)
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!(
            serde_json::from_str::<Vec<String>>(&recent).unwrap().len(),
            3,
            "{}",
            dump_logs(&state.db).await
        );
        assert!(
            grabbed_torrents::get_all_pending(&state.db)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .all(|r| !r.url.path().starts_with("/download/"))
        );
        if case == "unmarked" {
            let detail: String = sqlx::query_scalar("SELECT detail FROM library_activity WHERE series_id=? AND action='Upgrade packs checked' ORDER BY id DESC LIMIT 1")
                .bind(sid).fetch_one(&state.db).await.unwrap();
            let report: Value = serde_json::from_str(&detail).unwrap();
            assert!(
                report["packs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|pack| pack["group"] == "Alternate" && pack["reason"] == "budget"),
                "{detail}"
            );
        }
        if case == "legacy" {
            sqlx::query("DELETE FROM upgrade_pack_discovery")
                .execute(&state.db)
                .await
                .unwrap();
        }
        let before = server.received_requests().await.unwrap().len();
        Box::pin(ryokan::services::post_processing::run_once(state)).await;
        ryokan::services::upgrade::wait_for_pack_rotation().await;
        assert_eq!(server.received_requests().await.unwrap().len(), before);
    }
    if measure {
        assert!(server.received_requests().await.unwrap().is_empty());
    }
    if scheduled || measure {
        let summary = Box::pin(ryokan::services::upgrade::run_once(state))
            .await
            .unwrap();
        assert_eq!(summary.episodes_checked, 6);
        assert_eq!(
            summary.upgrades_submitted,
            1,
            "{}",
            dump_logs(&state.db).await
        );
    }
    let pending = grabbed_torrents::get_all_pending(&state.db).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    if let Some(extra) = extra {
        assert!(
            requests
                .iter()
                .any(|r| r.url.path() == format!("/view/{}", extra.view))
        );
        assert!(
            requests
                .iter()
                .all(|r| r.url.path() != format!("/download/{}.torrent", extra.view))
        );
        let saved: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM source_numbering_decisions WHERE info_hash=?")
                .bind(&extra.hash)
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(saved, 0);
    }
    if matches!(case, "newer" | "cooldown" | "receipt") {
        assert!(
            pending.is_empty() && requests.is_empty(),
            "{}",
            dump_logs(&state.db).await
        );
        Box::pin(ryokan::services::post_processing::run_once(state)).await;
        ryokan::services::upgrade::wait_for_pack_rotation().await;
        if matches!(case, "receipt" | "cooldown") {
            let summary = Box::pin(ryokan::services::upgrade::run_once(state))
                .await
                .unwrap();
            assert_eq!(summary.upgrades_submitted, 0);
            assert_eq!(summary.episodes_checked, 0);
        }
        assert!(server.received_requests().await.unwrap().is_empty());
        return;
    }
    assert_eq!(
        pending.len(),
        1,
        "{} {:?}",
        dump_logs(&state.db).await,
        requests.iter().map(|r| r.url.path()).collect::<Vec<_>>()
    );
    assert_eq!(pending[0].episode_numbers, grab.episode_numbers);
    assert!(
        requests
            .iter()
            .all(|r| r.url.path() != format!("/view/{}", first.view)
                && r.url.path() != format!("/download/{}.torrent", first.view))
    );
    assert_eq!(std::fs::read(dir.join("result.json")).unwrap(), old);
    assert!(dir.join("output").join(&first.files[1]).exists());
    let job = spool
        .join("jobs")
        .join(pending[0].hash.strip_prefix("receive-").unwrap());
    let request: Value =
        serde_json::from_slice(&std::fs::read(job.join("request.json")).unwrap()).unwrap();
    assert_eq!(request["info_hash"], second.hash);
    assert_eq!(
        request["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["index"].as_i64().unwrap() as i32 + 1)
            .collect::<Vec<_>>(),
        grab.episode_numbers
    );
    if measure {
        let report: String = sqlx::query_scalar(
            "SELECT detail FROM library_activity WHERE series_id=? AND action='Upgrade packs checked' ORDER BY id DESC LIMIT 1"
        ).bind(sid).fetch_one(&state.db).await.unwrap();
        assert!(report.contains(r#""prior":[2,"subtitles"]"#));
        for code in ["previous", "availability", "no_gain", "measuring"] {
            assert!(report.contains(code), "{report}");
        }
        assert!(
            !report.contains(&second.hash)
                && !report.contains(&second.title)
                && !report.contains("http")
        );
    }
    #[cfg(unix)]
    if early {
        return early_retry(state, server, &pending[0], &job, &second, &request, &header).await;
    }
    complete_receive_only(state, &job, &second, &request).await;
    if matches!(case, "measure_low" | "measure_subs") {
        // Fail the last selected video. No earlier file may leak into the library.
        let last = job.join("output").join(&second.files[19]);
        let (height, lang, expected) = if case == "measure_low" {
            (720, "eng", "below_target")
        } else {
            (1080, "ita", "subtitles")
        };
        seed_probe(state, &last, &json!({"format":{"duration":"1440"},"streams":[
            {"index":0,"codec_type":"video","codec_name":"h264","width":height*16/9,"height":height},
            {"index":1,"codec_type":"audio","codec_name":"aac","tags":{"language":"jpn"}},
            {"index":2,"codec_type":"subtitle","codec_name":"ass","tags":{"language":lang}}]})).await;
        sqlx::query("UPDATE config SET auto_redownload_failed=0")
            .execute(&state.db)
            .await
            .unwrap();
        Box::pin(ryokan::services::post_processing::run_once(state)).await;
        let reason: String = sqlx::query_scalar("SELECT import_rejection FROM episode_upgrade_outcomes WHERE series_id=? AND episode=20")
            .bind(sid).fetch_one(&state.db).await.unwrap();
        assert_eq!(reason, expected);
        let tags = episode_tags::get_for_series(&state.db, sid).await.unwrap();
        assert!(tags.values().all(|tag| tag.release_title == "Installed"));
        return;
    }
    Box::pin(ryokan::services::post_processing::run_once(state)).await;
    assert_eq!(
        grabbed_torrents::get_by_id(&state.db, pending[0].id)
            .await
            .unwrap()
            .unwrap()
            .state,
        "imported",
        "{}",
        dump_logs(&state.db).await
    );
    let tags = episode_tags::get_for_series(&state.db, sid).await.unwrap();
    for ep in 1..=i32::from(count) {
        assert_eq!(
            tags[&ep].release_title,
            if grab.episode_numbers.contains(&ep) {
                &second.title
            } else {
                "Installed"
            }
        );
    }
}

// The three highest-ranked publications exhaust a lookup window. A subsequent
// attempt must reach the fourth without a saved proof or any manual input.
async fn unmapped_packs(server: &MockServer, root: i64, count: u8) -> String {
    let mut rows = String::new();
    for n in 2..=4 {
        let (mut bad, _) =
            sized_torrent_fixture(root, "Harbor Crossings", &format!("Trial{n}"), count);
        bad.view += n;
        rows += &nyaa_row(&bad.hash, bad.view, &bad.title, "40 GiB", 70);
        Mock::given(method("GET"))
            .and(path(format!("/view/{}", bad.view)))
            .respond_with(ResponseTemplate::new(200).set_body_string(published_page(
                &bad,
                &bad.hash,
                &["Unidentified.mkv".into()],
            )))
            .mount(server)
            .await;
    }
    rows
}

#[cfg(unix)]
async fn early_retry(
    state: &AppState,
    server: &MockServer,
    grab: &grabbed_torrents::GrabbedTorrent,
    job: &std::path::Path,
    second: &Source,
    request: &Value,
    header: &[u8],
) {
    use std::{fs, os::unix::fs::PermissionsExt};
    // ENV_LOCK is held by the fixture. The real container parser and piece
    // verifier run here. Only the independent external tool is stubbed.
    struct RestorePath(std::ffi::OsString);
    impl Drop for RestorePath {
        fn drop(&mut self) {
            unsafe {
                std::env::set_var("PATH", &self.0);
            }
        }
    }
    let old = RestorePath(std::env::var_os("PATH").unwrap());
    let probe = job.join("ffprobe");
    fs::write(
        &probe,
        r#"#!/bin/sh
echo '{"streams":[{"width":720,"height":480,"disposition":{"attached_pic":0}}]}'
"#,
    )
    .unwrap();
    fs::set_permissions(&probe, fs::Permissions::from_mode(0o700)).unwrap();
    unsafe {
        std::env::set_var(
            "PATH",
            std::env::join_paths(
                std::iter::once(job.to_owned()).chain(std::env::split_paths(&old.0)),
            )
            .unwrap(),
        );
    }
    let staged = job.join("staging").join(&second.files[0]);
    fs::create_dir_all(staged.parent().unwrap()).unwrap();
    let raw = fs::read(job.join("request.json")).unwrap();
    fs::write(job.join("selection.json"), &raw).unwrap();
    fs::write(
        job.join("progress.json"),
        json!({"request":request,"checked":header.len(),
        "partial":true,"sampled_at":chrono::Utc::now().timestamp(),"idle_turns":0,"retry_at":null})
        .to_string(),
    )
    .unwrap();
    server.reset().await;
    let hint = job.join("header-pause.json");
    let ack = job.join("header-paused.json");
    let poll = || async {
        Box::pin(ryokan::services::post_processing::run_once(state)).await;
        ryokan::services::upgrade::wait_for_pack_rotation().await;
    };
    let mut broken = header.to_vec();
    *broken.last_mut().unwrap() ^= 1;
    fs::write(&staged, broken).unwrap();
    poll().await;
    assert!(!hint.exists());
    fs::write(&staged, header).unwrap();
    poll().await;
    assert_eq!(
        fs::read(&hint).ok().as_ref(),
        Some(&raw),
        "{}",
        dump_logs(&state.db).await
    );
    for receipt in [
        json!({"request":request,"uploaded_bytes":1}),
        json!({"request":{"info_hash":second.hash,"files":[]},"uploaded_bytes":0}),
    ] {
        fs::write(&ack, receipt.to_string()).unwrap();
        poll().await;
        assert!(job.join("request.json").exists());
    }
    let receipt = json!({"request":request,"uploaded_bytes":0}).to_string();
    fs::write(&ack, &receipt).unwrap();
    sqlx::query("UPDATE config SET auto_redownload_failed=0")
        .execute(&state.db)
        .await
        .unwrap();
    poll().await;
    assert!(!ack.exists() && !hint.exists() && job.join("request.json").exists());
    sqlx::query("UPDATE config SET auto_redownload_failed=1")
        .execute(&state.db)
        .await
        .unwrap();
    poll().await;
    fs::write(&ack, &receipt).unwrap();
    poll().await;
    assert!(!job.join("result.json").exists());
    assert_eq!(
        fs::read(job.join("parked-request.json")).ok(),
        Some(raw),
        "{}",
        dump_logs(&state.db).await
    );
    assert_eq!(fs::read(&staged).unwrap(), header);
    let rejected: Vec<i32> = sqlx::query_scalar("SELECT episode FROM episode_upgrade_outcomes o JOIN grabbed_torrents g ON g.id=o.grab_id WHERE g.id=? AND g.completed_seen_at IS NULL AND o.import_rejection='header_resolution' AND o.outcome='pack_rejected'")
        .bind(grab.id).fetch_all(&state.db).await.unwrap();
    assert_eq!(rejected, [1]);
    assert!(server.received_requests().await.unwrap().is_empty());

    next_after_rejection(state, server, grab, job, second, "header").await;
    drop(old);
}

async fn next_after_rejection(
    state: &AppState,
    server: &MockServer,
    grab: &grabbed_torrents::GrabbedTorrent,
    job: &std::path::Path,
    second: &Source,
    case: &str,
) {
    use std::fs;
    let poll = || async {
        Box::pin(ryokan::services::post_processing::run_once(state)).await;
        ryokan::services::upgrade::wait_for_pack_rotation().await;
    };
    let (mut third, metadata) =
        sized_torrent_fixture(second.root, "Harbor Crossings", "Replacement", 25);
    third.view += 8;
    let mut rows = nyaa_row(&second.hash, second.view, &second.title, "40 GiB", 70);
    if case == "header" {
        // The previous job looked these up before handing off to the
        // unlabelled pack. Its 480p rejection starts a new job's search.
        rows += &unmapped_packs(server, second.root, 25).await;
    } else {
        automatic_decision(state, &third, &server.uri()).await;
    }
    // Higher-ranked, previously mapped sources must not consume the native
    // inspection window. Their release titles have no unsafe characters.
    for n in 1..=3 {
        let (mut invalid, _) = pack_with_data(
            second.root,
            "Harbor Crossings",
            &format!("Trial{n}"),
            25,
            Some("1080p"),
            None,
            "Harbor: Crossings",
        );
        invalid.view += n + 10;
        automatic_decision(state, &invalid, &server.uri()).await;
        rows += &nyaa_row(&invalid.hash, invalid.view, &invalid.title, "40 GiB", 60);
        Mock::given(method("GET"))
            .and(path(format!("/view/{}", invalid.view)))
            .respond_with(ResponseTemplate::new(200).set_body_string(published_page(
                &invalid,
                &invalid.hash,
                &invalid.files,
            )))
            .mount(server)
            .await;
    }
    rows += &nyaa_row(&third.hash, third.view, &third.title, "40 GiB", 20);
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page(&rows)))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/view/{}", third.view)))
        .respond_with(ResponseTemplate::new(200).set_body_string(published_page(
            &third,
            &third.hash,
            &third.files,
        )))
        .mount(server)
        .await;
    let changed = (case == "unsafe_path_race").then(|| job.join("cancelled"));
    Mock::given(method("GET"))
        .and(path(format!("/download/{}.torrent", third.view)))
        .respond_with(move |_: &wiremock::Request| {
            if let Some(marker) = &changed {
                fs::write(marker, b"cancelled").unwrap();
            }
            ResponseTemplate::new(200).set_body_bytes(metadata.clone())
        })
        .mount(server)
        .await;
    poll().await;
    let pending = grabbed_torrents::get_all_pending(&state.db).await.unwrap();
    let fetched: Vec<_> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| r.url.path().to_string())
        .filter(|p| p.starts_with("/download/"))
        .collect();
    assert_eq!(
        fetched,
        [format!("/download/{}.torrent", third.view)],
        "{}",
        dump_logs(&state.db).await
    );
    if case == "unsafe_path_race" {
        assert!(pending.is_empty() && job.join("cancelled").exists());
        return;
    }
    assert_eq!(pending.len(), 1, "{}", dump_logs(&state.db).await);
    assert_eq!(pending[0].episode_numbers, grab.episode_numbers);
    let next = job
        .parent()
        .unwrap()
        .join(pending[0].hash.strip_prefix("receive-").unwrap());
    let selected: Value =
        serde_json::from_slice(&fs::read(next.join("request.json")).unwrap()).unwrap();
    let report: String = sqlx::query_scalar(
        "SELECT detail FROM library_activity WHERE series_id=? AND action='Upgrade packs checked' ORDER BY id DESC LIMIT 1"
    ).bind(grab.series_id).fetch_one(&state.db).await.unwrap();
    if case == "header" {
        assert!(
            report.contains(r#""prior":[1,"header_resolution"]"#),
            "{report}"
        );
    }
    assert_eq!(
        report.matches(r#""reason":"unsafe_path""#).count(),
        if case == "header" { 3 } else { 4 },
        "{report}"
    );
    assert_eq!(selected["info_hash"], third.hash);
    assert_eq!(
        selected["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["index"].as_i64().unwrap() as i32 + 1)
            .collect::<Vec<_>>(),
        grab.episode_numbers
    );
    assert!(
        episode_tags::get_for_series(&state.db, grab.series_id)
            .await
            .unwrap()
            .values()
            .all(|tag| tag.release_title == "Installed")
    );
    complete_receive_only(state, &next, &third, &selected).await;
    poll().await;
    assert_eq!(
        grabbed_torrents::get_by_id(&state.db, pending[0].id)
            .await
            .unwrap()
            .unwrap()
            .state,
        "imported",
        "{}",
        dump_logs(&state.db).await
    );
    let tags = episode_tags::get_for_series(&state.db, grab.series_id)
        .await
        .unwrap();
    for ep in 1..=25 {
        assert_eq!(
            tags[&ep].release_title,
            if grab.episode_numbers.contains(&ep) {
                &third.title
            } else {
                "Installed"
            }
        );
    }
}
