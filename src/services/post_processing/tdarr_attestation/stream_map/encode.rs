//! Prove the video-only encode and the subsequent mux use one verified input.
//! This may be the installed file or the checked output of track cleanup.

use super::{
    CleanupState, Path, Route, Selection, Stage, WorkerVersion, only, published, result_row, step,
};

fn scan(lines: &[&str]) -> Option<WorkerVersion> {
    let line = only(
        lines
            .iter()
            .filter_map(|s| s.strip_prefix("fileVfileVersionLogJSONString:")),
    )?;
    serde_json::from_str(line).ok()
}

fn ran(lines: &[&str], program: &str, args: &str) -> Option<()> {
    let index = |prefix: &str| {
        only(
            lines
                .iter()
                .enumerate()
                .filter(|(_, l)| l.starts_with(prefix)),
        )
        .map(|(i, _)| i)
    };
    let run = index("Running ")?;
    let exit = index("CLI ")?;
    let done = index("Plugin run complete")?;
    let result = index("{\"_id\":")?;
    (run < exit
        && exit < done
        && done < result
        && lines[run] == format!("Running {program} {args}")
        && lines[exit] == format!("CLI {program} exited with code: 0"))
    .then_some(())
}

fn in_job(file: &str, job: &str) -> Option<()> {
    let dir = Path::new(file).parent()?.parent()?;
    (dir.is_absolute()
        && dir.file_name()?.to_str()? == format!("tdarr-workDir2-{job}")
        && !Path::new(file)
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir)))
    .then_some(())
}

pub(super) fn verify(
    events: &[&str],
    job: &str,
    library: &str,
    footprint: &str,
    original: &str,
) -> Option<()> {
    let stages: Vec<_> = events
        .iter()
        .enumerate()
        .filter_map(|(i, s)| step(s).map(|name| (i, name)))
        .collect();
    let plan = only(
        stages
            .iter()
            .enumerate()
            .filter(|(_, (_, (_, id)))| *id == "plan"),
    )?
    .0;
    let stages = &stages[plan..];
    let [
        (p, (flow, "plan")),
        (d, (_, "decision")),
        (e, (_, "encode")),
        (r, (_, "prepare-reduced")),
        ..,
    ] = stages
    else {
        return None;
    };
    if stages.iter().any(|(_, (f, _))| f != flow) {
        return None;
    }
    let (source, raw) = early(&events[*p..*d], 2)?;
    let state: CleanupState = serde_json::from_str(&raw).ok()?;

    if source != library
        || state.source != library
        || state.baseline != library
        || state.cleanup
        || !state.stat.matches(original)
        || state.expected.is_empty()
        || early(&events[*d..*e], 1)? != (source, raw.clone())
        || !scan(&events[*e..*r])?
            .source_file
            .matches(library, footprint, original)
    {
        return None;
    }
    reduce(&stages[2..], events, job, footprint, &raw)
}

// Before mux preparation the worker has no combined command yet.
fn early(lines: &[&str], branch: u64) -> Option<(String, String)> {
    let row: serde_json::Value =
        serde_json::from_str(only(lines.iter().filter(|s| s.starts_with("{\"_id\":")))?).ok()?;
    if row["outputNumber"] != branch || !lines.contains(&"Plugin run complete") {
        return None;
    }
    Some((
        row["_id"].as_str()?.to_owned(),
        row["variables"]["user"]["combinedState"]
            .as_str()?
            .to_owned(),
    ))
}

