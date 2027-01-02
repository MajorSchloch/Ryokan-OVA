use super::{first_watch_flow::picked, *};

fn rows(page: &str, section: &str) -> Vec<i64> {
    let doc = scraper::Html::parse_document(page);
    let query = scraper::Selector::parse(&format!("{section} .anilist-result[id]")).unwrap();
    doc.select(&query)
        .map(|r| {
            r.attr("id")
                .unwrap()
                .strip_prefix("discover-release-")
                .unwrap()
                .parse()
                .unwrap()
        })
        .collect()
}

pub(super) async fn cache_competing_paths(db: &SqlitePool) {
    cache_graph_fixture(
        db,
        &[
            (80101, "Orbit", 2011),
            (80102, "Orbit II", 2012),
            (80103, "Orbit Reboot", 2021),
            (80104, "Reboot Finale", 2022),
            (80105, "Orbit Extra", 2014),
        ],
        &[
            (80101, "SEQUEL", 80102),
            (80102, "PREQUEL", 80101),
            (80103, "SEQUEL", 80104),
            (80104, "PREQUEL", 80103),
            (80101, "ALTERNATIVE", 80103),
            (80103, "ALTERNATIVE", 80101),
            (80101, "SIDE_STORY", 80105),
            (80105, "PARENT", 80101),
        ],
    )
    .await;
}

#[tokio::test]
async fn competing_paths_focus_the_opened_version_and_start_review_empty() {
    let db = in_memory_pool().await;
    cache_competing_paths(&db).await;
    seed_series(&db, 80101, "Orbit").await;
    let state = build_test_app_state(db.clone(), None);
    let uri = "/discover?franchise_id=80104";
    let page = html(request(&state, uri, None).await).await;
    assert_eq!(rows(&page, ".watch-path[open]"), [80103, 80104]);
    assert_eq!(
        rows(&page, ".watch-path"),
        [80103, 80104, 80101, 80102, 80105]
    );
    assert!(page.contains("Opened release"));
    assert!(page.contains("Alternative to"));
    assert!(!page.contains("Suggested order"));
    let select = add_links(&page, ".discover-release-toolbar a[href*='select=true']").remove(0);
    assert_eq!(parameter(&select, "order").as_deref(), Some("storylines"));
    let review = html(request(&state, &request_uri(&select), None).await).await;
    assert!(picked(&review).is_empty());
    assert_eq!(rows(&review, ".watch-path[open]"), [80103, 80104]);
    assert!(!review.contains("name=\"release\" value=\"80101\""));
    let flat = html(request(&state, &format!("{uri}&order=formats"), None).await).await;
    assert!(!flat.contains("Choose a storyline"));
    assert_eq!(rows(&flat, ".discover-release-section").len(), 5);
    assert_eq!(series::get_all(&db).await.unwrap().len(), 1);
    let result = request(
        &state,
        "/discover/add-releases",
        Some("franchise_id=80104&order=storylines&monitor_mode=none&release=80103"),
    )
    .await;
    assert_eq!(result.status(), StatusCode::SEE_OTHER);
    let ids: HashSet<_> = series::get_all(&db)
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.anilist_id)
        .collect();
    assert_eq!(ids, HashSet::from([80101, 80103]));
}

#[tokio::test]
async fn a_disconnected_selection_is_not_given_another_paths_order() {
    let db = in_memory_pool().await;
    cache_graph_fixture(
        &db,
        &[
            (80201, "Other", 2018),
            (80202, "Other sequel", 2019),
            (80203, "Standalone", 2020),
        ],
        &[
            (80201, "SEQUEL", 80202),
            (80202, "PREQUEL", 80201),
            (80201, "ALTERNATIVE", 80203),
            (80203, "ALTERNATIVE", 80201),
        ],
    )
    .await;
    let state = build_test_app_state(db.clone(), None);
    let page = html(request(&state, "/discover?franchise_id=80203", None).await).await;
    assert_eq!(rows(&page, ".watch-path[open]"), [80203]);
    assert_eq!(rows(&page, ".watch-path-steps"), [80201, 80202]);
    assert!(page.contains("Position unclear"));
    assert_no_additions(&db).await;
}

#[tokio::test]
async fn a_reversed_date_cannot_turn_a_cycle_into_guidance() {
    let db = in_memory_pool().await;
    cache_graph_fixture(
        &db,
        &[(80301, "A", 2018), (80302, "B", 2019), (80303, "C", 2020)],
        &[
            (80301, "SEQUEL", 80302),
            (80302, "PREQUEL", 80301),
            (80302, "SEQUEL", 80303),
            (80303, "PREQUEL", 80302),
            (80303, "SEQUEL", 80301),
            (80301, "PREQUEL", 80303),
        ],
    )
    .await;
    let state = build_test_app_state(db.clone(), None);
    let page = html(request(&state, "/discover?franchise_id=80301", None).await).await;
    assert!(!page.contains("Suggested order"));
    assert!(rows(&page, ".watch-path-steps").is_empty());
    assert_no_additions(&db).await;
}

#[tokio::test]
async fn detached_sequels_and_rejoining_recaps_stay_optional() {
    let db = in_memory_pool().await;
    cache_graph_fixture(
        &db,
        &[
            (80401, "Main", 2010),
            (80402, "Continuation", 2014),
            (80403, "Recap", 2012),
            (80404, "Side", 2011),
            (80405, "Side II", 2015),
        ],
        &[
            (80401, "SEQUEL", 80402),
            (80402, "PREQUEL", 80401),
            (80401, "SUMMARY", 80403),
            (80403, "PARENT", 80401),
            (80403, "SEQUEL", 80402),
            (80402, "PREQUEL", 80403),
            (80401, "SPIN_OFF", 80404),
            (80404, "PARENT", 80401),
            (80404, "SEQUEL", 80405),
            (80405, "PREQUEL", 80404),
        ],
    )
    .await;
    let state = build_test_app_state(db.clone(), None);
    let page = html(
        request(
            &state,
            "/discover?franchise_id=80401&order=first&select=true",
            None,
        )
        .await,
    )
    .await;
    assert_eq!(picked(&page), [80401, 80402]);
    assert_eq!(rows(&page, ".first-watch-extras"), [80404, 80405, 80403]);
    let branch = html(request(&state, "/discover?franchise_id=80405", None).await).await;
    assert_eq!(rows(&branch, ".watch-path[open]"), [80404, 80405]);
    assert_eq!(
        rows(&branch, ".watch-path:not([open]) .watch-path-steps"),
        [80401, 80402]
    );
    assert!(!branch.contains("first-watch-steps"));
    assert_no_additions(&db).await;
}
