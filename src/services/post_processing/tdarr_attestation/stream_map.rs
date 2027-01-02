//! Confirm the executed stream selection and publication from a native Tdarr report.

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
        if !indices.insert(index.parse().ok()?) {
            return None;
        }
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

mod encode;

#[derive(Clone, Copy, PartialEq)]
enum Route {
    Cleanup,
    SeasonCopy,
    SeasonEncode,
}

type Stage<'a> = (usize, (&'a str, &'a str));
fn published(
    stages: &[Stage<'_>],
    events: &[&str],
    job: &str,
    footprint: &str,
    plan: &CleanupState,
    baseline: &str,
    route: Route,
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
        ] if route != Route::SeasonEncode => false,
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
        ] if route == Route::Cleanup => true,
        [
            "choose-result",
            "finalize-mkv",
            "validate-final",
            "health",
            "commit",
            "replace",
        ] if route == Route::SeasonEncode => true,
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
            || state.cleanup != plan.cleanup
            || state.baseline
                != if route == Route::SeasonEncode {
                    &plan.baseline
                } else {
                    baseline
                }
            || state.expected != plan.expected
            || !lines.contains(&"Plugin run complete")
        {
            return None;
        }
        let mut scans = lines
            .iter()
            .filter_map(|s| s.strip_prefix("fileVfileVersionLogJSONString:"))
            .map(serde_json::from_str::<WorkerVersion>);
        let mut input = scans.next().transpose().ok()?;
        // Some workers emit only the final library snapshot in replace.
        // Require an uninterrupted validate → health → commit chain and
        // a post-result scan. Never use this variant to authorize cleanup.
        let post_only = stage == "replace"
            && route != Route::Cleanup
            && input.as_ref()?.source_file.file == plan.source;
        let output = if post_only {
            let replaced = lines
                .iter()
                .position(|v| *v == "File has changed, replacing original file")?;
            let done = lines.iter().position(|v| *v == "Plugin run complete")?;
            let row = lines.iter().position(|v| v.starts_with("{\"_id\":"))?;
            let scan = lines
                .iter()
                .position(|v| v.starts_with("fileVfileVersionLogJSONString:"))?;
            if !(replaced < done && done < row && row < scan) || final_stamp.is_none() {
                return None;
            }
            input.take()
        } else {
            None
        };
        if let Some(scan) = &input {
            if scan.source_file.file != previous
                || scan.source_file.id != previous
                || scan.source_file.footprint != footprint
            {
                return None;
            }
        } else if !post_only
            && (matches!(
                stage,
                "after-cleanup" | "validate-final" | "health" | "commit" | "replace"
            ) || (stage == "choose-result" && route == Route::SeasonEncode))
        {
            return None;
        }
        if stage == "validate-final" {
            final_stamp = Some(input?.source_file.stat);
        } else if !post_only
            && matches!(stage, "health" | "commit" | "replace")
            && Some(input?.source_file.stat) != final_stamp
        {
            return None;
        }
        if stage == "commit" {
            let copied = lines.contains(
                &"Checks passed: replacing original once with cleaned / original-video MKV.",
            );
            let encoded = lines
                .contains(&"Checks passed: replacing original once with cleaned and reduced MKV.");
            let valid = match route {
                Route::Cleanup => copied || encoded,
                Route::SeasonCopy => copied && !encoded,
                Route::SeasonEncode => encoded && !copied,
            };
            if !valid {
                return None;
            }
        }
        if stage == "replace" {
            let final_scan = output.or_else(|| scans.next()?.ok())?;
            if !lines.contains(&"File has changed, replacing original file")
                || (route != Route::Cleanup
                    && final_stamp.as_ref()?.size != final_scan.source_file.stat.size)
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
    mapped(events, job, library, footprint, original, Route::Cleanup)
}

/// Only the season guard accepts a pure encode. It cannot provide a
/// stream-omission receipt for deletion of a retained download.
pub(super) fn verify_season(
    events: &[&str],
    job: &str,
    library: &str,
    footprint: &str,
    original: &str,
) -> Option<()> {
    if events
        .iter()
        .filter_map(|s| step(s))
        .any(|(_, id)| id == "cleanup")
    {
        mapped(events, job, library, footprint, original, Route::SeasonCopy).map(|_| ())
    } else {
        encode::verify(events, job, library, footprint, original)
    }
}

fn mapped(
    events: &[&str],
    job: &str,
    library: &str,
    footprint: &str,
    original: &str,
    route: Route,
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
    // Check both against the receipt. Comparing the timestamps only to
    // each other could let an unsupported rounding authorize an omission.
    if !input.source_file.matches(library, footprint, original) || !state.stat.matches(original) {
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
    // Cleanup alone does not establish how a later video was produced.
    // The compound path is for season identity only, never track omissions.
    let remaining = &stages[matched + 1..];
    if route == Route::SeasonCopy && remaining.iter().any(|(_, (_, id))| *id == "encode") {
        if !events[plan..begin].contains(&"Plugin run complete")
            || stages.iter().filter(|(_, (_, id))| *id == "plan").count() != 1
        {
            return None;
        }
        encode::after_cleanup(remaining, events, job, footprint, selection)?;
        return Some(kept);
    }
    published(
        remaining,
        events,
        job,
        footprint,
        &state,
        &actual.file,
        route,
    )?;
    Some(kept)
}
