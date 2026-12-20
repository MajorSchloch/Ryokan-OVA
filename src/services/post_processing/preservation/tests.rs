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
fn different_encode_only_allows_cover_art_after_the_retained_video() {
    let mut doc = metadata();
    let art = json!({"index":4,"codec_type":"video","codec_name":"mjpeg","disposition":{"attached_pic":1}});
    doc["streams"].as_array_mut().unwrap().push(art);
    assert!(inventory(&doc).is_err());
    assert!(stream_inventory(&doc, true).is_ok());
    doc["streams"][4]["codec_name"] = json!("hevc");
    assert!(stream_inventory(&doc, true).is_err());
    doc["streams"][4]["codec_name"] = json!("png");
    doc["streams"][4]["disposition"]["attached_pic"] = json!(0);
    assert!(stream_inventory(&doc, true).is_err());
    doc["streams"][4]["disposition"]["attached_pic"] = json!(1);
    doc["streams"].as_array_mut().unwrap().swap(0, 4);
    assert!(stream_inventory(&doc, true).is_err());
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
        old[0].matches(&new[0], mapped, Some(48000))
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

// Move one two-tick correction from the first to the last step of a
// group. Both timelines still have the same encoded packets and anchors.
fn lc_timing(rate: i64) -> (Vec<i64>, Vec<i64>) {
    let source: Vec<_> = (0_i64..800)
        .map(|i| {
            let group_end = (i + 7) / 8 * 8;
            group_end * 1_024_000 / rate - (group_end - i) * (1_024_000 / rate) - 100
        })
        .collect();
    let mut output = source.clone();
    let start = if rate == 44100 { 9 } else { 25 };
    for pts in &mut output[start..start + 7] {
        *pts -= 2;
    }
    (source, output)
}

fn lc_frames(pts: &[i64], rate: i64) -> String {
    use std::fmt::Write;
    let mut frames = String::from("#tb 0: 1/1000\n");
    for (i, ts) in pts.iter().enumerate() {
        writeln!(frames, "0, {ts}, {ts}, {}, 320, {i:064x}", 1_024_000 / rate).unwrap();
    }
    frames
}

#[tokio::test]
async fn regrouping_requires_a_selected_lc_track_and_both_decoder_configs() {
    for rate in [44100, 48000] {
        let (source, output) = lc_timing(rate);
        let mut doc = metadata();
        let audio = &mut doc["streams"][1];
        audio["sample_rate"] = json!(rate.to_string());
        audio["profile"] = json!("LC");
        audio["extradata_size"] = json!(2);
        audio["extradata_hash"] = json!(format!("SHA256:{}", "a".repeat(64)));
        let old = read_hashes(lc_frames(&source, rate).as_bytes(), &[true])
            .await
            .unwrap();
        let new = read_hashes(lc_frames(&output, rate).as_bytes(), &[true])
            .await
            .unwrap();
        let check = |a: &Value, b: &Value, selected| {
            let x = inventory(a).unwrap();
            let y = inventory(b).unwrap();
            match_tracks(
                &x.tracks[..1],
                &y.tracks[..1],
                Some((&old, &new)),
                &release_policy(),
                selected,
            )
            .is_ok()
        };
        let keep = BTreeSet::from([1]);
        assert!(check(&doc, &doc, Some(&keep)));
        assert!(!check(&doc, &doc, None));
        // Probe output for stereo AAC-LC generated as ADTS and remuxed
        // into Matroska. The packaged probe can omit both optional fields.
        let mut bare = doc.clone();
        let audio = bare["streams"][1].as_object_mut().unwrap();
        audio.remove("profile");
        audio.remove("channel_layout");
        audio.insert(
            "extradata_hash".into(),
            json!(if rate == 44100 {
                "SHA256:ba3d722a88cacce18f22962612eda4d50e7a61cd9b7db60694043efed2a61448"
            } else {
                "SHA256:b65f22439176f7827a0d82a66b34477888f0287450985d8e3dc836d7e32ce79b"
            }),
        );
        assert!(check(&bare, &bare, Some(&keep)));
        assert!(!check(&bare, &bare, None));
        let mut labelled = bare.clone();
        labelled["streams"][1]["profile"] = json!("LC");
        assert!(check(&bare, &labelled, Some(&keep)));
        for (field, value) in [
            ("profile", json!("HE-AAC")),
            ("profile", Value::Null),
            (
                "sample_rate",
                json!(if rate == 44100 { "48000" } else { "44100" }),
            ),
            ("channels", json!(1)),
            ("channel_layout", json!("mono")),
            ("codec_name", json!("ac3")),
            ("extradata_size", json!(5)),
            (
                "extradata_hash",
                json!(format!("SHA256:{}", "a".repeat(64))),
            ),
        ] {
            let mut wrong = bare.clone();
            wrong["streams"][1][field] = value;
            assert!(!check(&wrong, &wrong, Some(&keep)), "{field}");
            assert!(!check(&bare, &wrong, Some(&keep)), "{field}");
        }
        let other = BTreeSet::from([2]);
        assert!(!check(&doc, &doc, Some(&other)));
        for (field, value) in [
            ("profile", json!("HE-AAC")),
            ("profile", Value::Null),
            ("sample_rate", json!("32000")),
            ("codec_name", json!("ac3")),
            ("extradata_size", json!(5)),
        ] {
            let mut changed = doc.clone();
            changed["streams"][1][field] = value;
            assert!(!check(&changed, &changed, Some(&keep)), "{field}");
            assert!(!check(&doc, &changed, Some(&keep)), "{field}");
            assert!(!check(&changed, &doc, Some(&keep)), "{field}");
        }
        let mut changed = doc.clone();
        let a = changed["streams"][1].as_object_mut().unwrap();
        a.remove("extradata_hash");
        a.remove("extradata_size");
        assert!(!check(&changed, &changed, Some(&keep)));
        changed["streams"][1]["extradata_size"] = json!(2);
        changed["streams"][1]["extradata_hash"] = json!(format!("SHA256:{}", "b".repeat(64)));
        assert!(!check(&doc, &changed, Some(&keep)));
    }
}

#[tokio::test]
async fn regrouping_rejects_drift_gaps_changed_packets_and_sustained_offsets() {
    let (source, output) = lc_timing(44100);
    let frames = |pts: &[i64]| lc_frames(pts, 44100);
    let original = frames(&source);
    let remux = frames(&output);
    let compare = |a: String, b: String| async move {
        let old = read_hashes(a.as_bytes(), &[true]).await.unwrap();
        let new = read_hashes(b.as_bytes(), &[true]).await.unwrap();
        old[0].matches(&new[0], true, Some(44100))
    };
    assert!(compare(original.clone(), remux.clone()).await);
    assert!(!compare(remux.clone(), original.clone()).await);
    let payload = format!("{:064x}", 12);
    for changed in [
        remux.replace(&payload, &"a".repeat(64)),
        remux.replace(&payload, &format!("{payload}, S=1, 16, {}", "d".repeat(64))),
        remux.replace("1/1000", "1/48000"),
        remux.replacen(", 23, 320,", ", 24, 320,", 3),
        frames(&output[..output.len() - 1]),
    ] {
        assert!(!compare(original.clone(), changed).await);
    }
    for i in [0, 10, 16, 799] {
        let mut changed = output.clone();
        changed[i] -= 1;
        assert!(!compare(original.clone(), frames(&changed)).await);
    }
    // Eight shifted packets would still be exactly 1% here.
    let mut eight = output.clone();
    eight[16] -= 2;
    assert!(!compare(original.clone(), frames(&eight)).await);
    // Seven shifts in 700 are allowed, seven in 699 are too frequent.
    assert!(compare(frames(&source[..700]), frames(&output[..700])).await);
    assert!(!compare(frames(&source[..699]), frames(&output[..699])).await);
    let mut drift = source.clone();
    let mut shifted = output.clone();
    for series in [&mut drift, &mut shifted] {
        for (i, time) in series.iter_mut().enumerate().skip(100) {
            *time += (i / 100) as i64;
        }
    }
    assert!(!compare(frames(&drift), frames(&shifted)).await);
    let (mut drift, mut shifted) = (source.clone(), output.clone());
    for series in [&mut drift, &mut shifted] {
        series[40] += 5;
    }
    assert!(!compare(frames(&drift), frames(&shifted)).await);
}

#[test]
fn target_header_exceptions_are_narrow_and_cannot_hide_other_video_changes() {
    let policy = release_policy();
    let map = BTreeSet::from([0, 1, 2, 3]);
    let mut before = metadata();
    before["streams"][0]["field_order"] = json!("progressive");
    before["streams"][0]["avg_frame_rate"] = json!("18965/791");
    let new = metadata();
    let compare = |doc: &Value| -> Result<Vec<&'static str>, String> {
        let mut old = inventory(&before)?;
        let replacement = inventory(doc)?;
        let (changes, _) = target::prepare(&mut old, &replacement, &policy, &map)?;
        old.compare_shape(&replacement)?;
        Ok(changes)
    };
    assert_eq!(
        compare(&new).unwrap(),
        ["omitted progressive flag", "rounded frame rate"]
    );
    for (field, val) in [
        ("width", json!(1280)),
        ("pix_fmt", json!("yuv420p")),
        ("field_order", json!("tt")),
        ("color_range", json!("pc")),
        ("color_primaries", json!("bt709")),
        ("color_transfer", json!("smpte2084")),
        ("avg_frame_rate", json!("24/1")),
        ("avg_frame_rate", json!("1/0")),
        ("start_time", json!("3.2")),
    ] {
        let mut broken = new.clone();
        broken["streams"][0][field] = val;
        assert!(compare(&broken).is_err(), "{field}");
    }
    let mut cut = new;
    cut["chapters"][0]["end_time"] = json!("10");
    assert!(compare(&cut).is_err());
}

