use super::*;
use serde_json::json;

fn release_policy() -> Policy {
    Policy::from_config(&crate::models::config::Config {
        media_requirements_enabled: true,
        required_audio_languages: "ja".into(),
        required_subtitle_languages: "en".into(),
        minimum_subtitle_check: true,
        ..Default::default()
    })
}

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
    let policy = release_policy();
    match_tracks(
        &old.tracks,
        &new.tracks,
        Some((&hashes, &["original-b".into(), "original-a".into()])),
        &policy,
        None,
    )
    .unwrap();
    assert!(
        match_tracks(
            &old.tracks,
            &new.tracks,
            Some((&hashes, &hashes)),
            &policy,
            None
        )
        .is_err()
    );
    for (tag, val) in [("language", "fra"), ("title", "Signs")] {
        n["streams"][1]["tags"][tag] = json!(val);
        assert!(
            match_tracks(
                &old.tracks,
                &inventory(&n).unwrap().tracks,
                None,
                &policy,
                None
            )
            .is_err()
        );
        n["streams"][1] = d["streams"][2].clone();
    }
    let mut dup = d.clone();
    let mut again = d["streams"][2].clone();
    again["index"] = json!(4);
    dup["streams"].as_array_mut().unwrap().push(again);
    assert!(
        match_tracks(
            &inventory(&dup).unwrap().tracks,
            &old.tracks,
            None,
            &policy,
            None
        )
        .is_err()
    );
}

