mod adaptations;
mod first_watch_flow;
mod orientation;
mod paths;
mod suggested_order;

use super::*;
use crate::{
    models::monitoring,
    test_support::{build_test_app_state, in_memory_pool, seed_series},
};
use axum::{
    body::{Body, to_bytes},
    http::{Request, header},
};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tower::ServiceExt;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_partial_json, body_string_contains, method},
};

const NEW: i64 = 910_021;
const TRACKED: i64 = 910_022;
const OTHER: i64 = 910_023;
const UPCOMING: i64 = 910_024;
const QUERY: &str = "Fixture choices";
const ORIGINAL: &str = "Ada Orbit";
const SEQUEL: &str = "Ada Orbit Season 2";
const UNRELATED: &str = "Separate fixture";
const SHARED_MAL_ID: i64 = 610_024;

fn provider_entry(id: i64, title: &str) -> Value {
    json!({
        "id": id,
        "title": {"english": title, "romaji": title},
        "type": "ANIME",
        "format": "TV",
        "status": "FINISHED",
        "episodes": 2,
        "seasonYear": 2022
    })
}

async fn cache(db: &SqlitePool, id: i64, title: &str) {
    let detail = anilist::parse_media_node(&provider_entry(id, title)).unwrap();
    metadata_cache::upsert_provider(db, id, None, &detail)
        .await
        .unwrap();
}

async fn request(state: &AppState, uri: &str, form: Option<&str>) -> Response {
    let request = Request::builder().uri(uri);
    let request = if let Some(form) = form {
        request
            .method("POST")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form.to_owned()))
    } else {
        request.body(Body::empty())
    }
    .unwrap();
    detail::routes()
        .with_state(state.clone())
        .oneshot(request)
        .await
        .unwrap()
}

async fn html(response: Response) -> String {
    assert_eq!(response.status(), StatusCode::OK);
    String::from_utf8(
        to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

fn add_links(page: &str, selector: &str) -> Vec<reqwest::Url> {
    let document = scraper::Html::parse_document(page);
    let links = scraper::Selector::parse(selector).unwrap();
    let base = reqwest::Url::parse("http://localhost").unwrap();
    document
        .select(&links)
        .map(|link| base.join(link.value().attr("href").unwrap()).unwrap())
        .collect()
}

fn parameter<'a>(link: &'a reqwest::Url, name: &str) -> Option<std::borrow::Cow<'a, str>> {
    link.query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value)
}

fn link_id(link: &reqwest::Url, name: &str) -> Option<i64> {
    parameter(link, name).map(|id| id.parse().unwrap())
}

fn request_uri(link: &reqwest::Url) -> String {
    format!("{}?{}", link.path(), link.query().unwrap())
}

async fn assert_no_additions(db: &SqlitePool) {
    for table in [
        "series",
        "episode_monitor_state",
        "release_follows",
        "grabbed_torrents",
    ] {
        let count: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
                .fetch_one(db)
                .await
                .unwrap();
        assert_eq!(count, 0, "unexpected rows in {table}");
    }
}

#[tokio::test]
async fn setup_from_cached_provider_does_not_add_or_monitor() {
    let db = in_memory_pool().await;
    cache(&db, NEW, "New fixture").await;
    let state = build_test_app_state(db.clone(), None);

    let page = html(
        request(
            &state,
            &format!("/library/add?provider_id={NEW}&q=Fixture%20choices&source=al"),
            None,
        )
        .await,
    )
    .await;

    assert!(page.contains("Set up release"));
    assert!(page.contains("New fixture"));
    assert!(page.contains(&format!("href=\"/anime/anilist/{NEW}\"")));
    assert!(page.contains("name=\"monitor_mode\""));
    assert!(page.contains("Search after adding"));
    let document = scraper::Html::parse_document(&page);
    let choice = scraper::Selector::parse("input[name='configure_follow']").unwrap();
    assert!(
        document
            .select(&choice)
            .next()
            .is_some_and(|field| field.value().attr("checked").is_none())
    );
    assert!(page.contains("Back to search"));
    assert_no_additions(&db).await;
}

#[tokio::test]
async fn save_existing_release_redirects_without_changing_monitoring() {
    let db = in_memory_pool().await;
    let id = seed_series(&db, TRACKED, "Tracked fixture").await;
    series::update_monitor_mode_with_override(&db, id, "future", true)
        .await
        .unwrap();
    monitoring::replace_series_states(
        &db,
        id,
        &[monitoring::EpisodeMonitorState {
            episode_number: 2,
            monitored: true,
        }],
    )
    .await
    .unwrap();
    let state = build_test_app_state(db.clone(), None);
    let form =
        format!("provider_id={TRACKED}&q=Fixture&source=al&monitor_mode=all&search_now=true");

    let response = request(&state, "/library/add", Some(&form)).await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], detail::path(TRACKED));
    let row = series::get_by_id(&db, id).await.unwrap().unwrap();
    assert_eq!(row.monitor_mode_enum(), MonitorMode::Future);
    assert!(row.monitor_mode_manual_override);
    assert_eq!(
        monitoring::get_monitored_episode_numbers(&db, id)
            .await
            .unwrap(),
        [2]
    );
    assert_eq!(crate::test_support::count_series(&db).await, 1);
}

#[tokio::test]
async fn add_then_follow_uses_the_saved_franchise_and_does_not_start_following() {
    let db = in_memory_pool().await;
    sqlx::query("UPDATE library_path_policy SET enabled=1 WHERE id=1")
        .execute(&db)
        .await
        .unwrap();
    cache(&db, NEW, "New fixture").await;
    cache(&db, OTHER, UNRELATED).await;
    let state = build_test_app_state(db.clone(), None);
    let form = format!(
        "provider_id={NEW}&franchise_id={OTHER}&q=&source=al&monitor_mode=none&configure_follow=true"
    );

    let response = request(&state, "/library/add", Some(&form)).await;

    let (page_id, _) = crate::models::library_layout::page_for_provider(&db, NEW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[header::LOCATION],
        format!("/franchises/{page_id}?tab=settings#franchise-future-releases")
    );
    let row = series::get_by_anilist_id(&db, NEW).await.unwrap().unwrap();
    assert_eq!(row.monitor_mode_enum(), MonitorMode::None);
    assert_eq!(crate::test_support::count_series(&db).await, 1);
    assert!(
        crate::models::release_follows::list(&db)
            .await
            .unwrap()
            .is_empty()
    );
    let grabs: i64 = sqlx::query_scalar("SELECT count(*) FROM grabbed_torrents")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(grabs, 0);
}

