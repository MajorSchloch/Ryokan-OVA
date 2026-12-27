use super::*;
use crate::models::grabbed_torrents;
use crate::services::download_client::{
    AddOutcome, DownloadClient, DownloadFile, DownloadItem, SelectiveOutcome,
};
use crate::services::indexers::{Indexer, IndexerCaps, Release, SearchQuery};
use crate::services::redownload;
use crate::test_support::build_test_app_state;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::Notify;

#[derive(Default)]
struct AddGate {
    armed: AtomicBool,
    entered: Notify,
    finish: Notify,
}

struct Client {
    adds: AtomicUsize,
    queue_checks: AtomicUsize,
    duplicate: bool,
    reject_add: AtomicBool,
    gate: Option<AddGate>,
}
#[async_trait::async_trait]
impl DownloadClient for Client {
    async fn test(&self) -> Result<String, String> {
        Ok("fixture".into())
    }
    async fn add_torrent(&self, _: &str, _: &str) -> Result<AddOutcome, String> {
        self.adds.fetch_add(1, Ordering::SeqCst);
        if let Some(gate) = &self.gate
            && gate.armed.swap(false, Ordering::SeqCst)
        {
            gate.entered.notify_one();
            gate.finish.notified().await;
        }
        if self.reject_add.load(Ordering::SeqCst) {
            return Err("Fixture rejected the download submission".into());
        }
        Ok(if self.duplicate {
            AddOutcome::AlreadyPresent
        } else {
            AddOutcome::Added
        })
    }
    async fn add_torrent_with_file_filter(
        &self,
        _: &str,
        _: &str,
        _: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
    ) -> Result<SelectiveOutcome, String> {
        panic!("recent recovery must not use pack selection")
    }
    async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
        self.queue_checks.fetch_add(1, Ordering::SeqCst);
        Ok(vec![])
    }
    async fn get_files(&self, _: &str) -> Result<Vec<DownloadFile>, String> {
        Ok(vec![])
    }
    async fn pause(&self, _: &str) -> Result<(), String> {
        panic!("existing state must be preserved")
    }
    async fn resume(&self, _: &str) -> Result<(), String> {
        panic!("recent recovery must not resume existing jobs")
    }
    async fn delete(&self, _: &str, _: bool) -> Result<(), String> {
        panic!("recent recovery must not delete")
    }
    async fn set_file_wanted(&self, _: &str, _: &[usize], _: bool) -> Result<(), String> {
        panic!("recent recovery must not change selections")
    }
    fn sonarr_impl_name(&self) -> &'static str {
        "QBittorrent"
    }
}
struct Source {
    db: SqlitePool,
    sid: i64,
    mode: u8,
    releases: Option<Vec<Release>>,
    changed: AtomicBool,
    queries: std::sync::Mutex<Vec<String>>,
}
#[async_trait::async_trait]
impl Indexer for Source {
    fn id(&self) -> i64 {
        91
    }
    fn name(&self) -> &str {
        "Fixture"
    }
    fn priority(&self) -> i32 {
        1
    }
    fn is_private_tracker(&self) -> bool {
        false
    }
    async fn caps(&self) -> Result<IndexerCaps, String> {
        Ok(Default::default())
    }
    async fn search(&self, query: &SearchQuery) -> Result<Vec<Release>, String> {
        self.queries.lock().unwrap().push(query.q.clone());
        if let Some(releases) = &self.releases {
            if self.mode == 9 {
                // This indexer tokenizes "07" and "S01E07" separately.
                let qualified = query.q == "Test Series S01E07";
                return Ok(releases
                    .iter()
                    .filter(|r| r.guid.starts_with("exact-") == qualified)
                    .cloned()
                    .collect());
            }
            return Ok(releases.clone());
        }
        if !self.changed.swap(true, Ordering::SeqCst) {
            match self.mode {
                1 => crate::models::monitoring::set_episode_monitored(&self.db, self.sid, 7, false)
                    .await
                    .unwrap(),
                2 => {
                    sqlx::query("UPDATE config SET required_audio_languages='es'")
                        .execute(&self.db)
                        .await
                        .unwrap();
                }
                3 => {
                    sqlx::query("INSERT INTO grabbed_torrents(hash,torrent_name,series_id,episode_numbers,state) VALUES('other','other source',?,'[7]','pending')").bind(self.sid).execute(&self.db).await.unwrap();
                }
                7 => {
                    sqlx::query("INSERT INTO grabbed_torrents(hash,torrent_name,series_id,episode_numbers,state,failure_reason) VALUES(?,'[SubsPlease] Test Series - 07 [1080p WEB-DL]',?,'[7]','failed','client_error')").bind("a".repeat(40)).bind(self.sid).execute(&self.db).await.unwrap();
                }
                _ => {}
            }
        }
        let episodes: &[i32] = if self.mode == 8 {
            &[2, 7, 8, 9, 10]
        } else {
            &[7]
        };
        Ok(episodes
            .iter()
            .map(|&episode| {
                let hash = if episode == 7 { "a".repeat(40) } else { format!("{episode:040x}") };
                let title = if self.mode == 5 {
                    "[SubsPlease] Test Series - 01-12 [1080p WEB-DL] [Batch]".into()
                } else {
                    format!("[SubsPlease] Test Series - {episode:02} [1080p WEB-DL]")
                };
                serde_json::from_value(serde_json::json!({
                    "indexer_id":91,"indexer_priority":1,"indexer_name":"Fixture",
                    "title":title,"guid":format!("episode-{episode}"),"link":"https://example.invalid/release.torrent",
                    "magnet":format!("magnet:?xt=urn:btih:{hash}"),
                    "publish_date":0,"size_bytes":500000000,"seeders":10,"leechers":0,
                    "info_hash":hash,"categories":[5070],
                    "download_volume_factor":null,"upload_volume_factor":null
                })).unwrap()
            })
            .collect())
    }
}
async fn state(mode: u8) -> (AppState, Arc<Client>, tempfile::TempDir) {
    let (db, mut cfg, t, root) = fixture().await;
    cfg.nyaa_enabled = false;
    cfg.seadex_enabled = false;
    cfg.media_requirements_enabled = true;
    cfg.required_audio_languages = "ja".into();
    cfg.required_subtitle_languages = "en".into();
    if mode == 8 {
        cfg.rss_interval_minutes = 1;
    }
    config::save_config(&db, &cfg).await.unwrap();
    sqlx::query("INSERT INTO indexers(id,name,kind,url,min_seeders,enabled) VALUES(91,'Fixture','torznab','https://example.invalid',1,1)").execute(&db).await.unwrap();
    sqlx::query("INSERT OR REPLACE INTO download_clients(id,name,kind,url,enabled,is_default) VALUES(1,'Fixture','qbittorrent','https://example.invalid',1,1)").execute(&db).await.unwrap();
    let detail=serde_json::from_value(serde_json::json!({
        "id":101,"id_mal":null,"title_romaji":"Test Series","title_english":"Test Series","title_native":"",
        "cover_url":"","banner_url":"","format":"TV","status":"RELEASING","status_display":"Airing","episodes":12,
        "season":"","description":"","genres":[],"score_is_ten_point":false,"score_class":"","synonyms":[],"streaming_episodes":[],"relations":[]
    })).unwrap();
    crate::models::metadata_cache::upsert(&db, t.series_id, 101, None, &detail)
        .await
        .unwrap();
    let client = Arc::new(Client {
        adds: AtomicUsize::new(0),
        queue_checks: AtomicUsize::new(0),
        duplicate: mode == 6,
        reject_add: AtomicBool::new(false),
        gate: (mode == 8).then(AddGate::default),
    });
    let state = build_test_app_state(db.clone(), Some(client.clone()));
    *state.indexers.write().await = Arc::new(vec![Arc::new(Source {
        db,
        sid: t.series_id,
        mode,
        releases: None,
        changed: AtomicBool::new(false),
        queries: Default::default(),
    })]);
    (state, client, root)
}

