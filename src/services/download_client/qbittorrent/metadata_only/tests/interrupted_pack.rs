use super::*;

const TORRENT: &str = "d4:infod5:filesld6:lengthi5e4:pathl7:E01.mkveed6:lengthi6e4:pathl7:E02.mkveee4:name4:Pack12:piece lengthi16384e6:pieces20:12345678901234567890ee";

fn files() -> serde_json::Value {
    json!([
        {"index":0,"name":"Pack/E01.mkv","size":5,"progress":0.0,"priority":1},
        {"index":1,"name":"Pack/E02.mkv","size":6,"progress":0.0,"priority":1}
    ])
}

#[test]
fn populated_recovery_requires_exact_native_manifest_and_normal_priorities() {
    let hash = crate::services::torrent_file::torrent_info_hash(TORRENT.as_bytes()).unwrap();
    let matches = |value| {
        matches_publisher(
            &serde_json::from_value::<Vec<QbitRawFile>>(value).unwrap(),
            TORRENT.as_bytes(),
            &hash,
        )
    };
    assert!(matches(files()));
    let mut truncated = files();
    truncated.as_array_mut().unwrap().pop();
    assert!(!matches(truncated));
    for (field, value) in [
        ("index", json!(1)),
        ("name", json!("Other/E01.mkv")),
        ("size", json!(6)),
        ("progress", json!(0.1)),
        ("priority", json!(6)),
        ("priority", json!(0)),
        ("priority", json!(null)),
    ] {
        let mut edited = files();
        edited[0][field] = value;
        assert!(!matches(edited), "{field}");
    }
}

#[rstest::rstest]
#[case::untouched(false)]
#[case::edited_during_publication_check(true)]
#[tokio::test]
async fn acknowledged_add_lost_ownership_read_then_metadata_arrived(#[case] edited: bool) {
    let _fixture = RECOVERY_FIXTURE.lock().await;
    let (server, client, marker) = fixture().await;
    versions(&server, "v5.3.0", "2.11.9").await;
    let db = crate::test_support::in_memory_pool().await;
    let id = sqlx::query(
        "INSERT INTO download_clients(name,kind,url) VALUES('fixture','qbittorrent','http://test')",
    )
    .execute(&db)
    .await
    .unwrap()
    .last_insert_rowid();
    let client = client.with_recovery_store(&db, id);
    let hash = crate::services::torrent_file::torrent_info_hash(TORRENT.as_bytes()).unwrap();
    let saved = marker.clone();
    Mock::given(method("POST"))
        .and(path("/api/v2/torrents/add"))
        .and(body_string_contains("stopCondition=MetadataReceived"))
        .respond_with(move |req: &wiremock::Request| {
            let body = std::str::from_utf8(&req.body).unwrap();
            *saved.lock().unwrap() = Some(
                body.split('&')
                    .find_map(|s| s.strip_prefix("tags="))
                    .unwrap()
                    .to_owned(),
            );
            ResponseTemplate::new(200).set_body_string("Ok.")
        })
        .expect(1)
        .mount(&server)
        .await;
    let info = marker.clone();
    let calls = AtomicUsize::new(0);
    let expected = hash.clone();
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .and(query_param("hashes", &hash))
        .respond_with(
            move |_: &wiremock::Request| match calls.fetch_add(1, Ordering::SeqCst) {
                0 => ResponseTemplate::new(200).set_body_json(json!([])),
                1 | 2 => ResponseTemplate::new(503),
                3 => ResponseTemplate::new(200).set_body_json(json!([])),
                read => ResponseTemplate::new(200).set_body_json(json!([{
                    "hash":expected, "state":if read == 4 {"metaDL"} else {"stoppedDL"},"category":"ryokan-test",
                    "downloaded":0,"downloaded_session":0,"uploaded":0,"uploaded_session":0,
                    "progress":0.0,"added_on":1234,"tags":info.lock().unwrap().as_deref().unwrap()
                }])),
            },
        )
        .mount(&server)
        .await;
    let reads = AtomicUsize::new(0);
    let priorities = Arc::new(Mutex::new(files()));
    let response = priorities.clone();
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/files"))
        .respond_with(move |_: &wiremock::Request| {
            let mut list = response.lock().unwrap().clone();
            let n = reads.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return ResponseTemplate::new(404);
            }
            if edited && n == 2 {
                list[0]["priority"] = json!(0);
            }
            ResponseTemplate::new(200).set_body_json(list)
        })
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v2/torrents/addTags"))
        .respond_with(move |req: &wiremock::Request| {
            let mut lock = marker.lock().unwrap();
            let original = lock.as_mut().unwrap();
            let additional = recovery_marker(original).unwrap();
            assert!(String::from_utf8_lossy(&req.body).contains(&additional));
            original.push(',');
            original.push_str(&additional);
            ResponseTemplate::new(200)
        })
        .expect(if edited { 0 } else { 1 })
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/download/42.torrent"))
        .respond_with(ResponseTemplate::new(200).set_body_string(TORRENT))
        .expect(1)
        .mount(&server)
        .await;
    let err = client.add_torrent_metadata_only(&hash).await.unwrap_err();
    assert!(err.starts_with(RETRYABLE_METADATA_PREFIX), "{err}");
    // The local nonce survives a pool rebuild. A client tag by itself cannot replace it.
    let rebuilt = QbitClient::new(&server.uri(), "private", "fixture", "ryokan-test")
        .with_recovery_store(&db, id);
    let url = format!("{}/view/42", server.uri());
    let saved = std::env::var_os("RYOKAN_NYAA_API_BASE");
    unsafe { std::env::set_var("RYOKAN_NYAA_API_BASE", server.uri()) };
    let recovered = rebuilt.recover_torrent_metadata_only(&hash, &url).await;
    unsafe {
        if let Some(saved) = saved {
            std::env::set_var("RYOKAN_NYAA_API_BASE", saved)
        } else {
            std::env::remove_var("RYOKAN_NYAA_API_BASE")
        }
    }
    let recovered = recovered.unwrap();
    if edited {
        assert!(recovered.is_none());
    } else {
        let ticket = recovered.unwrap();
        rebuilt
            .check_recovered_files(&hash, &ticket, None)
            .await
            .unwrap();
        priorities.lock().unwrap()[0]["priority"] = json!(0);
        assert!(
            rebuilt
                .check_recovered_files(&hash, &ticket, None)
                .await
                .is_err()
        );
        rebuilt
            .check_recovered_files(&hash, &ticket, Some(&[1]))
            .await
            .unwrap();
        priorities.lock().unwrap()[1]["priority"] = json!(6);
        assert!(
            rebuilt
                .check_recovered_files(&hash, &ticket, Some(&[1]))
                .await
                .is_err()
        );
        *priorities.lock().unwrap() = files();
    }
    // Even apparently normal priorities later cannot erase the conflicting history.
    assert!(
        rebuilt
            .recover_torrent_metadata_only(&hash, &url)
            .await
            .unwrap()
            .is_none()
    );
    *priorities.lock().unwrap() = json!([]);
    assert!(
        rebuilt
            .recover_torrent_metadata_only(&hash, &url)
            .await
            .unwrap()
            .is_none()
    );
    assert_no_control(&server).await;
}

