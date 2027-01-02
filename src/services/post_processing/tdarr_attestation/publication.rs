//! Some scanners convert a decimal timestamp's significand to a double
//! before scaling it. Require independent evidence for that conversion.
//! This only corroborates a worker output already matched to the live file.

use super::{Stat, node_millis};
use serde::Deserialize;

#[derive(Deserialize)]
struct ChangeTime {
    #[serde(rename = "ctimeMs", deserialize_with = "node_millis")]
    ms: f64,
}

#[derive(Deserialize)]
struct File {
    #[serde(rename = "statSync")]
    stat: ChangeTime,
}

#[derive(Deserialize)]
struct Version {
    #[serde(rename = "sourceFile")]
    source: File,
}

fn converted(worker: f64, scanner: f64) -> bool {
    let decimal = worker.to_string();
    let Some((whole, fraction)) = decimal.split_once('.') else {
        return false;
    };
    if whole.len() != 13 || fraction.len() != 4 || worker.to_bits().abs_diff(scanner.to_bits()) != 1
    {
        return false;
    }
    format!("{whole}{fraction}")
        .parse::<u64>()
        .is_ok_and(|n| n as f64 / 10_000.0 == scanner)
}

pub(super) fn scanner_pair(
    worker: &Stat,
    scanner: &Stat,
    output: &str,
    record: &str,
    current: &str,
) -> bool {
    if worker.dev != scanner.dev
        || worker.ino != scanner.ino
        || worker.size != scanner.size
        || !converted(worker.mtime_ms, scanner.mtime_ms)
    {
        return false;
    }
    let (Ok(version), Ok(file)) = (
        serde_json::from_str::<Version>(output),
        serde_json::from_str::<File>(record),
    ) else {
        return false;
    };
    if version.source.stat.ms == worker.mtime_ms || file.stat.ms == scanner.mtime_ms {
        return false;
    }
    // Both mtime values can independently match the same live nanoseconds
    // via the two native conversions in Stat::matches. In this case only,
    // an identical change time corroborates the publication too.
    converted(version.source.stat.ms, file.stat.ms)
        || (version.source.stat.ms == file.stat.ms
            && version.source.stat.ms.is_finite()
            && version.source.stat.ms > worker.mtime_ms.max(scanner.mtime_ms)
            && worker.matches(current)
            && scanner.matches(current))
}
