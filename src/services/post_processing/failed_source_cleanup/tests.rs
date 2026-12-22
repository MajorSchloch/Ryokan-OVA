use std::{fs, path::PathBuf, process::Command};

use serde_json::json;

mod protected_torrent;

use super::*;
use crate::{
    models::grabbed_torrents,
    services::post_processing::{
        failed_source_review,
        preservation::fixture,
        rejected_source,
        retained_cleanup::identity,
        tests::client_cleanup::{NzbgetCleanupFixture, nzbget_cleanup_fixture},
    },
};

const FAILED_AT: &str = "2026-03-10 10:00:00";
const SEEN_AT: &str = "2026-03-10 10:30:00";
const PLACED_AT: &str = "2026-03-11 12:00:00";

pub(super) async fn setup(real_media: bool) -> (NzbgetCleanupFixture, i64, Rejection) {
    setup_with_path(real_media, true).await
}

async fn setup_with_path(real_media: bool, mapped: bool) -> (NzbgetCleanupFixture, i64, Rejection) {
    setup_files(mapped, |f| {
        if real_media {
            let inputs = tempfile::tempdir().unwrap();
            fixture::original(inputs.path(), &f.library_file);
            assert!(
                Command::new("ffmpeg")
                    .args(["-nostdin", "-v", "error", "-y", "-i"])
                    .arg(&f.library_file)
                    .args(["-map", "0:v:0", "-map", "0:a:0", "-c", "copy"])
                    .arg(&f.source)
                    .status()
                    .unwrap()
                    .success()
            );
        } else {
            fs::write(&f.library_file, "replacement").unwrap();
        }
    })
    .await
}

