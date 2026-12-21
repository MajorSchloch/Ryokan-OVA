use super::*;
use crate::test_support::{in_memory_pool, seed_grabbed_torrent, seed_series};
use std::fs;
use std::path::Path;
use tempfile::tempdir;

fn source(path: &Path, status: &str) -> Source {
    Source {
        grab: 7,
        hash: "ABC".into(),
        client: 3,
        kind: "nzbget".into(),
        title: "Test & <example>".into(),
        root: path.parent().unwrap().to_string_lossy().into_owned(),
        path: path.to_string_lossy().into_owned(),
        identity: fs::metadata(path)
            .ok()
            .map(|m| {
                crate::services::media_info::FileIdentity::from_metadata(&m)
                    .unwrap()
                    .cache_key()
            })
            .unwrap_or_default(),
        status: status.into(),
        next_check: Some(0),
        ..Source::default()
    }
}

#[cfg(unix)]
#[test]
fn count_disk_allocation_once_and_exclude_new_hardlinks_from_preview() {
    use std::os::unix::fs::MetadataExt;
    let temp = tempdir().unwrap();
    let dir = temp.path().canonicalize().unwrap();
    let original = dir.join("one.mkv");
    let alias = dir.join("second.mkv");
    let single = dir.join("three.mkv");
    fs::write(&original, vec![7; 16384]).unwrap();
    let linked = source(&original, "eligible");
    fs::hard_link(&original, &alias).unwrap();
    fs::write(&single, vec![9; 8192]).unwrap();
    let shared = fs::metadata(&original).unwrap().blocks() * 512;
    let exclusive = fs::metadata(&single).unwrap().blocks() * 512;
    let files = vec![
        linked,
        source(&alias, "eligible"),
        source(&single, "legacy"),
        source(&single, "eligible"),
    ];
    let report = Report::build(files, Clients::default(), Scope::new("", ""), true);
    assert_eq!((report.measured, report.rows.len()), (2, 2));
    assert_eq!(report.total(), shared + exclusive);
    assert_eq!(report.shared, shared);
    assert_eq!(report.preview, exclusive);
    assert_eq!(
        report.rows.iter().filter(|r| r.kind == "verified").count(),
        1
    );
    let html = report.render().unwrap();
    assert!(!html.contains("<example>"));
    assert!(html.contains("Hardlinked"));
    assert_eq!(fs::metadata(&alias).unwrap().nlink(), 2);
}

#[cfg(unix)]
#[test]
fn redirects_library_recycle_and_changed_sources_are_not_measured() {
    use std::os::unix::fs::symlink;
    let temp = tempdir().unwrap();
    let dir = temp.path().canonicalize().unwrap();
    let path = dir.join("episode.mkv");
    fs::write(&path, "original").unwrap();
    let file = source(&path, "eligible");
    let root = dir.to_str().unwrap();
    for scope in [Scope::new(root, ""), Scope::new("", root)] {
        assert!(matches!(scope.inspect(&file), Observation::Unknown(_)));
    }
    let scope = Scope::new("", "");
    let link = dir.join("link.mkv");
    symlink(&path, &link).unwrap();
    let sub = dir.join("redirect");
    symlink(&dir, &sub).unwrap();
    for p in [
        link,
        sub.join("episode.mkv"),
        dir.join("..").join("escape.mkv"),
    ] {
        assert!(matches!(
            scope.inspect(&source(&p, "waiting")),
            Observation::Unknown(_)
        ));
    }
    fs::write(&path, "different and longer").unwrap();
    let report = Report::build(vec![file], Clients::default(), scope, true);
    assert_eq!((report.measured, report.unknown, report.preview), (0, 1, 0));
    assert!(report.rows[0].reason.contains("different file"));
    assert_eq!(report.rows[0].kind, "unknown");
}

