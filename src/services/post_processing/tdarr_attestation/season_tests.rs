use super::{fixtures::*, *};
use serde_json::json;

#[tokio::test]
async fn season_repair_requires_two_independently_reproduced_scanner_times() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let library = Path::new(LIB);
    let (old, mut new) = (identity(11, 1000), identity(12, 900));
    new.mtime_ns = "1698747226218667650".into();
    let key = old.cache_key();
    let path = write_mapped_test_job(&base, library, &old, &new, &[0, 1, 2]).await;
    let report = base.join("JobReports").join(FP).join(REPORT);
    let log = std::fs::read_to_string(&report).unwrap().replace(
        "1698747226218.6677",
        "1698747226218.6677,\"ctimeMs\":1698747230014.6921",
    );
    std::fs::write(&report, &log).unwrap();
    let mut db = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path))
        .await
        .unwrap();
    let original = read_file(&mut db, LIB).await.unwrap();
    let replaced = original.replace(
        "1698747226218.6677",
        "1698747226218.6675,\"ctimeMs\":1698747230014.692",
    );
    assert_ne!(original, replaced);
    let repair = || verify_season(&path, library, &key, &new, 99);
    for invalid in [
        replaced.replace(".6675", ".668"),
        replaced.replace(".692", ".6921"),
        replaced.replace("ctimeMs", "missing"),
        replaced.replace("\"ino\":12", "\"ino\":13"),
    ] {
        assert_ne!(invalid, replaced);
        sqlx::query("UPDATE filejsondb SET json_data=?")
            .bind(invalid)
            .execute(&mut db)
            .await
            .unwrap();
        assert!(repair().await.is_err());
    }
    sqlx::query("UPDATE filejsondb SET json_data=?")
        .bind(&replaced)
        .execute(&mut db)
        .await
        .unwrap();
    repair().await.unwrap();
    assert!(verify(&path, library, &key, &new).await.is_err());
    assert!(
        verify_intermediate(&path, library, &key, &new, 99)
            .await
            .is_err()
    );
    assert!(
        verify_season(&path, library, &key, &new, 101)
            .await
            .is_err()
    );
    std::fs::write(&report, log.replace(".6677", ".6675")).unwrap();
    assert!(
        repair().await.is_err(),
        "worker must agree with the filesystem"
    );
}

#[tokio::test]
async fn season_repair_needs_a_complete_route_and_verified_commit() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let library = Path::new(LIB);
    let (old, new) = (identity(11, 1000), identity(12, 900));
    let key = old.cache_key();
    let path = write_test_job(&base, library, &old, &new).await;
    let file = base.join("JobReports").join(FP).join(REPORT);
    let repair = || verify_season(&path, library, &key, &new, 99);
    assert!(
        repair().await.is_err(),
        "two snapshots alone do not prove the transformation"
    );
    let full = mapped_report(library, &old, &new, &[0, 1, 2]);
    // Worker variants may skip a redundant pre-replace scan.
    let mut lines: Vec<_> = full.lines().collect();
    lines.remove(lines.iter().position(|l| l.contains("::replace ")).unwrap() + 1);
    let short = lines.join("\n");
    std::fs::write(&file, &short).unwrap();
    repair().await.unwrap();
    assert_eq!(verify(&path, library, &key, &new).await.unwrap(), None);
    for changed in [
        short.replace("::health ", "::unknown "),
        short.replace("exited with code: 0", "exited with code: 1"),
        short.replace("cleaned / original-video", "cleaned and reduced"),
        short.replace("File has changed, replacing original file", ""),
        // The intermediate scans agree, yet the published size differs.
        short.replacen("\"size\":900", "\"size\":901", 6),
    ] {
        assert_ne!(changed, short);
        std::fs::write(&file, changed).unwrap();
        assert!(repair().await.is_err());
    }
}