async fn run_once(state: &AppState) -> Result<String, String> {
    super::run_once(state, &mut SearchTurn::default()).await
}

#[tokio::test]
async fn installed_episode_marker_keeps_numeric_title_out_of_wanted_and_recovery() {
    let (state, client, root) = state(0).await;
    let folder = root.path().join("Test").join("Season 01");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("Test Series - E07 - 3 on Three [1080p WEB-DL].mkv"),
        b"fixture",
    )
    .unwrap();
    let release = series::get_by_anilist_id(&state.db, 101)
        .await
        .unwrap()
        .unwrap();
    let sid = release.id;
    let media_root = root.path().to_str().unwrap();
    let library = [release];
    let summaries = crate::handlers::library::summary::load(&state.db, media_root, &library)
        .await
        .unwrap();
    assert_eq!(summaries[&sid].episodes, 1);
    let disk =
        media::scan_series_folders_batch(media_root, vec![(sid, (&library[0]).into())]).await;
    let wanted = crate::handlers::wanted::build_missing_rows(
        &library,
        &disk,
        &[],
        &HashMap::from([(sid, 7)]),
        &HashMap::new(),
        &HashMap::from([(sid, HashSet::from([7]))]),
        "english",
    );
    assert!(wanted.is_empty());
    sqlx::query("INSERT INTO grabbed_torrents(hash,torrent_name,series_id,episode_numbers,state,imported_at) VALUES('previous','Previous import',?,'[7]','imported',CURRENT_TIMESTAMP)")
        .bind(sid)
        .execute(&state.db)
        .await
        .unwrap();

    let detail = run_once(&state).await.unwrap();
    assert!(
        detail.starts_with("Checked 0 missing episodes: 0 queued, 0 held, 0 errors"),
        "{detail}"
    );
    assert_eq!(client.adds.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn short_passes_finish_admitted_searches_discover_fresh_episodes_and_reserve_old_turns() {
    let (state, client, _root) = state(8).await;
    let sid = series::get_by_anilist_id(&state.db, 101)
        .await
        .unwrap()
        .unwrap()
        .id;
    let now = chrono::Utc::now().timestamp();
    for (episode, airing_at) in [
        (2, now - 400 * 86400),
        (8, now + 3600),
        (9, now - 7200),
        (10, now - 10800),
        (11, now - 600),
    ] {
        sqlx::query(
            "INSERT INTO episode_airings(series_id,episode,airing_at,duration_minutes) VALUES(?,?,?,24)",
        )
        .bind(sid)
        .bind(episode)
        .bind(airing_at)
        .execute(&state.db)
        .await
        .unwrap();
        crate::models::monitoring::set_episode_monitored(&state.db, sid, episode, true)
            .await
            .unwrap();
    }
    sqlx::query(
        "INSERT INTO grabbed_torrents(hash,torrent_name,series_id,episode_numbers,state)
         VALUES('pending','Pending source',?,'[11]','pending')",
    )
    .bind(sid)
    .execute(&state.db)
    .await
    .unwrap();

    let gate = client.gate.as_ref().unwrap();
    let mut turn = SearchTurn::default();
    for (pass, episode) in [7, 8, 9, 2, 10].into_iter().enumerate() {
        gate.armed.store(true, Ordering::SeqCst);
        let release_dispatch = async {
            tokio::time::timeout(Duration::from_secs(10), gate.entered.notified())
                .await
                .expect("recovery must reach the client");
            if pass == 0 {
                sqlx::query(
                    "UPDATE episode_airings SET airing_at=? WHERE series_id=? AND episode=8",
                )
                .bind(now - 1)
                .bind(sid)
                .execute(&state.db)
                .await
                .unwrap();
            }
            // Advance the deadline while the download client is busy.
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(60)).await;
            tokio::time::resume();
            gate.finish.notify_one();
        };
        let (summary, ()) = tokio::join!(super::run_once(&state, &mut turn), release_dispatch);
        let summary = summary.unwrap();
        assert!(
            summary.contains("Checked 1 missing episodes: 1 queued"),
            "{summary}"
        );
        let finished: (i32, String) = sqlx::query_as(
            "SELECT json_extract(detail,'$.episode'),json_extract(detail,'$.outcome')
             FROM library_activity WHERE action=? ORDER BY id DESC LIMIT 1",
        )
        .bind(FINISHED)
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!(finished, (episode, "queued".into()));
        assert!(has_pending(&state.db, sid, episode).await.unwrap());
    }
    assert_eq!(client.adds.load(Ordering::SeqCst), 5);
}

#[tokio::test]
async fn bounded_recovery_dispatches_one_missing_episode_once_and_records_the_outcome() {
    let (state, client, _root) = state(0).await;
    let result = run_once(&state).await.unwrap();
    assert!(result.contains("1 queued"), "{result}");
    assert_eq!(client.adds.load(Ordering::SeqCst), 1);
    let pending = grabbed_torrents::get_all_pending(&state.db).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].episode_numbers, vec![7]);
    assert_eq!(pending[0].download_client_id, Some(1));
    assert!(run_once(&state).await.unwrap().contains("0 queued"));
    assert_eq!(client.adds.load(Ordering::SeqCst), 1);
    let finished:i64=sqlx::query_scalar("SELECT COUNT(*) FROM library_activity WHERE action=? AND json_extract(detail,'$.episode')=7 AND json_extract(detail,'$.outcome')='queued'").bind(FINISHED).fetch_one(&state.db).await.unwrap();
    assert_eq!(finished, 1);
    let search: String = sqlx::query_scalar(
        "SELECT json_extract(detail,'$.search') FROM library_activity WHERE action=?",
    )
    .bind(FINISHED)
    .fetch_one(&state.db)
    .await
    .unwrap();
    let evidence: crate::services::auto_search::evidence::Evidence =
        serde_json::from_str(&search).unwrap();
    assert!(evidence.episode_search);
    assert!(evidence.ranked > 0);
    assert!(evidence.indexers > 0);
}
#[tokio::test]
async fn recovery_cooldown_uses_one_release_hold_and_leaves_search_slots_available() {
    let (state, client, _root) = state(0).await;
    let capped = seed_series(&state.db, 102, "Capped Series").await;
    sqlx::query(
        "UPDATE series SET format='TV',status='RELEASING',monitor_mode='all',folder_name='Capped' WHERE id=?",
    )
    .bind(capped)
    .execute(&state.db)
    .await
    .unwrap();
    // These episodes sort ahead of the fixture's older episode seven.
    let newer_airing = chrono::Utc::now().timestamp() - 1800;
    for episode in 1..=PASS_LIMIT as i32 + 1 {
        sqlx::query(
            "INSERT INTO episode_airings(series_id,episode,airing_at,duration_minutes) VALUES(?,?,?,24)",
        )
        .bind(capped)
        .bind(episode)
        .bind(newer_airing)
        .execute(&state.db)
        .await
        .unwrap();
        crate::models::monitoring::set_episode_monitored(&state.db, capped, episode, true)
            .await
            .unwrap();
    }
    for failure in 0..redownload::LOOP_BREAKER {
        sqlx::query(
            "INSERT INTO grabbed_torrents(hash,torrent_name,series_id,episode_numbers,state,failure_reason)
             VALUES(?,'Previous release',?,'[1]','failed',?)",
        )
        .bind(format!("failed-{failure}"))
        .bind(capped)
        .bind(redownload::CLIENT_ERROR_REASON)
        .execute(&state.db)
        .await
        .unwrap();
    }

    let summary = run_once(&state).await.unwrap();
    assert!(
        summary.contains("Checked 1 missing episodes: 1 queued"),
        "{summary}"
    );
    assert!(
        summary.contains("Retry cooldown held 1 release."),
        "{summary}"
    );
    assert_eq!(client.adds.load(Ordering::SeqCst), 1);
    run_once(&state).await.unwrap();
    let holds: Vec<(String, String)> =
        sqlx::query_as("SELECT action,reason FROM library_activity WHERE series_id=? ORDER BY id")
            .bind(capped)
            .fetch_all(&state.db)
            .await
            .unwrap();
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].0, COOLDOWN_HELD);
    assert!(holds[0].1.contains("Retry limit reached"));

    sqlx::query("UPDATE grabbed_torrents SET grabbed_at=datetime('now', ?) WHERE series_id=?")
        .bind(format!("-{} hours", redownload::WINDOW_HOURS + 1))
        .bind(capped)
        .execute(&state.db)
        .await
        .unwrap();
    let cfg = config::get_config(&state.db).await.unwrap().unwrap();
    let statuses = retry_statuses(&state.db, &cfg, &[capped]).await.unwrap();
    assert_eq!(statuses[&(capped, 1)].timing, RetryTiming::NextPass);
}

