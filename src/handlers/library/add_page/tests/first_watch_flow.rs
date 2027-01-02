use super::*;

// Public release IDs with synthetic provider responses. Loading a guide should
// require neither a remote search nor any current download state.
async fn cache_route(db: &SqlitePool, seed: i64, omit: Option<i64>) {
    let releases: &[(i64, &str, &str, i32)] = match seed {
        11757 => &[
            (11757, "Sword Art Online", "TV", 25),
            (20594, "Sword Art Online II", "TV", 24),
            (
                21403,
                "Sword Art Online the Movie - Ordinal Scale",
                "MOVIE",
                1,
            ),
            (100182, "Sword Art Online Alicization", "TV", 24),
            (
                108759,
                "Sword Art Online Alicization War of Underworld",
                "TV",
                12,
            ),
            (
                114308,
                "Sword Art Online Alicization War of Underworld Part 2",
                "TV",
                11,
            ),
            (20021, "Sword Art Online Extra Edition", "SPECIAL", 1),
            (124140, "Progressive - Aria of a Starless Night", "MOVIE", 1),
            (140999, "Progressive - Scherzo of Deep Night", "MOVIE", 1),
            (
                100183,
                "Sword Art Online Alternative Gun Gale Online",
                "TV",
                12,
            ),
            (
                167141,
                "Sword Art Online Alternative Gun Gale Online II",
                "TV",
                12,
            ),
        ],
        21355 => &[
            (21355, "Re:ZERO -Starting Life in Another World-", "TV", 25),
            (100049, "Re:ZERO OVAs", "OVA", 2),
            (108632, "Re:ZERO Season 2", "TV", 13),
            (119661, "Re:ZERO Season 2 Part 2", "TV", 12),
            (163134, "Re:ZERO Season 3", "TV", 16),
            (189046, "Re:ZERO Season 4", "TV", 19),
            (219904, "Re:ZERO Season 5", "TV", 0),
        ],
        _ => unreachable!(),
    };
    let mut root = provider_entry(seed, releases[0].1);
    root["episodes"] = json!(25);
    root["description"] = json!("Guide test synopsis.");
    let mut edges = vec![];
    for &(id, title, format, episodes) in &releases[1..] {
        if omit == Some(id) {
            continue;
        }
        let mut node = provider_entry(id, title);
        node["format"] = json!(format);
        node["episodes"] = json!(episodes);
        if id == 219904 {
            node["status"] = json!("NOT_YET_RELEASED");
        }
        let detail = anilist::parse_media_node(&node).unwrap();
        metadata_cache::upsert_provider(db, id, None, &detail)
            .await
            .unwrap();
        edges.push(json!({"relationType":"SEQUEL","node":node}));
    }
    edges.push(
        json!({"relationType":"SIDE_STORY", "node":provider_entry(if seed == 11757 { NEW } else { OTHER }, "Unlisted crossover")}),
    );
    root["relations"]["edges"] = json!(edges);
    let detail = anilist::parse_media_node(&root).unwrap();
    metadata_cache::upsert_provider(db, seed, None, &detail)
        .await
        .unwrap();
}

pub(super) fn picked(page: &str) -> Vec<i64> {
    let document = scraper::Html::parse_document(page);
    let selector = scraper::Selector::parse(
        "input[name=release][checked], input[name=adaptation][checked]:not([value=''])",
    )
    .unwrap();
    document
        .select(&selector)
        .map(|node| node.attr("value").unwrap().parse().unwrap())
        .collect()
}

#[tokio::test]
async fn first_watch_includes_ordinal_scale_and_both_halves_but_skips_recaps_and_spinoffs() {
    let db = in_memory_pool().await;
    cache_route(&db, 11757, None).await;
    let state = build_test_app_state(db.clone(), None);
    let page = html(request(&state, "/discover?franchise_id=11757", None).await).await;
    assert!(page.contains("Watch this movie before Alicization"));
    assert!(page.contains("a different cast"));
    assert!(!page.contains("Unlisted crossover"));
    let link = add_links(&page, ".discover-release-toolbar a[href*='select=true']").remove(0);
    let review = html(request(&state, &request_uri(&link), None).await).await;
    assert_eq!(
        picked(&review),
        [11757, 20594, 21403, 100182, 108759, 114308]
    );
    let all = html(request(&state, "/discover?franchise_id=11757&order=formats", None).await).await;
    assert!(all.contains("Unlisted crossover"));
    let forged =
        format!("franchise_id=11757&order=first&monitor_mode=none&release=11757&release={NEW}");
    assert_eq!(
        request(&state, "/discover/add-releases", Some(&forged))
            .await
            .status(),
        StatusCode::CONFLICT
    );
    assert_no_additions(&db).await;
}