// A video-only encode followed by an explicit mux from the same input.
fn reduction(old: &FileIdentity, new: &FileIdentity) -> String {
    let video = "/temp/tdarr-workDir2-job7/v/video.mkv";
    let dest = "/temp/tdarr-workDir2-job7/m/mux.mkv";
    let library = Path::new(LIB);
    let state = json!({"source":LIB,"baseline":LIB,"stat":snapshot(library,old)["statSync"],"cleanup":false,"expected":[["audio","aac","jpn",2]]});
    let args = [
        "-hide_banner",
        "-nostdin",
        "-n",
        "-i",
        video,
        "-i",
        LIB,
        "-map",
        "0:v:0",
        "-map",
        "1:a?",
        "-map",
        "1:s?",
        "-map",
        "1:t?",
        "-map_metadata",
        "1",
        "-map_chapters",
        "1",
        "-c",
        "copy",
        dest,
    ];
    let mut events = vec![format!(
        "fileVersionOriginalLogJSONString:{}",
        json!({"sourceFile":snapshot(library,old)})
    )];
    let mut path = LIB;
    for stage in [
        "plan",
        "decision",
        "encode",
        "prepare-reduced",
        "mux-reduced",
        "choose-result",
        "finalize-mkv",
        "validate-final",
        "health",
        "commit",
        "replace",
    ] {
        events.push(format!("Found next plugin: Example::{stage} Run step"));
        let scan = |p: &str, id: &FileIdentity| {
            format!(
                "fileVfileVersionLogJSONString:{}",
                json!({"sourceFile":snapshot(Path::new(p),id)})
            )
        };
        if !matches!(stage, "plan" | "decision" | "replace") {
            events.push(scan(path, if path == LIB { old } else { new }));
        }
        match stage {
            "encode" => {
                events.push(format!("Running HandBrakeCLI -i {LIB} -o {video} -f av_mkv -e x265_10bit -q 20 --encoder-preset fast -X 1920 -Y 1080 --non-anamorphic --crop 0:0:0:0 --vfr --colorspace bt709 --no-hdr-dynamic-metadata --audio none --subtitle none"));
                events.push("CLI HandBrakeCLI exited with code: 0".into());
                path = video;
            }
            "mux-reduced" => {
                events.push(format!("Running tdarr-ffmpeg {}", args.join(" ")));
                events.push("CLI tdarr-ffmpeg exited with code: 0".into());
                path = dest;
            }
            "commit" => events.push(
                "Checks passed: replacing original once with cleaned and reduced MKV.".into(),
            ),
            "replace" => {
                events.push("File has changed, replacing original file".into());
                path = LIB;
            }
            _ => {}
        }
        events.push("Plugin run complete".into());
        let user = json!({"combinedState":state.to_string(),"combinedArgs":args.iter().map(|a|json!(a).to_string()).collect::<Vec<_>>().join(" "),"combinedOutput":dest});
        events.push(format!(
            "{{\"_id\":{},\"outputNumber\":{},\"variables\":{{\"user\":{user}}}}}",
            json!(path),
            if stage == "plan" { 2 } else { 1 }
        ));
        if stage == "replace" {
            events.push(scan(LIB, new));
        }
    }
    events
        .iter()
        .map(|event| format!("timestamp job7:Node[n]:Worker[w]:{event}\n"))
        .collect()
}

#[tokio::test]
async fn reduction_requires_untrimmed_video_and_tracks_from_the_import() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let library = Path::new(LIB);
    let (old, new) = (identity(11, 1000), identity(12, 900));
    let path = write_test_job(&base, library, &old, &new).await;
    let key = old.cache_key();
    let file = base.join("JobReports").join(FP).join(REPORT);
    let log = reduction(&old, &new);
    let repair = || verify_season(&path, library, &key, &new, 99);
    std::fs::write(&file, &log).unwrap();
    repair().await.unwrap();
    assert_eq!(verify(&path, library, &key, &new).await.unwrap(), None);
    for changed in [
        log.replace("1:a?", "0:a?"),
        log.replace("--vfr", "--start-at seconds:80 --vfr"),
        log.replace(
            "Running HandBrakeCLI -i ",
            "Running HandBrakeCLI -i /other.mkv -i ",
        ),
        log.replace(
            "CLI HandBrakeCLI exited with code: 0",
            "CLI HandBrakeCLI exited with code: 1",
        ),
        log.replace("::choose-result ", "::unexpected "),
        log.replace("::validate-final ", "::out-of-order "),
    ] {
        assert_ne!(changed, log);
        std::fs::write(&file, changed).unwrap();
        assert!(repair().await.is_err());
    }
}