#[rstest::rstest]
#[case::untouched("unchanged", true)]
#[case::changed_priority("priority", false)]
#[case::changed_job("marker", false)]
#[case::foreign("foreign", false)]
#[case::nonempty_payload("payload", false)]
#[case::force_started("force", false)]
#[tokio::test]
async fn stranded_pack_reads_only_and_tolerates_completed_empty_credits(
    #[case] change: &'static str,
    #[case] expected: bool,
) {
    let _fixture = RECOVERY_FIXTURE.lock().await;
    let (server, client, _) = fixture().await;
    versions(&server, "v5.3.0", "2.11.9").await;
    let metadata = TORRENT.replace(
        "ee4:name4:Pack",
        "ed6:lengthi0e4:pathl8:note.txteee4:name4:Pack",
    );
    let hash = crate::services::torrent_file::torrent_info_hash(metadata.as_bytes()).unwrap();
    let mut list = files();
    list.as_array_mut()
        .unwrap()
        .push(json!({"index":2,"name":"Pack/note.txt","size":0,"progress":1.0,"priority":1}));
    let reads = AtomicUsize::new(0);
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/files"))
        .respond_with(move |_: &wiremock::Request| {
            let mut rows = list.clone();
            if change == "priority" && reads.fetch_add(1, Ordering::SeqCst) > 0 {
                rows[1]["priority"] = json!(0);
            }
            ResponseTemplate::new(200).set_body_json(rows)
        })
        .mount(&server)
        .await;
    let reads = AtomicUsize::new(0);
    let id = hash.clone();
    Mock::given(method("GET")).and(path("/api/v2/torrents/info"))
        .respond_with(move |_: &wiremock::Request| {
            let nonce = if change=="marker" && reads.fetch_add(1,Ordering::SeqCst)>0 {"2"} else {"1"}.repeat(32);
            let tags = if change=="foreign" {String::new()} else {format!("ryokan-metadata-{nonce}, ryokan-recovery-{nonce}")};
            ResponseTemplate::new(200).set_body_json(json!([{"hash":id,"state":"stoppedDL","category":"ryokan-test",
                "completed":i32::from(change=="payload"),"force_start":change=="force","progress":0.0,"added_on":1234,"tags":tags,
                "downloaded":0,"downloaded_session":0,"uploaded":0,"uploaded_session":0}]))
        }).mount(&server).await;
    Mock::given(method("GET"))
        .and(path("/download/42.torrent"))
        .respond_with(ResponseTemplate::new(200).set_body_string(metadata))
        .mount(&server)
        .await;
    let saved = std::env::var_os("RYOKAN_NYAA_API_BASE");
    unsafe { std::env::set_var("RYOKAN_NYAA_API_BASE", server.uri()) };
    let result = client
        .stranded_pack_metadata(&hash, &format!("{}/view/42", server.uri()))
        .await;
    unsafe {
        if let Some(saved) = saved {
            std::env::set_var("RYOKAN_NYAA_API_BASE", saved)
        } else {
            std::env::remove_var("RYOKAN_NYAA_API_BASE")
        }
    }
    assert_eq!(result.unwrap().is_some(), expected);
    assert_no_control(&server).await;
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| r.method.as_str() == "GET" || r.url.path() == "/api/v2/auth/login")
    );
}