#[tokio::test]
async fn verified_rejections_delay_only_the_failed_episode_and_allow_a_later_alternative() {
    let (state, client, _root) = state(8).await;
    let sid = series::get_by_anilist_id(&state.db, 101)
        .await
        .unwrap()
        .unwrap()
        .id;
    sqlx::query(
        "INSERT INTO episode_airings(series_id,episode,airing_at,duration_minutes)
         VALUES(?,8,unixepoch('now')-1,24)",
    )
    .bind(sid)
    .execute(&state.db)
    .await
    .unwrap();
    crate::models::monitoring::set_episode_monitored(&state.db, sid, 8, true)
        .await
        .unwrap();

    seed_verified_rejections(&state.db, sid).await;

    let cfg = config::get_config(&state.db).await.unwrap().unwrap();
    let statuses = retry_statuses(&state.db, &cfg, &[sid]).await.unwrap();
    assert!(
        matches!(statuses[&(sid, 7)].timing, RetryTiming::After(at) if at > chrono::Utc::now().timestamp())
    );
    assert!(
        statuses[&(sid, 7)]
            .reason
            .contains("Verified media failures")
    );
    assert_eq!(statuses[&(sid, 8)].timing, RetryTiming::NextPass);

    let first = run_once(&state).await.unwrap();
    assert!(
        first.contains("Checked 1 missing episodes: 1 queued"),
        "{first}"
    );
    assert!(first.contains("Hourly retry held 1 episode."), "{first}");
    let pending = grabbed_torrents::get_all_pending(&state.db).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].series_id, sid);
    assert_eq!(pending[0].episode_numbers, vec![8]);
    assert_eq!(pending[0].download_client_id, Some(1));
    assert_eq!(client.adds.load(Ordering::SeqCst), 1);

    age_verified_rejections(&state.db, sid).await;
    let statuses = retry_statuses(&state.db, &cfg, &[sid]).await.unwrap();
    assert_eq!(statuses[&(sid, 7)].timing, RetryTiming::NextPass);

    let second = run_once(&state).await.unwrap();
    assert!(
        second.contains("Checked 1 missing episodes: 1 queued"),
        "{second}"
    );
    let pending = grabbed_torrents::get_all_pending(&state.db).await.unwrap();
    assert_eq!(pending.len(), 2);
    let replacement = pending
        .iter()
        .find(|grab| grab.episode_numbers == [7])
        .unwrap();
    assert_eq!(replacement.hash, "a".repeat(40));
    assert_eq!(replacement.series_id, sid);
    assert_eq!(replacement.download_client_id, Some(1));
    assert_eq!(client.adds.load(Ordering::SeqCst), 2);

    let outcomes: Vec<i32> = sqlx::query_scalar(
        "SELECT json_extract(detail,'$.episode') FROM library_activity
         WHERE series_id=? AND action=? AND json_extract(detail,'$.outcome')='queued'
         ORDER BY id",
    )
    .bind(sid)
    .bind(FINISHED)
    .fetch_all(&state.db)
    .await
    .unwrap();
    assert_eq!(outcomes, vec![8, 7]);
}

async fn seed_verified_rejections(db: &SqlitePool, sid: i64) {
    for attempt in 1..=3 {
        let id = crate::test_support::seed_grabbed_torrent(
            db,
            sid,
            &format!("{attempt:040x}"),
            &format!("[Previous{attempt}] Test Series - 07 [1080p WEB-DL]"),
            &[7],
        )
        .await;
        grabbed_torrents::stamp_completed_seen(db, id)
            .await
            .unwrap();
        let completed_at = grabbed_torrents::completed_seen_at(db, id).await.unwrap();
        let grab = grabbed_torrents::get_by_id(db, id).await.unwrap().unwrap();
        assert!(
            grabbed_torrents::fail_pending_requirements_attempt(
                db,
                &grab,
                &completed_at,
                &Default::default()
            )
            .await
            .unwrap()
        );
    }
}

async fn age_verified_rejections(db: &SqlitePool, sid: i64) {
    sqlx::query(
        "UPDATE grabbed_torrents SET grabbed_at=datetime('now','-2 hours'),
           completed_seen_at=datetime('now','-2 hours')
         WHERE series_id=? AND state='failed' AND failure_reason=?",
    )
    .bind(sid)
    .bind(crate::services::post_processing::REQUIREMENTS_REJECTED_REASON)
    .execute(db)
    .await
    .unwrap();
}

#[tokio::test]
async fn rejected_client_add_keeps_the_hourly_retry_hold() {
    let (state, client, _root) = state(0).await;
    let sid = series::get_by_anilist_id(&state.db, 101)
        .await
        .unwrap()
        .unwrap()
        .id;
    seed_verified_rejections(&state.db, sid).await;
    age_verified_rejections(&state.db, sid).await;
    client.reject_add.store(true, Ordering::SeqCst);

    let first = run_once(&state).await.unwrap_err();
    assert!(
        first.contains("Checked 1 missing episodes: 0 queued, 0 held, 1 errors"),
        "{first}"
    );
    assert_eq!(client.adds.load(Ordering::SeqCst), 1);
    assert!(!has_pending(&state.db, sid, 7).await.unwrap());

    let attempts: Vec<(i32, i64)> = sqlx::query_as(
        "SELECT json_extract(detail,'$.episode'),unixepoch(occurred_at)
         FROM library_activity WHERE series_id=? AND provider_id=101 AND action=?",
    )
    .bind(sid)
    .bind("Automatic source retry attempted")
    .fetch_all(&state.db)
    .await
    .unwrap();
    let [(7, attempted_at)] = attempts.as_slice() else {
        panic!("Expected one episode 7 retry attempt, got {attempts:?}");
    };
    let cfg = config::get_config(&state.db).await.unwrap().unwrap();
    let statuses = retry_statuses(&state.db, &cfg, &[sid]).await.unwrap();
    assert_eq!(
        statuses[&(sid, 7)].timing,
        RetryTiming::After(attempted_at + 3600)
    );

    client.reject_add.store(false, Ordering::SeqCst);
    let next = run_once(&state).await.unwrap();
    assert!(next.contains("Hourly retry held 1 episode."), "{next}");
    assert_eq!(client.adds.load(Ordering::SeqCst), 1);
    assert!(!has_pending(&state.db, sid, 7).await.unwrap());
}

