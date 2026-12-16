//! Wiremock coverage for the blocklist gate inside the RSS sync loop
//! (`services::rss::sync_once`). A release the misgrab sweep removed,
//! or the user failed, must never be re-grabbed from a feed: by hash
//! when the item carries one, by exact title for the same series when
//! it does not. Drives a real direct feed through ranking and client
//! dispatch so a blocked release cannot hide an eligible alternative.
//!
//! No env var to coordinate: the feed URL is a table row. Nyaa's own
//! RSS is switched off in the seeded config (it is on by default) so
//! the only source is the wiremock feed.

use async_trait::async_trait;
use ryokan::models::direct_rss_feeds::{self, DirectRssFeedForm};
use ryokan::models::{grabbed_torrents, rss};
use ryokan::services::download_client::{
    AddOutcome, DownloadClient, DownloadFile, DownloadItem, SelectiveOutcome,
};
use ryokan::services::rss::sync_once;
use ryokan::test_support::{build_test_app_state, in_memory_pool, seed_series};
use std::sync::{Arc, Mutex};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TITLE_BLOCKED: &str = "[Group] Blocklist Feed Show - 01 (1080p) [WEB].mkv";
const HASH_BLOCKED_TITLE: &str = "[Other] Blocklist Feed Show - 02 (1080p) [WEB].mkv";
const HASH_BLOCKED: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const CLEAN_TITLE: &str = "[Group] Blocklist Feed Show - 03 (1080p) [WEB].mkv";
const CLEAN_HASH: &str = "cccccccccccccccccccccccccccccccccccccccc";

/// Three items for three episodes of one series: the first is
/// blocklisted by title (its download link carries no hash), the
/// second by hash (magnet only), the third is clean.
fn feed_body() -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:nyaa="https://nyaa.si/xmlns/nyaa">
<channel>
<item>
<title>{TITLE_BLOCKED}</title>
<link>https://feed.example/view/1</link>
<guid>guid-feed-1</guid>
<nyaa:downloadurl>https://feed.example/torrent/1.torrent</nyaa:downloadurl>
<nyaa:seeders>1</nyaa:seeders>
</item>
<item>
<title>{HASH_BLOCKED_TITLE}</title>
<link>https://feed.example/view/2</link>
<guid>guid-feed-2</guid>
<nyaa:magneturi>magnet:?xt=urn:btih:{HASH_BLOCKED}</nyaa:magneturi>
<nyaa:infohash>{HASH_BLOCKED}</nyaa:infohash>
<nyaa:seeders>1</nyaa:seeders>
</item>
<item>
<title>{CLEAN_TITLE}</title>
<link>https://feed.example/view/3</link>
<guid>guid-feed-3</guid>
<nyaa:magneturi>magnet:?xt=urn:btih:{CLEAN_HASH}</nyaa:magneturi>
<nyaa:infohash>{CLEAN_HASH}</nyaa:infohash>
<nyaa:seeders>1</nyaa:seeders>
</item>
</channel>
</rss>"#
    )
}

fn feed_with_magnets(releases: &[(&str, &str)]) -> String {
    let items = releases
        .iter()
        .map(|(title, hash)| {
            format!(
                "<item><title>{title}</title><guid>{hash}</guid>\
                 <nyaa:magneturi>magnet:?xt=urn:btih:{hash}</nyaa:magneturi>\
                 <nyaa:infohash>{hash}</nyaa:infohash><nyaa:seeders>10</nyaa:seeders></item>"
            )
        })
        .collect::<String>();
    format!("<rss xmlns:nyaa=\"https://nyaa.si/xmlns/nyaa\"><channel>{items}</channel></rss>")
}

struct RecordingClient {
    add_calls: Mutex<Vec<(String, String)>>,
}

