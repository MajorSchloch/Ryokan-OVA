use std::fs;

use super::super::{Mode, check_next, identity};
use crate::models::config;
use crate::services::post_processing::{
    self,
    preservation::fixture as media,
    tdarr_attestation::write_mapped_test_job,
    tests::{POST_PROC_TEST_SERIALIZER, client_cleanup::nzbget_cleanup_fixture},
};

// Native Tdarr evidence selects every stream except the French subtitle.
// The two outputs differ only in whether they also lost selected German.
async fn after_transcode(kept_german: bool) {
    if !media::tools_available() {
        return;
    }
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let f = nzbget_cleanup_fixture().await;
    let work = tempfile::tempdir().unwrap();
    // The test fixture's initial bytes have a different import identity.
    // Replace them before import so the native file probes run on actual media.
    media::original(work.path(), &f.source);
    post_processing::run_once(&f.state).await;
    assert!(
        post_processing::files_share_inode(&f.source, &f.library_file),
        "import should create a hardlink"
    );
    let before = identity(&f.library_file).await.unwrap();
    let original = fs::read(&f.source).unwrap();
    let replacement = work.path().join("replacement.mkv");
    media::transcode(
        &f.source,
        &replacement,
        if kept_german { &[2] } else { &[1, 2] },
    );
    fs::rename(&replacement, &f.library_file).unwrap();
    let new = identity(&f.library_file).await.unwrap();
    assert_ne!(before, new);
    let encoded = fs::read(&f.library_file).unwrap();
    let db_path = write_mapped_test_job(
        work.path(),
        &f.library_file,
        &before,
        &new,
        &[0, 1, 2, 3, 5],
    )
    .await;
    f.verify_native_cleanup();
    // Saving a default between import and cleanup must not invalidate the
    // stored owner or weaken the track checks below.
    crate::models::download_clients::set_default(&f.state.db, 1)
        .await
        .unwrap();
    let cfg = config::get_config(&f.state.db).await.unwrap().unwrap();
    let state = || {
        sqlx::query_as::<_, (String, String)>(
            "SELECT status,reason FROM retained_download_files WHERE grab_id=?",
        )
        .bind(f.grab_id)
        .fetch_one(&f.state.db)
    };
    check_next(&f.state, &cfg, Mode::Preview, Mode::Off, Some(&db_path))
        .await
        .unwrap();
    let (status, reason) = state().await.unwrap();
    if kept_german {
        assert_eq!(status, "eligible", "{reason}");
        assert!(reason.contains("fra subtitle"), "{reason}");
    } else {
        assert_eq!(status, "held", "{reason}");
        assert!(reason.contains("deu subtitle"), "{reason}");
    }
    assert_eq!(fs::read(&f.source).unwrap(), original);
    // Advance only the worker's next-check time, as the scheduler would.
    sqlx::query("UPDATE retained_download_files SET next_check=0 WHERE grab_id=?")
        .bind(f.grab_id)
        .execute(&f.state.db)
        .await
        .unwrap();
    check_next(&f.state, &cfg, Mode::Apply, Mode::Off, Some(&db_path))
        .await
        .unwrap();
    check_next(&f.state, &cfg, Mode::Apply, Mode::Off, Some(&db_path))
        .await
        .unwrap();
    let (status, reason) = state().await.unwrap();
    if kept_german {
        assert_eq!(status, "removed", "{reason}");
        assert!(reason.contains("fra subtitle"), "{reason}");
        assert!(!f.source.exists());
    } else {
        assert_eq!(status, "held", "{reason}");
        assert!(reason.contains("deu subtitle"), "{reason}");
        assert_eq!(fs::read(&f.source).unwrap(), original);
    }
    assert_eq!(fs::read(&f.library_file).unwrap(), encoded);
    let bookkeeping:(String,Option<String>,String) = sqlx::query_as(
        "SELECT g.state,g.client_removed_at,t.state FROM grabbed_torrents g JOIN episode_quality_tags t
         ON t.series_id=g.series_id AND t.episode_number=1 WHERE g.id=?"
    ).bind(f.grab_id).fetch_one(&f.state.db).await.unwrap();
    assert_eq!(bookkeeping, ("imported".into(), None, "completed".into()));
    let sweep = post_processing::sweep_finished_seeds_now(&f.state)
        .await
        .unwrap();
    assert_eq!(sweep.removed, usize::from(kept_german));
    let native_history_closed: bool =
        sqlx::query_scalar("SELECT client_removed_at IS NOT NULL FROM grabbed_torrents WHERE id=?")
            .bind(f.grab_id)
            .fetch_one(&f.state.db)
            .await
            .unwrap();
    assert_eq!(native_history_closed, kept_german);
    assert_eq!(fs::read(&f.library_file).unwrap(), encoded);
}