#[tokio::test]
async fn packet_proof_binds_timing_and_requires_a_complete_usable_track() {
    let hash = "a".repeat(64);
    let row = format!("0, 100, 100, 40, 100, {hash}\n");
    let full = format!("#tb 0: 1/1000\n{row}");
    let expected = read_hashes(full.as_bytes(), &[false]).await.unwrap();
    for changed in [
        full.replace("1/1000", "1/48000"),
        full.replace("100, 100", "120, 120"),
        full.replace(&hash, &"b".repeat(64)),
    ] {
        assert_ne!(
            expected,
            read_hashes(changed.as_bytes(), &[false]).await.unwrap()
        );
    }
    for bad in [
        row,
        "#tb 0: 1/1000\n".into(),
        full.replace(&hash, "bad"),
        full.trim_end().into(),
        format!("#tb 0: 1/1000\n0, 0, 0, 0, 0, {hash}\n"),
        "0".repeat(4200),
    ] {
        assert!(read_hashes(bad.as_bytes(), &[false]).await.is_err());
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
    fixture::transcode(&src, &dst, &[]);
    let policy = release_policy();
    verify(&src, &dst, &policy, None).await.unwrap();
    let selected = BTreeSet::from([0, 1, 2, 3, 5]);
    fixture::transcode(&src, &without, &[2]);
    assert_eq!(
        verify(&src, &without, &policy, Some(&selected))
            .await
            .unwrap(),
        ["fra subtitle"]
    );
    assert!(verify(&src, &without, &policy, None).await.is_err());
    let selected_without_required = BTreeSet::from([0, 1, 3, 5]);
    fixture::transcode(&src, &without, &[0, 2]);
    assert!(
        verify(&src, &without, &policy, Some(&selected_without_required))
            .await
            .unwrap_err()
            .contains("eng subtitle")
    );
    // FFmpeg can exit successfully with no frame after an empty seek.
    assert!(decode_frame(&dst, 10.0).await.is_err());
    fixture::transcode(&src, &without, &[1]);
    assert!(
        verify(&src, &without, &policy, None)
            .await
            .unwrap_err()
            .contains("deu subtitle")
    );
}

#[test]
fn explicit_mapped_omissions_preserve_source_target_and_unknown_languages() {
    let old = inventory(&metadata()).unwrap();
    let mut output = metadata();
    output["streams"].as_array_mut().unwrap().remove(2);
    let no_sub = inventory(&output).unwrap();
    let selected = BTreeSet::from([0, 1, 3]);
    let policy = release_policy();
    let check = |language: &str, policy: &Policy, selection: Option<&BTreeSet<u64>>| {
        let mut d = metadata();
        d["streams"][2]["tags"]["language"] = json!(language);
        let source = inventory(&d).unwrap();
        match_tracks(&source.tracks, &no_sub.tracks, None, policy, selection)
    };
    assert!(check("eng", &policy, Some(&selected)).is_err());
    for unknown in ["und", "mul", "en/de", "zz", "eng-deu", "lat", "jp"] {
        assert!(check(unknown, &policy, Some(&selected)).is_err());
    }
    assert!(check("fra", &policy, None).is_err());
    assert_eq!(
        check("fra", &policy, Some(&selected)).unwrap(),
        ["fra subtitle"]
    );
    let mut invalid_policy = policy.clone();
    invalid_policy.minimum_subtitle_check = false;
    invalid_policy.target_subtitle_check = true;
    invalid_policy.required_languages = vec!["?legacy".into()];
    assert!(check("fra", &invalid_policy, Some(&selected)).is_err());
    invalid_policy.required_languages = vec!["en".into()];
    invalid_policy.language_match = "???".into();
    assert!(check("fra", &invalid_policy, Some(&selected)).is_err());
    invalid_policy.enabled = false;
    assert!(check("fra", &invalid_policy, Some(&selected)).is_err());
    let mut alternate = metadata();
    alternate["streams"][2]["tags"]["language"] = json!("es");
    assert!(
        match_tracks(
            &old.tracks,
            &inventory(&alternate).unwrap().tracks,
            None,
            &policy,
            Some(&selected)
        )
        .is_err()
    );
    let mut target = policy.clone();
    target.required_audio_languages.clear();
    target.target_audio_languages = vec!["ja".into(), "en".into()];
    assert!(!old.tracks[0].can_omit(&target, Some(&BTreeSet::from([0, 2, 3]))));
}

#[test]
fn a_mapped_language_alias_still_requires_matching_role_payload_and_timing() {
    let mut source = metadata();
    source["streams"][2]["tags"]["language"] = json!("fre");
    let mut output = source.clone();
    output["streams"][2]["tags"]["language"] = json!("fra");
    let selected = BTreeSet::from([0, 1, 3]); // the original also survived this step
    let old = inventory(&source).unwrap();
    let policy = release_policy();
    let hashes = ["a".into(), "b".into()];
    let test = |doc: &Value, out: &[PacketProof]| {
        match_tracks(
            &old.tracks,
            &inventory(doc).unwrap().tracks,
            Some((&hashes, out)),
            &policy,
            Some(&selected),
        )
    };
    assert!(test(&output, &hashes).unwrap().is_empty());
    assert!(test(&output, &["a".into(), "different".into()]).is_err());
    output["streams"][2]["disposition"]["forced"] = json!(1);
    assert!(test(&output, &hashes).is_err());
}

#[test]
fn removing_a_foreign_default_allows_one_promotion_and_an_added_audio_mix() {
    let mut d = metadata();
    d["streams"][2]["disposition"]["default"] = json!(0);
    let mut french = d["streams"][2].clone();
    french["index"] = json!(4);
    french["tags"]["language"] = json!("fra");
    french["disposition"]["default"] = json!(1);
    d["streams"].as_array_mut().unwrap().push(french);
    let old = inventory(&d).unwrap();
    let mut output = d.clone();
    output["streams"].as_array_mut().unwrap().pop();
    output["streams"][2]["disposition"]["default"] = json!(1);
    let mut stereo = output["streams"][1].clone();
    stereo["index"] = json!(4);
    stereo["disposition"]["default"] = json!(0);
    stereo["tags"]["title"] = json!("Stereo");
    output["streams"].as_array_mut().unwrap().push(stereo);
    let kept = BTreeSet::from([0, 1, 2, 3]);
    let policy = release_policy();
    let check = |doc: &Value| {
        match_tracks(
            &old.tracks,
            &inventory(doc).unwrap().tracks,
            None,
            &policy,
            Some(&kept),
        )
    };
    assert_eq!(check(&output).unwrap(), ["fra subtitle"]);
    output["streams"][2]["disposition"]["forced"] = json!(1);
    assert!(check(&output).is_err());
    output["streams"][2]["disposition"]["forced"] = json!(0);
    // A second new default or an ambiguous new subtitle cannot justify a change.
    let mut other = output["streams"][2].clone();
    other["index"] = json!(5);
    other["tags"]["language"] = json!("deu");
    output["streams"].as_array_mut().unwrap().push(other);
    assert!(check(&output).is_err());
}

#[tokio::test]
async fn only_mapped_millisecond_aac_tolerates_one_tick_per_matching_packet() {
    let hash = "a".repeat(64);
    let original = format!(
        "#tb 0: 1/1000\n0, 0, 0, 43, 320, {hash}\n0, 43, 43, 42, 320, {hash}\n0, 85, 85, 43, 320, {hash}\n"
    );
    let rounded = original
        .replace("0, 0, 0, 43", "0, 0, 0, 42")
        .replace("43, 43, 42", "42, 42, 43");
    let compare = |a: String, b: String, aac: bool, mapped: bool| async move {
        let old = read_hashes(a.as_bytes(), &[aac]).await.unwrap();
        let new = read_hashes(b.as_bytes(), &[aac]).await.unwrap();
        old[0].matches(&new[0], mapped)
    };
    assert!(compare(original.clone(), rounded.clone(), true, true).await);
    assert!(!compare(original.clone(), rounded.clone(), false, true).await);
    assert!(!compare(original.clone(), rounded.clone(), true, false).await);
    assert!(
        !compare(
            original.replace("1/1000", "1/48000"),
            rounded.replace("1/1000", "1/48000"),
            true,
            true
        )
        .await
    );
    for changed in [
        rounded.replace("0, 0, 0, 42", "0, 1, 1, 42"),
        rounded.replace("42, 42, 43", "41, 41, 43"),
        rounded.replace("42, 42, 43", "42, 42, 45"),
        rounded.replace("42, 42, 43", "42, 43, 43"),
        rounded.replace("85, 85, 43", "86, 86, 44"),
        rounded.replacen(&hash, &"c".repeat(64), 1),
        rounded.replacen(&hash, &format!("{hash}, S=1, 16, {}", "d".repeat(64)), 1),
        rounded.lines().take(3).collect::<Vec<_>>().join("\n") + "\n",
    ] {
        assert!(!compare(original.clone(), changed, true, true).await);
    }
}

#[test]
fn independent_video_requires_the_same_codec_and_initialization_bytes() {
    let mut m = metadata();
    m["streams"][0]["extradata_size"] = json!(32);
    m["streams"][0]["extradata_hash"] = json!(format!("SHA256:{}", "a".repeat(64)));
    let old = inventory(&m).unwrap();
    old.compare_video_codec(&inventory(&m).unwrap()).unwrap();
    for (field, new_value) in [
        ("codec_name", json!("hevc")),
        ("extradata_size", json!(33)),
        (
            "extradata_hash",
            json!(format!("SHA256:{}", "b".repeat(64))),
        ),
        ("extradata_hash", Value::Null),
    ] {
        let mut changed = m.clone();
        changed["streams"][0][field] = new_value;
        assert!(
            old.compare_video_codec(&inventory(&changed).unwrap())
                .is_err()
        );
    }
}

#[test]
fn historical_reports_changed_video_headers_without_relaxing_cleanup() {
    let mut doc = metadata();
    let new = inventory(&doc).unwrap();
    doc["streams"][0]["field_order"] = json!("progressive");
    let old = inventory(&doc).unwrap();
    assert!(old.compare_shape(&new).is_err());
    let mut holds = vec![];
    old.compare_historical(&new, &mut holds).unwrap();
    assert_eq!(holds, ["Video metadata differs (field order)"]);
    doc["chapters"] = json!([]);
    assert!(
        old.compare_historical(&inventory(&doc).unwrap(), &mut holds)
            .is_err()
    );
}
