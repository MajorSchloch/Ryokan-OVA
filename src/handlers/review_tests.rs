use super::*;
use crate::{
    handlers::library::misgrabs,
    models::series,
    services::upgrade::outcomes::{self, Outcome},
    test_support::{build_test_app_state, in_memory_pool, seed_grabbed_torrent, seed_series},
};
use axum::http::header;
use axum_htmx::HxRequest;
use sqlx::SqlitePool;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header as auth_header, method, path},
};

fn no_feedback() -> Query<Feedback> {
    Query(Feedback {
        message: None,
        error: None,
        job: None,
    })
}

fn playback_case(id: &str, provider: i32) -> serde_json::Value {
    serde_json::json!({
        "id": id, "sourceProviderId": provider, "title": "The Journey <script>",
        "episode": 4, "end": 5, "conflicts": 2, "currentFormat": "mp4", "replacementFormat": "mkv"
    })
}

async fn companion_fixture(
    server: &MockServer,
) -> (AppState, crate::services::jellyfin::JellyfinClient, i64) {
    let db = in_memory_pool().await;
    let owner = seed_series(&db, -345, "The Journey").await;
    let state = build_test_app_state(db, None);
    let client = crate::services::jellyfin::JellyfinClient::new(&server.uri(), "test-key");
    *state.jellyfin.write().await = Some(client.clone());
    (state, client, owner)
}

fn decisions_get() -> wiremock::MockBuilder {
    Mock::given(method("GET"))
        .and(path("/RyokanCompanion/Decisions"))
        .and(auth_header(
            "authorization",
            "MediaBrowser Token=\"test-key\"",
        ))
}

async fn post_progress(state: &AppState, id: &str, choice: Choice) -> Response {
    choose_progress(
        State(state.clone()),
        HxRequest(true),
        Path(id.into()),
        axum::Form(ProgressChoice { choice }),
    )
    .await
}

#[tokio::test]
async fn companion_review_links_only_conflicting_tracked_episodes_without_live_page_requests() {
    let server = MockServer::start().await;
    let (state, client, owner) = companion_fixture(&server).await;
    let id = "A".repeat(64);
    let foreign = "B".repeat(64);
    decisions_get()
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json([playback_case(&id, -345), playback_case(&foreign, 345)]),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/RyokanCompanion/Decisions/{id}/returning")))
        .and(auth_header(
            "authorization",
            "MediaBrowser Token=\"test-key\"",
        ))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;

    client.poll_companion_decisions().await;
    let body = html(page(State(state.clone()), HeaderMap::new(), no_feedback()).await).await;
    assert!(body.contains("Keep current MP4 history"));
    assert!(body.contains("Use earlier MKV history"));
    assert!(body.contains("Episodes 4–5") && body.contains("2 conflicting viewer records"));
    assert!(!body.contains("No cases") && !body.contains("The Journey <script>"));
    assert!(!body.contains(&foreign));
    let cases = count::actionable_cases(&state).await.unwrap();
    assert_eq!(cases[&owner][0].href, format!("/review#companion-{id}"));
    assert_eq!(count::pending_count(&state).await, Some(1));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    for unknown in [&foreign, &"C".repeat(64)] {
        let response = post_progress(&state, unknown, Choice::Current).await;
        assert!(
            response.headers()["hx-redirect"]
                .to_str()
                .unwrap()
                .starts_with("/review?error=")
        );
    }
    let response = post_progress(&state, &id, Choice::Returning).await;
    assert!(
        response.headers()["hx-redirect"]
            .to_str()
            .unwrap()
            .starts_with("/review?message=")
    );
    assert_eq!(count::pending_count(&state).await, Some(0));
    post_progress(&state, &id, Choice::Current).await;
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].body.is_empty());
}

#[tokio::test]
async fn companion_unconfirmed_choice_stays_visible_but_stale_choice_closes() {
    let server = MockServer::start().await;
    let (state, client, _) = companion_fixture(&server).await;
    let id = "D".repeat(64);
    decisions_get()
        .respond_with(ResponseTemplate::new(200).set_body_json([playback_case(&id, -345)]))
        .mount(&server)
        .await;
    client.poll_companion_decisions().await;
    for (status, count) in [(503, 1), (409, 0)] {
        Mock::given(method("POST"))
            .and(path(format!("/RyokanCompanion/Decisions/{id}/current")))
            .respond_with(ResponseTemplate::new(status).set_body_string("private details"))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        let response = post_progress(&state, &id, Choice::Current).await;
        let redirect = response.headers()["hx-redirect"].to_str().unwrap();
        assert!(redirect.starts_with("/review?error=") && !redirect.contains("private"));
        assert_eq!(count::pending_count(&state).await, Some(count));
    }
}

