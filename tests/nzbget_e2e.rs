//! Drive Newznab search, the grab handler and post-processing against local
//! RPC fixtures. The SQLite database and both media mounts are temporary.
use axum::{Json, extract::State};
use ryokan::{
    AppState,
    handlers::search::grab_release,
    models::{download_clients, grabbed_torrents, migrations, series},
    services::{download_client, indexers, post_processing},
    test_support,
};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use std::{
    fs,
    path::Path,
    sync::{Arc, Mutex},
};
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{basic_auth, method, path, query_param},
};

const TITLE: &str = "[Fixture] Space Brothers - 07 [1080p]";
const OTHER: &str = "nzbget-2-111111111111111111111111111111111111111111111111111111111111111111111111111111111111111111111111";

#[derive(Default)]
struct Daemon {
    queue: Vec<Value>,
    history: Vec<Value>,
    edits: Vec<Value>,
    adds: usize,
    offline: bool,
}

impl Daemon {
    fn finish(&mut self, key: &str, kind: &str, status: &str) {
        let index = self
            .queue
            .iter()
            .position(|job| job["DupeKey"] == key)
            .unwrap();
        let mut job = self.queue.remove(index);
        job["Kind"] = json!(kind);
        job["Status"] = json!(status);
        job["NZBName"] = json!(TITLE);
        job["DestDir"] = json!(format!("/remote/ryokan/{TITLE}"));
        job["DeleteStatus"] = json!("NONE");
        job["ParStatus"] = json!("NONE");
        job["UnpackStatus"] = json!("SUCCESS");
        self.history.push(job);
    }

    fn rpc(&mut self, request: &Request) -> ResponseTemplate {
        if self.offline {
            return ResponseTemplate::new(503);
        }
        let body: Value = request.body_json().unwrap();
        let p = &body["params"];
        let result = match body["method"].as_str().unwrap() {
            "version" => json!("26.0"),
            "listgroups" => {
                assert_eq!(p, &json!([0]));
                json!(self.queue)
            }
            "history" => {
                assert!(p == &json!([false]) || p == &json!([true]));
                json!(self.history)
            }
            "append" => {
                let key = p[6].as_str().unwrap();
                assert!(key.starts_with("nzbget-2-"));
                assert_eq!(
                    p,
                    &json!([
                        "",
                        p[1],
                        "ryokan",
                        0,
                        false,
                        false,
                        key,
                        0,
                        "SCORE",
                        false,
                        []
                    ])
                );
                self.adds += 1;
                let id = self.adds + 9;
                self.queue.push(
                    json!({"NZBID":id,"Kind":"URL","Category":"ryokan","DupeKey":key,
                    "URL":p[1],"Status":"FETCHING"}),
                );
                json!(id)
            }
            "editqueue" => {
                self.edits.push(p.clone());
                json!(true)
            }
            other => panic!("unexpected RPC {other}"),
        };
        ResponseTemplate::new(200).set_body_json(json!({"version":"1.1","result":result,"id":1}))
    }
}

async fn boot(db_url: &str) -> AppState {
    let db = SqlitePool::connect(db_url).await.unwrap();
    migrations::migrate(&db).await.unwrap();
    let mut app = test_support::build_test_app_state(db.clone(), None);
    download_client::rebuild_clients_cache(&app.download_clients, &db).await;
    app.indexers = indexers::rebuild_cache(&db).await;
    app
}

async fn configure(db: &SqlitePool, server: &str, mount: &Path, media: &Path, remove: bool) {
    sqlx::query("INSERT INTO config(id,media_root,post_processing_enabled,post_processing_mode,auto_redownload_failed,default_allow_upgrades) VALUES(1,?,1,'copy',0,0)")
        .bind(media.to_str().unwrap()).execute(db).await.unwrap();
    let series_id = test_support::seed_series(db, 42, "Space Brothers").await;
    series::update_allow_upgrades(db, series_id, false)
        .await
        .unwrap();
    for (name, kind, default) in [("SAB", "sabnzbd", true), ("NZBGet", "nzbget", false)] {
        download_clients::insert(
            db,
            download_clients::DownloadClientForm {
                name,
                kind,
                url: server,
                username: "test",
                password: "fixture",
                label: "ryokan",
                download_path: mount.to_str().unwrap(),
                enabled: true,
                is_default: default,
            },
        )
        .await
        .unwrap();
    }
    download_clients::set_remove_completed(db, 2, remove)
        .await
        .unwrap();
    download_clients::set_remove_failed(db, 2, remove)
        .await
        .unwrap();
    for pin in [Some(2_i64), None] {
        sqlx::query("INSERT INTO indexers(name,kind,url,min_seeders,download_client_id) VALUES('Fixture','newznab',?,0,?)")
            .bind(format!("{server}/indexer")).bind(pin).execute(db).await.unwrap();
    }
}

// Cargo runs these fixtures in one process. Serialize only the calls that
// share the production try_lock, so each fixture gets its requested tick.
static TICKS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
async fn tick(app: &AppState) {
    let _guard = TICKS.lock().await;
    post_processing::run_once(app).await;
}

