use super::*;
use crate::models::{
    library_activity::{self, Event},
    media_probe_cache,
};
use crate::services::{media_info::FileIdentity, media_requirements::Policy};
use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};
use serde_json::json;
use std::fs;

fn episode(id: &str, path: &str, sid: i64, time: i64) -> RecycleEntry {
    RecycleEntry {
        entry_id: id.into(),
        date: "2026-01-01".into(),
        dir: PathBuf::new(),
        manifest: recycle::RecycleManifest {
            kind: RecycleKind::Episode,
            series_id: Some(sid),
            series_title: "Example".into(),
            original_path: path.into(),
            reason: String::new(),
            recycled_at: time,
            size_bytes: 100,
            files: vec![],
        },
    }
}

#[tokio::test]
async fn fallback_requires_unique_exact_prior_path_and_contemporaneous_release() {
    let db = in_memory_pool().await;
    let sid = seed_series(&db, 555, "Example").await;
    let mut event = Event::new("one", "Upgraded", Some(sid), "Example", "after checks");
    event.detail = json!({"previous_files":["/a/E01.mkv","/a/E02.mkv","/a/E03.mkv"]}).to_string();
    library_activity::append(&db, event).await;
    let mut manual = Event::new("two", "Replaced", Some(sid), "Example", "manual");
    manual.detail = r#"Episodes 5–5 · /a/New.mkv · Previous files: ["/a/E05.mkv"]"#.into();
    library_activity::append(&db, manual).await;
    let t: i64 = sqlx::query_scalar(
        "SELECT unixepoch(occurred_at) FROM library_activity WHERE operation_key='one'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    let mut entries = vec![
        episode("recent", "/a/E01.mkv", sid, t - 360),
        episode("older", "/a/E01.mkv", sid, t - 3600),
        episode("foreign", "/a/E01.mkv", sid + 1, t),
        episode("same_name", "/b/E01.mkv", sid, t),
        episode("ambiguous", "/a/E02.mkv", sid, t),
        episode("other", "/a/E02.mkv", sid, t - 10),
        episode("later", "/a/E03.mkv", sid, t + 1),
        episode("manual", "/a/E05.mkv", sid, t),
    ];
    let h = history::load(&db, &entries).await;
    assert!(h["manual"].inferred && h["manual"].reason.contains("manual import"));
    assert!(h["recent"].inferred && h["recent"].reason.contains("upgrade"));
    for k in [
        "older",
        "foreign",
        "same_name",
        "ambiguous",
        "other",
        "later",
    ] {
        assert!(h[k].reason.is_empty(), "{k}");
    }
    let mut second = Event::new("three", "Upgraded", Some(sid), "Example", "second");
    second.detail = json!({"previous_files":["/a/E01.mkv"]}).to_string();
    library_activity::append(&db, second).await;
    entries.last_mut().unwrap().manifest.reason = "Explicit reason".into();
    let h = history::load(&db, &entries).await;
    assert!(h["recent"].reason.is_empty());
    assert_eq!(h["manual"].reason, "Explicit reason");
    assert!(!h["manual"].inferred);
}

fn settings() -> config::Config {
    config::Config {
        media_requirements_enabled: true,
        minimum_resolution: "720".into(),
        target_resolution: "1080".into(),
        required_audio_languages: "ja".into(),
        required_subtitle_languages: "en".into(),
        minimum_subtitle_check: true,
        ..Default::default()
    }
}

fn streams() -> String {
    json!({"format":{"duration":"1440"},"streams":[
    {"index":0,"codec_type":"video","codec_name":"hevc","width":1920,"height":1080},
    {"index":1,"codec_type":"audio","codec_name":"aac","channels":2,"tags":{"language":"jpn"}},
    {"index":2,"codec_type":"subtitle","codec_name":"ass","tags":{"language":"eng","title":"Full dialogue"}}
 ]}).to_string()
}

