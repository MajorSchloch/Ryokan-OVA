use super::*;
use crate::test_support::{in_memory_pool, seed_series};

async fn retirement_catalog(
    db: &SqlitePool,
    root: &Path,
    view: &Path,
    source: &Path,
) -> serde_json::Value {
    sync_with_paths(db, root.to_owned(), view.to_owned(), source.to_owned())
        .await
        .unwrap();
    serde_json::from_slice(&fs::read(view.join(COMPANION_CATALOG)).unwrap()).unwrap()
}

#[tokio::test]
async fn retirement_snapshot_is_exact_and_cannot_replay_after_a_new_install() {
    let (_temp, db, root, view, source, id) = setup().await;
    let init = retirement_catalog(&db, &root, &view, &source).await;
    assert_eq!(init["retirementRevision"], 0);
    assert_eq!(init["retirements"], serde_json::json!([]));
    let dir = root.join("Original release (2020)/Season 01");
    let prior = dir.join("S01E01.mkv");
    let video = dir.join("Feature - E01.mp4");
    let change = retirements::Change::Upgrade(std::slice::from_ref(&prior), &video);
    let proof = retirements::capture(&db, id, root.to_str().unwrap(), change)
        .await
        .unwrap();
    fs::remove_file(&prior).unwrap();
    // Missing files, including those absent during staged replacement, never suffice.
    let missing = retirement_catalog(&db, &root, &view, &source).await;
    assert_eq!(missing, init);
    fs::write(&video, b"new media").unwrap();
    proof.commit(&db).await;
    let export = retirement_catalog(&db, &root, &view, &source).await;
    assert_eq!(export["retirementRevision"], 1);
    assert_eq!(
        export["retirements"],
        serde_json::json!([{
            "id":1, "sourceProviderId":1, "alias":"Original release (2020)",
            "paths":["Season 01/S01E01.mkv"],"replacement":"Season 01/Feature - E01.mp4",
            "replacementBytes":9,"wholeRelease":false
        }])
    );
    assert_eq!(retirement_catalog(&db, &root, &view, &source).await, export);
    // A transiently unavailable replacement must withhold permission
    // without discarding evidence. Its identity must still match on return.
    let offline = video.with_extension("tmp");
    fs::rename(&video, &offline).unwrap();
    let held = retirement_catalog(&db, &root, &view, &source).await;
    assert_eq!(held["retirementRevision"], 1);
    assert_eq!(held["retirements"], serde_json::json!([]));
    fs::rename(&offline, &video).unwrap();
    assert_eq!(retirement_catalog(&db, &root, &view, &source).await, export);
    fs::write(&video, b"changed after import").unwrap();
    let changed = retirement_catalog(&db, &root, &view, &source).await;
    assert_eq!(changed["retirementRevision"], 1);
    assert_eq!(changed["retirements"], serde_json::json!([]));
    let proof = retirements::capture(
        &db,
        id,
        root.to_str().unwrap(),
        retirements::Change::Episode(&video),
    )
    .await
    .unwrap();
    fs::remove_file(&video).unwrap();
    proof.commit(&db).await;
    let removed = retirement_catalog(&db, &root, &view, &source).await;
    assert_eq!(removed["retirements"][0]["id"], 2);
    fs::write(&video, b"reappeared").unwrap();
    let restored = retirement_catalog(&db, &root, &view, &source).await;
    assert_eq!(restored["retirements"], serde_json::json!([]));
    fs::remove_file(&video).unwrap();
    assert_eq!(
        retirement_catalog(&db, &root, &view, &source).await,
        restored
    );
}