struct Fixture {
    _server: MockServer,
    tmp: tempfile::TempDir,
    daemon: Arc<Mutex<Daemon>>,
    foreign: Vec<Value>,
    db_url: String,
    app: AppState,
    release_url: String,
    hash: String,
}

async fn fixture(remove: bool) -> Fixture {
    let server = MockServer::start().await;
    let release_url = format!("{}/release.nzb", server.uri());
    let rss = format!(
        "<rss><channel><item><title>{TITLE}</title><guid>release-7</guid><link>{release_url}</link><enclosure url=\"{release_url}\" length=\"100\" type=\"application/x-nzb\"/></item></channel></rss>"
    );
    Mock::given(method("GET"))
        .and(query_param("t", "tvsearch"))
        .respond_with(ResponseTemplate::new(200).set_body_string(rss))
        .expect(1)
        .mount(&server)
        .await;
    let daemon = Arc::new(Mutex::new(Daemon::default()));
    let foreign = vec![
        json!({"NZBID":81,"Kind":"NZB","Status":"DOWNLOADING","DupeKey":"sonarr-key","Category":"ryokan","DestDir":"/remote/ryokan/Sonarr"}),
        json!({"NZBID":82,"Kind":"NZB","Status":"DOWNLOADING","DupeKey":OTHER,"Category":"radarr","DestDir":"/remote/radarr/Elsewhere"}),
    ];
    daemon.lock().unwrap().queue = foreign.clone();
    let rpc = daemon.clone();
    Mock::given(method("POST"))
        .and(path("/jsonrpc"))
        .and(basic_auth("test", "fixture"))
        .respond_with(move |r: &Request| rpc.lock().unwrap().rpc(r))
        .mount(&server)
        .await;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let mount = root.join("completed");
    let media = root.join("library");
    let sibling = mount.join("Sonarr");
    fs::create_dir_all(&sibling).unwrap();
    fs::create_dir(&media).unwrap();
    fs::write(sibling.join("Other - 07.mkv"), b"foreign").unwrap();
    let db_url = format!(
        "sqlite://{}?mode=rwc",
        tmp.path().join("ryokan.db").display()
    );
    let db = SqlitePool::connect(&db_url).await.unwrap();
    migrations::migrate(&db).await.unwrap();
    configure(&db, &server.uri(), &mount, &media, remove).await;
    db.close().await;
    let app = boot(&db_url).await;
    let client = app.client_for_indexer(Some(1)).await.unwrap();
    assert_eq!(client.test().await.unwrap(), "NZBGet 26.0");
    assert_eq!(
        app.client_for_indexer(Some(2))
            .await
            .unwrap()
            .sonarr_impl_name(),
        "Sabnzbd"
    );
    assert_eq!(
        app.resolve_grab_client(None, "SABnzbd_nzo_legacy")
            .await
            .unwrap()
            .sonarr_impl_name(),
        "Sabnzbd"
    );
    let indexer = app
        .indexers
        .read()
        .await
        .iter()
        .find(|i| i.id() == 1)
        .unwrap()
        .clone();
    let hits = indexer
        .search(&indexers::SearchQuery {
            q: "Space Brothers".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let hit = &hits[0];
    let form = serde_json::from_value(json!({
        "url": hit.link,
        "source_guid": hit.guid,
        "indexer_id": hit.indexer_id,
        "title": hit.title
    }))
    .unwrap();
    let Json(response) = grab_release(State(app.clone()), Json(form)).await.unwrap();
    let hash = response["hash"].as_str().unwrap().to_owned();
    let pending = grabbed_torrents::get_all_pending(&app.db).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].hash, hash);
    assert_eq!(pending[0].episode_numbers, [7]);
    assert_eq!(pending[0].download_client_id, Some(2));
    Fixture {
        _server: server,
        tmp,
        daemon,
        foreign,
        db_url,
        app,
        release_url,
        hash,
    }
}

