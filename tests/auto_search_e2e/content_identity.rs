//! Wrong video with an eligible advertised episode, soundtrack and subtitles.
use super::*;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

fn movie(path: &Path, seconds: i32, frequency: i32) {
    let captions = path.with_extension("cues");
    let mut cues = String::new();
    for n in 0..30 {
        let t = seconds * (n + 1) / 32;
        let (m, s) = (t / 60, t % 60);
        cues += &format!(
            "{}\n00:{m:02}:{s:02},000 --> 00:{m:02}:{:02},900\nDistinct dialogue line {n} of the sample\n\n",
            n + 1,
            s
        );
    }
    fs::write(&captions, cues).unwrap();
    let status = Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            &format!(
                "color=black:s=1920x1080:r=1:d={seconds},drawbox=w=960:h=1080:color=white:t=fill"
            ),
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency={frequency}:sample_rate=8000:duration={seconds}"),
            "-f",
            "srt",
            "-i",
        ])
        .arg(&captions)
        .args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-threads",
            "1",
            "-c:a",
            "aac",
            "-c:s",
            "ass",
            "-metadata:s:a:0",
            "language=jpn",
            "-metadata:s:s:0",
            "language=eng",
        ])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
}

async fn surroundings(state: &AppState, root: &Path, wrong: &Path) -> PathBuf {
    sqlx::query("UPDATE series SET format='TV'")
        .execute(&state.db)
        .await
        .unwrap();
    let peer = seed_series_with_cache(state, 99882, "Another Story").await;
    sqlx::query("UPDATE series SET allow_upgrades=0 WHERE id=?")
        .bind(peer)
        .execute(&state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE config SET recycle_bin_path=?,required_audio_languages='ja'")
        .bind(root.join("recovery").to_str().unwrap())
        .execute(&state.db)
        .await
        .unwrap();
    let other = root.join("Another Story/Season 01");
    fs::create_dir_all(&other).unwrap();
    let reference = other.join("Another Story - S01E02 [1080p WEB].mkv");
    movie(wrong, 180, 440);
    fs::copy(wrong, &reference).unwrap();
    ryokan::services::media_info::inspect(&state.db, &reference)
        .await
        .unwrap();
    for (folder, seconds) in [("Another Story", 180.128), ("Research Show", 600.128)] {
        for ep in [1, 4, 5, 6] {
            let path = root.join(format!(
                "{folder}/Season 01/{folder} - S01E{ep:02} [1080p WEB].mkv"
            ));
            fs::write(&path, b"neighbor").unwrap();
            let stamp = ryokan::services::media_info::FileIdentity::from_metadata(
                &path.metadata().unwrap(),
            )
            .unwrap();
            ryokan::models::media_probe_cache::upsert_identified(
                &state.db,
                path.canonicalize().unwrap().to_str().unwrap(),
                &stamp.cache_key(),
                stamp.size as i64,
                &serde_json::json!({"format":{"duration":seconds.to_string()},"streams":[
                {"index":0,"codec_type":"video","codec_name":"h264","width":1920,"height":1080},
                {"index":1,"codec_type":"audio","codec_name":"aac","tags":{"language":"jpn"}},
                {"index":2,"codec_type":"subtitle","codec_name":"ass","tags":{"language":"eng"}}]})
                .to_string(),
            )
            .await;
        }
    }
    reference
}

async fn server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_string(research_results_page()))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());
    server
}

