use super::*;
use crate::{
    handlers::library::add_page::{AddPage, ReleaseOrder, discovery},
    models::{config::Config, metadata_cache, sync_exclusions},
    test_support::{build_test_app_state, in_memory_pool, seed_series},
};
use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_partial_json, method},
};

const START: i64 = 980101;
const MOVIE: i64 = START + 1;
const NEXT: i64 = START + 2;

fn node(id: i64, links: &[(&str, i64)]) -> Value {
    let edges: Vec<_> = links
        .iter()
        .map(|(kind, peer)| json!({"relationType":kind,"node":node(*peer,&[])}))
        .collect();
    json!({
        "id":id, "idMal":id+11, "type":"ANIME", "title":{"romaji":format!("Part {id}")},
        "format":if id == START {"TV"} else {"MOVIE"},
        "status":if id >= NEXT {"NOT_YET_RELEASED"} else {"FINISHED"},
        "startDate":{"year":2020 + (id-START)*5, "month":1, "day":2},
        "relations":{"edges":edges}
    })
}

fn detail(id: i64, links: &[(&str, i64)]) -> AnimeDetail {
    anilist::parse_media_node(&node(id, links)).unwrap()
}

async fn fixture() -> SqlitePool {
    let db = in_memory_pool().await;
    let series = seed_series(&db, START, "Orbit").await;
    metadata_cache::upsert(
        &db,
        series,
        START,
        None,
        &detail(START, &[("SEQUEL", MOVIE)]),
    )
    .await
    .unwrap();
    db
}