async fn exercise(failed: bool, remove: bool, verified: bool) {
    let Fixture {
        _server,
        tmp,
        daemon,
        foreign,
        db_url,
        app,
        release_url,
        hash,
    } = fixture(remove).await;
    let root = tmp.path().canonicalize().unwrap();
    let mount = root.join("completed");
    let media = root.join("library");
    let sibling = mount.join("Sonarr");
    let client = app.client_for_indexer(Some(1)).await.unwrap();
    let listed = client.list_scoped().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].state, "FETCHING");
    assert!(client.delete(&hash, false).await.is_err());
    client.pause(&hash).await.unwrap();
    client.resume(&hash).await.unwrap();
    assert!(client.delete(OTHER, true).await.is_err());
    assert!(client.pause("sonarr-key").await.is_err());
    assert!(client.resume(OTHER).await.is_err());
    // Restart recovery must also work from a listing without the release URL.
    daemon.lock().unwrap().queue.last_mut().unwrap()["URL"] = json!("");
    daemon.lock().unwrap().offline = true;
    tick(&app).await;
    assert_eq!(
        grabbed_torrents::get_all_pending(&app.db)
            .await
            .unwrap()
            .len(),
        1
    );
    app.db.close().await;
    drop(app);
    drop(client);

    daemon.lock().unwrap().offline = false;
    let app = boot(&db_url).await;
    let client = app.client_for_indexer(Some(1)).await.unwrap();
    let (outcome, recovered) = client
        .add_torrent_returning_id(&release_url, "")
        .await
        .unwrap();
    assert_eq!(outcome, download_client::AddOutcome::AlreadyPresent);
    assert_eq!(recovered, hash);
    let job = mount.join(TITLE);
    fs::create_dir(&job).unwrap();
    let source = job.join("Space Brothers - 07.mkv");
    fs::write(&source, b"episode seven").unwrap();
    if verified {
        sqlx::query("UPDATE config SET post_processing_mode='hardlink', media_requirements_enabled=1,
            minimum_resolution='720', required_audio_languages='ja', required_subtitle_languages='en',
            season_folder_format='Season {season.number:00}',
            episode_file_format='{series.title} - S{season.number:00}E{episode.number:00}{ext}'")
            .execute(&app.db).await.unwrap();
        let identity =
            ryokan::services::media_info::FileIdentity::from_metadata(&source.metadata().unwrap())
                .unwrap();
        let probe = json!({"streams":[
            {"index":0,"codec_type":"video","codec_name":"h264","width":1920,"height":1080},
            {"index":1,"codec_type":"audio","codec_name":"aac","tags":{"language":"jpn"}},
            {"index":2,"codec_type":"subtitle","codec_name":"ass","tags":{"language":"eng"}}
        ],"format":{"duration":"1440"}})
        .to_string();
        for path in [
            &source,
            &media.join("Space Brothers/Season 01/Space Brothers - S01E07.mkv"),
        ] {
            ryokan::models::media_probe_cache::upsert_identified(
                &app.db,
                path.to_str().unwrap(),
                &identity.cache_key(),
                identity.size as i64,
                &probe,
            )
            .await;
        }
    }
    {
        let mut d = daemon.lock().unwrap();
        d.finish(
            &hash,
            "NZB",
            if failed {
                "FAILURE/PAR"
            } else {
                "SUCCESS/UNPACK"
            },
        );
        d.history.last_mut().unwrap()["NZBID"] = json!(11);
    }
    tick(&app).await;
    let (state, reason): (String, Option<String>) =
        sqlx::query_as("SELECT state,failure_reason FROM grabbed_torrents WHERE hash=?")
            .bind(&hash)
            .fetch_one(&app.db)
            .await
            .unwrap();
    let retained: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT source, library, episodes_json FROM retained_download_files WHERE hash=?",
    )
    .bind(&hash)
    .fetch_all(&app.db)
    .await
    .unwrap();
    if verified && !failed {
        assert_eq!(
            retained,
            vec![(
                source.to_str().unwrap().to_owned(),
                media
                    .join("Space Brothers/Season 01/Space Brothers - S01E07.mkv")
                    .to_str()
                    .unwrap()
                    .to_owned(),
                "[7]".to_owned()
            )]
        );
    } else {
        assert!(retained.is_empty());
    }
    let imported: Vec<_> = walkdir::WalkDir::new(&media)
        .into_iter()
        .flatten()
        .filter(|f| f.path().extension().is_some_and(|e| e == "mkv"))
        .collect();
    if failed {
        assert_eq!(state, "failed");
        assert_eq!(reason.as_deref(), Some("client_error"));
        assert!(imported.is_empty());
    } else {
        assert_eq!(state, "imported");
        assert_eq!(imported.len(), 1);
        assert!(imported[0].path().starts_with(media.join("Space Brothers")));
        assert!(imported[0].file_name().to_str().unwrap().contains("S01E07"));
        assert_eq!(fs::read(imported[0].path()).unwrap(), b"episode seven");
        assert_eq!(source.exists(), !(remove && verified));
    }
    assert_eq!(
        fs::read(sibling.join("Other - 07.mkv")).unwrap(),
        b"foreign"
    );
    let entry = series::get_by_anilist_id(&app.db, 42)
        .await
        .unwrap()
        .unwrap();
    assert!(!entry.allow_upgrades);
    let d = daemon.lock().unwrap();
    assert_eq!(d.adds, 1);
    assert_eq!(d.queue, foreign);
    let mut expected = vec![
        json!(["GroupPause", "", [10]]),
        json!(["GroupResume", "", [10]]),
    ];
    if remove && (failed || verified) {
        expected.push(json!(["HistoryFinalDelete", "", [11]]));
    }
    assert_eq!(d.edits, expected);
}

#[tokio::test]
async fn newznab_import_retries_after_restart_and_leaves_foreign_jobs_alone() {
    exercise(false, true, false).await;
}
#[tokio::test]
async fn verified_nzbget_import_cleans_only_its_own_source_and_history() {
    exercise(false, true, true).await;
}
#[tokio::test]
async fn retained_completed_job_keeps_its_source() {
    exercise(false, false, false).await;
}
#[tokio::test]
async fn failure_honors_remove_failed_on() {
    exercise(true, true, false).await;
}
#[tokio::test]
async fn failure_honors_remove_failed_off() {
    exercise(true, false, false).await;
}

