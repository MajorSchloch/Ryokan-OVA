use super::super::{replacement, tests::setup};
use super::*;
use crate::models::config;

#[tokio::test]
async fn captures_only_immutable_live_receipts_and_reuses_them_after_restart() {
    let (f, id, rejection) = setup(false).await;
    let db = &f.state.db;
    let cfg = config::get_config(db).await.unwrap().unwrap();
    let media = Path::new(&cfg.media_root);
    let installed = {
        let mut c = db.acquire().await.unwrap();
        replacement(&mut c, id, &rejection).await.unwrap()
    };
    let rows = || async {
        sqlx::query_as::<_, (String, String, Vec<u8>)>(
            "SELECT binding,identity,digest FROM failed_source_fingerprints ORDER BY binding",
        )
        .fetch_all(db)
        .await
        .unwrap()
    };
    capture_source(db, id, &rejection).await.unwrap();
    let source = rows().await;
    assert_eq!(source.len(), 1);
    assert_eq!(source[0].1, rejection.source_identity);
    assert_eq!(
        source[0].2,
        Sha256::digest(fs::read(&f.source).unwrap()).to_vec()
    );
    assert_eq!(
        digest_original(&f.source, &rejection.source_identity)
            .await
            .unwrap(),
        source[0].2
    );
    let _ = verify_pair(db, id, &rejection, &installed, media, false)
        .await
        .unwrap();
    let both = rows().await;
    assert_eq!(both.len(), 2);
    assert!(both.contains(&source[0]));
    migrate(db).await.unwrap();
    let _ = verify_pair(db, id, &rejection, &installed, media, true)
        .await
        .unwrap();
    assert_eq!(rows().await, both);

    // Replacing a file on the same filesystem is not a storage move, even
    // when the video bytes and timestamps have not changed.
    let mtime = f.source.metadata().unwrap().modified().unwrap();
    let separate = f.source.with_extension("tmp");
    fs::copy(&f.source, &separate).unwrap();
    fs::File::open(&separate)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    fs::rename(separate, &f.source).unwrap();
    assert!(
        digest_original(&f.source, &rejection.source_identity)
            .await
            .is_err()
    );
    assert!(
        verify_pair(db, id, &rejection, &installed, media, true)
            .await
            .is_err()
    );
    assert_eq!(rows().await, both);
}

fn prior_volume(path: &Path) -> String {
    let mut stamp = Stamp::read(path).unwrap().identity;
    stamp.device = Some(stamp.device.unwrap() ^ 1);
    stamp.inode = Some(42);
    stamp.cache_key()
}

#[tokio::test]
async fn tdarr_move_requires_a_sealed_handoff_and_unchanged_unmoved_endpoint() {
    let (f, id, r) = setup(false).await;
    let db = &f.state.db;
    let cfg = config::get_config(db).await.unwrap().unwrap();
    let media = Path::new(&cfg.media_root);
    let (proof, output) = snapshot_retained(
        Path::new(&r.source_root),
        media,
        DownloadCopy {
            source: f.source.clone(),
            library: f.library_file.clone(),
        },
        &r.source_identity,
    )
    .unwrap();
    let exact = proof.continuity_stamp().unwrap();
    sqlx::query(
        "UPDATE retained_download_files SET library_identity='before encoding',
                 status='removed', retired_library_identity=?",
    )
    .bind(output.cache_key())
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO failed_source_preservations(rejection_id,retained_id,rejection_key,
         original_identity,imported_identity,output_identity,library,pair_stamp)
         SELECT a.id,t.id,a.operation_key,t.source_identity,t.library_identity,
                t.retired_library_identity,t.library,?
         FROM library_activity a JOIN retained_download_files t WHERE a.id=?",
    )
    .bind(&exact)
    .bind(id)
    .execute(db)
    .await
    .unwrap();
    let load = || async {
        let mut c = db.acquire().await.unwrap();
        let file = replacement(&mut c, id, &r).await.unwrap();
        assert!(file.pair_stamp.is_some());
        file
    };
    let (_, _, _, exact_bound) = verify_pair(db, id, &r, &load().await, media, false)
        .await
        .unwrap();
    assert!(!exact_bound.moved_preservation());

    // Simulate restoring just the library to a different device. The
    // digest for a different Tdarr handoff is never interchangeable.
    let mut stamp: PairStamp = serde_json::from_str(&exact).unwrap();
    stamp.3.0 ^= 1;
    stamp.4 = prior_volume(&f.library_file);
    sqlx::query("UPDATE retained_download_files SET retired_library_identity=?")
        .bind(&stamp.4)
        .execute(db)
        .await
        .unwrap();
    sqlx::query("UPDATE failed_source_preservations SET output_identity=?,pair_stamp=?")
        .bind(&stamp.4)
        .bind(serde_json::to_string(&stamp).unwrap())
        .execute(db)
        .await
        .unwrap();
    let moved = load().await;
    let run = |enabled| verify_pair(db, id, &r, &moved, media, enabled);
    assert!(run(true).await.is_err());
    let key = {
        let mut c = db.acquire().await.unwrap();
        binding(&mut c, id, &r, Some(&moved), false).await.unwrap()
    };
    sqlx::query(
        "INSERT INTO failed_source_fingerprints(rejection_id,binding,identity,stamp,digest)
         VALUES(?,?,?,'before',?)",
    )
    .bind(id)
    .bind(&key)
    .bind(&stamp.4)
    .bind(Sha256::digest(fs::read(&f.library_file).unwrap()).to_vec())
    .execute(db)
    .await
    .unwrap();
    assert!(run(false).await.is_err());
    let (_, src, lib, bound) = run(true).await.unwrap();
    assert!(bound.moved_preservation());
    {
        let mut c = db.acquire().await.unwrap();
        claims(&mut c, &r, &src, &lib, &bound).await.unwrap();
    }

    // An in-place write on the original device invalidates the pair even
    // with identical bytes and the original mtime.
    let mtime = f.source.metadata().unwrap().modified().unwrap();
    std::thread::sleep(Duration::from_millis(10));
    fs::write(&f.source, fs::read(&f.source).unwrap()).unwrap();
    fs::File::open(&f.source)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    assert!(run(true).await.is_err());
}

