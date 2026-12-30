use super::*;
use crate::{
    handlers::{auth, edition_review},
    models::grabbed_torrents,
    services::edition_review::comparison_token,
    test_support::{in_memory_pool, logged_in_session, seed_grabbed_torrent, seed_series},
};
use axum::{Router, body::to_bytes, http::Request, middleware, routing::get};
use tower::ServiceExt;

fn generate(path: &Path, seconds: u32) {
    let captions = path.with_extension("txt");
    std::fs::write(
        &captions,
        "1\n00:00:00,000 --> 00:00:16,000\nFirst dialogue\n\n\
         2\n00:00:17,000 --> 00:00:21,000\nNext line\n\n\
         3\n00:00:31,940 --> 00:00:32,250\nBoundary\n\n\
         4\n00:00:34,500 --> 00:00:35,900\nLate dialogue\n",
    )
    .unwrap();
    let result = std::process::Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=1280x720:r=8",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=340",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880",
            "-f",
            "srt",
            "-i",
        ])
        .arg(&captions)
        .args([
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-map",
            "2:a",
            "-map",
            "3:s",
            "-metadata:s:a:0",
            "language=jpn",
            "-metadata:s:a:1",
            "language=eng",
            "-metadata:s:s:0",
            "language=eng",
            "-t",
            &seconds.to_string(),
            "-c:v",
            "libx264",
            "-threads",
            "1",
            "-preset",
            "ultrafast",
            "-c:a",
            "aac",
            "-c:s",
            "ass",
        ])
        .arg(path)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

async fn get_url(router: &Router, cookie: &str, path: &str) -> Response {
    router
        .clone()
        .oneshot(
            Request::get(path)
                .header("cookie", cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn caption_windows_respect_silence_container_time_and_format_restrictions() {
    if !std::process::Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|r| r.status.success())
    {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let video = base.join("Clip 'with spaces'.mkv");
    let text = base.join("captions.srt");
    std::fs::write(
        &text,
        "1\n00:00:02,000 --> 00:00:05,000\nHello\n\n2\n00:01:40,000 --> 00:01:44,000\nGoodbye\n",
    )
    .unwrap();
    let result = std::process::Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=s=64x64:r=2:d=120",
            "-f",
            "srt",
            "-i",
        ])
        .arg(&text)
        .args([
            "-map",
            "0:v",
            "-map",
            "1:s",
            "-c:v",
            "libx264",
            "-threads",
            "1",
            "-g",
            "4",
            "-c:s",
            "ass",
            "-output_ts_offset",
            "5",
        ])
        .arg(&video)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );

    async fn extract(video: &Path, at: f64) -> std::process::Output {
        let temp = tempfile::tempdir().unwrap();
        caption_window(temp.path(), video, 5.0, at)
            .await
            .unwrap()
            .args(["-map", "0:1", "-c:s", "webvtt", "-f", "webvtt", "pipe:1"])
            .stdout(Stdio::piped())
            .output()
            .await
            .unwrap()
    }
    let silent = extract(&video, 42.0).await;
    assert!(silent.status.success());
    assert_eq!(String::from_utf8(silent.stdout).unwrap().trim(), "WEBVTT");
    let later = extract(&video, 101.0).await;
    assert!(later.status.success());
    let cues = String::from_utf8(later.stdout).unwrap();
    assert!(
        cues.contains("01:40.000 --> 01:44.000") && cues.contains("Goodbye"),
        "{cues}"
    );

    // Only the generated outer manifest can use the concat demuxer.
    let nested = base.join("nested.mkv");
    std::fs::rename(video, base.join("source.mkv")).unwrap();
    std::fs::write(&nested, "ffconcat version 1.0\nfile source.mkv\n").unwrap();
    assert!(!extract(&nested, 101.0).await.status.success());
}

