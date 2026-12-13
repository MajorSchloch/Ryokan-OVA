//! An executed, single-input FFmpeg stream selection from a native Tdarr report.

use std::{collections::BTreeSet, path::Path};

use serde::Deserialize;

use super::{Stat, WorkerVersion};

#[derive(Deserialize)]
struct ResultRow {
    #[serde(rename = "_id")]
    file: String,
    #[serde(rename = "outputNumber")]
    branch: u32,
    variables: Variables,
}

#[derive(Deserialize)]
struct Variables {
    user: Selection,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Selection {
    combined_state: String,
    combined_args: String,
    combined_output: String,
}

#[derive(Deserialize)]
struct CleanupState {
    source: String,
    stat: Stat,
    cleanup: bool,
    baseline: String,
    expected: Vec<serde_json::Value>,
}

fn step(line: &str) -> Option<(&str, &str)> {
    line.strip_prefix("Found next plugin: ")?
        .split_ascii_whitespace()
        .next()?
        .split_once("::")
}

fn only<T>(mut values: impl Iterator<Item = T>) -> Option<T> {
    let value = values.next()?;
    values.next().is_none().then_some(value)
}

fn result_row(lines: &[&str]) -> Option<ResultRow> {
    let line = only(lines.iter().filter(|l| l.starts_with("{\"_id\":")))?;
    serde_json::from_str(line).ok()
}

// Allow positive, contiguous map arguments from input zero, followed by the
// flow's stream-copy settings. Wildcards, extra inputs, negative maps, and
// filters cannot establish which input tracks Tdarr intended to preserve.
fn selected(args: &[String], library: &str, output: &str) -> Option<BTreeSet<u64>> {
    let mut args = args.iter().map(String::as_str);
    for expected in ["-hide_banner", "-nostdin", "-n", "-i", library] {
        if args.next()? != expected {
            return None;
        }
    }
    let mut indices = BTreeSet::new();
    let mut item = args.next()?;
    while item == "-map" {
        let index = args.next()?.strip_prefix("0:")?;
        if index.is_empty() || !index.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        indices.insert(index.parse().ok()?);
        item = args.next()?;
    }
    if indices.is_empty() || item != "-map_metadata" {
        return None;
    }
    for expected in ["0", "-map_chapters", "0", "-c", "copy"] {
        if args.next()? != expected {
            return None;
        }
    }
    let mut options = args.collect::<Vec<_>>();
    if options.pop()? != output {
        return None;
    }
    let (pairs, remainder) = options.as_chunks::<2>();
    if !remainder.is_empty() {
        return None;
    }
    for pair in pairs {
        let (option, index) = pair[0].rsplit_once(':')?;
        if index.is_empty()
            || !index.bytes().all(|c| c.is_ascii_digit())
            || !matches!(
                option,
                "-disposition:a"
                    | "-disposition:s"
                    | "-c:a"
                    | "-ac:a"
                    | "-b:a"
                    | "-metadata:s:a"
                    | "-c:s"
            )
            || pair[1].is_empty()
            || pair[1].starts_with('-')
        {
            return None;
        }
    }
    Some(indices)
}

// These are the two supported native routes after cleanup. Other recipes may
// legitimately select a different input, so their jobs use strict preservation.
fn published(
    stages: &[(usize, (&str, &str))],
    events: &[&str],
    job: &str,
    footprint: &str,
    plan: &CleanupState,
    baseline: &str,
) -> Option<()> {
    let names: Vec<_> = stages.iter().map(|(_, (_, id))| *id).collect();
    let reduced = match names.as_slice() {
        [
            "after-cleanup",
            "decision",
            "finalize-mkv",
            "validate-final",
            "health",
            "commit",
            "replace",
        ] => false,
        [
            "after-cleanup",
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
        ] => true,
        _ => return None,
    };
    let workdir = Path::new(baseline).parent()?.parent()?;
    if workdir.file_name()?.to_str()? != format!("tdarr-workDir2-{job}") {
        return None;
    }
    let mut previous = baseline.to_owned();
    let mut final_stamp = None;
    for (index, &(start, (flow, stage))) in stages.iter().enumerate() {
        if flow != stages[0].1.0 {
            return None;
        }
        let end = stages.get(index + 1).map_or(events.len(), |s| s.0);
        let lines = &events[start..end];
        let result = result_row(lines)?;
        let state: CleanupState =
            serde_json::from_str(&result.variables.user.combined_state).ok()?;
        if state.source != plan.source
            || state.stat != plan.stat
            || !state.cleanup
            || state.baseline != baseline
            || state.expected != plan.expected
            || !lines.contains(&"Plugin run complete")
        {
            return None;
        }
        let mut scans = lines
            .iter()
            .filter_map(|s| s.strip_prefix("fileVfileVersionLogJSONString:"))
            .map(serde_json::from_str::<WorkerVersion>);
        let input = scans.next().transpose().ok()?;
        if let Some(scan) = &input {
            if scan.source_file.file != previous
                || scan.source_file.id != previous
                || scan.source_file.footprint != footprint
            {
                return None;
            }
        } else if matches!(
            stage,
            "after-cleanup" | "validate-final" | "health" | "commit" | "replace"
        ) {
            return None;
        }
        if stage == "validate-final" {
            final_stamp = Some(input?.source_file.stat);
        } else if matches!(stage, "health" | "commit" | "replace")
            && Some(input?.source_file.stat) != final_stamp
        {
            return None;
        }
        if stage == "commit"
            && !lines.iter().any(|e| {
                matches!(
                    *e,
                    "Checks passed: replacing original once with cleaned / original-video MKV."
                        | "Checks passed: replacing original once with cleaned and reduced MKV."
                )
            })
        {
            return None;
        }
        if stage == "replace" {
            let final_scan = scans.next()?.ok()?;
            if !lines.contains(&"File has changed, replacing original file")
                || final_scan.source_file.file != plan.source
                || final_scan.source_file.id != plan.source
                || final_scan.source_file.footprint != footprint
                || result.file != plan.source
            {
                return None;
            }
        } else {
            if result.file != previous
                && !matches!(
                    stage,
                    "encode" | "mux-reduced" | "choose-result" | "finalize-mkv"
                )
            {
                return None;
            }
            let relative = Path::new(&result.file).strip_prefix(workdir).ok()?;
            if relative.components().count() < 2
                || !relative
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
            {
                return None;
            }
            if stage == "choose-result" && result.file != previous && result.file != baseline {
                return None;
            }
        }
        let branch = if stage == "decision" && !reduced {
            2
        } else {
            1
        };
        if result.branch != branch || scans.next().is_some() {
            return None;
        }
        previous = result.file;
    }
    Some(())
}

/// Only rows emitted by the worker that attested the original and the final
/// version reach this function. The absence of this particular recipe leaves
/// strict track preservation in force for other flows and historical reports.
pub(super) fn executed(
    events: &[&str],
    job: &str,
    library: &str,
    footprint: &str,
    original: &str,
) -> Option<BTreeSet<u64>> {
    let stages: Vec<_> = events
        .iter()
        .enumerate()
        .filter_map(|(i, event)| step(event).map(|name| (i, name)))
        .collect();
    let matched = only(
        stages
            .iter()
            .enumerate()
            .filter(|(_, (_, (_, name)))| *name == "cleanup"),
    )?
    .0;
    let &(plan, (flow, "plan")) = stages.get(matched.checked_sub(1)?)? else {
        return None;
    };
    let (begin, (cleanup_flow, _)) = stages[matched];
    let &(end, (next_flow, "after-cleanup")) = stages.get(matched + 1)? else {
        return None;
    };
    if cleanup_flow != flow || next_flow != flow {
        return None;
    }

    let planned = result_row(&events[plan..begin])?;
    let selection = &planned.variables.user;
    let state: CleanupState = serde_json::from_str(&selection.combined_state).ok()?;
    if planned.branch != 1
        || planned.file != library
        || state.source != library
        || !state.cleanup
        || state.baseline != library
        || state.expected.is_empty()
        || selection.combined_output == library
        || !selection.combined_output.starts_with('/')
    {
        return None;
    }
    // The flow quotes each individual argument and verifies that the arguments
    // round-trip. Parsing quoted values keeps spaces in filenames unambiguous.
    let argv: Vec<String> = serde_json::Deserializer::from_str(&selection.combined_args)
        .into_iter::<String>()
        .collect::<Result<_, _>>()
        .ok()?;
    let kept = selected(&argv, library, &selection.combined_output)?;

    let cleanup = &events[begin..end];
    let input = only(
        cleanup
            .iter()
            .filter_map(|s| s.strip_prefix("fileVfileVersionLogJSONString:")),
    )?;
    let input: WorkerVersion = serde_json::from_str(input).ok()?;
    let scan = &input.source_file.stat;
    // Tdarr's scanner and the flow's Node fs.stat call can round the same
    // timestamp to adjacent doubles. Require an exact scan match first.
    if !input.source_file.matches(library, footprint, original)
        || (scan.dev, scan.ino, scan.size) != (state.stat.dev, state.stat.ino, state.stat.size)
        || scan
            .mtime_ms
            .to_bits()
            .abs_diff(state.stat.mtime_ms.to_bits())
            > 1
    {
        return None;
    }

    let (run, command) = only(
        cleanup
            .iter()
            .enumerate()
            .filter_map(|(i, e)| e.strip_prefix("Running ").map(|s| (i, s))),
    )?;
    if command != format!("tdarr-ffmpeg {}", argv.join(" ")) {
        return None;
    }
    let (exit, status) = only(cleanup.iter().enumerate().filter_map(|(i, e)| {
        e.strip_prefix("CLI tdarr-ffmpeg exited with code: ")
            .map(|s| (i, s))
    }))?;
    if status != "0" || exit <= run {
        return None;
    }
    let done = cleanup[exit + 1..]
        .iter()
        .position(|&s| s == "Plugin run complete")?
        + exit
        + 1;
    let actual = result_row(&cleanup[done + 1..])?;
    if actual.branch != 1
        || actual.file != selection.combined_output
        || actual.variables.user != *selection
    {
        return None;
    }
    published(
        &stages[matched + 1..],
        events,
        job,
        footprint,
        &state,
        &actual.file,
    )?;
    Some(kept)
}
