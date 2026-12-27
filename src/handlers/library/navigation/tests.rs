use super::*;
use crate::services::anilist;
use crate::{
    models::{library_layout, metadata_cache},
    test_support::{build_test_app_state, in_memory_pool, seed_grabbed_torrent, seed_series},
};
use serde_json::json;

async fn release(db: &SqlitePool, id: i64, title: &str, root: &str) -> series::Series {
    let detail = anilist::parse_media_node(&json!({"id":id,"type":"ANIME","title":{"english":title,"romaji":format!("Alias {id}")},"format":"TV","episodes":12,"status":"FINISHED","seasonYear":2020,"startDate":{"year":2020,"month":1,"day":1}})).unwrap();
    seed_series(db, id, title).await;
    metadata_cache::upsert_provider(db, id, None, &detail)
        .await
        .unwrap();
    let row = series::get_by_anilist_id(db, id).await.unwrap().unwrap();
    let mut tx = db.begin().await.unwrap();
    library_layout::record_move(&mut tx, row.id, &format!("{root}/{title}"))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    row
}

async fn seed_review(db: &SqlitePool, series_id: i64, provider: i64, episode: i32) -> i64 {
    let grab = seed_grabbed_torrent(db, series_id, "edition", "Short edition", &[episode]).await;
    sqlx::query("UPDATE grabbed_torrents SET state='failed' WHERE id=?")
        .bind(grab)
        .execute(db)
        .await
        .unwrap();
    sqlx::query_scalar(
        "INSERT INTO episode_edition_reviews
         (grab_id, grabbed_at, series_id, provider_id, episode, source_root, source_path,
          source_identity, current_path, current_identity, reason)
         SELECT id, grabbed_at, series_id, ?, ?, '', 'candidate.mkv', '', 'current.mkv', '', 'Edition differs'
         FROM grabbed_torrents WHERE id=? RETURNING id",
    )
    .bind(provider)
    .bind(episode)
    .bind(grab)
    .fetch_one(db)
    .await
    .unwrap()
}

#[tokio::test]
async fn saved_franchises_do_not_merge_through_provider_relations() {
    let db = in_memory_pool().await;
    let first = release(&db, 100, "First show", "First").await;
    let second = release(&db, 200, "Second show", "Second").await;
    let detail = anilist::parse_media_node(&json!({"id":100,"title":{"english":"First show"},"type":"ANIME","relations":{"edges":[{"relationType":"SEQUEL","node":{"id":200,"type":"ANIME","title":{"english":"Second show"}}}]}})).unwrap();
    metadata_cache::upsert_provider(&db, 100, None, &detail)
        .await
        .unwrap();
    let releases = vec![
        (first, CardProgress::default()),
        (second, CardProgress::default()),
    ];
    let (total, cards) = cards(&db, &releases, None, "", "title_asc", "")
        .await
        .unwrap();
    assert_eq!(total, 2);
    assert_eq!(cards.len(), 2);
    assert!(cards.iter().all(|c| c.tracked == 1));
    assert_ne!(cards[0].path, cards[1].path);
}

#[tokio::test]
async fn poster_group_search_scope_and_sort_keep_complete_franchises() {
    let db = in_memory_pool().await;
    let first = release(&db, 100, "First show", "Franchise A").await;
    let second = release(&db, 200, "Second season", "Franchise A").await;
    let other = release(&db, 300, "Other show", "Franchise Z").await;
    let ids = HashSet::from([second.id]);
    let releases = vec![
        (first, CardProgress::default()),
        (second, CardProgress::default()),
        (other, CardProgress::default()),
    ];
    let (total, selected) = cards(&db, &releases, Some(&ids), "Alias 200", "title_asc", "")
        .await
        .unwrap();
    assert_eq!(total, 2);
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].tracked, 2);
    assert!(selected[0].matches_search);
    let (_, all) = cards(&db, &releases, None, "Second season", "title_desc", "")
        .await
        .unwrap();
    assert_eq!(
        all.len(),
        2,
        "All cards stay in the DOM so clearing a live search recovers them"
    );
    assert_eq!(all[0].title, "Franchise Z");
    assert_eq!(all.iter().filter(|c| c.matches_search).count(), 1);
    assert_eq!(
        all[1].progress.state, "idle",
        "Offline roots never report complete"
    );
}

#[tokio::test]
async fn parent_page_is_read_only_and_links_releases_by_provider_identity() {
    let db = in_memory_pool().await;
    let first = release(&db, 100, "First show", "Franchise").await;
    release(&db, 200, "Second season", "Franchise").await;
    let page_id = library_layout::page_for_provider(&db, 100)
        .await
        .unwrap()
        .unwrap()
        .0;
    let state = build_test_app_state(db.clone(), None);
    let response = page(State(state), Path(page_id), Query(Default::default()))
        .await
        .unwrap();
    assert!(response.0.contains("/anime/anilist/100"));
    assert!(response.0.contains("/anime/anilist/200"));
    assert!(!response.0.contains(&format!("id=\"series-{}\"", first.id)));
    assert!(response.0.contains("Automatically add future releases"));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM release_follows")
            .fetch_one(&db)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM series")
            .fetch_one(&db)
            .await
            .unwrap(),
        2
    );
    assert!(
        sqlx::query_scalar::<_, String>("SELECT folder_name FROM series WHERE anilist_id=100")
            .fetch_one(&db)
            .await
            .unwrap()
            .contains("First show")
    );
}