#[tokio::test]
async fn add_selected_with_follow_setup_supports_flat_libraries() {
    let db = in_memory_pool().await;
    sqlx::query("UPDATE library_path_policy SET enabled=0 WHERE id=1")
        .execute(&db)
        .await
        .unwrap();
    cache(&db, NEW, "New fixture").await;
    let state = build_test_app_state(db.clone(), None);
    let form = format!(
        "franchise_id={NEW}&q=&source=al&monitor_mode=none&configure_follow=true&release={NEW}"
    );

    let response = request(&state, "/discover/add-releases", Some(&form)).await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[header::LOCATION],
        format!("/library/groups/{NEW}/preview?future=1")
    );
    let row = series::get_by_anilist_id(&db, NEW).await.unwrap().unwrap();
    assert_eq!(row.monitor_mode_enum(), MonitorMode::None);
    assert_eq!(row.folder_name, "New fixture");
    assert!(
        crate::models::release_follows::list(&db)
            .await
            .unwrap()
            .is_empty()
    );

    let discover =
        html(request(&state, &format!("/discover?franchise_id={NEW}"), None).await).await;
    assert!(discover.contains("Franchise follow settings"));
    assert!(discover.contains(&format!("/library/groups/{NEW}/preview?future=1")));
}

#[tokio::test]
async fn invalid_monitoring_mode_does_not_add_the_release() {
    let db = in_memory_pool().await;
    cache(&db, NEW, "New fixture").await;
    let state = build_test_app_state(db.clone(), None);
    let form = format!("provider_id={NEW}&q=Fixture&source=al&monitor_mode=invalid");

    let response = request(&state, "/library/add", Some(&form)).await;

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_no_additions(&db).await;
}

#[tokio::test]
async fn discover_keeps_search_available_without_a_calendar_snapshot() {
    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    let page = html(request(&state, "/discover", None).await).await;
    assert!(page.contains("Upcoming anime"));
    assert!(page.contains("No dated premieres are available"));
    assert!(page.contains("action=\"/discover\" method=\"get\""));
    assert_no_additions(&db).await;
}

