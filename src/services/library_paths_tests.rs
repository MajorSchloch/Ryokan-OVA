use super::*;
use crate::{
    handlers::library::cleanup::cleanup_series_files,
    models::{monitoring::MonitorMode, release_follows, series},
    test_support::{build_test_app_state, in_memory_pool, seed_series},
};

#[test]
fn installed_names_keep_bounded_positive_and_negative_entries() {
    let mut names = LibraryNames::default();
    let span = parse_library_episode_span("season - e08-e09 - 10 years later.mkv");
    assert_eq!(span.map(|s| (s.first, s.last)), Some((8, 9)));
    names.insert("first", span);
    names.insert("first", span);
    for n in 1..LibraryNames::LIMIT {
        names.insert(&n.to_string(), None);
    }
    assert_eq!(names.spans["first"], span);
    names.insert("last", None);
    assert!(!names.spans.contains_key("first"));
    assert_eq!(names.spans.get("last"), Some(&None));
    assert_eq!(names.spans.len(), LibraryNames::LIMIT);
    assert_eq!(names.order.len(), LibraryNames::LIMIT);
}

#[tokio::test]
async fn cached_basename_does_not_freeze_file_size_or_specials_location() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_str().unwrap();
    let folder = temp.path().join("Show");
    let name = "Show - S01E01.mkv";
    std::fs::create_dir_all(folder.join("Specials")).unwrap();
    let file = folder.join(name);
    std::fs::write(&file, b"old").unwrap();
    let first = scan_series_folder_checked(root, "Show").await.unwrap();
    assert_eq!(first[0].size_bytes, 3);
    std::fs::write(&file, b"new version").unwrap();
    let next = scan_series_folder_checked(root, "Show").await.unwrap();
    assert_eq!(next[0].size_bytes, 11);
    std::fs::rename(file, folder.join("Specials").join(name)).unwrap();
    assert!(
        scan_series_folder_checked(root, "Show")
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn installed_episode_marker_takes_precedence_over_numeric_episode_titles() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_str().unwrap();
    let folder = "Example/Example Season";
    let season = temp.path().join(folder).join("Season 01");
    std::fs::create_dir_all(&season).unwrap();
    let episodes = [
        ("Example Season - E07 - 3 on Three [1080p WEB-DL].mkv", 7, 7),
        ("Example Season - E08-E09 - 10 Years Later.mkv", 8, 9),
        ("Example Season - E10 - 3.5 Days Later.mkv", 10, 10),
        ("Example Season - S01E11 - 3 on Three.mkv", 11, 11),
        ("Example Season - 12 - E01 - Reunion.mkv", 12, 12),
        ("Example Season - E019 - S01E13 - Reunion.mkv", 13, 13),
    ];
    for (name, _, _) in episodes {
        std::fs::write(season.join(name), b"fixture").unwrap();
    }
    std::fs::write(season.join("Example Season - S00E01.mkv"), b"special").unwrap();
    std::fs::write(season.join("Example Season - S01E02.5.mkv"), b"recap").unwrap();
    std::fs::write(
        season.join("Example Season - E020 - S01E14.5.mkv"),
        b"recap",
    )
    .unwrap();
    std::fs::write(season.join("Example Season - E03 - NCOP 01.mkv"), b"extra").unwrap();

    let checked = scan_series_folder_checked(root, folder).await.unwrap();
    let (files, specials) = scan_series_folder_split(root, folder);
    assert_eq!(specials.len(), 1);
    assert_eq!(specials[0].season_number, Some(0));
    for files in [checked, files] {
        assert_eq!(files.len(), episodes.len());
        for (name, first, last) in episodes {
            let file = files
                .iter()
                .find(|file| file.filename.ends_with(name))
                .unwrap();
            assert_eq!(
                (file.episode_number, file.episode_last),
                (first, last),
                "{name}"
            );
        }
    }
    assert_eq!(
        library_slots(root.into(), vec![folder.into()]).await[folder],
        (7..=13).collect()
    );
}