#[test]
fn only_a_unique_mapped_required_subtitle_can_become_the_default() {
    let mut before = metadata();
    before["streams"][2]["disposition"]["default"] = json!(0);
    let mut after = before.clone();
    after["streams"][2]["disposition"]["default"] = json!(1);
    let map = BTreeSet::from([0, 1, 2, 3]);
    let policy = release_policy();
    let accepted = |a: &Value, b: &Value, selected: &BTreeSet<u64>, cfg: &Policy| {
        let mut old = inventory(a).unwrap();
        let new = inventory(b).unwrap();
        !target::prepare(&mut old, &new, cfg, selected)
            .unwrap()
            .0
            .is_empty()
    };
    assert!(accepted(&before, &after, &map, &policy));
    assert!(!accepted(
        &before,
        &after,
        &BTreeSet::from([0, 1, 3]),
        &policy
    ));
    let mut other = policy.clone();
    other.required_languages = vec!["de".to_string()];
    assert!(!accepted(&before, &after, &map, &other));
    for (where_, val) in [
        ("/disposition/forced", json!(1)),
        ("/tags/title", json!("Signs")),
        ("/tags/language", json!("und")),
        (
            "/extradata_hash",
            json!(format!("SHA256:{}", "d".repeat(64))),
        ),
    ] {
        let mut broken = after.clone();
        *broken["streams"][2].pointer_mut(where_).unwrap() = val;
        assert!(!accepted(&before, &broken, &map, &policy));
    }
    let duplicate = |value: &Value| {
        let mut d = value.clone();
        let mut s = d["streams"][2].clone();
        s["index"] = json!(4);
        d["streams"].as_array_mut().unwrap().push(s);
        d
    };
    assert!(!accepted(&duplicate(&before), &after, &map, &policy));
    assert!(!accepted(&before, &duplicate(&after), &map, &policy));
    let mut old = inventory(&before).unwrap();
    let new = inventory(&after).unwrap();
    assert!(match_tracks(&old.tracks, &new.tracks, None, &policy, Some(&map)).is_err());
    target::prepare(&mut old, &new, &policy, &map).unwrap();
    let a = [PacketProof::from("audio"), PacketProof::from("caption")];
    let b = [PacketProof::from("audio"), PacketProof::from("different")];
    assert!(
        match_tracks(
            &old.tracks,
            &new.tracks,
            Some((&a, &b)),
            &policy,
            Some(&map)
        )
        .is_err()
    );
}