#[tokio::test]
async fn retirement_rejects_bad_paths_and_linked_inventory_and_invalidates_reassigned_aliases() {
    let (_temp, db, root, view, source, id) = setup().await;
    let folder = "Original release (2020)";
    let release = root.join(folder);
    let file = release.join("Season 01/S01E01.mkv");
    let root_str = root.to_str().unwrap();
    retirement_catalog(&db, &root, &view, &source).await;
    use retirements::Change;
    for bad in [
        Change::Upgrade(std::slice::from_ref(&file), &file),
        Change::Episode(&release.join("Season 01/../Season 01/S01E01.mkv")),
        Change::Episode(&root.join("elsewhere.mkv")),
        Change::Release("Other"),
    ] {
        assert!(retirements::capture(&db, id, root_str, bad).await.is_none());
    }
    let linked = release.join("linked.mkv");
    std::os::unix::fs::symlink(&file, &linked).unwrap();
    assert!(
        retirements::capture(&db, id, root_str, Change::Release(folder))
            .await
            .is_none()
    );
    fs::remove_file(linked).unwrap();
    fs::write(file.with_extension("nfo"), b"sidecar").unwrap();
    fs::write(release.join("Season 01/S01E02.mkv"), b"episode two").unwrap();
    let retired = retirements::capture(&db, id, root_str, Change::Release(folder))
        .await
        .unwrap();
    fs::remove_dir_all(&release).unwrap();
    series::remove(&db, id).await.unwrap();
    retired.commit(&db).await;
    let payload = retirement_catalog(&db, &root, &view, &source).await;
    assert_eq!(
        payload["retirements"],
        serde_json::json!([{
            "id":1,"alias":folder,"sourceProviderId":1,"wholeRelease":true,
            "paths":["Season 01/S01E01.mkv","Season 01/S01E02.mkv"]
        }])
    );
    let new_owner = seed_series(&db, 2, folder).await;
    let reused = retirement_catalog(&db, &root, &view, &source).await;
    assert_eq!(reused["retirementRevision"], 1);
    assert_eq!(reused["retirements"], serde_json::json!([]));
    series::remove(&db, new_owner).await.unwrap();
    assert_eq!(retirement_catalog(&db, &root, &view, &source).await, reused);
}

pub(super) async fn setup() -> (
    tempfile::TempDir,
    SqlitePool,
    PathBuf,
    PathBuf,
    PathBuf,
    i64,
) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("media");
    let view = temp.path().join("view");
    let source = temp.path().join("jellyfin-source");
    fs::create_dir(&root).unwrap();
    std::os::unix::fs::symlink(&root, &source).unwrap();
    let db = in_memory_pool().await;
    let id = seed_series(&db, 1, "Original release (2020)").await;
    let folder = root.join("Original release (2020)/Season 01");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("S01E01.mkv"), b"original media").unwrap();
    (temp, db, root, view, source, id)
}

#[tokio::test]
async fn view_keeps_jellyfin_paths_when_the_physical_release_moves() {
    let (_temp, db, root, view, source, id) = setup().await;
    sync_with_paths(&db, root.clone(), view.clone(), source.clone())
        .await
        .unwrap();
    let alias = view.join("Original release (2020)");
    assert_eq!(
        fs::read(alias.join("Season 01/S01E01.mkv")).unwrap(),
        b"original media"
    );
    fs::create_dir(root.join("Franchise")).unwrap();
    fs::rename(
        root.join("Original release (2020)"),
        root.join("Franchise/Release"),
    )
    .unwrap();
    series::update_folder(&db, id, "Franchise/Release")
        .await
        .unwrap();
    sync_with_paths(&db, root.clone(), view.clone(), source.clone())
        .await
        .unwrap();
    assert_eq!(
        fs::read_link(&alias).unwrap(),
        source.join("Franchise/Release")
    );
    assert_eq!(
        fs::read(alias.join("Season 01/S01E01.mkv")).unwrap(),
        b"original media"
    );
    assert!(!view.join("Franchise").exists());
    let before = fs::metadata(view.join(STATE)).unwrap().modified().unwrap();
    sync_with_paths(&db, root, view.clone(), source)
        .await
        .unwrap();
    assert_eq!(
        fs::metadata(view.join(STATE)).unwrap().modified().unwrap(),
        before
    );
}

