use super::first_watch_flow::picked;
use super::*;

const FILM: i64 = 112151;
const TV: i64 = 129874;
const URL: &str = "/discover?franchise_id=101922&order=first&select=true";
const POST: &str = "/discover/add-releases";

// The Mugen Train routes fork and rejoin. Include a later film and undated
// sequels to ensure that format alone never decides the order.
pub(super) async fn cache_demon_slayer(db: &SqlitePool) {
    for (id, name, date, format, episodes, links) in [
        (
            101922,
            "Demon Slayer",
            Some((2019, 4, 6)),
            "TV",
            26,
            &[(FILM, "SEQUEL"), (TV, "SEQUEL")][..],
        ),
        (
            FILM,
            "Mugen Train",
            Some((2020, 10, 16)),
            "MOVIE",
            1,
            &[(101922, "PREQUEL"), (TV, "ALTERNATIVE"), (142329, "SEQUEL")][..],
        ),
        (
            TV,
            "Mugen Train Arc",
            Some((2021, 10, 10)),
            "TV",
            7,
            &[
                (101922, "PREQUEL"),
                (FILM, "ALTERNATIVE"),
                (142329, "SEQUEL"),
            ][..],
        ),
        (
            142329,
            "Entertainment District",
            Some((2021, 12, 5)),
            "TV",
            11,
            &[(TV, "PREQUEL"), (FILM, "PREQUEL"), (145139, "SEQUEL")][..],
        ),
        (
            145139,
            "Swordsmith Village",
            Some((2023, 4, 9)),
            "TV",
            11,
            &[(142329, "PREQUEL"), (166240, "SEQUEL")][..],
        ),
        (
            166240,
            "Hashira Training",
            Some((2024, 5, 12)),
            "TV",
            8,
            &[(145139, "PREQUEL"), (178788, "SEQUEL")][..],
        ),
        (
            178788,
            "Infinity Castle",
            Some((2025, 7, 18)),
            "MOVIE",
            1,
            &[(166240, "PREQUEL"), (195200, "SEQUEL")][..],
        ),
        (
            195200,
            "Infinity Castle II",
            None,
            "MOVIE",
            1,
            &[(178788, "PREQUEL"), (195201, "SEQUEL")][..],
        ),
        (
            195201,
            "Infinity Castle III",
            None,
            "MOVIE",
            1,
            &[(195200, "PREQUEL")][..],
        ),
    ] {
        let mut node = provider_entry(id, name);
        node["episodes"] = json!(episodes);
        node["format"] = json!(format);
        node["seasonYear"] = json!(date.map(|d| d.0));
        if let Some((year, month, day)) = date {
            node["startDate"] = json!({"year":year,"month":month,"day":day});
        } else {
            node["status"] = json!("NOT_YET_RELEASED");
        }
        node["relations"]["edges"] = json!(
            links
                .iter()
                .map(|(peer, kind)| json!({"relationType":kind,"node":{"id":peer,"type":"ANIME"}}))
                .collect::<Vec<_>>()
        );
        metadata_cache::upsert_provider(db, id, None, &anilist::parse_media_node(&node).unwrap())
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn first_watch_demon_slayer_counts_one_version_and_accepts_a_film_instead() {
    let db = in_memory_pool().await;
    cache_demon_slayer(&db).await;
    let state = build_test_app_state(db.clone(), None);
    let page = html(request(&state, URL, None).await).await;
    assert_eq!(page.matches("class=\"first-watch-step\"").count(), 8);
    assert_eq!(page.matches("Choose one version").count(), 1);
    assert_eq!(picked(&page), [101922, TV, 142329, 145139, 166240, 178788]);
    let body = "franchise_id=101922&order=first&monitor_mode=none&adaptation=112151";
    let both = format!("{body}&release=129874&release=101922");
    assert_eq!(
        request(&state, POST, Some(&both)).await.status(),
        StatusCode::CONFLICT
    );
    assert_no_additions(&db).await;
    assert_eq!(
        request(&state, POST, Some(body)).await.status(),
        StatusCode::SEE_OTHER
    );
    let rows = series::get_all(&db).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].anilist_id, FILM);
}

#[tokio::test]
async fn first_watch_tracked_version_covers_the_step_from_either_direction() {
    for (id, name) in [(FILM, "Mugen Train"), (TV, "Mugen Train Arc")] {
        let db = in_memory_pool().await;
        cache_demon_slayer(&db).await;
        seed_series(&db, id, name).await;
        let state = build_test_app_state(db.clone(), None);
        let page = html(request(&state, URL, None).await).await;
        assert!(page.contains("You already track this step"));
        assert_eq!(picked(&page), [101922, 142329, 145139, 166240, 178788]);
    }
}

#[tokio::test]
async fn first_watch_does_not_add_a_second_version_from_a_stale_review() {
    let db = in_memory_pool().await;
    cache_demon_slayer(&db).await;
    let state = build_test_app_state(db.clone(), None);
    let initial = html(request(&state, URL, None).await).await;
    assert!(picked(&initial).contains(&TV));
    seed_series(&db, FILM, "Mugen Train").await;
    let form = "franchise_id=101922&order=first&monitor_mode=none&release=101922&adaptation=129874";
    assert_eq!(
        request(&state, POST, Some(form)).await.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(series::get_all(&db).await.unwrap().len(), 1);
}

#[tokio::test]
async fn first_watch_never_defaults_to_the_partner_of_an_excluded_edition() {
    let db = in_memory_pool().await;
    cache_demon_slayer(&db).await;
    sqlx::query("INSERT INTO external_sync_exclusions (anilist_id) VALUES (?)")
        .bind(FILM)
        .execute(&db)
        .await
        .unwrap();
    let state = build_test_app_state(db.clone(), None);
    let review = html(request(&state, URL, None).await).await;
    assert!(review.contains("Excluded from sync"));
    assert_eq!(picked(&review), [101922, 142329, 145139, 166240, 178788]);
    let form = "franchise_id=101922&order=first&monitor_mode=none&release=101922&adaptation=";
    assert_eq!(
        request(&state, POST, Some(form)).await.status(),
        StatusCode::SEE_OTHER
    );
    let rows = series::get_all(&db).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].anilist_id, 101922);
}