#[tokio::test]
async fn movie_scan_reads_canonical_and_legacy_names_without_guessing_an_edition() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_str().unwrap();
    let folder = LibraryFolder {
        name: "Franchise/Film".into(),
        movie: Some(MovieIdentity {
            anilist_id: 1234,
            titles: vec!["Film 3.33 - 13".into()],
            year: Some(2022),
        }),
    };
    let season = temp.path().join(&folder.name).join("Season 01");
    std::fs::create_dir_all(&season).unwrap();
    let canonical = season.join("Film 3.33 - 13 (2022).mkv");
    let legacy = season.join("Film - S01E01.mkv");
    std::fs::write(&canonical, b"example").unwrap();
    std::fs::write(&legacy, b"legacy").unwrap();
    let files = scan_series_folder_checked(root, folder.clone())
        .await
        .unwrap();
    assert_eq!(
        files.iter().map(|f| f.episode_number).collect::<Vec<_>>(),
        [1, 1]
    );
    assert_eq!(
        library_slots(root.into(), vec![folder.clone()]).await[&folder.name],
        HashSet::from([1])
    );

    // A provider update changed both title and year. The movie episode
    // NFO retains the exact older path's identity for this release.
    let entry = nfo::EpisodeNfoEntry {
        episode: 1,
        title: String::new(),
        aired: String::new(),
    };
    let sidecar = canonical.with_extension("nfo");
    nfo::write_movie_episode_nfo(&sidecar, "Film", &entry, None, 1234)
        .await
        .unwrap();
    let xml = std::fs::read_to_string(&sidecar).unwrap();
    assert!(
        xml.contains("<episodedetails>")
            && xml.contains("<season>1</season>")
            && xml.contains("<episode>1</episode>")
    );
    let mut renamed = folder.clone();
    renamed.movie.as_mut().unwrap().titles = vec!["New Film Title".into()];
    renamed.movie.as_mut().unwrap().year = Some(2023);
    std::fs::remove_file(&legacy).unwrap();
    let files = scan_series_folder(root, renamed.clone()).await;
    assert_eq!(files.len(), 1);
    assert!(files[0].holds(1));

    std::fs::write(season.join("Unrecognized edition.mkv"), b"do not retire").unwrap();
    assert!(
        scan_series_folder_checked(root, renamed.clone())
            .await
            .is_err()
    );
    assert!(library_slots(root.into(), vec![renamed]).await.is_empty());
}

#[test]
fn library_paths_keep_components_and_refuse_traversal() {
    for path in [
        "Show",
        "Monogatari/Bakemonogatari",
        "Legacy_Name/Release_Name",
    ] {
        assert!(usable_library_path(path), "{path}");
        assert!(valid_link_folder(path), "{path}");
    }
    for path in [
        "",
        ".",
        "..",
        "/Show",
        "Show/",
        "Show//Arc",
        "Show/../Arc",
        "Show/./Arc",
        "Show/Arc/Season 01",
        "Show\\Arc",
        "Show/..",
        " Show/Arc",
        "Show/Arc\0",
    ] {
        assert!(!usable_library_path(path), "{path:?}");
        assert!(!valid_link_folder(path), "{path:?}");
    }
    assert!(!usable_library_path(&format!("Show/{}", "a".repeat(256))));
    assert!(library_paths_overlap(
        "Monogatari",
        "monogatari/Bakemonogatari"
    ));
    assert!(!library_paths_overlap(
        "Monogatari/Bakemonogatari",
        "Monogatari/Nisemonogatari"
    ));
    assert!(!library_paths_overlap("Show", "Showcase/Arc"));
}

#[test]
fn a_nested_release_cannot_follow_a_linked_franchise_parent() {
    let root = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    std::fs::create_dir(other.path().join("Release")).unwrap();
    std::fs::write(other.path().join("Release/S01E01.mkv"), b"outside bytes").unwrap();
    std::os::unix::fs::symlink(other.path(), root.path().join("Linked")).unwrap();
    assert!(!valid_library_location(root.path(), "Linked/Release"));
    assert!(
        scan_series_folder_split(root.path().to_str().unwrap(), "Linked/Release")
            .0
            .is_empty()
    );
    assert_eq!(
        std::fs::read(other.path().join("Release/S01E01.mkv")).unwrap(),
        b"outside bytes"
    );
}

#[tokio::test]
async fn nested_scans_keep_release_and_special_episode_boundaries() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for (relative, file) in [
        ("Monogatari/Bakemonogatari/Season 01", "Bake - S01E01.mkv"),
        ("Monogatari/Bakemonogatari/Specials", "Bake - S00E01.mkv"),
        ("Monogatari/Nisemonogatari/Season 01", "Nise - S01E02.mkv"),
    ] {
        let dir = root.join(relative);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(file), b"untouched media").unwrap();
    }
    let root = root.to_str().unwrap();
    let (episodes, specials) = scan_series_folder_split(root, "Monogatari/Bakemonogatari");
    assert_eq!(episodes.len(), 1);
    assert_eq!(episodes[0].episode_number, 1);
    assert_eq!(specials.len(), 1);
    assert_eq!(
        scan_series_folder_checked(root, "Monogatari/Bakemonogatari")
            .await
            .unwrap()
            .len(),
        1
    );
    let slots = library_slots(
        root.into(),
        vec![
            "Monogatari/Bakemonogatari".into(),
            "Monogatari/Nisemonogatari".into(),
        ],
    )
    .await;
    assert_eq!(slots["Monogatari/Bakemonogatari"], HashSet::from([1]));
    assert_eq!(slots["Monogatari/Nisemonogatari"], HashSet::from([2]));
}

