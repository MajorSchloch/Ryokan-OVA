use std::{fs, path::PathBuf, process::Command};

use serde_json::json;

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

async fn setup(real_media: bool) -> (NzbgetCleanupFixture, i64, Rejection) {
    let f = nzbget_cleanup_fixture().await;
    let db = &f.state.db;
    let root = f.source.parent().unwrap();
    let downloads = root.parent().unwrap();
    fs::create_dir_all(f.library_file.parent().unwrap()).unwrap();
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
    sqlx::query(
        "UPDATE download_clients SET download_path=?, updated_at=1,remove_failed=0 WHERE id=1",
    )
    .bind(downloads.to_str().unwrap())
    .execute(db)
    .await
    .unwrap();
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
    let (f, _, r) = setup(true).await;
    let db = &f.state.db;
    let allowed_root = f.source.parent().unwrap().parent().unwrap();
    // NZBGet can own its category's folder and keep failed history.
    sqlx::query("UPDATE download_clients SET download_path='' WHERE id=1")
        .execute(db)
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
    check_next(&f.state, Mode::Apply, None).await.unwrap();
    let (held, reason) = status().await;
    assert_eq!(held, "held", "{reason}");
    assert!(f.source.is_file());
    f.verify_native_cleanup();
    sqlx::query("UPDATE failed_source_checks SET next_check=0")
        .execute(db)
        .await
        .unwrap();
    check_next(&f.state, Mode::Preview, Some(allowed_root))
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
    check_next(&f.state, Mode::Apply, Some(allowed_root))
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
    check_next(&f.state, Mode::Apply, Some(allowed_root))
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
    check_next(&f.state, Mode::Apply, None).await.unwrap();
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
