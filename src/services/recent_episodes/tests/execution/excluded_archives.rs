use super::*;
use crate::services::{download_client::rebuild_clients_cache, post_processing};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const TITLE: &str = "[SubsPlease] Test Series - 07 [1080p WEB-DL]";

async fn pending(state: &AppState) -> (grabbed_torrents::GrabbedTorrent, i64) {
    let db = &state.db;
    let sid = series::get_by_anilist_id(db, 101)
        .await
        .unwrap()
        .unwrap()
        .id;
    let hash = "a".repeat(40);
    let at = chrono::Utc::now().timestamp() - 120;
    let mapping = serde_json::json!({"version":1,"anilist_id":101,"tv_series":true,
        "source_first":7,"source_last":7,"target_first":7,"source_season":1,"basis":"season_relative"});
    sqlx::query("INSERT INTO grabbed_torrents(hash,torrent_name,series_id,episode_numbers,
        download_client_id,grabbed_at,release_mapping,verification,source_url,completed_seen_at,import_wait)
        VALUES(?,?,?,'[7]',1,datetime(?,'unixepoch'),?,'unverifiable','https://fixture.invalid/item',CURRENT_TIMESTAMP,'Waiting')")
        .bind(&hash).bind(TITLE).bind(sid).bind(at).bind(mapping.to_string()).execute(db).await.unwrap();
    sqlx::query(
        "INSERT INTO episode_quality_tags(series_id,episode_number,release_title,updated_at)
        VALUES(?,7,?,datetime(?,'unixepoch'))",
    )
    .bind(sid)
    .bind(TITLE)
    .bind(at)
    .execute(db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO episode_grab_history(series_id,episode_number,quality_tag,release_title,release_group,file_name,size_bytes,is_batch,state,grabbed_at)
        VALUES(?,7,'WEB-1080p',?,'',?,0,0,'grabbed',datetime(?,'unixepoch'))")
        .bind(sid).bind(TITLE).bind(TITLE).bind(at).execute(db).await.unwrap();
    sqlx::query(
        "INSERT INTO rss_runs(started_at,finished_at,trigger_source,status,grabbed)
        VALUES(datetime(?1,'unixepoch','-6 seconds'),datetime(?1,'unixepoch'),'auto','ok',1)",
    )
    .bind(at)
    .execute(db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO rss_seen(item_key,title,series_id,link,source,decision,reason)
        VALUES(?,?,?,'https://fixture.invalid/item','nyaa','rejected','Logical episode already has a current queued owner | test')")
        .bind(format!("hash:{hash}")).bind(TITLE).bind(sid).execute(db).await.unwrap();
    (
        grabbed_torrents::get_all_pending(db)
            .await
            .unwrap()
            .remove(0),
        at,
    )
}

async fn native(state: &AppState, job: serde_json::Value, files: serde_json::Value) -> MockServer {
    let server = MockServer::start().await;
    sqlx::query("UPDATE download_clients SET url=?,label='anime' WHERE id=1")
        .bind(server.uri())
        .execute(&state.db)
        .await
        .unwrap();
    rebuild_clients_cache(&state.download_clients, &state.db).await;
    Mock::given(method("POST"))
        .and(path("/api/v2/auth/login"))
        .respond_with(ResponseTemplate::new(200).set_body_string("Ok."))
        .mount(&server)
        .await;
    for (endpoint, body) in [("info", serde_json::json!([job])), ("files", files)] {
        Mock::given(method("GET"))
            .and(path(format!("/api/v2/torrents/{endpoint}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
    }
    server
}

fn native_job(at: i64) -> serde_json::Value {
    serde_json::json!({"category":"anime","hash":"a".repeat(40),"added_on":at,"state":"stalledUP",
        "total_size":300,"size":0,"amount_left":0,"progress":0,"downloaded":0,"uploaded":0,
        "name":"Test","eta":0,"dlspeed":0,"upspeed":0})
}

fn files() -> serde_json::Value {
    serde_json::json!([{"name":"folder/episode.ZIP","size":100,"priority":0,"progress":0,"index":0},
        {"name":"folder/other.rar","size":200,"priority":0,"progress":0,"index":1}])
}

#[tokio::test]
async fn excluded_archives_release_exact_attempt_and_recover_with_next_source() {
    let (state, client, _root) = state(0).await;
    let (grab, at) = pending(&state).await;
    let processing = build_test_app_state(state.db.clone(), None);
    let server = native(&processing, native_job(at), files()).await;
    post_processing::run_once(&processing).await;
    let requests = server.received_requests().await.unwrap();
    assert!(requests.iter().all(|r| matches!(
        r.url.path(),
        "/api/v2/auth/login" | "/api/v2/torrents/files" | "/api/v2/torrents/info"
    )));
    let receipt:(String,String,Option<String>,String,i64)=sqlx::query_as(
        "SELECT g.state,g.failure_reason,g.import_wait,h.state,(SELECT count(*) FROM episode_quality_tags)
        FROM grabbed_torrents g JOIN episode_grab_history h ON h.series_id=g.series_id WHERE g.id=?")
        .bind(grab.id).fetch_one(&state.db).await.unwrap();
    assert_eq!(
        receipt,
        (
            "failed".into(),
            grabbed_torrents::excluded_archive::REASON.into(),
            None,
            "failed".into(),
            0
        )
    );
    let html = wanted(&state).await;
    assert!(
        html.contains("only ZIP or RAR archives")
            && html.contains("Eligible for the next automatic pass"),
        "{html}"
    );
    let other = "b".repeat(40);
    assert!(
        !grabbed_torrents::is_blocklisted_source(
            &state.db,
            grab.series_id,
            &other,
            TITLE,
            crate::services::release_availability::Protocol::Torrent
        )
        .await
    );
    ranked_sources(
        &state,
        &format!("magnet:?xt=urn:btih:{}", grab.hash),
        &format!("magnet:?xt=urn:btih:{other}"),
        ["a", "b"],
    )
    .await;
    let summary = run_once(&state).await.unwrap();
    assert!(summary.contains("1 queued"), "{summary}");
    let jobs = grabbed_torrents::get_all_pending(&state.db).await.unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].episode_numbers, [7]);
    assert_eq!(jobs[0].hash, other);
    assert!(run_once(&state).await.unwrap().contains("0 queued"));
    assert_eq!(client.adds.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn excluded_archives_require_fresh_complete_client_evidence() {
    let (state, _, _root) = state(0).await;
    let (grab, at) = pending(&state).await;
    let mut listing = files();
    let mut job = native_job(at);
    let server = native(&state, job.clone(), listing.clone()).await;
    let client = state.client_by_id(1).await.unwrap();
    let expected = client.get_files(&grab.hash).await.unwrap();
    assert_eq!(
        client
            .confirm_skipped_manifest(&grab.hash, &expected)
            .await
            .unwrap(),
        Some(at)
    );
    drop(server);
    let mut cases = Vec::new();
    for (field, changed) in [
        ("category", serde_json::json!("elsewhere")),
        ("hash", serde_json::json!("b".repeat(40))),
        ("state", serde_json::json!("pausedUP")),
        ("state", serde_json::json!("downloading")),
        ("total_size", 301.into()),
        ("downloaded", 1.into()),
        ("uploaded", 1.into()),
        ("amount_left", 1.into()),
        ("size", 1.into()),
        ("upspeed", 1.into()),
    ] {
        let mut other = job.clone();
        other[field] = changed;
        cases.push((other, files()));
    }
    for (field, changed) in [
        ("priority", 1.into()),
        ("progress", 1.into()),
        ("name", "file.mkv".into()),
        ("index", 3.into()),
    ] {
        let mut other = files();
        other[1][field] = changed;
        cases.push((native_job(at), other));
    }
    job.as_object_mut().unwrap().remove("uploaded");
    cases.push((job, files()));
    listing.as_array_mut().unwrap().pop();
    cases.push((native_job(at), listing));
    cases.push((native_job(at), serde_json::json!([])));
    for (job, listing) in cases {
        let _server = native(&state, job, listing).await;
        let client = state.client_by_id(1).await.unwrap();
        assert!(!matches!(
            client.confirm_skipped_manifest(&grab.hash, &expected).await,
            Ok(Some(_))
        ));
    }
}

#[tokio::test]
async fn excluded_archives_require_one_automatic_monitored_owner_and_atomic_history() {
    let (state, _, _root) = state(0).await;
    let (grab, at) = pending(&state).await;
    let db = &state.db;
    let completed = grabbed_torrents::completed_seen_at(db, grab.id)
        .await
        .unwrap();
    let finish = |when| grabbed_torrents::excluded_archive::finish(db, &grab, &completed, when);
    assert!(!finish(at - 3600).await.unwrap());
    assert!(!finish(at + 120).await.unwrap());
    for statement in [
        "UPDATE rss_runs SET trigger_source='manual'",
        "UPDATE rss_runs SET grabbed=2",
        "UPDATE rss_seen SET item_key='hash:other'",
        "UPDATE rss_seen SET title='Other'",
        "UPDATE rss_seen SET decision='skipped'",
        "UPDATE episode_monitor_state SET monitored=0",
        "UPDATE episode_airings SET airing_at=0",
        "UPDATE episode_quality_tags SET manual_override=1",
        "UPDATE episode_quality_tags SET state='completed'",
        "UPDATE episode_quality_tags SET needs_review=1",
        "UPDATE episode_grab_history SET match_kind='manual'",
        "UPDATE grabbed_torrents SET verification='whitelisted'",
        "UPDATE grabbed_torrents SET state='removed'",
        "UPDATE grabbed_torrents SET grabbed_at=CURRENT_TIMESTAMP",
        "UPDATE grabbed_torrents SET release_mapping=NULL",
        "UPDATE grabbed_torrents SET replacement_episode=7",
        "UPDATE grabbed_torrents SET episode_numbers='[7,8]'",
        "UPDATE grabbed_torrents SET is_batch=1",
        "UPDATE grabbed_torrents SET download_client_id=NULL",
        "INSERT INTO grabbed_torrents(hash,series_id,episode_numbers) SELECT 'other',series_id,'[7]' FROM grabbed_torrents",
        "INSERT INTO pending_grabs(preview_id,info_hash,created_at,heartbeat_at) SELECT 'pick',hash,0,0 FROM grabbed_torrents",
        "INSERT INTO episode_grab_history(series_id,episode_number) SELECT series_id,7 FROM grabbed_torrents",
    ] {
        let (other, _, _root) = super::state(0).await;
        let (saved, added) = pending(&other).await;
        let stamp = grabbed_torrents::completed_seen_at(&other.db, saved.id)
            .await
            .unwrap();
        sqlx::query(statement).execute(&other.db).await.unwrap();
        assert!(
            !grabbed_torrents::excluded_archive::finish(&other.db, &saved, &stamp, added)
                .await
                .unwrap(),
            "{statement}"
        );
    }
    sqlx::query("CREATE TRIGGER refuse_history BEFORE UPDATE ON episode_grab_history BEGIN SELECT RAISE(ABORT,'fixture'); END").execute(db).await.unwrap();
    assert!(finish(at).await.is_err());
    assert_eq!(
        grabbed_torrents::get_all_pending(db).await.unwrap().len(),
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM library_activity")
            .fetch_one(db)
            .await
            .unwrap(),
        0
    );
    sqlx::query("DROP TRIGGER refuse_history")
        .execute(db)
        .await
        .unwrap();
    assert!(finish(at).await.unwrap());
    assert!(!finish(at).await.unwrap());
}

async fn subscribe(state: &AppState, hash: &str) -> MockServer {
    use crate::models::direct_rss_feeds::{self, DirectRssFeedForm};
    let feed = MockServer::start().await;
    let feed_body = format!(
        r#"<rss xmlns:nyaa="https://nyaa.si/xmlns/nyaa"><channel>
        <item><title>{TITLE}</title><guid>{hash}</guid>
        <nyaa:magneturi>magnet:?xt=urn:btih:{hash}</nyaa:magneturi>
        <nyaa:infohash>{hash}</nyaa:infohash><nyaa:seeders>10</nyaa:seeders></item>
        </channel></rss>"#
    );
    Mock::given(method("GET"))
        .and(path("/feed"))
        .respond_with(ResponseTemplate::new(200).set_body_string(feed_body))
        .mount(&feed)
        .await;
    let db = &state.db;
    *state.indexers.write().await = Arc::new(vec![]);
    direct_rss_feeds::insert(
        db,
        DirectRssFeedForm {
            name: "Episodes",
            url: &format!("{}/feed", feed.uri()),
            enabled: true,
            download_client_id: None,
            request_timeout_secs: None,
        },
    )
    .await
    .unwrap();
    feed
}

#[tokio::test]
async fn excluded_archives_use_the_original_rss_add_after_the_feed_changes() {
    for (mode, eligible) in [(0, true), (6, false)] {
        let (state, _, _root) = state(mode).await;
        let db = &state.db;
        let _feed = subscribe(&state, &"a".repeat(40)).await;
        let summary = crate::services::rss::sync_once(&state, "auto")
            .await
            .unwrap();
        assert_eq!(
            summary.grabbed,
            1,
            "{summary:?} {:?}",
            crate::models::rss::recent_decisions(db, 10).await
        );
        let grab = grabbed_torrents::get_all_pending(db)
            .await
            .unwrap()
            .remove(0);
        sqlx::query("DELETE FROM rss_seen")
            .execute(db)
            .await
            .unwrap();
        sqlx::query("UPDATE rss_runs SET grabbed=2")
            .execute(db)
            .await
            .unwrap();
        sqlx::query("UPDATE grabbed_torrents SET verification='unverifiable',completed_seen_at=CURRENT_TIMESTAMP").execute(db).await.unwrap();
        let (completed, added): (String, i64) =
            sqlx::query_as("SELECT completed_seen_at,unixepoch(grabbed_at) FROM grabbed_torrents")
                .fetch_one(db)
                .await
                .unwrap();
        assert_eq!(
            grabbed_torrents::excluded_archive::finish(db, &grab, &completed, added)
                .await
                .unwrap(),
            eligible
        );
    }
}

#[tokio::test]
async fn excluded_archives_respect_disabled_recovery_and_retry_failed_readback() {
    let (state, _, _root) = state(0).await;
    let (grab, at) = pending(&state).await;
    let db = &state.db;
    sqlx::query("UPDATE config SET auto_redownload_failed=0")
        .execute(db)
        .await
        .unwrap();
    let _server = native(&state, native_job(at), files()).await;
    post_processing::run_once(&state).await;
    assert_eq!(
        grabbed_torrents::get_all_pending(db).await.unwrap().len(),
        1
    );
    sqlx::query("UPDATE config SET auto_redownload_failed=1, import_stall_hours=1")
        .execute(db)
        .await
        .unwrap();
    sqlx::query("UPDATE grabbed_torrents SET completed_seen_at=datetime('now','-2 hours')")
        .execute(db)
        .await
        .unwrap();
    let mut broken = native_job(at);
    broken.as_object_mut().unwrap().remove("amount_left");
    let _broken = native(&state, broken, files()).await;
    post_processing::run_once(&state).await;
    let wait: String = sqlx::query_scalar(
        "SELECT import_wait FROM grabbed_torrents WHERE id=? AND state='pending'",
    )
    .bind(grab.id)
    .fetch_one(db)
    .await
    .unwrap();
    assert!(wait.contains("confirm"), "{wait}");
    let _restored = native(&state, native_job(at), files()).await;
    post_processing::run_once(&state).await;
    let reason: String = sqlx::query_scalar(
        "SELECT failure_reason FROM grabbed_torrents WHERE id=? AND state='failed'",
    )
    .bind(grab.id)
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(reason, grabbed_torrents::excluded_archive::REASON);
}

#[tokio::test]
async fn excluded_archives_before_airtime_release_the_owner_but_wait_to_retry() {
    let (state, client, _root) = state(0).await;
    let db = &state.db;
    // With a known episode count the 'all' monitor includes future slots.
    sqlx::query("UPDATE series SET episodes=12, status='RELEASING'")
        .execute(db)
        .await
        .unwrap();
    let (grab, added) = pending(&state).await;
    sqlx::query("UPDATE episode_airings SET airing_at=unixepoch('now')+3600")
        .execute(db)
        .await
        .unwrap();
    let completed = grabbed_torrents::completed_seen_at(db, grab.id)
        .await
        .unwrap();
    assert!(
        grabbed_torrents::excluded_archive::finish(db, &grab, &completed, added)
            .await
            .unwrap()
    );
    let other = "b".repeat(40);
    let _feed = subscribe(&state, &other).await;
    let early = crate::services::rss::sync_once(&state, "auto")
        .await
        .unwrap();
    assert_eq!(early.grabbed, 0);
    let decisions = crate::models::rss::recent_decisions(db, 10).await.unwrap();
    assert!(
        decisions.iter().any(|d| d.reason.contains("has not aired")),
        "{decisions:?}"
    );
    run_once(&state).await.unwrap();
    assert_eq!(client.adds.load(Ordering::SeqCst), 0);
    sqlx::query("UPDATE episode_airings SET airing_at=unixepoch('now')-1")
        .execute(db)
        .await
        .unwrap();
    let aired = crate::services::rss::sync_once(&state, "auto")
        .await
        .unwrap();
    assert_eq!(
        aired.grabbed,
        1,
        "{aired:?} {:?}",
        crate::models::rss::recent_decisions(db, 10).await
    );
    let jobs = grabbed_torrents::get_all_pending(db).await.unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].hash, other);
    assert_eq!(jobs[0].episode_numbers, [7]);
    assert_eq!(client.adds.load(Ordering::SeqCst), 1);
}
