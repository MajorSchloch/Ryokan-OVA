use super::{first_watch_flow::picked, *};

fn entry(id: i64, format: &str) -> Value {
    let mut node = provider_entry(id, &format!("Story {id}"));
    node["idMal"] = json!(id + 100_000);
    node["format"] = json!(format);
    node["startDate"] = json!({"year":2022,"month":1,"day":3});
    if matches!(format, "SPECIAL" | "ONA" | "MOVIE" | "MUSIC") {
        node["episodes"] = json!(1);
    }
    node
}

fn announced(id: i64, format: &str) -> Value {
    let mut node = entry(id, format);
    node["status"] = json!("NOT_YET_RELEASED");
    for key in ["startDate", "seasonYear", "episodes"] {
        node[key] = Value::Null;
    }
    node
}

async fn cache_entries(db: &SqlitePool, entries: &[Value], links: &[(i64, &str, i64)]) {
    for original in entries {
        let mut node = original.clone();
        let id = node["id"].as_i64().unwrap();
        node["relations"]["edges"] = json!(
            links
                .iter()
                .filter(|(a, _, _)| *a == id)
                .map(|&(_, kind, b)| {
                    let target = entries.iter().find(|r| r["id"] == b).unwrap();
                    json!({"relationType":kind,"node":target})
                })
                .collect::<Vec<_>>()
        );
        let detail = anilist::parse_media_node(&node).unwrap();
        metadata_cache::upsert_provider(db, id, detail.id_mal, &detail)
            .await
            .unwrap();
    }
}

fn starts(page: &str) -> Vec<i64> {
    let doc = scraper::Html::parse_document(page);
    doc.select(&scraper::Selector::parse(".discover-start a").unwrap())
        .map(|e| {
            e.attr("href")
                .unwrap()
                .strip_prefix("#discover-release-")
                .unwrap()
                .parse()
                .unwrap()
        })
        .collect()
}

async fn visit(db: &SqlitePool, seed: i64) -> String {
    let state = build_test_app_state(db.clone(), None);
    let path = format!("/discover?franchise_id={seed}");
    let page = html(request(&state, &path, None).await).await;
    assert!(!page.contains("Suggested order"));
    let review = html(request(&state, &format!("{path}&select=true"), None).await).await;
    assert_eq!(starts(&page), starts(&review));
    assert!(picked(&review).is_empty());
    assert_no_additions(db).await;
    page
}

pub(super) async fn cache_starts(db: &SqlitePool) {
    let mut parent = entry(80501, "TV");
    parent["title"] = json!({"english":"A Very Long Story Title for Narrow Phones and Keyboard Navigation","romaji":"Story 80501"});
    cache_entries(
        db,
        &[
            parent,
            entry(80502, "MOVIE"),
            entry(80503, "MOVIE"),
            announced(80504, "MOVIE"),
            announced(80505, "TV"),
        ],
        &[
            (80501, "SUMMARY", 80502),
            (80502, "PARENT", 80501),
            (80501, "SUMMARY", 80503),
            (80503, "PARENT", 80501),
            (80502, "SEQUEL", 80503),
            (80503, "PREQUEL", 80502),
            (80501, "PREQUEL", 80504),
            (80504, "SEQUEL", 80501),
            (80502, "PREQUEL", 80504),
            (80504, "SEQUEL", 80502),
            (80501, "SEQUEL", 80505),
            (80505, "PREQUEL", 80501),
            (80503, "SEQUEL", 80505),
            (80505, "PREQUEL", 80503),
        ],
    )
    .await;
    cache_entries(
        db,
        &[
            entry(80601, "TV"),
            entry(80602, "ONA"),
            entry(80603, "OVA"),
            announced(80604, "TV"),
        ],
        &[
            (80601, "ALTERNATIVE", 80602),
            (80602, "ALTERNATIVE", 80601),
            (80601, "SIDE_STORY", 80603),
            (80603, "PARENT", 80601),
            (80603, "ALTERNATIVE", 80602),
            (80602, "ALTERNATIVE", 80603),
            (80601, "ALTERNATIVE", 80604),
            (80604, "ALTERNATIVE", 80601),
            (80602, "ALTERNATIVE", 80604),
            (80604, "ALTERNATIVE", 80602),
        ],
    )
    .await;
}

#[tokio::test]
async fn a_prequel_and_recaps_do_not_supersede_the_released_parent() {
    let db = in_memory_pool().await;
    cache_starts(&db).await;
    let page = visit(&db, 80504).await;
    assert_eq!(starts(&page), [80501]);
    assert_eq!(page.matches("Recap. You can skip").count(), 2);
    assert!(page.contains("Upcoming prequel") && page.contains("Upcoming sequel"));
    assert!(!page.contains("watch-path-steps"));
}

#[tokio::test]
async fn competing_adaptations_offer_both_without_asserting_equivalence() {
    let db = in_memory_pool().await;
    cache_starts(&db).await;
    let page = visit(&db, 80602).await;
    let mut offered = starts(&page);
    offered.sort();
    assert_eq!(offered, [80601, 80602]);
    assert!(!page.contains("Start here"));
    assert!(page.contains("Side story.") && page.contains("Announced alternative"));
}

