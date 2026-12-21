use super::*;
use std::path::Path;

fn failed_job(root: &Path) -> Value {
    json!({
        "NZBID": 41, "Kind":"NZB", "NZBName":"Episode", "Category":"ryokan",
        "DestDir":root.join("Episode.#7815"), "FinalDir":"", "DupeKey":cleanup_key(),
        "Status":"FAILURE/HEALTH", "DeleteStatus":"HEALTH", "MarkStatus":"NONE",
        "MoveStatus":"NONE", "ScriptStatus":"NONE", "UnpackStatus":"NONE",
        "UrlStatus":"SUCCESS", "ParStatus":"NONE", "HistoryTime":1700000000,
        "Health":850, "CriticalHealth":900, "FailedArticles":42, "FileCount":12,
        "FileSizeMB":800, "RemainingFileCount":10
    })
}

async fn check(
    root: &Path,
    queue: Vec<Value>,
    history: Vec<Value>,
) -> Result<crate::services::download_client::nzbget::FailedIntermediate, String> {
    let server = MockServer::start().await;
    mock_rpc(
        &server,
        "config",
        json!([]),
        json!([
            {"Name":"MainDir","Value":root.parent().unwrap()},
            {"Name":"DestDir","Value":"${MainDir}/finished"},
            {"Name":"InterDir","Value":"${MainDir}/intermediate"}
        ]),
    )
    .await;
    mock_rpc(&server, "history", json!([true]), json!(history)).await;
    mock_rpc(&server, "listgroups", json!([0]), json!(queue)).await;
    let result = NzbgetClient::new(1, &server.uri(), "", "", "ryokan", "")
        .failed_intermediate(&cleanup_key(), root)
        .await;
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
    result
}

fn directory() -> (tempfile::TempDir, std::path::PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap().join("intermediate");
    std::fs::create_dir_all(root.join("Episode.#7815")).unwrap();
    (temp, root)
}

#[cfg(unix)]
#[tokio::test]
async fn verifies_actual_nzbid_independent_of_directory_suffix_without_editing_history() {
    let (_temp, root) = directory();
    let mut job = failed_job(&root);
    let tombstone = json!({"Kind":"DUP","NZBID":42,"Status":"SUCCESS/HIDDEN"});
    let receipt = check(&root, vec![], vec![job.clone(), tombstone])
        .await
        .unwrap();
    assert_eq!(receipt.nzb_id, 41);
    assert_eq!(receipt.history_time, 1700000000);
    assert_eq!(Path::new(&receipt.dest_dir), root.join("Episode.#7815"));
    job["Status"] = json!("FAILURE/PAR");
    job["ParStatus"] = json!("FAILURE");
    job["DeleteStatus"] = json!("NONE");
    check(&root, vec![], vec![job]).await.unwrap();
}

#[tokio::test]
async fn rejects_incomplete_or_conflicting_terminal_evidence() {
    let (_temp, root) = directory();
    for (field, value) in [
        ("NZBID", json!(0)),
        ("Kind", json!("URL")),
        ("Category", json!("foreign")),
        ("DupeKey", json!("")),
        ("DupeStatus", json!("DUPE")),
        ("Status", json!("WARNING/REPAIRABLE")),
        ("Status", json!("DELETED/COPY")),
        ("Status", json!("FAILURE/UNPACK")),
        ("Status", json!("FAILURE/PAR")),
        ("DeleteStatus", json!("MANUAL")),
        ("ParStatus", json!("REPAIR_POSSIBLE")),
        ("MarkStatus", json!("GOOD")),
        ("MoveStatus", json!("SUCCESS")),
        ("ScriptStatus", json!("FAILURE")),
        ("UnpackStatus", json!("PASSWORD")),
        ("UrlStatus", json!("FAILURE")),
        ("Health", json!(900)),
        ("Health", Value::Null),
        ("HistoryTime", json!(0)),
        ("FailedArticles", json!(0)),
        ("FinalDir", json!(root.join("Episode.#7815"))),
        ("FinalDir", Value::Null),
        ("DestDir", json!(root.join("Episode"))),
        ("DestDir", json!(root.join("other/Episode.#7815"))),
        ("DestDir", json!(root.join("../Episode.#7815"))),
        ("DestDir", json!(root.join("Unexpected.#7815"))),
    ] {
        let mut job = failed_job(&root);
        job[field] = value;
        assert!(check(&root, vec![], vec![job]).await.is_err(), "{field}");
    }
}

#[tokio::test]
async fn rejects_retries_reused_ids_and_foreign_paths_in_the_full_native_inventory() {
    let (_temp, root) = directory();
    let owned = failed_job(&root);
    for (field, value) in [
        ("NZBID", json!(41)),
        ("DupeKey", json!(cleanup_key())),
        (
            "DupeKey",
            json!(format!("nzbget-1-{}{}", "a".repeat(64), "b".repeat(32))),
        ),
        ("NZBName", json!("Episode")),
        ("DestDir", json!(root)),
        ("DestDir", json!(root.join("Episode.#7815"))),
        ("FinalDir", json!(root.join("Episode.#7815/cache"))),
        ("DestDir", json!("")),
    ] {
        let mut foreign = json!({"NZBID":42,"NZBName":"Foreign","Kind":"NZB","Category":"other","DestDir":root.join("Foreign.#42")});
        foreign[field] = value;
        assert!(
            check(&root, vec![foreign.clone()], vec![owned.clone()])
                .await
                .is_err(),
            "{field}"
        );
        assert!(
            check(&root, vec![], vec![owned.clone(), foreign])
                .await
                .is_err(),
            "{field}"
        );
    }
}

#[tokio::test]
async fn refuses_a_completed_root_and_ambiguous_interdir_before_reading_jobs() {
    let (_temp, root) = directory();
    for settings in [
        json!([{"Name":"DestDir","Value":root},{"Name":"InterDir","Value":root}]),
        json!([{"Name":"DestDir","Value":"/other"},{"Name":"InterDir","Value":root},{"Name":"InterDir","Value":root}]),
        json!([{"Name":"DestDir","Value":"/other"},{"Name":"InterDir","Value":"/intermediate"}]),
        json!([{"Name":"DestDir","Value":"/other"},{"Name":"InterDir","Value":"${MainDir}/intermediate"}]),
    ] {
        let server = MockServer::start().await;
        mock_rpc(&server, "config", json!([]), settings).await;
        let client = NzbgetClient::new(1, &server.uri(), "", "", "ryokan", "");
        assert!(
            client
                .failed_intermediate(&cleanup_key(), &root)
                .await
                .is_err()
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}