#[tokio::test]
async fn library_watch_guide_keeps_simple_sequence_and_branch_in_the_franchise() {
    let db = in_memory_pool().await;
    const FIRST: i64 = 5680;
    const SECOND: i64 = 7791;
    const MOVIE: i64 = 9617;
    release(&db, FIRST, "K-ON!", "K-ON").await;
    release(&db, SECOND, "K-ON! Season 2", "K-ON").await;
    // Use the public identities and relationships with a local metadata fixture.
    let detail = anilist::parse_media_node(&json!({
        "id": SECOND, "type": "ANIME", "title": {"english": "K-ON! Season 2"},
        "format": "TV", "episodes": 26, "startDate": {"year": 2010, "month": 4, "day": 7},
        "relations": {"edges": [
            {"relationType": "PREQUEL", "node": {"id": FIRST, "type": "ANIME",
                "title": {"english": "K-ON!"}, "format": "TV", "startDate": {"year": 2009}}},
            {"relationType": "SIDE_STORY", "node": {"id": MOVIE, "type": "ANIME",
                "title": {"english": "K-ON! Movie"}, "format": "MOVIE", "startDate": {"year": 2011}}}
        ]}
    })).unwrap();
    metadata_cache::upsert_provider(&db, SECOND, None, &detail)
        .await
        .unwrap();
    let (page_id, _) = library_layout::page_for_provider(&db, FIRST)
        .await
        .unwrap()
        .unwrap();
    let render = |filters| {
        page(
            State(build_test_app_state(db.clone(), None)),
            Path(page_id.clone()),
            Query(filters),
        )
    };
    let releases = render(FranchiseFilters::default()).await.unwrap().0;
    assert!(!releases.contains("data-franchise-graph"));
    assert!(releases.contains(&format!("/franchises/{page_id}?tab=watch")));
    let watch = render(FranchiseFilters {
        tab: "watch".into(),
        f_q: "K-ON & bonus".into(),
        f_type: "tv".into(),
        branch: Some(SECOND),
        timeline: graph_view::Timeline::Sequence,
        relations: "side-story:highlight,unknown:hide".into(),
        ..Default::default()
    })
    .await
    .unwrap()
    .0;
    let doc = scraper::Html::parse_document(&watch);
    let root = scraper::Selector::parse("[data-franchise-graph]").unwrap();
    let map = doc.select(&root).next().unwrap();
    assert_eq!(map.attr("data-graph-timeline"), Some("sequence"));
    assert_eq!(map.attr("data-graph-focus"), Some("7791"));
    let node = scraper::Selector::parse("[data-graph-node='9617']").unwrap();
    let movie = map.select(&node).next().unwrap();
    assert!(movie.attr("data-graph-step").is_none());
    let url = reqwest::Url::parse(&format!(
        "http://localhost{}",
        movie.attr("data-graph-url").unwrap()
    ))
    .unwrap();
    assert_eq!(url.path(), format!("/franchises/{page_id}"));
    let query: HashMap<_, _> = url.query_pairs().into_owned().collect();
    for (key, value) in [
        ("tab", "watch"),
        ("f_q", "K-ON & bonus"),
        ("f_type", "tv"),
        ("branch", "9617"),
        ("timeline", "sequence"),
        ("relations", "side-story:highlight"),
    ] {
        assert_eq!(query[key], value);
    }
    let relation = scraper::Selector::parse(
        "[data-graph-from='7791'][data-graph-to='9617'][data-graph-kind='side-story']",
    )
    .unwrap();
    assert_eq!(map.select(&relation).count(), 1);
    let unfiltered = render(FranchiseFilters {
        tab: "watch".into(),
        ..Default::default()
    })
    .await
    .unwrap()
    .0;
    assert!(unfiltered.contains("data-graph-focus=\"5680\""));
    assert!(unfiltered.contains("Start here"));
    assert!(unfiltered.contains("Watch next"));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM series")
            .fetch_one(&db)
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM release_follows")
            .fetch_one(&db)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn named_storyline_groups_the_same_releases_in_the_page_and_catalog() {
    let db = in_memory_pool().await;
    for (id, title) in [
        (19603, "Main route"),
        (97815, "First Order"),
        (103276, "Camelot I"),
        (103277, "Camelot II"),
        (103275, "Babylonia"),
        (116756, "Solomon"),
        (21318, "Alternate ending"),
    ] {
        release(&db, id, title, "Fate").await;
    }
    let detail = anilist::parse_media_node(&json!({
        "id":116756, "type":"ANIME", "title":{"english":"Solomon"}, "format":"MOVIE",
        "relations":{"edges":[{"relationType":"SEQUEL","node":{"id":991122,"type":"ANIME",
            "title":{"english":"Independent new title"},"format":"TV"}}]}
    }))
    .unwrap();
    metadata_cache::upsert_provider(&db, 116756, None, &detail)
        .await
        .unwrap();
    let (id, _) = library_layout::page_for_provider(&db, 19603)
        .await
        .unwrap()
        .unwrap();
    let render = |filters| {
        page(
            State(build_test_app_state(db.clone(), None)),
            Path(id.clone()),
            Query(filters),
        )
    };
    let html = render(FranchiseFilters::default()).await.unwrap().0;
    let doc = scraper::Html::parse_document(&html);
    let select = |s| scraper::Selector::parse(s).unwrap();
    assert!(html.contains("Guide order (partial)"));
    let headings: Vec<_> = doc
        .select(&select(".storyline-outline__heading"))
        .map(|node| node.text().collect::<String>())
        .collect();
    assert_eq!(headings, ["Main story", "Fate/Grand Order"]);
    let main = doc
        .select(&select("details[data-franchise-section][open]"))
        .next()
        .unwrap();
    assert!(
        main.select(&select("#franchise-release-19603"))
            .next()
            .is_some()
    );
    assert!(
        main.select(&select("#franchise-release-21318"))
            .next()
            .unwrap()
            .text()
            .any(|text| text == "Optional")
    );
    assert!(
        doc.select(&select("a[href*='animeinorder.com/fate-watch-order']"))
            .next()
            .is_some()
    );
    let section = doc
        .select(&select("details[data-franchise-section]"))
        .find(|s| {
            s.select(&select("summary"))
                .next()
                .unwrap()
                .text()
                .any(|t| t == "Fate/Grand Order")
        })
        .unwrap();
    assert!(
        section
            .select(&select("summary"))
            .next()
            .unwrap()
            .text()
            .any(|text| text == "Side story")
    );
    let labels: Vec<_> = section
        .select(&select(
            "[data-franchise-release] h5 a, [data-franchise-release] h4 a",
        ))
        .map(|a| a.text().collect::<String>())
        .collect();
    assert_eq!(
        labels,
        [
            "First Order",
            "Camelot I",
            "Camelot II",
            "Babylonia",
            "Solomon",
            "Independent new title"
        ]
    );
    assert_eq!(doc.select(&select("[data-franchise-release]")).count(), 8);
    let export = serde_json::to_value(groups::companion::catalog(&db).await.unwrap()).unwrap();
    let child = &export["franchises"][0]["playbackStorylines"][0];
    assert_eq!(
        child["releaseIds"],
        json!([97815, 103276, 103277, 103275, 116756, 991122])
    );
    assert_eq!(child["routeIds"], child["releaseIds"]);
    let flat = render(FranchiseFilters {
        f_order: "premiere".into(),
        ..Default::default()
    })
    .await
    .unwrap()
    .0;
    assert_eq!(
        scraper::Html::parse_document(&flat)
            .select(&select("details[data-franchise-section]"))
            .count(),
        0
    );
}

#[tokio::test]
async fn release_rows_support_watch_order_and_hiding_unfollowed() {
    let db = in_memory_pool().await;
    let original = release(&db, 100, "Original", "Franchise").await;
    let prequel = release(&db, 200, "Prequel", "Franchise").await;
    sqlx::query("UPDATE series SET monitor_mode = 'none' WHERE id IN (?, ?)")
        .bind(original.id)
        .bind(prequel.id)
        .execute(&db)
        .await
        .unwrap();
    let detail = anilist::parse_media_node(&json!({
        "id": 100, "type": "ANIME", "title": {"english": "Original"},
        "format": "TV", "status": "FINISHED", "episodes": 12,
        "startDate": {"year": 2020, "month": 1, "day": 1},
        "relations": {"edges": [
            {"relationType": "PREQUEL", "node": {"id": 200, "type": "ANIME",
                "title": {"english": "Prequel"}, "startDate": {"year": 2022, "month": 1, "day": 1}}},
            {"relationType": "SIDE_STORY", "node": {"id": 300, "type": "ANIME",
                "title": {"english": "Side story"}, "startDate": {"year": 2024, "month": 1, "day": 1}}}
        ]}
    })).unwrap();
    metadata_cache::upsert_provider(&db, 100, None, &detail)
        .await
        .unwrap();
    let detail = anilist::parse_media_node(&json!({
        "id": 200, "type": "ANIME", "title": {"english": "Prequel"},
        "format": "TV", "status": "FINISHED", "episodes": 12,
        "startDate": {"year": 2022, "month": 1, "day": 1}
    }))
    .unwrap();
    metadata_cache::upsert_provider(&db, 200, None, &detail)
        .await
        .unwrap();
    crate::models::release_follows::start(&db, 100, "Franchise", true, true, false)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO franchise_choices(anilist_id, follow_id, title, selected)
                 SELECT 100, id, 'Original', 1 FROM release_follows WHERE anilist_id = 100",
    )
    .execute(&db)
    .await
    .unwrap();

    let page_id = library_layout::page_for_provider(&db, 100)
        .await
        .unwrap()
        .unwrap()
        .0;
    let render = |filters| {
        page(
            State(build_test_app_state(db.clone(), None)),
            Path(page_id.clone()),
            Query(filters),
        )
    };
    let rows = |html: String| {
        let document = scraper::Html::parse_document(&html);
        let row =
            scraper::Selector::parse("[data-franchise-list] > [data-franchise-release]").unwrap();
        let title = scraper::Selector::parse("h4 a, h5 a").unwrap();
        document
            .select(&row)
            .map(|entry| {
                (
                    entry
                        .select(&title)
                        .next()
                        .unwrap()
                        .text()
                        .collect::<String>(),
                    entry.attr("data-followed") == Some("true"),
                    entry.attr("hidden").is_some(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        rows(render(FranchiseFilters::default()).await.unwrap().0),
        [
            ("Original".into(), true, false),
            ("Prequel".into(), false, false),
            ("Side story".into(), false, false),
        ]
    );
    let filters = FranchiseFilters {
        f_order: "watch".into(),
        f_hide_unfollowed: "1".into(),
        ..Default::default()
    };
    assert_eq!(
        rows(render(filters).await.unwrap().0),
        [
            ("Prequel".into(), false, true),
            ("Original".into(), true, false),
            ("Side story".into(), false, true),
        ]
    );

    let selector = |css| scraper::Selector::parse(css).unwrap();
    let outline = render(FranchiseFilters {
        f_order: "storylines".into(),
        ..Default::default()
    })
    .await
    .unwrap()
    .0;
    let outline = scraper::Html::parse_document(&outline);
    let groups: Vec<_> = outline
        .select(&selector("details[data-franchise-section]"))
        .collect();
    assert_eq!(groups.len(), 2);
    assert!(groups.iter().all(|group| group.attr("open").is_none()));
    assert_eq!(
        outline
            .select(&selector("summary .storyline-outline__kind"))
            .map(|label| label.text().collect::<String>())
            .collect::<Vec<_>>(),
        ["Sequence", "Extras"]
    );

    let filtered = render(FranchiseFilters {
        f_order: "storylines".into(),
        f_monitor: "outside".into(),
        ..Default::default()
    })
    .await
    .unwrap()
    .0;
    let filtered = scraper::Html::parse_document(&filtered);
    assert_eq!(
        filtered
            .select(&selector(
                "details[data-franchise-section][open]:not([hidden]) #franchise-release-300:not([hidden])"
            ))
            .count(),
        1
    );
    assert_eq!(
        filtered
            .select(&selector("[data-franchise-reset]:not([hidden])"))
            .next()
            .unwrap()
            .attr("href"),
        Some("?tab=releases&f_order=storylines#franchise-releases-title")
    );
    assert!(
        outline
            .select(&selector("[data-franchise-reset][hidden]"))
            .next()
            .is_some()
    );

    let storylines = render(FranchiseFilters {
        f_order: "storylines".into(),
        f_q: "original".into(),
        ..Default::default()
    })
    .await
    .unwrap()
    .0;
    let document = scraper::Html::parse_document(&storylines);
    let watch_link = document
        .select(&selector("a[data-title-tab='watch']"))
        .next()
        .and_then(|link| link.attr("href"))
        .unwrap();
    assert_eq!(
        watch_link,
        format!("/franchises/{page_id}?tab=watch&f_q=original&f_order=storylines")
    );
    assert!(
        document
            .select(&selector(
                "[data-title-panel='releases'] a[href*='guide=true']"
            ))
            .next()
            .is_none()
    );
    let watch = render(FranchiseFilters {
        tab: "watch".into(),
        ..Default::default()
    })
    .await
    .unwrap()
    .0;
    assert!(
        watch.contains(
            "/discover?source=al&amp;franchise_id=100&amp;order=storylines&amp;guide=true"
        )
    );
    assert!(
        document
            .select(&selector(
                "input[name=f_order][value='storylines'][checked]"
            ))
            .next()
            .is_some()
    );
    let matching_group = document
        .select(&selector(
            "details[data-franchise-section][open]:not([hidden])",
        ))
        .next()
        .unwrap();
    assert!(
        matching_group
            .select(&selector(
                ".storyline-outline__body #franchise-release-100:not([hidden])"
            ))
            .next()
            .is_some()
    );
    assert_eq!(
        matching_group
            .select(&selector("summary [data-storyline-count]"))
            .next()
            .unwrap()
            .text()
            .collect::<String>(),
        "1 of 2 releases"
    );
    assert!(
        document
            .select(&selector(
                "details[data-franchise-section][hidden] #franchise-release-300"
            ))
            .next()
            .is_some()
    );
    assert_eq!(
        rows(storylines),
        [
            ("Prequel".into(), false, true),
            ("Original".into(), true, false),
            ("Side story".into(), false, true),
        ]
    );
}

#[test]
fn watch_order_falls_back_when_links_are_conflicting_or_outside_the_franchise() {
    let mut entries = [groups::Entry::default(), groups::Entry::default()];
    entries[0].provider_id = 1;
    entries[0].watch_predecessors = vec![2];
    entries[1].provider_id = 2;
    entries[1].watch_predecessors = vec![1];
    assert_eq!(groups::watch_sequence(&entries[..1]), None);
    assert_eq!(groups::watch_sequence(&entries), None);
}

async fn index_html(db: &SqlitePool, individual: Option<&str>, cookie: Option<&str>) -> String {
    index_html_search(db, individual, cookie, "").await
}

async fn index_html_search(
    db: &SqlitePool,
    individual: Option<&str>,
    cookie: Option<&str>,
    search: &str,
) -> String {
    filtered_index_html(db, individual, cookie, search, None).await
}

async fn filtered_index_html(
    db: &SqlitePool,
    individual: Option<&str>,
    cookie: Option<&str>,
    search: &str,
    list: Option<&str>,
) -> String {
    let mut headers = axum::http::HeaderMap::new();
    if let Some(cookie) = cookie {
        headers.insert(axum::http::header::COOKIE, cookie.parse().unwrap());
    }
    let response = super::super::pages::index(
        State(build_test_app_state(db.clone(), None)),
        axum::extract::Query(super::super::pages::LibraryIndexQuery {
            individual: individual.map(str::to_owned),
            search: (!search.is_empty()).then(|| search.to_owned()),
            list: list.map(str::to_owned),
            ..Default::default()
        }),
        headers,
        axum_htmx::HxRequest(false),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn standalone_follow_uses_identity_and_respects_release_only_views() {
    let db = in_memory_pool().await;
    crate::models::release_follows::start(&db, 100, "Shared title", false, false, false)
        .await
        .unwrap();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().to_str().unwrap();
    let other = release(&db, 200, "Shared title", path).await;
    let rows = [(other, CardProgress::default())];
    let (total, posters) = cards(&db, &rows, None, "", "recent", path).await.unwrap();
    assert_eq!(total, 2);
    let standalone = posters.iter().find(|p| p.tracked == 0).unwrap();
    assert_eq!(standalone.progress.overview_states(), "following");
    assert!(standalone.statuses.is_empty());
    assert_eq!(
        standalone.edit_follow.as_deref(),
        Some("/library/follows#follow-1")
    );
    let scope = HashSet::from([rows[0].0.id]);
    let (total, scoped) = cards(&db, &rows, Some(&scope), "", "recent", path)
        .await
        .unwrap();
    assert_eq!(total, 2);
    assert_eq!(scoped.len(), 1);
    assert!(!scoped[0].progress.following);
    assert!(
        !index_html(&db, Some("1"), None)
            .await
            .contains("Edit follow for")
    );

    // A selected season may be the only release tracked for a follow.
    sqlx::query("INSERT INTO franchise_choices(anilist_id,follow_id,title,selected) VALUES (200, 1, 'Season two', 1)")
        .execute(&db)
        .await
        .unwrap();
    let (total, joined) = cards(&db, &rows, None, "", "recent", path).await.unwrap();
    assert_eq!(total, 1);
    assert!(joined[0].progress.following);
    // A manually added, previously skipped entry doesn't become selected.
    sqlx::raw_sql(
        "DELETE FROM franchise_choices;
         UPDATE release_follows SET revision=1;
         INSERT INTO release_follow_baseline(follow_id,anilist_id) VALUES(1,200);",
    )
    .execute(&db)
    .await
    .unwrap();
    let (total, linked) = cards(&db, &rows, None, "", "recent", path).await.unwrap();
    assert_eq!(total, 1);
    assert!(
        linked[0]
            .edit_follow
            .as_deref()
            .unwrap()
            .starts_with("/library/groups/100/preview?future=1")
    );
    assert!(
        !index_html(&db, Some("1"), None)
            .await
            .contains("Selected in follow</span>")
    );
    sqlx::query("UPDATE release_follows SET tv=0")
        .execute(&db)
        .await
        .unwrap();
    let (total, stopped) = cards(&db, &rows, None, "", "recent", path).await.unwrap();
    assert_eq!(total, 1);
    assert!(!stopped[0].progress.following);
}

#[tokio::test]
async fn library_totals_stay_global_when_a_list_limits_visible_releases() {
    let db = in_memory_pool().await;
    let root = tempfile::tempdir().unwrap();
    crate::models::config::save_config(
        &db,
        &crate::models::config::Config {
            media_root: root.path().display().to_string(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let first = seed_series(&db, 101, "First").await;
    seed_series(&db, 102, "Second").await;
    crate::models::series_custom_lists::replace_for_series(
        &db,
        first,
        "anilist",
        &["Favorites".into()],
    )
    .await
    .unwrap();
    for title in ["First", "Second"] {
        let dir = root.path().join(title);
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("E01.mkv"), [0; 1024]).unwrap();
    }
    let html = filtered_index_html(&db, Some("1"), None, "", Some("Favorites")).await;
    assert!(html.contains("1 of 1 releases"));
    assert!(html.contains("2 releases</span>"));
    assert!(html.contains("2 episodes on disk"));
    assert!(html.contains("2 media files"));
    assert!(html.contains("2.0 KiB logical size"));
}

#[tokio::test]
async fn grouped_posters_are_default_and_release_mode_keeps_bulk_library_ids() {
    let db = in_memory_pool().await;
    let first = release(&db, 100, "First show", "Franchise").await;
    let second = release(&db, 200, "Second season", "Franchise").await;
    let grouped = index_html(&db, None, Some("library_view=groups")).await;
    let document = scraper::Html::parse_document(&grouped);
    let selector = |s| scraper::Selector::parse(s).unwrap();
    assert_eq!(document.select(&selector(".franchise-card")).count(), 1);
    assert_eq!(
        document
            .select(&selector(".series-card, #bulk-select-toggle"))
            .count(),
        0
    );
    assert!(grouped.contains("1 franchise &middot; 2 releases"));
    let releases = index_html(&db, Some("1"), None).await;
    let document = scraper::Html::parse_document(&releases);
    assert_eq!(document.select(&selector(".series-card")).count(), 2);
    assert_eq!(document.select(&selector(".franchise-card")).count(), 0);
    for row in [first, second] {
        assert!(releases.contains(&format!("id=\"series-{}\"", row.id)));
        assert!(releases.contains(&format!("href=\"/anime/anilist/{}\"", row.anilist_id)));
    }
    assert_eq!(document.select(&selector("#bulk-select-toggle")).count(), 1);
    let preferred = index_html(&db, None, Some("library_view=poster-releases")).await;
    assert!(preferred.contains("class=\"series-card\""));
    let explicit = index_html(&db, Some("0"), Some("library_view=poster-releases")).await;
    assert!(explicit.contains("class=\"franchise-card\""));
}

#[tokio::test]
async fn library_ratings_use_the_main_release_and_omit_unknown_scores() {
    let db = in_memory_pool().await;
    release(&db, 100, "First show", "Franchise").await;
    release(&db, 200, "Second season", "Franchise").await;
    release(&db, 300, "Unrated show", "Unrated").await;
    for (id, score) in [(100, 84), (200, 97)] {
        let mut detail = metadata_cache::get_by_provider_id(&db, id)
            .await
            .unwrap()
            .unwrap()
            .detail;
        detail.average_score = Some(score);
        metadata_cache::upsert_provider(&db, id, None, &detail)
            .await
            .unwrap();
    }
    sqlx::query("UPDATE provider_metadata_cache SET cached_at=datetime('now','-20 days') WHERE provider_id=100")
        .execute(&db)
        .await
        .unwrap();
    let badges = |html, selector| {
        let doc = scraper::Html::parse_document(html);
        let selector = scraper::Selector::parse(selector).unwrap();
        let mut ratings: Vec<_> = doc
            .select(&selector)
            .map(|el| el.text().last().unwrap_or_default().trim().to_owned())
            .collect();
        ratings.sort_unstable();
        ratings
    };
    let grouped = index_html(&db, None, None).await;
    assert_eq!(
        badges(&grouped, ".franchise-card .provider-rating"),
        ["84%"]
    );
    let individual = index_html(&db, Some("1"), None).await;
    assert_eq!(
        badges(&individual, ".series-card .provider-rating"),
        ["84%", "97%"]
    );

    let (page_id, _) = library_layout::page_for_provider(&db, 100)
        .await
        .unwrap()
        .unwrap();
    let Html(franchise) = page(
        State(build_test_app_state(db.clone(), None)),
        Path(page_id.clone()),
        Query(Default::default()),
    )
    .await
    .unwrap();
    assert_eq!(
        badges(&franchise, ".franchise-heading .provider-rating"),
        ["84%"]
    );
    assert_eq!(
        badges(&franchise, ".franchise-release-row .provider-rating"),
        ["84%", "97%"]
    );
    let Html(watch) = page(
        State(build_test_app_state(db.clone(), None)),
        Path(page_id),
        Query(FranchiseFilters {
            tab: "watch".into(),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        badges(&watch, "[data-graph-node] .provider-rating"),
        ["84%", "97%"]
    );

    let response = super::super::table::page(State(build_test_app_state(db, None)))
        .await
        .unwrap();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let table = std::str::from_utf8(&bytes).unwrap();
    assert_eq!(badges(table, "tbody .provider-rating"), ["84%", "97%"]);
}

#[tokio::test]
async fn library_review_links_count_cases_instead_of_candidates() {
    let db = in_memory_pool().await;
    let owner = release(&db, 100, "First show", "Franchise").await;
    let first = seed_review(&db, owner.id, 100, 1).await;
    let second = seed_review(&db, owner.id, 100, 1).await;
    let wrong_title =
        seed_grabbed_torrent(&db, owner.id, "wrong-title", "Another show", &[3]).await;
    crate::models::grabbed_torrents::stamp_verification(&db, wrong_title, "misgrab", "{}")
        .await
        .unwrap();
    crate::models::grabbed_torrents::set_misgrab_action(&db, wrong_title, "flagged")
        .await
        .unwrap();

    let label = "Review queue, 2 cases awaiting your decision";
    assert!(index_html(&db, Some("0"), None).await.contains(label));
    assert!(index_html(&db, Some("1"), None).await.contains(label));
    let response = super::super::table::page(State(build_test_app_state(db.clone(), None)))
        .await
        .unwrap();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(std::str::from_utf8(&bytes).unwrap().contains(label));

    let state = build_test_app_state(db.clone(), None);
    let processing = state.edition_decisions.reserve(owner.id, 1).unwrap();
    assert_eq!(
        crate::handlers::review::count::pending_count(&state).await,
        Some(1)
    );
    let (page_id, _) = library_layout::page_for_provider(&db, 100)
        .await
        .unwrap()
        .unwrap();
    let render = || {
        page(
            State(state.clone()),
            Path(page_id.clone()),
            Query(Default::default()),
        )
    };
    let html = render().await.unwrap().0;
    let cases = |html: &str| {
        scraper::Html::parse_document(html)
            .select(&scraper::Selector::parse("[data-franchise-review]").unwrap())
            .map(|link| link.attr("href").unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(cases(&html), [format!("/review/misgrabs/{wrong_title}")]);
    drop(processing);
    assert_eq!(
        cases(&render().await.unwrap().0),
        [
            format!("/system/edition-review/{second}"),
            format!("/review/misgrabs/{wrong_title}")
        ]
    );

    sqlx::query("UPDATE episode_edition_reviews SET decision='kept' WHERE id IN (?, ?)")
        .bind(first)
        .bind(second)
        .execute(&db)
        .await
        .unwrap();
    assert!(
        index_html(&db, Some("0"), None)
            .await
            .contains("Review queue, 1 case awaiting your decision")
    );

    sqlx::query("UPDATE grabbed_torrents SET reviewed_at=CURRENT_TIMESTAMP WHERE id=?")
        .bind(wrong_title)
        .execute(&db)
        .await
        .unwrap();
    assert!(
        !index_html(&db, Some("0"), None)
            .await
            .contains("library-review-link")
    );
}

#[tokio::test]
async fn poster_review_link_opens_only_held_releases_on_first_load() {
    let db = in_memory_pool().await;
    release(&db, 100, "First show", "Franchise").await;
    let second = release(&db, 200, "Second season", "Franchise").await;
    let review = seed_review(&db, second.id, 200, 2).await;
    let (page_id, _) = library_layout::page_for_provider(&db, 100)
        .await
        .unwrap()
        .unwrap();

    let html = index_html(&db, None, None).await;
    let document = scraper::Html::parse_document(&html);
    let selector = |s| scraper::Selector::parse(s).unwrap();
    let link = document
        .select(&selector(".franchise-card .franchise-status-review"))
        .next()
        .unwrap();
    let query = link.value().attr("href").unwrap();
    assert_eq!(
        query,
        format!("/franchises/{page_id}?tab=releases&f_status=review")
    );
    let query = format!("http://example.test{query}").parse().unwrap();
    let Query(filters) = Query::try_from_uri(&query).unwrap();
    let response = page(
        State(build_test_app_state(db, None)),
        Path(page_id),
        Query(filters),
    )
    .await
    .unwrap();
    let document = scraper::Html::parse_document(&response.0);
    let rows = document
        .select(&selector("[data-franchise-release]:not([hidden])"))
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].text().any(|text| text == "Second season"));
    assert_eq!(
        rows[0]
            .select(&selector("[data-franchise-review]"))
            .next()
            .unwrap()
            .value()
            .attr("href"),
        Some(format!("/system/edition-review/{review}").as_str())
    );
    assert!(
        document
            .select(&selector("input[name=f_status][checked][value=review]"))
            .next()
            .is_some()
    );
}

#[tokio::test]
async fn saved_boundaries_hold_across_an_untracked_bridge_and_follow_preview() {
    let db = in_memory_pool().await;
    let first = release(&db, 100, "First show", "First").await;
    let second = release(&db, 200, "Second show", "Second").await;
    for (id, peer) in [(100, 150), (150, 200)] {
        let detail = anilist::parse_media_node(&json!({"id":id,"title":{"english":format!("Title {id}")},"type":"ANIME","relations":{"edges":[{"relationType":"SEQUEL","node":{"id":peer,"type":"ANIME","title":{"english":format!("Title {peer}")}}}]}})).unwrap();
        metadata_cache::upsert_provider(&db, id, None, &detail)
            .await
            .unwrap();
    }
    let releases = vec![
        (first, CardProgress::default()),
        (second, CardProgress::default()),
    ];
    let (total, cards) = cards(&db, &releases, None, "", "title_asc", "")
        .await
        .unwrap();
    assert_eq!(total, 2);
    assert!(cards.iter().all(|c| c.tracked == 1));
    let preview = groups::preview::page(
        State(db.clone()),
        axum::extract::Path(100),
        axum::extract::Query(vec![]),
    )
    .await
    .unwrap()
    .0;
    assert!(
        !preview.contains("/anime/anilist/150"),
        "A shared outside release must not be assigned to an arbitrary parent"
    );
    assert!(!preview.contains("/anime/anilist/200"));
    assert!(
        crate::models::release_follows::list(&db)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn untracked_child_links_to_saved_parent_and_mal_identity_keeps_its_page() {
    let db = in_memory_pool().await;
    release(&db, 100, "Main title", "Parent").await;
    let detail = anilist::parse_media_node(&json!({"id":100,"type":"ANIME","title":{"english":"Main title"},"relations":{"edges":[{"relationType":"SEQUEL","node":{"id":200,"type":"ANIME","title":{"english":"Upcoming sequel"}}}]}})).unwrap();
    metadata_cache::upsert_provider(&db, 100, None, &detail)
        .await
        .unwrap();
    let parent = library_layout::page_for_provider(&db, 100)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(parent_for_provider(&db, 200).await.unwrap(), Some(parent));
    let row = seed_series(&db, -800, "MAL release").await;
    sqlx::query("UPDATE series SET mal_id=800 WHERE id=?")
        .bind(row)
        .execute(&db)
        .await
        .unwrap();
    let detail = anilist::parse_media_node(
        &json!({"id":8000,"idMal":800,"type":"ANIME","title":{"english":"MAL release"}}),
    )
    .unwrap();
    metadata_cache::upsert_provider(&db, 8000, Some(800), &detail)
        .await
        .unwrap();
    let mut tx = db.begin().await.unwrap();
    library_layout::record_move(&mut tx, row, "MAL parent/MAL release")
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let page_id = library_layout::page_for_provider(&db, -800)
        .await
        .unwrap()
        .unwrap()
        .0;
    let response = page(
        State(build_test_app_state(db, None)),
        Path(page_id),
        Query(Default::default()),
    )
    .await
    .unwrap();
    assert!(response.0.contains("/anime/mal/800"));
}

#[tokio::test]
async fn individual_search_retains_all_cards_when_toggling_or_reloading_a_filtered_view() {
    let db = in_memory_pool().await;
    let first = release(&db, 100, "First show", "Parent").await;
    release(&db, 200, "Second season", "Parent").await;
    let html =
        index_html_search(&db, Some("1"), Some("library_view=poster"), "Second season").await;
    let doc = scraper::Html::parse_document(&html);
    let selector = |value| scraper::Selector::parse(value).unwrap();
    assert_eq!(doc.select(&selector(".series-card")).count(), 2);
    let hidden_selector = scraper::Selector::parse(&format!("#series-{}", first.id)).unwrap();
    let hidden = doc.select(&hidden_selector).next().unwrap();
    assert_eq!(hidden.value().attr("style"), Some("display: none"));
    let html = index_html_search(&db, Some("1"), None, "No matching title").await;
    let doc = scraper::Html::parse_document(&html);
    assert_eq!(doc.select(&selector(".series-card")).count(), 2);
    assert_eq!(
        doc.select(&selector("#library-grid"))
            .next()
            .unwrap()
            .value()
            .attr("style"),
        Some("display: none")
    );
    assert!(
        doc.select(&selector("#library-search-empty"))
            .next()
            .unwrap()
            .value()
            .attr("style")
            .is_none()
    );
}

#[tokio::test]
async fn grouping_preference_survives_the_table_and_query_values_override_it() {
    let db = in_memory_pool().await;
    release(&db, 100, "First show", "Parent").await;
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        axum::http::header::COOKIE,
        "library_view=table; library_individual=1".parse().unwrap(),
    );
    let response = super::super::pages::index(
        State(build_test_app_state(db.clone(), None)),
        axum::extract::Query(super::super::pages::LibraryIndexQuery {
            view: Some("poster".into()),
            ..Default::default()
        }),
        headers,
        axum_htmx::HxRequest(false),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get_all(axum::http::header::SET_COOKIE)
            .iter()
            .count(),
        2
    );
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(
        String::from_utf8(bytes.to_vec())
            .unwrap()
            .contains("class=\"series-card\"")
    );
    let explicit = index_html(&db, Some("0"), Some("library_individual=1")).await;
    assert!(explicit.contains("class=\"franchise-card\""));
}

/// Local, isolated browser fixture. It has no download clients, background jobs,
/// account data, or live-library connection. Start explicitly for visual QA.
#[tokio::test]
#[ignore]
async fn navigation_browser_preview() {
    if std::env::var("RYOKAN_NAVIGATION_PREVIEW").as_deref() != Ok("1") {
        return;
    }
    let db = in_memory_pool().await;
    let temp = tempfile::tempdir().unwrap();
    config::save_config(
        &db,
        &config::Config {
            media_root: temp.path().to_string_lossy().into_owned(),
            title_language: "english".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    for (id, title, root, kind, episodes, have) in [
        (1500, "Black Clover", "Black Clover", "TV", 12, 12),
        (1501, "Black Clover Season 2", "Black Clover", "TV", 12, 11),
        (100, "Bakemonogatari", "Monogatari", "TV", 15, 15),
        (200, "Nisemonogatari", "Monogatari", "TV", 11, 8),
        (
            300,
            "Kizumonogatari Part 1 - Tekketsu",
            "Monogatari",
            "MOVIE",
            1,
            1,
        ),
        (
            400,
            "Demon Slayer - Kimetsu no Yaiba",
            "Demon Slayer",
            "TV",
            26,
            26,
        ),
        (
            500,
            "Demon Slayer - Kimetsu no Yaiba - The Movie - Mugen Train",
            "Demon Slayer",
            "MOVIE",
            1,
            0,
        ),
        (600, "BOCCHI THE ROCK!", "BOCCHI THE ROCK!", "TV", 12, 12),
        (19603, "Main Fate story", "Fate", "TV", 12, 1),
        (97815, "First Order", "Fate", "SPECIAL", 1, 1),
        (103276, "Camelot I", "Fate", "MOVIE", 1, 0),
        (116756, "Solomon", "Fate", "MOVIE", 1, 1),
        (
            800,
            "Delicious in Dungeon",
            "Delicious in Dungeon",
            "TV",
            24,
            0,
        ),
        (
            900,
            "Delicious in Dungeon Season 2",
            "Delicious in Dungeon",
            "TV",
            12,
            0,
        ),
        (
            1000,
            "A partially monitored season",
            "Partial monitoring",
            "TV",
            6,
            2,
        ),
        (
            1100,
            "A monitored movie",
            "Partial monitoring",
            "MOVIE",
            1,
            0,
        ),
    ] {
        let row = release(&db, id, title, root).await;
        let folder = format!("{root}/{title}");
        sqlx::query("UPDATE series SET title_english=?,folder_name=?,format=?,episodes=?,status='FINISHED',monitor_mode='all',added_at='2026-11-08 12:00:00',cover_url=? WHERE id=?")
            .bind(title).bind(&folder).bind(kind).bind(episodes).bind(format!("/preview/poster/{id}")).bind(row.id).execute(&db).await.unwrap();
        let wanted = if id == 800 {
            0
        } else if id == 1000 {
            4
        } else {
            episodes
        };
        let states = (1..=episodes)
            .map(
                |episode_number| crate::models::monitoring::EpisodeMonitorState {
                    episode_number,
                    monitored: episode_number <= wanted,
                },
            )
            .collect::<Vec<_>>();
        crate::models::monitoring::replace_series_states(&db, row.id, &states)
            .await
            .unwrap();
        if id == 800 {
            sqlx::query("UPDATE series SET monitor_mode='none' WHERE id=?")
                .bind(row.id)
                .execute(&db)
                .await
                .unwrap();
        }
        if id == 900 {
            sqlx::query("UPDATE series SET status='NOT_YET_RELEASED',season_year=2099 WHERE id=?")
                .bind(row.id)
                .execute(&db)
                .await
                .unwrap();
            let detail = anilist::parse_media_node(&json!({"id":id,"type":"ANIME","title":{"english":title},"format":kind,"episodes":episodes,"status":"NOT_YET_RELEASED","seasonYear":2099,"startDate":{"year":2099,"month":6},"coverImage":{"large":format!("/preview/poster/{id}")}})).unwrap();
            metadata_cache::upsert_provider(&db, id, None, &detail)
                .await
                .unwrap();
        }
        if id == 1501 {
            sqlx::query("INSERT INTO episode_airings(series_id,episode,airing_at,duration_minutes) VALUES(?,12,1767268800,24)")
                .bind(row.id)
                .execute(&db)
                .await
                .unwrap();
        }
        if id == 1000 {
            seed_grabbed_torrent(&db, row.id, "active", "Episode", &[3]).await;
        }
        std::fs::create_dir_all(temp.path().join(&folder)).unwrap();
        for ep in 1..=have {
            std::fs::write(
                temp.path()
                    .join(&folder)
                    .join(format!("Show - S01E{ep:02}.mkv")),
                b"fixture",
            )
            .unwrap();
        }
        if id == 200 {
            seed_review(&db, row.id, id, 7).await;
        }
    }
    let detail = anilist::parse_media_node(&json!({"id":600,"type":"ANIME","title":{"english":"BOCCHI THE ROCK!"},"relations":{"edges":[{"relationType":"SEQUEL","node":{"id":700,"type":"ANIME","title":{"english":"BOCCHI THE ROCK! Season 2"},"format":"TV","status":"NOT_YET_RELEASED","seasonYear":2027,"coverImage":{"large":"/preview/poster/700"}}}]}})).unwrap();
    metadata_cache::upsert_provider(&db, 600, None, &detail)
        .await
        .unwrap();
    let detail = anilist::parse_media_node(&json!({"id":100,"type":"ANIME","title":{"english":"Bakemonogatari"},"relations":{"edges":[{"relationType":"SIDE_STORY","node":{"id":1200,"type":"ANIME","title":{"english":"Monogatari Side Story","romaji":"Koyomi history"},"format":"OVA","status":"FINISHED","seasonYear":2019,"coverImage":{"large":"/preview/poster/1200"}}},{"relationType":"SEQUEL","node":{"id":1300,"type":"ANIME","title":{"english":"Monogatari Future Season"},"format":"ONA","status":"NOT_YET_RELEASED","seasonYear":2099,"coverImage":{"large":"/preview/poster/1300"}}}]}})).unwrap();
    metadata_cache::upsert_provider(&db, 100, None, &detail)
        .await
        .unwrap();
    crate::models::release_follows::start(&db, 100, "Monogatari", true, true, false)
        .await
        .unwrap();
    async fn poster(Path(id): Path<String>) -> impl axum::response::IntoResponse {
        // Deliberately stylized fixture covers; these are not provider artwork.
        (
            [(axum::http::header::CONTENT_TYPE, "image/svg+xml")],
            format!(
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="320" height="480" viewBox="0 0 320 480"><rect width="320" height="480" fill="#303044"/><circle cx="250" cy="110" r="140" fill="#777082"/><path d="M0 390L160 160l160 230v90H0" fill="#20232c"/><text x="24" y="430" fill="#eee" font-family="sans-serif" font-size="24">RELEASE {id}</text></svg>"##
            ),
        )
    }
    let state = build_test_app_state(db.clone(), None);
    let router = axum::Router::new()
        .route("/", axum::routing::get(super::super::pages::index))
        .route("/franchises/{id}", axum::routing::get(page))
        .route("/wanted", axum::routing::get(crate::handlers::wanted::page))
        .route(
            "/calendar",
            axum::routing::get(crate::handlers::calendar::page),
        )
        .route("/library/groups", axum::routing::get(groups::page))
        .route(
            "/library/table",
            axum::routing::get(super::super::table::page),
        )
        .route(
            "/library/groups/{seed}/preview",
            axum::routing::get(groups::preview::page),
        )
        .route(
            "/library/groups/{seed}/follow",
            axum::routing::post(groups::follow::save),
        )
        .route("/preview/poster/{id}", axum::routing::get(poster))
        .route(
            "/system/edition-review/{id}",
            axum::routing::get(crate::handlers::edition_review::page)
                .post(crate::handlers::edition_review::decide),
        )
        .merge(super::super::detail::routes())
        .nest_service("/static", tower_http::services::ServeDir::new("static"))
        .with_state(state);
    let port = std::env::var("RYOKAN_NAVIGATION_PREVIEW_PORT").unwrap_or_else(|_| "18979".into());
    let address = format!("127.0.0.1:{port}");
    let listener = tokio::net::TcpListener::bind(&address).await.unwrap();
    if std::env::var_os("RYOKAN_PLAYWRIGHT_MODULE").is_some() {
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let result = tokio::process::Command::new("node")
            .arg("tests/library_navigation_browser.mjs")
            .arg(format!("http://{address}"))
            .status()
            .await
            .unwrap();
        server.abort();
        assert!(result.success());
        return;
    }
    println!("Franchise fixture ready at http://{address}");
    axum::serve(listener, router).await.unwrap();
}

#[tokio::test]
async fn editorial_names_preserve_folder_identity_search_and_custom_names() {
    let db = in_memory_pool().await;
    let original = "KONOSUBA -God’s blessing on this wonderful world!";
    let first = release(&db, 21202, original, original).await;
    let saved = library_layout::page_for_provider(&db, 21202)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.1, original);
    assert_eq!(
        parent_for_provider(&db, 21202).await.unwrap().unwrap(),
        (saved.0, "KonoSuba".into())
    );
    let library = vec![(first, CardProgress::default())];
    for search in ["KonoSuba", "on this wonderful world"] {
        let (_, cards) = cards(&db, &library, None, search, "title_asc", "")
            .await
            .unwrap();
        assert_eq!(
            cards.iter().find(|card| card.matches_search).unwrap().title,
            "KonoSuba"
        );
    }
    let entries = vec![groups::Entry::titled(
        19603,
        "Fate/stay night: Unlimited Blade Works".into(),
    )];
    assert_eq!(
        groups::curated_title(&entries, Some("Fate+stay night")),
        Some("Fate")
    );
    assert_eq!(
        groups::curated_title(&entries, Some("Our movie nights")),
        None
    );
}