#[tokio::test]
async fn authenticated_preview_tracks_timeline_and_stale_reviews() {
    if !["ffmpeg", "ffprobe"].iter().all(|tool| {
        std::process::Command::new(tool)
            .arg("-version")
            .output()
            .is_ok_and(|r| r.status.success())
    }) {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let media = base.join("library");
    let downloads = base.join("downloads");
    let current = media.join("Orbit/Orbit - E01.mkv");
    let source = downloads.join("Orbit - E01 [alternate cut].mkv");
    let sidecar = current.with_extension("de.srt");
    std::fs::create_dir_all(current.parent().unwrap()).unwrap();
    std::fs::create_dir(&downloads).unwrap();
    generate(&current, 36);
    generate(&source, 23);
    std::fs::write(&sidecar, "1\n00:00:00,000 --> 00:00:04,000\nGuten Morgen\n").unwrap();
    let db = in_memory_pool().await;
    config::save_config(
        &db,
        &config::Config {
            media_root: media.to_string_lossy().into(),
            media_requirements_enabled: true,
            minimum_resolution: "720p".into(),
            required_audio_languages: "ja".into(),
            required_subtitle_languages: "en".into(),
            minimum_subtitle_check: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let sid = seed_series(&db, 42, "Orbit").await;
    let current_identity = reviews::Review::file_identity(&current).await.unwrap().1;
    for (n, file) in [
        source.clone(),
        downloads.join("Orbit - E01 [second edition].mkv"),
    ]
    .iter()
    .enumerate()
    {
        if n > 0 {
            std::fs::copy(&source, file).unwrap();
        }
        let gid = seed_grabbed_torrent(&db, sid, &format!("test-{n}"), "Orbit", &[1]).await;
        grabbed_torrents::mark_failed(&db, gid).await.unwrap();
        let grab = grabbed_torrents::get_by_id(&db, gid)
            .await
            .unwrap()
            .unwrap();
        reviews::save(
            &db,
            &reviews::Review {
                id: 0,
                grab_id: gid,
                grabbed_at: grab.grabbed_at,
                series_id: sid,
                provider_id: 42,
                episode: 1,
                source_root: downloads.to_string_lossy().into(),
                source_path: file.to_string_lossy().into(),
                source_identity: reviews::Review::file_identity(file).await.unwrap().1,
                current_path: current.to_string_lossy().into(),
                current_identity: current_identity.clone(),
                reason: "The candidate is shorter than the current file.".into(),
            },
        )
        .await
        .unwrap();
    }
    let review = reviews::for_episode(&db, sid, 1)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let id = review.id;
    let (state, cookie) = logged_in_session(&db).await;
    let app = Router::new()
        .route(
            "/system/edition-review/{id}",
            get(edition_review::page).post(edition_review::decide),
        )
        .route(
            "/system/edition-review/{id}/preview/{part}/{sample}",
            get(preview),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_auth,
        ))
        .nest_service("/static", tower_http::services::ServeDir::new("static"))
        .with_state(state);
    let page = format!("/system/edition-review/{id}");
    let token = comparison_token(&review, &current_identity);
    let video = format!("{page}/preview/candidate/start?comparison={token}");
    let response = get_url(&app, &cookie, &page).await;
    let html = String::from_utf8(
        to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(
        html.contains("data-seek")
            && html.contains("Use this file")
            && html.contains("data-audio value=\"2\"")
    );
    assert!(!html.contains(media.to_str().unwrap()) && !html.contains(downloads.to_str().unwrap()));
    assert!(html.find("alternate cut").unwrap() < html.find("second edition").unwrap());
    assert_eq!(
        get_url(
            &app,
            &cookie,
            &format!("{page}/preview/current/start?comparison=wrong&at=3")
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    assert!(!get_url(&app, "", &video).await.status().is_success());
    if let Some(module) = std::env::var_os("RYOKAN_PLAYER_BROWSER") {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = app.clone();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let status = Command::new("node")
            .arg("tests/edition_review_browser.mjs")
            .arg(format!("http://{addr}{page}"))
            .env("RYOKAN_PLAYWRIGHT_MODULE", module)
            .env("RYOKAN_TEST_COOKIE", &cookie)
            .status()
            .await
            .unwrap();
        server.abort();
        assert!(status.success());
    }
    for (args, status) in [
        ("at=-1", StatusCode::RANGE_NOT_SATISFIABLE),
        ("at=NaN", StatusCode::RANGE_NOT_SATISFIABLE),
        ("at=38", StatusCode::RANGE_NOT_SATISFIABLE),
        ("at=0&seconds=999", StatusCode::BAD_REQUEST),
        ("at=0&audio=3", StatusCode::BAD_REQUEST),
        ("at=0&subtitle=1", StatusCode::BAD_REQUEST),
    ] {
        assert_eq!(
            get_url(&app, &cookie, &format!("{video}&{args}"))
                .await
                .status(),
            status
        );
    }
    let response = get_url(&app, &cookie, &format!("{video}&at=13.25&audio=2")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let bytes = to_bytes(response.into_body(), MAX_CLIP_BYTES as usize)
        .await
        .unwrap();
    assert_eq!(&bytes[4..8], b"ftyp");
    // Check what can actually be heard, not just which stream was requested.
    let clip = base.join("preview.mp4");
    std::fs::write(&clip, &bytes).unwrap();
    let pcm = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(&clip)
        .args([
            "-ss", "1", "-t", "1", "-vn", "-ac", "1", "-ar", "8000", "-f", "s16le", "-",
        ])
        .output()
        .await
        .unwrap();
    assert!(pcm.status.success());
    let samples: Vec<_> = pcm
        .stdout
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(i16::from_le_bytes)
        .collect();
    let hz = samples.windows(2).filter(|s| s[0] <= 0 && s[1] > 0).count();
    assert!(
        (870..=890).contains(&hz),
        "Expected second track (880 Hz), got {hz}"
    );
    let caption_url = format!("{page}/preview/current/captions?comparison={token}&subtitle=");
    for (args, status) in [
        ("3&at=-1", StatusCode::RANGE_NOT_SATISFIABLE),
        ("3&at=NaN", StatusCode::RANGE_NOT_SATISFIABLE),
        ("3&at=40", StatusCode::RANGE_NOT_SATISFIABLE),
        ("2&at=8", StatusCode::BAD_REQUEST),
    ] {
        assert_eq!(
            get_url(&app, &cookie, &format!("{caption_url}{args}"))
                .await
                .status(),
            status
        );
    }
    let response = get_url(&app, &cookie, &format!("{caption_url}3&at=0")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let text = to_bytes(response.into_body(), MAX_CLIP_BYTES as usize)
        .await
        .unwrap();
    let first = std::str::from_utf8(&text).unwrap();
    assert!(
        first.contains("First dialogue")
            && first.contains("Boundary")
            && !first.contains("Late dialogue"),
        "{first}"
    );
    let response = get_url(&app, &cookie, &format!("{caption_url}3&at=18.25")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = to_bytes(response.into_body(), MAX_CLIP_BYTES as usize)
        .await
        .unwrap();
    let later = std::str::from_utf8(&text).unwrap();
    // At 18.25 the cue that started at 17 is still on screen. Absolute
    // timestamps must agree even if the demuxer sought to an earlier keyframe.
    let next = |track: &str| {
        track
            .lines()
            .find(|line| line.starts_with("00:17."))
            .map(str::to_string)
    };
    assert!(
        later.contains("Late dialogue") && later.contains("Next line"),
        "{later}"
    );
    assert!(next(first).is_some());
    assert_eq!(next(first), next(later));
    let external = sidecar_id(&current, &sidecar).await.unwrap();
    for (track, line) in [("3", "Next line"), (&external[..], "Guten Morgen")] {
        let response = get_url(&app, &cookie, &format!("{caption_url}{track}")).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "text/vtt");
        let text = to_bytes(response.into_body(), MAX_CLIP_BYTES as usize)
            .await
            .unwrap();
        assert!(std::str::from_utf8(&text).unwrap().contains(line));
    }
    assert!(reviews::get_open(&db, id).await.unwrap().is_some());
    review.check_files().await.unwrap();
    std::fs::write(&sidecar, "1\n00:00:02,000 --> 00:00:05,000\nReplacement\n").unwrap();
    assert_eq!(
        get_url(&app, &cookie, &format!("{caption_url}{external}"))
            .await
            .status(),
        StatusCode::CONFLICT
    );
    std::fs::write(&review.source_path, b"different file").unwrap();
    assert_eq!(
        get_url(&app, &cookie, &format!("{caption_url}3&at=0"))
            .await
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        get_url(&app, &cookie, &format!("{video}&at=0"))
            .await
            .status(),
        StatusCode::CONFLICT
    );
    reviews::dismiss(&db, &review, false).await.unwrap();
    assert_eq!(
        get_url(&app, &cookie, &format!("{video}&at=0"))
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
}