#[tokio::test]
async fn quick_preview_reads_the_exact_release_and_retains_its_franchise_context() {
    let db = in_memory_pool().await;
    let root = provider_entry(TRACKED, ORIGINAL);
    let mut movie = provider_entry(NEW, "Ada Orbit at the Cinema");
    movie["format"] = json!("MOVIE");
    movie["averageScore"] = json!(88);
    movie["genres"] = json!(["Mystery", "Drama", "Fantasy"]);
    movie["startDate"] = json!({"year":2099,"month":4,"day":2});
    movie["description"] = json!("<p>The astronomers &amp; the archivist meet.</p>");
    movie["relations"]["edges"] = json!([{"relationType":"PARENT","node":root}]);
    let exact = anilist::parse_media_node(&movie).unwrap();
    metadata_cache::upsert_provider(&db, NEW, None, &exact)
        .await
        .unwrap();
    let state = build_test_app_state(db.clone(), None);
    let preview = html(request(&state, &format!("/discover/preview/{NEW}"), None).await).await;
    assert!(preview.contains("data-preview-title=\"Ada Orbit at the Cinema\""));
    assert!(preview.contains("Part of · Ada Orbit"));
    let document = scraper::Html::parse_fragment(&preview);
    let synopsis = scraper::Selector::parse(".discover-preview-synopsis").unwrap();
    assert_eq!(
        document
            .select(&synopsis)
            .next()
            .unwrap()
            .text()
            .collect::<String>(),
        "The astronomers & the archivist meet."
    );
    assert!(preview.contains("Premiere · Apr 2, 2099"));
    assert!(preview.contains("88%"));
    for genre in ["Mystery", "Drama", "Fantasy"] {
        assert!(preview.contains(&format!("<li>{genre}</li>")));
    }
    assert!(!preview.contains("<form"));
    assert_eq!(
        request(&state, "/discover/preview/0", None).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_no_additions(&db).await;
}

#[tokio::test]
async fn orders_releases_across_formats_and_keeps_unknown_watch_positions_separate() {
    let db = in_memory_pool().await;
    let root = provider_entry(TRACKED, ORIGINAL);
    let mut film = provider_entry(OTHER, "Ada Orbit Compilation");
    film["format"] = json!("MOVIE");
    film["startDate"] = json!({"year":2023,"month":4});
    film["relations"]["edges"] = json!([{"relationType":"PARENT","node":root.clone()}]);
    let mut prequel = provider_entry(NEW, "Ada Orbit Origins");
    prequel["startDate"] = json!({"year":2024,"month":2,"day":1});
    prequel["relations"]["edges"] = json!([{"relationType":"SEQUEL","node":root.clone()}]);
    for item in [root, film, prequel] {
        let detail = anilist::parse_media_node(&item).unwrap();
        metadata_cache::upsert_provider(&db, detail.id, None, &detail)
            .await
            .unwrap();
    }
    let state = build_test_app_state(db, None);
    let path = format!("/discover?franchise_id={TRACKED}");
    let timeline = html(request(&state, &format!("{path}&order=branches"), None).await).await;
    assert!(timeline.contains("id=\"discover-branch-map\""));
    let focused = html(
        request(
            &state,
            &format!("{path}&order=branches&branch={TRACKED}"),
            None,
        )
        .await,
    )
    .await;
    assert!(focused.contains("Related to"));
    let premiere = html(request(&state, &format!("{path}&order=premiere"), None).await).await;
    let release_ids = |page: &str, selector: &str| {
        add_links(page, selector)
            .iter()
            .map(|url| link_id(url, "provider_id").unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        release_ids(&premiere, ".add-anime-results .anilist-title-link"),
        [TRACKED, OTHER, NEW]
    );
    assert!(premiere.contains("Related to <a"));
    assert!(premiere.contains("Premiere · April 2023 (day TBA)"));

    let watch = html(request(&state, &format!("{path}&order=watch"), None).await).await;
    assert_eq!(
        release_ids(
            &watch,
            "[aria-labelledby='discover-releases-watch'] .anilist-title-link"
        ),
        [NEW, TRACKED]
    );
    assert_eq!(
        release_ids(
            &watch,
            "[aria-labelledby='discover-releases-other'] .anilist-title-link"
        ),
        [OTHER]
    );
    let selection =
        html(request(&state, &format!("{path}&order=watch&select=true"), None).await).await;
    assert!(selection.contains("name=\"order\" value=\"watch\""));
    assert!(selection.contains("No known watch position"));
    assert!(!selection.contains("aria-label=\"Release order\""));

    let mut branch = provider_entry(UPCOMING, "Ada Orbit Branch");
    branch["relations"]["edges"] = json!([{
        "relationType": "PREQUEL", "node": provider_entry(NEW, "Ada Orbit Origins")
    }]);
    let detail = anilist::parse_media_node(&branch).unwrap();
    metadata_cache::upsert_provider(&state.db, detail.id, None, &detail)
        .await
        .unwrap();
    let ambiguous = html(request(&state, &format!("{path}&order=watch"), None).await).await;
    assert!(ambiguous.contains("A single watch sequence is unavailable."));
    assert!(!ambiguous.contains("Known watch sequence"));
    assert_eq!(
        release_ids(&ambiguous, ".add-anime-results .anilist-title-link").len(),
        4
    );

    let storylines = html(request(&state, &format!("{path}&order=storylines"), None).await).await;
    let releases = release_ids(&storylines, ".add-anime-results .anilist-title-link");
    assert_eq!(releases.len(), 4);
    assert_eq!(
        releases.into_iter().collect::<HashSet<_>>(),
        HashSet::from([TRACKED, NEW, OTHER, UPCOMING])
    );
    assert!(storylines.contains("Preview watch guide"));
}

#[tokio::test]
async fn branch_map_keeps_exact_focus_and_deduplicates_direct_connections() {
    use super::super::groups::{self, storylines};

    let db = in_memory_pool().await;
    let relations: [(i64, &[(&str, i64)]); 9] = [
        (101, &[("SIDE_STORY", 105), ("SPIN_OFF", 109)]),
        (102, &[("PREQUEL", 101)]),
        (103, &[("PREQUEL", 102)]),
        (
            104,
            &[
                ("FULL_STORY", 101),
                ("FULL_STORY", 102),
                ("FULL_STORY", 102),
                ("FULL_STORY", 103),
                ("ALTERNATIVE", 103),
                ("PARENT", 103),
            ],
        ),
        (105, &[]),
        (106, &[("PREQUEL", 103)]),
        (107, &[("PREQUEL", 103)]),
        (108, &[("PARENT", 104)]),
        (109, &[]),
    ];
    let node = |id| provider_entry(id, &format!("Release {id}"));
    for (id, links) in relations {
        let mut item = node(id);
        item["relations"]["edges"] = json!(
            links
                .iter()
                .map(|&(kind, peer)| json!({"relationType": kind, "node": node(peer)}))
                .collect::<Vec<_>>()
        );
        let detail = anilist::parse_media_node(&item).unwrap();
        metadata_cache::upsert_provider(&db, id, None, &detail)
            .await
            .unwrap();
    }
    let groups = groups::load_groups(&db, false, Some((101, "Release 101")))
        .await
        .unwrap();
    let entries = groups.groups[0].entries.as_slice();
    let sections = storylines::sections(entries);
    let edges = storylines::branches::timeline_edges(entries, &sections);
    let mut view = AddPage::new(&config::Config::default(), String::new(), "al", Some(101));
    let build = |view: &AddPage, representative| {
        branch_map::build(
            entries,
            &sections,
            &edges,
            &view.branch_navigation(101),
            representative,
            |entry| discovery::release_href(view, 101, entry),
            discovery::cover,
        )
        .unwrap()
    };
    view.set_order(ReleaseOrder::Branches, None);
    let default = build(&view, 102);
    assert_eq!(default.focus, 101);
    assert_eq!(
        default
            .choices
            .iter()
            .map(|choice| choice.id)
            .collect::<Vec<_>>(),
        [101, 102, 103, 104, 105, 106, 107, 108, 109]
    );

    view.set_order(ReleaseOrder::Branches, Some(102));
    let map = build(&view, 101);
    assert_eq!(map.focus, 102);
    assert_eq!(map.focused.id, 102);
    assert_eq!(map.storyline_head, 101);
    assert_eq!(
        map.sequence
            .iter()
            .map(|release| (release.id, release.active))
            .collect::<Vec<_>>(),
        [(101, false), (102, true), (103, false)]
    );
    let [group] = map.groups.as_slice() else {
        panic!("Only the direct recap belongs here");
    };
    assert_eq!(group.label, "Recaps");
    let [recap] = group.cards.as_slice() else {
        panic!("Render the recap only once");
    };
    assert_eq!(recap.release.id, 104);
    assert_eq!(
        recap.release.focus_href,
        format!("{}#discover-branch-map", view.branch_path(101, 104))
    );
    assert_eq!(
        recap
            .edges
            .iter()
            .map(|edge| (edge.label, edge.target_title.as_str(), edge.solid))
            .collect::<Vec<_>>(),
        [
            ("Recap of", "Release 101", false),
            ("Recap of", "Release 102", false),
            ("Recap of", "Release 103", false),
            ("Alternative to", "Release 103", false),
        ]
    );
    assert_eq!(
        recap.edges[2].target_href,
        format!("{}#discover-branch-map", view.branch_path(101, 103))
    );
    let lookup = reqwest::Url::parse(&format!("http://localhost{}", map.anisearch_path)).unwrap();
    assert_eq!(
        parameter(&lookup, "exclude").as_deref(),
        Some("101,102,103,104")
    );

    view.set_order(ReleaseOrder::Branches, Some(103));
    let fork = build(&view, 101);
    assert_eq!(
        fork.sequence.iter().map(|item| item.id).collect::<Vec<_>>(),
        [101, 102, 103]
    );
    assert_eq!(fork.graph.timeline, Timeline::Sequence);
    assert!(fork.graph.guidance.as_ref().unwrap().next.is_none());
    let continuation = &fork.groups[0];
    assert_eq!(continuation.label, "Prequels and sequels");
    assert_eq!(
        continuation
            .cards
            .iter()
            .map(|card| card.release.id)
            .collect::<Vec<_>>(),
        [106, 107]
    );
    for card in &continuation.cards {
        let [edge] = card.edges.as_slice() else {
            panic!("Expected one continuation edge");
        };
        assert_eq!(
            (edge.label, edge.target_title.as_str(), edge.solid),
            ("Sequel to", "Release 103", true)
        );
    }

    view.set_order(ReleaseOrder::Branches, Some(104));
    let recap = build(&view, 101);
    assert!(recap.groups.iter().all(|group| group.label != "Recaps"));
    let originals = recap
        .groups
        .iter()
        .find(|group| group.label == "Original releases")
        .unwrap();
    assert_eq!(
        originals
            .cards
            .iter()
            .map(|card| card.release.id)
            .collect::<Vec<_>>(),
        [101, 102, 103]
    );
    assert_eq!(originals.cards[0].edges[0].label, "Original release for");
    let other = recap
        .groups
        .iter()
        .find(|group| group.label == "Other connections")
        .unwrap();
    let [card] = other.cards.as_slice() else {
        panic!("Expected the standalone generic connection");
    };
    assert_eq!(card.release.id, 108);
    let [edge] = card.edges.as_slice() else {
        panic!("Expected one generic edge");
    };
    assert_eq!(edge.label, "Related to");

    view.set_order(ReleaseOrder::Branches, Some(109));
    let spin_off = build(&view, 101);
    let [parents] = spin_off.groups.as_slice() else {
        panic!("Expected the spin-off's parent group");
    };
    assert_eq!(parents.label, "Parent releases");
    assert_eq!(parents.cards[0].release.id, 101);
    assert_eq!(parents.cards[0].edges[0].label, "Parent of spin-off");
}

#[tokio::test]
async fn selects_only_untracked_releases_in_the_requested_storyline() {
    const EXTRA: i64 = 910_025;
    let db = in_memory_pool().await;
    seed_series(&db, TRACKED, ORIGINAL).await;
    let root = provider_entry(TRACKED, ORIGINAL);
    let mut first = provider_entry(NEW, "Ada Orbit Red Route");
    first["relations"]["edges"] = json!([{"relationType":"PREQUEL","node":root.clone()}]);
    let mut next = provider_entry(UPCOMING, "Ada Orbit Red Route Finale");
    next["relations"]["edges"] = json!([{"relationType":"PREQUEL","node":first.clone()}]);
    let mut other = provider_entry(OTHER, "Ada Orbit Blue Route");
    other["relations"]["edges"] = json!([
        {"relationType":"PREQUEL","node":root.clone()},
        {"relationType":"ALTERNATIVE","node":next.clone()}
    ]);
    let mut extra = provider_entry(EXTRA, "Ada Orbit Short");
    extra["relations"]["edges"] = json!([{"relationType":"FULL_STORY","node":next.clone()}]);
    for item in [root, first, next, other, extra] {
        let detail = anilist::parse_media_node(&item).unwrap();
        metadata_cache::upsert_provider(&db, detail.id, None, &detail)
            .await
            .unwrap();
    }
    let state = build_test_app_state(db.clone(), None);
    let base = format!("/discover?franchise_id={TRACKED}&order=storylines");
    let browse = html(request(&state, &base, None).await).await;
    let links = add_links(&browse, ".discover-storyline-action a");
    assert_eq!(
        links
            .iter()
            .filter_map(|url| link_id(url, "storyline"))
            .collect::<HashSet<_>>(),
        HashSet::from([NEW, OTHER])
    );
    assert!(browse.contains(&format!(
        "Continues from <a href=\"#discover-release-{TRACKED}\""
    )));
    let outlines = scraper::Selector::parse("details.storyline-outline").unwrap();
    let summary = scraper::Selector::parse("summary").unwrap();
    let count = scraper::Selector::parse("summary .storyline-outline__count").unwrap();
    let rows = scraper::Selector::parse(".anilist-result").unwrap();
    let document = scraper::Html::parse_document(&browse);
    let sections: Vec<_> = document.select(&outlines).collect();
    assert_eq!(sections.len(), 4);
    for outline in sections {
        assert!(outline.value().attr("open").is_none());
        let title = outline.select(&summary).next().unwrap();
        assert!(title.select(&rows).next().is_none());
        let release_count = outline.select(&rows).count();
        let reported = outline.select(&count).next().unwrap().inner_html();
        assert_eq!(
            reported.split_whitespace().next().unwrap(),
            release_count.to_string()
        );
    }

    let choose =
        html(request(&state, &format!("{base}&select=true&storyline={NEW}"), None).await).await;
    let checked = scraper::Selector::parse("input[name='release'][checked]").unwrap();
    let chosen_ids = |markup: &str| {
        scraper::Html::parse_document(markup)
            .select(&checked)
            .map(|input| input.value().attr("value").unwrap().parse::<i64>().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(chosen_ids(&choose), [NEW, UPCOMING]);
    assert!(choose.contains(&format!("name=\"release\" value=\"{OTHER}\"")));
    assert!(choose.contains(&format!("name=\"release\" value=\"{EXTRA}\"")));
    assert!(!choose.contains(&format!("name=\"release\" value=\"{TRACKED}\"")));
    let choose_document = scraper::Html::parse_document(&choose);
    let open: Vec<_> = choose_document
        .select(&outlines)
        .filter(|section| section.value().attr("open").is_some())
        .collect();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].select(&checked).count(), 2);

    let map_path = format!("/discover?franchise_id={TRACKED}&order=branches&branch={UPCOMING}");
    let map = html(request(&state, &map_path, None).await).await;
    assert!(map.contains("id=\"discover-branch-map\""));
    assert!(!browse.contains("Find more connections"));
    let document = scraper::Html::parse_document(&map);
    let supplement =
        scraper::Selector::parse("a[hx-target='#discover-anisearch-relations']").unwrap();
    let lookup = document.select(&supplement).next().unwrap();
    let lookup_url = reqwest::Url::parse(&format!(
        "http://localhost{}",
        lookup.value().attr("hx-get").unwrap()
    ))
    .unwrap();
    assert_eq!(
        lookup_url.path(),
        format!("/anime/anilist/{UPCOMING}/anisearch/relations")
    );
    let exclusions = parameter(&lookup_url, "exclude").unwrap();
    assert_eq!(
        exclusions
            .split(',')
            .map(|id| id.parse().unwrap())
            .collect::<HashSet<i64>>(),
        HashSet::from([NEW, OTHER, UPCOMING, EXTRA])
    );
    assert_eq!(
        lookup.value().attr("hx-target"),
        Some("#discover-anisearch-relations")
    );
    assert!(lookup.value().attr("hx-trigger").is_none());
    assert!(map.contains("Alternative version"));
    assert!(map.contains("Recap"));
    assert!(map.contains("Ada Orbit Short"));
    assert!(map.contains(&format!("id=\"discover-release-{UPCOMING}\"")));
    assert!(!map.contains(&format!("id=\"discover-release-{OTHER}\"")));
    let launches = add_links(&map, ".discover-storyline-action a");
    assert_eq!(launches.len(), 1);
    let launch = &launches[0];
    assert_eq!(link_id(launch, "branch"), Some(UPCOMING));
    assert_eq!(link_id(launch, "storyline"), Some(NEW));
    let review = html(request(&state, &request_uri(launch), None).await).await;
    assert_eq!(chosen_ids(&review), [NEW, UPCOMING]);
    assert!(!review.contains("id=\"discover-branch-map\""));
    assert!(review.contains(&format!("name=\"branch\" value=\"{UPCOMING}\"")));

    for head in [EXTRA, 42] {
        let stale = html(request(&state, &format!("{base}&storyline={head}"), None).await).await;
        assert!(chosen_ids(&stale).is_empty());
        assert!(stale.contains("Choose releases individually."));
    }
    assert_eq!(series::get_all(&db).await.unwrap().len(), 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM grabbed_torrents")
            .fetch_one(&db)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn watch_guide_previews_exact_releases_and_only_presets_required_choices() {
    let db = in_memory_pool().await;
    let root = provider_entry(TRACKED, ORIGINAL);
    let mut season = provider_entry(NEW, SEQUEL);
    season["relations"]["edges"] = json!([{"relationType":"PREQUEL","node":root.clone()}]);
    let mut movie = provider_entry(OTHER, "Ada Orbit at the Cinema");
    movie["format"] = json!("MOVIE");
    movie["relations"]["edges"] = json!([{"relationType":"PARENT","node":root.clone()}]);
    for item in [root, season, movie] {
        let detail = anilist::parse_media_node(&item).unwrap();
        metadata_cache::upsert_provider(&db, detail.id, None, &detail)
            .await
            .unwrap();
    }
    let state = build_test_app_state(db.clone(), None);
    let form = |entries: &str| {
        let mut url = reqwest::Url::parse("http://localhost").unwrap();
        url.query_pairs_mut()
            .append_pair("franchise_id", &TRACKED.to_string())
            .append_pair("order", "storylines")
            .append_pair("guide_name", "Ada's viewing guide")
            .append_pair("guide_entries", entries);
        url.query().unwrap().to_owned()
    };
    let entries = format!("? https://anilist.co/anime/{OTHER}/Ada-Orbit/\n{NEW}");
    let preview = html(request(&state, "/discover/guide", Some(&form(&entries))).await).await;
    let document = scraper::Html::parse_document(&preview);
    let choices = scraper::Selector::parse("input[name='release']").unwrap();
    assert_eq!(
        document
            .select(&choices)
            .map(|choice| (
                choice
                    .value()
                    .attr("value")
                    .unwrap()
                    .parse::<i64>()
                    .unwrap(),
                choice.value().attr("checked").is_some(),
            ))
            .collect::<Vec<_>>(),
        [(OTHER, false), (NEW, true)]
    );
    assert!(preview.contains("Optional in this guide"));
    assert!(!preview.contains(&format!("id=\"discover-release-{TRACKED}\"")));
    assert_no_additions(&db).await;

    let outside = html(
        request(
            &state,
            "/discover/guide",
            Some(&form(&UPCOMING.to_string())),
        )
        .await,
    )
    .await;
    assert!(outside.contains(&format!("AniList ID {UPCOMING} is outside this franchise")));
    assert!(!outside.contains("Add selected releases"));

    let forged = format!("{}&monitor_mode=all&release={TRACKED}", form(&entries));
    let response = request(&state, "/discover/add-releases", Some(&forged)).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert!(
        std::str::from_utf8(&body)
            .unwrap()
            .contains("Select only releases in this watch guide.")
    );
    assert_no_additions(&db).await;
}

const FATE_RELEASES: [(i64, &str, u32); 9] = [
    (19603, "Unlimited Blade Works", 2014),
    (20792, "Unlimited Blade Works 2nd Season", 2015),
    (21318, "Unlimited Blade Works: Sunny Day", 2015),
    (20791, "Heaven’s Feel I", 2017),
    (21718, "Heaven’s Feel II", 2019),
    (21719, "Heaven’s Feel III", 2020),
    (10087, "Fate/Zero", 2011),
    (11741, "Fate/Zero Season 2", 2012),
    (14829, "Prisma Illya", 2013),
];

const FATE_RELATIONS: [(i64, &str, i64); 8] = [
    (19603, "SEQUEL", 20792),
    (20792, "ALTERNATIVE", 21318),
    (19603, "ALTERNATIVE", 20791),
    (20791, "SEQUEL", 21718),
    (21718, "SEQUEL", 21719),
    (10087, "SEQUEL", 11741),
    (11741, "SEQUEL", 19603),
    (19603, "SPIN_OFF", 14829),
];

async fn cache_graph_fixture(
    db: &SqlitePool,
    releases: &[(i64, &str, u32)],
    links: &[(i64, &str, i64)],
) {
    // The identities are public AniList IDs. The transport data is local and synthetic.
    let nodes: std::collections::HashMap<_, _> = releases
        .iter()
        .map(|&(id, title, year)| {
            let mut node = provider_entry(id, title);
            node["startDate"] = json!({"year": year, "month": 1, "day": 1});
            node["seasonYear"] = json!(year);
            (id, node)
        })
        .collect();
    for &(id, _, _) in releases {
        let mut node = nodes[&id].clone();
        node["relations"]["edges"] = json!(
            links
                .iter()
                .filter(|(owner, _, _)| *owner == id)
                .map(|&(_, kind, peer)| json!({"relationType": kind, "node": nodes[&peer]}))
                .collect::<Vec<_>>()
        );
        let detail = anilist::parse_media_node(&node).unwrap();
        metadata_cache::upsert_provider(db, id, None, &detail)
            .await
            .unwrap();
    }
}

fn ordered_graph_nodes(document: &scraper::Html) -> Vec<i64> {
    let selector = scraper::Selector::parse("[data-graph-node][data-graph-step]").unwrap();
    let mut steps: Vec<(usize, i64)> = document
        .select(&selector)
        .filter_map(|node| {
            let step = node.value().attr("data-graph-step")?.parse().ok()?;
            let id = node.value().attr("data-graph-node")?.parse().ok()?;
            Some((step, id))
        })
        .collect();
    steps.sort_unstable();
    steps.into_iter().map(|(_, id)| id).collect()
}

#[tokio::test]
async fn guided_graph_defaults_to_first_watch_and_reviews_the_same_route() {
    let db = in_memory_pool().await;
    cache_graph_fixture(&db, &FATE_RELEASES, &FATE_RELATIONS).await;
    let state = build_test_app_state(db.clone(), None);
    let path = "/discover?franchise_id=19603&order=branches";
    let page = html(request(&state, path, None).await).await;
    assert!(page.contains("data-graph-timeline=\"first-watch\""));
    assert!(page.contains("data-graph-focus=\"19603\""));
    let document = scraper::Html::parse_document(&page);
    let first_watch = [19603, 20792, 20791, 21718, 21719, 10087, 11741];
    assert_eq!(ordered_graph_nodes(&document), first_watch);
    let optional =
        scraper::Selector::parse("[data-graph-node='21318'][data-graph-role='Optional']").unwrap();
    let [alternate_ending] = document.select(&optional).collect::<Vec<_>>()[..] else {
        panic!("The alternate ending must appear once");
    };
    assert_eq!(
        alternate_ending.value().attr("data-graph-next-id"),
        Some("20791")
    );

    let form = scraper::Selector::parse("form[action^='/discover/guide']").unwrap();
    let form = document.select(&form).next().expect("Review route form");
    let fields = scraper::Selector::parse("input[name], textarea[name]").unwrap();
    let mut url = reqwest::Url::parse("http://localhost").unwrap();
    for field in form.select(&fields) {
        let name = field.value().attr("name").unwrap();
        let value = field
            .value()
            .attr("value")
            .map_or_else(|| field.text().collect::<String>(), str::to_owned);
        url.query_pairs_mut().append_pair(name, &value);
    }
    let preview = html(request(&state, "/discover/guide", url.query()).await).await;
    let choices = scraper::Selector::parse("input[name='release']").unwrap();
    let checked = scraper::Html::parse_document(&preview)
        .select(&choices)
        .map(|input| {
            (
                input.value().attr("value").unwrap().parse::<i64>().unwrap(),
                input.value().attr("checked").is_some(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        checked
            .iter()
            .filter(|(_, checked)| *checked)
            .map(|(id, _)| *id)
            .collect::<Vec<_>>(),
        first_watch
    );
    assert!(checked.contains(&(21318, false)));
    assert!(!checked.iter().any(|(id, _)| *id == 14829));

    let story =
        html(request(&state, &format!("{path}&timeline=story&branch=20791"), None).await).await;
    assert!(story.contains("data-graph-timeline=\"premiere\""));
    assert!(story.contains("data-graph-focus=\"20791\""));
    assert!(!story.contains("Story chronology"));
    assert_eq!(
        ordered_graph_nodes(&scraper::Html::parse_document(&story))[0],
        10087
    );
    assert_no_additions(&db).await;
}

#[tokio::test]
async fn story_chronology_keeps_exact_focus_and_one_recap_with_three_links() {
    let db = in_memory_pool().await;
    cache_graph_fixture(
        &db,
        &[
            (5081, "Bakemonogatari", 2009),
            (9260, "Kizumonogatari Part 1", 2016),
            (21399, "Kizumonogatari Part 2", 2016),
            (21400, "Kizumonogatari Part 3", 2017),
            (11597, "Nisemonogatari", 2012),
            (15689, "Nekomonogatari Black", 2012),
            (181970, "Koyomi Vamp", 2024),
        ],
        &[
            (9260, "SEQUEL", 21399),
            (21399, "SEQUEL", 21400),
            (21400, "SEQUEL", 15689),
            (15689, "SEQUEL", 5081),
            (5081, "SEQUEL", 11597),
            (181970, "FULL_STORY", 9260),
            (181970, "FULL_STORY", 21399),
            (181970, "FULL_STORY", 21400),
            (181970, "PARENT", 9260),
        ],
    )
    .await;
    let state = build_test_app_state(db.clone(), None);
    let path = "/discover?franchise_id=5081&order=branches&timeline=story&branch=21399";
    let page = html(request(&state, path, None).await).await;
    assert!(page.contains("data-graph-timeline=\"story\""));
    assert!(page.contains("data-graph-focus=\"21399\""));
    let document = scraper::Html::parse_document(&page);
    assert_eq!(
        ordered_graph_nodes(&document),
        [9260, 21399, 21400, 15689, 5081, 11597]
    );
    let recap_node = scraper::Selector::parse("[data-graph-node='181970']").unwrap();
    assert_eq!(document.select(&recap_node).count(), 1);
    let edges = scraper::Selector::parse("[data-graph-edge]").unwrap();
    let mut recap_links: Vec<_> = document
        .select(&edges)
        .filter_map(|edge| {
            let src = edge.value().attr("data-graph-from")?;
            let dst = edge.value().attr("data-graph-to")?;
            let peer = if src == "181970" {
                dst
            } else if dst == "181970" {
                src
            } else {
                return None;
            };
            Some((
                peer.parse::<i64>().unwrap(),
                edge.value().attr("data-graph-kind").unwrap(),
            ))
        })
        .collect();
    recap_links.sort_unstable();
    assert_eq!(
        recap_links,
        [(9260, "recap"), (21399, "recap"), (21400, "recap")]
    );
    assert_no_additions(&db).await;
}

#[tokio::test]
async fn incomplete_guided_route_falls_back_to_premiere_dates() {
    let db = in_memory_pool().await;
    cache_graph_fixture(&db, &FATE_RELEASES[..2], &FATE_RELATIONS[..1]).await;
    let state = build_test_app_state(db.clone(), None);
    let path = "/discover?franchise_id=19603&order=branches&timeline=first-watch";
    let page = html(request(&state, path, None).await).await;
    assert!(page.contains("data-graph-timeline=\"premiere\""));
    let document = scraper::Html::parse_document(&page);
    assert_eq!(ordered_graph_nodes(&document), [19603, 20792]);
    let guide = scraper::Selector::parse("form[action^='/discover/guide']").unwrap();
    assert_eq!(document.select(&guide).count(), 0);
    assert_no_additions(&db).await;
}

#[tokio::test]
async fn cold_search_groups_releases_and_saves_the_selected_mode() {
    let server = MockServer::start().await;
    let mut original = provider_entry(TRACKED, ORIGINAL);
    original["title"]["romaji"] = json!("Ada no Kidou");
    original["averageScore"] = json!(86);
    original["genres"] = json!(["Mystery", "Adventure", "Drama"]);
    original["synonyms"] = json!(["Orbit of Ada", " orbit of ada ", ORIGINAL]);
    original["description"] = json!(
        "<p>The <em>original story</em> begins here.</p><script>unsafe_fixture_markup</script>"
    );
    let mut sequel = provider_entry(NEW, SEQUEL);
    sequel["description"] = json!("The sequel's own synopsis.");
    sequel["averageScore"] = json!(81);
    sequel["seasonYear"] = json!(2023);
    sequel["idMal"] = json!(SHARED_MAL_ID);
    let mut unrelated = provider_entry(OTHER, UNRELATED);
    unrelated["idMal"] = json!(SHARED_MAL_ID);
    sequel["relations"] = json!({
        "edges": [{"relationType": "PREQUEL", "node": original.clone()}]
    });

    Mock::given(method("POST"))
        .and(body_partial_json(json!({"variables": {"search": QUERY}})))
        .and(body_string_contains("relations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {"Page": {"media": [sequel.clone(), original.clone(), unrelated.clone()]}}
        })))
        .expect(1)
        .mount(&server)
        .await;
    for (id, detail) in [(NEW, sequel), (TRACKED, original), (OTHER, unrelated)] {
        Mock::given(method("POST"))
            .and(body_partial_json(json!({"variables": {"id": id}})))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"data": {"Media": detail}})),
            )
            .mount(&server)
            .await;
    }
    Mock::given(method("POST"))
        .and(body_partial_json(json!({"variables": {"id": UPCOMING}})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {"Media": null}})))
        .expect(1)
        .mount(&server)
        .await;

    // A subprocess keeps the provider overrides local to this fixture.
    // The add endpoint starts metadata refreshes in background tasks.
    let (_, module) = module_path!().split_once("::").unwrap();
    let test = format!("{module}::mocked_provider_results_and_save");
    let output = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", &test, "--nocapture"])
        .env("RYOKAN_ANILIST_API_BASE", server.uri())
        .env("JIKAN_API_BASE", server.uri())
        .env("RYOKAN_KITSU_API_BASE", server.uri())
        .env("RYOKAN_ANIBRIDGE_MAPPINGS_URL", server.uri())
        .output()
        .await
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[ignore = "run by cold_search_groups_releases_and_saves_the_selected_mode"]
#[tokio::test]
async fn mocked_provider_results_and_save() {
    let db = in_memory_pool().await;
    sqlx::query("UPDATE library_path_policy SET enabled=1 WHERE id=1")
        .execute(&db)
        .await
        .unwrap();
    let tracked = seed_series(&db, TRACKED, ORIGINAL).await;
    sqlx::query("UPDATE series SET folder_name=? WHERE id=?")
        .bind(format!("{ORIGINAL}/{ORIGINAL}"))
        .bind(tracked)
        .execute(&db)
        .await
        .unwrap();
    let state = build_test_app_state(db.clone(), None);

    let entries = json!([{
        "entry": {
            "id": UPCOMING, "title_english": "Tomorrow's Film", "title_romaji": "Ashita no Eiga",
            "title_native": "", "cover_url": "", "format": "MOVIE", "status": "NOT_YET_RELEASED",
            "status_display": "Not yet released", "source": "anilist", "average_score": 79
        },
        "date": chrono::Utc::now().date_naive().succ_opt().unwrap().to_string(), "season": ""
    }]);
    sqlx::query(
        "INSERT INTO premiere_discovery(id,entries,refreshed_at,failed) VALUES(1,?,unixepoch(),1)",
    )
    .bind(entries.to_string())
    .execute(&db)
    .await
    .unwrap();
    let landing = html(request(&state, "/discover", None).await).await;
    let link = add_links(
        &landing,
        "[aria-labelledby='discover-upcoming-title'] a.discover-poster",
    );
    assert_eq!(link.len(), 1);
    assert!(landing.contains("79%</span>"));
    assert!(!landing.contains("Main release"));
    assert_eq!(link_id(&link[0], "franchise_id"), Some(UPCOMING));
    let saved_preview = html(request(&state, &request_uri(&link[0]), None).await).await;
    let saved_doc = scraper::Html::parse_document(&saved_preview);
    let heading = scraper::Selector::parse("#add-anime-title").unwrap();
    assert_eq!(
        saved_doc
            .select(&heading)
            .next()
            .unwrap()
            .text()
            .collect::<String>(),
        "Tomorrow's Film"
    );
    assert_eq!(
        link_id(
            &add_links(&saved_preview, "a.btn[href^='/library/add?']")[0],
            "provider_id"
        ),
        Some(UPCOMING)
    );
    assert_eq!(crate::test_support::count_series(&db).await, 1);

    let results =
        html(request(&state, "/discover?q=Fixture%20choices&source=al", None).await).await;
    let result_links = add_links(
        &results,
        ".discover-poster-grid[aria-labelledby='discover-results-title'] a.discover-poster[href^='/discover?']",
    );
    let franchise_links: Vec<_> = result_links
        .iter()
        .filter(|link| link_id(link, "franchise_id").is_some())
        .collect();
    assert_eq!(
        franchise_links
            .iter()
            .filter_map(|link| link_id(link, "franchise_id"))
            .collect::<Vec<_>>(),
        [NEW, OTHER]
    );
    assert!(
        result_links
            .iter()
            .all(|link| link_id(link, "provider_id").is_none())
    );
    assert!(results.contains(ORIGINAL));
    assert!(results.contains(UNRELATED));
    assert!(results.contains("86%</span>"));
    assert_eq!(results.matches("Main release").count(), 1);
    assert!(!results.contains("81%</span>"));
    let results_doc = scraper::Html::parse_document(&results);
    let genres = scraper::Selector::parse(".discover-poster-genres > span").unwrap();
    assert_eq!(
        results_doc
            .select(&genres)
            .map(|genre| genre.text().collect::<String>())
            .collect::<Vec<_>>(),
        ["Mystery", "Adventure"]
    );
    assert!(results.contains(&format!(
        "data-discover-preview=\"/discover/preview/{TRACKED}\""
    )));
    let franchise_link = franchise_links[0];
    assert_eq!(parameter(franchise_link, "q").as_deref(), Some(QUERY));
    assert_eq!(parameter(franchise_link, "source").as_deref(), Some("al"));

    let franchise = html(request(&state, &request_uri(franchise_link), None).await).await;
    assert!(franchise.contains(&format!("<h2 id=\"add-anime-title\">{ORIGINAL}</h2>")));
    assert!(franchise.contains("The <em>original story</em> begins here."));
    assert!(franchise.contains("class=\"discover-franchise-rating\">Main release"));
    assert!(!franchise.contains("unsafe_fixture_markup"));
    assert!(!franchise.contains("The sequel's own synopsis"));
    let franchise_doc = scraper::Html::parse_document(&franchise);
    let aliases = scraper::Selector::parse(".discover-alternate-titles li").unwrap();
    assert_eq!(
        franchise_doc
            .select(&aliases)
            .map(|alias| alias.text().collect::<String>())
            .collect::<Vec<_>>(),
        ["Ada no Kidou", "Orbit of Ada"]
    );
    assert!(franchise.contains(SEQUEL));
    assert!(franchise.contains("81%</span>"));
    assert!(franchise.contains(&format!(
        "Sequel to <a href=\"#discover-release-{TRACKED}\">{ORIGINAL}"
    )));
    assert!(!franchise.contains(UNRELATED));
    assert!(franchise.contains("In library"));
    assert!(franchise.contains("Open release"));
    assert!(franchise.contains(&format!("href=\"/anime/anilist/{TRACKED}\"")));
    let setup_links: Vec<_> = add_links(&franchise, "a.btn[href^='/library/add?']")
        .into_iter()
        .filter(|link| link_id(link, "provider_id").is_some())
        .collect();
    assert_eq!(setup_links.len(), 1);
    let setup_link = &setup_links[0];
    assert_eq!(link_id(setup_link, "provider_id"), Some(NEW));
    assert_eq!(link_id(setup_link, "franchise_id"), Some(NEW));
    assert_eq!(parameter(setup_link, "q").as_deref(), Some(QUERY));
    assert_eq!(parameter(setup_link, "source").as_deref(), Some("al"));

    let setup = html(request(&state, &request_uri(setup_link), None).await).await;
    assert!(setup.contains("Set up release"));
    assert!(setup.contains(SEQUEL));
    let back_links = add_links(&setup, "a[href^='/discover?']");
    assert!(back_links.iter().any(|link| link == franchise_link));
    assert_eq!(crate::test_support::count_series(&db).await, 1);

    for (provider, requested, expected) in [
        (NEW, "none", MonitorMode::None),
        (OTHER, "future", MonitorMode::Future),
    ] {
        let form = format!("provider_id={provider}&q=Fixture&source=al&monitor_mode={requested}");
        let response = request(&state, "/library/add", Some(&form)).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let row = series::get_by_anilist_id(&db, provider)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            response.headers()[header::LOCATION],
            format!("/series/{}", row.id)
        );
        assert_eq!(row.monitor_mode_enum(), expected);
        assert!(row.monitor_mode_manual_override);
        if provider == NEW {
            assert_eq!(row.folder_name, format!("{ORIGINAL}/{SEQUEL}"));
        }
        let states = monitoring::get_series_states(&db, row.id).await.unwrap();
        assert_eq!(states.len(), 2);
        assert!(states.iter().all(|state| !state.monitored));
    }
    assert_eq!(crate::test_support::count_series(&db).await, 3);
}