fn reduce(
    stages: &[Stage<'_>],
    events: &[&str],
    job: &str,
    footprint: &str,
    raw: &str,
) -> Option<()> {
    let [
        (e, (_, "encode")),
        (r, (_, "prepare-reduced")),
        (m, (_, "mux-reduced")),
        (c, (_, "choose-result")),
        ..,
    ] = stages
    else {
        return None;
    };
    let encode = &events[*e..*r];
    let (video, task) = early(encode, 1)?;
    let state: CleanupState = serde_json::from_str(raw).ok()?;
    let baseline = state.baseline.as_str();
    if task != raw || video == baseline {
        return None;
    }
    in_job(&video, job)?;
    // Only the untrimmed, single-input video profile is understood here.
    ran(
        encode,
        "HandBrakeCLI",
        &format!(
            "-i {baseline} -o {video} -f av_mkv -e x265_10bit -q 20 --encoder-preset fast -X 1920 -Y 1080 --non-anamorphic --crop 0:0:0:0 --vfr --colorspace bt709 --no-hdr-dynamic-metadata --audio none --subtitle none"
        ),
    )?;
    let prepare = &events[*r..*m];
    let mux = &events[*m..*c];
    let prepared = result_row(prepare)?;
    let selection = &prepared.variables.user;
    let dest = &selection.combined_output;
    let actual = result_row(mux)?;
    let input = scan(prepare)?.source_file;
    let second = scan(mux)?.source_file;
    if input.file != video
        || input.id != video
        || input.footprint != footprint
        || second.file != video
        || second.id != video
        || second.footprint != footprint
        || second.stat != input.stat
        || prepared.file != video
        || prepared.branch != 1
        || !prepare.contains(&"Plugin run complete")
        || selection.combined_state != raw
        || *selection != actual.variables.user
        || actual.file != *dest
        || dest == &video
        || dest == baseline
        || actual.branch != 1
    {
        return None;
    }
    in_job(dest, job)?;
    if state.cleanup
        && [video.as_str(), dest].iter().any(|file| {
            Path::new(file).ancestors().nth(2) != Path::new(baseline).ancestors().nth(2)
        })
    {
        return None;
    }
    let argv: Vec<String> = serde_json::Deserializer::from_str(&selection.combined_args)
        .into_iter::<String>()
        .collect::<Result<_, _>>()
        .ok()?;
    let expected = [
        "-hide_banner",
        "-nostdin",
        "-n",
        "-i",
        &video,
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
    ];
    if !argv
        .iter()
        .take(expected.len())
        .map(String::as_str)
        .eq(expected)
    {
        return None;
    }
    let (output, options) = argv[expected.len()..].split_last()?;
    if output != dest {
        return None;
    }
    for pair in options.chunks(2) {
        let [option, value] = pair else {
            return None;
        };
        if !matches!(option.as_str(), "-metadata" | "-metadata:s:v:0")
            || value.starts_with('-')
            || !value.contains('=')
        {
            return None;
        }
    }
    ran(mux, "tdarr-ffmpeg", &argv.join(" "))?;
    published(
        &stages[3..],
        events,
        job,
        footprint,
        &state,
        dest,
        Route::SeasonEncode,
    )
}

// The cleanup validator may write chapters in place. In that case bind the
// updated size to the worker result, and require the very same chapter update
// on the reduced copy. No tolerance for a different cut or shifted timeline.
fn chapter_update(
    lines: &[&str],
    before: &super::Stat,
    after: &super::Stat,
    plan: &serde_json::Value,
) -> Option<u64> {
    let count = plan["chapters"].as_u64()?;
    let verified = format!(
        "Chapter XML verified: {count} entries; timeline shift 0.000 ms relative to source video."
    );
    let mut markers = lines
        .iter()
        .copied()
        .filter(|l| l.starts_with("Chapter XML verified:"));
    if count == 0 {
        return (markers.next().is_none() && before == after).then_some(0);
    }
    if only(markers)? != verified {
        return None;
    }
    if before == after {
        return Some(0);
    }
    if before.dev != after.dev || before.ino != after.ino || after.mtime_ms <= before.mtime_ms {
        return None;
    }
    after.size.checked_sub(before.size).filter(|n| *n > 0)
}

// A distinct output is only understood for the validated MKVToolNix
// remux. The worker reports counts per HEVC NAL type. Only prefix SEI
// (metadata) may change, all coded pictures must be accounted for.
fn remux(lines: &[&str], source: &str, dest: &str) -> Option<()> {
    let dir = Path::new(dest).parent()?;
    let input = Path::new(source);
    let readers = "Remux input readers: video, audio, subtitles. Each selected track is included once; original track order retained.";
    if input.file_name() != Path::new(dest).file_name()
        || input.parent()?.parent()? != dir.parent()?
        || !dir
            .file_name()?
            .to_str()?
            .starts_with("combined-mkvtoolnix-")
        || only(
            lines
                .iter()
                .copied()
                .filter(|l| l.starts_with("Remux input readers:")),
        )? != readers
    {
        return None;
    }
    let counts = only(lines.iter().filter_map(|s| {
        s.strip_prefix("Remux content validation passed. NAL counts before/after: ")
    }))?;
    let [mut before, mut after]: [std::collections::BTreeMap<u8, u64>; 2] =
        serde_json::from_str(counts).ok()?;
    before.remove(&39);
    after.remove(&39);
    (before == after && before.iter().any(|(&kind, &n)| kind <= 31 && n > 0)).then_some(())
}

pub(super) fn after_cleanup(
    stages: &[Stage<'_>],
    events: &[&str],
    job: &str,
    footprint: &str,
    planned: &Selection,
) -> Option<()> {
    let [
        (a, (flow, "after-cleanup")),
        (d, (_, "decision")),
        (e, (_, "encode")),
        (r, (_, "prepare-reduced")),
        (_, (_, "mux-reduced")),
        (c, (_, "choose-result")),
        (f, (_, "finalize-mkv")),
        (v, (_, "validate-final")),
        (h, (_, "health")),
        ..,
    ] = stages
    else {
        return None;
    };
    if stages.iter().any(|(_, (f, _))| f != flow) {
        return None;
    }
    for (i, (start, (_, stage))) in stages.iter().enumerate() {
        let end = stages.get(i + 1).map_or(events.len(), |s| s.0);
        if !matches!(*stage, "encode" | "mux-reduced" | "health")
            && events[*start..end]
                .iter()
                .any(|l| l.starts_with("Running ") || l.starts_with("CLI "))
        {
            return None;
        }
    }
    let baseline = &planned.combined_output;
    in_job(baseline, job)?;
    let checked = &events[*a..*d];
    let decision = &events[*d..*e];
    let encode = &events[*e..*r];
    let choose = &events[*c..*f];
    let stable = |lines: &[&str], path: &str| {
        let input = scan(lines)?.source_file;
        (input.file == path
            && input.id == path
            && input.footprint == footprint
            && input.stat.mtime_ms.is_finite()
            && input.stat.ino > 0
            && input.stat.size > 0)
            .then_some(input.stat)
    };
    let cleaned = stable(checked, baseline)?;
    let ready = stable(decision, baseline)?;
    let next = result_row(checked)?;
    let user = &next.variables.user;
    let mut plan: serde_json::Value = serde_json::from_str(&planned.combined_state).ok()?;
    let original: CleanupState = serde_json::from_str(&planned.combined_state).ok()?;
    let updated: CleanupState = serde_json::from_str(&user.combined_state).ok()?;
    if original.stat != updated.stat
        || plan["baselineSize"] != original.stat.size
        || plan["destination"] != plan["source"]
        || plan["encode"] != true
        || plan["reduced"] != false
        || next.branch != 1
        || next.file != *baseline
        || user.combined_args != planned.combined_args
        || user.combined_output != *baseline
        || early(decision, 1)? != (baseline.clone(), user.combined_state.clone())
        || result_row(decision)?.variables.user != *user
        || result_row(encode)?.variables.user != *user
        || !checked.contains(&"Plugin run complete")
        || stable(encode, baseline)? != ready
    {
        return None;
    }
    let growth = chapter_update(checked, &cleaned, &ready, &plan)?;
    plan["baseline"] = baseline.as_str().into();
    plan["baselineSize"] = ready.size.into();
    if serde_json::from_str::<serde_json::Value>(&user.combined_state).ok()? != plan {
        return None;
    }
    let reduced = result_row(choose)?;
    let dest = &reduced.file;
    let muxed = stable(choose, dest)?;
    let finalize = &events[*f..*v];
    let selected = stable(finalize, dest)?;
    if chapter_update(choose, &muxed, &selected, &plan)? != growth {
        return None;
    }
    let final_path = result_row(finalize)?.file;
    let final_stat = stable(&events[*v..*h], &final_path)?;
    if final_path == *dest {
        if final_stat != selected {
            return None;
        }
    } else {
        if final_path == *baseline {
            return None;
        }
        remux(finalize, dest, &final_path)?;
    }
    plan["reduced"] = true.into();
    for (i, (start, _)) in stages.iter().enumerate().skip(5) {
        let end = stages.get(i + 1).map_or(events.len(), |s| s.0);
        let row = result_row(&events[*start..end])?;
        if serde_json::from_str::<serde_json::Value>(&row.variables.user.combined_state).ok()?
            != plan
        {
            return None;
        }
    }
    reduce(&stages[2..], events, job, footprint, &user.combined_state)
}