#[test]
fn empty_job_folder_needs_a_receipt_and_a_real_directory_check() {
    let temp = tempdir().unwrap();
    let dir = temp.path().canonicalize().unwrap();
    let scope = Scope::new("", "");
    let job = dir.join("job");
    let file = job.join("file.mkv");
    let removed = source(&file, "removed");
    assert!(matches!(scope.inspect(&removed), Observation::Unknown(_)));
    fs::create_dir(&job).unwrap();
    let empty = scope.inspect(&removed);
    assert_eq!(empty, Observation::Absent { empty_folder: true });
    let r = row(removed, empty, None, true, 0);
    assert_eq!((r.label, r.bytes), ("Empty folder", Some(0)));
    fs::write(job.join("notes.txt"), "keep").unwrap();
    assert_eq!(
        scope.inspect(&source(&file, "removed")),
        Observation::Absent {
            empty_folder: false
        }
    );
    let report = Report::build(
        vec![source(&file, "legacy"), source(&file, "held")],
        Clients::default(),
        scope,
        true,
    );
    assert_eq!(
        (
            report.historical_unmeasured,
            report.unknown,
            report.rows.len()
        ),
        (1, 1, 1)
    );
    assert_eq!(report.rows[0].bytes, None);
    assert_eq!(
        row(
            source(&file, "held"),
            Observation::Absent {
                empty_folder: false
            },
            None,
            true,
            5
        )
        .schedule,
        "Check due"
    );
    assert!(job.join("notes.txt").exists());
}

fn present() -> Observation {
    Observation::Present {
        key: (1, 1),
        allocated: 4096,
        shared: false,
    }
}

#[test]
fn actionable_checks_have_priority_and_stale_jobs_cannot_pass_preview() {
    let input = |status| Source {
        status: String::from(status),
        identity: "saved".into(),
        next_check: Some(3600),
        ..Source::default()
    };
    let mut stale = input("eligible");
    stale.next_check = None;
    let r = row(stale, present(), None, true, 100);
    assert_eq!(r.kind, "unknown");
    assert!(r.schedule.is_empty());
    assert_eq!(
        row(input("held"), present(), None, false, 100).schedule,
        "Automatic checks off"
    );
    let held = row(
        input("held"),
        Observation::Unknown("Unavailable."),
        None,
        true,
        100,
    );
    assert!(held.schedule.contains("01:00 UTC"));
    assert_eq!(
        row(input("interrupted"), present(), None, true, 100).kind,
        "review"
    );
    let mut review = input("review");
    review.review = Some(42);
    let r = row(
        review,
        present(),
        Some(DownloadItemState::Seeding),
        true,
        100,
    );
    assert_eq!(r.kind, "review");
    let report = Report {
        rows: vec![r],
        ..Report::default()
    };
    assert!(
        report
            .render()
            .unwrap()
            .contains("/system/edition-review/42?return_to=%2Fdownloads%3Ftab%3Dstorage")
    );
    assert_eq!(episode_label("[4,5,6]"), "E04–06");
    assert_eq!(episode_label("[4,6]"), "2 episodes");
    assert_eq!(episode_label(""), "");
}

#[cfg(unix)]
#[test]
fn native_seeding_status_requires_both_client_and_hash() {
    let temp = tempdir().unwrap();
    let file = temp.path().canonicalize().unwrap().join("episode.mkv");
    fs::write(&file, "Test").unwrap();
    for (number, state, label) in [
        (2, DownloadItemState::Seeding, "Torrent file"),
        (3, DownloadItemState::PausedComplete, "Paused"),
        (3, DownloadItemState::Seeding, "Seeding"),
    ] {
        let mut s = source(&file, "legacy");
        s.kind = "qbittorrent".into();
        let mut clients = Clients::default();
        clients.completed.insert((number, "abc".into()), state);
        let report = Report::build(vec![s], clients, Scope::new("", ""), true);
        assert_eq!(report.rows[0].label, label);
        assert_eq!(report.untracked, usize::from(number != 3));
        assert_eq!(report.preview, 0);
    }
}