#[test]
fn language_alternatives_cannot_hide_a_promoted_signs_or_forced_track() {
    let mut policy = release_policy();
    policy.language_match = "any".into();
    policy.required_languages.push("de".into());
    let id = FileIdentity {
        size: 1024,
        mtime_ns: "100".into(),
        device: None,
        inode: None,
    };
    for (title, forced, ok) in [
        ("Dialogue", 0, true),
        ("Signs & Songs", 0, false),
        ("Dialogue", 1, false),
    ] {
        let mut d = metadata();
        let mut german = d["streams"][2].clone();
        german["tags"]["language"] = json!("deu");
        german["index"] = json!(4);
        d["streams"].as_array_mut().unwrap().push(german);
        d["streams"][2]["tags"]["title"] = json!(title);
        d["streams"][2]["disposition"] = json!({"default":1,"forced":forced});
        let info = crate::services::media_info::parse_probe_json(&d.to_string(), id.clone(), false)
            .unwrap();
        assert!(policy.status(&info).target_met);
        assert_eq!(target::check_target(&info, &policy, Some(2)).is_ok(), ok);
        assert!(target::check_target(&info, &policy, Some(4)).is_err());
    }
}

#[tokio::test]
async fn recurring_rounding_needs_exact_selected_stereo_lc_and_matching_payloads() {
    use sha2::{Digest, Sha256};
    for (rate, asc) in [(44100, [0x12_u8, 0x10]), (48000, [0x11, 0x90])] {
        let clock: Vec<i64> = (0..801)
            .map(|i| (i * 1_024_000 + rate / 2) / rate)
            .collect();
        let grouped: Vec<i64> = (0..801_usize)
            .map(|i| clock[i / 8 * 8] + (i % 8) as i64 * (1_024_000 / rate))
            .collect();
        let mut doc = metadata();
        let audio = &mut doc["streams"][1];
        audio["sample_rate"] = json!(rate.to_string());
        audio["profile"] = json!("LC");
        audio["extradata_size"] = json!(2);
        audio["extradata_hash"] = json!(format!("SHA256:{}", hex::encode(Sha256::digest(asc))));
        let original = read_hashes(lc_frames(&clock, rate).as_bytes(), &[true])
            .await
            .unwrap();
        let output = read_hashes(lc_frames(&grouped, rate).as_bytes(), &[true])
            .await
            .unwrap();
        let policy = release_policy();
        let keep = BTreeSet::from([1]);
        let check = |doc: &Value, mapped: bool, extra: bool, b: &[PacketProof]| {
            let inventory = inventory(doc).unwrap();
            let tracks = &inventory.tracks[..1];
            match_tracks_inner(
                tracks,
                tracks,
                Some((&original, b)),
                &policy,
                mapped.then_some(&keep),
                extra,
            )
            .is_ok()
        };
        assert!(!check(&doc, true, false, &output));
        assert!(!check(&doc, false, true, &output));
        assert!(check(&doc, true, true, &output));
        let bad_hash =
            lc_frames(&grouped, rate).replacen(&format!("{:064x}", 5), &"a".repeat(64), 1);
        let altered = read_hashes(bad_hash.as_bytes(), &[true]).await.unwrap();
        assert!(!check(&doc, true, true, &altered));
        let mut sustained = grouped.clone();
        // Some rounded starts coincide. Extend until eight consecutive
        // packets have lost their common anchor.
        for i in 8..=10 {
            sustained[i] = sustained[i - 1] + 1_024_000 / rate;
        }
        for data in [
            sustained,
            grouped[..800].to_vec(),
            grouped.iter().map(|t| t + 1).collect(),
        ] {
            let unsafe_times = read_hashes(lc_frames(&data, rate).as_bytes(), &[true])
                .await
                .unwrap();
            assert!(!check(&doc, true, true, &unsafe_times));
        }
        let mut shifted = clock.clone();
        for p in &mut shifted[100..400] {
            *p += 4;
        }
        let shifted = read_hashes(lc_frames(&shifted, rate).as_bytes(), &[true])
            .await
            .unwrap();
        assert!(!shifted[0].matches_clock(&shifted[0], rate as u32));
        doc["streams"][1]["extradata_hash"] = json!(format!("SHA256:{}", "b".repeat(64)));
        assert!(!check(&doc, true, true, &output));
    }
}