impl RecordingClient {
    fn add_calls(&self) -> Vec<(String, String)> {
        self.add_calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl DownloadClient for RecordingClient {
    async fn test(&self) -> Result<String, String> {
        Ok("mock".into())
    }
    async fn add_torrent(&self, url: &str, info_hash: &str) -> Result<AddOutcome, String> {
        self.add_calls
            .lock()
            .unwrap()
            .push((url.to_string(), info_hash.to_string()));
        Ok(AddOutcome::Added)
    }
    async fn add_torrent_with_file_filter(
        &self,
        _url: &str,
        _hash: &str,
        _pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
    ) -> Result<SelectiveOutcome, String> {
        Ok(SelectiveOutcome::FullDownload)
    }
    async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
        Ok(vec![])
    }
    async fn get_files(&self, _hash: &str) -> Result<Vec<DownloadFile>, String> {
        Ok(vec![])
    }
    async fn pause(&self, _hash: &str) -> Result<(), String> {
        Ok(())
    }
    async fn resume(&self, _hash: &str) -> Result<(), String> {
        Ok(())
    }
    async fn delete(&self, _hash: &str, _delete_files: bool) -> Result<(), String> {
        Ok(())
    }
    async fn set_file_wanted(
        &self,
        _hash: &str,
        _files: &[usize],
        _wanted: bool,
    ) -> Result<(), String> {
        Ok(())
    }
    fn sonarr_impl_name(&self) -> &'static str {
        "QBittorrent"
    }
}

/// A series whose first twelve episodes are monitored, so every feed
/// item above is wanted.
async fn seed_monitored_series(db: &sqlx::SqlitePool) -> i64 {
    let id = seed_series(db, 9101, "Blocklist Feed Show").await;
    sqlx::query("UPDATE series SET episodes = 12, monitor_mode = 'all' WHERE id = ?")
        .bind(id)
        .execute(db)
        .await
        .unwrap();
    id
}

/// The blocklist is `grabbed_torrents.state = 'failed'`; the sweep and
/// the user both write it that way.
async fn blocklist(db: &sqlx::SqlitePool, series_id: i64, hash: &str, title: &str) {
    let id = ryokan::test_support::seed_grabbed_torrent(db, series_id, hash, title, &[1]).await;
    sqlx::query(
        "UPDATE grabbed_torrents SET state = 'failed', failure_reason = 'misgrab' WHERE id = ?",
    )
    .bind(id)
    .execute(db)
    .await
    .unwrap();
}