#[tokio::test]
async fn an_old_gap_is_revisited_when_a_suitable_source_appears_later() {
    let (state, client, _root) = state(0).await;
    let sources = state.indexers.read().await.clone();
    *state.indexers.write().await = Arc::new(Vec::new());
    sqlx::query("UPDATE episode_airings SET airing_at=strftime('%s','now')-400*86400")
        .execute(&state.db)
        .await
        .unwrap();
    let first = run_once(&state).await.unwrap();
    assert!(first.contains("0 queued"), "{first}");
    assert_eq!(client.adds.load(Ordering::SeqCst), 0);
    *state.indexers.write().await = sources;
    let second = run_once(&state).await.unwrap();
    assert!(second.contains("1 queued"), "{second}");
    assert_eq!(client.adds.load(Ordering::SeqCst), 1);
    let outcomes: Vec<String> = sqlx::query_scalar(
        "SELECT json_extract(detail,'$.outcome') FROM library_activity WHERE action=? ORDER BY id",
    )
    .bind(FINISHED)
    .fetch_all(&state.db)
    .await
    .unwrap();
    assert_eq!(outcomes, vec!["held", "queued"]);
    assert!(run_once(&state).await.unwrap().contains("0 queued"));
    assert_eq!(client.adds.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_repeat_hold_waits_without_spending_a_slot_and_revisits_when_due() {
    let (state, client, _root) = state(0).await;
    let sources = state.indexers.read().await.clone();
    *state.indexers.write().await = Arc::new(Vec::new());
    for _ in 0..2 {
        assert!(run_once(&state).await.unwrap().contains("1 held"));
    }

    let cfg = config::get_config(&state.db).await.unwrap().unwrap();
    let series = series::get_by_anilist_id(&state.db, 101)
        .await
        .unwrap()
        .unwrap();
    let projection = retry_statuses(&state.db, &cfg, &[series.id]).await.unwrap();
    let slot = &projection[&(series.id, 7)];
    assert!(slot.reason.contains("no matching release"));
    assert!(matches!(slot.timing, RetryTiming::After(at) if at > chrono::Utc::now().timestamp()));

    *state.indexers.write().await = sources;
    let deferred = run_once(&state).await.unwrap();
    assert!(
        deferred.contains("Checked 0 missing episodes"),
        "{deferred}"
    );
    assert!(
        deferred.contains("1 episode in retry backoff"),
        "{deferred}"
    );
    assert_eq!(client.adds.load(Ordering::SeqCst), 0);

    sqlx::query("UPDATE library_activity SET detail=json_set(detail,'$.retry_at',unixepoch('now')-1) WHERE action=? AND json_extract(detail,'$.retry_at') IS NOT NULL")
        .bind(FINISHED).execute(&state.db).await.unwrap();
    let projection = retry_statuses(&state.db, &cfg, &[series.id]).await.unwrap();
    assert_eq!(projection[&(series.id, 7)].timing, RetryTiming::NextPass);
    assert!(run_once(&state).await.unwrap().contains("1 queued"));
    assert_eq!(client.adds.load(Ordering::SeqCst), 1);
}

async fn wanted(state: &AppState) -> String {
    use axum::extract::{Query, State};
    use axum_htmx::{HxBoosted, HxRequest};
    crate::handlers::wanted::page(
        State(state.clone()),
        HxRequest(true),
        HxBoosted(false),
        Query(Default::default()),
    )
    .await
    .0
}

#[tokio::test]
async fn older_gap_keeps_backoff_in_wanted_and_recovery_when_the_blocker_changes() {
    let (state, client, _root) = state(0).await;
    sqlx::query("UPDATE episode_airings SET airing_at=unixepoch()-400*86400")
        .execute(&state.db)
        .await
        .unwrap();
    let sid = series::get_by_anilist_id(&state.db, 101)
        .await
        .unwrap()
        .unwrap()
        .id;
    let empty = Arc::new(Source {
        db: state.db.clone(),
        sid,
        mode: 0,
        releases: Some(Vec::new()),
        changed: AtomicBool::new(false),
        queries: Default::default(),
    });
    *state.indexers.write().await = Arc::new(vec![empty.clone()]);
    assert!(run_once(&state).await.unwrap().contains("1 held"));
    // The previous check saw unverified titles. The current one gets no hits.
    sqlx::query("UPDATE library_activity SET reason='Episode 7: Could not verify the release identity from 2 candidate titles.' WHERE action=?")
        .bind(FINISHED).execute(&state.db).await.unwrap();
    assert!(run_once(&state).await.unwrap().contains("1 held"));
    let html = wanted(&state).await;
    assert!(html.contains("no matching release found") && html.contains("Retry after"));
    assert!(!html.contains("2 candidate titles"));
    assert!(!std::mem::take(&mut *empty.queries.lock().unwrap()).is_empty());
    let deferred = run_once(&state).await.unwrap();
    assert!(
        deferred.contains("1 episode in retry backoff"),
        "{deferred}"
    );
    assert!(empty.queries.lock().unwrap().is_empty());
    assert_eq!(client.adds.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn backoff_counts_only_current_gaps_and_an_import_ends_the_old_streak() {
    let (state, client, root) = state(0).await;
    let db = &state.db;
    let sid = series::get_by_anilist_id(db, 101)
        .await
        .unwrap()
        .unwrap()
        .id;
    *state.indexers.write().await = Arc::new(Vec::new());
    for _ in 0..2 {
        assert!(run_once(&state).await.unwrap().contains("1 held"));
    }
    let deferred = run_once(&state).await.unwrap();
    assert!(
        deferred.contains("1 episode in retry backoff"),
        "{deferred}"
    );
    let html = wanted(&state).await;
    assert!(
        html.contains(">E07</span>") && html.contains("Retry after"),
        "{html}"
    );
    let grab =
        crate::test_support::seed_grabbed_torrent(db, sid, &"a".repeat(40), "Pack", &[1]).await;
    sqlx::query(
        "INSERT INTO grabbed_torrent_series(grab_id,series_id,episode_numbers) VALUES(?,?,'[7]')",
    )
    .bind(grab)
    .bind(sid)
    .execute(db)
    .await
    .unwrap();
    assert!(!wanted(&state).await.contains(">E07</span>"));
    assert!(!run_once(&state).await.unwrap().contains("retry backoff"));
    sqlx::query("DELETE FROM grabbed_torrent_series WHERE grab_id=?")
        .bind(grab)
        .execute(db)
        .await
        .unwrap();
    let folder = root.path().join("Test");
    std::fs::create_dir(&folder).unwrap();
    let file = folder.join("Test Series - S01E06-E07.mkv");
    sqlx::query(
        "INSERT INTO episode_quality_tags(series_id,episode_number,state) VALUES(?,7,'completed')",
    )
    .bind(sid)
    .execute(db)
    .await
    .unwrap();
    std::fs::write(&file, b"fixture").unwrap();
    let present = run_once(&state).await.unwrap();
    assert!(!present.contains("retry backoff"), "{present}");
    assert!(!wanted(&state).await.contains(">E07</span>"));
    let mut event = library_activity::Event::new(
        "import:range",
        "Imported",
        Some(sid),
        "Test Series",
        "Accepted",
    );
    event.provider_id = Some(101);
    event.detail = serde_json::json!({"episodes":[6,7]}).to_string();
    library_activity::try_append(db, event).await.unwrap();
    std::fs::remove_file(file).unwrap();
    let cfg = config::get_config(db).await.unwrap().unwrap();
    let status = retry_statuses(db, &cfg, &[sid]).await.unwrap();
    assert_eq!(status[&(sid, 7)].timing, RetryTiming::NextPass);
    assert!(status[&(sid, 7)].reason.is_empty());
    let html = wanted(&state).await;
    assert!(
        html.contains(">E07</span>") && !html.contains("Retry after"),
        "{html}"
    );
    let lost = run_once(&state).await.unwrap();
    assert!(lost.contains("1 held"), "{lost}");
    assert_eq!(
        retry_statuses(db, &cfg, &[sid]).await.unwrap()[&(sid, 7)].timing,
        RetryTiming::NextPass
    );
    assert_eq!(client.adds.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn incomplete_scan_neither_claims_success_nor_reports_a_gap() {
    let (state, client, root) = state(0).await;
    std::fs::write(root.path().join("Test"), b"not a directory").unwrap();
    let html = wanted(&state).await;
    assert!(html.contains("could not check the whole library"), "{html}");
    assert!(!html.contains("Nothing is missing") && !html.contains(">E07</span>"));
    let summary = run_once(&state).await.unwrap();
    assert!(
        summary.contains("Incomplete library scans for 1"),
        "{summary}"
    );
    assert_eq!(client.adds.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn wanted_and_recovery_include_a_sparse_date_only_episode() {
    let (state, _, _root) = state(0).await;
    sqlx::query(
        "INSERT INTO series_episode_metadata(series_id,episode_number,aired)
                 SELECT series_id,episode,date('now','-1 day') FROM episode_airings",
    )
    .execute(&state.db)
    .await
    .unwrap();
    sqlx::query("DELETE FROM episode_airings")
        .execute(&state.db)
        .await
        .unwrap();
    let html = wanted(&state).await;
    assert!(html.contains(">E07</span>"), "{html}");
    assert!(run_once(&state).await.unwrap().contains("1 queued"));
    assert!(!wanted(&state).await.contains(">E07</span>"));
}

#[tokio::test]
async fn episode_eleven_retries_distinct_listings_without_reusing_a_rejected_hash() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
    let server = MockServer::start().await;
    let (state, client, _root) = state(0).await;
    let db = &state.db;
    let sid = series::get_by_anilist_id(db, 101)
        .await
        .unwrap()
        .unwrap()
        .id;
    seed_verified_rejections(db, sid).await;
    age_verified_rejections(db, sid).await;
    sqlx::query("UPDATE grabbed_torrents SET episode_numbers='[11]'")
        .execute(db)
        .await
        .unwrap();
    sqlx::query("UPDATE episode_airings SET episode=11")
        .execute(db)
        .await
        .unwrap();
    crate::models::monitoring::set_episode_monitored(db, sid, 11, true)
        .await
        .unwrap();
    let blocked = "c".repeat(40);
    sqlx::query("INSERT INTO torrent_seed_reviews(client_id,hash,name,verdict,reason,control,blocked_at) VALUES(1,?,'retired','rejected','fixture','retired',CURRENT_TIMESTAMP)")
        .bind(&blocked).execute(db).await.unwrap();
    let fallback = "b".repeat(40);
    let failed = format!("{:040x}", 1);
    let reserved = "d".repeat(40);
    assert!(
        pending_grabs::reserve(
            db,
            "other-preview",
            &reserved,
            "qbittorrent",
            None,
            None,
            "{}",
            Some(1),
            false
        )
        .await
        .unwrap()
    );
    let mut releases = vec![];
    for (route, hash, seeds) in [
        ("retired", &blocked, 100),
        ("renamed", &failed, 80),
        ("preview", &reserved, 60),
        ("other", &fallback, 40),
    ] {
        Mock::given(path(format!("/{route}")))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", format!("magnet:?xt=urn:btih:{hash}").as_str()),
            )
            .expect(1)
            .mount(&server)
            .await;
        releases.push(
            serde_json::from_value(serde_json::json!({
                "indexer_id":91,"indexer_priority":1,"indexer_name":"Fixture",
                "title":"[SubsPlease] Test Series - 11 [1080p WEB-DL]",
                "guid":route,"link":format!("{}/{route}",server.uri()),"magnet":"",
                "publish_date":0,"size_bytes":500000000,"seeders":seeds,"leechers":0,
                "info_hash":"","categories":[5070]
            }))
            .unwrap(),
        );
    }
    *state.indexers.write().await = Arc::new(vec![Arc::new(Source {
        db: db.clone(),
        sid,
        mode: 0,
        releases: Some(releases),
        changed: AtomicBool::new(false),
        queries: Default::default(),
    })]);
    let summary = run_once(&state).await.unwrap();
    assert!(summary.contains("1 queued"), "{summary}");
    let jobs = grabbed_torrents::get_all_pending(db).await.unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].episode_numbers, [11]);
    assert_eq!(jobs[0].hash, fallback);
    assert_eq!(client.adds.load(Ordering::SeqCst), 1);
    let attempts:Vec<String>=sqlx::query_scalar("SELECT json_extract(detail,'$.key') FROM library_activity WHERE action='Automatic source retry attempted'").fetch_all(db).await.unwrap();
    assert_eq!(attempts, [fallback]);
}

#[tokio::test]
async fn recovery_rechecks_the_catalog_without_reopening_the_same_excluded_mirror() {
    retry_excluded_mirror(true).await;
}

#[tokio::test]
async fn recovery_probes_other_spellings_after_a_hold_without_any_grab() {
    retry_excluded_mirror(false).await;
}

async fn retry_excluded_mirror(previous_failures: bool) {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
    let server = MockServer::start().await;
    let (state, client, _root) = state(0).await;
    let db = &state.db;
    let sid = series::get_by_anilist_id(db, 101)
        .await
        .unwrap()
        .unwrap()
        .id;
    if previous_failures {
        seed_verified_rejections(db, sid).await;
        // The failed imports are outside the hourly trial window.
        sqlx::query("UPDATE grabbed_torrents SET grabbed_at=datetime('now','-3 days')")
            .execute(db)
            .await
            .unwrap();
    }
    let blocked = "c".repeat(40);
    sqlx::query("INSERT INTO torrent_seed_reviews(client_id,hash,name,verdict,reason,control,blocked_at) VALUES(1,?,'retired','rejected','fixture','retired',CURRENT_TIMESTAMP)")
        .bind(&blocked).execute(db).await.unwrap();
    let fresh = "b".repeat(40);
    for (route, hash) in [("mirror", &blocked), ("exact-new", &fresh)] {
        Mock::given(path(format!("/{route}")))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", format!("magnet:?xt=urn:btih:{hash}").as_str()),
            )
            .expect(1)
            .mount(&server)
            .await;
    }
    let entry = |guid: &str, episode: &str, seeds: i32| -> Release {
        serde_json::from_value(serde_json::json!({
            "indexer_id":91,"indexer_priority":1,"indexer_name":"Fixture",
            "title":format!("Test.Series.{episode}.1080p.WEB-DL"),
            "guid":guid,"link":format!("{}/{guid}",server.uri()),"magnet":"",
            "publish_date":0,"size_bytes":500000000,"seeders":seeds,"leechers":0,
            "info_hash":"","categories":[5070]
        }))
        .unwrap()
    };
    let mut listings = vec![
        entry("mirror", "S01E07", 100),
        entry("exact-wrong", "S01E08", 200),
        entry("exact-dead", "S01E07", 0),
    ];
    for later in [false, true] {
        if later {
            listings[0].link.push_str("?token=rotated");
            // Same title as the retired listing, different GUID and hash.
            listings.push(entry("exact-new", "S01E07", 10));
        }
        *state.indexers.write().await = Arc::new(vec![Arc::new(Source {
            db: db.clone(),
            sid,
            mode: 9,
            releases: Some(listings.clone()),
            changed: AtomicBool::new(false),
            queries: Default::default(),
        })]);
        let report = run_once(&state).await.unwrap();
        if !later {
            assert!(report.contains("1 held"), "{report}");
            let reason: String = sqlx::query_scalar(
                "SELECT reason FROM library_activity WHERE action=? ORDER BY id DESC LIMIT 1",
            )
            .bind(FINISHED)
            .fetch_one(db)
            .await
            .unwrap();
            assert!(reason.contains("excluded by seeding policy"), "{reason}");
            assert_eq!(client.adds.load(Ordering::SeqCst), 0);
        } else {
            assert!(report.contains("1 queued"), "{report}");
        }
    }
    let jobs = grabbed_torrents::get_all_pending(db).await.unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].episode_numbers, [7]);
    assert_eq!(jobs[0].hash, fresh);
    assert_eq!(client.adds.load(Ordering::SeqCst), 1);
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn unblocking_a_hash_lets_the_next_retry_recheck_its_proxy() {
    use crate::services::{
        auto_search::verified_source::RankedSources, release_availability::Policy,
    };
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
    let server = MockServer::start().await;
    let hash = "d".repeat(40);
    Mock::given(path("/listing"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("Location", format!("magnet:?xt=urn:btih:{hash}").as_str()),
        )
        .expect(2)
        .mount(&server)
        .await;
    let (state, _, _root) = state(0).await;
    let db = &state.db;
    let cfg = config::get_config(db).await.unwrap().unwrap();
    let availability = Policy::load(&cfg, &state.indexers).await;
    let listing: Release = serde_json::from_value(serde_json::json!({
        "indexer_id":91,"indexer_priority":1,"indexer_name":"Fixture",
        "title":"Test.Series.S01E07.1080p.WEB-DL",
        "guid":"listing","link":format!("{}/listing",server.uri()),"magnet":"",
        "publish_date":0,"size_bytes":500000000,"seeders":5,"leechers":0,
        "info_hash":"","categories":[5070]
    }))
    .unwrap();
    sqlx::query("INSERT INTO torrent_seed_reviews(client_id,hash,name,verdict,reason,control,blocked_at) VALUES(1,?,'retired','rejected','fixture','retired',CURRENT_TIMESTAMP)")
        .bind(&hash).execute(db).await.unwrap();
    let ranked = || RankedSources::new(vec![listing.clone().into_search_result()]);
    for _ in 0..2 {
        let held = ranked()
            .next(db, &availability, |_| false, true, None)
            .await
            .unwrap();
        assert!(held.candidate.is_none());
        assert!(held.hold.unwrap().contains("excluded by seeding policy"));
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    sqlx::query("UPDATE torrent_seed_reviews SET unblocked_at=CURRENT_TIMESTAMP WHERE hash=?")
        .bind(&hash)
        .execute(db)
        .await
        .unwrap();
    let fresh = ranked()
        .next(db, &availability, |_| false, true, None)
        .await
        .unwrap();
    assert_eq!(fresh.candidate.unwrap().info_hash, hash);
}

#[tokio::test]
async fn standalone_metadata_cannot_redirect_missing_episode_demand_to_another_slot() {
    let (state, client, _root) = state(0).await;
    // The saved library row and provider cache disagree. Even with a valid
    // episode-seven candidate, Single would own episode one, not this demand.
    sqlx::query("UPDATE series_metadata_cache SET detail_json=json_set(detail_json,'$.format','MOVIE','$.episodes',2)")
        .execute(&state.db).await.unwrap();
    assert!(run_once(&state).await.unwrap().contains("0 queued"));
    assert_eq!(client.adds.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn changes_during_provider_search_and_packs_hold_before_native_add() {
    for mode in [1, 2, 3, 5, 7] {
        let (state, client, _root) = state(mode).await;
        let result = run_once(&state).await.unwrap();
        assert!(result.contains("0 queued"), "mode {mode}: {result}");
        assert_eq!(client.adds.load(Ordering::SeqCst), 0, "mode {mode}");
    }
}
#[tokio::test]
async fn duplicate_native_job_is_not_adopted_resumed_or_reselected() {
    let (state, client, _root) = state(6).await;
    assert!(run_once(&state).await.unwrap().contains("0 queued"));
    assert_eq!(client.adds.load(Ordering::SeqCst), 1);
    assert!(
        grabbed_torrents::get_all_pending(&state.db)
            .await
            .unwrap()
            .is_empty()
    );
}

/// Return the higher-scoring result first even when the lower-scoring result
/// has the only usable transport. Neither result has any special title alias.
async fn ranked_sources(state: &AppState, first: &str, second: &str, hash_digits: [&str; 2]) {
    let sid = series::get_by_anilist_id(&state.db, 101)
        .await
        .unwrap()
        .unwrap()
        .id;
    let releases = [(first, hash_digits[0], 1080), (second, hash_digits[1], 720)]
        .into_iter()
        .map(|(link, digit, resolution)| {
            let magnet = if link.starts_with("magnet:") {
                link
            } else {
                ""
            };
            serde_json::from_value(serde_json::json!({
                "indexer_id":91,"indexer_priority":1,"indexer_name":"Fixture",
                "title":format!("[SubsPlease] Test Series - 07 [{resolution}p WEB-DL]"),
                "guid":format!("fixture-{digit}"),"link":link,"magnet":magnet,
                "publish_date":0,"size_bytes":500000000,"seeders":30,"leechers":0,
                "info_hash":digit.repeat(40),"categories":[5070],
                "download_volume_factor":null,"upload_volume_factor":null
            }))
            .unwrap()
        })
        .collect();
    sqlx::query("INSERT INTO torrent_seed_reviews(client_id,hash,name,verdict,reason,control,blocked_at) VALUES(1,?,'retired','rejected','fixture','retired',CURRENT_TIMESTAMP)")
        .bind("c".repeat(40)).execute(&state.db).await.unwrap();
    *state.indexers.write().await = Arc::new(vec![Arc::new(Source {
        db: state.db.clone(),
        sid,
        mode: 0,
        releases: Some(releases),
        changed: AtomicBool::new(false),
        queries: Default::default(),
    })]);
}

#[tokio::test]
async fn recovery_uses_the_next_ranked_candidate_when_only_the_first_source_is_unverifiable() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
    let server = MockServer::start().await;
    Mock::given(path("/gone"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&server)
        .await;
    let (state, client, _root) = state(0).await;
    let fallback_hash = "b".repeat(40);
    ranked_sources(
        &state,
        &format!("{}/gone?key=private-fixture", server.uri()),
        &format!("magnet:?xt=urn:btih:{fallback_hash}"),
        ["a", "b"],
    )
    .await;
    let summary = run_once(&state).await.unwrap();
    assert!(summary.contains("1 queued"), "{summary}");
    let jobs = grabbed_torrents::get_all_pending(&state.db).await.unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].hash, fallback_hash);
    assert_eq!(jobs[0].episode_numbers, [7]);
    assert_eq!(client.adds.load(Ordering::SeqCst), 1);
    let reason: String = sqlx::query_scalar(
        "SELECT detail FROM logs WHERE message='Skipped source before download' LIMIT 1",
    )
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert!(
        reason.contains("HTTP 404") && !reason.contains("private-fixture"),
        "{reason}"
    );
}

#[tokio::test]
async fn scheduled_recovery_validates_redirected_magnets_before_queueing_one_episode() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
    let blocked = "c".repeat(40);
    let fallback = "b".repeat(40);
    for (first_claim, redirect_hash, expected_skip) in [
        ("", &blocked, "excluded by seeding policy"),
        ("a", &fallback, "does not match"),
    ] {
        let server = MockServer::start().await;
        for (route, hash) in [("/preferred", redirect_hash), ("/other", &fallback)] {
            Mock::given(path(route))
                .respond_with(
                    ResponseTemplate::new(301)
                        .insert_header("Location", format!("magnet:?xt=urn:btih:{hash}").as_str()),
                )
                .expect(1)
                .mount(&server)
                .await;
        }
        let (state, client, _root) = state(0).await;
        ranked_sources(
            &state,
            &format!("{}/preferred", server.uri()),
            &format!("{}/other", server.uri()),
            [first_claim, "b"],
        )
        .await;
        let summary = run_once(&state).await.unwrap();
        assert!(summary.contains("1 queued"), "{summary}");
        let reasons: Vec<String> = sqlx::query_scalar(
            "SELECT detail FROM logs WHERE message='Skipped source before download'",
        )
        .fetch_all(&state.db)
        .await
        .unwrap();
        assert_eq!(reasons.len(), 1);
        assert!(reasons[0].contains(expected_skip), "{reasons:?}");
        let jobs = grabbed_torrents::get_all_pending(&state.db).await.unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].hash, fallback);
        assert_eq!(jobs[0].episode_numbers, [7]);
        assert_eq!(client.adds.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn recovery_does_not_try_another_candidate_after_an_uncertain_native_add() {
    let (state, client, _root) = state(0).await;
    ranked_sources(
        &state,
        &format!("magnet:?xt=urn:btih:{}", "a".repeat(40)),
        &format!("magnet:?xt=urn:btih:{}", "b".repeat(40)),
        ["a", "b"],
    )
    .await;
    let guarded = Arc::new(
        crate::services::download_client::source_guard::SourceGuard {
            db: state.db.clone(),
            inner: client.clone(),
        },
    );
    let mut pool = crate::DownloadClientPool {
        default_torrent_id: Some(1),
        ..Default::default()
    };
    pool.clients.insert(1, guarded);
    *state.download_clients.write().await = Arc::new(pool);
    client.reject_add.store(true, Ordering::SeqCst);
    let result = run_once(&state).await;
    assert!(result.unwrap_err().contains("error"));
    assert!(client.queue_checks.load(Ordering::SeqCst) >= 1);
    let reason:String=sqlx::query_scalar("SELECT reason FROM library_activity WHERE action=? AND json_extract(detail,'$.episode')=7 ORDER BY id DESC LIMIT 1").bind(FINISHED).fetch_one(&state.db).await.unwrap();
    assert!(
        reason.contains("Submission remains unconfirmed"),
        "{reason}"
    );
    assert_eq!(client.adds.load(Ordering::SeqCst), 1);
    assert!(
        grabbed_torrents::get_all_pending(&state.db)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn recovery_holds_an_unavailable_indexer_without_querying_each_download_link() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
    let server = MockServer::start().await;
    Mock::given(path("/busy"))
        .respond_with(ResponseTemplate::new(429))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/other"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let (state, client, _root) = state(0).await;
    ranked_sources(
        &state,
        &format!("{}/busy", server.uri()),
        &format!("{}/other", server.uri()),
        ["a", "b"],
    )
    .await;
    let summary = run_once(&state).await.unwrap();
    assert!(summary.contains("1 held"), "{summary}");
    assert_eq!(client.adds.load(Ordering::SeqCst), 0);
    let reason:String=sqlx::query_scalar("SELECT reason FROM library_activity WHERE action=? AND json_extract(detail,'$.episode')=7 ORDER BY id DESC LIMIT 1").bind(FINISHED).fetch_one(&state.db).await.unwrap();
    assert!(reason.contains("HTTP 429"), "{reason}");
}

#[tokio::test]
async fn older_gaps_share_pack_queries_only_inside_one_recovery_pass() {
    let (state, client, _root) = state(0).await;
    let db = &state.db;
    let sid = series::get_by_anilist_id(db, 101)
        .await
        .unwrap()
        .unwrap()
        .id;
    // An actual matching title, but for a different slot. A successful
    // provider response must never be treated as an eligible selection.
    let indexers = state.indexers.read().await.clone();
    let mut listings = indexers[0].search(&SearchQuery::default()).await.unwrap();
    listings[0].title = "[Fixture] Test Series - 04 [1080p WEB-DL]".into();
    let source = Arc::new(Source {
        db: db.clone(),
        sid,
        mode: 0,
        releases: Some(listings),
        changed: AtomicBool::new(false),
        queries: Default::default(),
    });
    *state.indexers.write().await = Arc::new(vec![source.clone()]);
    sqlx::query("UPDATE series SET status='FINISHED', episodes=7")
        .execute(db)
        .await
        .unwrap();
    sqlx::query("UPDATE series_metadata_cache SET detail_json=json_set(detail_json,'$.status','FINISHED','$.episodes',7)").execute(db).await.unwrap();
    sqlx::query("UPDATE episode_airings SET airing_at=unixepoch()-40*86400")
        .execute(db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO episode_airings(series_id,episode,airing_at) VALUES(?,6,unixepoch()-47*86400)",
    )
    .bind(sid)
    .execute(db)
    .await
    .unwrap();
    crate::models::monitoring::set_episode_monitored(db, sid, 6, true)
        .await
        .unwrap();

    for _ in 0..2 {
        let report = run_once(&state).await.unwrap();
        assert!(report.contains("2 held"), "{report}");
        let queries = std::mem::take(&mut *source.queries.lock().unwrap());
        for q in [
            "Test Series batch",
            "Test Series",
            "Test Series 06",
            "Test Series 07",
        ] {
            assert_eq!(
                queries.iter().filter(|query| *query == q).count(),
                1,
                "{queries:?}"
            );
        }
    }
    sqlx::query("UPDATE episode_airings SET airing_at=unixepoch()-3600")
        .execute(db)
        .await
        .unwrap();
    let report = run_once(&state).await.unwrap();
    assert!(report.contains("2 held"), "{report}");
    let queries = source.queries.lock().unwrap();
    assert_eq!(
        queries.iter().filter(|q| *q == "Test Series batch").count(),
        2,
        "{queries:?}"
    );
    assert_eq!(client.adds.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn wanted_explains_the_failed_episode_check_and_preserves_the_next_retry() {
    let (state, _, _root) = state(0).await;
    let db = &state.db;
    let sid = series::get_by_anilist_id(db, 101)
        .await
        .unwrap()
        .unwrap()
        .id;
    let id = crate::test_support::seed_grabbed_torrent(db, sid, "a", "Pack", &[6, 7]).await;
    grabbed_torrents::stamp_completed_seen(db, id)
        .await
        .unwrap();
    let at = grabbed_torrents::completed_seen_at(db, id).await.unwrap();
    let grab = grabbed_torrents::get_by_id(db, id).await.unwrap().unwrap();
    let checks = [(
        sid,
        [(6, "dialogue_audio"), (7, "subtitles")]
            .into_iter()
            .collect(),
    )]
    .into_iter()
    .collect();
    assert!(
        grabbed_torrents::fail_pending_requirements_attempt(db, &grab, &at, &checks)
            .await
            .unwrap()
    );
    let retry_at = chrono::Utc::now().timestamp() + 7200;
    sqlx::query("INSERT INTO library_activity(operation_key,action,series_id,provider_id,title,reason,detail,note)
        SELECT 'held',?,series_id,101,'Test Series',?,
        json_object('episode',episode,'airing_at',airing_at,'outcome','held','retry_at',?),'' FROM episode_airings WHERE episode=7")
        .bind(FINISHED)
        .bind("Episode 7: Could not verify any ranked torrent source (5 checked). Source excluded by seeding policy. No eligible alternative found.")
        .bind(retry_at).execute(db).await.unwrap();
    let html = wanted(&state).await;
    assert!(html.contains("selectable subtitles in English"), "{html}");
    assert!(html.contains("seeding policy blocked all 5 listings"));
    assert!(!html.contains("dialogue audio check"));
    let cfg = config::get_config(db).await.unwrap().unwrap();
    assert!(
        matches!(retry_statuses(db,&cfg,&[sid]).await.unwrap()[&(sid,7)].timing,RetryTiming::After(at) if at==retry_at)
    );
    let mut disabled = cfg.clone();
    disabled.auto_redownload_failed = false;
    let statuses = retry_statuses(db, &disabled, &[sid]).await.unwrap();
    let disabled_status = &statuses[&(sid, 7)];
    assert_eq!(disabled_status.timing, RetryTiming::Blocked);
    assert!(disabled_status.reason.contains(RETRY_DISABLED));
    assert!(
        disabled_status
            .reason
            .contains("selectable subtitles in English")
    );
    sqlx::query("UPDATE config SET required_subtitle_languages='es'")
        .execute(db)
        .await
        .unwrap();
    assert!(
        wanted(&state)
            .await
            .contains("Current rules require selectable subtitles in Spanish")
    );
    // An hourly trial hold must not erase the last search result.
    seed_verified_rejections(db, sid).await;
    sqlx::query("UPDATE library_activity SET detail=json_remove(detail,'$.retry_at') WHERE operation_key='held'").execute(db).await.unwrap();
    let statuses = retry_statuses(db, &cfg, &[sid]).await.unwrap();
    let held = &statuses[&(sid, 7)];
    assert!(matches!(held.timing, RetryTiming::After(_)));
    assert!(
        held.reason
            .contains("seeding policy blocked all 5 listings")
    );
    assert!(held.reason.contains("hourly retry hold"));
    crate::test_support::seed_grabbed_torrent(db, sid, "b", "Replacement", &[7]).await;
    assert!(
        !wanted(&state)
            .await
            .contains("selectable subtitles in Spanish")
    );
}

#[tokio::test]
async fn legacy_failure_needs_one_exact_log_pair_for_the_same_attempt() {
    let (state, _, _root) = state(0).await;
    let db = &state.db;
    let sid = series::get_by_anilist_id(db, 101)
        .await
        .unwrap()
        .unwrap()
        .id;
    let id = crate::test_support::seed_grabbed_torrent(db, sid, "a", "Pack", &[7]).await;
    grabbed_torrents::stamp_completed_seen(db, id)
        .await
        .unwrap();
    let at = grabbed_torrents::completed_seen_at(db, id).await.unwrap();
    let grab = grabbed_torrents::get_by_id(db, id).await.unwrap().unwrap();
    assert!(
        grabbed_torrents::fail_pending_requirements_attempt(db, &grab, &at, &Default::default())
            .await
            .unwrap()
    );
    let stamp: String = sqlx::query_scalar(
        "SELECT occurred_at FROM library_activity WHERE grab_id=? AND action='Failed'",
    )
    .bind(id)
    .fetch_one(db)
    .await
    .unwrap();
    for pass in 1..=2 {
        sqlx::query(
            "INSERT INTO logs(timestamp,level,category,message,detail) VALUES
           (?1,'warn','post_process',?2,?3),(?1,'warn','post_process',?4,?5)",
        )
        .bind(&stamp)
        .bind("Import of S01E07 for 'Test Series' refused: media requirements were not met")
        .bind(format!(
            "Media rejected: {}",
            crate::services::media_requirements::MINIMUM_SUBTITLE_REJECTION
        ))
        .bind("Download rejected for 'Pack': verified media requirements were not met")
        .bind(format!(
            "series_id={sid} failed_episodes=[7]; existing media was kept"
        ))
        .execute(db)
        .await
        .unwrap();
        let html = wanted(&state).await;
        assert_eq!(
            html.contains("selectable subtitles in English"),
            pass == 1,
            "{html}"
        );
        assert_eq!(html.contains("failed media verification"), pass == 2);
        assert!(!html.contains("Media rejected:"));
    }
}
#[tokio::test]
async fn partial_pack_failure_uses_the_routed_owner_and_only_the_rejected_slot() {
    let (state, _, _root) = state(0).await;
    let db = &state.db;
    let sid = series::get_by_anilist_id(db, 101)
        .await
        .unwrap()
        .unwrap()
        .id;
    let owner = seed_series(db, 202, "Other entry").await;
    let id = crate::test_support::seed_grabbed_torrent(db, owner, "a", "Pack", &[6, 7]).await;
    sqlx::query(
        "INSERT INTO grabbed_torrent_series(grab_id,series_id,episode_numbers) VALUES(?,?,'[6,7]')",
    )
    .bind(id)
    .bind(sid)
    .execute(db)
    .await
    .unwrap();
    grabbed_torrents::stamp_completed_seen(db, id)
        .await
        .unwrap();
    let at = grabbed_torrents::completed_seen_at(db, id).await.unwrap();
    let grab = grabbed_torrents::get_by_id(db, id).await.unwrap().unwrap();
    let checks = [(sid, [(7, "dialogue_audio")].into_iter().collect())]
        .into_iter()
        .collect();
    for event in grabbed_torrents::verification_events(&grab, &at, &checks) {
        library_activity::append(db, event).await;
    }
    sqlx::query("UPDATE grabbed_torrents SET state='imported',is_batch=1,import_mode='partial',imported_episode_coverage=json_object(?,json_array(6)) WHERE id=?")
        .bind(sid.to_string()).bind(id).execute(db).await.unwrap();
    let html = wanted(&state).await;
    assert!(html.contains("dialogue audio in Japanese"), "{html}");
    let mut event = library_activity::Event::new(
        "recovered",
        "Imported",
        Some(sid),
        "Test Series",
        "Replacement accepted",
    );
    event.detail = serde_json::json!({"episodes":[7]}).to_string();
    library_activity::append(db, event).await;
    assert!(!wanted(&state).await.contains("dialogue audio in Japanese"));
}

mod excluded_archives;