#[tokio::test]
async fn future_follow_releases_use_the_saved_franchise_folder() {
    let db = in_memory_pool().await;
    seed_series(&db, 1, "Existing release").await;
    release_follows::start(&db, 1, "Monogatari", true, false, false)
        .await
        .unwrap();
    sqlx::query("UPDATE release_follows SET library_folder='Monogatari',revision=1")
        .execute(&db)
        .await
        .unwrap();
    let follow = release_follows::list(&db).await.unwrap().pop().unwrap();
    let entry = serde_json::from_value(serde_json::json!({
        "id":2, "title_romaji":"Next Arc", "title_english":"Next Arc", "title_native":"", "cover_url":"",
        "format":"TV", "status":"NOT_YET_RELEASED", "status_display":"Not yet released",
        "relation_type":"SEQUEL", "media_type":"ANIME", "episodes":12,
    })).unwrap();
    assert!(release_follows::accept(&db, &follow, &entry).await.unwrap());
    let added = series::get_by_anilist_id(&db, 2).await.unwrap().unwrap();
    assert_eq!(added.folder_name, "Monogatari/Next Arc");
    assert!(!added.allow_upgrades);
    assert_eq!(added.monitor_mode, MonitorMode::All.as_str());
    assert!(!release_follows::accept(&db, &follow, &entry).await.unwrap());
    assert_eq!(
        series::get_by_anilist_id(&db, 2)
            .await
            .unwrap()
            .unwrap()
            .folder_name,
        added.folder_name
    );
}

#[tokio::test]
async fn folder_ownership_protects_franchise_parents_but_allows_siblings() {
    let db = in_memory_pool().await;
    let bake = seed_series(&db, 1, "Bake").await;
    let nise = seed_series(&db, 2, "Nise").await;
    series::update_folder(&db, bake, "Monogatari/Bakemonogatari")
        .await
        .unwrap();
    series::update_folder(&db, nise, "Monogatari/Nisemonogatari")
        .await
        .unwrap();
    assert!(
        series::other_series_in_folder(&db, bake, "Monogatari")
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        series::other_series_in_folder(&db, bake, "Monogatari/Bakemonogatari")
            .await
            .unwrap()
            .is_none()
    );
    let unique = series::unique_series_folder(&db, "Monogatari".into(), Some(2026), None)
        .await
        .unwrap();
    assert_ne!(unique, "Monogatari");
    let parent_owner = seed_series(&db, 3, "Other").await;
    series::update_folder(&db, parent_owner, "Monogatari")
        .await
        .unwrap();
    assert!(
        series::unique_series_folder(&db, "Monogatari/New Arc".into(), None, None)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn deleting_one_nested_release_keeps_its_sibling_and_parent() {
    let db = in_memory_pool().await;
    let bake = seed_series(&db, 1, "Bake").await;
    let nise = seed_series(&db, 2, "Nise").await;
    series::update_folder(&db, bake, "Monogatari/Bakemonogatari")
        .await
        .unwrap();
    series::update_folder(&db, nise, "Monogatari/Nisemonogatari")
        .await
        .unwrap();
    let temp = tempfile::tempdir().unwrap();
    for name in ["Bakemonogatari", "Nisemonogatari"] {
        let dir = temp.path().join("Monogatari").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("S01E01.mkv"), b"keep media").unwrap();
    }
    let state = build_test_app_state(db, None);
    let report = cleanup_series_files(
        &state,
        bake,
        "Monogatari/Bakemonogatari",
        "Bake",
        Some(temp.path().to_str().unwrap()),
        "",
    )
    .await
    .unwrap();
    assert_eq!(report.folder_status, "removed");
    assert!(!temp.path().join("Monogatari/Bakemonogatari").exists());
    assert_eq!(
        std::fs::read(temp.path().join("Monogatari/Nisemonogatari/S01E01.mkv")).unwrap(),
        b"keep media"
    );
    let report = cleanup_series_files(
        &state,
        bake,
        "Monogatari",
        "Bake",
        Some(temp.path().to_str().unwrap()),
        "",
    )
    .await
    .unwrap();
    assert_eq!(report.folder_status, "shared");
    assert!(
        temp.path()
            .join("Monogatari/Nisemonogatari/S01E01.mkv")
            .exists()
    );
}