#[tokio::test]
async fn cross_series_match_rejects_even_when_tracks_pass_and_retries_next_source() {
    if Command::new("ffmpeg").arg("-version").output().is_err() {
        return;
    }
    let _gate = ENV_LOCK.lock().await;
    let _server = server().await;
    let (temp, state, client, grab, source) = prepared_rejected_import().await;
    let reference = surroundings(&state, temp.path(), &source).await;
    let size = source.metadata().unwrap().len() as i64;
    {
        let mut jobs = client.completed_for_import.lock().unwrap();
        jobs[0].0.size = size;
        jobs[0].1[0].size = size;
    }
    ryokan::services::post_processing::run_once(&state).await;
    let calls = wait_for_add_calls(&client, 1).await;
    let logs = dump_logs(&state.db).await;
    assert!(logs.contains("video match Another Story E02"), "{logs}");
    assert_eq!(calls.len(), 1, "{logs}");
    assert_eq!(calls[0].1, RIGHT_HASH);
    let status = ryokan::models::grabbed_torrents::get_by_id(&state.db, grab.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.state, "failed");
    assert_eq!(fs::read(&source).unwrap(), fs::read(reference).unwrap());
    assert_eq!(
        fs::read(
            temp.path()
                .join("Research Show/Season 01/Research Show - S01E03 [720p WEB].mkv")
        )
        .unwrap(),
        b"original video"
    );
    unset_nyaa_base();
}

#[tokio::test]
async fn scheduled_scan_repairs_already_imported_duplicate_at_equal_quality() {
    scheduled_repair(Installed::Duplicate).await
}

#[tokio::test]
async fn scheduled_scan_recovers_a_numbered_special_at_equal_quality() {
    scheduled_repair(Installed::Special).await
}

#[tokio::test]
async fn scheduled_scan_recovers_a_numbered_special_after_a_discarded_upgrade() {
    scheduled_repair(Installed::DiscardedUpgrade).await
}

#[tokio::test]
async fn scheduled_scan_repairs_wrong_season_only_after_a_current_import_receipt() {
    scheduled_repair(Installed::Season).await;
}

#[tokio::test]
async fn scheduled_scan_repairs_wrong_season_after_verified_transcode() {
    scheduled_repair(Installed::Transcoded).await;
}

#[tokio::test]
async fn scheduled_repair_keeps_the_file_if_tdarr_evidence_expires_after_dispatch() {
    scheduled_repair(Installed::Expired).await;
}

// The surrounding test holds ENV_LOCK throughout.
struct TdarrDatabase(Option<std::ffi::OsString>);
impl Drop for TdarrDatabase {
    fn drop(&mut self) {
        unsafe {
            match &self.0 {
                Some(value) => std::env::set_var("RYOKAN_TDARR_DB", value),
                None => std::env::remove_var("RYOKAN_TDARR_DB"),
            }
        }
    }
}

#[tokio::test]
async fn scheduled_scan_rechecks_combined_edition_before_recycling_it() {
    scheduled_repair(Installed::Combined).await;
}