pub(super) async fn setup_files(
    mapped: bool,
    write: impl FnOnce(&NzbgetCleanupFixture),
) -> (NzbgetCleanupFixture, i64, Rejection) {
    let f = nzbget_cleanup_fixture().await;
    let db = &f.state.db;
    let root = f.source.parent().unwrap();
    let downloads = root.parent().unwrap();
    fs::create_dir_all(f.library_file.parent().unwrap()).unwrap();
    write(&f);
    sqlx::query("UPDATE download_clients SET download_path=?,remove_failed=0 WHERE id=1")
        .bind(if mapped {
            downloads.to_str().unwrap()
        } else {
            ""
        })
        .execute(db)
        .await
        .unwrap();
    // Backdate the fixture's initial route along with the historical attempt.
    sqlx::query("UPDATE download_clients SET updated_at=1,cleanup_saved_at=NULL,cleanup_route_since=NULL WHERE id=1")
        .execute(db).await.unwrap();
    sqlx::query("UPDATE grabbed_torrents SET grabbed_at=?,completed_seen_at=?,client_content_path=? WHERE id=?")
        .bind(FAILED_AT).bind(SEEN_AT).bind(root.to_str().unwrap()).bind(f.grab_id).execute(db).await.unwrap();
    let grab = grabbed_torrents::get_by_id(db, f.grab_id)
        .await
        .unwrap()
        .unwrap();
    let target = series::get_by_id(db, grab.series_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        rejected_source::record(
            db,
            &grab,
            SEEN_AT,
            root.to_str().unwrap(),
            f.source.file_name().unwrap().to_str().unwrap(),
            &identity(&f.source).await.unwrap(),
            &target,
            &[1],
            "Confirmed missing English subtitles"
        )
        .await
        .unwrap()
    );
    sqlx::query("UPDATE grabbed_torrents SET state='failed', failure_reason='requirements_rejected' WHERE id=?")
        .bind(f.grab_id).execute(db).await.unwrap();
    let (id,key,detail):(i64,String,String)=sqlx::query_as("SELECT id,operation_key,detail FROM library_activity WHERE action='Download file rejected'")
        .fetch_one(db).await.unwrap();
    let r = Rejection::parse(&key, &detail).unwrap();
    let filename = f.library_file.file_name().unwrap().to_str().unwrap();
    let new_root = downloads.join("different source");
    let new_grab=sqlx::query("INSERT INTO grabbed_torrents(series_id,state,hash,torrent_name,
        client_content_path,grabbed_at,imported_at,download_client_id) VALUES(?,'imported','other-key','New release',?,?,?,1)")
        .bind(grab.series_id).bind(new_root.to_str().unwrap()).bind(PLACED_AT).bind(PLACED_AT)
        .execute(db).await.unwrap().last_insert_rowid();
    sqlx::query("INSERT INTO episode_quality_tags(series_id,episode_number,release_title,state) VALUES(?,1,'New release','completed')")
        .bind(grab.series_id).execute(db).await.unwrap();
    sqlx::query("INSERT INTO library_activity(operation_key,occurred_at,action,series_id,provider_id,grab_id,title,reason,detail,note)
        VALUES(?,?,'Imported',?,?,?,'Example','Imported',?,'')")
        .bind(format!("import:{new_grab}:{PLACED_AT}:{}:{filename}",grab.series_id)).bind(PLACED_AT).bind(grab.series_id)
        .bind(target.anilist_id).bind(new_grab)
        .bind(json!({"file":filename,"episodes":[1],"rules_at_import":{"quality_gates_enabled":true}}).to_string())
        .execute(db).await.unwrap();
    sqlx::query("INSERT INTO retained_download_files(grab_id,hash,grabbed_at,client_id,series_id,episodes_json,source_root,source,library,source_identity,library_identity)
        VALUES(?,'other-key',?,1,?,'[1]',?,?,?,'other original',?)")
        .bind(new_grab).bind(PLACED_AT).bind(grab.series_id).bind(new_root.to_str().unwrap())
        .bind(new_root.join(filename).to_str().unwrap()).bind(f.library_file.to_str().unwrap())
        .bind(identity(&f.library_file).await.unwrap().cache_key()).execute(db).await.unwrap();
    (f, id, r)
}

#[tokio::test]
async fn cleanup_route_keeps_replacement_evidence_but_respects_opt_out_and_route_edits() {
    let (f, id, r) = setup(false).await;
    let db = &f.state.db;
    let client = r.download_client_id;
    let eligible = || async {
        let mut conn = db.acquire().await.unwrap();
        replacement(&mut conn, id, &r).await.is_ok()
    };
    download_clients::set_default(db, client).await.unwrap();
    assert!(eligible().await);
    download_clients::set_remove_completed(db, client, false)
        .await
        .unwrap();
    assert!(!eligible().await);
    download_clients::set_remove_completed(db, client, true)
        .await
        .unwrap();
    assert!(eligible().await);
    let row = download_clients::get_by_id(db, client)
        .await
        .unwrap()
        .unwrap();
    for label in ["other", row.label.as_str()] {
        download_clients::update(
            db,
            client,
            download_clients::DownloadClientForm {
                name: &row.name,
                kind: &row.kind,
                url: &row.url,
                username: &row.username,
                password: &row.password,
                label,
                download_path: &row.download_path,
                enabled: true,
                is_default: true,
            },
        )
        .await
        .unwrap();
        assert!(!eligible().await);
    }
    assert!(f.source.is_file() && f.library_file.is_file());
}

#[tokio::test]
async fn partial_import_evidence_protects_a_failed_job_with_a_qualifying_replacement() {
    let (f, id, rejection) = setup(false).await;
    let db = &f.state.db;
    let mut conn = db.acquire().await.unwrap();
    assert!(replacement(&mut conn, id, &rejection).await.is_ok());
    sqlx::query("UPDATE grabbed_torrents SET imported_episode_coverage=json_object('1',json_array(1)) WHERE id=?")
        .bind(rejection.grab_id).execute(&mut *conn).await.unwrap();
    assert!(replacement(&mut conn, id, &rejection).await.is_err());
    assert!(duplicates::owner(&mut conn, id, &rejection).await.is_err());
    assert!(f.source.is_file() && f.library_file.is_file());
}

#[tokio::test]
async fn requires_exact_identity_no_competing_owner_and_no_extra_files() {
    let (f, id, r) = setup(false).await;
    let db = &f.state.db;
    let mut conn = db.acquire().await.unwrap();
    let candidate = replacement(&mut conn, id, &r).await.unwrap();
    assert_eq!(PathBuf::from(&candidate.library), f.library_file);
    sqlx::query(
        "INSERT INTO grabbed_torrents(hash,torrent_name,series_id,client_content_path)
        VALUES('another','Active job',?,?)",
    )
    .bind(r.series_id)
    .bind(&r.source_root)
    .execute(&mut *conn)
    .await
    .unwrap();
    assert!(replacement(&mut conn, id, &r).await.is_err());
    sqlx::query("DELETE FROM grabbed_torrents WHERE hash='another'")
        .execute(&mut *conn)
        .await
        .unwrap();
    let cfg = config::get_config(db).await.unwrap().unwrap();
    let folder = f.source.parent().unwrap();
    let base = folder.parent().unwrap();
    exact_folder(&r, &cfg, base).await.unwrap();
    fs::write(folder.join("unverified.mkv"), "Other episode").unwrap();
    assert!(exact_folder(&r, &cfg, base).await.is_err());
    sqlx::query("UPDATE retained_download_files SET library_identity=''")
        .execute(&mut *conn)
        .await
        .unwrap();
    assert!(replacement(&mut conn, id, &r).await.is_err());
    assert!(f.source.is_file());
    assert!(f.library_file.is_file());
}

#[tokio::test]
async fn holds_unavailable_native_owner_then_deletes_only_verified_source_once() {
    if !fixture::tools_available() {
        return;
    }
    // NZBGet can own its category's folder and keep failed history.
    let (f, _, r) = setup_with_path(true, false).await;
    let db = &f.state.db;
    let allowed_root = f.source.parent().unwrap().parent().unwrap();
    download_clients::set_remove_failed(db, 1, false)
        .await
        .unwrap();
    let placement = json!({"installed_path":f.library_file,"installed_identity":identity(&f.library_file).await.unwrap().cache_key()});
    sqlx::query("UPDATE library_activity SET detail=json_patch(detail,?) WHERE action='Imported'")
        .bind(placement.to_string())
        .execute(db)
        .await
        .unwrap();
    sqlx::query("DELETE FROM retained_download_files")
        .execute(db)
        .await
        .unwrap();
    let status = || async {
        sqlx::query_as::<_, (String, String)>("SELECT status,reason FROM failed_source_checks")
            .fetch_one(db)
            .await
            .unwrap()
    };
    check_next(&f.state, Mode::Apply, Mode::Off, None)
        .await
        .unwrap();
    let (held, reason) = status().await;
    assert_eq!(held, "held", "{reason}");
    assert!(f.source.is_file());
    f.verify_native_cleanup();
    sqlx::query("UPDATE failed_source_checks SET next_check=0")
        .execute(db)
        .await
        .unwrap();
    check_next(&f.state, Mode::Preview, Mode::Off, Some(allowed_root))
        .await
        .unwrap();
    let (preview, reason) = status().await;
    assert_eq!(preview, "eligible", "{reason}");
    assert!(f.source.is_file());
    assert_eq!(failed_source_review::overview(db).await.unwrap().total, 1);
    let lib = identity(&f.library_file).await.unwrap();
    sqlx::query("UPDATE failed_source_checks SET next_check=0")
        .execute(db)
        .await
        .unwrap();
    check_next(&f.state, Mode::Apply, Mode::Off, Some(allowed_root))
        .await
        .unwrap();
    let (applied, reason) = status().await;
    assert_eq!(applied, "removed", "{reason}");
    assert!(!f.source.exists());
    assert_eq!(identity(&f.library_file).await.unwrap(), lib);
    let grab = grabbed_torrents::get_by_id(db, f.grab_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(grab.state, "failed");
    assert!(
        grabbed_torrents::client_removed_at(db, grab.id)
            .await
            .is_none()
    );
    let event:String=sqlx::query_scalar("SELECT detail FROM library_activity WHERE operation_key=? AND action='Failed download source cleaned'")
        .bind(r.key()).fetch_one(db).await.unwrap();
    let event: serde_json::Value = serde_json::from_str(&event).unwrap();
    assert_eq!(event["source_identity"], r.source_identity);
    assert_eq!(failed_source_review::overview(db).await.unwrap().total, 0);
    fs::write(&f.source, "another job reused this name").unwrap();
    check_next(&f.state, Mode::Apply, Mode::Off, Some(allowed_root))
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(&f.source).unwrap(),
        "another job reused this name"
    );
}

#[tokio::test]
async fn a_manual_receipt_hides_only_its_exact_completed_attempt() {
    let (f, id, r) = setup(false).await;
    let db = &f.state.db;
    let event = json!({"version":1,"source_root":r.source_root,"source":f.source,"source_identity":r.source_identity,"replacement":f.library_file});
    sqlx::query("INSERT INTO library_activity(operation_key,action,series_id,grab_id,title,reason,detail,note)
        VALUES(?,'Failed download source cleaned',?,?,'Example','Manual verification',?,'')")
        .bind(r.key()).bind(r.series_id).bind(r.grab_id).bind(event.to_string()).execute(db).await.unwrap();
    assert_eq!(failed_source_review::overview(db).await.unwrap().total, 0);
    let mut conn = db.acquire().await.unwrap();
    assert!(replacement(&mut conn, id, &r).await.is_err());
    sqlx::query("UPDATE grabbed_torrents SET grabbed_at='2026-03-10 10:05:00' WHERE id=?")
        .bind(r.grab_id)
        .execute(&mut *conn)
        .await
        .unwrap();
    assert_eq!(failed_source_review::overview(db).await.unwrap().total, 1);
    check_next(&f.state, Mode::Apply, Mode::Off, None)
        .await
        .unwrap();
    assert!(f.source.is_file());
}

#[tokio::test]
async fn interrupted_checks_stay_visible_after_the_catalog_changes() {
    let (f, id, _) = setup(false).await;
    let db = &f.state.db;
    sqlx::query("UPDATE failed_source_checks SET status='interrupted',reason='Source changed during staging',stage='/completed/.private/original.mkv' WHERE rejection_id=?")
        .bind(id).execute(db).await.unwrap();
    sqlx::query("UPDATE episode_quality_tags SET needs_review=1")
        .execute(db)
        .await
        .unwrap();
    let report = failed_source_review::overview(db).await.unwrap();
    assert_eq!(report.total, 0);
    assert_eq!(report.interrupted.len(), 1);
    assert_eq!(
        report.interrupted[0].reason,
        "Source changed during staging"
    );
    assert_eq!(
        report.interrupted[0].stage,
        "/completed/.private/original.mkv"
    );
    assert!(f.source.is_file());
}

#[tokio::test]
async fn wakes_only_a_held_current_attempt_after_a_matching_placement() {
    let (f, _, r) = setup(false).await;
    let db = &f.state.db;
    let installed: i64 =
        sqlx::query_scalar("SELECT grab_id FROM library_activity WHERE action='Imported'")
            .fetch_one(db)
            .await
            .unwrap();
    let due = || async {
        sqlx::query_scalar::<_, bool>("SELECT next_check<=unixepoch() FROM failed_source_checks")
            .fetch_one(db)
            .await
            .unwrap()
    };
    for status in ["removed", "interrupted", "held"] {
        sqlx::query("UPDATE failed_source_checks SET status=?, next_check=unixepoch()+86400")
            .bind(status)
            .execute(db)
            .await
            .unwrap();
        wake_replacements(db, installed).await.unwrap();
        assert_eq!(due().await, status == "held");
    }
    sqlx::query("UPDATE failed_source_checks SET next_check=unixepoch()+86400")
        .execute(db)
        .await
        .unwrap();
    sqlx::query("UPDATE library_activity SET detail=json_set(detail,'$.episodes',json('[2]')) WHERE action='Imported'")
        .execute(db).await.unwrap();
    wake_replacements(db, installed).await.unwrap();
    assert!(!due().await);
    sqlx::query("UPDATE library_activity SET detail=json_set(detail,'$.episodes',json('[1]')) WHERE action='Imported'")
        .execute(db).await.unwrap();
    sqlx::query("UPDATE grabbed_torrents SET grabbed_at='another attempt' WHERE id=?")
        .bind(installed)
        .execute(db)
        .await
        .unwrap();
    wake_replacements(db, installed).await.unwrap();
    assert!(!due().await);
    sqlx::query("UPDATE grabbed_torrents SET grabbed_at=? WHERE id=?")
        .bind(PLACED_AT)
        .bind(installed)
        .execute(db)
        .await
        .unwrap();
    sqlx::query("UPDATE grabbed_torrents SET grabbed_at='new attempt' WHERE id=?")
        .bind(r.grab_id)
        .execute(db)
        .await
        .unwrap();
    wake_replacements(db, installed).await.unwrap();
    assert!(!due().await);
    assert!(f.source.is_file());
}

#[tokio::test]
async fn interrupted_retirement_blocks_even_a_direct_placement_receipt() {
    let (f, id, rejection) = setup(false).await;
    let db = &f.state.db;
    let mut conn = db.acquire().await.unwrap();
    let file = replacement(&mut conn, id, &rejection).await.unwrap();
    sqlx::query("UPDATE library_activity SET detail=json_set(detail,'$.installed_path',?,'$.installed_identity',?) WHERE action='Imported'")
        .bind(&file.library).bind(&file.library_identity).execute(&mut *conn).await.unwrap();
    assert_eq!(replacement(&mut conn, id, &rejection).await.unwrap(), file);
    sqlx::query("UPDATE retained_download_files SET status='interrupted'")
        .execute(&mut *conn)
        .await
        .unwrap();
    assert!(replacement(&mut conn, id, &rejection).await.is_err());
}

#[tokio::test]
async fn tdarr_handoff_requires_verified_input_committed_retirement_and_unchanged_output() {
    tdarr_pair(false).await;
}

#[tokio::test]
async fn tdarr_handoff_rejects_an_in_place_edit_even_with_restored_mtime() {
    tdarr_pair(true).await;
}

async fn tdarr_pair(edit: bool) {
    if !fixture::tools_available() {
        return;
    }
    let (f, id, r) = setup(true).await;
    f.verify_native_cleanup();
    let db = &f.state.db;
    let root = f.source.parent().unwrap().parent().unwrap();
    let cfg = config::get_config(db).await.unwrap().unwrap();
    let mut row: retained_cleanup::Candidate =
        sqlx::query_as("SELECT * FROM retained_download_files")
            .fetch_one(db)
            .await
            .unwrap();
    fs::create_dir_all(&row.source_root).unwrap();
    let source = Path::new(&row.source);
    fs::rename(&f.library_file, source).unwrap();
    row.source_identity = row.library_identity.clone();
    sqlx::query("UPDATE retained_download_files SET source_identity=library_identity")
        .execute(db)
        .await
        .unwrap();
    // The accepted file has an extra French track unrelated to the
    // rejection. Tdarr keeps the two selected subtitles.
    fixture::transcode(source, &f.library_file, &[2]);
    let encoded = identity(&f.library_file).await.unwrap().cache_key();
    let policy = Policy::from_config(
        &language_preferences::effective_config(db, &cfg, r.series_id)
            .await
            .unwrap(),
    );
    let selected = [0, 1, 2, 3, 5].into_iter().collect();
    let omissions = preservation::verify(source, &f.library_file, &policy, Some(&selected))
        .await
        .unwrap();
    assert_eq!(omissions.len(), 1);
    assert!(
        preservation::verify_independent(&f.source, &f.library_file, &policy)
            .await
            .is_err()
    );
    // The usual worker has already seen a transcode and is asleep.
    check_next(&f.state, Mode::Apply, Mode::Off, Some(root))
        .await
        .unwrap();
    assert!(f.source.is_file());
    let links = before_retirement(&f.state, &cfg, &row, &policy, Some(root))
        .await
        .unwrap();
    assert_eq!(links.len(), 1);
    let mut tx = db.begin().await.unwrap();
    sqlx::query("UPDATE retained_download_files SET status='interrupted'")
        .execute(&mut *tx)
        .await
        .unwrap();
    links
        .into_iter()
        .next()
        .unwrap()
        .record(&mut tx, &row, &encoded)
        .await
        .unwrap();
    assert!(replacement(&mut tx, id, &r).await.is_err());
    sqlx::query(
        "UPDATE retained_download_files SET status='removed',retired_library_identity='changed'",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    assert!(
        replacement(&mut tx, id, &r)
            .await
            .unwrap()
            .pair_stamp
            .is_none()
    );
    sqlx::query("UPDATE retained_download_files SET retired_library_identity=?")
        .bind(&encoded)
        .execute(&mut *tx)
        .await
        .unwrap();
    let verified = replacement(&mut tx, id, &r).await.unwrap();
    assert!(verified.pair_stamp.is_some());
    assert_eq!(verified.library_identity, encoded);
    fs::remove_file(source).unwrap();
    tx.commit().await.unwrap();
    if edit {
        use std::io::Write;
        let mut handle = fs::OpenOptions::new().write(true).open(&f.source).unwrap();
        let mtime = handle.metadata().unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        handle.write_all(b"changed").unwrap();
        handle.set_modified(mtime).unwrap();
        drop(handle);
        assert_eq!(
            identity(&f.source).await.unwrap().cache_key(),
            r.source_identity
        );
        check_next(&f.state, Mode::Apply, Mode::Off, Some(root))
            .await
            .unwrap();
        assert!(f.source.is_file());
        let reason: String = sqlx::query_scalar("SELECT reason FROM failed_source_checks")
            .fetch_one(db)
            .await
            .unwrap();
        assert!(reason.contains("changed after verification"), "{reason}");
        return;
    }
    check_next(&f.state, Mode::Preview, Mode::Off, Some(root))
        .await
        .unwrap();
    assert!(f.source.is_file());
    let (status, reason): (String, String) =
        sqlx::query_as("SELECT status,reason FROM failed_source_checks")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(status, "eligible", "{reason}");
    check_next(&f.state, Mode::Apply, Mode::Off, Some(root))
        .await
        .unwrap();
    assert!(!f.source.exists());
    assert_eq!(
        identity(&f.library_file).await.unwrap().cache_key(),
        encoded
    );
    let attested:bool=sqlx::query_scalar("SELECT detail->>'$.verified_through_tdarr' FROM library_activity WHERE action='Failed download source cleaned'").fetch_one(db).await.unwrap();
    assert!(attested);
}

// Re-create the older release format without a durable per-file rejection.
async fn legacy_failure(real_media: bool) -> (NzbgetCleanupFixture, PathBuf) {
    let (f, id, rejection) = setup(real_media).await;
    let db = &f.state.db;
    sqlx::query("DELETE FROM library_activity WHERE id=?")
        .bind(id)
        .execute(db)
        .await
        .unwrap();
    let reason = grabbed_torrents::REQUIREMENTS_FAILURE;
    sqlx::query("INSERT INTO library_activity(operation_key,occurred_at,action,series_id,provider_id,grab_id,title,reason,detail,note)
                 VALUES(?,?,'Failed',?,?,?,'Example',?,?,'')")
        .bind(format!("failed:{}:{FAILED_AT}:{reason}",f.grab_id)).bind(SEEN_AT)
        .bind(rejection.series_id).bind(rejection.provider_id).bind(f.grab_id)
        .bind(reason).bind(rejection.release).execute(db).await.unwrap();
    if real_media {
        media_info::inspect(db, &f.source).await.unwrap();
    }
    let stamp = identity(&f.source).await.unwrap();
    let n = sqlx::query("UPDATE media_probe_cache SET cached_at=?,identity=?,size=? WHERE path=?")
        .bind(SEEN_AT)
        .bind(stamp.cache_key())
        .bind(stamp.size as i64)
        .bind(f.source.to_str())
        .execute(db)
        .await
        .unwrap()
        .rows_affected();
    assert_eq!(n, 1);
    let root = f.source.parent().unwrap().parent().unwrap().to_owned();
    (f, root)
}

#[tokio::test]
async fn collector_restores_only_proven_claim_then_normal_checks_remove_download_once() {
    if !fixture::tools_available() {
        return;
    }
    let (f, root) = legacy_failure(true).await;
    let db = &f.state.db;
    let before = fs::read(&f.library_file).unwrap();
    let scan = |write| collection::scan(db, vec![root.clone()], write);
    let dry = scan(false).await.unwrap();
    assert_eq!(dry.scanned, 1);
    assert_eq!(dry.queued, 0);
    assert!(
        dry.held[0].reason.contains("live ownership"),
        "{}",
        dry.held[0].reason
    );
    let report = scan(true).await.unwrap();
    assert_eq!(report.queued, 1);
    assert_eq!(scan(true).await.unwrap().queued, 0);
    assert!(f.source.is_file());
    // A configured client path cannot replace a revoked explicit root.
    check_next(&f.state, Mode::Apply, Mode::Off, None)
        .await
        .unwrap();
    let why: String = sqlx::query_scalar("SELECT reason FROM failed_source_checks")
        .fetch_one(db)
        .await
        .unwrap();
    assert!(why.contains("explicitly configured"), "{why}");
    sqlx::query("UPDATE failed_source_checks SET next_check=0")
        .execute(db)
        .await
        .unwrap();
    // An unavailable client can never authorize a removal, even on a recovered job.
    check_next(&f.state, Mode::Apply, Mode::Off, Some(&root))
        .await
        .unwrap();
    assert!(f.source.is_file());
    f.verify_native_cleanup();
    sqlx::query("UPDATE failed_source_checks SET next_check=0")
        .execute(db)
        .await
        .unwrap();
    check_next(&f.state, Mode::Preview, Mode::Off, Some(&root))
        .await
        .unwrap();
    assert!(f.source.is_file());
    check_next(&f.state, Mode::Apply, Mode::Off, Some(&root))
        .await
        .unwrap();
    let status: String = sqlx::query_scalar("SELECT status FROM failed_source_checks")
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(status, "removed");
    assert!(!f.source.exists());
    assert_eq!(fs::read(&f.library_file).unwrap(), before);
    assert_eq!(scan(true).await.unwrap().queued, 0);
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM library_activity WHERE action='Failed download source cleaned'",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(n, 1);
}

#[tokio::test]
async fn collector_holds_stale_reprobed_or_ambiguous_evidence_without_creating_a_receipt() {
    let (f, root) = legacy_failure(false).await;
    let db = &f.state.db;
    let scan = || collection::scan(db, vec![root.clone()], true);
    let original = identity(&f.source).await.unwrap();
    // Same size and timestamp after migration, different filesystem identity.
    let mut stale = original.clone();
    stale.inode = Some(0);
    sqlx::query("UPDATE media_probe_cache SET identity=? WHERE path=?")
        .bind(stale.cache_key())
        .bind(f.source.to_str())
        .execute(db)
        .await
        .unwrap();
    let stale_scan = scan().await.unwrap();
    assert_eq!(stale_scan.queued, 0);
    assert!(stale_scan.held[0].reason.contains("identity changed"));
    sqlx::query("UPDATE media_probe_cache SET identity=?,cached_at=? WHERE path=?")
        .bind(original.cache_key())
        .bind(PLACED_AT)
        .bind(f.source.to_str())
        .execute(db)
        .await
        .unwrap();
    assert!(
        scan().await.unwrap().held[0]
            .reason
            .contains("No saved inspection")
    );
    sqlx::query("UPDATE media_probe_cache SET cached_at=? WHERE path=?")
        .bind(SEEN_AT)
        .bind(f.source.to_str())
        .execute(db)
        .await
        .unwrap();
    for (time, valid) in [
        ("2026-03-10 11:30:00+01:00", true),
        ("2026-03-10 10:30:00+04:00", false),
    ] {
        sqlx::query("UPDATE media_probe_cache SET cached_at=? WHERE path=?")
            .bind(time)
            .bind(f.source.to_str())
            .execute(db)
            .await
            .unwrap();
        let report = collection::scan(db, vec![root.clone()], false)
            .await
            .unwrap();
        assert_eq!(report.held[0].reason.contains("live ownership"), valid);
    }
    sqlx::query("UPDATE media_probe_cache SET cached_at=? WHERE path=?")
        .bind(SEEN_AT)
        .bind(f.source.to_str())
        .execute(db)
        .await
        .unwrap();
    // Replacement without an installed identity cannot be upgraded into a receipt.
    sqlx::query("DELETE FROM retained_download_files")
        .execute(db)
        .await
        .unwrap();
    assert!(
        scan().await.unwrap().held[0]
            .reason
            .contains("replacement receipt")
    );
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM library_activity WHERE action='Download file rejected'",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(n, 0);
    assert!(f.source.is_file() && f.library_file.is_file());
}

#[tokio::test]
async fn collector_ignores_foreign_roots_packs_and_reused_paths() {
    let (f, root) = legacy_failure(false).await;
    let db = &f.state.db;
    let other = tempfile::tempdir().unwrap();
    let other = other.path().canonicalize().unwrap();
    let loose = other.join("other.mkv");
    fs::write(&loose, "other").unwrap();
    let report = collection::scan(db, vec![other, root.clone()], true)
        .await
        .unwrap();
    assert_eq!((report.scanned, report.unmatched, report.queued), (2, 1, 0));
    assert!(report.held[0].reason.contains("Outside automatic"));
    let extra = f.source.with_file_name("episode2.mkv");
    fs::write(&extra, "other").unwrap();
    let scan = || collection::scan(db, vec![root.clone()], true);
    assert_eq!(scan().await.unwrap().queued, 0);
    fs::remove_file(extra).unwrap();
    sqlx::query("INSERT INTO grabbed_torrents(hash,torrent_name,series_id,client_content_path) SELECT 'other','Other',series_id,client_content_path FROM grabbed_torrents WHERE id=?")
        .bind(f.grab_id).execute(db).await.unwrap();
    assert!(
        scan().await.unwrap().held[0]
            .reason
            .contains("Multiple jobs")
    );
    assert!(f.source.is_file() && f.library_file.is_file() && loose.is_file());
}

#[cfg(unix)]
#[tokio::test]
async fn collector_excludes_hardlinks_symlinks_library_and_recovery() {
    use std::os::unix::fs::symlink;
    let (f, root) = legacy_failure(false).await;
    let db = &f.state.db;
    let cfg = config::get_config(db).await.unwrap().unwrap();
    let library = PathBuf::from(cfg.media_root);
    symlink(&library, root.join("library-link")).unwrap();
    fs::hard_link(&f.source, library.join("shared.mkv")).unwrap();
    let report = collection::scan(db, vec![root.clone()], true)
        .await
        .unwrap();
    assert_eq!((report.scanned, report.queued, report.skipped), (1, 0, 1));
    assert_eq!(report.held[0].bytes, 0);
    assert!(
        collection::scan(db, vec![library.clone()], true)
            .await
            .is_err()
    );
    assert!(
        collection::scan(db, vec![root.join("library-link")], true)
            .await
            .is_err()
    );
    assert!(
        collection::scan(db, vec![root.clone(), root.clone()], true)
            .await
            .is_err()
    );
    sqlx::query("UPDATE config SET recycle_bin_path=?")
        .bind(root.to_str())
        .execute(db)
        .await
        .unwrap();
    assert!(collection::scan(db, vec![root], true).await.is_err());
    assert!(f.source.is_file() && f.library_file.is_file());
}

#[tokio::test]
async fn collector_ignores_changed_failure_records_and_reports_reused_attempts() {
    let (f, root) = legacy_failure(false).await;
    let db = &f.state.db;
    let scan = || collection::scan(db, vec![root.clone()], true);
    assert_eq!(scan().await.unwrap().queued, 1);
    sqlx::query("UPDATE library_activity SET detail='other' WHERE action='Failed'")
        .execute(db)
        .await
        .unwrap();
    check_next(&f.state, Mode::Apply, Mode::Off, Some(&root))
        .await
        .unwrap();
    let why: String = sqlx::query_scalar("SELECT reason FROM failed_source_checks")
        .fetch_one(db)
        .await
        .unwrap();
    assert!(why.contains("failure record"), "{why}");
    sqlx::query("UPDATE grabbed_torrents SET grabbed_at='2026-04-04 10:00:00' WHERE id=?")
        .bind(f.grab_id)
        .execute(db)
        .await
        .unwrap();
    let report = scan().await.unwrap();
    assert_eq!(report.queued, 0);
    assert!(report.held[0].reason.contains("Prior receipt"));
    assert!(f.source.is_file() && f.library_file.is_file());
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Variant {
    Standard,
    Edit,
    Sparse,
    Padding,
    AudioOverBlack,
    CaptionOverBlack,
    Offset,
}

pub(super) fn other_encode(f: &NzbgetCleanupFixture, variant: Variant) {
    let inputs = tempfile::tempdir().unwrap();
    let sub = inputs.path().join("line.srt");
    let mut cues = String::new();
    let lines = [
        "Do you remember which train we need to take?",
        "I think we should ask someone at the station.",
        "We have enough time to walk there from here.",
        "Could you put these bags on the other seat?",
        "They moved the platform while we were waiting.",
        "She told me the tickets would be ready by noon.",
        "The conductor said he would look for the children.",
        "I can see the new bridge from this window.",
        "Will you come with us to the market after lunch?",
        "You will find the timetable next to the stairs.",
    ];
    for i in 0..if variant == Variant::Sparse { 1 } else { 30 } {
        let start = 110 + i * 60;
        let timestamp = |ms: i32| format!("00:00:{:02},{:03}", ms / 1000, ms % 1000);
        cues.push_str(&format!(
            "{}\n{} --> {}\n{}\n\n",
            i + 1,
            timestamp(start),
            timestamp(start + 50),
            lines[i as usize % lines.len()]
        ));
    }
    fs::write(&sub, cues).unwrap();
    for (path, qp, language) in [
        (&f.library_file, "16", "language=eng"),
        (&f.source, "19", "language=deu"),
    ] {
        let (video, audio, offset) = match if path == &f.source {
            variant
        } else {
            Variant::Standard
        } {
            Variant::Edit => (
                "scroll=horizontal=0.02,drawbox=x=400:y=200:w=240:h=200:color=white:t=fill:enable='eq(n,37)'",
                "anull",
                "0",
            ),
            Variant::Padding | Variant::CaptionOverBlack => (
                "scroll=horizontal=0.02,tpad=start=5:stop=6",
                "adelay=200:all=1,apad=pad_dur=0.24",
                if variant == Variant::Padding {
                    "0.2"
                } else {
                    "0"
                },
            ),
            Variant::AudioOverBlack => (
                "scroll=horizontal=0.02,tpad=stop=6",
                "apad=pad_dur=0.24,adelay=200:all=1,atrim=end=2.24",
                "0",
            ),
            Variant::Offset => (
                "scroll=horizontal=0.02,settb=1/1000,setpts=PTS+43",
                "anull",
                "0",
            ),
            _ => ("scroll=horizontal=0.02", "anull", "0"),
        };
        assert!(
            Command::new("ffmpeg")
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=1920x1080:rate=25:duration=2",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=duration=2:sample_rate=48000",
                    "-itsoffset",
                    offset,
                    "-i"
                ])
                .arg(&sub)
                .args([
                    "-vf",
                    video,
                    "-af",
                    audio,
                    "-enc_time_base:v",
                    "1:1000",
                    "-c:v",
                    "libx264",
                    "-threads",
                    "2",
                    "-preset",
                    "ultrafast",
                    "-qp",
                    qp,
                    "-bf",
                    "0",
                    "-c:a",
                    "pcm_s16le",
                    "-c:s",
                    "srt",
                    "-metadata:s:a:0",
                    "language=jpn",
                    "-metadata:s:s:0",
                    language
                ])
                .arg(path)
                .status()
                .unwrap()
                .success()
        );
    }
}

#[tokio::test]
async fn different_encode_needs_opt_in_and_verified_target_and_only_removes_download() {
    if !fixture::tools_available() {
        return;
    }
    let (f, _, r) = setup_files(true, |f| other_encode(f, Variant::Standard)).await;
    let db = &f.state.db;
    let before = identity(&f.library_file).await.unwrap();
    let bytes = fs::read(&f.library_file).unwrap();
    f.verify_native_cleanup();
    let run = async |mode, cut| {
        sqlx::query("UPDATE failed_source_checks SET next_check=0")
            .execute(db)
            .await
            .unwrap();
        check_next(&f.state, mode, cut, None).await.unwrap();
        sqlx::query_as::<_, (String, String)>("SELECT status,reason FROM failed_source_checks")
            .fetch_one(db)
            .await
            .unwrap()
    };
    assert_eq!(run(Mode::Apply, Mode::Off).await.0, "held");
    assert!(f.source.is_file());
    sqlx::query("UPDATE config SET target_resolution='2160'")
        .execute(db)
        .await
        .unwrap();
    let (status, reason) = run(Mode::Apply, Mode::Apply).await;
    assert_eq!(status, "held", "{reason}");
    assert!(reason.contains("configured target"), "{reason}");
    assert!(f.source.is_file());
    sqlx::query("UPDATE config SET target_resolution='1080'")
        .execute(db)
        .await
        .unwrap();
    let (status, reason) = run(Mode::Preview, Mode::Apply).await;
    assert_eq!(status, "eligible", "{reason}");
    assert!(f.source.is_file());
    let (status, reason) = run(Mode::Apply, Mode::Preview).await;
    assert_eq!(status, "cut_preview", "{reason}");
    assert!(reason.contains("in preview"), "{reason}");
    assert!(f.source.is_file());
    check_next(&f.state, Mode::Apply, Mode::Apply, None)
        .await
        .unwrap();
    let (status, reason): (String, String) =
        sqlx::query_as("SELECT status,reason FROM failed_source_checks")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(status, "removed", "{reason}");
    assert!(!f.source.exists());
    assert_eq!(identity(&f.library_file).await.unwrap(), before);
    assert_eq!(fs::read(&f.library_file).unwrap(), bytes);
    let count: i64 = sqlx::query_scalar(
        "SELECT detail->>'$.compared_cut_frames' FROM library_activity WHERE operation_key=?",
    )
    .bind(r.key())
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(count, 50);
}

#[tokio::test]
async fn different_encode_removes_only_the_download_after_proving_empty_edges_or_clock_shift() {
    if !fixture::tools_available() {
        return;
    }
    for variant in [Variant::Padding, Variant::Offset] {
        let (f, _, r) = setup_files(true, |f| other_encode(f, variant)).await;
        let before = fs::read(&f.library_file).unwrap();
        f.verify_native_cleanup();
        check_next(&f.state, Mode::Apply, Mode::Apply, None)
            .await
            .unwrap();
        let (status, reason): (String, String) =
            sqlx::query_as("SELECT status,reason FROM failed_source_checks")
                .fetch_one(&f.state.db)
                .await
                .unwrap();
        assert_eq!(status, "removed", "{reason}");
        let proof: String = sqlx::query_scalar(
            "SELECT detail->>'$.cut_timing' FROM library_activity WHERE operation_key=?",
        )
        .bind(r.key())
        .fetch_one(&f.state.db)
        .await
        .unwrap();
        let proof: serde_json::Value = serde_json::from_str(&proof).unwrap();
        assert_eq!(proof["frames"], 50);
        if variant == Variant::Padding {
            assert_eq!(proof["source_padding"]["leading"], 5);
            assert_eq!(proof["source_padding"]["trailing"], 6);
        } else {
            assert_eq!(proof["source_minus_library_us"], 43_000);
        }
        assert!(!f.source.exists());
        assert_eq!(fs::read(&f.library_file).unwrap(), before);
    }
}

#[tokio::test]
async fn different_encode_holds_black_frames_with_sound_or_captions() {
    if !fixture::tools_available() {
        return;
    }
    for (variant, why) in [
        (Variant::AudioOverBlack, "Audio in possible padding"),
        (Variant::CaptionOverBlack, "Subtitle cues"),
    ] {
        let (f, _, _) = setup_files(true, |f| other_encode(f, variant)).await;
        f.verify_native_cleanup();
        check_next(&f.state, Mode::Apply, Mode::Apply, None)
            .await
            .unwrap();
        let (status, reason): (String, String) =
            sqlx::query_as("SELECT status,reason FROM failed_source_checks")
                .fetch_one(&f.state.db)
                .await
                .unwrap();
        assert_eq!(status, "held");
        assert!(reason.contains(why), "{reason}");
        assert!(f.source.is_file() && f.library_file.is_file());
    }
}

#[tokio::test]
async fn different_encode_holds_a_single_interior_edit_even_at_equal_runtime() {
    if !fixture::tools_available() {
        return;
    }
    let (f, _, _) = setup_files(true, |f| other_encode(f, Variant::Edit)).await;
    f.verify_native_cleanup();
    check_next(&f.state, Mode::Apply, Mode::Apply, None)
        .await
        .unwrap();
    let (status, reason) =
        sqlx::query_as::<_, (String, String)>("SELECT status,reason FROM failed_source_checks")
            .fetch_one(&f.state.db)
            .await
            .unwrap();
    assert_eq!(status, "held");
    assert!(reason.contains("frame 38"), "{reason}");
    assert!(f.source.is_file() && f.library_file.is_file());
}

#[tokio::test]
async fn different_encode_requires_unambiguous_single_episode_and_no_edition_marker() {
    let (f, id, mut r) = setup(false).await;
    let mut conn = f.state.db.acquire().await.unwrap();
    let mut file = replacement(&mut conn, id, &r).await.unwrap();
    assert!(check_episode(&r, &file.release, &file.file).is_ok());
    let original = r.relative_path.clone();
    for name in [
        "Series - 02.mkv",
        "Series - 01-03.mkv",
        "Series OVA 01.mkv",
        "Series - 01 (Uncensored).mkv",
        "episode.mkv",
    ] {
        r.relative_path = name.to_string();
        assert!(
            check_episode(&r, &file.release, &file.file).is_err(),
            "{name}"
        );
    }
    r.relative_path = original;
    file.release = "Example Anime - 01 Director's Cut".into();
    assert!(check_episode(&r, &file.release, &file.file).is_err());
}

#[tokio::test]
async fn different_encode_does_not_trust_a_subtitle_header_with_one_cue() {
    if !fixture::tools_available() {
        return;
    }
    let (f, _, _) = setup_files(true, |f| other_encode(f, Variant::Sparse)).await;
    f.verify_native_cleanup();
    check_next(&f.state, Mode::Apply, Mode::Apply, None)
        .await
        .unwrap();
    let (status, reason) =
        sqlx::query_as::<_, (String, String)>("SELECT status,reason FROM failed_source_checks")
            .fetch_one(&f.state.db)
            .await
            .unwrap();
    assert_eq!(status, "held");
    assert!(reason.contains("selectable dialogue"), "{reason}");
    assert!(f.source.is_file() && f.library_file.is_file());
}

#[tokio::test]
async fn different_encode_rechecks_the_unpacked_name_even_for_a_verified_grab() {
    let (f, id, mut r) = setup(false).await;
    let db = &f.state.db;
    sqlx::query("UPDATE grabbed_torrents SET verification='verified' WHERE id=?")
        .bind(r.grab_id)
        .execute(db)
        .await
        .unwrap();
    let file = replacement(&mut db.acquire().await.unwrap(), id, &r)
        .await
        .unwrap();
    r.relative_path = "Example.Anime.S01E01.1080p.mkv".into();
    let first = r.owner(&file);
    retained_source_guard::verify_source_title(db, &first, true)
        .await
        .unwrap();
    for filename in ["Other Name - 01.mkv", "Example Anime - S03E01.mkv"] {
        r.relative_path = filename.into();
        let owner = r.owner(&file);
        assert!(
            retained_source_guard::verify_title(db, &owner)
                .await
                .is_ok()
        );
        assert!(
            retained_source_guard::verify_source_title(db, &owner, true)
                .await
                .is_err()
        );
    }
    sqlx::query("UPDATE series SET title='Example Anime Season 2' WHERE id=?")
        .bind(r.series_id)
        .execute(db)
        .await
        .unwrap();
    assert!(
        retained_source_guard::verify_source_title(db, &first, true)
            .await
            .is_err()
    );
}

#[cfg(unix)]
#[test]
fn matching_nfo_must_be_single_bounded_plain_text_and_independent() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let video = "Example - 01.mkv";
    fs::write(root.join(video), b"video").unwrap();
    let inspect = || sidecar::inspect(root, video);
    assert_eq!(inspect().unwrap(), None);
    let note = root.join("Example - 01.NFO");
    fs::write(&note, "Release\r\nEpisode 1\n").unwrap();
    let original = inspect().unwrap();
    assert!(original.is_some());
    fs::write(&note, "Release\r\nEpisode 2\n").unwrap();
    assert_ne!(original, inspect().unwrap());
    let second = root.join("Example - 01.txt");
    fs::write(&second, "unrelated").unwrap();
    assert!(inspect().is_err());
    fs::remove_file(second).unwrap();
    fs::remove_file(&note).unwrap();
    for name in [
        "Other.nfo",
        "Example - 01.en.srt",
        "Example - 01.mkv.nfo",
        "extra.mkv",
    ] {
        let other = root.join(name);
        fs::write(&other, "note").unwrap();
        assert!(inspect().is_err());
        fs::remove_file(other).unwrap();
    }
    fs::create_dir(&note).unwrap();
    assert!(inspect().is_err());
    fs::remove_dir(&note).unwrap();
    for bytes in [vec![], vec![0xFF], b"abc\0bin".to_vec(), vec![b'x'; 65537]] {
        fs::write(&note, bytes).unwrap();
        assert!(inspect().is_err());
    }
    let external = tempfile::NamedTempFile::new().unwrap();
    fs::write(external.path(), b"note").unwrap();
    fs::remove_file(&note).unwrap();
    fs::hard_link(external.path(), &note).unwrap();
    assert!(inspect().is_err());
    fs::remove_file(&note).unwrap();
    std::os::unix::fs::symlink(external.path(), &note).unwrap();
    assert!(inspect().is_err());
    assert_eq!(fs::read(external.path()).unwrap(), b"note");
}

#[cfg(unix)]
#[tokio::test]
async fn nfo_does_not_authorize_removal_or_block_an_otherwise_proven_job() {
    if !fixture::tools_available() {
        return;
    }
    for recovered in [false, true] {
        let (f, root) = if recovered {
            legacy_failure(true).await
        } else {
            let (f, _, _) = setup(true).await;
            let root = f.source.parent().unwrap().parent().unwrap().to_owned();
            (f, root)
        };
        let db = &f.state.db;
        let library = fs::read(&f.library_file).unwrap();
        let note = f.source.with_extension("nfo");
        let extra = f.source.with_extension("srt");
        fs::write(&note, "Release info").unwrap();
        fs::write(&extra, "other").unwrap();
        if recovered {
            assert_eq!(
                collection::scan(db, vec![root.clone()], true)
                    .await
                    .unwrap()
                    .queued,
                0
            );
        }
        f.verify_native_cleanup();
        check_next(&f.state, Mode::Apply, Mode::Off, Some(&root))
            .await
            .unwrap();
        assert!(f.source.is_file() && extra.is_file());
        fs::remove_file(extra).unwrap();
        if recovered {
            assert_eq!(
                collection::scan(db, vec![root.clone()], true)
                    .await
                    .unwrap()
                    .queued,
                1
            );
        }
        sqlx::query("UPDATE failed_source_checks SET next_check=0")
            .execute(db)
            .await
            .unwrap();
        check_next(&f.state, Mode::Preview, Mode::Off, Some(&root))
            .await
            .unwrap();
        assert!(f.source.is_file());
        check_next(&f.state, Mode::Apply, Mode::Off, Some(&root))
            .await
            .unwrap();
        let status: (String, String) =
            sqlx::query_as("SELECT status, reason FROM failed_source_checks")
                .fetch_one(db)
                .await
                .unwrap();
        assert_eq!(status.0, "removed", "{status:?}");
        assert!(!f.source.exists());
        assert_eq!(fs::read_to_string(&note).unwrap(), "Release info");
        assert_eq!(fs::read(&f.library_file).unwrap(), library);
        let events:i64=sqlx::query_scalar("SELECT COUNT(*) FROM library_activity WHERE action='Failed download source cleaned' AND json_extract(detail,'$.preserved_nfo')=1").fetch_one(db).await.unwrap();
        assert_eq!(events, 1);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_waiting_or_changed_replacement_never_prevents_sealing_the_original_alone() {
    for missing in [false, true] {
        let (f, id, rejection) = setup(false).await;
        let db = &f.state.db;
        let root = f.source.parent().unwrap().parent().unwrap();
        if missing {
            sqlx::query("DELETE FROM episode_quality_tags")
                .execute(db)
                .await
                .unwrap();
        } else {
            fs::write(&f.library_file, b"unverified later encode").unwrap();
        }
        let library = fs::read(&f.library_file).unwrap();
        let original = fs::read(&f.source).unwrap();
        f.verify_native_cleanup();
        check_next(&f.state, Mode::Apply, Mode::Apply, Some(root))
            .await
            .unwrap();
        let seals: Vec<(String, String)> = sqlx::query_as(
            "SELECT c.status,f.identity FROM failed_source_checks c
             JOIN failed_source_fingerprints f ON c.rejection_id=f.rejection_id
             WHERE c.rejection_id=?",
        )
        .bind(id)
        .fetch_all(db)
        .await
        .unwrap();
        assert_eq!(seals, [("held".into(), rejection.source_identity)]);
        assert_eq!(fs::read(&f.source).unwrap(), original);
        assert_eq!(fs::read(&f.library_file).unwrap(), library);
    }
}
