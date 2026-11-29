use super::*;
use crate::{
    services::{
        anilist,
        anisearch::{LocalizedRelease, Relation},
    },
    test_support::{build_test_app_state, in_memory_pool},
};
use axum::{body::Body, http::Request};
use serde_json::json;
use tower::ServiceExt;

async fn seed_detail(db: &SqlitePool, id: i64, mal_id: Option<i64>) {
    let mut detail = anilist::parse_media_node(&json!({
        "id": id.abs(), "idMal": mal_id, "title": {"romaji": "Test Anime"},
        "type": "ANIME", "format": "TV", "status": "FINISHED", "episodes": 12,
    }))
    .unwrap();
    detail.id = id;
    metadata_cache::upsert_provider(db, id, mal_id, &detail)
        .await
        .unwrap();
}

async fn request(db: &SqlitePool, uri: &str, htmx: bool, site: &str) -> Response {
    let mut request = Request::builder().uri(uri).header("Sec-Fetch-Site", site);
    if htmx {
        request = request.header("HX-Request", "true");
    }
    super::super::routes()
        .with_state(build_test_app_state(db.clone(), None))
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

async fn html(response: Response) -> String {
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn exact_cached_identity_rejects_split_mal_records() {
    let db = in_memory_pool().await;
    seed_detail(&db, 11, Some(101)).await;
    seed_detail(&db, -101, Some(101)).await;
    for provider_id in [11, -101] {
        let identity = cached_identity(&db, provider_id).await.unwrap().unwrap();
        assert_eq!((identity.mal_id, identity.episodes), (101, Some(12)));
    }

    seed_detail(&db, 12, Some(101)).await;
    for provider_id in [11, 12, -101] {
        assert!(cached_identity(&db, provider_id).await.unwrap().is_none());
    }
    let response =
        html(request(&db, "/anime/anilist/11/anisearch", true, "same-origin").await).await;
    assert!(response.contains("could not verify a unique MyAnimeList link"));
}

#[tokio::test]
async fn labels_only_use_unique_canonical_crosswalks() {
    let db = in_memory_pool().await;
    seed_detail(&db, 99, Some(404)).await;
    let relations = [
        (22, 202, "Known sequel", "ANIME"),
        (33, 303, "Split season", "ANIME"),
        (34, 303, "Other split season", "ANIME"),
        (44, 404, "Mismatched cached entry", "ANIME"),
        (55, 505, "Manga", "MANGA"),
        (66, 606, "Unmapped release", "ANIME"),
        (77, 707, "Crosswalk duplicate", "ANIME"),
        (88, 808, "Other crosswalk duplicate", "ANIME"),
    ];
    let detail = anilist::parse_media_node(&json!({
        "id": 11, "idMal": 101, "title": {"romaji": "Anime"},
        "relations": {"edges": relations.into_iter().map(|(id, mal, title, kind)| json!({
            "relationType":"SEQUEL", "node":{"id":id,"idMal":mal,"type":kind,
            "title":{"english":title}}
        })).collect::<Vec<_>>()},
    }))
    .unwrap();
    metadata_cache::upsert_provider(&db, 11, Some(101), &detail)
        .await
        .unwrap();
    let identity = cached_identity(&db, 11).await.unwrap().unwrap();
    let mapped = HashMap::from([
        (202, 2002),
        (303, 3003),
        (404, 4004),
        (505, 5005),
        (707, 7007),
        (808, 7007),
    ]);
    let titles = title_overlays(identity.related_titles, &mapped);
    assert_eq!(titles, HashMap::from([(2002, "Known sequel".to_owned())]));
}

#[tokio::test]
async fn release_link_is_on_demand_and_lookup_refuses_cross_site_requests() {
    let db = in_memory_pool().await;
    seed_detail(&db, 11, Some(101)).await;
    let response = html(request(&db, "/anime/anilist/11", false, "same-origin").await).await;
    let document = scraper::Html::parse_document(&response);
    let link = scraper::Selector::parse("a[href='/anime/anilist/11/anisearch']").unwrap();
    let link = document.select(&link).next().unwrap();
    assert_eq!(link.attr("hx-get"), Some("/anime/anilist/11/anisearch"));
    assert_eq!(link.attr("hx-trigger"), None);
    let panel = scraper::Selector::parse("#anisearch-metadata").unwrap();
    assert!(
        document
            .select(&panel)
            .next()
            .unwrap()
            .inner_html()
            .is_empty()
    );
    for site in ["cross-site", "same-site"] {
        let response = request(&db, "/anime/anilist/11/anisearch", false, site).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
}

#[tokio::test]
async fn empty_lookup_supports_inline_and_standalone_navigation() {
    let db = in_memory_pool().await;
    seed_detail(&db, 11, None).await;
    let uri = "/anime/anilist/11/anisearch?mal_id=999&anisearch_id=123";
    let fragment = html(request(&db, uri, true, "same-origin").await).await;
    assert!(fragment.contains("could not verify a unique MyAnimeList link"));
    assert!(!fragment.contains("<!DOCTYPE html>"));
    let page = html(request(&db, uri, false, "same-origin").await).await;
    assert!(page.contains("<!DOCTYPE html>"));
    assert!(page.contains("href=\"/anime/anilist/11\">Back to release</a>"));
    assert!(!page.contains("View on aniSearch"));
}

#[test]
fn metadata_view_keeps_partial_dates_link_provenance_and_escaped_titles() {
    let model = MetadataView {
        lookup_url: path(11),
        outcome: Outcome::Found(
            Box::new(AnimeMetadata {
                id: 111,
                url: "https://www.anisearch.com/anime/111".into(),
                title: Some("Test <script>".into()),
                origin: None,
                episodes: Some(12),
                aired_from: Some("2006-10".into()),
                aired_to: None,
                locales: vec![LocalizedRelease {
                    language: "de".into(),
                    title: Some("Titel <script>".into()),
                    published_from: Some("2008".into()),
                    published_to: None,
                    dubbed: Some(true),
                }],
                relations: vec![
                    Relation {
                        related_id: 222,
                        kind: "Shared Universe".into(),
                        url: "https://www.anisearch.com/anime/222".into(),
                    },
                    Relation {
                        related_id: 333,
                        kind: "Side Story".into(),
                        url: "https://www.anisearch.com/anime/333".into(),
                    },
                ],
            }),
            HashMap::from([(222, "Known sequel".into())]),
        ),
    };
    let html = MetadataPartial { model: &model }.render().unwrap();
    assert!(html.contains("October 2006 (day TBA)"));
    assert!(html.contains("2008 (date TBA)"));
    assert!(html.contains("German"));
    assert!(html.contains("Dub listed"));
    assert!(html.contains("Shared Universe"));
    assert!(html.contains("href=\"https://www.anisearch.com/anime/111\""));
    assert!(html.contains("rel=\"noopener noreferrer\">Known sequel</a>"));
    assert!(html.contains("rel=\"noopener noreferrer\">Entry 333</a>"));
    assert!(!html.contains("<script>"));
    assert!(
        scraper::Html::parse_fragment(&html)
            .root_element()
            .text()
            .any(|text| text.contains("Titel <script>"))
    );
}
