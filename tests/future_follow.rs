//! Exercise the real Discover form and the scheduled worker against one changing catalogue.
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
    response::Response,
};
use ryokan::{
    handlers,
    models::{self, monitoring, release_follows, series},
    services, test_support,
};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tower::ServiceExt;
use wiremock::{Mock, MockServer, Request as MockRequest, ResponseTemplate, matchers::method};

const ROOT: i64 = 100668;
const SECOND: i64 = 112323;
const THIRD: i64 = 154473;
const ANNOUNCED: i64 = 910001;
const NEW_TV: i64 = 910002;
const NEW_MOVIE: i64 = 910003;
const ALT: i64 = 910004;
const NEXT_TV: i64 = 910005;

fn entry(id: i64) -> Value {
    let title = match id {
        ROOT => "Arifureta: From Commonplace to World’s Strongest",
        SECOND => "Arifureta Season 2",
        THIRD => "Arifureta Season 3",
        ANNOUNCED => "Already announced",
        NEW_TV => "New season",
        ALT => "Already announced alternative",
        NEXT_TV => "Next season",
        _ => "New film",
    };
    json!({"id":id,"type":"ANIME","title":{"romaji":title,"english":title},
        "status":if id>=ANNOUNCED{"NOT_YET_RELEASED"}else{"FINISHED"},
        "format":if id==NEW_MOVIE{"MOVIE"}else{"TV"},"episodes":3})
}

async fn catalogue(server: &MockServer, complete: bool, later: bool) {
    server.reset().await;
    Mock::given(method("POST"))
        .respond_with(move |req: &MockRequest| {
            let body: Value = req.body_json().unwrap();
            let data: Vec<_> = body["variables"]["ids"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|value| {
                    let id = value.as_i64().unwrap();
                    if !complete && id == THIRD {
                        return None;
                    }
                    let next = match id {
                        ROOT => vec![SECOND],
                        SECOND => vec![THIRD],
                        THIRD => vec![ANNOUNCED],
                        ANNOUNCED if later => vec![NEW_TV, NEW_MOVIE],
                        NEW_TV if later => vec![NEXT_TV],
                        _ => vec![],
                    };
                    let mut node = entry(id);
                    if id == ROOT {
                        node["coverImage"] = json!({"large":"https://example.org/root.jpg"});
                        node["synonyms"] = json!(["Hajimaru Sekai Saikyou"]);
                        node["averageScore"] = json!(72);
                    }
                    let mut edges: Vec<_> = next
                        .into_iter()
                        .map(|n| json!({"relationType":"SEQUEL","node":entry(n)}))
                        .collect();
                    if id == SECOND {
                        edges.push(json!({"relationType":"ALTERNATIVE", "node":entry(ALT)}));
                    }
                    node["relations"] = json!({"edges":edges});
                    Some(node)
                })
                .collect();
            ResponseTemplate::new(200).set_body_json(json!({"data":{"Page":{"media":data}}}))
        })
        .mount(server)
        .await;
}

async fn submit(db: &SqlitePool, extra: &str) -> Response {
    let body = format!("source=al&franchise_id={ROOT}&owner={ROOT}{extra}");
    let req = Request::post("/discover/follow")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap();
    handlers::library::detail::routes()
        .with_state(test_support::build_test_app_state(db.clone(), None))
        .oneshot(req)
        .await
        .unwrap()
}

