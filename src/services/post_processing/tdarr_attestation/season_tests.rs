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
fn reduction(old: &FileIdentity, new: &FileIdentity, cleaned: bool) -> String {
    let video = "/temp/tdarr-workDir2-job7/v/video.mkv";
    let dest = "/temp/tdarr-workDir2-job7/m/mux.mkv";
    let library = Path::new(LIB);
    let (prefix, user, mut state) = if cleaned {
        cleanup_plan(library, old, &[0, 1, 2], true)
    } else {
        (
            String::new(),
            json!({"combinedOutput":LIB}),
            json!({"source":LIB,"baseline":LIB,"stat":snapshot(library,old)["statSync"],"cleanup":false,"expected":[["audio","aac","jpn",2]]}),
        )
    };
    let baseline = user["combinedOutput"].as_str().unwrap();
    let args = [
        "-hide_banner",
        "-nostdin",
        "-n",
        "-i",
        video,
        "-i",
        baseline,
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
    let mut events = Vec::new();
    if cleaned {
        state["baseline"] = baseline.into();
        state["baselineSize"] = new.size.into();
    } else {
        events.push(format!(
            "fileVersionOriginalLogJSONString:{}",
            json!({"sourceFile":snapshot(library,old)})
        ));
    }
    let mut path = baseline;
    for stage in [
        if cleaned { "after-cleanup" } else { "plan" },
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
        if !matches!(stage, "plan" | "replace") && (cleaned || stage != "decision") {
            if cleaned && matches!(stage, "after-cleanup" | "choose-result") {
                let mut before = identity(12, new.size - 40);
                before.mtime_ns = "1797038318758078415".into();
                events.push(scan(path, &before));
            } else {
                events.push(scan(path, if path == LIB { old } else { new }));
            }
        }
        if cleaned && matches!(stage, "after-cleanup" | "choose-result") {
            events.push("Chapter XML verified: 2 entries; timeline shift 0.000 ms relative to source video.".into());
        }
        match stage {
            "choose-result" if cleaned => state["reduced"] = true.into(),
            "encode" => {
                events.push(format!("Running HandBrakeCLI -i {baseline} -o {video} -f av_mkv -e x265_10bit -q 20 --encoder-preset fast -X 1920 -Y 1080 --non-anamorphic --crop 0:0:0:0 --vfr --colorspace bt709 --no-hdr-dynamic-metadata --audio none --subtitle none"));
                events.push("CLI HandBrakeCLI exited with code: 0".into());
                path = video;
            }
            "mux-reduced" => {
                events.push(format!("Running tdarr-ffmpeg {}", args.join(" ")));
                events.push("CLI tdarr-ffmpeg exited with code: 0".into());
                path = dest;
            }
            "finalize-mkv" if cleaned => {
                events.push("Remux input readers: video, audio, subtitles. Each selected track is included once; original track order retained.".into());
                events.push(r#"Remux content validation passed. NAL counts before/after: [{"0":550,"1":602,"39":4},{"0":550,"1":602,"39":1}]"#.into());
                path = "/temp/tdarr-workDir2-job7/combined-mkvtoolnix-test/mux.mkv";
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
        let mut user = if cleaned && matches!(stage, "after-cleanup" | "decision" | "encode") {
            user.clone()
        } else {
            json!({"combinedArgs":args.iter().map(|a|json!(a).to_string()).collect::<Vec<_>>().join(" "),"combinedOutput":dest})
        };
        user["combinedState"] = state.to_string().into();
        events.push(format!(
            "{{\"_id\":{},\"outputNumber\":{},\"variables\":{{\"user\":{user}}}}}",
            json!(path),
            if stage == "plan" { 2 } else { 1 }
        ));
        if stage == "replace" {
            events.push(scan(LIB, new));
        }
    }
    prefix
        + &events
            .iter()
            .map(|event| format!("timestamp job7:Node[n]:Worker[w]:{event}\n"))
            .collect::<String>()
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
    let log = reduction(&old, &new, false);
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

#[tokio::test]
async fn cleaned_encode_requires_one_continuous_job_and_cannot_authorize_deletion() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let library = Path::new(LIB);
    let (old, new) = (identity(11, 1000), identity(12, 900));
    let path = write_test_job(&base, library, &old, &new).await;
    let key = old.cache_key();
    let file = base.join("JobReports").join(FP).join(REPORT);
    let log = reduction(&old, &new, true);
    let repair = || verify_season(&path, library, &key, &new, 99);
    std::fs::write(&file, &log).unwrap();
    repair().await.unwrap();
    assert_eq!(verify(&path, library, &key, &new).await.unwrap(), None);

    let change = |stage: &str, from: &str, to: &str| {
        let (prefix, rest) = log.split_once(stage).unwrap();
        format!("{prefix}{stage}{}", rest.replacen(from, to, 1))
    };
    for changed in [
        change("::decision ", "\"ino\":12", "\"ino\":99"),
        change("::choose-result ", "\"size\":860", "\"size\":861"),
        change("::finalize-mkv ", "\"0\":550", "\"0\":549"),
        change(
            "::finalize-mkv ",
            "Remux content validation passed.",
            "No validation.",
        ),
        log.replace("combined-mkvtoolnix-test", "unrelated"),
        change(
            "::after-cleanup ",
            "Chapter XML verified: ",
            "Chapter XML verified: 2 entries; timeline shift 3.000 ms relative to source video.\ntimestamp job7:Node[n]:Worker[w]:Chapter XML verified: ",
        ),
        change(
            "::decision ",
            "Plugin run complete",
            "Running external-encoder\ntimestamp job7:Node[n]:Worker[w]:Plugin run complete",
        ),
        change("::choose-result ", "shift 0.000", "shift 7.000"),
        change("::after-cleanup ", "1797038318758", "1797038328758"),
        change("::finalize-mkv ", "\"ino\":12", "\"ino\":99"),
        change(
            "::after-cleanup ",
            "baselineSize\\\":900",
            "baselineSize\\\":901",
        ),
        change("::encode ", "-i /temp/", "-i /another/"),
        change(
            "::mux-reduced ",
            "-i /temp/tdarr-workDir2-job7/combined",
            "-i /temp/tdarr-workDir2-job8/combined",
        ),
        change("::choose-result ", "reduced\\\":true", "reduced\\\":false"),
        change("::decision ", "Example::encode ", "Other::encode "),
        log.replace("1:s?", "0:s?"),
        log.replace("--vfr", "--stop-at seconds:80 --vfr"),
        log.replace("cleaned and reduced", "cleaned / original-video"),
    ] {
        assert_ne!(changed, log);
        std::fs::write(&file, changed).unwrap();
        assert!(repair().await.is_err());
    }
    std::fs::write(&file, &log).unwrap();
    let mut db = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path))
        .await
        .unwrap();
    for (start, allowed) in [(99, false), (110, true), (111, false)] {
        sqlx::query("UPDATE jobsjsondb SET json_data=json_set(json_data,'$.start',?)")
            .bind(start)
            .execute(&mut db)
            .await
            .unwrap();
        assert_eq!(repair().await.is_ok(), allowed);
        assert!(verify(&path, library, &key, &new).await.is_err());
        assert!(
            verify_season(&path, library, &key, &new, 101)
                .await
                .is_err()
        );
    }
}

#[test]
fn matching_change_times_need_two_exact_live_conversions() {
    let worker: Stat =
        serde_json::from_value(json!({"dev":19,"ino":12,"size":900,"mtimeMs":1698747226218.6707}))
            .unwrap();
    let scanner: Stat =
        serde_json::from_value(json!({"dev":19,"ino":12,"size":900,"mtimeMs":1698747226218.671}))
            .unwrap();
    let record = json!({"statSync":{"ctimeMs":1698747230014.692}}).to_string();
    let output = format!("{{\"sourceFile\":{record}}}");
    let pair = |ns, file: &str| {
        publication::scanner_pair(
            &worker,
            &scanner,
            &output,
            file,
            &format!("v2:900:{ns}:Some(19):Some(12)"),
        )
    };
    assert!(pair(1698747226218670721u64, &record));
    assert!(!pair(1698747226218670700u64, &record));
    assert!(!pair(1698747226218670721u64, "{}"));
    assert!(!pair(
        1698747226218670721u64,
        &record.replace(".692", ".693")
    ));
}