#[tokio::test]
async fn rss_numbering_conflicts_never_reach_the_download_client() {
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/feed"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(feed_body())
                .insert_header("content-type", "application/rss+xml"),
        )
        .mount(&mock)
        .await;
    for provider_conflict in [false, true] {
        let db = in_memory_pool().await;
        let media = tempfile::tempdir().unwrap();
        ryokan::models::config::save_config(
            &db,
            &ryokan::models::config::Config {
                rss_enabled: false,
                media_root: media.path().to_string_lossy().into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let sid = seed_monitored_series(&db).await;
        if provider_conflict {
            ryokan::services::anibridge::seed_mapping_data_for_tests(&serde_json::json!({
                "mal:99901": { "anilist:9101": { "1-12": "2-13" } }
            }))
            .await;
            sqlx::query("UPDATE series SET mal_id = 99901 WHERE id = ?")
                .bind(sid)
                .execute(&db)
                .await
                .unwrap();
        } else {
            sqlx::query("UPDATE series SET cumulative_prior_episodes = 1 WHERE id = ?")
                .bind(sid)
                .execute(&db)
                .await
                .unwrap();
        }
        direct_rss_feeds::insert(
            &db,
            DirectRssFeedForm {
                name: "Numbering Feed",
                url: &format!("{}/feed", mock.uri()),
                enabled: true,
                download_client_id: None,
                request_timeout_secs: None,
            },
        )
        .await
        .unwrap();
        let client = Arc::new(RecordingClient {
            add_calls: Mutex::new(Vec::new()),
        });
        let state =
            build_test_app_state(db.clone(), Some(client.clone() as Arc<dyn DownloadClient>));
        let summary = sync_once(&state, "manual").await.unwrap();
        assert_eq!(summary.items_seen, 3);
        assert_eq!(summary.grabbed, 0);
        assert!(client.add_calls().is_empty());
        let decisions = rss::recent_decisions(&db, 10).await.unwrap();
        assert_eq!(decisions.len(), 3);
        assert!(
            decisions
                .iter()
                .all(|d| d.decision == "rejected" && d.reason.starts_with("Episode mapping:")),
            "{decisions:?}"
        );
        let grabs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM grabbed_torrents")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(grabs, 0);
    }
}

#[tokio::test]
async fn rss_sync_rejects_blocklisted_releases_by_hash_and_by_title() {
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/feed"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(feed_body())
                .insert_header("content-type", "application/rss+xml"),
        )
        .mount(&mock)
        .await;

    let db = in_memory_pool().await;
    let media = tempfile::tempdir().unwrap();
    ryokan::models::config::save_config(
        &db,
        &ryokan::models::config::Config {
            rss_enabled: false,
            media_root: media.path().to_string_lossy().into(),
            ..Default::default()
        },
    )
    .await
    .expect("seed config with the Nyaa feed off");
    let series_id = seed_monitored_series(&db).await;
    direct_rss_feeds::insert(
        &db,
        DirectRssFeedForm {
            name: "TestFeed",
            url: &format!("{}/feed", mock.uri()),
            enabled: true,
            download_client_id: None,
            request_timeout_secs: None,
        },
    )
    .await
    .unwrap();
    // By title: a failed row without a hash for this series.
    blocklist(&db, series_id, "", TITLE_BLOCKED).await;
    // By hash: a failed row under a different name, any series.
    blocklist(&db, series_id, HASH_BLOCKED, "[Old] Some Other Name").await;

    let client = Arc::new(RecordingClient {
        add_calls: Mutex::new(Vec::new()),
    });
    let state = build_test_app_state(db.clone(), Some(client.clone() as Arc<dyn DownloadClient>));

    let summary = sync_once(&state, "manual").await.expect("sync runs");
    let decisions = rss::recent_decisions(&db, 10).await.unwrap();
    assert_eq!(summary.items_seen, 3, "{summary:?}");
    assert_eq!(summary.matched, 3, "{summary:?}");
    assert_eq!(summary.grabbed, 1, "{summary:?}\n{decisions:#?}");
    assert_eq!(summary.skipped, 2, "{summary:?}");

    let calls = client.add_calls();
    assert_eq!(
        calls.len(),
        1,
        "only the clean item reaches the client: {calls:?}"
    );
    assert_eq!(calls[0].1, CLEAN_HASH);

    let rejected: Vec<&rss::RssDecision> = decisions
        .iter()
        .filter(|d| d.decision == "rejected")
        .collect();
    assert_eq!(rejected.len(), 2, "{decisions:?}");
    for d in &rejected {
        assert!(
            d.reason.starts_with("Blocklisted release"),
            "reason names the blocklist: {}",
            d.reason
        );
        assert_eq!(d.series_title, "Blocklist Feed Show");
    }
    let mut rejected_titles: Vec<&str> = rejected.iter().map(|d| d.title.as_str()).collect();
    rejected_titles.sort();
    assert_eq!(rejected_titles, vec![TITLE_BLOCKED, HASH_BLOCKED_TITLE]);
    let grabbed: Vec<&rss::RssDecision> = decisions
        .iter()
        .filter(|d| d.decision == "grabbed")
        .collect();
    assert_eq!(grabbed.len(), 1);
    assert_eq!(grabbed[0].title, CLEAN_TITLE);

    // Only the clean grab left a pending row; the failed rows are as
    // seeded, and the sweep's tombstone keeps the rejected items from
    // being re-evaluated next tick.
    let pending = grabbed_torrents::get_all_pending(&db).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].hash, CLEAN_HASH);
    let saved = grabbed_torrents::get_release_mapping(&db, pending[0].id)
        .await
        .unwrap()
        .expect("RSS must retain the numbering decision with the pending grab");
    assert_eq!(saved.anilist_id, 9101);
    assert_eq!(saved.episodes(), vec![3]);
    assert_eq!(pending[0].episode_numbers, vec![3]);
    let failed: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM grabbed_torrents WHERE state = 'failed'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(failed, 2);
}

#[tokio::test]
async fn rss_sync_grabs_the_same_items_when_nothing_is_blocklisted() {
    // The control for the test above: the same feed with an empty
    // blocklist grabs all three, which proves the fixture clears every
    // other gate and the rejections really come from the blocklist.
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/feed"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(feed_body())
                .insert_header("content-type", "application/rss+xml"),
        )
        .mount(&mock)
        .await;

    let db = in_memory_pool().await;
    let media = tempfile::tempdir().unwrap();
    ryokan::models::config::save_config(
        &db,
        &ryokan::models::config::Config {
            rss_enabled: false,
            media_root: media.path().to_string_lossy().into(),
            ..Default::default()
        },
    )
    .await
    .expect("seed config with the Nyaa feed off");
    seed_monitored_series(&db).await;
    direct_rss_feeds::insert(
        &db,
        DirectRssFeedForm {
            name: "TestFeed",
            url: &format!("{}/feed", mock.uri()),
            enabled: true,
            download_client_id: None,
            request_timeout_secs: None,
        },
    )
    .await
    .unwrap();
    let client = Arc::new(RecordingClient {
        add_calls: Mutex::new(Vec::new()),
    });
    let state = build_test_app_state(db.clone(), Some(client.clone() as Arc<dyn DownloadClient>));

    let summary = sync_once(&state, "manual").await.expect("sync runs");
    assert_eq!(summary.grabbed, 3, "{summary:?}");
    assert_eq!(client.add_calls().len(), 3);
}