#[tokio::test]
async fn tdarr_omits_french_subtitle_preserves_german_and_retires_original() {
    after_transcode(true).await;
}

#[tokio::test]
async fn transcode_losing_selected_german_keeps_original_in_both_modes() {
    after_transcode(false).await;
}

#[tokio::test]
async fn target_cleanup_requires_both_switches_a_mapped_default_and_embedded_target() {
    if !media::tools_available() {
        return;
    }
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let f = nzbget_cleanup_fixture().await;
    let work = tempfile::tempdir().unwrap();
    media::original_with_default(work.path(), &f.source, false);
    post_processing::run_once(&f.state).await;
    let before = identity(&f.library_file).await.unwrap();
    let original = fs::read(&f.source).unwrap();
    let replacement = work.path().join("replacement.mkv");
    media::promote_english(&f.source, &replacement);
    fs::rename(&replacement, &f.library_file).unwrap();
    let after = identity(&f.library_file).await.unwrap();
    let encoded = fs::read(&f.library_file).unwrap();
    let db_path = write_mapped_test_job(
        work.path(),
        &f.library_file,
        &before,
        &after,
        &[0, 1, 2, 3, 5],
    )
    .await;
    f.verify_native_cleanup();
    let db = &f.state.db;
    for (mode, target, resolution, expected, message) in [
        (Mode::Apply, Mode::Off, "1080", "held", "matching eng"),
        (
            Mode::Apply,
            Mode::Apply,
            "2160",
            "held",
            "configured target",
        ),
        (
            Mode::Apply,
            Mode::Preview,
            "1080",
            "held",
            "Target preview only",
        ),
        (
            Mode::Preview,
            Mode::Apply,
            "1080",
            "held",
            "Target preview only",
        ),
        (
            Mode::Apply,
            Mode::Apply,
            "1080",
            "removed",
            "required subtitle became default",
        ),
    ] {
        sqlx::query("UPDATE config SET target_resolution=? WHERE id=1")
            .bind(resolution)
            .execute(db)
            .await
            .unwrap();
        sqlx::query("UPDATE retained_download_files SET next_check=0 WHERE grab_id=?")
            .bind(f.grab_id)
            .execute(db)
            .await
            .unwrap();
        let cfg = config::get_config(db).await.unwrap().unwrap();
        check_next(&f.state, &cfg, mode, target, Some(&db_path))
            .await
            .unwrap();
        let (status,reason,due):(String,String,bool)=sqlx::query_as("SELECT status,reason,next_check>unixepoch() FROM retained_download_files WHERE grab_id=?")
            .bind(f.grab_id).fetch_one(db).await.unwrap();
        assert_eq!(status, expected, "{reason}");
        assert!(reason.contains(message), "{reason}");
        if expected == "held" {
            assert!(due);
            assert_eq!(fs::read(&f.source).unwrap(), original);
        } else {
            assert!(!f.source.exists());
        }
        assert_eq!(fs::read(&f.library_file).unwrap(), encoded);
        assert_eq!(identity(&f.library_file).await.unwrap(), after);
    }
}
