#![cfg(unix)]
use super::fixture::new_fixture;
use crate::services::download_client::DownloadClient;
use serde_json::{Value, json};
use std::path::Path;
use wiremock::{
    Mock, ResponseTemplate,
    matchers::{method, path, query_param},
};

fn stopped(root: &Path) -> Value {
    json!({
        "hash":"b".repeat(40),"name":"Other episode","category":"another-app",
        "state":"stoppedDL","content_path":"","save_path":root,"download_path":root,
        "size":0,"total_size":-1,"completed":0,"progress":0.0,
        "downloaded":0,"downloaded_session":0
    })
}

async fn check(source: &Path, job: Value, files: Value) -> Result<(), String> {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .and(|r: &wiremock::Request| r.url.query().is_none())
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([job])))
        .expect(1..=2)
        .mount(&server)
        .await;
    if !files.is_null() {
        Mock::given(method("GET"))
            .and(path("/api/v2/torrents/files"))
            .and(query_param("hash", job["hash"].as_str().unwrap()))
            .respond_with(ResponseTemplate::new(200).set_body_json(files))
            .mount(&server)
            .await;
    }
    let result = client
        .check_retired_torrent(source.to_str().unwrap(), "", &"a".repeat(40))
        .await;
    for req in server.received_requests().await.unwrap() {
        assert!(req.method.as_str() == "GET" || req.url.path() == "/api/v2/auth/login");
    }
    result
}

#[tokio::test]
async fn retired_torrent_reappearance_during_inventory_holds_the_file() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let source = root.join("episode.mkv");
    std::fs::write(&source, b"retired").unwrap();
    let (server, client) = new_fixture().await;
    let mut returning = stopped(&root);
    returning["hash"] = json!("a".repeat(40));
    for jobs in [json!([]), json!([returning])] {
        Mock::given(method("GET"))
            .and(path("/api/v2/torrents/info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(jobs))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
    }
    let err = client
        .check_retired_torrent(source.to_str().unwrap(), "", &"a".repeat(40))
        .await
        .unwrap_err();
    assert!(err.contains("changed"));
}

#[tokio::test]
async fn retired_torrent_distinguishes_unrelated_empty_stops_from_missing_inventory() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let source = root.join("episode.mkv");
    std::fs::write(&source, b"retired").unwrap();
    let empty = stopped(&root);
    check(&source, empty.clone(), json!([])).await.unwrap();
    // A vanished job or failed /files call is never an empty manifest.
    assert!(check(&source, empty.clone(), Value::Null).await.is_err());
    for (field, change) in [
        ("hash", json!("A".repeat(40))),
        ("infohash_v1", json!("a".repeat(40))),
        ("name", json!("episode.mkv")),
        ("content_path", json!(source)),
        ("state", json!("metaDL")),
        ("total_size", json!(12)),
        ("downloaded", json!(1)),
        ("downloaded_session", json!(2)),
        ("completed", json!(3)),
    ] {
        let mut job = empty.clone();
        job[field] = change;
        assert!(check(&source, job, json!([])).await.is_err(), "{field}");
    }
}

#[tokio::test]
async fn retired_torrent_protects_active_and_stopped_paths_including_skipped_files() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let source = root.join("episode.mkv");
    std::fs::write(&source, b"retired").unwrap();
    let alias = root.join("alias");
    std::os::unix::fs::symlink(&source, &alias).unwrap();
    let mut job = stopped(&root);
    job["total_size"] = json!(7);
    job["content_path"] = json!(root.join("other.mkv"));
    for state in ["downloading", "stoppedUP", "stoppedDL"] {
        job["state"] = json!(state);
        for (name, size, allowed) in [
            ("other.mkv", 7, true),
            ("episode.mkv", 7, false),
            ("alias", 7, false),
            ("other.mkv", 6, false),
            ("../other.mkv", 7, false),
        ] {
            let files = json!([{"index":0,"name":name,"size":size,"priority":0}]);
            assert_eq!(
                check(&source, job.clone(), files).await.is_ok(),
                allowed,
                "{state} {name} {size}"
            );
        }
    }
}

#[tokio::test]
async fn retired_torrent_protects_a_file_visible_below_another_save_directory() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let root = base.join("retired");
    let other = base.join("foreign");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&other).unwrap();
    let source = root.join("episode.mkv");
    std::fs::write(&source, b"retired").unwrap();
    std::os::unix::fs::symlink(&root, other.join("view")).unwrap();
    let mut job = stopped(&other);
    job["total_size"] = json!(7);
    job["content_path"] = json!(other.join("another.mkv"));
    let files = json!([{"index":0,"name":"view/episode.mkv","size":7}]);
    assert!(check(&source, job, files).await.is_err());
}