#[tokio::test]
async fn list_uses_identified_facts_and_checks_the_whole_release_without_probing() {
    let db = in_memory_pool().await;
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("bin");
    let root = tmp.path().join("media");
    let series = root.join("Example");
    let dir = series.join("Season 01");
    fs::create_dir_all(&dir).unwrap();
    let sid = seed_series(&db, 1234, "Example").await;
    let old = dir.join("Example - E06.mkv");
    fs::write(&old, b"original").unwrap();
    let cfg = config::Config {
        media_root: root.display().to_string(),
        recycle_bin_path: bin.display().to_string(),
        ..settings()
    };
    config::save_config(&db, &cfg).await.unwrap();
    recycle::recycle(
        &db,
        bin.to_str().unwrap(),
        RecycleKind::Episode,
        Some(sid),
        "Example",
        &old,
    )
    .await
    .unwrap();
    let state = build_test_app_state(db.clone(), None);
    let show = || page(State(state.clone()), Query(RecycleQuery::default()));
    let current = dir.join("Example - E06 - 1080p.mkv");
    fs::write(&current, b"installed").unwrap();
    let row = show().await.0;
    assert!(
        row.contains("Copy found") && row.contains("Example · E06") && !row.contains("Target met")
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM media_probe_cache")
            .fetch_one(&db)
            .await
            .unwrap(),
        0
    );
    let cache = |p: &std::path::Path| {
        FileIdentity::from_metadata(&p.metadata().unwrap())
            .unwrap()
            .cache_key()
    };
    media_probe_cache::upsert_identified(
        &db,
        current.to_str().unwrap(),
        &cache(&current),
        9,
        &streams(),
    )
    .await;
    assert!(show().await.0.contains("Target met"));
    let other = series.join("Season 02");
    fs::create_dir(&other).unwrap();
    let second = other.join("Example - E06.mkv");
    fs::write(&second, b"another season").unwrap();
    assert!(show().await.0.contains("No confirmed copy"));
    fs::write(&current, b"different file").unwrap();
    fs::remove_file(&second).unwrap();
    assert!(show().await.0.contains("Copy found"));
    fs::rename(&current, &second).unwrap();
    assert!(show().await.0.contains("No confirmed copy"));
    let filtered = page(
        State(state),
        Query(RecycleQuery {
            q: "Different".into(),
            ..Default::default()
        }),
    )
    .await
    .0;
    assert!(filtered.contains("Nothing matches") && !filtered.contains("id=\"recycle-empty-btn\""));
    let removed = episode("gone", old.to_str().unwrap(), sid + 1, 0);
    let snapshot = library::lookup(&db, &cfg, &[removed]).await;
    assert!(snapshot["gone"].policy.is_none() && snapshot["gone"].path.is_err());
}

#[test]
fn language_uncertainty_advanced_settings_and_edition_warnings_are_distinct() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let id = FileIdentity::from_metadata(&tmp.as_file().metadata().unwrap()).unwrap();
    let mut p = Policy::from_config(&settings());
    let mut info = media_info::parse_probe_json(&streams(), id, true).unwrap();
    let check = |p: &Policy, i: &media_info::MediaInfo| Assessment::new(Some(p), Some(i)).check;
    assert!(check(&p, &info) == Check::Target);
    let mut shorter = info.clone();
    shorter.duration_seconds = Some(719.0);
    assert!(assessment::guidance(Some(&info), Some(&shorter), Some(&p)).contains("different cuts"));
    p.target_audio_languages = vec!["en".into()];
    assert!(check(&p, &info) == Check::Minimum);
    info.audio[0].language = None;
    assert!(check(&p, &info) == Check::Unknown);
    info.audio[0].language = Some("ja".into());
    info.subtitles[0].signs_only = true;
    assert!(check(&p, &info) == Check::Fails);
    p.enabled = false;
    assert!(check(&p, &info) == Check::Unknown);
    assert!(assessment::requirements(&p).contains("English"));
    p.required_languages.clear();
    assert!(check(&p, &info) == Check::Off);
    p.enabled = true;
    let mut secondary = info.video[0].clone();
    secondary.width = Some(854);
    secondary.height = Some(480);
    secondary.default = true;
    info.video.push(secondary);
    assert!(check(&p, &info) == Check::Fails);
    assert_eq!(
        crate::handlers::edition_review::FileFacts::from_info(&info).quality,
        "854 × 480"
    );
}

#[test]
fn highlights_languages_listed_only_in_the_recycled_copy() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let id = FileIdentity::from_metadata(&tmp.as_file().metadata().unwrap()).unwrap();
    let p = Policy::from_config(&settings());
    let current = media_info::parse_probe_json(&streams(), id, true).unwrap();
    let mut old = current.clone();
    let mut audio = old.audio[0].clone();
    audio.language = Some("de".into());
    old.audio.push(audio);
    let mut sub = old.subtitles[0].clone();
    sub.language = Some("fr".into());
    old.subtitles.push(sub);
    let hint = |a: &media_info::MediaInfo| assessment::guidance(Some(a), Some(&current), Some(&p));
    assert!(hint(&old).contains("German audio and French subtitles"));
    old.audio[1].commentary = true;
    old.subtitles[1].forced = true;
    assert!(!hint(&old).contains("Only the recycled copy"));
}