#[tokio::test]
async fn transfer_requires_both_prior_hashes_exact_attempt_and_explicit_opt_in() {
    let (f, id, _) = setup(false).await;
    let db = &f.state.db;
    let cfg = config::get_config(db).await.unwrap().unwrap();
    let media = Path::new(&cfg.media_root);
    // Stand in for a backup restored on a different device. The new
    // filesystem's identifiers stay genuine, so every read and recheck
    // below uses the real files and the normal verifier.
    let detail: String = sqlx::query_scalar("SELECT detail FROM library_activity WHERE id=?")
        .bind(id)
        .fetch_one(db)
        .await
        .unwrap();
    let mut doc: serde_json::Value = serde_json::from_str(&detail).unwrap();
    doc["source_identity"] = prior_volume(&f.source).into();
    let detail = doc.to_string();
    let key = format!(
        "download_file_rejected:{}",
        hex::encode(Sha256::digest(&detail))
    );
    sqlx::query("UPDATE library_activity SET operation_key=?,detail=? WHERE id=?")
        .bind(&key)
        .bind(&detail)
        .bind(id)
        .execute(db)
        .await
        .unwrap();
    sqlx::query("UPDATE retained_download_files SET library_identity=?")
        .bind(prior_volume(&f.library_file))
        .execute(db)
        .await
        .unwrap();
    let r = Rejection::parse(&key, &detail).unwrap();
    let installed = {
        let mut c = db.acquire().await.unwrap();
        replacement(&mut c, id, &r).await.unwrap()
    };
    let run = |enabled| verify_pair(db, id, &r, &installed, media, enabled);
    assert!(capture_source(db, id, &r).await.is_err());
    for (file, endpoint) in [(&f.source, None), (&f.library_file, Some(&installed))] {
        assert!(run(true).await.is_err());
        let binding = {
            let mut c = db.acquire().await.unwrap();
            binding(&mut c, id, &r, endpoint, false).await.unwrap()
        };
        sqlx::query(
            "INSERT INTO failed_source_fingerprints(rejection_id,binding,identity,stamp,digest)
             VALUES(?,?,?,'before',?)",
        )
        .bind(id)
        .bind(binding)
        .bind(prior_volume(file))
        .bind(Sha256::digest(fs::read(file).unwrap()).to_vec())
        .execute(db)
        .await
        .unwrap();
    }
    assert!(run(false).await.is_err());
    let (proof, src, lib, bound) = run(true).await.unwrap();
    assert_ne!(src, r.source_identity);
    assert_ne!(lib, installed.library_identity);
    proof.recheck().unwrap();
    let mut transitive = installed.clone();
    transitive.pair_stamp = Some("before the move".into());
    assert!(
        verify_pair(db, id, &r, &transitive, media, true)
            .await
            .is_err()
    );
    {
        let mut c = db.acquire().await.unwrap();
        claims(&mut c, &r, &src, &lib, &bound).await.unwrap();
        sqlx::query("UPDATE failed_source_checks SET status='interrupted' WHERE rejection_id=?")
            .bind(id)
            .execute(&mut *c)
            .await
            .unwrap();
        claims(&mut c, &r, &src, &lib, &bound).await.unwrap();
        assert!(binding(&mut c, id, &r, None, false).await.is_err());
        sqlx::query("UPDATE failed_source_checks SET status='waiting' WHERE rejection_id=?")
            .bind(id)
            .execute(&mut *c)
            .await
            .unwrap();
        sqlx::query("UPDATE retained_download_files SET source_identity=?")
            .bind(&src)
            .execute(&mut *c)
            .await
            .unwrap();
        assert!(claims(&mut c, &r, &src, &lib, &bound).await.is_err());
        sqlx::query("UPDATE retained_download_files SET source_identity='other original'")
            .execute(&mut *c)
            .await
            .unwrap();
    }
    // Changing an import receipt invalidates the association even when
    // both files still match their hashes.
    sqlx::query("UPDATE library_activity SET detail=json_set(detail,'$.release','changed') WHERE action='Imported'")
        .execute(db).await.unwrap();
    assert!(run(true).await.is_err());
    {
        let mut c = db.acquire().await.unwrap();
        assert!(claims(&mut c, &r, &src, &lib, &bound).await.is_err());
    }
    sqlx::query("UPDATE library_activity SET detail=json_remove(detail,'$.release') WHERE action='Imported'")
        .execute(db).await.unwrap();
    assert!(run(true).await.is_ok());

    // Preserved timestamps and file sizes cannot substitute for the bytes.
    for file in [&f.source, &f.library_file] {
        let mtime = file.metadata().unwrap().modified().unwrap();
        let data = fs::read(file).unwrap();
        let mut bad = data.clone();
        bad[0] ^= 1;
        fs::write(file, bad).unwrap();
        fs::File::open(file).unwrap().set_modified(mtime).unwrap();
        assert!(run(true).await.is_err());
        fs::write(file, &data).unwrap();
        fs::File::open(file).unwrap().set_modified(mtime).unwrap();
        assert!(run(true).await.is_ok());
        fs::File::open(file)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        assert!(run(true).await.is_err());
        fs::File::open(file).unwrap().set_modified(mtime).unwrap();
    }
    assert!(proof.recheck().is_err());
}
