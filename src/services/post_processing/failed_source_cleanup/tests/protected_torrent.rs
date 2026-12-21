use super::*;
use crate::services::{
    download_client::qbittorrent::QbitClient, post_processing::tdarr_attestation,
};
use std::sync::Arc;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

#[tokio::test]
async fn verifies_live_tdarr_replacement_without_retiring_or_touching_the_torrent() {
    if !fixture::tools_available() {
        return;
    }
    let (f, id, r) = setup_files(true, |f| other_encode(f, Variant::Standard)).await;
    f.verify_native_cleanup();
    let db = &f.state.db;
    let cfg = config::get_config(db).await.unwrap().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let torrent = root.join(f.library_file.file_name().unwrap());
    // Simulate the original single-file hardlink and Tdarr's replacement.
    fs::rename(&f.library_file, &torrent).unwrap();
    fs::hard_link(&torrent, &f.library_file).unwrap();
    let original = identity(&torrent).await.unwrap();
    let encoded = root.join("output.mkv");
    assert!(
        Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-i"])
            .arg(&torrent)
            .args(["-map", "0", "-c", "copy", "-metadata", "title=Processed"])
            .arg(&encoded)
            .status()
            .unwrap()
            .success()
    );
    fs::rename(&encoded, &f.library_file).unwrap();
    let output = identity(&f.library_file).await.unwrap();
    let nfo = f.source.with_extension("nfo");
    fs::write(&nfo, "release notes").unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v2/auth/login"))
        .respond_with(ResponseTemplate::new(200).set_body_string("Ok."))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                json!([{"save_path":root,"download_path":root,"content_path":torrent}]),
            ),
        )
        .mount(&server)
        .await;
    let mut clients = f.state.download_clients.read().await.clients.clone();
    clients.insert(
        2,
        Arc::new(QbitClient::new(&server.uri(), "test", "test", "test")),
    );
    *f.state.download_clients.write().await = Arc::new(crate::DownloadClientPool {
        clients,
        default_torrent_id: Some(2),
        default_usenet_id: Some(1),
    });
    sqlx::query("INSERT INTO download_clients(id,name,kind,url,updated_at) VALUES(2,'torrent','qbittorrent',?,1)")
        .bind(server.uri()).execute(db).await.unwrap();
    sqlx::query("UPDATE grabbed_torrents SET verification='verified',download_client_id=2,
        client_content_path=?1,import_mode='hardlink',imported_source_paths=json_array(?1),
        imported_episode_coverage=json_object(CAST(series_id AS TEXT),json('[1]')) WHERE hash='other-key'")
        .bind(torrent.to_str()).execute(db).await.unwrap();
    sqlx::query("UPDATE library_activity SET detail=json_set(detail,'$.installed_path',?,'$.installed_identity',?) WHERE action='Imported'")
        .bind(f.library_file.to_str()).bind(original.cache_key()).execute(db).await.unwrap();
    sqlx::query("UPDATE retained_download_files SET source_root=?,source=?,client_id=2,status='protected',source_identity=?3,library_identity=?3")
        .bind(root.to_str()).bind(torrent.to_str()).bind(original.cache_key()).execute(db).await.unwrap();
    let tdarr = tdarr_attestation::write_historical_test_job(
        &root,
        &f.library_file,
        &original,
        &output,
        1_800_000_000_000,
    )
    .await;
    let run =
        async |mode, cut| check(&f.state, &cfg, (mode, cut), id, &r, None, Some(&tdarr)).await;
    assert!(run(Mode::Apply, Mode::Off).await.is_err());
    sqlx::query("UPDATE retained_download_files SET source_root='/wrong'")
        .execute(db)
        .await
        .unwrap();
    assert!(run(Mode::Apply, Mode::Apply).await.is_err());
    sqlx::query("UPDATE retained_download_files SET source_root=?")
        .bind(root.to_str())
        .execute(db)
        .await
        .unwrap();
    let input = root.join("moved.mkv");
    fs::rename(&torrent, &input).unwrap();
    assert!(run(Mode::Apply, Mode::Apply).await.is_err());
    fs::rename(&input, &torrent).unwrap();
    let replaced = replacement(&mut db.acquire().await.unwrap(), id, &r)
        .await
        .unwrap();
    let proof = live_tdarr::Proof::load(db, &r, &replaced, Path::new(&cfg.media_root), &tdarr)
        .await
        .unwrap()
        .unwrap();
    // The failed attempt and the accepted input must remain valid even
    // when the comparison takes long enough for another worker to act.
    let mut tx = db.begin().await.unwrap();
    sqlx::query("UPDATE library_activity SET detail='{}' WHERE id=?")
        .bind(id)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(proof.confirm(&mut tx, id, &r, &replaced).await.is_err());
    tx.rollback().await.unwrap();
    let td_db = sqlx::sqlite::SqlitePoolOptions::new()
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&tdarr))
        .await
        .unwrap();
    sqlx::query("INSERT INTO stagedjsondb VALUES ('pending',json_object('file',?))")
        .bind(f.library_file.to_str())
        .execute(&td_db)
        .await
        .unwrap();
    assert!(matches!(proof.attest(&replaced).await,Err(e) if e.contains("work queue")));
    assert!(matches!(run(Mode::Apply, Mode::Apply).await,Err(e) if e.contains("work queue")));
    sqlx::query("DELETE FROM stagedjsondb")
        .execute(&td_db)
        .await
        .unwrap();
    let stale = root.join("stale.mkv");
    fs::rename(&f.library_file, &stale).unwrap();
    fs::copy(&stale, &f.library_file).unwrap();
    assert!(run(Mode::Apply, Mode::Apply).await.is_err());
    fs::rename(&stale, &f.library_file).unwrap();
    assert!(matches!(
        run(Mode::Apply, Mode::Preview).await.unwrap(),
        Check::CutPreview
    ));
    assert!(f.source.is_file());
    assert!(matches!(
        run(Mode::Apply, Mode::Apply).await.unwrap(),
        Check::Removed
    ));
    assert!(!f.source.exists());
    assert_eq!(fs::read_to_string(nfo).unwrap(), "release notes");
    assert_eq!(identity(&torrent).await.unwrap(), original);
    assert_eq!(identity(&f.library_file).await.unwrap(), output);
    let status: String = sqlx::query_scalar("SELECT status FROM retained_download_files")
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(status, "protected");
    let detail: String = sqlx::query_scalar(
        "SELECT detail FROM library_activity WHERE action='Failed download source cleaned'",
    )
    .fetch_one(db)
    .await
    .unwrap();
    let detail: serde_json::Value = serde_json::from_str(&detail).unwrap();
    assert_eq!(detail["verified_through_tdarr"], true);
    assert_eq!(detail["pre_move_identity_verified"], false);
    assert!(
        detail["protected_tdarr_input"].is_number() && detail["compared_cut_frames"].is_number()
    );
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|req| matches!(
                req.url.path(),
                "/api/v2/auth/login" | "/api/v2/torrents/info"
            ))
    );
}