#[tokio::test]
async fn split_mal_id_requires_exact_confirmation_to_open_legacy_franchise() {
    let db = in_memory_pool().await;
    let legacy = -SHARED_MAL_ID;
    let series_id = seed_series(&db, legacy, ORIGINAL).await;
    sqlx::query("UPDATE series SET mal_id=? WHERE id=?")
        .bind(SHARED_MAL_ID)
        .bind(series_id)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO discovery_media_ids (anilist_id, mal_id) VALUES (?, ?)")
        .bind(OTHER)
        .bind(SHARED_MAL_ID)
        .execute(&db)
        .await
        .unwrap();

    let mut original = provider_entry(TRACKED, ORIGINAL);
    original["idMal"] = json!(SHARED_MAL_ID);
    let mut sequel = provider_entry(NEW, SEQUEL);
    sequel["seasonYear"] = json!(2023);
    original["relations"] = json!({
        "edges": [{"relationType": "SEQUEL", "node": sequel}]
    });
    let original = anilist::parse_media_node(&original).unwrap();
    metadata_cache::upsert_provider(&db, TRACKED, Some(SHARED_MAL_ID), &original)
        .await
        .unwrap();
    let state = build_test_app_state(db.clone(), None);
    let view = AddPage::new(&config::Config::default(), String::new(), "al", None);

    let group = discovery::open(&state, &view, TRACKED).await.unwrap();
    assert_eq!(group.title, ORIGINAL);
    let releases = &group.sections[0].releases;
    assert_eq!(releases.len(), 2);
    assert!(releases.iter().all(|release| !release.row.existing));
    assert!(
        releases[0]
            .row
            .href
            .ends_with(&format!("&provider_id={TRACKED}"))
    );

    metadata_cache::upsert(&db, series_id, TRACKED, Some(SHARED_MAL_ID), &original)
        .await
        .unwrap();
    for seed in [TRACKED, legacy] {
        let group = discovery::open(&state, &view, seed).await.unwrap();
        assert_eq!(group.title, ORIGINAL);
        let releases = &group.sections[0].releases;
        assert_eq!(releases.len(), 2);
        assert_eq!(releases[0].row.title, ORIGINAL);
        assert!(releases[0].row.existing);
        assert_eq!(releases[0].row.href, detail::path(legacy));
        assert_eq!(releases[1].row.title, SEQUEL);
        assert!(!releases[1].row.existing);
    }
    let row = series::get_by_id(&db, series_id).await.unwrap().unwrap();
    assert_eq!(row.anilist_id, legacy);
}

#[tokio::test]
async fn concurrent_confirmation_pins_only_the_created_releases_monitoring() {
    let db = in_memory_pool().await;
    let core = || series::SeriesCore {
        anilist_id: NEW,
        mal_id: None,
        title: "One release",
        title_romaji: "One release",
        title_english: "One release",
        title_native: "",
        cover_url: "",
        format: "TV",
        status: "FINISHED",
        episodes: Some(2),
        season_year: None,
        end_year: None,
    };
    let (all, none) = tokio::join!(
        series::add_with_monitoring(&db, core(), false, MonitorMode::All, None),
        series::add_with_monitoring(&db, core(), false, MonitorMode::None, None),
    );
    let (all, none) = (all.unwrap(), none.unwrap());
    assert_eq!(all.0, none.0);
    assert_ne!(all.1, none.1);
    let row = series::get_by_id(&db, all.0).await.unwrap().unwrap();
    assert!(row.monitor_mode_manual_override);
    assert_eq!(
        row.monitor_mode_enum(),
        if all.1 {
            MonitorMode::All
        } else {
            MonitorMode::None
        }
    );
}