#[tokio::test]
async fn distinguish_a_music_video_from_an_unconfirmed_followup() {
    let db = in_memory_pool().await;
    cache_entries(
        &db,
        &[
            entry(80701, "ONA"),
            entry(80702, "MUSIC"),
            announced(80703, ""),
        ],
        &[
            (80701, "SEQUEL", 80702),
            (80702, "PREQUEL", 80701),
            (80701, "SEQUEL", 80703),
            (80703, "PREQUEL", 80701),
        ],
    )
    .await;
    let page = visit(&db, 80701).await;
    assert_eq!(starts(&page), [80701]);
    assert!(page.contains("Music video.") && page.contains("format is still unknown"));
}

#[tokio::test]
async fn only_a_neutral_external_connection_can_be_ignored() {
    for rel in ["OTHER", "CHARACTER", "UNKNOWN", "PREQUEL"] {
        let db = in_memory_pool().await;
        cache_entries(
            &db,
            &[
                entry(80801, "TV"),
                entry(80802, "SPECIAL"),
                entry(80803, "ONA"),
            ],
            &[
                (80801, "SIDE_STORY", 80802),
                (80802, "PARENT", 80801),
                (80801, rel, 80803),
            ],
        )
        .await;
        let page = visit(&db, 80801).await;
        assert_eq!(
            starts(&page) == [80801],
            matches!(rel, "OTHER" | "CHARACTER"),
            "{rel}"
        );
    }
}

#[tokio::test]
async fn ambiguous_shorts_are_never_called_optional() {
    for (reverse, expected) in [("OTHER", true), ("CHARACTER", false)] {
        let db = in_memory_pool().await;
        let mut shorts = entry(80902, "ONA");
        shorts["episodes"] = json!(24);
        cache_entries(
            &db,
            &[entry(80901, "TV"), shorts],
            &[(80901, reverse, 80902), (80902, "PARENT", 80901)],
        )
        .await;
        let page = visit(&db, 80902).await;
        assert_eq!(starts(&page) == [80901], expected);
        assert_eq!(page.contains("place in the story is unclear"), expected);
        assert!(!page.contains("You can skip"));
    }
}

#[tokio::test]
async fn a_second_parent_vetoes_a_shortcut() {
    let db = in_memory_pool().await;
    cache_entries(
        &db,
        &[
            entry(81001, "TV"),
            entry(81002, "TV"),
            entry(81003, "SPECIAL"),
        ],
        &[
            (81001, "ALTERNATIVE", 81002),
            (81002, "ALTERNATIVE", 81001),
            (81003, "PARENT", 81001),
            (81001, "OTHER", 81003),
            (81003, "PARENT", 81002),
            (81002, "SIDE_STORY", 81003),
        ],
    )
    .await;
    assert!(starts(&visit(&db, 81001).await).is_empty());
}

#[tokio::test]
async fn only_unambiguous_promotion_ids_get_one_exact_lookup() {
    let server = MockServer::start().await;
    for (id, kind) in [(181102, "PV"), (181202, "CM")] {
        Mock::given(method("GET")).and(wiremock::matchers::path(format!("/anime/{id}/full")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":{
                "mal_id":id,"episodes":1,"type":kind,
                "relations":[{"relation":"Other","entry":[{"mal_id":id-1,"type":"anime","name":"Story"}]}]
            }}))).expect(1).mount(&server).await;
    }
    let (_, module) = module_path!().split_once("::").unwrap();
    let output = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            &format!("{module}::promotional_formats"),
            "--nocapture",
        ])
        .env("JIKAN_API_BASE", server.uri())
        .env("RYOKAN_ANILIST_API_BASE", server.uri())
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[ignore = "run with isolated provider URLs by only_unambiguous_promotion_ids_get_one_exact_lookup"]
#[tokio::test]
async fn promotional_formats() {
    for (id, fmt, forward, back, label) in [
        (
            81101,
            "ONA",
            "ALTERNATIVE",
            "ALTERNATIVE",
            "Promotional video.",
        ),
        (81201, "SPECIAL", "OTHER", "PARENT", "Commercial."),
    ] {
        let db = in_memory_pool().await;
        cache_entries(
            &db,
            &[entry(id, "TV"), entry(id + 1, fmt)],
            &[(id, forward, id + 1), (id + 1, back, id)],
        )
        .await;
        let state = build_test_app_state(db.clone(), None);
        let cold = html(
            request(
                &state,
                &format!("/discover?franchise_id={id}&select=true"),
                None,
            )
            .await,
        )
        .await;
        assert!(!cold.contains(label) && picked(&cold).is_empty());
        let page = visit(&db, id + 1).await;
        assert_eq!(starts(&page), [id]);
        assert!(page.contains(label));
        let mut collision = entry(id + 2, "TV");
        collision["idMal"] = json!(id + 100001);
        cache_entries(&db, &[collision], &[]).await;
        assert!(!visit(&db, id).await.contains(label));
    }
}