#[tokio::test]
async fn automatic_rss_skips_a_numbered_special_before_ranking_the_episode() {
    let special = "[Preferred] Blocklist Feed Show S01E03 Special 2 (1080p) [WEB].mkv";
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/feed"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(feed_with_magnets(&[
                (special, HASH_BLOCKED),
                (CLEAN_TITLE, CLEAN_HASH),
            ])),
        )
        .mount(&mock)
        .await;
    let db = in_memory_pool().await;
    let media = tempfile::tempdir().unwrap();
    ryokan::models::config::save_config(
        &db,
        &ryokan::models::config::Config {
            rss_enabled: false,
            preferred_groups: "Preferred,Group".into(),
            media_root: media.path().to_string_lossy().into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let sid = seed_monitored_series(&db).await;
    sqlx::query("UPDATE series SET format='TV' WHERE id=?")
        .bind(sid)
        .execute(&db)
        .await
        .unwrap();
    direct_rss_feeds::insert(
        &db,
        DirectRssFeedForm {
            name: "Regular episodes",
            url: &format!("{}/feed", mock.uri()),
            enabled: true,
            download_client_id: None,
            request_timeout_secs: None,
        },
    )
    .await
    .unwrap();
    let client = Arc::new(RecordingClient {
        add_calls: Mutex::new(Vec::new()),
    });
    let state = build_test_app_state(db.clone(), Some(client.clone()));
    let summary = sync_once(&state, "auto").await.unwrap();
    let decisions = rss::recent_decisions(&db, 10).await.unwrap();
    assert!(
        decisions.iter().any(|d| d.title == special
            && d.decision == "rejected"
            && d.reason.contains("numbered special")),
        "{decisions:#?}"
    );
    assert_eq!(summary.grabbed, 1, "{decisions:#?}");
    assert_eq!(
        client.add_calls(),
        vec![(
            format!("magnet:?xt=urn:btih:{CLEAN_HASH}"),
            CLEAN_HASH.into()
        )]
    );
}

#[tokio::test]
async fn automatic_rss_grabs_next_eligible_release_when_top_ranked_one_is_blocklisted() {
    const PREFERRED_TITLE: &str = "[Preferred] Blocklist Feed Show - 04 (1080p) [WEB].mkv";
    const FALLBACK_TITLE: &str = "[Fallback] Blocklist Feed Show - 04 (1080p) [WEB].mkv";
    const PREFERRED_HASH: &str = "dddddddddddddddddddddddddddddddddddddddd";
    const FALLBACK_HASH: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

    let mock = MockServer::start().await;
    let feed = feed_with_magnets(&[
        (PREFERRED_TITLE, PREFERRED_HASH),
        (FALLBACK_TITLE, FALLBACK_HASH),
    ]);
    let unavailable_feed = feed.replace(
        &format!("<nyaa:magneturi>magnet:?xt=urn:btih:{PREFERRED_HASH}</nyaa:magneturi>"),
        &format!(
            "<nyaa:downloadurl>{}/missing</nyaa:downloadurl>",
            mock.uri()
        ),
    );
    Mock::given(method("GET"))
        .and(path("/missing"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/unavailable"))
        .respond_with(ResponseTemplate::new(200).set_body_string(unavailable_feed))
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/feed"))
        .respond_with(ResponseTemplate::new(200).set_body_string(feed))
        .expect(2)
        .mount(&mock)
        .await;

    for (feed_path, block_preferred, (expected_title, expected_hash, rejected_title, reason)) in [
        (
            "/feed",
            false,
            (
                PREFERRED_TITLE,
                PREFERRED_HASH,
                FALLBACK_TITLE,
                "Lower score",
            ),
        ),
        (
            "/feed",
            true,
            (
                FALLBACK_TITLE,
                FALLBACK_HASH,
                PREFERRED_TITLE,
                "Blocklisted release",
            ),
        ),
        (
            "/unavailable",
            false,
            (
                FALLBACK_TITLE,
                FALLBACK_HASH,
                PREFERRED_TITLE,
                "Torrent metadata endpoint returned HTTP 404",
            ),
        ),
    ] {
        let db = in_memory_pool().await;
        let media = tempfile::tempdir().unwrap();
        ryokan::models::config::save_config(
            &db,
            &ryokan::models::config::Config {
                rss_enabled: false,
                preferred_groups: "Preferred,Fallback".into(),
                auto_redownload_failed: true,
                media_root: media.path().to_string_lossy().into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let series_id = seed_monitored_series(&db).await;
        if feed_path == "/unavailable" {
            sqlx::query("INSERT INTO torrent_seed_reviews(client_id,hash,name,verdict,reason,control,blocked_at) VALUES(1,?,'old torrent','rejected','fixture','retired',CURRENT_TIMESTAMP)")
                .bind("f".repeat(40)).execute(&db).await.unwrap();
        }
        if block_preferred {
            let id = ryokan::test_support::seed_grabbed_torrent(
                &db,
                series_id,
                PREFERRED_HASH,
                PREFERRED_TITLE,
                &[4],
            )
            .await;
            sqlx::query(
                "UPDATE grabbed_torrents SET state = 'failed', failure_reason = 'requirements_rejected' WHERE id = ?",
            )
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        }
        direct_rss_feeds::insert(
            &db,
            DirectRssFeedForm {
                name: "Ranking Feed",
                url: &format!("{}{feed_path}", mock.uri()),
                enabled: true,
                download_client_id: None,
                request_timeout_secs: None,
            },
        )
        .await
        .unwrap();
        let client = Arc::new(RecordingClient {
            add_calls: Mutex::new(Vec::new()),
        });
        let state = build_test_app_state(db.clone(), Some(client.clone()));

        let summary = sync_once(&state, "auto").await.unwrap();
        let decisions = rss::recent_decisions(&db, 10).await.unwrap();
        assert_eq!(summary.items_seen, 2, "{summary:?}");
        assert_eq!(summary.matched, 2, "{summary:?}");
        assert_eq!(summary.grabbed, 1, "{summary:?}\n{decisions:#?}");
        assert_eq!(summary.skipped, 1, "{summary:?}");
        assert_eq!(
            client.add_calls(),
            vec![(
                format!("magnet:?xt=urn:btih:{expected_hash}"),
                expected_hash.into()
            )]
        );
        assert_eq!(decisions.len(), 2, "{decisions:?}");
        assert!(
            decisions.iter().any(|decision| {
                decision.title == rejected_title
                    && decision.decision == "rejected"
                    && decision.reason.starts_with(reason)
            }),
            "{decisions:?}"
        );
        assert!(
            decisions.iter().any(|decision| {
                decision.title == expected_title && decision.decision == "grabbed"
            }),
            "{decisions:?}"
        );

        let pending = grabbed_torrents::get_all_pending(&db).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].hash, expected_hash);
        assert_eq!(pending[0].series_id, series_id);
        assert_eq!(pending[0].episode_numbers, vec![4]);
        assert_eq!(pending[0].download_client_id, Some(1));
        let saved = grabbed_torrents::get_release_mapping(&db, pending[0].id)
            .await
            .unwrap()
            .expect("RSS persists the episode numbering decision");
        assert_eq!(saved.anilist_id, 9101);
        assert_eq!(saved.episodes(), vec![4]);
    }
}

#[tokio::test]
async fn automatic_rss_retries_a_distinct_episode_source_after_its_cooldown() {
    const BLOCKED_TITLE: &str = "[Preferred] Blocklist Feed Show - 07 (1080p) [WEB].mkv";
    const BLOCKED_HASH: &str = "1111111111111111111111111111111111111111";
    const FALLBACK_TITLE: &str = "[Fallback] Blocklist Feed Show - 07 (1080p) [WEB].mkv";
    const FALLBACK_HASH: &str = "2222222222222222222222222222222222222222";
    const NEW_TITLE: &str = "[Preferred] Blocklist Feed Show - 08 (1080p) [WEB].mkv";
    const NEW_HASH: &str = "3333333333333333333333333333333333333333";

    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/feed"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(feed_with_magnets(&[
                (BLOCKED_TITLE, BLOCKED_HASH),
                (FALLBACK_TITLE, FALLBACK_HASH),
                (NEW_TITLE, NEW_HASH),
            ])),
        )
        .expect(2)
        .mount(&mock)
        .await;

    for (last_failure_age_minutes, expected_grabs) in [
        (120, vec![(FALLBACK_HASH, 7), (NEW_HASH, 8)]),
        (10, vec![(NEW_HASH, 8)]),
    ] {
        let db = in_memory_pool().await;
        let media = tempfile::tempdir().unwrap();
        ryokan::models::config::save_config(
            &db,
            &ryokan::models::config::Config {
                rss_enabled: false,
                preferred_groups: "Preferred,Fallback".into(),
                auto_redownload_failed: true,
                media_requirements_enabled: true,
                media_root: media.path().to_string_lossy().into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let series_id = seed_monitored_series(&db).await;
        for (title, hash, age) in [
            (BLOCKED_TITLE, BLOCKED_HASH, last_failure_age_minutes),
            (
                "[Earlier] Blocklist Feed Show - 07 (1080p) [WEB].mkv",
                "4444444444444444444444444444444444444444",
                180,
            ),
            (
                "[Old] Blocklist Feed Show - 07 (1080p) [WEB].mkv",
                "5555555555555555555555555555555555555555",
                240,
            ),
        ] {
            let grab_id =
                ryokan::test_support::seed_grabbed_torrent(&db, series_id, hash, title, &[7]).await;
            sqlx::query(
                "UPDATE grabbed_torrents SET state='failed', failure_reason='requirements_rejected',
                 grabbed_at=datetime('now', ?) WHERE id=?",
            )
            .bind(format!("-{age} minutes"))
            .bind(grab_id)
            .execute(&db)
            .await
            .unwrap();
        }

        direct_rss_feeds::insert(
            &db,
            DirectRssFeedForm {
                name: "Episode fallback feed",
                url: &format!("{}/feed", mock.uri()),
                enabled: true,
                download_client_id: None,
                request_timeout_secs: None,
            },
        )
        .await
        .unwrap();
        let client = Arc::new(RecordingClient {
            add_calls: Mutex::new(Vec::new()),
        });
        let state = build_test_app_state(db.clone(), Some(client.clone()));

        let summary = sync_once(&state, "auto").await.unwrap();
        let decisions = rss::recent_decisions(&db, 10).await.unwrap();
        assert_eq!(summary.items_seen, 3, "{summary:?}");
        assert_eq!(
            summary.grabbed as usize,
            expected_grabs.len(),
            "Latest E7 failure was {last_failure_age_minutes} minutes ago. {decisions:#?}"
        );
        let run = rss::latest_run(&db).await.unwrap().unwrap();
        assert_eq!(run.trigger_source, "auto");
        assert_eq!(run.status, "ok");
        assert!(
            decisions.iter().any(|entry| {
                entry.title == BLOCKED_TITLE
                    && entry.decision == "rejected"
                    && entry.reason.starts_with("Blocklisted release")
            }),
            "{decisions:#?}"
        );

        let mut adds = client.add_calls();
        adds.sort();
        assert_eq!(
            adds,
            expected_grabs
                .iter()
                .map(|(hash, _)| (format!("magnet:?xt=urn:btih:{hash}"), (*hash).to_owned()))
                .collect::<Vec<_>>(),
        );

        let mut pending = grabbed_torrents::get_all_pending(&db).await.unwrap();
        pending.sort_by(|left, right| left.hash.cmp(&right.hash));
        assert_eq!(pending.len(), expected_grabs.len());
        for (grab, (hash, episode)) in pending.iter().zip(expected_grabs) {
            assert_eq!(grab.hash, hash);
            assert_eq!(grab.series_id, series_id);
            assert_eq!(grab.episode_numbers, [episode]);
            assert_eq!(grab.download_client_id, Some(1));
            let mapping = grabbed_torrents::get_release_mapping(&db, grab.id)
                .await
                .unwrap()
                .expect("RSS must record the exact episode mapping");
            assert_eq!(mapping.anilist_id, 9101);
            assert_eq!(mapping.episodes(), [episode]);
        }
    }
}
