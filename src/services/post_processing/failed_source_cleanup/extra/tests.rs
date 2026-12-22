use super::*;
use crate::{services::media_info::FileIdentity, test_support::in_memory_pool};
use std::fs;
use std::time::{Duration, UNIX_EPOCH};

fn fixture(root: &Path) -> (Scope, Plan) {
    let scope = Scope {
        kind: Kind::Intermediate,
        root: root.join("work"),
        completed: root.join("done"),
        apply: true,
        cut: Mode::Off,
    };
    let source = scope.root.join("Release.#9");
    let keeper = root.join("library/E01.mkv");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&scope.completed).unwrap();
    fs::create_dir_all(keeper.parent().unwrap()).unwrap();
    fs::write(&keeper, "verified episode").unwrap();
    let id = FileIdentity::from_metadata(&keeper.metadata().unwrap()).unwrap();
    (
        scope,
        Plan {
            grab_id: 1,
            grabbed_at: "2023-12-31 23:59:00".into(),
            series_id: 2,
            provider_id: 3,
            release: "Release".into(),
            episode: 1,
            source,
            source_identity: String::new(),
            keeper,
            keeper_identity: id.cache_key(),
            keeper_grab: 2,
            evidence: serde_json::json!({"name":"Release","history_time":1704067200,"file_size_mb":64,
            "file_count":8,"failed_articles":2}),
        },
    )
}

fn age(p: &Path) {
    fs::File::open(p)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1704067199)))
        .unwrap();
}

async fn inspect(scope: &Scope, p: &Plan) -> Result<files::Proof, String> {
    files::Proof::prepare(scope, p, p.keeper.parent().unwrap(), None).await
}

#[tokio::test]
async fn incomplete_archive_needs_a_gap_and_an_exact_unchanged_folder() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (scope, p) = fixture(&root);
    let first = p.source.join("Release.part01.rar");
    let last = p.source.join("Release.part03.rar");
    fs::write(&first, "first").unwrap();
    age(&first);
    age(&p.source);
    assert!(inspect(&scope, &p).await.is_err());
    fs::write(&last, "last").unwrap();
    age(&last);
    age(&p.source);
    let proof = inspect(&scope, &p).await.unwrap();
    for extra in [
        "Release.en.srt",
        "foreign.part04.rar",
        "Release.mkv",
        "Release.part0001.rar",
        "unrelated.txt",
    ] {
        let path = p.source.join(extra);
        fs::write(&path, "keep").unwrap();
        age(&path);
        age(&p.source);
        assert!(inspect(&scope, &p).await.is_err());
        fs::remove_file(path).unwrap();
    }
    let linked = p.source.join("Release.par2");
    fs::hard_link(&p.keeper, &linked).unwrap();
    age(&p.source);
    assert!(inspect(&scope, &p).await.is_err());
    fs::remove_file(&linked).unwrap();
    std::os::unix::fs::symlink(&p.keeper, &linked).unwrap();
    age(&p.source);
    assert!(inspect(&scope, &p).await.is_err());
    fs::remove_file(linked).unwrap();
    fs::write(&last, "edit").unwrap();
    age(&p.source);
    assert!(proof.recheck(&p).is_err());
    assert_eq!(fs::read(&p.keeper).unwrap(), b"verified episode");
}

#[tokio::test]
async fn a_failed_job_with_a_complete_video_is_held_even_if_smaller_than_the_nzb() {
    let dir = tempfile::tempdir().unwrap();
    let (scope, p) = fixture(&dir.path().canonicalize().unwrap());
    let file = p.source.join("Release.mkv");
    fs::write(&file, vec![3u8; 2 * 1024 * 1024]).unwrap();
    age(&file);
    age(&p.source);
    assert!(inspect(&scope, &p).await.is_err());
    assert!(file.is_file());
}

#[tokio::test]
async fn a_reused_public_work_path_can_never_be_erased_by_an_older_proof() {
    let dir = tempfile::tempdir().unwrap();
    let (scope, p) = fixture(&dir.path().canonicalize().unwrap());
    let payload = p.source.join("Release.part02.rar");
    fs::write(&payload, "partial").unwrap();
    age(&payload);
    age(&p.source);
    let proof = inspect(&scope, &p).await.unwrap();
    fs::rename(&p.source, scope.root.join("old")).unwrap();
    fs::create_dir(&p.source).unwrap();
    fs::write(&payload, "new job").unwrap();
    age(&payload);
    age(&p.source);
    assert!(proof.recheck(&p).is_err());
    assert_eq!(fs::read(&payload).unwrap(), b"new job");
}

#[tokio::test]
async fn interrupted_and_completed_checks_never_replay_or_starve_other_work() {
    let db = in_memory_pool().await;
    migrate(&db).await.unwrap();
    migrate(&db).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (scope, _) = fixture(&dir.path().canonicalize().unwrap());
    for (id, status) in [
        (1, "interrupted"),
        (2, "removed"),
        (3, "held"),
        (4, "pending"),
    ] {
        sqlx::query("INSERT INTO download_residue(kind,grab,attempt,status,due,checked) VALUES (?,?,'a',?,CASE WHEN ?=3 THEN unixepoch()+86400 ELSE 0 END,unixepoch())")
            .bind(scope.kind.name()).bind(id).bind(status).bind(id).execute(&db).await.unwrap();
    }
    assert_eq!(scope.next(&db).await.unwrap().unwrap().grab, 4);
    let outcomes = report(&db).await.unwrap();
    assert_eq!(outcomes.len(), 3);
    assert_eq!(outcomes[0].status, "interrupted");
    assert_eq!(outcomes[2].status, "removed");
}
