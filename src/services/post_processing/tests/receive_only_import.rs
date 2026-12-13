use super::*;
use crate::models::{
    grabbed_torrents::source_replay::{self, SourceRef},
    media_probe_cache, source_numbering as decisions,
};
use crate::services::{
    media_info::FileIdentity,
    receive_only,
    release_numbering::ReleaseMapping,
    source_numbering::{self, DomainEntry},
    torrent_file,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::fs;

const TITLE: &str = "Quiet Horizon";

fn source() -> (Vec<u8>, source_numbering::BoundSourceProof) {
    let names: Vec<_> = (1..=3).map(|n| format!("{TITLE} - {n:02}.mkv")).collect();
    // Three four-byte files, each in its own v1 piece. The first is the
    // completed native selection. Only files two and three are received.
    let mut info = b"d5:filesl".to_vec();
    for name in &names {
        info.extend(format!("d6:lengthi4e4:pathl{}:{}ee", name.len(), name).bytes());
    }
    info.extend(b"e4:name4:Pack12:piece lengthi4e6:pieces60:");
    for ep in 1..=3 {
        info.extend(sha1_smol::Sha1::from([ep; 4].as_slice()).digest().bytes());
    }
    info.push(b'e');
    let mut data = b"d4:info".to_vec();
    data.extend(info);
    data.push(b'e');
    let hash = torrent_file::torrent_info_hash(&data).unwrap();
    let id = 9000001;
    let entries = vec![DomainEntry {
        anilist_id: id,
        title: TITLE.into(),
        format: "TV".into(),
        episodes: Some(3),
        provider_episodes: Some(vec![1, 2, 3]),
    }];
    let domain = source_numbering::tests::domain(id, TITLE, 3, entries);
    let names: Vec<_> = names.iter().map(|n| format!("Pack/{n}")).collect();
    let proof = source_numbering::prepare_review(domain, &hash, &names, id)
        .unwrap()
        .confirm(&names)
        .unwrap();
    (data, proof)
}

struct RestoreSpool(Option<std::ffi::OsString>);
impl Drop for RestoreSpool {
    fn drop(&mut self) {
        // The only in-process test that sets this optional worker path.
        unsafe {
            match &self.0 {
                Some(v) => std::env::set_var("RYOKAN_RECEIVE_ONLY_DIR", v),
                None => std::env::remove_var("RYOKAN_RECEIVE_ONLY_DIR"),
            }
        }
    }
}

#[tokio::test]
async fn receive_only_import_restarts_and_requires_verified_files_before_filling_missing_slots() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _restore = RestoreSpool(std::env::var_os("RYOKAN_RECEIVE_ONLY_DIR"));
    for failure in [
        "worker",
        "subtitles",
        "cancelled",
        "remove_series",
        "remove_jobs",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let spool = root.join("spool");
        let media = root.join("library");
        unsafe { std::env::set_var("RYOKAN_RECEIVE_ONLY_DIR", &spool) };
        let db = in_memory_pool().await;
        seed_config(&db, &media).await;
        sqlx::query("UPDATE config SET media_requirements_enabled=1,minimum_resolution='720',target_resolution='1080',required_audio_languages='ja',required_subtitle_languages='en',minimum_subtitle_check=1,post_processing_mode='hardlink',auto_redownload_failed=0").execute(&db).await.unwrap();
        let (bytes, full) = source();
        let sid = seed_series(&db, full.target_anilist_id, TITLE).await;
        sqlx::query("UPDATE series SET format='TV',episodes=3 WHERE id=?")
            .bind(sid)
            .execute(&db)
            .await
            .unwrap();
        decisions::save_reviewed(&db, &full).await.unwrap();
        sqlx::query("INSERT INTO download_clients(id,name,kind,url) VALUES(1,'Original','qbittorrent','http://localhost')").execute(&db).await.unwrap();
        let owner = SourceRef {
            client_id: Some(1),
            ..Default::default()
        };
        let old = full.narrow_to(&full.published_files[..1]).unwrap();
        let old_mapping = ReleaseMapping::from_bound_source(&old).unwrap();
        let original = source_replay::record(
            &db,
            &full.info_hash,
            "Pack",
            sid,
            &[1],
            true,
            Some(&old_mapping),
            None,
            owner,
        )
        .await
        .unwrap()
        .unwrap();
        sqlx::query("UPDATE grabbed_torrents SET state='imported',verification='verified',imported_at=CURRENT_TIMESTAMP,imported_episode_coverage=? WHERE id=?")
            .bind(json!({sid.to_string():[1]}).to_string()).bind(original.id).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO torrent_seed_reviews(client_id,hash,name,verdict,reason,control) VALUES(1,?,'Pack','unverified','Skipped','Already paused; never resumed')").bind(&full.info_hash).execute(&db).await.unwrap();
        let selected = full.narrow_to(&full.published_files[1..]).unwrap();
        let mapping = ReleaseMapping::from_bound_source(&selected)
            .unwrap()
            .into_missing_backfill()
            .unwrap();
        let key = receive_only::receipt_key(&selected).unwrap();
        let grab = source_replay::record(
            &db,
            &key,
            "Pack",
            sid,
            &[2, 3],
            true,
            Some(&mapping),
            None,
            owner,
        )
        .await
        .unwrap()
        .unwrap();
        for ep in [2, 3] {
            crate::models::episode_tags::record_grab(
                &db,
                sid,
                ep,
                &crate::services::source::ClassificationResult::unknown(),
                "Pack",
                "",
                4,
                true,
            )
            .await
            .unwrap();
        }
        let dir = receive_only::job_path(&key).unwrap();
        let output = dir.join("output");
        fs::create_dir_all(output.join("Pack")).unwrap();
        fs::write(dir.join("source.torrent"), &bytes).unwrap();
        let native = Arc::new(BatchClient::new(
            complete_torrent(&full.info_hash, &root),
            vec![],
        ));
        let state = build_test_app_state(db.clone(), Some(native.clone()));
        // Rehearse a restart after database commit, before request publication.
        post_processing::run_once(&state).await;
        assert_eq!(grab_state(&db, grab.id).await, "pending");
        let request: receive_only::Request =
            serde_json::from_slice(&fs::read(dir.join("request.json")).unwrap()).unwrap();
        assert_eq!(
            request.files.iter().map(|f| f.index).collect::<Vec<_>>(),
            vec![1, 2]
        );
        let season = media.join(TITLE).join("Season 01");
        fs::create_dir_all(&season).unwrap();
        let incumbent = season.join(format!("{TITLE} - S01E01.mkv"));
        fs::write(&incumbent, b"incumbent").unwrap();
        let mut checks = vec![];
        for f in request.files {
            let ep = f.index + 1;
            let payload = [ep as u8; 4];
            let path = output.join(&f.name);
            fs::write(&path, payload).unwrap();
            let lang = if ep == 3 { "fra" } else { "eng" };
            let probe=json!({"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":1920,"height":1080},{"index":1,"codec_type":"audio","codec_name":"aac","tags":{"language":"jpn"}},{"index":2,"codec_type":"subtitle","codec_name":"ass","tags":{"language":lang}}],"format":{"duration":"1440"}}).to_string();
            let identity = FileIdentity::from_metadata(&path.metadata().unwrap()).unwrap();
            for cached in [&path, &season.join(format!("{TITLE} - S01E{ep:02}.mkv"))] {
                media_probe_cache::upsert_identified(
                    &db,
                    cached.to_str().unwrap(),
                    &identity.cache_key(),
                    identity.size as i64,
                    &probe,
                )
                .await;
            }
            checks.push(json!({"index":f.index,"name":f.name,"size":f.size,"sha256":hex::encode(Sha256::digest(payload))}));
        }
        if failure == "worker" {
            fs::write(dir.join("error.json"),json!({"info_hash":"different","reason":"Source layout unsupported","retryable":false}).to_string()).unwrap();
            post_processing::run_once(&state).await;
            assert_eq!(grab_state(&db, grab.id).await, "pending");
            fs::write(dir.join("error.json"),json!({"info_hash":full.info_hash,"reason":"Source layout unsupported","retryable":false}).to_string()).unwrap();
        } else {
            fs::write(
                dir.join("result.json"),
                json!({"info_hash":full.info_hash,"files":checks,"uploaded_bytes":0}).to_string(),
            )
            .unwrap();
        }
        if matches!(failure, "remove_series" | "remove_jobs") {
            if failure == "remove_series" {
                crate::models::series::remove(&db, sid).await.unwrap();
            } else {
                grabbed_torrents::delete_all_for_series(&db, sid)
                    .await
                    .unwrap();
            }
            assert!(dir.join("cancelled").is_file());
            assert!(dir.join("request.json").is_file());
            assert!(
                grabbed_torrents::get_all_pending(&db)
                    .await
                    .unwrap()
                    .is_empty()
            );
            continue;
        }
        if failure == "cancelled" {
            fs::write(dir.join("cancelled"), b"cancelled").unwrap();
            post_processing::run_once(&state).await;
            assert_eq!(grab_state(&db, grab.id).await, "removed");
            assert_eq!(collect_files(&media, "mkv").len(), 1);
            assert_eq!(grab_state(&db, original.id).await, "imported");
            assert_eq!(native.deleted.load(Ordering::SeqCst), 0);
            continue;
        }
        post_processing::run_once(&state).await;
        assert_eq!(fs::read(&incumbent).unwrap(), b"incumbent");
        let after: (String, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT state,failure_reason,import_wait FROM grabbed_torrents WHERE id=?",
        )
        .bind(grab.id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(after.0, "failed", "{after:?}");
        assert_eq!(after.1.as_deref(), Some("receive_only_rejected"));
        let mut cfg = crate::models::config::get_config(&db)
            .await
            .unwrap()
            .unwrap();
        assert!(
            crate::services::recent_episodes::retry_policy(&db, &cfg, sid, 2)
                .await
                .is_err()
        );
        cfg.auto_redownload_failed = true;
        assert!(
            crate::services::recent_episodes::retry_policy(&db, &cfg, sid, 2)
                .await
                .is_ok()
        );

        let tags = crate::models::episode_tags::get_for_series(&db, sid)
            .await
            .unwrap();
        for ep in [2, 3] {
            assert_eq!(tags[&ep].state, "failed");
        }
        let history: Vec<String> = sqlx::query_scalar(
            "SELECT state FROM episode_grab_history WHERE series_id=? ORDER BY episode_number",
        )
        .bind(sid)
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(history, vec!["failed", "failed"]);

        assert_eq!(collect_files(&media, "mkv").len(), 1);
        assert!(grabbed_torrents::is_blocklisted_release(&db, sid, &key, "Pack").await);
        assert!(!grabbed_torrents::is_blocklisted_release(&db, sid, &full.info_hash, "Pack").await);
        assert!(
            !grabbed_torrents::blocklist_snapshot(&db, full.target_anilist_id)
                .await
                .rejects(&full.info_hash, "Pack")
        );
        assert_eq!(grab_state(&db, original.id).await, "imported");
        assert_eq!(collect_files(&output, "mkv").len(), 2);
        assert!(state.resolve_grab_client(Some(1), &key).await.is_none());
        assert_eq!(native.deleted.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn retained_receive_only_source_needs_the_exact_successful_file_and_slot() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _restore = RestoreSpool(std::env::var_os("RYOKAN_RECEIVE_ONLY_DIR"));
    let temporary = tempfile::tempdir().unwrap();
    let spool = temporary.path().canonicalize().unwrap();
    unsafe { std::env::set_var("RYOKAN_RECEIVE_ONLY_DIR", &spool) };
    let (bytes, full) = source();
    let proof = full.narrow_to(&full.published_files[1..]).unwrap();
    let mapping = ReleaseMapping::from_bound_source(&proof)
        .unwrap()
        .into_missing_backfill()
        .unwrap();
    let key = receive_only::receipt_key(&proof).unwrap();
    let dir = receive_only::job_path(&key).unwrap();
    let output = dir.join("output");
    std::fs::create_dir_all(&output).unwrap();
    let request = receive_only::request_for(&proof, &bytes).unwrap();
    std::fs::write(dir.join("source.torrent"), bytes).unwrap();
    std::fs::write(
        dir.join("request.json"),
        serde_json::to_vec(&request).unwrap(),
    )
    .unwrap();
    let files: Vec<_> = request
        .files
        .iter()
        .map(|f| json!({"index":f.index,"name":f.name,"size":f.size,"sha256":"a".repeat(64)}))
        .collect();
    let write_receipt = |uploaded| {
        std::fs::write(
            dir.join("result.json"),
            serde_json::to_vec(
                &json!({"info_hash":proof.info_hash,"files":files,"uploaded_bytes":uploaded}),
            )
            .unwrap(),
        )
        .unwrap()
    };
    write_receipt(0);
    let path = output.join(&request.files[0].name);
    use crate::services::receive_only_client::cleanup_selection;
    cleanup_selection(&key, &mapping, &output, &path, &[2])
        .await
        .unwrap();
    assert!(
        cleanup_selection(&key, &mapping, &output, &path, &[3])
            .await
            .is_err()
    );
    assert!(
        cleanup_selection(&key, &mapping, &dir, &path, &[2])
            .await
            .is_err()
    );
    assert!(
        cleanup_selection(
            &key,
            &mapping,
            &output,
            &output.join(&full.published_files[0]),
            &[1]
        )
        .await
        .is_err()
    );
    write_receipt(1);
    assert!(
        cleanup_selection(&key, &mapping, &output, &path, &[2])
            .await
            .is_err()
    );
    write_receipt(0);
    std::fs::write(dir.join("cancelled"), "").unwrap();
    assert!(
        cleanup_selection(&key, &mapping, &output, &path, &[2])
            .await
            .is_err()
    );
}
