use super::*;
use serde_json::json;

fn metadata() -> Value {
    let a = json!({"index":1,"codec_type":"audio","codec_name":"aac","channels":2,
        "sample_rate":"48000","disposition":{"default":1},"tags":{"language":"jpn"}});
    let s = json!({"index":2,"codec_type":"subtitle","codec_name":"ass",
        "disposition":{"forced":0},"tags":{"language":"eng","title":"Dialogue"},
        "extradata_size":200,"extradata_hash":format!("SHA256:{}", "a".repeat(64))});
    let font = json!({"index":3,"codec_type":"attachment","codec_name":"ttf",
        "tags":{"mimetype":"application/x-truetype-font","filename":"Dialogue.ttf"},
        "extradata_size":15000,"extradata_hash":format!("SHA256:{}", "b".repeat(64))});
    json!({"format":{"format_name":"matroska,webm","duration":"1440.120"},
        "chapters":[{"start_time":"0","end_time":"1440","tags":{"title":"Episode"}}],
        "streams":[{"index":0,"codec_name":"h264","codec_type":"video","width":1920,"height":1080,
                    "pix_fmt":"yuv420p10le","avg_frame_rate":"24000/1001","disposition":{"attached_pic":0}},a,s,font]})
}

#[test]
fn rejects_losses_in_video_chapters_and_attachments() {
    let old = inventory(&metadata()).unwrap();
    for (field, value) in [
        ("height", json!(720)),
        ("pix_fmt", json!("yuv420p")),
        ("color_transfer", json!("smpte2084")),
        ("avg_frame_rate", json!("24/1")),
    ] {
        let mut d = metadata();
        d["streams"][0][field] = value;
        assert!(
            inventory(&d).and_then(|i| old.compare_shape(&i)).is_err(),
            "{field}"
        );
    }
    for (path, value) in [
        ("/chapters/0/end_time", json!("1435")),
        ("/chapters/0/tags/title", json!("Other")),
        ("/format/duration", json!("1436.0")),
        (
            "/streams/3/extradata_hash",
            json!(format!("SHA256:{}", "c".repeat(64))),
        ),
        ("/streams/3/extradata_size", json!(0)),
        ("/streams/3/tags/filename", json!("Other.ttf")),
    ] {
        let mut d = metadata();
        *d.pointer_mut(path).unwrap() = value;
        assert!(
            inventory(&d).and_then(|i| old.compare_shape(&i)).is_err(),
            "{path}"
        );
    }
    let mut matched = metadata();
    matched["streams"][0]["codec_name"] = json!("hevc");
    matched["streams"][3]["tags"]["mimetype"] = json!("font/ttf");
    matched["streams"][3]
        .as_object_mut()
        .unwrap()
        .remove("codec_name");
    old.compare_shape(&inventory(&matched).unwrap()).unwrap();
}

#[test]
fn retains_every_track_by_role_count_and_digest_even_after_reordering() {
    let d = metadata();
    let mut n = d.clone();
    n["streams"].as_array_mut().unwrap().swap(1, 2);
    let old = inventory(&d).unwrap();
    let new = inventory(&n).unwrap();
    let hashes = ["original-a".into(), "original-b".into()];
    match_tracks(
        &old.tracks,
        &new.tracks,
        Some((&hashes, &["original-b".into(), "original-a".into()])),
    )
    .unwrap();
    assert!(match_tracks(&old.tracks, &new.tracks, Some((&hashes, &hashes))).is_err());
    for (tag, val) in [("language", "fra"), ("title", "Signs")] {
        n["streams"][1]["tags"][tag] = json!(val);
        assert!(match_tracks(&old.tracks, &inventory(&n).unwrap().tracks, None).is_err());
        n["streams"][1] = d["streams"][2].clone();
    }
    let mut dup = d.clone();
    let mut again = d["streams"][2].clone();
    again["index"] = json!(4);
    dup["streams"].as_array_mut().unwrap().push(again);
    assert!(match_tracks(&inventory(&dup).unwrap().tracks, &old.tracks, None).is_err());
}

#[tokio::test]
async fn packet_proof_binds_timing_and_requires_a_complete_usable_track() {
    let hash = "a".repeat(64);
    let row = format!("0, 100, 100, 40, 100, {hash}\n");
    let full = format!("#tb 0: 1/1000\n{row}");
    let expected = read_hashes(full.as_bytes(), 1).await.unwrap();
    for changed in [
        full.replace("1/1000", "1/48000"),
        full.replace("100, 100", "120, 120"),
        full.replace(&hash, &"b".repeat(64)),
    ] {
        assert_ne!(expected, read_hashes(changed.as_bytes(), 1).await.unwrap());
    }
    for bad in [
        row,
        "#tb 0: 1/1000\n".into(),
        full.replace(&hash, "bad"),
        full.trim_end().into(),
        format!("#tb 0: 1/1000\n0, 0, 0, 0, 0, {hash}\n"),
        "0".repeat(4200),
    ] {
        assert!(read_hashes(bad.as_bytes(), 1).await.is_err());
    }
}

#[tokio::test]
async fn actual_remux_keeps_all_streams_but_missing_optional_subtitle_holds() {
    if !fixture::tools_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("source.mkv");
    let dst = dir.path().join("retained.mkv");
    let without = dir.path().join("without.mkv");
    fixture::original(dir.path(), &src);
    fixture::transcode(&src, &dst, true);
    verify(&src, &dst).await.unwrap();
    // FFmpeg can exit successfully with no frame after an empty seek.
    assert!(decode_frame(&dst, 10.0).await.is_err());
    fixture::transcode(&src, &without, false);
    assert!(
        verify(&src, &without)
            .await
            .unwrap_err()
            .contains("deu subtitle")
    );
}
