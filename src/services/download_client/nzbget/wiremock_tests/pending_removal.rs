use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

fn pending(id: i64, status: &str) -> Value {
    json!({
        "NZBID": id, "NZBName": "Episode", "Kind": "NZB", "Category": "ryokan",
        "DupeKey": cleanup_key(), "Status": status, "DeleteStatus": "NONE"
    })
}

#[tokio::test]
async fn release_removal_verifies_the_same_paused_job_and_keeps_its_files() {
    for (before, after, accepted) in [
        ("DOWNLOADING", pending(41, "PAUSED"), true),
        ("PAUSED", pending(41, "PAUSED"), true),
        ("QUEUED", pending(42, "PAUSED"), false),
        ("DOWNLOADING", pending(41, "DOWNLOADING"), false),
    ] {
        let server = MockServer::start().await;
        let reads = AtomicUsize::new(0);
        Mock::given(body_partial_json(
            json!({"method":"listgroups","params":[0]}),
        ))
        .respond_with(move |_: &wiremock::Request| {
            let item = if reads.fetch_add(1, Ordering::SeqCst) == 0 {
                pending(41, before)
            } else {
                after.clone()
            };
            ResponseTemplate::new(200).set_body_json(json!({"result":[item]}))
        })
        .expect(2)
        .mount(&server)
        .await;
        Mock::given(body_partial_json(
            json!({"method":"history","params":[true]}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"result":[]})))
        .expect(2)
        .mount(&server)
        .await;
        if before != "PAUSED" {
            mock_rpc(
                &server,
                "editqueue",
                json!(["GroupPause", "", [41]]),
                json!(true),
            )
            .await;
        }
        let client = NzbgetClient::new(1, &server.uri(), "", "", "ryokan", "/mount");
        assert_eq!(
            client
                .cancel_owned_pending_nzb(&cleanup_key())
                .await
                .is_ok(),
            accepted
        );
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 4 + usize::from(before != "PAUSED"));
    }
}

#[tokio::test]
async fn release_removal_leaves_history_and_ambiguous_jobs_untouched() {
    let owned = pending(41, "DOWNLOADING");
    let mut foreign = pending(41, "QUEUED");
    foreign["Category"] = json!("sonarr");
    let mut alias = foreign.clone();
    alias["DupeKey"] = json!("unrelated");
    for (queue, history) in [
        (vec![], vec![successful_cleanup_job()]),
        (vec![], vec![pending(41, "FAILURE/PAR")]),
        (vec![foreign], vec![]),
        (vec![owned.clone()], vec![pending(42, "DELETED/MANUAL")]),
        (vec![owned, alias], vec![]),
        (vec![pending(41, "UNPACKING")], vec![]),
    ] {
        let server = MockServer::start().await;
        mock_rpc(&server, "listgroups", json!([0]), json!(queue)).await;
        mock_rpc(&server, "history", json!([true]), json!(history)).await;
        let client = NzbgetClient::new(1, &server.uri(), "", "", "ryokan", "/mount");
        assert!(
            client
                .cancel_owned_pending_nzb(&cleanup_key())
                .await
                .is_err()
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }
}