async fn posters(db: &SqlitePool, filters: &str) -> String {
    let response = axum::Router::new()
        .route("/", axum::routing::get(handlers::library::pages::index))
        .with_state(test_support::build_test_app_state(db.clone(), None))
        .oneshot(
            Request::get(format!("/?individual=0{filters}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    String::from_utf8(
        to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

async fn no_backfill(db: &SqlitePool) {
    let writes: i64 = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM series) + (SELECT COUNT(*) FROM episode_monitor_state)
        + (SELECT COUNT(*) FROM followed_releases) + (SELECT COUNT(*) FROM franchise_choices)
        + (SELECT COUNT(*) FROM library_franchise_members) + (SELECT COUNT(*) FROM library_franchises)
        + (SELECT COUNT(*) FROM grabbed_torrents) + (SELECT COUNT(*) FROM pending_grabs)",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(writes, 0);
}

#[tokio::test]
async fn arifureta_future_only_skips_existing_and_announced_then_adds_only_new_matching_seasons() {
    let server = MockServer::start().await;
    // This binary owns its provider overrides and runs a single test.
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", server.uri());
        std::env::set_var("RYOKAN_NYAA_API_BASE", server.uri());
    }
    let db = test_support::in_memory_pool().await;
    sqlx::query("UPDATE library_path_policy SET enabled=1 WHERE id=1")
        .execute(&db)
        .await
        .unwrap();
    // The picture drama sorts before the TV series on the same premiere
    // date. A follow rooted at that side story would never see season four.
    let mut root = entry(ROOT);
    let date = json!({"year":2019,"month":7,"day":8});
    root["startDate"] = date.clone();
    root["relations"] = json!({"edges":[{"relationType":"SIDE_STORY","node":{
        "id":213514,"type":"ANIME","format":"ONA","status":"FINISHED",
        "title":{"romaji":"Arifureta Picture Drama"},"startDate":date
    }}]});
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":{"Media":root}})))
        .mount(&server)
        .await;
    let detail = services::anilist::get_anime_detail(ROOT).await.unwrap();
    models::metadata_cache::upsert_provider(&db, ROOT, None, &detail)
        .await
        .unwrap();
    let app = handlers::library::detail::routes()
        .with_state(test_support::build_test_app_state(db.clone(), None));
    let req = Request::get(format!("/discover?source=al&franchise_id={ROOT}"))
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(
        to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains("action=\"/discover/follow\""));
    assert!(html.contains("Follow future releases only"));
    assert!(html.contains("Arifureta Picture Drama"));
    assert!(html.contains("name=\"owner\" value=\"100668\""));
    assert_eq!(
        submit(&db, "&alternatives=true").await.status(),
        StatusCode::BAD_REQUEST
    );
    assert!(
        submit(&db, "&tv=true&release=112323")
            .await
            .status()
            .is_client_error()
    );
    // A missing relation list must not look like a franchise with no sequels.
    server.reset().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"data":{"Page":{"media":[entry(ROOT)]}}})),
        )
        .mount(&server)
        .await;
    assert_eq!(
        submit(&db, "&tv=true").await.status(),
        StatusCode::BAD_GATEWAY
    );
    assert!(release_follows::list(&db).await.unwrap().is_empty());
    catalogue(&server, false, false).await;
    assert_eq!(
        submit(&db, "&tv=true").await.status(),
        StatusCode::BAD_GATEWAY
    );
    assert!(release_follows::list(&db).await.unwrap().is_empty());
    catalogue(&server, true, false).await;
    let saved = submit(&db, "&tv=true").await;
    assert_eq!(saved.headers()["Location"], "/library/follows#follow-1");
    assert!(submit(&db, "&movies=true").await.status().is_redirection());
    // A stale pre-follow form for a skipped season must not start a
    // second follow outside the exclusions.
    release_follows::start(&db, SECOND, "Stale tab", true, true, true)
        .await
        .unwrap();
    let follows = release_follows::list(&db).await.unwrap();
    assert_eq!(follows.len(), 1);
    assert_eq!(follows[0].baseline_count, 6);
    assert_eq!(follows[0].anilist_id, ROOT);
    assert!(follows[0].tv && !follows[0].movies && !follows[0].ovas);
    no_backfill(&db).await;
    // A cold restart and a later opt-in to alternatives must not backfill
    // previously announced titles or split the new seasons into two folders.
    sqlx::raw_sql(
        "DELETE FROM provider_metadata_cache;
        DELETE FROM provider_relations_cache;
        UPDATE release_follows SET alternatives=1, revision=revision+1;",
    )
    .execute(&db)
    .await
    .unwrap();
    models::migrate(&db).await.unwrap();
    let requests = server.received_requests().await.unwrap().len();
    let html = posters(&db, "&search=sekai&status=following").await;
    assert!(html.contains("1 franchise &middot; 0 releases"));
    assert!(html.contains("1 of 1 franchises"));
    assert!(html.contains("0 downloaded"));
    assert!(html.contains("data-states=\"following\""));
    assert!(html.contains(">Following</span>"));
    assert!(html.contains("Future releases only"));
    assert!(html.contains("https://example.org/root.jpg"));
    assert!(html.contains("72%"));
    assert!(html.contains("franchise_id=100668"));
    assert!(html.contains("q=Arifureta"));
    assert!(html.contains("/library/groups/100668/preview?future=1"));
    assert!(
        posters(&db, "&status=missing")
            .await
            .contains("0 of 1 franchises")
    );
    assert_eq!(server.received_requests().await.unwrap().len(), requests);
    no_backfill(&db).await;
    // Follows created before the display cache must work immediately.
    sqlx::query("DELETE FROM release_follow_posters")
        .execute(&db)
        .await
        .unwrap();
    let cold = posters(&db, "&search=arifureta").await;
    assert!(cold.contains("1 of 1 franchises"));
    assert!(!cold.contains("root.jpg"));
    assert_eq!(services::release_follows::refresh(&db).await.unwrap(), 0);
    assert!(posters(&db, "").await.contains("root.jpg"));
    no_backfill(&db).await;
    catalogue(&server, true, true).await;
    assert_eq!(services::release_follows::refresh(&db).await.unwrap(), 2);
    assert_eq!(services::release_follows::refresh(&db).await.unwrap(), 0);
    assert_eq!(test_support::count_series(&db).await, 2);
    assert!(
        series::get_by_anilist_id(&db, NEXT_TV)
            .await
            .unwrap()
            .is_some()
    );
    let folders: Vec<i64> = sqlx::query_scalar("SELECT owner_provider_id FROM library_franchises")
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(folders, vec![ROOT]);
    let updated = posters(&db, "&search=sekai&status=following").await;
    assert!(updated.contains("1 franchise &middot; 2 releases"));
    assert!(updated.contains("1 of 1 franchises"));
    assert!(updated.contains("72%"));
    assert!(!updated.contains("Future releases only"));
    let added = series::get_by_anilist_id(&db, NEW_TV)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        monitoring::get_monitored_episode_numbers(&db, added.id)
            .await
            .unwrap(),
        vec![1, 2, 3]
    );
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| r.method.as_str() == "POST")
    );
}
