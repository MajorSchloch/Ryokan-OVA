#![cfg(unix)]
use super::*;
use crate::services::{
    download_client::rebuild_clients_cache,
    post_processing::{
        failed_source_cleanup::extra::exercise,
        tests::client_cleanup::{NzbgetCleanupFixture, nzbget_cleanup_fixture},
    },
};
use std::fs;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::body_partial_json};

const START: &str = "2024-01-01 00:00:00";
const FAILURE: &str = "2024-01-01 00:30:00";
const SUCCESS: &str = "2024-01-02 01:00:00";
const HISTORY: i64 = 1704068400; // 2024-01-01 00:20:00 UTC

struct Fixture {
    f: NzbgetCleanupFixture,
    server: MockServer,
    completed: PathBuf,
    work: PathBuf,
}

impl Fixture {
    fn root(&self) -> &Path {
        self.work.parent().unwrap()
    }
    async fn run(&self, apply: bool) -> Result<String, String> {
        exercise(
            &self.f.state,
            self.f.grab_id,
            self.root(),
            &self.completed,
            apply,
            true,
        )
        .await
    }
    async fn plan(&self) -> Result<Plan, String> {
        inspect(&self.f.state, self.f.grab_id, self.root()).await
    }
}

async fn setup() -> Fixture {
    let f = nzbget_cleanup_fixture().await;
    let db = &f.state.db;
    let server = MockServer::start().await;
    sqlx::query("UPDATE download_clients SET url=?, label='anime', remove_failed=0 WHERE id=1")
        .bind(server.uri())
        .execute(db)
        .await
        .unwrap();
    // Backdate the initial route after the settings trigger stamps the edit.
    sqlx::query("UPDATE download_clients SET updated_at=1, cleanup_saved_at=NULL, cleanup_route_since=NULL WHERE id=1")
        .execute(db).await.unwrap();
    rebuild_clients_cache(&f.state.download_clients, db).await;
    let (series, name, key): (i64, String, String) = sqlx::query_as(
        "UPDATE grabbed_torrents SET grabbed_at=?, state='failed', failure_reason='client_error'
          WHERE id=? RETURNING series_id,torrent_name,hash",
    )
    .bind(START)
    .bind(f.grab_id)
    .fetch_one(db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO library_activity(operation_key,occurred_at,action,series_id,provider_id,grab_id,title,reason,detail,note)
        VALUES(?,?,'Failed',?,981001,?,'Example Anime','client_error',?,'')")
        .bind(format!("failed:{}:{START}:client_error",f.grab_id)).bind(FAILURE).bind(series)
        .bind(f.grab_id).bind(&name).execute(db).await.unwrap();
    let keeper:i64=sqlx::query_scalar("INSERT INTO grabbed_torrents(series_id,state,hash,torrent_name,episode_numbers,
        client_content_path,grabbed_at,imported_at,download_client_id,imported_episode_coverage,import_mode)
        VALUES(?,'imported','replacement-key','Later release','[1]',?,?,?,1,?,'hardlink') RETURNING id")
        .bind(series).bind(f.source.parent().unwrap().to_str()).bind(SUCCESS).bind(SUCCESS)
        .bind(json!({series.to_string():[1]}).to_string()).fetch_one(db).await.unwrap();
    sqlx::query("INSERT INTO episode_quality_tags(series_id,episode_number,release_title,state) VALUES(?,1,'Later release','completed')")
        .bind(series).execute(db).await.unwrap();
    fs::create_dir_all(f.library_file.parent().unwrap()).unwrap();
    fs::hard_link(&f.source, &f.library_file).unwrap();
    let filename = f.library_file.file_name().unwrap().to_str().unwrap();
    let installed = retained_cleanup::identity(&f.library_file)
        .await
        .unwrap()
        .cache_key();
    sqlx::query("INSERT INTO library_activity(operation_key,occurred_at,action,series_id,provider_id,grab_id,title,reason,detail,note)
        VALUES(?,?,'Imported',?,981001,?,'Example Anime','Accepted',?,'')")
        .bind(format!("import:{keeper}:{SUCCESS}:{series}:{filename}")).bind(SUCCESS).bind(series)
        .bind(keeper).bind(json!({"release":"Later release","file":filename,"episodes":[1],
            "installed_path":f.library_file,"installed_identity":installed,
            "rules_at_import":{"quality_gates_enabled":true}}).to_string()).execute(db).await.unwrap();
    let completed = f.source.parent().unwrap().parent().unwrap().to_owned();
    let root = completed.parent().unwrap().join("intermediate");
    let work = root.join(format!("{name}.#13"));
    fs::create_dir_all(&work).unwrap();
    let part = work.join(format!("{name}.part02.rar"));
    fs::write(&part, "damaged work file").unwrap();
    for path in [&part, &work] {
        let when = std::time::UNIX_EPOCH + Duration::from_secs(HISTORY as u64 - 1);
        fs::File::open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(when))
            .unwrap();
    }
    for (method, result) in [
        (
            "config",
            json!([{"Name":"InterDir","Value":root},{"Name":"DestDir","Value":completed}]),
        ),
        ("listgroups", json!([])),
        (
            "history",
            json!([{"NZBID":81,"Kind":"NZB","NZBName":name,"DupeKey":key,"Category":"anime",
            "Status":"FAILURE/HEALTH","HistoryTime":HISTORY,"DestDir":work,"FinalDir":"",
            "Health":400,"CriticalHealth":900,"FileCount":12,"FileSizeMB":800,"FailedArticles":18,
            "RemainingFileCount":11,"MarkStatus":"NONE","MoveStatus":"NONE","DeleteStatus":"HEALTH",
            "ScriptStatus":"NONE","UrlStatus":"SUCCESS","UnpackStatus":"NONE","ParStatus":"NONE"}]),
        ),
    ] {
        Mock::given(body_partial_json(json!({"method":method})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"result":result})))
            .mount(&server)
            .await;
    }
    Fixture {
        f,
        server,
        completed,
        work,
    }
}