async fn broadcast_neighbors(db: &sqlx::SqlitePool, root: &Path, series: i64) {
    sqlx::query("UPDATE series SET episodes=6,tvdb_season=1 WHERE id=?")
        .bind(series)
        .execute(db)
        .await
        .unwrap();
    for (episode, title) in [
        (1, "The invitation"),
        (2, "The journey begins"),
        (3, "The crossing"),
        (4, "A visitor in the night"),
        (5, "Voices in the morning"),
        (6, "An unexpected arrival"),
    ] {
        sqlx::query("INSERT INTO series_episode_metadata(series_id,episode_number,title,title_english) VALUES(?,?,?,?)")
            .bind(series).bind(episode).bind(title).bind(title).execute(db).await.unwrap();
        if episode == 2 || episode == 3 {
            continue;
        }
        let listing = format!("Research Show S01E{episode:02} [1080p WEB]");
        let path = root.join(format!("Research Show - S01E{episode:02} [1080p WEB].mkv"));
        let name = path.file_name().unwrap().to_str().unwrap();
        let mapping = serde_json::json!({"version":1,"anilist_id":99881,"tv_series":true,"source_first":episode,
            "source_last":episode,"target_first":episode,"source_season":1,"basis":"season_relative"});
        let id=sqlx::query("INSERT INTO grabbed_torrents(series_id,state,hash,torrent_name,episode_numbers,imported_source_paths,imported_episode_coverage,release_mapping,imported_at)
        VALUES(?1,'imported',?2,?2,json_array(?3),json_array(?4),json_object(CAST(?1 AS TEXT),json_array(?3)),?5,CURRENT_TIMESTAMP)")
            .bind(series).bind(&listing).bind(episode).bind(format!("{listing}.mkv")).bind(mapping.to_string())
            .execute(db).await.unwrap().last_insert_rowid();
        sqlx::query("INSERT INTO episode_grab_history(series_id,episode_number,state,release_title,file_name)
            VALUES(?,?,'completed',?,?)").bind(series).bind(episode).bind(&listing).bind(name).execute(db).await.unwrap();
        let identity =
            ryokan::services::media_info::FileIdentity::from_metadata(&path.metadata().unwrap())
                .unwrap();
        let detail = serde_json::json!({"file":name,"release":listing,"episodes":[episode],"installed_path":path.canonicalize().unwrap(),"installed_identity":identity.cache_key()});
        sqlx::query("INSERT INTO library_activity(operation_key,action,provider_id,series_id,grab_id,title,reason,note,detail)
            SELECT 'import:'||id||':'||grabbed_at||':'||series_id||':'||?, 'Imported',99881,series_id,id,'Research Show','','',? FROM grabbed_torrents WHERE id=?")
            .bind(name).bind(detail.to_string()).bind(id).execute(db).await.unwrap();
    }
}

fn combined_movie(source: &Path) {
    let temp = source.with_extension("input.mkv");
    movie(&temp, 1200, 440);
    let cards = source.with_extension("ass");
    fs::write(
        &cards,
        r#"[Script Info]
ScriptType: v4.00+
[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:09:38.00,0:09:41.00,Default,,0,0,0,,A visitor in the night
Dialogue: 0,0:19:20.00,0:19:24.00,Episode Title,,0,0,0,,Voices in the morning
"#,
    )
    .unwrap();
    assert!(
        Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-y", "-i"])
            .arg(&temp)
            .arg("-i")
            .arg(&cards)
            .args([
                "-map",
                "0:v",
                "-map",
                "0:a",
                "-map",
                "1:s",
                "-c",
                "copy",
                "-metadata:s:s:0",
                "language=eng"
            ])
            .arg(source)
            .status()
            .unwrap()
            .success()
    );
    fs::remove_file(temp).unwrap();
    fs::remove_file(cards).unwrap();
}

enum Installed {
    Combined,
    Season,
    Transcoded,
    Expired,
    Duplicate,
    Special,
    DiscardedUpgrade,
}

async fn scheduled_repair(installed: Installed) {
    let special = matches!(installed, Installed::Special | Installed::DiscardedUpgrade);
    let transcoded = matches!(installed, Installed::Transcoded | Installed::Expired);
    let combined = matches!(installed, Installed::Combined);
    let season = matches!(installed, Installed::Season) || transcoded || combined;
    let listing = if combined {
        "Research Show (Director's Cut) S01E03 [1080p WEB]"
    } else if season {
        "Research Show - Aftermath - 03 [1080p WEB]"
    } else {
        "Research Show S01E03 Special 3 [1080p WEB]"
    };
    if Command::new("ffmpeg").arg("-version").output().is_err() {
        return;
    }
    let _gate = ENV_LOCK.lock().await;
    let _env = TdarrDatabase(std::env::var_os("RYOKAN_TDARR_DB"));
    unsafe { std::env::remove_var("RYOKAN_TDARR_DB") };
    let _server = server().await;
    let (temp, state, client, grab, source) = prepared_rejected_import().await;
    let reference = surroundings(&state, temp.path(), &source).await;
    let root = temp.path().join("Research Show/Season 01");
    let old = root.join("Research Show - S01E03 [1080p WEB].mkv");
    fs::rename(root.join("Research Show - S01E03 [720p WEB].mkv"), &old).unwrap();
    if special || season {
        if combined {
            combined_movie(&source);
        } else {
            movie(&source, if season { 600 } else { 1800 }, 440);
        }
        fs::copy(&source, &reference).unwrap();
    }
    fs::copy(&source, &old).unwrap();
    if special || season {
        let downloaded = source.with_file_name(format!("{listing}.mkv"));
        let identity = |p: &Path| {
            ryokan::services::media_info::FileIdentity::from_metadata(&p.metadata().unwrap())
                .unwrap()
                .cache_key()
        };
        let receipt = serde_json::json!({"grabbed_at":grab.grabbed_at,"source_root":source.parent().unwrap(),
            "files":[{"paths":{"source":downloaded,"library":old.canonicalize().unwrap()},
                "source_identity":identity(&source),"library_identity":identity(&old)}]});
        sqlx::query("UPDATE grabbed_torrents SET torrent_name=?,imported_source_paths=?,nzbget_cleanup_receipt=?,imported_episode_coverage=json_object(CAST(series_id AS TEXT),json_array(3)) WHERE id=?")
            .bind(listing).bind(serde_json::json!([downloaded]).to_string()).bind(receipt.to_string()).bind(grab.id)
            .execute(&state.db).await.unwrap();
        sqlx::query("UPDATE episode_grab_history SET file_name=?,state='completed',release_title=? WHERE series_id=? AND episode_number=3")
            .bind(old.file_name().unwrap().to_str().unwrap()).bind(listing).bind(grab.series_id)
            .execute(&state.db).await.unwrap();
    }
    sqlx::query("UPDATE grabbed_torrents SET state='imported', imported_at=CURRENT_TIMESTAMP, verification='unverifiable' WHERE id=?").bind(grab.id).execute(&state.db).await.unwrap();
    sqlx::query(
        "UPDATE episode_quality_tags SET state='completed' WHERE series_id=? AND episode_number=3",
    )
    .bind(grab.series_id)
    .execute(&state.db)
    .await
    .unwrap();
    if season {
        let peer = seed_series_with_cache(&state, 99883, "Research Show: Aftermath").await;
        sqlx::query("UPDATE series SET allow_upgrades=0 WHERE id=?")
            .bind(peer)
            .execute(&state.db)
            .await
            .unwrap();
        sqlx::raw_sql("INSERT INTO library_franchises(folder,owner_provider_id) VALUES('Research Show',99881);
            INSERT INTO library_franchise_members(provider_id,folder) VALUES(99881,'Research Show'),(99883,'Research Show');")
            .execute(&state.db).await.unwrap();
        if combined {
            broadcast_neighbors(&state.db, &root, grab.series_id).await;
        } else {
            sqlx::query("INSERT INTO series_episode_metadata(series_id,episode_number,title) VALUES(?,3,'The crossing')")
            .bind(grab.series_id).execute(&state.db).await.unwrap();
        }
        let mapping = serde_json::json!({"version":1,"anilist_id":99881,"tv_series":true,"source_first":3,"source_last":3,"target_first":3,"source_season":1,"basis":if combined {"season_relative"} else {"entry_relative"}});
        sqlx::query(
            "UPDATE grabbed_torrents SET release_mapping=?,nzbget_cleanup_receipt=NULL WHERE id=?",
        )
        .bind(mapping.to_string())
        .bind(grab.id)
        .execute(&state.db)
        .await
        .unwrap();
        // A release title alone cannot reopen a slot or move the file.
        ryokan::services::upgrade::run_scheduled_once(&state)
            .await
            .unwrap();
        assert!(client.add_calls().is_empty());
        assert_eq!(fs::read(&old).unwrap(), fs::read(&source).unwrap());
        let held = || {
            sqlx::query_scalar::<_,i64>("SELECT count(*) FROM library_activity WHERE action='Held' AND operation_key LIKE 'season-review:%'").fetch_one(&state.db)
        };
        assert_eq!(held().await.unwrap(), 1);
        let name = old.file_name().unwrap().to_str().unwrap();
        let identity =
            ryokan::services::media_info::FileIdentity::from_metadata(&old.metadata().unwrap())
                .unwrap()
                .cache_key();
        let detail = serde_json::json!({"file":name,"release":listing,"episodes":[3],"installed_path":old.canonicalize().unwrap(),"installed_identity":identity});
        sqlx::query("INSERT INTO library_activity(operation_key,action,provider_id,series_id,grab_id,title,reason,note,detail)
            VALUES(?, 'Imported',99881,?,?,'Research Show','','',?)")
            .bind(format!("import:{}:{}:{}:{}",grab.id,grab.grabbed_at,grab.series_id,name))
            .bind(grab.series_id).bind(grab.id).bind(detail.to_string()).execute(&state.db).await.unwrap();
        // Ambiguous episode titles and stale install receipts stay on hold.
        for change in [
            if combined {
                "UPDATE series_episode_metadata SET title_english='A visitor in the night' WHERE episode_number=3"
            } else {
                "UPDATE series_episode_metadata SET title='Aftermath' WHERE episode_number=3"
            },
            "UPDATE library_activity SET detail=json_set(detail,'$.installed_identity','stale') WHERE action='Imported' AND json_extract(detail,'$.episodes[0]')=3",
            "UPDATE series_episode_metadata SET title='The crossing',title_english='The crossing' WHERE episode_number=3",
        ] {
            sqlx::query(change).execute(&state.db).await.unwrap();
            ryokan::services::upgrade::run_scheduled_once(&state)
                .await
                .unwrap();
            assert!(client.add_calls().is_empty(), "{change}");
            assert_eq!(held().await.unwrap(), 1);
        }
        sqlx::query("UPDATE library_activity SET detail=? WHERE grab_id=? AND action='Imported'")
            .bind(detail.to_string())
            .bind(grab.id)
            .execute(&state.db)
            .await
            .unwrap();
        if combined {
            // The current files still probe correctly but their receipts
            // belong to different installations. Only two voters remain.
            sqlx::query("UPDATE library_activity SET detail=json_set(detail,'$.installed_path','/stale'||json_extract(detail,'$.installed_path'))
                WHERE action='Imported' AND json_extract(detail,'$.episodes[0]') IN (4,5)").execute(&state.db).await.unwrap();
            ryokan::services::upgrade::run_scheduled_once(&state)
                .await
                .unwrap();
            assert!(client.add_calls().is_empty());
            sqlx::query("UPDATE library_activity SET detail=json_set(detail,'$.installed_path',substr(json_extract(detail,'$.installed_path'),7))
                WHERE action='Imported' AND json_extract(detail,'$.episodes[0]') IN (4,5)").execute(&state.db).await.unwrap();
        }
        if transcoded {
            use ryokan::services::media_info::FileIdentity;
            let imported = FileIdentity::from_metadata(&old.metadata().unwrap()).unwrap();
            let output = old.with_extension("tmp");
            fs::copy(&old, &output).unwrap();
            fs::rename(output, &old).unwrap();
            let current = FileIdentity::from_metadata(&old.metadata().unwrap()).unwrap();
            assert_ne!(current, imported);
            // Same path and content, different inode. The receipt alone is stale.
            ryokan::services::upgrade::run_scheduled_once(&state)
                .await
                .unwrap();
            assert!(client.add_calls().is_empty());
            assert_eq!(held().await.unwrap(), 1);
            let start = sqlx::query_scalar(
                "SELECT unixepoch(imported_at)*1000+1 FROM grabbed_torrents WHERE id=?",
            )
            .bind(grab.id)
            .fetch_one(&state.db)
            .await
            .unwrap();
            let path = ryokan::services::post_processing::write_mapped_test_job_at(
                &temp.path().canonicalize().unwrap(),
                &old.canonicalize().unwrap(),
                &imported,
                &current,
                &[0, 1, 2],
                start,
            )
            .await;
            unsafe { std::env::set_var("RYOKAN_TDARR_DB", path) };
        }
    }
    if matches!(installed, Installed::DiscardedUpgrade) {
        // A pinned incumbent is never a repair target, even with exact
        // import evidence. A discarded upgrade, on the other hand, can
        // leave no current tag at all while the installed file is intact.
        sqlx::query("UPDATE episode_quality_tags SET manual_override=1 WHERE series_id=? AND episode_number=3")
            .bind(grab.series_id).execute(&state.db).await.unwrap();
        ryokan::services::upgrade::run_scheduled_once(&state)
            .await
            .unwrap();
        assert!(client.add_calls().is_empty());
        assert_eq!(fs::read(&old).unwrap(), fs::read(&source).unwrap());
        sqlx::query("UPDATE episode_quality_tags SET manual_override=0 WHERE series_id=? AND episode_number=3")
            .bind(grab.series_id).execute(&state.db).await.unwrap();
        use ryokan::models::{episode_tags, grabbed_torrents};
        let candidate = "[Other] Research Show - 03 (1080p) [WEB].mkv";
        let id = grabbed_torrents::record_grab(
            &state.db,
            "discarded",
            candidate,
            grab.series_id,
            &[3],
            false,
        )
        .await
        .unwrap()
        .unwrap();
        let attempt = grabbed_torrents::get_by_id(&state.db, id)
            .await
            .unwrap()
            .unwrap();
        let quality = ryokan::services::source::classify_release_sync(candidate, None);
        episode_tags::record_grab(
            &state.db,
            grab.series_id,
            3,
            &quality,
            candidate,
            "Other",
            100,
            false,
        )
        .await
        .unwrap();
        grabbed_torrents::cancel_pending_grab(&state.db, &attempt)
            .await
            .unwrap();
        assert!(
            !episode_tags::get_for_series(&state.db, grab.series_id)
                .await
                .unwrap()
                .contains_key(&3)
        );

        // A separate pending owner still blocks another dispatch even
        // without a tag. Once it is gone, the relisted special must lose
        // by identity, not title, to the next eligible source.
        let other_id = grabbed_torrents::record_grab(
            &state.db,
            "pending-owner",
            candidate,
            grab.series_id,
            &[3],
            false,
        )
        .await
        .unwrap()
        .unwrap();
        let other = grabbed_torrents::get_by_id(&state.db, other_id)
            .await
            .unwrap()
            .unwrap();
        ryokan::services::upgrade::run_scheduled_once(&state)
            .await
            .unwrap();
        assert!(client.add_calls().is_empty());
        grabbed_torrents::cancel_pending_grab(&state.db, &other)
            .await
            .unwrap();
    }
    let (mut job, mut list) = client.completed_for_import.lock().unwrap().pop().unwrap();
    let summary = ryokan::services::upgrade::run_scheduled_once(&state)
        .await
        .unwrap();
    let calls = client.add_calls();
    assert_eq!(
        calls.len(),
        1,
        "{} {}",
        summary.detail,
        dump_logs(&state.db).await
    );
    assert_eq!(calls[0].1, RIGHT_HASH);
    let pending = ryokan::models::grabbed_torrents::get_all_pending(&state.db)
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].episode_numbers, vec![3]);
    let replacement = source.with_file_name(&pending[0].torrent_name);
    movie(&replacement, 600, 880);
    job.hash = RIGHT_HASH.into();
    job.name = pending[0].torrent_name.clone();
    job.size = replacement.metadata().unwrap().len() as i64;
    list[0].name = job.name.clone();
    list[0].size = job.size;
    *client.completed_for_import.lock().unwrap() = vec![(job, list)];
    if matches!(installed, Installed::Expired) {
        let db = sqlx::SqlitePool::connect(&format!(
            "sqlite://{}",
            temp.path().join("SQL/database.db").display()
        ))
        .await
        .unwrap();
        sqlx::query("INSERT INTO stagedjsondb VALUES ('active', json_object('file', ?))")
            .bind(old.canonicalize().unwrap().to_str().unwrap())
            .execute(&db)
            .await
            .unwrap();
        db.close().await;
    }
    ryokan::services::post_processing::run_once(&state).await;
    let imported = ryokan::models::grabbed_torrents::get_by_id(&state.db, pending[0].id)
        .await
        .unwrap()
        .unwrap();
    if matches!(installed, Installed::Expired) {
        assert_ne!(imported.state, "imported");
        assert!(
            dump_logs(&state.db)
                .await
                .contains("Cannot prove the current season")
        );
        assert_eq!(fs::read(old).unwrap(), fs::read(&source).unwrap());
        assert!(
            temp.path()
                .join("recovery")
                .read_dir()
                .map_or(true, |mut d| d.next().is_none())
        );
        unset_nyaa_base();
        return;
    }
    assert_eq!(imported.state, "imported", "{}", dump_logs(&state.db).await);
    let found: Vec<_> = fs::read_dir(root)
        .unwrap()
        .flatten()
        .filter(|e| {
            e.path().extension().is_some_and(|ext| ext == "mkv")
                && e.file_name().to_string_lossy().contains("E03")
        })
        .collect();
    assert_eq!(found.len(), 1);
    assert_eq!(
        fs::read(found[0].path()).unwrap(),
        fs::read(replacement).unwrap()
    );
    assert_eq!(fs::read(&source).unwrap(), fs::read(reference).unwrap());
    let mut retired = Vec::new();
    for day in temp.path().join("recovery").read_dir().unwrap().flatten() {
        for entry in day.path().read_dir().unwrap().flatten() {
            for file in entry.path().read_dir().unwrap().flatten() {
                if file.path().extension().is_some_and(|ext| ext == "mkv") {
                    retired.push(fs::read(file.path()).unwrap());
                }
            }
        }
    }
    assert_eq!(retired.len(), 1);
    assert_eq!(retired[0], fs::read(&source).unwrap());
    ryokan::services::upgrade::run_scheduled_once(&state)
        .await
        .unwrap();
    assert_eq!(
        client.add_calls().len(),
        1,
        "a repaired slot must stop searching"
    );
    unset_nyaa_base();
}

#[tokio::test]
async fn conflicting_numbered_special_in_download_filename_keeps_installed_file() {
    conflicting_filename(
        "Research Show S01E03 Special 3 [1080p WEB].mkv",
        "conflicts with a numbered special",
    )
    .await;
}

#[tokio::test]
async fn correct_listing_with_a_combined_edition_filename_is_held() {
    conflicting_filename(
        "Research Show S01E03 Director's Cut [1080p WEB].mkv",
        "Director’s Cut",
    )
    .await;
}

#[tokio::test]
async fn correct_listing_with_a_different_season_in_the_video_name_is_held() {
    conflicting_filename(
        "[Group] Research Show - Aftermath - 03 [1080p WEB].mkv",
        "names another release",
    )
    .await;
}

async fn conflicting_filename(filename: &str, reason: &str) {
    let _gate = ENV_LOCK.lock().await;
    let (temp, state, client, grab, source) = prepared_rejected_import().await;
    sqlx::query("UPDATE series SET format='TV'")
        .execute(&state.db)
        .await
        .unwrap();
    seed_series_with_cache(&state, 99883, "Research Show: Aftermath").await;
    let conflicting = source.with_file_name(filename);
    fs::rename(&source, &conflicting).unwrap();
    client.completed_for_import.lock().unwrap()[0].1[0].name = filename.into();
    ryokan::services::post_processing::run_once(&state).await;
    let logs = dump_logs(&state.db).await;
    assert!(logs.contains(reason), "{logs}");
    assert!(conflicting.exists());
    assert_eq!(
        fs::read(
            temp.path()
                .join("Research Show/Season 01/Research Show - S01E03 [720p WEB].mkv")
        )
        .unwrap(),
        b"original video"
    );
    let status = ryokan::models::grabbed_torrents::get_by_id(&state.db, grab.id)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(status.state, "imported");
}
