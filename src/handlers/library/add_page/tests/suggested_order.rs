use super::first_watch_flow::picked;
use super::*;

pub(super) async fn cache_suggestion(db: &SqlitePool) {
    for (id, name, year, format, edges) in [
        (
            70103,
            "Orbit",
            2021,
            "TV",
            &[(70102, "SEQUEL"), (70104, "SIDE_STORY"), (70105, "SUMMARY")][..],
        ),
        (
            70102,
            "Orbit the Movie",
            2022,
            "MOVIE",
            &[(70103, "PREQUEL"), (70101, "SEQUEL")][..],
        ),
        (
            70101,
            "Orbit Returns",
            2023,
            "ONA",
            &[(70102, "PREQUEL")][..],
        ),
        (
            70104,
            "Orbit Stories",
            2021,
            "OVA",
            &[(70103, "PARENT")][..],
        ),
        (
            70105,
            "Orbit Recap",
            2022,
            "SPECIAL",
            &[(70103, "FULL_STORY")][..],
        ),
    ] {
        let mut node = provider_entry(id, name);
        node["format"] = json!(format);
        node["seasonYear"] = json!(year);
        node["startDate"] = json!({"year":year,"month":2,"day":3});
        if id == 70101 {
            node["status"] = json!("NOT_YET_RELEASED");
            node["startDate"] = Value::Null;
            node["seasonYear"] = Value::Null;
        }
        node["relations"]["edges"] = json!(
            edges
                .iter()
                .map(|(peer, kind)| json!({"relationType":kind,"node":{"id":peer,"type":"ANIME"}}))
                .collect::<Vec<_>>()
        );
        let detail = anilist::parse_media_node(&node).unwrap();
        metadata_cache::upsert_provider(db, id, None, &detail)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn first_watch_suggests_only_released_steps_and_keeps_side_stories_optional() {
    let db = in_memory_pool().await;
    cache_suggestion(&db).await;
    let state = build_test_app_state(db.clone(), None);
    let page = html(request(&state, "/discover?franchise_id=70102", None).await).await;
    for text in [
        "Suggested order",
        "Start here",
        "Watch next",
        "Coming up",
        "Side story",
        "Recap",
        "All releases",
    ] {
        assert!(page.contains(text), "{text}");
    }
    assert!(!page.contains("Watch guide ↗"));
    let link = add_links(&page, ".discover-release-toolbar a[href*='select=true']").remove(0);
    let review = html(request(&state, &request_uri(&link), None).await).await;
    assert_eq!(picked(&review), [70103, 70102]);
    for uri in [
        "/discover?franchise_id=70104",
        "/discover?franchise_id=70102&order=formats",
        "/discover?franchise_id=70102&select=true",
    ] {
        let other = html(request(&state, uri, None).await).await;
        assert!(!other.contains("first-watch-steps"));
        assert!(picked(&other).is_empty());
    }
    assert_no_additions(&db).await;
    seed_series(&db, 70103, "Orbit").await;
    let review = html(request(&state, &request_uri(&link), None).await).await;
    assert_eq!(picked(&review), [70102]);
    let body = "franchise_id=70102&order=first&monitor_mode=none&release=70102";
    assert_eq!(
        request(&state, "/discover/add-releases", Some(body))
            .await
            .status(),
        StatusCode::SEE_OTHER
    );
    let rows = series::get_all(&db).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .any(|r| r.anilist_id == 70102 && r.monitor_mode_enum() == MonitorMode::None)
    );
}

#[tokio::test]
async fn first_watch_rechecks_links_before_adding_a_suggestion() {
    let db = in_memory_pool().await;
    cache_suggestion(&db).await;
    let state = build_test_app_state(db.clone(), None);
    let uri = "/discover?franchise_id=70102&order=first&select=true";
    assert_eq!(
        picked(&html(request(&state, uri, None).await).await),
        [70103, 70102]
    );
    // The movie now has no prequel report. The opening still names it.
    cache(&db, 70102, "Orbit the Movie").await;
    let page = html(request(&state, uri, None).await).await;
    assert!(page.contains("This guide is unavailable"));
    assert!(picked(&page).is_empty());
    let body = "franchise_id=70102&order=first&monitor_mode=none&release=70102";
    let result = request(&state, "/discover/add-releases", Some(body)).await;
    assert_eq!(result.status(), StatusCode::CONFLICT);
    let fallback = String::from_utf8(
        to_bytes(result.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(fallback.contains(r#"name="order" value="formats""#));
    assert!(picked(&fallback).is_empty());
    assert_no_additions(&db).await;
    let retry = body.replace("order=first", "order=formats");
    assert_eq!(
        request(&state, "/discover/add-releases", Some(&retry))
            .await
            .status(),
        StatusCode::SEE_OTHER
    );
}

// Force a plausible but incomplete two-step chain through the real catalogue
// for every editorial anchor. Ordering alone can't detect omissions or cuts.
#[tokio::test]
async fn first_watch_keeps_all_seven_editorial_exceptions() {
    use crate::handlers::library::groups;
    let db = in_memory_pool().await;
    for (anchor, next) in [
        (19603, 20792),
        (5081, 9260),
        (2025, 6573),
        (21202, 21699),
        (30, 32),
        (11757, 20594),
        (21355, 108632),
        (10087, 11741),
    ] {
        cache_graph_fixture(
            &db,
            &[(anchor, "Opening", 2018), (next, "Next", 2019)],
            &[(anchor, "SEQUEL", next), (next, "PREQUEL", anchor)],
        )
        .await;
        let groups = groups::discover_groups(
            &db,
            &[],
            Some(
                &metadata_cache::get_by_provider_id(&db, anchor)
                    .await
                    .unwrap()
                    .unwrap()
                    .detail,
            ),
        )
        .await
        .unwrap();
        let entries = &groups
            .iter()
            .find(|g| g.entries.iter().any(|e| e.provider_id == anchor))
            .unwrap()
            .entries;
        assert!(groups::suggested::order(entries).is_some(), "{anchor}");
        match first_watch::for_entries(entries) {
            Some(guide) => {
                assert!(matches!(anchor, 11757 | 21355));
                assert!(guide.source.is_some());
                assert!(guide.core().count() > 2);
            }
            None => {
                assert!(!matches!(anchor, 11757 | 21355));
                if anchor != 10087 {
                    assert!(curated_guides::matching(entries).next().is_some());
                }
            }
        }
    }
}

#[tokio::test]
async fn first_watch_keeps_previously_skipped_and_excluded_steps_visible_but_unchecked() {
    let db = in_memory_pool().await;
    cache_suggestion(&db).await;
    sqlx::raw_sql("INSERT INTO release_follows (id,anilist_id,title,movies,ovas,alternatives) VALUES (1,70103,'Orbit',0,0,0);
        INSERT INTO franchise_choices (anilist_id,follow_id,title,selected) VALUES (70103,1,'Orbit',0);
        INSERT INTO external_sync_exclusions (anilist_id) VALUES (70102);")
        .execute(&db).await.unwrap();
    let state = build_test_app_state(db.clone(), None);
    let review = html(
        request(
            &state,
            "/discover?franchise_id=70103&order=first&select=true",
            None,
        )
        .await,
    )
    .await;
    assert!(review.contains("Previously skipped"));
    assert!(review.contains("Excluded from sync"));
    assert!(picked(&review).is_empty());
    assert!(series::get_all(&db).await.unwrap().is_empty());
}