#[tokio::test]
async fn first_watch_refresh_uses_exact_ids_once_and_rechecks_at_review() {
    let server = MockServer::start().await;
    for (id, reply) in [
        (START, node(START, &[("SEQUEL", MOVIE)])),
        (MOVIE, node(MOVIE, &[("PREQUEL", START), ("SEQUEL", NEXT)])),
        (NEXT, node(NEXT, &[("PREQUEL", MOVIE)])),
    ] {
        Mock::given(method("POST"))
            .and(body_partial_json(json!({"variables":{"id":id}})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":{"Media":reply}})))
            .expect(1)
            .mount(&server)
            .await;
    }
    // Isolate both the client cache and the endpoint override.
    let (_, module) = module_path!().split_once("::").unwrap();
    let output = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            &format!("{module}::provider_fixture"),
            "--nocapture",
        ])
        .env("RYOKAN_ANILIST_API_BASE", server.uri())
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

#[ignore = "run by first_watch_refresh_uses_exact_ids_once_and_rechecks_at_review"]
#[tokio::test]
async fn provider_fixture() {
    // On an untracked page the missing prequel is the original representative.
    // A cold review must not request it just to fill the overview.
    let other = in_memory_pool().await;
    metadata_cache::upsert_provider(&other, NEXT, None, &detail(NEXT, &[("PREQUEL", MOVIE)]))
        .await
        .unwrap();
    let untracked = build_test_app_state(other.clone(), None);
    let mut backwards = AddPage::new(&Config::default(), String::new(), "al", Some(NEXT));
    backwards.order = ReleaseOrder::First;
    backwards.select = true;
    let page = discovery::open(&untracked, &backwards, NEXT).await.unwrap();
    assert_eq!(page.future_owner, Some(MOVIE));
    assert!(anilist::cached_anime_detail(MOVIE).await.is_none());

    let db = fixture().await;
    let state = build_test_app_state(db.clone(), None);
    let mut view = AddPage::new(&Config::default(), String::new(), "al", Some(START));
    view.select = true;
    view.order = ReleaseOrder::First;
    let cold = discovery::open(&state, &view, START).await.unwrap();
    assert!(cold.first_watch.is_none() && !cold.refresh_pending);
    assert!(ATTEMPTS.lock().unwrap().is_empty());

    view.select = false;
    view.order = ReleaseOrder::Auto;
    let open = discovery::open(&state, &view, START).await.unwrap();
    assert!(open.refresh_pending || open.first_watch.is_some());
    timeout(Duration::from_secs(10), async {
        while anilist::cached_anime_detail(NEXT).await.is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    // Future-follow setup uses the original seed and saved catalog only.
    let follow = discovery::resolve_group(&state, &view, START)
        .await
        .unwrap();
    assert_eq!(follow.group.entries.len(), 2);
    assert!(first_watch::for_entries(&follow.group.entries).is_none());
    let warm = discovery::open(&state, &view, START).await.unwrap();
    assert!(warm.first_watch.is_some() && !warm.refresh_pending);
    view.select = true;
    view.order = ReleaseOrder::First;
    let review = discovery::open(&state, &view, START).await.unwrap();
    let guide = review.first_watch.as_ref().unwrap();
    assert_eq!(
        guide.core().map(|p| p.id).collect::<Vec<_>>(),
        [START, MOVIE, NEXT]
    );
    assert_eq!(review.main_to_add(guide), 1);
    assert!(guide.recommends(review.release(&MOVIE).unwrap()));
    assert!(!guide.recommends(review.release(&NEXT).unwrap()));
    assert!(
        metadata_cache::get_by_provider_id(&db, MOVIE)
            .await
            .unwrap()
            .is_none()
    );
    let submit = discovery::resolve_group(&state, &view, START)
        .await
        .unwrap();
    assert!(first_watch::for_entries(&submit.group.entries).is_some());

    sync_exclusions::add(&db, MOVIE, None, "Excluded movie")
        .await
        .unwrap();
    let review = discovery::open(&state, &view, START).await.unwrap();
    assert_eq!(review.main_to_add(review.first_watch.as_ref().unwrap()), 0);
    // A real local detail now denies the prequel. Do not paper it over
    // with an earlier in-memory answer during submission.
    metadata_cache::upsert_provider(&db, MOVIE, None, &detail(MOVIE, &[]))
        .await
        .unwrap();
    let submit = discovery::resolve_group(&state, &view, START)
        .await
        .unwrap();
    assert!(first_watch::for_entries(&submit.group.entries).is_none());

    // The newly visible earlier show becomes the overview representative.
    // The follow transaction still resolves the original owner.
    anilist::get_anime_detail(START).await.unwrap();
    let page = discovery::open(&untracked, &backwards, NEXT).await.unwrap();
    assert!(page.first_watch.is_some() && page.release(&START).is_some());
    assert_eq!(page.future_owner, Some(MOVIE));
    sqlx::query("INSERT INTO release_follows (anilist_id,title,movies,ovas,alternatives) VALUES (?, 'Known',1,0,0)")
        .bind(MOVIE).execute(&other).await.unwrap();
    let page = discovery::open(&untracked, &backwards, NEXT).await.unwrap();
    assert!(page.future_owner.is_none());
    assert_eq!(
        page.future_follow_url.as_deref(),
        Some("/library/follows#follow-1")
    );
}

async fn attempt(
    db: &SqlitePool,
    mut get: impl FnMut(i64) -> Option<AnimeDetail> + Send,
) -> Option<Group> {
    let group = containing(groups::discover_groups(db, &[], None).await.unwrap(), START)?;
    let missing = gap(&group, &[])?;
    Refresh {
        db: db.clone(),
        seed: START,
        hits: Vec::new(),
        detail: None,
        page_id: group.page_id.clone(),
        members: group.entries.iter().map(|e| e.provider_id).collect(),
    }
    .run(missing, |id| std::future::ready(get(id)))
    .await
}

#[tokio::test]
async fn first_watch_refresh_stops_on_missing_wrong_or_conflicting_evidence() {
    let db = fixture().await;
    let mut changed = detail(MOVIE, &[("PREQUEL", START)]);
    changed.status = "NOT_YET_RELEASED".into();
    for answer in [
        None,
        Some(detail(NEXT, &[("PREQUEL", START)])),
        Some(detail(MOVIE, &[("SEQUEL", NEXT)])),
        Some(changed),
        Some(detail(
            MOVIE,
            &[("PREQUEL", START), ("SEQUEL", NEXT), ("SEQUEL", NEXT + 1)],
        )),
    ] {
        let mut asked = Vec::new();
        let result = attempt(&db, |id| {
            asked.push(id);
            answer.clone()
        })
        .await;
        assert!(result.is_none());
        assert_eq!(asked, [MOVIE]);
    }
}

#[tokio::test]
async fn first_watch_refresh_rejects_conflicting_reports_about_the_known_peer() {
    let db = fixture().await;
    let group = containing(
        groups::discover_groups(&db, &[], None).await.unwrap(),
        START,
    )
    .unwrap();
    let gap = gap(&group, &[]).unwrap();
    let valid = detail(MOVIE, &[("PREQUEL", START)]);
    // The series has a NULL secondary ID. Its cached metadata still has one.
    assert!(gap.confirmed_by(&valid));
    for (field, value) in [
        ("status", json!("NOT_YET_RELEASED")),
        ("format", json!("MOVIE")),
        ("idMal", json!(1)),
        ("startDate", json!({"year":2018,"month":1,"day":1})),
    ] {
        let mut reply = node(MOVIE, &[("PREQUEL", START)]);
        reply["relations"]["edges"][0]["node"][field] = value;
        assert!(
            attempt(&db, |_| anilist::parse_media_node(&reply))
                .await
                .is_none(),
            "{field}"
        );
    }
}

#[tokio::test]
async fn first_watch_refresh_never_crawls_a_long_chain() {
    let db = fixture().await;
    let mut asked = Vec::new();
    let result = attempt(&db, |id| {
        asked.push(id);
        Some(detail(id, &[("PREQUEL", id - 1), ("SEQUEL", id + 1)]))
    })
    .await;
    assert!(result.is_none());
    assert_eq!(asked, [MOVIE, NEXT]);
}

#[tokio::test]
async fn first_watch_refresh_stops_before_entering_a_separate_follow() {
    let db = fixture().await;
    sqlx::query("INSERT INTO release_follows (anilist_id,title,movies,ovas,alternatives) VALUES (?, 'Elsewhere',1,0,0)")
        .bind(NEXT).execute(&db).await.unwrap();
    let mut asked = Vec::new();
    let result = attempt(&db, |id| {
        asked.push(id);
        Some(detail(MOVIE, &[("PREQUEL", START), ("SEQUEL", NEXT)]))
    })
    .await;
    assert!(result.is_none());
    assert_eq!(asked, [MOVIE]);
}

#[tokio::test]
async fn first_watch_refresh_never_bridges_two_saved_franchises() {
    let db = fixture().await;
    seed_series(&db, NEXT, "Elsewhere").await;
    sqlx::raw_sql(
        "INSERT INTO library_franchises(folder, owner_provider_id, page_id)
             SELECT title, anilist_id, printf('%032x', anilist_id) FROM series;
         INSERT INTO library_franchise_members(provider_id, folder)
             SELECT anilist_id, title FROM series;",
    )
    .execute(&db)
    .await
    .unwrap();
    let mut asked = Vec::new();
    let result = attempt(&db, |id| {
        asked.push(id);
        Some(detail(MOVIE, &[("PREQUEL", START), ("SEQUEL", NEXT)]))
    })
    .await;
    assert!(result.is_none());
    assert_eq!(asked, [MOVIE]);
}