#[tokio::test]
async fn companion_unavailable_or_invalid_snapshot_never_creates_a_manual_case() {
    let server = MockServer::start().await;
    let (state, client, _) = companion_fixture(&server).await;
    let row = playback_case(&"D".repeat(64), -345);
    for (status, rows, unavailable) in [
        (404, vec![], false),
        (200, vec![row.clone(), row.clone()], true),
        (200, vec![playback_case("../invalid", -345)], true),
        (200, vec![serde_json::json!({"kind": "Playback"})], true),
        (200, vec![], false),
    ] {
        decisions_get()
            .respond_with(ResponseTemplate::new(status).set_body_json(rows))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        client.poll_companion_decisions().await;
        let body = html(page(State(state.clone()), HeaderMap::new(), no_feedback()).await).await;
        assert_eq!(
            body.contains("Jellyfin decisions are unavailable"),
            unavailable
        );
        assert_eq!(body.contains("No cases are waiting"), !unavailable);
        assert_eq!(count::pending_count(&state).await, Some(0));
    }
}

async fn html(response: Response) -> String {
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    String::from_utf8(body.to_vec()).unwrap()
}

async fn seed_edition(db: &SqlitePool, owner: i64, hash: &str, episode: i32) -> i64 {
    let grab = seed_grabbed_torrent(db, owner, hash, "Candidate", &[episode]).await;
    sqlx::query("UPDATE grabbed_torrents SET state='failed' WHERE id=?")
        .bind(grab)
        .execute(db)
        .await
        .unwrap();
    let grabbed_at = grabbed_torrents::get_by_id(db, grab)
        .await
        .unwrap()
        .unwrap()
        .grabbed_at;
    edition_review::save(
        db,
        &edition_review::Review {
            id: 0,
            grab_id: grab,
            grabbed_at,
            series_id: owner,
            provider_id: 10,
            episode,
            source_root: "/fixture/downloads".into(),
            source_path: format!("/fixture/downloads/{hash}.mkv"),
            source_identity: "candidate".into(),
            current_path: format!("/fixture/library/{episode}.mkv"),
            current_identity: "library".into(),
            reason: "The replacement is substantially shorter".into(),
        },
    )
    .await
    .unwrap();
    grab
}

