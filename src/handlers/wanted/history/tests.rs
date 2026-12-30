use super::*;
use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};
use serde_json::json;

async fn add(db: &sqlx::SqlitePool, id: i64, action: &str, reason: &str, detail: &str) -> i64 {
    let source = match action {
        "Failed" => "verification:",
        "Imported" => "import:",
        _ => "fixture:",
    };
    sqlx::query("INSERT INTO library_activity(operation_key,action,series_id,provider_id,title,reason,detail,note)
                 SELECT ?||hex(randomblob(16)),?,id,anilist_id,title,?,?,'' FROM series WHERE id=?")
        .bind(source).bind(action).bind(reason).bind(detail).bind(id)
        .execute(db).await.unwrap().last_insert_rowid()
}

fn scoped(id: i64) -> HistoryQuery {
    HistoryQuery {
        series_id: Some(id),
        provider_id: Some(701),
        tab: Some("cutoff".into()),
        ..Default::default()
    }
}

async fn render(db: &sqlx::SqlitePool, q: HistoryQuery, boosted: bool) -> String {
    page(
        State(build_test_app_state(db.clone(), None)),
        HxRequest(true),
        HxBoosted(boosted),
        Query(q),
    )
    .await
    .unwrap()
    .0
}

#[tokio::test]
async fn recurring_causes_count_checks_once_and_rank_by_breadth() {
    let db = in_memory_pool().await;
    let a = seed_series(&db, 701, "First").await;
    let b = seed_series(&db, 702, "Second").await;
    for id in [a, b] {
        add(&db, id, recent_episodes::STARTED, "", r#"{"episode":4}"#).await;
        add(
            &db,
            id,
            recent_episodes::FINISHED,
            "Episode 4: no matching release found",
            r#"{"outcome":"held","episode":4}"#,
        )
        .await;
    }
    for _ in 0..3 {
        add(
            &db,
            a,
            "Failed",
            "",
            r#"{"checks":{"4":"subtitles","2":"subtitles","3":"subtitles","9":"resolution"}}"#,
        )
        .await;
    }
    add(&db, a, "Download file rejected", "", r#"{"episodes":[2]}"#).await;
    add(&db, a, "Imported", "", r#"{"episodes":[2,3,4]}"#).await;
    add(
        &db,
        b,
        outcomes::FINISHED,
        "",
        r#"{"checks":{"queued":[1],"no_candidate":[2,4]}}"#,
    )
    .await;
    let html = render(&db, HistoryQuery::default(), true).await;
    assert!(html.contains("3 recurring blockers"));
    assert!(
        html.find("No eligible release").unwrap() < html.find("Below minimum resolution").unwrap()
    );
    assert!(html.contains("2 releases"));
    assert_eq!(html.matches("3 occurrences").count(), 2);
    assert!(html.contains("E02-E04"));
    assert!(html.contains("Later import recorded for E02-E04"));
    assert!(html.contains("Seen once"));
    assert!(!html.contains("E01"));
    assert!(html.contains("E02, E04"));
}

#[tokio::test]
async fn history_preserves_tab_and_exposes_only_known_evidence() {
    let db = in_memory_pool().await;
    let id = seed_series(&db, 701, "Example").await;
    let detail = json!({"episode":7,"outcome":"held","retry_at":1800000000,
        "search":{"episode_search":true,"pack_search":true,"indexers":3,"indexers_with_errors":1,"ranked":4,
        "packs_ranked":2,"policy_exclusions":1,"blocked":5,"title_holds":2},
        "url":"PRIVATE_SECRET"}).to_string();
    add(
        &db,
        id,
        recent_episodes::FINISHED,
        "Episode 7: no matching release found",
        &detail,
    )
    .await;
    add(
        &db,
        id,
        recent_episodes::FINISHED,
        "PRIVATE_REASON",
        r#"{"episode":6,"outcome":"held"}"#,
    )
    .await;
    add(
        &db,
        id,
        "Queued",
        "RSS queued a missing episode.",
        r#"{"episode":98}"#,
    )
    .await;
    add(
        &db,
        id,
        "Download file rejected",
        "",
        r#"{"episodes":[97],"recovered_from":1}"#,
    )
    .await;
    add(
        &db,
        id,
        "Imported",
        "",
        r#"{"episodes":[4,5],"installed_path":"PRIVATE_PATH"}"#,
    )
    .await;
    let fake = add(
        &db,
        id,
        "Failed",
        "PRIVATE_FAILURE",
        r#"{"checks":{"96":"resolution"}}"#,
    )
    .await;
    sqlx::query("UPDATE library_activity SET operation_key='failed:title' WHERE id=?")
        .bind(fake)
        .execute(&db)
        .await
        .unwrap();
    let partial = render(&db, scoped(id), false).await;
    assert!(!partial.contains("<body"));
    for text in [
        "E07",
        "E06",
        "E04-E05",
        "Episode search · 4 ranked",
        "Pack search · 2 ranked",
        "3 indexers",
        "1 with errors",
        "5 blocklist exclusions",
        "1 excluded by seeding policy",
        "2 unverified titles",
        "Retry set for",
        "RSS",
        "Queued",
        "Imported",
        "Full history",
        "tab=cutoff",
    ] {
        assert!(partial.contains(text), "{text}");
    }
    for text in [
        "PRIVATE",
        "E96",
        "E97",
        "E98",
        "0 ranked",
        "Below minimum resolution",
    ] {
        assert!(!partial.contains(text), "{text}");
    }
    let full = render(&db, scoped(id), true).await;
    assert!(full.contains("<body"));
    assert!(full.contains("/wanted?tab=cutoff"));
    assert!(!full.contains("PRIVATE"));
}

#[tokio::test]
async fn windows_and_pagination_exclude_removed_and_reassigned_releases() {
    let db = in_memory_pool().await;
    let id = seed_series(&db, 701, "Example").await;
    let first = add(&db, id, "Held", "Import protection: invalid file", "").await;
    sqlx::query("UPDATE library_activity SET occurred_at=datetime('now','-2 days') WHERE id=?")
        .bind(first)
        .execute(&db)
        .await
        .unwrap();
    let old = add(&db, id, "Held", "Paused a stalled download.", "ignored").await;
    sqlx::query("UPDATE library_activity SET provider_id=999 WHERE id=?")
        .bind(old)
        .execute(&db)
        .await
        .unwrap();
    let wrong = HistoryQuery {
        provider_id: Some(999),
        ..scoped(id)
    };
    assert_eq!(
        page(
            State(build_test_app_state(db.clone(), None)),
            HxRequest(false),
            HxBoosted(false),
            Query(wrong)
        )
        .await
        .unwrap_err()
        .0,
        StatusCode::NOT_FOUND
    );
    assert!(
        render(
            &db,
            HistoryQuery {
                days: Some(1),
                ..Default::default()
            },
            true
        )
        .await
        .contains("No acquisition activity")
    );
    assert!(
        render(&db, HistoryQuery::default(), true)
            .await
            .contains("Import protection")
    );
    for _ in 0..PAGE {
        add(&db, id, recent_episodes::FINISHED, "", "bad JSON").await;
    }
    let inline = render(&db, scoped(id), false).await;
    assert_eq!(
        inline
            .matches(r#"data-status="Result unavailable""#)
            .count(),
        INLINE
    );
    let full = render(&db, scoped(id), true).await;
    assert_eq!(
        full.matches(r#"data-status="Result unavailable""#).count(),
        PAGE
    );
    assert!(full.contains("Older events"));
    assert!(!full.contains("Stalled download"));
    let older = render(
        &db,
        HistoryQuery {
            before: Some(old + 1),
            ..scoped(id)
        },
        true,
    )
    .await;
    assert!(older.contains("Back to latest"));
    assert!(older.contains("Import protection"));
    assert!(!older.contains("Stalled download"));
    sqlx::query("DELETE FROM series WHERE id=?")
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    assert!(
        render(&db, HistoryQuery::default(), true)
            .await
            .contains("No acquisition activity")
    );
}

#[tokio::test]
async fn distinguish_a_hold_from_a_file_rejection_or_a_successful_search() {
    let db = in_memory_pool().await;
    let id = seed_series(&db, 701, "Example").await;
    add(
        &db,
        id,
        "Held",
        "The subtitle check was interrupted. Retrying the retained file in one hour.",
        "",
    )
    .await;
    add(&db, id, "Held", "Episode mapping: unavailable", "").await;
    add(
        &db,
        id,
        "Search completed",
        "",
        r#"{"grabbed":[{}],"skipped":[]}"#,
    )
    .await;
    add(
        &db,
        id,
        "Failed",
        "",
        r#"{"checks":{"8":"dialogue_audio","9":"subtitles"}}"#,
    )
    .await;
    add(
        &db,
        id,
        recent_episodes::PACK_CHECK,
        "",
        r#"{"episodes":[1,2,3]}"#,
    )
    .await;
    add(
        &db,
        id,
        recent_episodes::FINISHED,
        "qBittorrent skipped every file. This torrent contained only ZIP or RAR archives and no video.",
        r#"{"outcome":"held","episode":3}"#,
    )
    .await;
    let html = render(&db, scoped(id), true).await;
    for text in [
        "Subtitle verification interrupted",
        "Unverified episode numbering",
        "1 queued",
        "Required audio missing",
        "Selectable subtitle check failed",
        "Season pack",
        "E01-E03",
        "Archive contains no playable video",
    ] {
        assert!(html.contains(text), "{text}");
    }
    assert!(!html.contains("Imported"));
}

#[tokio::test]
async fn replacement_attempts_are_visible_and_later_imports_do_not_hide_a_new_hold() {
    let db = in_memory_pool().await;
    let id = seed_series(&db, 701, "Example").await;
    for _ in 0..2 {
        add(
            &db,
            id,
            "Failed",
            "",
            r#"{"checks":{"1":"subtitles","2":"subtitles"}}"#,
        )
        .await;
        add(&db, id, "Imported", "", r#"{"episodes":[1,2]}"#).await;
    }
    add(&db, id, "Failed", "", r#"{"checks":{"2":"subtitles"}}"#).await;
    add(&db,id,crate::services::redownload::REPLACEMENT_FINISHED,"",
        r#"{"episode":2,"outcome":"queued","search":{"episode_search":true,"listings":21,"ranked":3}}"#).await;
    let html = render(&db, HistoryQuery::default(), true).await;
    assert!(html.contains("Later import recorded for E01</small>"));
    assert!(html.contains("3 occurrences"));
    let html = render(&db, scoped(id), false).await;
    assert!(html.contains("Replacement search"));
    assert!(html.contains("21 results before deduplication"));
    assert!(html.contains("Episode search · 3 ranked"));
    assert!(!html.contains("Episode check"));
}

#[tokio::test]
async fn historical_holds_keep_reasons_separate_from_samples_and_pacing() {
    let db = in_memory_pool().await;
    let id = seed_series(&db, 701, "Example").await;
    for reason in [
        "Episode 1: Could not verify any ranked torrent source (2 checked). Source excluded by seeding policy. No eligible alternative found.",
        "Season pack (3 missing episodes): no matching release found",
        "Previous attempt is stalled; review it before another automatic download",
        "Settings or release identity changed during the search; it will be checked again",
        "Could not verify the release identity from 3 candidate titles. Review PRIVATE in Interactive Search.",
        crate::services::auto_search::PACK_NUMBERING_HOLD,
    ] {
        add(
            &db,
            id,
            recent_episodes::FINISHED,
            reason,
            r#"{"outcome":"held","episode":1,"hold_streak":6}"#,
        )
        .await;
    }
    let html = render(&db, HistoryQuery::default(), true).await;
    for label in [
        "Seeding policy exclusions",
        "No eligible release",
        "Previous attempt needs review",
        "Unverified title match",
        "Unverified episode numbering",
    ] {
        assert!(html.contains(label), "{label}");
    }
    assert!(html.contains("0 recurring blockers"));
    assert_eq!(html.matches("1 occurrence").count(), 5);
    assert!(!html.contains("PRIVATE"));
    assert!(!html.contains("could not be grouped"));
    let html = render(&db, scoped(id), false).await;
    assert!(html.contains("Deferred"));
    assert!(!html.contains("PRIVATE"));
}

#[tokio::test]
async fn scheduled_pack_hold_explains_the_checked_slots() {
    let db = in_memory_pool().await;
    let id = seed_series(&db, 701, "Harbor Crossings").await;
    add(
        &db,
        id,
        outcomes::FINISHED,
        "",
        r#"{"checks":{"pack_retry_checked":[1,2,8,10,12,20]}}"#,
    )
    .await;
    let html = render(&db, scoped(id), false).await;
    assert!(html.contains("No alternate pack queued"));
    assert!(html.contains("E01-E02, E08, E10, E12, E20"));
}

#[tokio::test]
async fn pack_history_shows_structured_decisions_only_on_the_matching_release() {
    let db = in_memory_pool().await;
    let id = seed_series(&db, 701, "Harbor Crossings").await;
    let other = seed_series(&db, 702, "Other").await;
    add(
        &db,
        id,
        crate::services::auto_search::pack_decisions::ACTION,
        "PRIVATE",
        &json!({
            "episodes":[1,2,8,10,12,20],
            "packs":[
                {"id":42,"reason":"measuring","height":0,"group":"Alternate","mib":20480},
                {"id":43,"reason":"budget","height":1080,"group":"https://PRIVATE/","mib":0},
                {"id":44,"reason":"blocked","height":720,"group":"<script>PRIVATE","mib":0},
                {"id":46,"reason":"file_number","height":1080,"group":"One","mib":20480},
                {"id":47,"reason":"overlap","height":1080,"group":"Two","mib":10240},
                {"id":45,"reason":"previous","height":1080,"group":"Old","mib":1000,"prior":[2,"subtitles"]}
            ],"omitted":3
        })
        .to_string(),
    )
    .await;
    for boosted in [false, true] {
        let html = render(&db, scoped(id), boosted).await;
        for text in [
            "Pack decisions (6)",
            "Multiple files map to the same episode",
            "A video filename does not give a clear episode number",
            "E02 · The replacement failed the selectable subtitle check.",
            "E01-E02, E08, E10, E12, E20",
            "Alternate · Unlabelled · 20.0 GiB",
            "measure each selected video",
            "Deferred to a later scan",
            "On the blocklist",
            "3 additional listings omitted",
        ] {
            assert!(html.contains(text), "{text}");
        }
        assert!(!html.contains("PRIVATE"));
    }
    let different = HistoryQuery {
        provider_id: Some(702),
        ..scoped(other)
    };
    assert!(
        !render(&db, different, false)
            .await
            .contains("Pack decisions")
    );
    assert!(
        records(&db, None, 7, i64::MAX, 10)
            .await
            .unwrap()
            .is_empty()
    );
}