#[tokio::test]
async fn complete_inventory_ignores_stale_attempts_and_never_uses_grab_coverage_for_a_file() {
    let db = in_memory_pool().await;
    let sid = seed_series(&db, 101, "Example").await;
    sqlx::query(
        "INSERT INTO download_clients(id,name,kind,url,download_path,enabled,remove_completed)
        VALUES(3,'Client','nzbget','http://localhost','/downloads',0,1)",
    )
    .execute(&db)
    .await
    .unwrap();
    let id = seed_grabbed_torrent(&db, sid, "a", "show", &[1, 2, 3]).await;
    let paths: Vec<_> = (1..=60).map(|i| format!("/downloads/{i}.mkv")).collect();
    sqlx::query("UPDATE grabbed_torrents SET state='imported',download_client_id=3,imported_source_paths=?,client_content_path='/downloads' WHERE id=?")
        .bind(serde_json::json!(paths).to_string()).bind(id).execute(&db).await.unwrap();
    sqlx::query("INSERT INTO retained_download_files (grab_id,hash,grabbed_at,client_id,series_id,episodes_json,source_root,source,library,source_identity,library_identity,status)
        SELECT id,hash,grabbed_at,download_client_id,series_id,'[1]','/downloads','/downloads/1.mkv','/library/1.mkv','source','installed','eligible' FROM grabbed_torrents WHERE id=?")
        .bind(id).execute(&db).await.unwrap();
    let files = records::load(&db).await.unwrap();
    assert_eq!(files.len(), 60);
    assert_eq!(
        files
            .iter()
            .filter(|f| f.status == "legacy" && f.episodes.is_empty())
            .count(),
        59
    );
    let first = files.iter().find(|f| f.status == "eligible").unwrap();
    assert_eq!(episode_label(&first.episodes), "E01");
    assert!(first.next_check.is_some());
    sqlx::query("UPDATE grabbed_torrents SET state='replaced'")
        .execute(&db)
        .await
        .unwrap();
    assert!(
        records::load(&db)
            .await
            .unwrap()
            .iter()
            .all(|f| f.next_check.is_none())
    );
    sqlx::query("UPDATE grabbed_torrents SET grabbed_at='2025-01-01 02:00:00',state='imported'")
        .execute(&db)
        .await
        .unwrap();
    let files = records::load(&db).await.unwrap();
    assert_eq!(files.len(), 60);
    assert!(files.iter().all(|f| f.status == "legacy"));
}

#[test]
fn held_rejections_are_visible_only_for_the_exact_attempt_and_receipt() {
    use sha2::{Digest, Sha256};
    let hash = format!("nzbget-3-{}", "f".repeat(96));
    let check = |relative: &str, attempt: &str, corrupt: bool| {
        let detail = serde_json::json!({"version":1,"release":"Sample","grab_id":9,
            "grabbed_at":"then","completed_seen_at":"later","job_key":hash,"download_client_id":3,
            "owner_series_id":1,"series_id":1,"provider_id":23,"episodes":[2,3],
            "source_root":"/downloads/job","relative_path":relative,"source_identity":"saved"})
        .to_string();
        let mut key = format!(
            "download_file_rejected:{}",
            hex::encode(Sha256::digest(detail.as_bytes()))
        );
        if corrupt {
            key.push('x');
        }
        failed_source_cleanup::recorded_source(&key, &detail, 9, attempt, 3, &hash)
    };
    let (_, path, _, eps) = check("group/file.mkv", "then", false).unwrap();
    assert_eq!(path, "/downloads/job/group/file.mkv");
    assert_eq!(eps, [2, 3]);
    assert!(check("group/file.mkv", "earlier", false).is_none());
    assert!(check("../escape.mkv", "then", false).is_none());
    assert!(check("file.mkv", "then", true).is_none());
}

#[tokio::test]
async fn removed_release_keeps_original_and_final_evidence_without_losing_identities() {
    let db = in_memory_pool().await;
    let original = serde_json::json!({
        "source_paths":"[\"/d/a.mkv\",\"/d/b.mkv\"]",
        "source_files":[{"source":"/d/a.mkv","source_identity":"prior","episodes":"[3]"}]
    });
    let later = serde_json::json!({
        "review_files":[{"source":"/d/c.mkv","source_identity":"candidate"}]
    });
    sqlx::query("INSERT INTO removed_release_downloads
        (grab_id,grabbed_at,hash,series_id,provider_id,title,job,client_kind,prior_state,content_path,evidence,final_evidence,status)
        VALUES (7,'then','abc',123,456,'Archived','Pack','nzbget','imported','/d',?,?,'held')")
        .bind(original.to_string()).bind(later.to_string()).execute(&db).await.unwrap();
    let files = records::load(&db).await.unwrap();
    assert_eq!(files.len(), 3);
    assert!(
        files
            .iter()
            .all(|s| s.archived && s.review.is_none() && s.next_check.is_none())
    );
    assert!(
        files
            .iter()
            .any(|s| s.path == "/d/a.mkv" && s.identity == "prior" && s.episodes == "[3]")
    );
    assert!(
        files
            .iter()
            .any(|s| s.path == "/d/c.mkv" && s.identity == "candidate")
    );
}

#[tokio::test]
async fn retired_rejection_is_measured_only_as_a_present_matching_single_file() {
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let path = root.join("episode.mkv");
    fs::write(&path, "test").unwrap();
    let db = in_memory_pool().await;
    let sid = seed_series(&db, 101, "Example").await;
    sqlx::query("INSERT INTO download_clients(id,name,kind,url) VALUES(3,'Client','qbittorrent','http://localhost')")
        .execute(&db).await.unwrap();
    let id = seed_grabbed_torrent(&db, sid, "abc", "show", &[1]).await;
    sqlx::query("UPDATE grabbed_torrents SET state='failed',failure_reason='requirements_rejected',download_client_id=3,client_removed_at=CURRENT_TIMESTAMP,client_content_path=? WHERE id=?")
        .bind(path.to_str()).bind(id).execute(&db).await.unwrap();
    sqlx::query("INSERT INTO torrent_seed_reviews(client_id,hash,name,verdict,reason,control,retired_at,blocked_at,retirement_owner,retirement_attempt,retirement_snapshot)
        SELECT 3,hash,torrent_name,'Rejected','','',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,id,grabbed_at,
        json_object('owner',json_object('id',id,'grabbed_at',grabbed_at,'state',state,'series_id',series_id),
                    'item',json_object('hash',hash,'content_path',client_content_path,'save_path',?),
                    'files',json_array(json_object('size',4,'name','episode.mkv','wanted',1,'progress',1.0)))
        FROM grabbed_torrents WHERE id=?")
        .bind(root.to_str()).bind(id).execute(&db).await.unwrap();
    let report = || async {
        Report::build(
            records::load(&db).await.unwrap(),
            Clients::default(),
            Scope::new("", ""),
            true,
        )
    };
    let shown = report().await;
    assert_eq!(shown.measured, 1);
    assert_eq!(shown.preview, 0);
    assert_eq!(shown.rows[0].label, "Rejected torrent");
    assert!(shown.rows[0].episodes.is_empty());
    assert!(shown.rows[0].schedule.is_empty());
    fs::write(&path, "different").unwrap();
    assert_eq!(report().await.measured, 0);
    sqlx::query("UPDATE torrent_seed_reviews SET retirement_attempt='other'")
        .execute(&db)
        .await
        .unwrap();
    assert!(records::load(&db).await.unwrap().is_empty());
}

#[test]
fn download_inventory_groups_holds_without_exporting_titles() {
    use failed_source_cleanup::collection::{Hold, Report as Inventory};
    let scan = Inventory {
        held: (1..=2)
            .map(|grab| Hold {
                grab,
                title: "<example>".into(),
                bytes: 42,
                reason: "Changed file".into(),
            })
            .collect(),
        ..Inventory::default()
    };
    assert!(!serde_json::to_string(&scan).unwrap().contains("example"));
    let html = Report {
        collection: Some(scan),
        ..Report::default()
    }
    .render()
    .unwrap();
    assert!(html.contains("Changed file (2)"));
    assert!(html.contains("Grab #1") && html.contains("Grab #2"));
    assert!(!html.contains("<example>"));
}

#[test]
fn failed_transfer_outcomes_group_reasons_without_adding_to_video_totals() {
    let report = Report {
        residue: (1..=2)
            .map(|grab| failed_source_cleanup::extra::Outcome {
                kind: "NZBGet intermediate files".into(),
                grab,
                status: "held".into(),
                title: "<series>".into(),
                stage: String::new(),
                reason: "Unknown ownership".into(),
                bytes: 1024,
            })
            .collect(),
        ..Report::default()
    };
    let html = report.render().unwrap();
    assert!(html.contains("Held · NZBGet intermediate files (2)"));
    assert_eq!(html.matches("Unknown ownership").count(), 1);
    assert!(!html.contains("<series>"));
    assert!(html.contains("Grab #2"));
    assert_eq!(report.total(), 0);
    assert_eq!(report.preview, 0);
}