async fn seed_misgrab(db: &SqlitePool, series_id: i64, hash: &str, action: &str) -> i64 {
    let id = seed_grabbed_torrent(db, series_id, hash, "Held release", &[2, 4]).await;
    grabbed_torrents::stamp_verification(db, id, "misgrab", r#"{"files":["Another show.mkv"]}"#)
        .await
        .unwrap();
    grabbed_torrents::set_misgrab_action(db, id, action)
        .await
        .unwrap();
    id
}

#[tokio::test]
async fn review_queue_groups_open_editions_and_excludes_background_work() {
    let db = in_memory_pool().await;
    let edition_owner = seed_series(&db, 10, "Shorter Edition").await;
    seed_edition(&db, edition_owner, "edition-1", 1).await;
    seed_edition(&db, edition_owner, "edition-2", 1).await;
    let closed = seed_edition(&db, edition_owner, "edition-3", 2).await;
    sqlx::query("UPDATE episode_edition_reviews SET decision='kept' WHERE grab_id=?")
        .bind(closed)
        .execute(&db)
        .await
        .unwrap();

    let held_owner = seed_series(&db, 11, "Held For Review").await;
    let held = seed_misgrab(&db, held_owner, "held", "flagged").await;
    let historical = seed_series(&db, 12, "Remediated Download").await;
    seed_misgrab(&db, historical, "remediated", "removed").await;
    let running = seed_series(&db, 13, "Ordinary Download").await;
    seed_grabbed_torrent(&db, running, "pending", "An active download", &[1]).await;
    let retry = seed_series(&db, 14, "Background Retry").await;
    let retry = series::get_by_id(&db, retry).await.unwrap().unwrap();
    outcomes::record(&db, &retry, &[(1, Outcome::SourceHold)])
        .await
        .unwrap();

    let state = build_test_app_state(db, None);
    let body = html(page(State(state.clone()), HeaderMap::new(), no_feedback()).await).await;
    assert_eq!(body.matches("data-edition-case=").count(), 1);
    assert_eq!(body.matches("data-misgrab-case=").count(), 1);
    assert!(body.contains("Shorter Edition · Episode 1"));
    assert!(body.contains("return_to=%2Freview"));
    assert!(body.contains(&format!("/review/misgrabs/{held}")));
    for excluded in [
        "Shorter Edition · Episode 2",
        "Remediated Download",
        "Ordinary Download",
        "Background Retry",
    ] {
        assert!(
            !body.contains(excluded),
            "case unexpectedly shown: {excluded}"
        );
    }
    let body = html(misgrab(State(state), Path(held), HeaderMap::new(), no_feedback()).await).await;
    assert!(body.contains("Another show.mkv"));
    assert!(body.contains("Back to review queue"));
    assert!(body.contains(&format!(
        "/api/library/misgrabs/{held}/dismiss?return_to=%2Freview"
    )));
}

#[tokio::test]
async fn accepting_a_held_download_returns_to_the_queue_and_closes_the_case() {
    let db = in_memory_pool().await;
    let owner = seed_series(&db, 24, "Held For Review").await;
    let held = seed_misgrab(&db, owner, "held", "flagged").await;
    let state = build_test_app_state(db, None);
    let response = misgrabs::restore_misgrab(
        State(state.clone()),
        HxRequest(false),
        Path(held),
        Query::try_from_uri(&"/review?return_to=%2Freview".parse().unwrap()).unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert!(
        response.headers()[header::LOCATION]
            .to_str()
            .unwrap()
            .starts_with("/review?message=")
    );
    let body = html(page(State(state), HeaderMap::new(), no_feedback()).await).await;
    assert!(body.contains("No cases are waiting for your decision."));
    assert!(!body.contains("data-misgrab-case="));
}

#[tokio::test]
async fn review_queue_distinguishes_a_read_error_from_an_empty_queue() {
    let db = in_memory_pool().await;
    sqlx::query("DROP TABLE episode_edition_reviews")
        .execute(&db)
        .await
        .unwrap();
    let state = build_test_app_state(db, None);
    let body = html(page(State(state), HeaderMap::new(), no_feedback()).await).await;
    assert!(body.contains("Some cases could not be loaded"));
    assert!(!body.contains("No cases are waiting for your decision."));
}

async fn open_case(db: &SqlitePool, grab_id: i64) -> i64 {
    sqlx::query_scalar("SELECT id FROM episode_edition_reviews WHERE grab_id=?")
        .bind(grab_id)
        .fetch_one(db)
        .await
        .unwrap()
}

async fn post_edition_decision(state: &AppState, id: i64, decision: &str) -> Response {
    let form = serde_json::from_value(serde_json::json!({
        "decision": decision,
        "advance": "yes",
        "return_to": "/review",
        "confirmed": "yes",
    }))
    .unwrap();
    crate::handlers::edition_review::decide(
        State(state.clone()),
        HxRequest(false),
        Path(id),
        axum::Form(form),
    )
    .await
}

async fn terminal_event(state: &AppState, job: &str) -> crate::services::progress::ProgressEvent {
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if let Some(event) = state
                .progress
                .poll(job, 0)
                .await
                .unwrap()
                .events
                .into_iter()
                .find(|event| event.terminal)
            {
                return event;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn queued_decision_opens_next_before_import_locks_release() {
    use crate::services::post_processing::POST_PROC_LOCK;

    let db = in_memory_pool().await;
    let owner = seed_series(&db, 10, "Shorter Edition").await;
    let next = open_case(&db, seed_edition(&db, owner, "next", 2).await).await;
    let older_grab = seed_edition(&db, owner, "other-baseline", 1).await;
    sqlx::query("UPDATE episode_edition_reviews SET current_identity='old' WHERE grab_id=?")
        .bind(older_grab)
        .execute(&db)
        .await
        .unwrap();
    let selected = open_case(&db, seed_edition(&db, owner, "selected", 1).await).await;

    config::save_config(&db, &config::Config::default())
        .await
        .unwrap();
    let state = build_test_app_state(db, None);
    let lock = POST_PROC_LOCK.lock().await;
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        post_edition_decision(&state, selected, "keep"),
    )
    .await
    .expect("the response must not wait for the importer");
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let destination = response.headers()[header::LOCATION].to_str().unwrap();
    let prefix = format!("/system/edition-review/{next}?return_to=%2Freview&job=");
    let job = destination.strip_prefix(&prefix).unwrap();
    assert!(progress_id(Some(job.into())).is_some());
    assert!(state.edition_decisions.is_pending(owner, 1));
    assert!(
        edition_review::get_open(&state.db, selected)
            .await
            .unwrap()
            .is_some()
    );

    let page = html(page(State(state.clone()), HeaderMap::new(), no_feedback()).await).await;
    assert!(page.contains("Decisions in progress: 1"));
    assert!(page.contains("Shorter Edition · Episode 2"));
    assert!(!page.contains("Shorter Edition · Episode 1"));

    let duplicate = html(post_edition_decision(&state, selected, "keep").await).await;
    assert!(duplicate.contains("A decision for this episode is already in progress."));
    drop(lock);

    assert_eq!(terminal_event(&state, job).await.kind, "success");
    assert!(!state.edition_decisions.is_pending(owner, 1));
    let cases = edition_review::open_episodes(&state.db).await.unwrap();
    assert_eq!(
        cases.iter().map(|case| case.id).collect::<Vec<_>>(),
        vec![next]
    );
}

#[tokio::test]
async fn failed_queued_replacement_returns_to_manual_review() {
    let db = in_memory_pool().await;
    let owner = seed_series(&db, 10, "Shorter Edition").await;
    let selected = open_case(&db, seed_edition(&db, owner, "missing-source", 1).await).await;
    let state = build_test_app_state(db, None);

    let response = post_edition_decision(&state, selected, "use").await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let destination = response.headers()[header::LOCATION].to_str().unwrap();
    let job = destination.strip_prefix("/review?job=").unwrap();
    assert_eq!(terminal_event(&state, job).await.kind, "error");
    assert!(!state.edition_decisions.is_pending(owner, 1));
    assert!(
        edition_review::get_open(&state.db, selected)
            .await
            .unwrap()
            .is_some()
    );
}