#[tokio::test]
async fn preview_and_apply_require_unchanged_evidence_and_preserve_history_and_library() {
    let fixture = setup().await;
    let f = &fixture.f;
    let original = fs::read(&f.library_file).unwrap();
    assert_eq!(fixture.run(false).await.unwrap(), "preview");
    assert!(fixture.work.is_dir());
    assert_eq!(fixture.run(true).await.unwrap(), "observing");
    assert!(fixture.work.is_dir());
    sqlx::query("UPDATE download_residue SET checked=checked-301,due=0")
        .execute(&f.state.db)
        .await
        .unwrap();
    assert_eq!(fixture.run(true).await.unwrap(), "removed");
    assert!(!fixture.work.exists());
    assert_eq!(fs::read(&f.library_file).unwrap(), original);
    assert_eq!(fs::read(&f.source).unwrap(), original);
    assert!(
        fixture
            .server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| matches!(
                request.body_json::<Value>().unwrap()["method"].as_str(),
                Some("history" | "listgroups" | "config")
            ))
    );
    assert!(
        candidates(&f.state, fixture.root())
            .await
            .unwrap()
            .is_empty()
    );
    let remaining: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM grabbed_torrents WHERE state='failed'
        AND failure_reason='client_error' AND client_removed_at IS NULL",
    )
    .fetch_one(&f.state.db)
    .await
    .unwrap();
    assert_eq!(remaining, 1);
}

