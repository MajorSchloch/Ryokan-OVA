//! The native video-only reduction route skips the track cleanup stage.
//! Its second input must be the same installed file supplying every track.

use super::{CleanupState, Path, Route, WorkerVersion, only, published, result_row, step};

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
        (m, (_, "mux-reduced")),
        (c, (_, "choose-result")),
        ..,
    ] = stages
    else {
        return None;
    };
    if stages.iter().any(|(_, (f, _))| f != flow) {
        return None;
    }
    // Before mux preparation the worker has no combined command yet.
    let early = |lines: &[&str], branch: u64| {
        let row: serde_json::Value =
            serde_json::from_str(only(lines.iter().filter(|s| s.starts_with("{\"_id\":")))?)
                .ok()?;
        if row["outputNumber"] != branch || !lines.contains(&"Plugin run complete") {
            return None;
        }
        Some((
            row["_id"].as_str()?.to_owned(),
            row["variables"]["user"]["combinedState"]
                .as_str()?
                .to_owned(),
        ))
    };
    let (source, raw) = early(&events[*p..*d], 2)?;
    let state: CleanupState = serde_json::from_str(&raw).ok()?;
    let encode = &events[*e..*r];
    let (video, task) = early(encode, 1)?;
    if source != library
        || state.source != library
        || state.baseline != library
        || state.cleanup
        || !state.stat.matches(original)
        || state.expected.is_empty()
        || early(&events[*d..*e], 1)? != (source, raw.clone())
        || task != raw
        || !scan(encode)?
            .source_file
            .matches(library, footprint, original)
    {
        return None;
    }
    in_job(&video, job)?;
    // Only the untrimmed, single-input video profile is understood here.
    ran(
        encode,
        "HandBrakeCLI",
        &format!(
            "-i {library} -o {video} -f av_mkv -e x265_10bit -q 20 --encoder-preset fast -X 1920 -Y 1080 --non-anamorphic --crop 0:0:0:0 --vfr --colorspace bt709 --no-hdr-dynamic-metadata --audio none --subtitle none"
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
        || actual.branch != 1
    {
        return None;
    }
    in_job(dest, job)?;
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
        library,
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
        &stages[5..],
        events,
        job,
        footprint,
        &state,
        dest,
        Route::SeasonEncode,
    )
}
