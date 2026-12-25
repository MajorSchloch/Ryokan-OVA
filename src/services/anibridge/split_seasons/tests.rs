use super::*;
use crate::services::{anibridge, anilist, jikan};
use serde_json::json;

fn season(first: bool) -> AnimeDetail {
    let a = json!({"id":131518,"idMal":48549,"format":"TV","type":"ANIME","status":"FINISHED",
        "episodes":11,"startDate":{"year":2023,"month":4,"day":6}});
    let b = json!({"id":162670,"idMal":55644,"format":"TV","type":"ANIME","status":"FINISHED",
        "episodes":11,"startDate":{"year":2023,"month":10,"day":12}});
    let (mut owner, sibling, relation) = if first {
        (a, b, "SEQUEL")
    } else {
        (b, a, "PREQUEL")
    };
    owner["relations"] = json!({"edges":[{"relationType":relation,"node":sibling}]});
    anilist::parse_media_node(&owner).unwrap()
}

fn collision() -> serde_json::Value {
    json!({
        "mal:48549":{"anilist:162670":{"1-11":"1-11"}},
        "mal:55644":{"anilist:162670":{"1-11":"1-11"}}
    })
}

#[tokio::test]
async fn split_recovers_only_episode_metadata_and_preserves_direct_mapping_holds() {
    let _guard = anibridge::ENV_LOCK.lock().await;
    let db = crate::test_support::in_memory_pool().await;
    anibridge::seed_mapping_data_for_tests(&collision()).await;
    for first in [true, false] {
        let detail = season(first);
        let mid = detail.id_mal.unwrap();
        let start = detail
            .release_date
            .as_deref()
            .unwrap()
            .parse::<NaiveDate>()
            .unwrap();
        for n in 1..=11 {
            sqlx::query(
                "INSERT INTO episode_cache(mal_id,episode_number,title,aired) VALUES(?,?,?,?)",
            )
            .bind(mid)
            .bind(n)
            .bind(format!("Title {mid}-{n}"))
            .bind((start + chrono::Duration::weeks(n - 1)).to_string())
            .execute(&db)
            .await
            .unwrap();
        }
        let result = jikan::fetch_episode_titles_with_mapping(&db, &detail).await;
        assert_eq!(result.mapping_error, None);
        assert!(!result.allow_kitsu_fallback);
        assert_eq!(result.episodes.len(), 11);
        assert_eq!(result.episodes[&11].title, format!("Title {mid}-11"));
        let direct = anibridge::mal_episode_plan(detail.id, Some(mid)).await;
        if first {
            assert!(direct.is_err());
        } else {
            assert!(direct.unwrap().unwrap().source_slots().is_err());
        }
    }
    sqlx::query(
        "UPDATE episode_cache SET aired='2023-10-12' WHERE mal_id=48549 AND episode_number=11",
    )
    .execute(&db)
    .await
    .unwrap();
    let result = jikan::fetch_episode_titles_with_mapping(&db, &season(true)).await;
    assert!(
        result.episodes.is_empty()
            && result.mapping_error.is_some()
            && !result.allow_kitsu_fallback
    );
    let mut stale = season(false);
    stale.relations.clear();
    assert!(anibridge::title_plan(stale.id, &stale).await.is_err());
    jikan::invalidate_episode_sources(&db, &season(true))
        .await
        .unwrap();
    let ids: Vec<i64> = sqlx::query_scalar("SELECT DISTINCT mal_id FROM episode_cache")
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(ids, vec![55644]);
    anibridge::clear_cache_for_tests().await;
}

#[test]
fn split_accepts_one_duplicated_list_but_rejects_non_identity_ranges_or_extra_sources() {
    let dup =
        json!({"mal:20057":{"anilist:20057":{"1-13":"1-13"},"anilist:20666":{"1-13":"1-13"}}});
    let cache = anibridge::build_cache(&dup);
    assert_eq!(cache.split_seasons.len(), 2);
    assert!(cache.mal_episode_plans[&20057].source_slots().is_err());
    for bad in [
        json!({"1-":"1-"}),
        json!({"1-22":"1-11|2"}),
        json!({"1-11":"2-12"}),
        json!({"1-10":"1-10"}),
        json!({"1-11":"1-11","12":"1"}),
    ] {
        let mut data = collision();
        data["mal:48549"]["anilist:162670"] = bad;
        assert!(anibridge::build_cache(&data).split_seasons.is_empty());
    }
    for key in ["mal:48549", "mal:55644"] {
        let mut data = collision();
        data[key]["anilist:999"] = json!({"1":"1"});
        assert!(anibridge::build_cache(&data).split_seasons.is_empty());
    }
    let mut data = collision();
    data["mal:999"] = json!({"anilist:131518":{"1":"1"}});
    assert!(anibridge::build_cache(&data).split_seasons.is_empty());
}

#[test]
fn split_requires_unambiguous_identity_and_complete_dated_titles() {
    let cache = anibridge::build_cache(&collision());
    let pair = cache.split_seasons[&131518];
    let detail = season(true);
    let source = pair.title_source(detail.id, &detail).unwrap();
    assert!(pair.title_source(162670, &detail).is_none());
    let mut changed = detail.clone();
    changed.id_mal = Some(55644);
    assert!(pair.title_source(detail.id, &changed).is_none());
    let mut changed = detail.clone();
    changed.relations[0].episodes = Some(12);
    assert!(pair.title_source(detail.id, &changed).is_none());
    let mut changed = detail.clone();
    changed.relations.push(changed.relations[0].clone());
    assert!(pair.title_source(detail.id, &changed).is_none());
    let mut episodes: HashMap<_, _> = (1..=11)
        .map(|n| {
            (
                n,
                jikan::EpisodeInfo {
                    title: format!("Chapter {n}"),
                    aired: format!("2023-04-{:02}", n + 5),
                },
            )
        })
        .collect();
    assert!(source.confirms(&episodes));
    for (n, date) in [
        (1, "2023-04-05"),
        (2, "2023-04-06"),
        (11, ""),
        (11, "2023-10-12"),
    ] {
        let mut bad = episodes.clone();
        bad.get_mut(&n).unwrap().aired = date.into();
        assert!(!source.confirms(&bad));
    }
    episodes.get_mut(&4).unwrap().title = "Episode 4".into();
    assert!(!source.confirms(&episodes));
    episodes.remove(&4);
    assert!(!source.confirms(&episodes));
}