#[tokio::test]
async fn holds_missing_conflicting_or_replaced_receipts_and_pending_attempts() {
    let fixture = setup().await;
    let db = &fixture.f.state.db;
    let mut conn = db.acquire().await.unwrap();
    let id = fixture.f.grab_id;
    Receipt::read(&mut conn, id).await.unwrap();
    for sql in [
        "UPDATE grabbed_torrents SET is_batch=1 WHERE state='failed'",
        "UPDATE grabbed_torrents SET episode_numbers='[1,2]' WHERE state='failed'",
        "UPDATE grabbed_torrents SET imported_source_paths='[\"/other\"]' WHERE state='failed'",
        "UPDATE grabbed_torrents SET completed_seen_at=CURRENT_TIMESTAMP WHERE state='failed'",
        "UPDATE grabbed_torrents SET client_removed_at=CURRENT_TIMESTAMP WHERE state='failed'",
        "UPDATE grabbed_torrents SET verification='misgrab' WHERE state='failed'",
        "UPDATE grabbed_torrents SET imported_episode_coverage=NULL WHERE state='imported'",
        "UPDATE grabbed_torrents SET imported_episode_coverage='{}' WHERE state='imported'",
        "UPDATE grabbed_torrents SET imported_at='2023-12-31' WHERE state='imported'",
        "UPDATE download_clients SET updated_at=unixepoch('2024-05-01')",
        "UPDATE episode_quality_tags SET needs_review=1",
        "UPDATE episode_quality_tags SET release_title='Different'",
        "UPDATE library_activity SET provider_id=1234 WHERE action='Failed'",
        "UPDATE library_activity SET detail=json_remove(detail,'$.installed_path','$.installed_identity') WHERE action='Imported'",
        "UPDATE library_activity SET detail=json_remove(detail,'$.installed_identity') WHERE action='Imported'",
        "UPDATE library_activity SET detail=json_set(detail,'$.episodes',json('[1,2]')) WHERE action='Imported'",
        "INSERT INTO grabbed_torrents(series_id,state,hash) SELECT series_id,'pending','another' FROM grabbed_torrents WHERE state='failed'",
        "INSERT INTO library_activity(operation_key,action,series_id,title,reason,detail,note)
           SELECT 'later','Upgraded',series_id,title,reason,detail,note FROM library_activity WHERE action='Imported'",
        "INSERT INTO episode_edition_reviews(grab_id,grabbed_at,series_id,provider_id,episode,source_root,source_path,source_identity,current_path,current_identity,reason)
          SELECT id,grabbed_at,series_id,981001,1,'/other','/other/a','a','/other/b','b','compare' FROM grabbed_torrents WHERE state='failed'",
    ] {
        sqlx::query("SAVEPOINT change").execute(&mut *conn).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&mut *conn).await.unwrap();
        assert!(Receipt::read(&mut conn,id).await.is_err(),"{sql}");
        sqlx::raw_sql("ROLLBACK TO change; RELEASE change;").execute(&mut *conn).await.unwrap();
    }
    drop(conn);
    sqlx::query("DELETE FROM library_activity WHERE action='Imported'")
        .execute(db)
        .await
        .unwrap();
    assert_eq!(
        candidates(&fixture.f.state, fixture.root()).await.unwrap(),
        vec![id]
    );
    assert!(fixture.run(true).await.is_err());
    assert!(fixture.work.is_dir());
}

#[tokio::test]
async fn rechecks_live_policy_library_identity_and_paths_under_writer_lease() {
    let fixture = setup().await;
    let state = &fixture.f.state;
    let plan = fixture.plan().await.unwrap();
    let check = || async {
        let mut tx = state.db.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let result = confirm(state, &mut tx, &plan).await;
        tx.rollback().await.unwrap();
        result
    };
    check().await.unwrap();
    sqlx::query("UPDATE config SET required_audio_languages='de'")
        .execute(&state.db)
        .await
        .unwrap();
    assert!(check().await.is_err());
    assert!(fixture.plan().await.is_err());
    sqlx::query("UPDATE config SET required_audio_languages='ja'")
        .execute(&state.db)
        .await
        .unwrap();
    check().await.unwrap();
    sqlx::query("UPDATE grabbed_torrents SET client_content_path=? WHERE state='imported'")
        .bind(fixture.work.join("in-use").to_str())
        .execute(&state.db)
        .await
        .unwrap();
    assert!(check().await.is_err());
    sqlx::query(
        "UPDATE grabbed_torrents SET client_content_path='/elsewhere' WHERE state='imported'",
    )
    .execute(&state.db)
    .await
    .unwrap();
    check().await.unwrap();
    fs::write(&plan.keeper, "new content").unwrap();
    assert!(check().await.is_err());
    assert!(fixture.work.is_dir());
}