#[tokio::test]
async fn manual_deletion_clears_pending_episode_without_a_replacement() {
    check_deleted_history(true, "DELETED/MANUAL", None).await;
    check_deleted_history(false, "DELETED/MANUAL", None).await;
}

#[tokio::test]
async fn copy_duplicate_clears_only_its_pending_attempt_without_a_replacement() {
    for import_enabled in [true, false] {
        for tag in [
            None,
            Some(("completed", "Earlier release", false)),
            Some(("grabbed", "Another release", false)),
            Some(("grabbed", TITLE, true)),
        ] {
            check_deleted_history(import_enabled, "DELETED/COPY", tag).await;
        }
    }
}

#[tokio::test]
async fn marked_good_deletion_closes_only_its_pending_attempt() {
    for import_enabled in [true, false] {
        check_deleted_history(
            import_enabled,
            "DELETED/GOOD",
            Some(("completed", "Earlier release", false)),
        )
        .await;
    }
}

async fn check_deleted_history(
    import_enabled: bool,
    status: &str,
    preserved_tag: Option<(&str, &str, bool)>,
) {
    let f = fixture(true).await;
    sqlx::query("UPDATE config SET auto_redownload_failed=1, post_processing_enabled=?")
        .bind(import_enabled)
        .execute(&f.app.db)
        .await
        .unwrap();
    // Another completed release for this episode keeps its history.
    sqlx::query("INSERT INTO episode_grab_history(series_id,episode_number,release_title,state)
                 SELECT series_id,episode_number,'Earlier release','completed' FROM episode_grab_history WHERE release_title=?")
        .bind(TITLE).execute(&f.app.db).await.unwrap();
    sqlx::query("INSERT INTO episode_grab_history(series_id,episode_number,release_title,state)
                 SELECT series_id,episode_number,'Another release','grabbed' FROM episode_grab_history WHERE release_title=?")
        .bind(TITLE).execute(&f.app.db).await.unwrap();
    if let Some((state, title, pinned)) = preserved_tag {
        sqlx::query("UPDATE episode_quality_tags SET state=?,release_title=?,manual_override=? WHERE episode_number=7")
            .bind(state).bind(title).bind(pinned).execute(&f.app.db).await.unwrap();
    }
    let tag_query = "SELECT state,release_title,manual_override,quality_tag,source,resolution FROM episode_quality_tags WHERE episode_number=7";
    let mut expected_tag: Option<(String, String, bool, String, String, String)> =
        if preserved_tag.is_some() {
            sqlx::query_as(tag_query)
                .fetch_optional(&f.app.db)
                .await
                .unwrap()
        } else {
            None
        };
    if let Some(tag) = &mut expected_tag
        && tag.0 == "grabbed"
        && tag.1 == TITLE
        && tag.2
    {
        tag.0.clear();
    }
    let kept_file = f.tmp.path().join("library/existing-episode.mkv");
    fs::write(&kept_file, b"keep existing media").unwrap();
    let older_output = f.tmp.path().join("completed").join(TITLE);
    fs::create_dir_all(&older_output).unwrap();
    let older_file = older_output.join("Space Brothers - 07.mkv");
    fs::write(&older_file, b"keep earlier download").unwrap();
    let older_job = json!({"NZBID":91,"Kind":"NZB","Category":"ryokan","DupeKey":OTHER,
        "NZBName":TITLE,"Status":"SUCCESS/UNPACK","DestDir":format!("/remote/ryokan/{TITLE}")});
    {
        let mut d = f.daemon.lock().unwrap();
        d.history.push(older_job.clone());
        d.finish(&f.hash, "NZB", status);
        if status == "DELETED/GOOD" {
            d.history.last_mut().unwrap()["DeleteStatus"] = json!("GOOD");
        }
    }
    tick(&f.app).await;
    tick(&f.app).await;
    let grab: (String, Option<String>) =
        sqlx::query_as("SELECT state,failure_reason FROM grabbed_torrents WHERE hash=?")
            .bind(&f.hash)
            .fetch_one(&f.app.db)
            .await
            .unwrap();
    assert_eq!(grab.0, "removed");
    assert_eq!(
        grab.1.unwrap_or_default(),
        if status == "DELETED/COPY" {
            "nzbget_duplicate_copy"
        } else {
            ""
        }
    );
    let tag: Option<(String, String, bool, String, String, String)> = sqlx::query_as(tag_query)
        .fetch_optional(&f.app.db)
        .await
        .unwrap();
    assert_eq!(tag, expected_tag);
    assert_eq!(fs::read(&kept_file).unwrap(), b"keep existing media");
    assert_eq!(fs::read(&older_file).unwrap(), b"keep earlier download");
    let history: Vec<(String, String)> = sqlx::query_as(
        "SELECT release_title,state FROM episode_grab_history WHERE episode_number=7 ORDER BY id",
    )
    .fetch_all(&f.app.db)
    .await
    .unwrap();
    assert_eq!(
        history,
        [
            (TITLE.into(), "removed".into()),
            ("Earlier release".into(), "completed".into()),
            ("Another release".into(), "grabbed".into())
        ]
    );
    let d = f.daemon.lock().unwrap();
    assert_eq!(d.adds, 1);
    assert_eq!(d.queue, f.foreign);
    assert!(d.edits.is_empty());
    assert_eq!(d.history[0], older_job);
}

#[tokio::test]
async fn skipped_url_fetch_allows_one_new_submission() {
    check_skipped_url_retry(true, false).await;
    check_skipped_url_retry(false, false).await;
    check_skipped_url_retry(true, true).await;
}

async fn retry_release(f: &Fixture) -> String {
    let form = serde_json::from_value(json!({
        "url": f.release_url, "title": TITLE, "source_guid": "release-7", "indexer_id": 1
    }))
    .unwrap();
    let Json(response) = grab_release(State(f.app.clone()), Json(form))
        .await
        .unwrap();
    response["hash"].as_str().unwrap().to_owned()
}

async fn episode_history(f: &Fixture) -> Vec<(i32, String)> {
    sqlx::query_as(
        "SELECT episode_number,state FROM episode_grab_history WHERE release_title=? ORDER BY id",
    )
    .bind(TITLE)
    .fetch_all(&f.app.db)
    .await
    .unwrap()
}

async fn check_skipped_url_retry(import_enabled: bool, empty_media_root: bool) {
    let no_import = !import_enabled || empty_media_root;
    // Enable removal in the no-import cases to catch accidental client cleanup.
    let f = fixture(no_import).await;
    let library = f.tmp.path().join("library");
    let media_root = if empty_media_root {
        ""
    } else {
        library.to_str().unwrap()
    };
    sqlx::query("UPDATE config SET post_processing_enabled=?, media_root=? WHERE id=1")
        .bind(import_enabled)
        .bind(media_root)
        .execute(&f.app.db)
        .await
        .unwrap();
    f.daemon
        .lock()
        .unwrap()
        .finish(&f.hash, "URL", "WARNING/SKIPPED");
    tick(&f.app).await;
    let grab: (String, String) =
        sqlx::query_as("SELECT state,failure_reason FROM grabbed_torrents WHERE hash=?")
            .bind(&f.hash)
            .fetch_one(&f.app.db)
            .await
            .unwrap();
    assert_eq!(grab, ("failed".into(), "client_error".into()));

    assert_eq!(episode_history(&f).await, [(7, "failed".into())]);
    let new_key = retry_release(&f).await;
    assert_ne!(new_key, f.hash);
    assert_eq!(retry_release(&f).await, new_key);
    let client = f.app.client_for_indexer(Some(1)).await.unwrap();
    let replay = client
        .add_torrent_returning_id(&f.release_url, "")
        .await
        .unwrap();
    assert_eq!(
        replay,
        (
            download_client::AddOutcome::AlreadyPresent,
            new_key.to_owned()
        )
    );
    tick(&f.app).await;
    let grabs: Vec<(String, String)> =
        sqlx::query_as("SELECT hash,state FROM grabbed_torrents ORDER BY id")
            .fetch_all(&f.app.db)
            .await
            .unwrap();
    assert_eq!(
        grabs,
        [
            (f.hash.clone(), "failed".into()),
            (new_key, "pending".into())
        ]
    );
    assert_eq!(
        episode_history(&f).await,
        [(7, "failed".into()), (7, "grabbed".into())]
    );
    assert!(library.read_dir().unwrap().next().is_none());
    assert_eq!(
        fs::read(f.tmp.path().join("completed/Sonarr/Other - 07.mkv")).unwrap(),
        b"foreign"
    );
    let d = f.daemon.lock().unwrap();
    assert_eq!(d.adds, 2);
    assert_eq!(d.queue.len(), f.foreign.len() + 1);
    assert!(d.queue.starts_with(&f.foreign));
    assert!(d.edits.is_empty());
}

#[tokio::test]
async fn skipped_fetch_polled_after_retry_preserves_the_new_episode_attempt() {
    for import_enabled in [true, false] {
        check_skipped_fetch_polled_after_retry(import_enabled).await;
    }
}

async fn check_skipped_fetch_polled_after_retry(import_enabled: bool) {
    let f = fixture(true).await;
    sqlx::query("UPDATE config SET post_processing_enabled=? WHERE id=1")
        .bind(import_enabled)
        .execute(&f.app.db)
        .await
        .unwrap();
    f.daemon
        .lock()
        .unwrap()
        .finish(&f.hash, "URL", "WARNING/SKIPPED");
    let new_key = retry_release(&f).await;
    tick(&f.app).await;
    let grabs: Vec<(String, String)> =
        sqlx::query_as("SELECT hash,state FROM grabbed_torrents ORDER BY id")
            .fetch_all(&f.app.db)
            .await
            .unwrap();
    assert_ne!(new_key, f.hash);
    assert_eq!(
        grabs,
        [
            (f.hash.clone(), "failed".into()),
            (new_key.clone(), "pending".into())
        ]
    );
    assert_eq!(
        episode_history(&f).await,
        [(7, "failed".into()), (7, "grabbed".into())]
    );
    let tag: String = sqlx::query_scalar(
        "SELECT state FROM episode_quality_tags WHERE release_title=? AND episode_number=7",
    )
    .bind(TITLE)
    .fetch_one(&f.app.db)
    .await
    .unwrap();
    assert_eq!(tag, "grabbed");
    let daemon = f.daemon.lock().unwrap();
    assert_eq!(daemon.adds, 2);
    assert_eq!(daemon.queue.len(), f.foreign.len() + 1);
    assert!(daemon.queue.starts_with(&f.foreign));
    assert_eq!(daemon.queue.last().unwrap()["DupeKey"], new_key);
    if import_enabled {
        assert_eq!(daemon.edits, [json!(["HistoryFinalDelete", "", [10]])]);
    } else {
        assert!(daemon.edits.is_empty());
    }
}

#[tokio::test]
async fn copy_retry_honors_user_intent_ownership_and_the_episode_limit() {
    // All of these would be monitored, aired, single-episode retries except
    // for the protection under test. The original indexer mock expects
    // exactly one request (the initial grab), so even a new search is wrong.
    for (change, expected) in [
        ("UPDATE config SET auto_redownload_failed=0", "disabled"),
        ("UPDATE series SET monitor_mode='none'", "unmonitored"),
        ("UPDATE series SET status='NOT_YET_RELEASED'", "not aired"),
        ("UPDATE grabbed_torrents SET replacement_episode=7", "cannot be safely excluded"),
        ("UPDATE grabbed_torrents SET source_url='',source_identity=NULL", "cannot be safely excluded"),
        ("UPDATE indexers SET updated_at=unixepoch()+60", "cannot be safely excluded"),
        ("UPDATE grabbed_torrents SET is_batch=1", ""),
        ("UPDATE config SET post_processing_enabled=0", ""),
        ("UPDATE episode_quality_tags SET manual_override=1", "protects"),
        ("INSERT INTO pending_grabs(preview_id, series_id, created_at, heartbeat_at)
           SELECT 'choosing', id, unixepoch(), unixepoch() FROM series", "protects"),
        ("INSERT INTO grabbed_torrents (series_id,hash,episode_numbers,grabbed_at)
           SELECT id,'other','[7]',datetime('now','-2 minutes') FROM series", "protects"),
        ("INSERT INTO grabbed_torrents
             (series_id,hash,episode_numbers,grabbed_at,state,failure_reason,indexer_id,download_client_id,source_url)
          SELECT series_id,hash||suffix,episode_numbers,grabbed_at,'removed','nzbget_duplicate_copy',indexer_id,download_client_id,source_url
          FROM grabbed_torrents CROSS JOIN (SELECT 'a' AS suffix UNION ALL SELECT 'b')", "Three duplicates"),
    ] {
        let f = fixture(false).await;
        sqlx::query("UPDATE config SET auto_redownload_failed=1, nyaa_enabled=0")
            .execute(&f.app.db).await.unwrap();
        let sid: i64 = sqlx::query_scalar(
            "UPDATE series SET status='FINISHED', monitor_mode='all', episodes=12, format='TV' RETURNING id",
        ).fetch_one(&f.app.db).await.unwrap();
        ryokan::models::monitoring::set_episode_monitored(&f.app.db, sid, 7, true).await.unwrap();
        sqlx::query(change).execute(&f.app.db).await.unwrap();
        if expected == "Three duplicates" {
            // The currently pending job is the latest attempt.
            sqlx::query("UPDATE grabbed_torrents SET grabbed_at=datetime('now','-1 minute')
                         WHERE state='removed'").execute(&f.app.db).await.unwrap();
            sqlx::query("UPDATE download_clients SET updated_at=unixepoch()-120")
                .execute(&f.app.db).await.unwrap();
        }
        f.daemon.lock().unwrap().finish(&f.hash, "NZB", "DELETED/COPY");
        tick(&f.app).await;
        let held: Option<String> = sqlx::query_scalar(
            "SELECT detail FROM logs WHERE message='NZBGet duplicate retry held'",
        ).fetch_optional(&f.app.db).await.unwrap();
        if expected.is_empty() {
            assert!(held.is_none(), "{change}");
        } else {
            assert!(held.as_deref().is_some_and(|s| s.contains(expected)), "{change}: {held:?}");
        }
        assert_eq!(f.daemon.lock().unwrap().adds,1);
        assert!(!grabbed_torrents::is_blocklisted_release(&f.app.db, sid, &f.hash, TITLE).await);
    }
}

#[tokio::test]
async fn scheduled_upgrade_retries_a_different_source_after_confirmed_copy() {
    retry_after_copy(Trigger::Schedule).await;
}

#[tokio::test]
async fn episode_auto_search_retries_a_different_source_after_confirmed_copy() {
    retry_after_copy(Trigger::Button).await;
}

#[tokio::test]
async fn confirmed_copy_automatically_retries_only_the_upgrade_without_a_scan() {
    retry_after_copy(Trigger::Upgrade).await;
}

#[tokio::test]
async fn confirmed_copy_automatically_retries_a_monitored_missing_episode_without_a_folder() {
    retry_after_copy(Trigger::Missing).await;
}

#[tokio::test]
async fn copy_retry_aborts_when_the_incumbent_changes_during_search() {
    retry_after_copy(Trigger::Changed).await;
}

#[derive(Clone, Copy, PartialEq)]
enum Trigger {
    Schedule,
    Button,
    Upgrade,
    Missing,
    Changed,
}

async fn retry_after_copy(trigger: Trigger) {
    // run_once uses a process-wide try_lock, including the final overlap check.
    static UPGRADE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = UPGRADE.lock().await;
    let f = fixture(false).await;
    f.daemon
        .lock()
        .unwrap()
        .finish(&f.hash, "NZB", "DELETED/COPY");
    let immediate = !matches!(trigger, Trigger::Schedule | Trigger::Button);
    if !immediate {
        tick(&f.app).await;
    }

    if trigger == Trigger::Schedule {
        // Reproduce a cancellation saved by a release that did not retain COPY.
        sqlx::query(
            "UPDATE grabbed_torrents SET failure_reason='' WHERE hash=? AND state='removed'",
        )
        .bind(&f.hash)
        .execute(&f.app.db)
        .await
        .unwrap();
    }
    let old = f
        .tmp
        .path()
        .canonicalize()
        .unwrap()
        .join("library/Space Brothers/Season 01/Space Brothers - S01E07.mkv");
    if trigger != Trigger::Missing {
        fs::create_dir_all(old.parent().unwrap()).unwrap();
        fs::write(&old, b"existing episode").unwrap();
        seed_upgrade_probe(&f.app.db, &old, 1280, 720).await;
    }
    sqlx::query(
        "UPDATE config SET post_processing_mode='hardlink', nyaa_enabled=0,
        media_requirements_enabled=1, minimum_resolution='720', target_resolution='1080',
        required_audio_languages='ja', required_subtitle_languages='en',
        minimum_subtitle_check=1, target_subtitle_check=1, preferred_groups='Fixture',
        season_folder_format='Season {season.number:00}',
        episode_file_format='{series.title} - S{season.number:00}E{episode.number:00}{ext}'",
    )
    .execute(&f.app.db)
    .await
    .unwrap();
    let sid: i64 = sqlx::query_scalar(
        "UPDATE series SET allow_upgrades=1, episodes=12, format='TV' WHERE anilist_id=42 RETURNING id"
    ).fetch_one(&f.app.db).await.unwrap();
    let detail = serde_json::from_value(json!({
        "id":42, "title_romaji":"Space Brothers", "title_english":"Space Brothers",
        "title_native":"", "cover_url":"", "banner_url":"", "format":"TV", "status":"FINISHED",
        "status_display":"Finished", "episodes":12, "duration":24, "season":"",
        "description":"", "genres":[], "score_is_ten_point":false, "score_class":"",
        "synonyms":[], "streaming_episodes":[], "relations":[]
    }))
    .unwrap();
    ryokan::models::metadata_cache::upsert(&f.app.db, sid, 42, None, &detail)
        .await
        .unwrap();

    download_clients::insert(
        &f.app.db,
        download_clients::DownloadClientForm {
            name: "Unused torrent client",
            kind: "qbittorrent",
            url: &f._server.uri(),
            username: "",
            password: "",
            label: "ryokan",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();
    download_client::rebuild_clients_cache(&f.app.download_clients, &f.app.db).await;
    sqlx::query("UPDATE indexers SET enabled=0 WHERE id=2")
        .execute(&f.app.db)
        .await
        .unwrap();
    let only_indexer = indexers::rebuild_cache(&f.app.db)
        .await
        .read()
        .await
        .clone();
    *f.app.indexers.write().await = only_indexer;

    // Current search supplies the same GUID at a new proxy URL and a different source.
    let alternative_url = format!("{}/alternative.nzb", f._server.uri());
    let changed_url = format!("{}/rotated.nzb", f._server.uri());
    let alternative = "[Other] Space Brothers - 07 [1080p]";
    let rss = format!(
        "<rss><channel>
         <item><title>{TITLE}</title><guid>release-7</guid><link>{changed_url}</link><enclosure url=\"{changed_url}\" length=\"1200000000\" type=\"application/x-nzb\"/></item>
         <item><title>{alternative}</title><guid>alternative-7</guid><link>{alternative_url}</link><enclosure url=\"{alternative_url}\" length=\"1100000000\" type=\"application/x-nzb\"/></item>
         </channel></rss>"
    );
    f._server.reset().await;
    let incumbent = old.clone();
    Mock::given(method("GET"))
        .and(query_param("t", "tvsearch"))
        .respond_with(move |_: &Request| {
            if trigger == Trigger::Changed {
                fs::write(&incumbent, b"new file arrived during search").unwrap();
            }
            ResponseTemplate::new(200).set_body_string(rss.clone())
        })
        .mount(&f._server)
        .await;
    let daemon = f.daemon.clone();
    Mock::given(method("POST"))
        .and(path("/jsonrpc"))
        .and(basic_auth("test", "fixture"))
        .respond_with(move |req: &Request| daemon.lock().unwrap().rpc(req))
        .mount(&f._server)
        .await;

    if immediate {
        sqlx::query("UPDATE config SET auto_redownload_failed=1")
            .execute(&f.app.db)
            .await
            .unwrap();
        sqlx::query("UPDATE series SET status='FINISHED', monitor_mode='all' WHERE id=?")
            .bind(sid)
            .execute(&f.app.db)
            .await
            .unwrap();
        ryokan::models::monitoring::set_episode_monitored(&f.app.db, sid, 7, true)
            .await
            .unwrap();
        // No button or scheduled search. Polling the same history twice must
        // only trigger one detached retry, after the first commit.
        // Serialize the detached dispatch too when cargo test shares a process.
        let _ticks = TICKS.lock().await;
        post_processing::run_once(&f.app).await;
        post_processing::run_once(&f.app).await;
        let done = tokio::time::timeout(std::time::Duration::from_secs(8), async {
            while !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM logs WHERE message LIKE 'Re-search after %')",
            )
            .fetch_one(&f.app.db)
            .await
            .unwrap()
            {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(done.is_ok(), "no automatic search after the duplicate");
        if trigger == Trigger::Changed {
            assert_eq!(fs::read(&old).unwrap(), b"new file arrived during search");
            assert!(
                grabbed_torrents::get_all_pending(&f.app.db)
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(f.daemon.lock().unwrap().adds, 1);
            return;
        }
        assert_eq!(f.daemon.lock().unwrap().adds, 2);
    } else if trigger == Trigger::Schedule {
        let run = ryokan::services::upgrade::run_once(&f.app).await.unwrap();
        assert_eq!(run.episodes_checked, 1);
        assert_eq!(run.episodes_with_duplicate_skips, 1);
        assert_eq!(run.upgrades_submitted, 1);
    } else {
        use ryokan::handlers::library::search::{AutoSearchQuery, auto_search_episode};
        let Json(report) = auto_search_episode(
            State(f.app.clone()),
            axum::extract::Path((sid, 7)),
            axum::extract::Query(AutoSearchQuery::default()),
        )
        .await
        .unwrap();
        assert_eq!(report.grabbed.len(), 1);
    }
    assert!(!grabbed_torrents::is_blocklisted_release(&f.app.db, sid, &f.hash, TITLE).await);
    let pending = grabbed_torrents::get_all_pending(&f.app.db).await.unwrap();
    let [grab] = pending.as_slice() else {
        panic!("expected one pending alternative");
    };
    assert_eq!(grab.episode_numbers, [7]);
    assert_eq!(grab.torrent_name, alternative);
    assert_eq!(grab.source_url, alternative_url);

    let during_download = ryokan::services::upgrade::run_once(&f.app).await.unwrap();
    assert_eq!(during_download.upgrades_submitted, 0);
    if trigger == Trigger::Missing {
        assert!(!old.exists());
    } else {
        assert_eq!(fs::read(&old).unwrap(), b"existing episode");
    }

    let source = f
        .tmp
        .path()
        .canonicalize()
        .unwrap()
        .join("completed")
        .join(TITLE)
        .join("Space Brothers - 07.mkv");
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    fs::write(&source, b"verified replacement").unwrap();
    seed_upgrade_probe(&f.app.db, &source, 1920, 1080).await;
    f.daemon
        .lock()
        .unwrap()
        .finish(&grab.hash, "NZB", "SUCCESS/UNPACK");
    tick(&f.app).await;
    let outcome: String = sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id=?")
        .bind(grab.id)
        .fetch_one(&f.app.db)
        .await
        .unwrap();
    assert_eq!(outcome, "imported");
    assert_eq!(fs::read(&old).unwrap(), b"verified replacement");
    let d = f.daemon.lock().unwrap();
    assert_eq!(d.queue, f.foreign);
    assert_eq!(d.adds, 2);
    assert!(d.edits.is_empty());
}

async fn seed_upgrade_probe(db: &SqlitePool, file: &Path, width: i32, height: i32) {
    let identity =
        ryokan::services::media_info::FileIdentity::from_metadata(&file.metadata().unwrap())
            .unwrap();
    let probe = json!({"format":{"duration":"1440"},"streams":[
        {"index":0,"codec_type":"video","codec_name":"h264","width":width,"height":height},
        {"index":1,"codec_type":"audio","codec_name":"aac","tags":{"language":"jpn"}},
        {"index":2,"codec_type":"subtitle","codec_name":"ass","tags":{"language":"eng"}}
    ]});
    ryokan::models::media_probe_cache::upsert_identified(
        db,
        file.to_str().unwrap(),
        &identity.cache_key(),
        identity.size as i64,
        &probe.to_string(),
    )
    .await;
}