#[tokio::test]
async fn first_watch_has_one_broadcast_choice_one_ova_and_two_season_two_parts() {
    let db = in_memory_pool().await;
    cache_route(&db, 21355, None).await;
    let state = build_test_app_state(db.clone(), None);
    let page = html(
        request(
            &state,
            "/discover?franchise_id=21355&order=first&select=true",
            None,
        )
        .await,
    )
    .await;
    assert_eq!(picked(&page), [21355, 108632, 119661, 163134, 189046]);
    assert!(page.contains("13 longer episodes"));
    assert!(page.contains("Uncheck the TV broadcast"));
    assert!(page.contains("Memory Snow") && page.contains("The Frozen Bond"));
    assert_eq!(page.matches("name=\"release\" value=\"100049\"").count(), 1);
    assert!(page.contains("Upcoming"));
    assert_no_additions(&db).await;
    let body = "franchise_id=21355&order=first&monitor_mode=none&release=108632&release=119661";
    let saved = request(&state, "/discover/add-releases", Some(body)).await;
    assert_eq!(saved.status(), StatusCode::SEE_OTHER);
    let series = series::get_all(&db).await.unwrap();
    assert_eq!(series.len(), 2);
    assert!(
        series
            .iter()
            .all(|s| matches!(s.anilist_id, 108632 | 119661)
                && s.monitor_mode_enum() == MonitorMode::None)
    );
}

#[tokio::test]
async fn first_watch_marks_catalogue_gaps_and_never_resubmits_tracked_releases() {
    let db = in_memory_pool().await;
    cache_route(&db, 11757, Some(21403)).await;
    seed_series(&db, 20594, "Sword Art Online II").await;
    seed_series(&db, 140999, "Scherzo of Deep Night").await;
    let state = build_test_app_state(db.clone(), None);
    let page = html(
        request(
            &state,
            "/discover?franchise_id=11757&order=first&select=true",
            None,
        )
        .await,
    )
    .await;
    assert_eq!(picked(&page), [11757, 100182, 108759, 114308]);
    assert!(page.contains("Not listed in this franchise"));
    assert!(page.contains("Watch Aria of a Starless Night first"));
    for id in [20594, 140999, 21403] {
        assert!(!page.contains(&format!("name=\"release\" value=\"{id}\"")));
    }
    assert_eq!(series::get_all(&db).await.unwrap().len(), 2);
}

#[tokio::test]
#[ignore = "Requires Node and a local Playwright Chromium installation"]
async fn first_watch_browser() {
    let db = in_memory_pool().await;
    cache_route(&db, 11757, None).await;
    cache_route(&db, 21355, None).await;
    super::suggested_order::cache_suggestion(&db).await;
    super::adaptations::cache_demon_slayer(&db).await;
    super::paths::cache_competing_paths(&db).await;
    super::orientation::cache_starts(&db).await;
    let router = detail::routes()
        .nest_service("/static", tower_http::services::ServeDir::new("static"))
        .with_state(build_test_app_state(db.clone(), None));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let result = tokio::process::Command::new("node")
        .arg("tests/first_watch_browser.mjs")
        .arg(format!("http://{address}"))
        .status()
        .await
        .unwrap();
    server.abort();
    assert!(result.success());
    assert_no_additions(&db).await;
}

#[tokio::test]
async fn first_watch_does_not_replace_spinoff_choices_or_ambiguous_franchises() {
    let db = in_memory_pool().await;
    cache_route(&db, 11757, None).await;
    let state = build_test_app_state(db.clone(), None);
    let branch = html(request(&state, "/discover?franchise_id=100183", None).await).await;
    assert!(!branch.contains("first-watch-steps"));
    assert!(branch.contains("Alternative Gun Gale Online"));
    let old = html(request(&state, "/discover?franchise_id=11757&select=true", None).await).await;
    assert!(picked(&old).is_empty());
    let mut entry = super::super::super::groups::Entry::default();
    entry.provider_id = 11757;
    let mut other = super::super::super::groups::Entry::default();
    other.provider_id = 21355;
    assert!(first_watch::for_entries(&[entry, other]).is_none());
    assert_no_additions(&db).await;
}

#[tokio::test]
async fn first_watch_tracked_route_exposes_missing_optional_predecessor_and_keeps_custom_guides() {
    let db = in_memory_pool().await;
    cache_route(&db, 11757, None).await;
    for id in [11757, 20594, 21403, 100182, 108759, 114308, 140999] {
        seed_series(&db, id, &format!("Tracked {id}")).await;
    }
    let state = build_test_app_state(db.clone(), None);
    let page = html(
        request(
            &state,
            "/discover?franchise_id=11757&order=first&select=true",
            None,
        )
        .await,
    )
    .await;
    assert!(picked(&page).is_empty());
    assert!(page.contains("main story is already in your library"));
    assert!(page.contains("class=\"first-watch-extras\" open"));
    assert!(page.contains("Watch Aria of a Starless Night first"));
    let body = format!(
        "franchise_id=11757&order=first&monitor_mode=none&guide_name=Custom&guide_entries={NEW}"
    );
    let response = request(&state, "/discover/add-releases", Some(&body)).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let html = String::from_utf8(
        to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains(&format!("name=\"release\" value=\"{NEW}\"")));
}