#[tokio::test]
async fn view_preserves_kept_files_and_allocates_distinct_future_aliases() {
    let (_temp, db, root, view, source, id) = setup().await;
    fs::create_dir(root.join("Franchise")).unwrap();
    fs::rename(
        root.join("Original release (2020)"),
        root.join("Franchise/Original release (2020)"),
    )
    .unwrap();
    series::update_folder(&db, id, "Franchise/Original release (2020)")
        .await
        .unwrap();
    sync_with_paths(&db, root.clone(), view.clone(), source.clone())
        .await
        .unwrap();
    sqlx::query("DELETE FROM series WHERE id=?")
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    let new_id = seed_series(&db, 2, "Another").await;
    series::update_folder(&db, new_id, "Other/Original release (2020)")
        .await
        .unwrap();
    fs::create_dir_all(root.join("Other/Original release (2020)")).unwrap();
    fs::write(
        root.join("Other/Original release (2020)/S01E01.mkv"),
        b"new media",
    )
    .unwrap();
    sync_with_paths(&db, root.clone(), view.clone(), source.clone())
        .await
        .unwrap();
    let alias: String =
        sqlx::query_scalar("SELECT folder_name FROM series_library_aliases WHERE series_id=?")
            .bind(new_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_ne!(alias, "Original release (2020)");
    assert!(!view.join("Franchise").exists());
    assert_eq!(
        fs::read(view.join("Original release (2020)/Season 01/S01E01.mkv")).unwrap(),
        b"original media"
    );
    assert_eq!(
        fs::read(view.join(&alias).join("S01E01.mkv")).unwrap(),
        b"new media"
    );
    fs::remove_dir_all(root.join("Other/Original release (2020)")).unwrap();
    sync_with_paths(&db, root, view.clone(), source)
        .await
        .unwrap();
    assert!(view.join(&alias).symlink_metadata().is_err());
    assert!(view.join("Original release (2020)").exists());
}

#[tokio::test]
async fn view_refuses_foreign_files_and_changed_links() {
    let (_temp, db, root, view, source, _id) = setup().await;
    sync_with_paths(&db, root.clone(), view.clone(), source.clone())
        .await
        .unwrap();
    let alias = view.join("Original release (2020)");
    fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink("/unrelated", &alias).unwrap();
    assert!(
        sync_with_paths(&db, root.clone(), view.clone(), source.clone())
            .await
            .is_err()
    );
    assert_eq!(fs::read_link(&alias).unwrap(), Path::new("/unrelated"));
    fs::remove_file(&alias).unwrap();
    fs::write(view.join("user-file.txt"), b"keep").unwrap();
    assert!(
        sync_with_paths(&db, root, view.clone(), source)
            .await
            .is_err()
    );
    assert_eq!(fs::read(view.join("user-file.txt")).unwrap(), b"keep");
}

#[tokio::test]
async fn view_does_not_hide_a_release_when_its_source_becomes_invalid() {
    let (_temp, db, root, view, source, _id) = setup().await;
    sync_with_paths(&db, root.clone(), view.clone(), source.clone())
        .await
        .unwrap();
    let alias = view.join("Original release (2020)");
    let expected = fs::read_link(&alias).unwrap();
    fs::rename(
        root.join("Original release (2020)"),
        root.join("kept-original"),
    )
    .unwrap();
    std::os::unix::fs::symlink(
        root.join("kept-original"),
        root.join("Original release (2020)"),
    )
    .unwrap();
    assert!(
        sync_with_paths(&db, root.clone(), view.clone(), source)
            .await
            .is_err()
    );
    assert_eq!(fs::read_link(alias).unwrap(), expected);
    assert_eq!(
        fs::read(root.join("kept-original/Season 01/S01E01.mkv")).unwrap(),
        b"original media"
    );
}

#[tokio::test]
async fn view_recovers_an_interrupted_link_update() {
    let (_temp, db, root, view, source, id) = setup().await;
    sync_with_paths(&db, root.clone(), view.clone(), source.clone())
        .await
        .unwrap();
    fs::create_dir(root.join("Franchise")).unwrap();
    fs::rename(
        root.join("Original release (2020)"),
        root.join("Franchise/Release"),
    )
    .unwrap();
    series::update_folder(&db, id, "Franchise/Release")
        .await
        .unwrap();
    let mut state: State = serde_json::from_slice(&fs::read(view.join(STATE)).unwrap()).unwrap();
    state.pending = Some(Links::from([(
        "Original release (2020)".into(),
        "Franchise/Release".into(),
    )]));
    save(&view, &state).unwrap();
    std::os::unix::fs::symlink(source.join("Franchise/Release"), view.join(TEMP_LINK)).unwrap();
    fs::rename(view.join(TEMP_LINK), view.join("Original release (2020)")).unwrap();
    assert!(
        !sync_with_paths(&db, root, view.clone(), source)
            .await
            .unwrap()
    );
    let final_state: State = serde_json::from_slice(&fs::read(view.join(STATE)).unwrap()).unwrap();
    assert!(final_state.pending.is_none());
    assert_eq!(
        final_state.links["Original release (2020)"],
        "Franchise/Release"
    );
}

#[tokio::test]
async fn view_retains_a_removed_release_inside_its_same_named_franchise_parent() {
    let (_temp, db, root, view, source, id) = setup().await;
    let title = "Original release (2020)";
    fs::rename(root.join(title), root.join("staged-release")).unwrap();
    fs::create_dir(root.join(title)).unwrap();
    fs::rename(root.join("staged-release"), root.join(title).join(title)).unwrap();
    let relative = format!("{title}/{title}");
    series::update_folder(&db, id, &relative).await.unwrap();
    sync_with_paths(&db, root.clone(), view.clone(), source.clone())
        .await
        .unwrap();
    let alias = view.join(title);
    let target = fs::read_link(&alias).unwrap();
    let state_before = fs::read(view.join(STATE)).unwrap();
    let state_modified = fs::metadata(view.join(STATE)).unwrap().modified().unwrap();
    sqlx::query("DELETE FROM series WHERE id=?")
        .bind(id)
        .execute(&db)
        .await
        .unwrap();

    // A failed recycle or explicit keep-files removal leaves this tree.
    // The franchise parent must not displace its retained release alias.
    for _ in 0..2 {
        sync_with_paths(&db, root.clone(), view.clone(), source.clone())
            .await
            .unwrap();
        assert_eq!(fs::read_link(&alias).unwrap(), target);
        assert_eq!(
            fs::read(alias.join("Season 01/S01E01.mkv")).unwrap(),
            b"original media"
        );
        assert_eq!(fs::read(view.join(STATE)).unwrap(), state_before);
        assert_eq!(
            fs::metadata(view.join(STATE)).unwrap().modified().unwrap(),
            state_modified
        );
    }
}

#[tokio::test]
async fn view_rejects_an_unrelated_untracked_folder_with_a_retained_alias_name() {
    let (_temp, db, root, view, source, id) = setup().await;
    let title = "Original release (2020)";
    fs::create_dir(root.join("Different franchise")).unwrap();
    let relative = format!("Different franchise/{title}");
    fs::rename(root.join(title), root.join(&relative)).unwrap();
    series::update_folder(&db, id, &relative).await.unwrap();
    sync_with_paths(&db, root.clone(), view.clone(), source.clone())
        .await
        .unwrap();
    sqlx::query("DELETE FROM series WHERE id=?")
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    fs::create_dir(root.join(title)).unwrap();
    fs::write(root.join(title).join("unrelated.mkv"), b"unrelated media").unwrap();
    let target = fs::read_link(view.join(title)).unwrap();
    let state_before = fs::read(view.join(STATE)).unwrap();

    let error = sync_with_paths(&db, root.clone(), view.clone(), source)
        .await
        .unwrap_err();
    assert!(error.contains("An untracked folder conflicts"), "{error}");
    assert_eq!(fs::read_link(view.join(title)).unwrap(), target);
    assert_eq!(fs::read(view.join(STATE)).unwrap(), state_before);
    assert_eq!(
        fs::read(root.join(relative).join("Season 01/S01E01.mkv")).unwrap(),
        b"original media"
    );
    assert_eq!(
        fs::read(root.join(title).join("unrelated.mkv")).unwrap(),
        b"unrelated media"
    );
}

#[tokio::test]
async fn view_does_not_treat_a_missing_retained_release_as_an_existing_franchise() {
    let (_temp, db, root, view, source, id) = setup().await;
    let title = "Original release (2020)";
    fs::rename(root.join(title), root.join("staged-release")).unwrap();
    fs::create_dir(root.join(title)).unwrap();
    fs::rename(root.join("staged-release"), root.join(title).join(title)).unwrap();
    let relative = format!("{title}/{title}");
    series::update_folder(&db, id, &relative).await.unwrap();
    sync_with_paths(&db, root.clone(), view.clone(), source.clone())
        .await
        .unwrap();
    sqlx::query("DELETE FROM series WHERE id=?")
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    fs::remove_dir_all(root.join(relative)).unwrap();
    fs::write(root.join(title).join("untracked.mkv"), b"remaining media").unwrap();

    sync_with_paths(&db, root, view.clone(), source.clone())
        .await
        .unwrap();
    assert_eq!(fs::read_link(view.join(title)).unwrap(), source.join(title));
    assert_eq!(
        fs::read(view.join(title).join("untracked.mkv")).unwrap(),
        b"remaining media"
    );
}

#[tokio::test]
async fn view_excludes_metadata_only_folders_until_playable_media_appears() {
    let (temp, db, root, view, source, id) = setup().await;
    let title = "Original release (2020)";
    let tracked_relative = "Franchise/Upcoming";
    let tracked_folder = root.join(tracked_relative);
    fs::create_dir_all(tracked_folder.join("Season 01")).unwrap();
    fs::write(tracked_folder.join("tvshow.nfo"), b"<tvshow/>").unwrap();
    fs::write(tracked_folder.join("poster.jpg"), b"artwork").unwrap();
    fs::write(tracked_folder.join("Season 01/S01E01.mkv"), []).unwrap();
    fs::remove_dir_all(root.join(title)).unwrap();
    series::update_folder(&db, id, tracked_relative)
        .await
        .unwrap();
    let passthrough = root.join("Movie");
    fs::create_dir(&passthrough).unwrap();
    fs::write(passthrough.join("movie.nfo"), b"<movie/>").unwrap();
    fs::create_dir(passthrough.join(".ryokan-staging")).unwrap();
    fs::write(passthrough.join(".ryokan-staging/Movie.mkv"), b"staged").unwrap();

    sync_with_paths(&db, root.clone(), view.clone(), source.clone())
        .await
        .unwrap();
    let alias: String =
        sqlx::query_scalar("SELECT folder_name FROM series_library_aliases WHERE series_id=?")
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(view.join(&alias).symlink_metadata().is_err());
    assert!(view.join("Movie").symlink_metadata().is_err());
    assert_eq!(
        fs::read(tracked_folder.join("poster.jpg")).unwrap(),
        b"artwork"
    );
    assert!(tracked_folder.join("Season 01").is_dir());

    let external_season = temp.path().join("other-drive");
    fs::create_dir(&external_season).unwrap();
    fs::write(
        external_season.join("S02E01.STRM"),
        b"https://example.org/video",
    )
    .unwrap();
    std::os::unix::fs::symlink(external_season, tracked_folder.join("Season 02")).unwrap();
    fs::write(passthrough.join("Movie.MKV"), b"movie").unwrap();
    sync_with_paths(&db, root, view.clone(), source.clone())
        .await
        .unwrap();
    assert_eq!(
        fs::read_link(view.join(&alias)).unwrap(),
        source.join(tracked_relative)
    );
    assert_eq!(
        fs::read_link(view.join("Movie")).unwrap(),
        source.join("Movie")
    );
    assert!(!view.join("Franchise").exists());
    let state: State = serde_json::from_slice(&fs::read(view.join(STATE)).unwrap()).unwrap();
    assert_eq!(state.links.len(), 2);
    assert!(state.reserved.is_empty());
}

#[tokio::test]
async fn view_hides_an_emptied_kept_release_and_preserves_its_alias() {
    let (_temp, db, root, view, source, id) = setup().await;
    let title = "Original release (2020)";
    let container = root.join("Franchise");
    fs::create_dir(&container).unwrap();
    let relative = format!("Franchise/{title}");
    let kept = root.join(&relative);
    fs::rename(root.join(title), &kept).unwrap();
    series::update_folder(&db, id, &relative).await.unwrap();
    sync_with_paths(&db, root.clone(), view.clone(), source.clone())
        .await
        .unwrap();
    sqlx::query("DELETE FROM series WHERE id=?")
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    fs::remove_file(kept.join("Season 01/S01E01.mkv")).unwrap();
    fs::write(kept.join("tvshow.nfo"), b"<tvshow/>").unwrap();
    fs::write(
        container.join("Unassigned.mkv"),
        b"retained but outside release",
    )
    .unwrap();

    for expected_change in [true, false] {
        assert_eq!(
            sync_with_paths(&db, root.clone(), view.clone(), source.clone())
                .await
                .unwrap(),
            expected_change
        );
        let state: State = serde_json::from_slice(&fs::read(view.join(STATE)).unwrap()).unwrap();
        assert!(state.links.is_empty());
        assert!(state.pending.is_none());
        assert_eq!(state.reserved[title], relative);
        assert!(view.join(title).symlink_metadata().is_err());
        assert!(view.join("Franchise").symlink_metadata().is_err());
    }

    let new_id = seed_series(&db, 2, "Another").await;
    series::update_folder(&db, new_id, &format!("Other/{title}"))
        .await
        .unwrap();
    fs::write(kept.join("Season 01/S01E02.mkv"), b"returned media").unwrap();
    sync_with_paths(&db, root, view.clone(), source.clone())
        .await
        .unwrap();
    let new_alias: String =
        sqlx::query_scalar("SELECT folder_name FROM series_library_aliases WHERE series_id=?")
            .bind(new_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_ne!(new_alias, title);
    assert_eq!(
        fs::read_link(view.join(title)).unwrap(),
        source.join(&relative)
    );
    assert_eq!(fs::read(kept.join("tvshow.nfo")).unwrap(), b"<tvshow/>");
    let state: State = serde_json::from_slice(&fs::read(view.join(STATE)).unwrap()).unwrap();
    assert_eq!(state.links[title], relative);
    assert!(state.reserved.is_empty());
}

#[tokio::test]
async fn view_keeps_active_links_if_a_bounded_scan_cannot_confirm_a_release_is_empty() {
    let (_temp, db, root, view, source, _id) = setup().await;
    let title = "Original release (2020)";
    sync_with_paths(&db, root.clone(), view.clone(), source.clone())
        .await
        .unwrap();
    let alias = fs::read_link(view.join(title)).unwrap();
    let original = root.join(title).join("Season 01/S01E01.mkv");
    let mut deep = root.join(title);
    for _ in 0..=RELEASE_SCAN_DEPTH {
        deep.push("subfolder");
    }
    fs::create_dir_all(&deep).unwrap();
    fs::rename(original, deep.join("S01E01.mkv")).unwrap();

    let sibling = "Ready sibling";
    fs::create_dir(root.join(sibling)).unwrap();
    fs::write(root.join(sibling).join("S01E01.mkv"), b"sibling media").unwrap();
    let uncertain = "Uncertain new release";
    fs::create_dir(root.join(uncertain)).unwrap();
    std::os::unix::fs::symlink(
        root.join("No such season"),
        root.join(uncertain).join("Season 01"),
    )
    .unwrap();

    for expected_change in [true, false] {
        assert_eq!(
            sync_with_paths(&db, root.clone(), view.clone(), source.clone())
                .await
                .unwrap(),
            expected_change
        );
        assert_eq!(fs::read_link(view.join(title)).unwrap(), alias);
        assert_eq!(
            fs::read_link(view.join(sibling)).unwrap(),
            source.join(sibling)
        );
        assert!(view.join(uncertain).symlink_metadata().is_err());
        let state: State = serde_json::from_slice(&fs::read(view.join(STATE)).unwrap()).unwrap();
        assert_eq!(state.links.len(), 2);
        assert!(state.pending.is_none());
    }
    assert_eq!(
        fs::read(deep.join("S01E01.mkv")).unwrap(),
        b"original media"
    );
}
