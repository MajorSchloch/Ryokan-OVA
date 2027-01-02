//! Read native Tdarr records. A successful transcode must bind the exact pre-imported
//! library inode to the exact replacement inode in a single completed worker report.

mod publication;
#[cfg(test)]
mod season_tests;
mod stream_map;

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;
use sqlx::Connection;
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};

use crate::services::media_info::FileIdentity;

#[derive(Deserialize, PartialEq)]
struct Stat {
    dev: u64,
    ino: u64,
    size: u64,
    #[serde(rename = "mtimeMs", deserialize_with = "node_millis")]
    mtime_ms: f64,
}

// Read the original decimal before converting it. serde_json's default fast
// float parser can round a Node timestamp by an extra ULP at epoch scale.
fn node_millis<'de, D: Deserializer<'de>>(de: D) -> Result<f64, D::Error> {
    let raw = Box::<RawValue>::deserialize(de)?;
    raw.get().parse().map_err(serde::de::Error::custom)
}

impl Stat {
    fn matches(&self, cache_key: &str) -> bool {
        let fields: Vec<_> = cache_key.split(':').collect();
        let ["v2", size, nanos, device, inode] = fields.as_slice() else {
            return false;
        };
        let Ok(ns) = nanos.parse::<u64>() else {
            return false;
        };
        // Node's fs.stat converts the fractional second separately. A Tdarr
        // scanner can instead store the result of converting epoch nanoseconds
        // to a double first. Match only these two exact representations.
        let millis = (ns / 1_000_000_000) as f64 * 1000.0 + (ns % 1_000_000_000) as f64 / 1e6;
        self.size > 0
            && size.parse::<u64>() == Ok(self.size)
            && self.ino > 0
            && **device == format!("Some({})", self.dev)
            && **inode == format!("Some({})", self.ino)
            && (self.mtime_ms == millis || self.mtime_ms == ns as f64 / 1e6)
    }
}

#[derive(Deserialize)]
struct Snapshot {
    #[serde(rename = "_id")]
    id: String,
    file: String,
    #[serde(rename = "footprintId")]
    footprint: String,
    #[serde(rename = "statSync")]
    stat: Stat,
}

impl Snapshot {
    fn matches(&self, path: &str, footprint: &str, identity: &str) -> bool {
        self.id == path
            && self.file == path
            && self.footprint == footprint
            && self.stat.matches(identity)
    }
}

#[derive(Deserialize)]
struct FileRecord {
    #[serde(rename = "TranscodeDecisionMaker")]
    decision: String,
    #[serde(rename = "HealthCheck")]
    health: String,
    #[serde(rename = "lastTranscodeDate")]
    transcode_ms: i64,
    #[serde(rename = "lastHealthCheckDate")]
    health_ms: i64,
}

#[derive(Deserialize)]
struct WorkerVersion {
    #[serde(rename = "sourceFile")]
    source_file: Snapshot,
}

fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

struct Job {
    id: String,
    report: PathBuf,
    start: i64,
}

fn select_report(directory: &Path, footprint: &str, end: i64) -> Result<Job, String> {
    let dir = directory.join("JobReports").join(footprint);
    if dir.canonicalize().ok().as_deref() != Some(&dir) {
        return Err("The native Tdarr job-report directory is unavailable".into());
    }
    let mut latest: Option<Job> = None;
    for (index, item) in std::fs::read_dir(&dir)
        .map_err(|_| "Cannot read Tdarr job reports")?
        .enumerate()
    {
        if index >= 512 {
            return Err("Too many native reports to identify the completed Tdarr job".into());
        }
        let item = item.map_err(|_| "Cannot read Tdarr job reports")?;
        let name = item.file_name();
        let Some(name) = name.to_str().and_then(|n| n.strip_suffix(".txt")) else {
            continue;
        };
        let parts: Vec<_> = name.split("()").collect();
        let [fp, _, "transcode", job, start] = parts.as_slice() else {
            continue;
        };
        let Ok(start) = start.parse::<i64>() else {
            continue;
        };
        if *fp != footprint || !safe_id(job) || start <= 0 || start > end {
            continue;
        }
        if let Some(previous) = &latest {
            if previous.start > start {
                continue;
            }
            if previous.start == start {
                return Err("Multiple native Tdarr reports match the same start time".into());
            }
        }
        latest = Some(Job {
            id: job.to_string(),
            report: item.path(),
            start,
        });
    }
    latest.ok_or_else(|| "No native report identifies the successful Tdarr transcode".into())
}

fn check_report(
    job: &Job,
    path: &str,
    footprint: &str,
    original: &str,
    current: &str,
    published: &Stat,
    season_record: Option<&str>,
) -> Result<Option<BTreeSet<u64>>, String> {
    const MAX_REPORT: u64 = 16 * 1024 * 1024;
    let meta =
        std::fs::symlink_metadata(&job.report).map_err(|_| "Cannot read Tdarr transcode report")?;
    if !meta.is_file()
        || meta.len() > MAX_REPORT
        || job.report.canonicalize().ok().as_deref() != Some(&job.report)
    {
        return Err("The native Tdarr report is unavailable or too large".into());
    }
    let mut log = String::new();
    std::fs::File::open(&job.report)
        .and_then(|f| f.take(MAX_REPORT + 1).read_to_string(&mut log))
        .map_err(|_| "Cannot read native Tdarr report")?;
    if log.len() as u64 > MAX_REPORT {
        return Err("The native Tdarr report is too large".into());
    }
    let prefix = format!("{}:Node[", job.id);
    let mut input = None;
    let mut output = None;
    let mut original_worker = None;
    let mut events = Vec::new();
    for line in log.lines() {
        let Some((_, entry)) = line.split_once(' ') else {
            continue;
        };
        let Some((node, entry)) = entry
            .strip_prefix(&prefix)
            .and_then(|s| s.split_once("]:Worker["))
        else {
            continue;
        };
        let Some((worker, entry)) = entry.split_once("]:") else {
            continue;
        };
        if node.contains(']') || worker.contains(']') {
            continue;
        }
        if let Some(value) = entry.strip_prefix("fileVersionOriginalLogJSONString:") {
            if input.replace(value).is_some() || original_worker.replace((node, worker)).is_some() {
                return Err("The Tdarr report has ambiguous input snapshots".into());
            }
        } else if let Some(value) = entry.strip_prefix("fileVfileVersionLogJSONString:") {
            if original_worker != Some((node, worker)) {
                return Err("The Tdarr report has a version from a different worker".into());
            }
            output = Some(value);
        }
        if original_worker == Some((node, worker)) {
            events.push(entry);
        }
    }
    // Intermediate versions can be temporary flow files. Only the last published
    // version may attest the library replacement returned by the completed job.
    let version = |line: Option<&str>| {
        line.and_then(|s| serde_json::from_str::<WorkerVersion>(s).ok())
            .map(|v| v.source_file)
    };
    if !version(input).is_some_and(|v| v.matches(path, footprint, original)) {
        return Err("Tdarr did not verify the original imported library file".into());
    }
    let worker = version(output)
        .filter(|v| v.matches(path, footprint, current))
        .ok_or("Tdarr did not verify this library replacement")?;
    // Cleanup requires identical published timestamps. Only season repair
    // can separately prove a scanner's decimal conversion of both clocks.
    if worker.stat != *published
        && !season_record.is_some_and(|record| {
            publication::scanner_pair(
                &worker.stat,
                published,
                output.unwrap_or_default(),
                record,
                current,
            )
        })
    {
        return Err("The Tdarr publication records disagree".into());
    }
    if season_record.is_some() {
        stream_map::verify_season(&events, &job.id, path, footprint, original)
            .ok_or("Tdarr did not prove a supported single-source transformation")?;
        // Never grant permission to omit tracks during download cleanup.
        return Ok(None);
    }
    Ok(stream_map::executed(
        &events, &job.id, path, footprint, original,
    ))
}

async fn read_file(db: &mut SqliteConnection, library: &str) -> Result<String, String> {
    sqlx::query_scalar("SELECT json_data FROM filejsondb WHERE id=? AND length(CAST(json_data AS BLOB)) <= 4194304")
        .bind(library).fetch_optional(&mut *db).await.map_err(|_| "Cannot read the Tdarr file record")?.ok_or_else(||"Tdarr has no supported record for this file".into())
}

fn checked_output(
    data: &str,
    library: &str,
    current: &str,
    purpose: Purpose,
) -> Result<(FileRecord, Snapshot), String> {
    let record: FileRecord = serde_json::from_str(data)
        .map_err(|_| "Tdarr has no complete file identity or transcode record")?;
    let snapshot: Snapshot =
        serde_json::from_str(data).map_err(|_| "Tdarr has no complete output file identity")?;
    let footprint = snapshot.footprint.clone();
    // Season repair verifies the stat against the worker and the live
    // identity together in check_report. Always reject a foreign path here.
    if !safe_id(&footprint)
        || snapshot.id != library
        || snapshot.file != library
        || (!matches!(purpose, Purpose::SeasonRepair) && !snapshot.stat.matches(current))
    {
        return Err("The current library file differs from Tdarr’s verified output".into());
    }
    if record.decision != "Transcode success"
        || record.health != "Success"
        || record.transcode_ms <= 0
        || record.health_ms < record.transcode_ms
    {
        return Err("Tdarr has no successful health check after this transcode".into());
    }
    Ok((record, snapshot))
}

#[derive(Clone, Copy)]
enum Purpose {
    Preservation,
    SeasonRepair,
    FailedTransfer,
}

async fn check_job(
    db: &mut SqliteConnection,
    job: &Job,
    library: &str,
    footprint: &str,
    end: i64,
    purpose: Purpose,
) -> Result<(), String> {
    // The report basename records creation, which can slightly precede
    // worker start. Both repair paths bind the exact job, report filename,
    // input, output and finish time and check import before report creation.
    // Never apply this window to media timestamps or source preservation.
    let latest = match purpose {
        Purpose::Preservation => job.start,
        Purpose::SeasonRepair | Purpose::FailedTransfer => job.start.saturating_add(10).min(end),
    };
    // Query one primary key. Searching json_data for every stored job would
    // scan the entire Tdarr history once per download.
    let completed: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM jobsjsondb WHERE id=?1
        AND json_extract(json_data,'$._id')=?1 AND json_extract(json_data,'$.job.jobId')=?1
        AND json_extract(json_data,'$.file')=?2 AND json_extract(json_data,'$.job.footprintId')=?3
        AND json_extract(json_data,'$.job.fileId')=?4 AND json_extract(json_data,'$.job.type')='transcode'
        AND json_extract(json_data,'$.status')='Transcode success'
        AND json_type(json_data,'$.start')='integer' AND json_extract(json_data,'$.start') BETWEEN ?5 AND ?7
        AND json_extract(json_data,'$.end')=?6)")
        .bind(&job.id).bind(library).bind(footprint).bind(job.report.file_name().and_then(|v|v.to_str()))
        .bind(job.start).bind(end).bind(latest).fetch_one(&mut *db).await.map_err(|_| "Cannot read the completed Tdarr job")?;
    if !completed {
        return Err("The Tdarr report does not match the successful job".into());
    }
    Ok(())
}

pub(super) async fn verify(
    db_path: &Path,
    library: &Path,
    original_library_identity: &str,
    current_library_identity: &FileIdentity,
) -> Result<Option<BTreeSet<u64>>, String> {
    verify_inner(
        db_path,
        library,
        original_library_identity,
        current_library_identity,
        None,
    )
    .await
}

pub(super) struct HistoricalImport<'a> {
    pub renamed: Option<(&'a Path, &'a Path)>,
    pub imported_ms: i64,
}

/// Only the report-only verifier can supply a historical path. The deletion
/// worker always requires the current library path throughout the chain.
pub(super) async fn verify_inner(
    db_path: &Path,
    library: &Path,
    original_library_identity: &str,
    current_library_identity: &FileIdentity,
    history: Option<HistoricalImport<'_>>,
) -> Result<Option<BTreeSet<u64>>, String> {
    verify_for(
        db_path,
        library,
        original_library_identity,
        current_library_identity,
        history,
        Purpose::Preservation,
    )
    .await
}

/// Prove a single worker job at the installed path. No rename, media
/// timestamp tolerance or track-omission permissions.
pub(super) async fn verify_season(
    db_path: &Path,
    library: &Path,
    original: &str,
    current: &FileIdentity,
    imported_ms: i64,
) -> Result<(), String> {
    verify_for(
        db_path,
        library,
        original,
        current,
        Some(HistoricalImport {
            renamed: None,
            imported_ms,
        }),
        Purpose::SeasonRepair,
    )
    .await
    .map(|_| ())
}

pub(super) async fn verify_intermediate(
    db_path: &Path,
    library: &Path,
    original: &str,
    current: &FileIdentity,
    imported_ms: i64,
) -> Result<(), String> {
    let history = HistoricalImport {
        renamed: None,
        imported_ms,
    };
    verify_for(
        db_path,
        library,
        original,
        current,
        Some(history),
        Purpose::FailedTransfer,
    )
    .await
    .map(|_| ())
}

async fn verify_for(
    db_path: &Path,
    library: &Path,
    original_library_identity: &str,
    current_library_identity: &FileIdentity,
    history: Option<HistoricalImport<'_>>,
    purpose: Purpose,
) -> Result<Option<BTreeSet<u64>>, String> {
    let current = current_library_identity.cache_key();
    if original_library_identity == current {
        return Err("The library file has no verified replacement".into());
    }
    let library = library
        .to_str()
        .filter(|_| library.is_absolute())
        .ok_or("Invalid library path for Tdarr")?;
    if !db_path.is_absolute()
        || tokio::fs::canonicalize(db_path).await.ok().as_deref() != Some(db_path)
    {
        return Err("The read-only Tdarr database is unavailable".into());
    }
    let directory = db_path
        .parent()
        .and_then(Path::parent)
        .ok_or("Tdarr database must have a sibling JobReports directory")?
        .to_owned();
    let options = SqliteConnectOptions::new()
        .filename(db_path)
        .create_if_missing(false)
        .read_only(true)
        .pragma("query_only", "ON")
        .busy_timeout(Duration::from_secs(2));
    let mut db = SqliteConnection::connect_with(&options)
        .await
        .map_err(|_| "Cannot open the read-only Tdarr database")?;
    let data = read_file(&mut db, library).await?;
    let (record, snapshot) = checked_output(&data, library, &current, purpose)?;
    let footprint = snapshot.footprint.clone();
    let staged: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM stagedjsondb s, json_tree(s.json_data) j WHERE j.type='text' AND j.atom IN (?1,?2))")
        .bind(library).bind(&footprint).fetch_one(&mut db).await.map_err(|_| "Cannot check Tdarr’s active work")?;
    if staged {
        return Err("Tdarr still has this file in its work queue".into());
    }
    let fp = footprint.clone();
    let end = record.transcode_ms;
    let job = tokio::task::spawn_blocking(move || select_report(&directory, &fp, end))
        .await
        .map_err(|_| "Cannot locate the Tdarr report")??;
    let mut worker_path = library;
    if let Some(history) = history {
        if history.imported_ms <= 0 || job.start < history.imported_ms {
            return Err("Tdarr job predates the import".into());
        }
        if let Some((old, backup)) = history.renamed {
            let path = old.to_str().ok_or("Invalid former library path")?;
            if !matches!(tokio::fs::symlink_metadata(old).await, Err(e) if e.kind()==std::io::ErrorKind::NotFound)
            {
                return Err("The former library path is still occupied or unreadable".into());
            }
            if !backup.is_absolute()
                || tokio::fs::canonicalize(backup).await.ok().as_deref() != Some(backup)
            {
                return Err("No pre-rename Tdarr snapshot".into());
            }
            // Immutable mode must never silently omit an uncheckpointed journal.
            for suffix in ["-wal", "-journal"] {
                let mut sidecar = backup.as_os_str().to_os_string();
                sidecar.push(suffix);
                if !matches!(tokio::fs::symlink_metadata(&sidecar).await, Err(e) if e.kind()==std::io::ErrorKind::NotFound)
                {
                    return Err(
                        "The pre-rename snapshot must be a self-contained SQLite backup".into(),
                    );
                }
            }
            let mut prior = SqliteConnection::connect_with(
                &SqliteConnectOptions::new()
                    .filename(backup)
                    .immutable(true)
                    .read_only(true)
                    .create_if_missing(false)
                    .pragma("query_only", "ON"),
            )
            .await
            .map_err(|_| "Cannot open the pre-rename Tdarr snapshot")?;
            let old_data = read_file(&mut prior, path).await?;
            let (before, old_snapshot) = checked_output(&old_data, path, &current, purpose)?;
            if old_snapshot.footprint != footprint
                || old_snapshot.stat != snapshot.stat
                || before.transcode_ms != end
            {
                return Err("The Tdarr records disagree across the rename".into());
            }
            let busy:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM stagedjsondb s, json_tree(s.json_data) j WHERE j.type='text' AND j.atom=?)")
                .bind(path).fetch_one(&mut db).await.map_err(|_|"Cannot check the former Tdarr path")?;
            if busy {
                return Err("The former path is in Tdarr's work queue".into());
            }
            check_job(&mut prior, &job, path, &footprint, end, purpose).await?;
            worker_path = path;
        }
    }
    check_job(&mut db, &job, worker_path, &footprint, end, purpose).await?;
    let library = worker_path.to_owned();
    let original = original_library_identity.to_owned();
    tokio::task::spawn_blocking(move || {
        check_report(
            &job,
            &library,
            &footprint,
            &original,
            &current,
            &snapshot.stat,
            matches!(purpose, Purpose::SeasonRepair).then_some(data.as_str()),
        )
    })
    .await
    .map_err(|_| "Cannot read the Tdarr worker report")?
}

#[cfg(test)]
pub(crate) use fixtures::{write_historical_test_job, write_mapped_test_job};

#[cfg(any(test, feature = "test-support"))]
pub(super) mod fixtures {
    use serde_json::json;

    use super::*;

    #[cfg(test)]
    pub(super) const LIB: &str = "/data/anime/Example/Season 01/E01.mkv";
    pub(super) const FP: &str = "testA";
    pub(super) const REPORT: &str = "testA()3.08.00()transcode()job7()100.txt";

    #[cfg(test)]
    pub(super) fn identity(ino: u64, size: u64) -> FileIdentity {
        FileIdentity {
            device: Some(19),
            inode: Some(ino),
            size,
            mtime_ns: "1797038319758078415".into(),
        }
    }

    pub(super) fn snapshot(library: &Path, id: &FileIdentity) -> serde_json::Value {
        let ns: u64 = id.mtime_ns.parse().unwrap();
        let ms = (ns / 1_000_000_000) as f64 * 1000.0 + (ns % 1_000_000_000) as f64 / 1e6;
        json!({"_id":library, "file":library, "footprintId":FP,
            "statSync":{"dev":id.device,"ino":id.inode,"size":id.size,"mtimeMs":ms}})
    }

    pub(super) fn report(
        library: &Path,
        original: &FileIdentity,
        replacement: &FileIdentity,
    ) -> String {
        let start = json!({"sourceFile": snapshot(library,original)});
        let end = json!({"sourceFile": snapshot(library,replacement)});
        format!(
            "2026-01-01T10:00:00Z job7:Node[n]:Worker[w]:fileVersionOriginalLogJSONString:{start}\n2026-01-01T10:05:00Z job7:Node[n]:Worker[w]:fileVfileVersionLogJSONString:{end}\n"
        )
    }

    #[cfg(test)]
    pub(crate) async fn write_test_job(
        base: &Path,
        library: &Path,
        old: &FileIdentity,
        new: &FileIdentity,
    ) -> PathBuf {
        write_historical_test_job(base, library, old, new, 100).await
    }

    pub(crate) async fn write_historical_test_job(
        base: &Path,
        library: &Path,
        old: &FileIdentity,
        new: &FileIdentity,
        start: i64,
    ) -> PathBuf {
        let filename = REPORT.replace("()100.txt", &format!("(){start}.txt"));
        std::fs::create_dir(base.join("SQL")).unwrap();
        std::fs::create_dir_all(base.join("JobReports").join(FP)).unwrap();
        let path = base.join("SQL/database.db");
        let mut db = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true),
        )
        .await
        .unwrap();
        sqlx::raw_sql(
            "CREATE TABLE filejsondb(id TEXT PRIMARY KEY,json_data TEXT);
             CREATE TABLE jobsjsondb(id TEXT PRIMARY KEY,json_data TEXT);
             CREATE TABLE stagedjsondb(id TEXT PRIMARY KEY,json_data TEXT);",
        )
        .execute(&mut db)
        .await
        .unwrap();
        let mut file = snapshot(library, new);
        file.as_object_mut().unwrap().extend(
            json!({"HealthCheck":"Success","TranscodeDecisionMaker":"Transcode success",
            "lastTranscodeDate":start+100,"lastHealthCheckDate":start+110})
            .as_object()
            .unwrap()
            .clone(),
        );
        let job = json!({"_id":"job7","file":library,"status":"Transcode success","start":start,"end":start+100,
            "job":{"jobId":"job7","fileId":filename,"type":"transcode","footprintId":FP}});
        sqlx::query("INSERT INTO filejsondb VALUES (?,?)")
            .bind(library.to_str().unwrap())
            .bind(file.to_string())
            .execute(&mut db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO jobsjsondb VALUES ('job7',?)")
            .bind(job.to_string())
            .execute(&mut db)
            .await
            .unwrap();
        let filename = base.join("JobReports").join(FP).join(filename);
        std::fs::write(&filename, report(library, old, new)).unwrap();
        path
    }

    #[cfg(test)]
    pub(crate) async fn write_mapped_test_job(
        base: &Path,
        library: &Path,
        old: &FileIdentity,
        new: &FileIdentity,
        kept: &[u64],
    ) -> PathBuf {
        write_mapped_test_job_at(base, library, old, new, kept, 100).await
    }

    pub async fn write_mapped_test_job_at(
        base: &Path,
        library: &Path,
        old: &FileIdentity,
        new: &FileIdentity,
        kept: &[u64],
        start: i64,
    ) -> PathBuf {
        let path = write_historical_test_job(base, library, old, new, start).await;
        let name = REPORT.replace("()100.txt", &format!("(){start}.txt"));
        std::fs::write(
            base.join("JobReports").join(FP).join(name),
            mapped_report(library, old, new, kept),
        )
        .unwrap();
        path
    }

    fn returned(path: &str, branch: u8, user: &serde_json::Value) -> String {
        let prefix = "2026-01-01T10:00:00Z job7:Node[n]:Worker[w]:";
        let variables = json!({"user":user});
        format!(
            "{prefix}{{\"_id\":{},\"outputNumber\":{branch},\"variables\":{variables}}}\n",
            json!(path)
        )
    }

    // Structure and option order taken from a completed native cleanup stage.
    pub(super) fn cleanup_plan(
        library: &Path,
        old: &FileIdentity,
        kept: &[u64],
        reduce: bool,
    ) -> (String, serde_json::Value, serde_json::Value) {
        let prefix = "2026-01-01T10:00:00Z job7:Node[n]:Worker[w]:";
        let lib = library.to_str().unwrap();
        let temp = Path::new("/temp/tdarr-workDir2-job7/combined-cleanup-X")
            .join(library.file_name().unwrap());
        let target = temp.to_str().unwrap();
        let mut args = vec![
            "-hide_banner".to_owned(),
            "-nostdin".into(),
            "-n".into(),
            "-i".into(),
            lib.into(),
        ];
        for ix in kept {
            args.extend(["-map".into(), format!("0:{ix}")]);
        }
        args.extend(
            [
                "-map_metadata",
                "0",
                "-map_chapters",
                "0",
                "-c",
                "copy",
                "-disposition:a:0",
                "default",
                target,
            ]
            .map(str::to_owned),
        );
        let mut state = json!({"source":lib, "baseline":lib, "expected":[["audio","aac","jpn",2]],"stat":snapshot(library,old)["statSync"],"cleanup":true});
        if reduce {
            state["destination"] = json!(library);
            state["encode"] = true.into();
            state["reduced"] = false.into();
            state["chapters"] = 2.into();
            state["baselineSize"] = old.size.into();
        }
        let user = json!({"combinedState":state.to_string(),"combinedOutput":target,
            "combinedArgs":args.iter().map(|a|serde_json::to_string(a).unwrap()).collect::<Vec<_>>().join(" ")});
        let before = json!({"sourceFile":snapshot(library,old)});
        let lines = format!(
            "{prefix}fileVersionOriginalLogJSONString:{before}\n{prefix}Found next plugin: Example::plan Plan cleanup\n{prefix}Plugin run complete\n{}{prefix}Found next plugin: Example::cleanup Cleanup: copy video, keep languages, add missing stereo\n{prefix}fileVfileVersionLogJSONString:{before}\n{prefix}Running tdarr-ffmpeg {}\n{prefix}CLI tdarr-ffmpeg exited with code: 0\n{prefix}Plugin run complete\n{}",
            returned(lib, 1, &user),
            args.join(" "),
            returned(target, 1, &user)
        );
        (lines, user, state)
    }

    pub(super) fn mapped_report(
        library: &Path,
        old: &FileIdentity,
        new: &FileIdentity,
        kept: &[u64],
    ) -> String {
        let prefix = "2026-01-01T10:00:00Z job7:Node[n]:Worker[w]:";
        let (mut lines, mut user, mut state) = cleanup_plan(library, old, kept, false);
        let lib = library.to_str().unwrap();
        let temp = std::path::PathBuf::from(user["combinedOutput"].as_str().unwrap());
        let target = temp.to_str().unwrap();
        let baseline = json!({"sourceFile":snapshot(&temp,new)});
        let after = json!({"sourceFile":snapshot(library,new)});
        state["baseline"] = json!(target);
        user["combinedState"] = json!(state.to_string());
        for stage in [
            "after-cleanup",
            "decision",
            "finalize-mkv",
            "validate-final",
            "health",
            "commit",
            "replace",
        ] {
            lines.push_str(&format!("{prefix}Found next plugin: Example::{stage} Run step\n{prefix}fileVfileVersionLogJSONString:{baseline}\n"));
            if stage == "commit" {
                lines.push_str(&format!("{prefix}Checks passed: replacing original once with cleaned / original-video MKV.\n"));
            }
            let published = if stage == "replace" {
                lines.push_str(&format!(
                    "{prefix}File has changed, replacing original file\n"
                ));
                lib
            } else {
                target
            };
            lines.push_str(&format!(
                "{prefix}Plugin run complete\n{}",
                returned(published, if stage == "decision" { 2 } else { 1 }, &user)
            ));
            if stage == "replace" {
                lines.push_str(&format!("{prefix}fileVfileVersionLogJSONString:{after}\n"));
            }
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::{fixtures::*, *};
    use serde_json::json;

    #[tokio::test]
    async fn stream_selection_requires_the_same_input_command_and_successful_output() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let (old, new) = (identity(50, 1024), identity(52, 600));
        let library = Path::new(LIB);
        let kept = [0, 1, 6, 2];
        let path = write_mapped_test_job(&base, library, &old, &new, &kept).await;
        let key = old.cache_key();
        let verify_plan = || verify(&path, library, &key, &new);
        assert_eq!(verify_plan().await, Ok(Some(kept.into_iter().collect())));
        let original = mapped_report(library, &old, &new, &kept);
        let file = base.join("JobReports").join(FP).join(REPORT);
        let marker = "Example::validate-final Run step\n";
        let (before, tail) = original.split_once(marker).unwrap();
        let other = tail.replacen("/combined-cleanup-X/", "/unrelated-input/", 2);
        std::fs::write(&file, format!("{before}{marker}{other}")).unwrap();
        assert_eq!(
            verify_plan().await,
            Ok(None),
            "a valid final snapshot cannot authorize a different intermediate input"
        );
        for (from, to) in [
            ("Example::decision", "Example::switch-file"),
            (
                "Example::validate-final Run step\n",
                "Example::validate-final Run step\n2026-01-01T10:00:00Z job7:Node[n]:Worker[w]:fileVfileVersionLogJSONString:{}\n",
            ),
            (
                "File has changed, replacing original file",
                "Skip replacement",
            ),
            (
                "Running tdarr-ffmpeg -hide_banner",
                "Running tdarr-ffmpeg -hide_banner -i another.mkv",
            ),
            (" -map 0:6 ", " -map -0:6 "),
            (" -map 0:6 ", " -map 0:1 "),
            (
                "CLI tdarr-ffmpeg exited with code: 0",
                "CLI tdarr-ffmpeg exited with code: 1",
            ),
            ("Example::after-cleanup", "Other::after-cleanup"),
            (
                "Worker[w]:Running tdarr-ffmpeg",
                "Worker[unrelated]:Running tdarr-ffmpeg",
            ),
        ] {
            let changed = original.replace(from, to);
            assert_ne!(changed, original);
            std::fs::write(&file, changed).unwrap();
            assert_eq!(verify_plan().await, Ok(None), "unsupported evidence: {to}");
        }
    }

    #[tokio::test]
    async fn failed_work_only_allows_a_bounded_worker_start_after_report_creation() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let media = base.join("Episode.mkv");
        let input = identity(1, 1000);
        let current = identity(2, 700);
        let original = input.cache_key();
        let path = write_test_job(&base, &media, &input, &current).await;
        let mut db = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path))
            .await
            .unwrap();
        for (start, allowed) in [
            (99, false),
            (100, true),
            (103, true),
            (110, true),
            (111, false),
        ] {
            sqlx::query("UPDATE jobsjsondb SET json_data=json_set(json_data,'$.start',?)")
                .bind(start)
                .execute(&mut db)
                .await
                .unwrap();
            assert_eq!(
                verify_intermediate(&path, &media, &original, &current, 50)
                    .await
                    .is_ok(),
                allowed
            );
            assert_eq!(
                verify(&path, &media, &original, &current).await.is_ok(),
                start == 100
            );
            assert!(
                verify_intermediate(&path, &media, &original, &current, 101)
                    .await
                    .is_err()
            );
            assert!(
                verify_intermediate(&path, &media, "changed", &current, 50)
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn historical_rename_requires_both_snapshots_and_original_job() {
        let t = tempfile::tempdir().unwrap();
        let base = t.path().canonicalize().unwrap();
        let old = base.join("Old.mkv");
        let new = base.join("New.mkv");
        let a = identity(101, 1000);
        let b = identity(102, 600);
        let original = a.cache_key();
        let path = write_test_job(&base, &old, &a, &b).await;
        let backup = base.join("before.sqlite");
        std::fs::copy(&path, &backup).unwrap();
        let mut db = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path))
            .await
            .unwrap();
        sqlx::query("UPDATE filejsondb SET id=?1,json_data=replace(json_data,?2,?1)")
            .bind(new.to_str().unwrap())
            .bind(old.to_str().unwrap())
            .execute(&mut db)
            .await
            .unwrap();
        let check = |imported_ms| {
            verify_inner(
                &path,
                &new,
                &original,
                &b,
                Some(HistoricalImport {
                    imported_ms,
                    renamed: Some((&old, &backup)),
                }),
            )
        };
        assert_eq!(check(50).await, Ok(None));
        assert!(verify(&path, &new, &original, &b).await.is_err());
        assert!(check(101).await.is_err());
        let journal = base.join("before.sqlite-wal");
        std::fs::write(&journal, b"pending").unwrap();
        assert!(check(50).await.is_err());
        std::fs::remove_file(journal).unwrap();
        std::fs::write(&old, b"different file").unwrap();
        assert!(check(50).await.is_err());
        std::fs::remove_file(&old).unwrap();
        sqlx::query("INSERT INTO stagedjsondb VALUES ('1',json_array(?))")
            .bind(old.to_str().unwrap())
            .execute(&mut db)
            .await
            .unwrap();
        assert!(check(50).await.is_err());
        sqlx::query("DELETE FROM stagedjsondb")
            .execute(&mut db)
            .await
            .unwrap();
        assert_eq!(check(50).await, Ok(None));
        let mut prior =
            SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&backup))
                .await
                .unwrap();
        sqlx::query("DELETE FROM jobsjsondb")
            .execute(&mut prior)
            .await
            .unwrap();
        assert!(check(50).await.is_err());
    }

    #[tokio::test]
    async fn complete_native_job_binds_old_and_new_file_identity() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let old = identity(101, 1000);
        let new = identity(102, 600);
        let path = write_test_job(&base, Path::new(LIB), &old, &new).await;
        let mut db = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path))
            .await
            .unwrap();
        let filename = base.join("JobReports").join(FP).join(REPORT);
        let record: String = sqlx::query_scalar("SELECT json_data FROM filejsondb WHERE id=?")
            .bind(LIB)
            .fetch_one(&mut db)
            .await
            .unwrap();
        let mut file: serde_json::Value = serde_json::from_str(&record).unwrap();
        let original = old.cache_key();
        let check = || verify(&path, Path::new(LIB), &original, &new);
        assert_eq!(check().await, Ok(None));

        // Same path, times, dimensions and sizes cannot authorize a different input inode.
        assert!(
            verify(
                &path,
                Path::new(LIB),
                &identity(100, 1000).cache_key(),
                &new
            )
            .await
            .is_err()
        );
        std::fs::write(&filename, report(Path::new(LIB), &old, &identity(103, 600))).unwrap();
        assert!(
            check().await.is_err(),
            "a rescan alone cannot attest a later replacement"
        );
        let lines = report(Path::new(LIB), &old, &new);
        std::fs::write(
            &filename,
            lines.replace("Worker[w]:fileVfile", "Worker[other]:fileVfile"),
        )
        .unwrap();
        assert!(
            check().await.is_err(),
            "different workers cannot authorize one replacement"
        );
        std::fs::write(&filename, lines).unwrap();
        sqlx::query("INSERT INTO stagedjsondb VALUES ('active',?)")
            .bind(json!({"source":{"file":LIB}}).to_string())
            .execute(&mut db)
            .await
            .unwrap();
        assert!(check().await.is_err(), "a queued job must hold the source");
        sqlx::query("DELETE FROM stagedjsondb")
            .execute(&mut db)
            .await
            .unwrap();
        file["lastHealthCheckDate"] = json!(199);
        sqlx::query("UPDATE filejsondb SET json_data=?")
            .bind(file.to_string())
            .execute(&mut db)
            .await
            .unwrap();
        assert!(
            check().await.is_err(),
            "a health check before the replacement is stale"
        );
        file["lastHealthCheckDate"] = json!(210);
        sqlx::query("UPDATE filejsondb SET json_data=?")
            .bind(file.to_string())
            .execute(&mut db)
            .await
            .unwrap();
        sqlx::query("DELETE FROM jobsjsondb")
            .execute(&mut db)
            .await
            .unwrap();
        assert!(
            check().await.is_err(),
            "a detached report has no successful job record"
        );
    }

    #[test]
    fn native_nanoseconds_match_without_broadening_timestamp_precision() {
        let stat: Stat =
            serde_json::from_str(r#"{"dev":1,"ino":2,"size":3,"mtimeMs":1797038319758.0059}"#)
                .unwrap();
        assert!(stat.matches("v2:3:1797038319758005791:Some(1):Some(2)"));
        assert!(!stat.matches("v2:3:1797038319758006200:Some(1):Some(2)"));
    }

    #[tokio::test]
    async fn flow_and_scanner_must_each_match_the_original_for_track_omissions() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let library = Path::new(LIB);
        let (mut old, new) = (identity(11, 1000), identity(12, 900));
        old.mtime_ns = "1797175180796809103".into();
        let key = old.cache_key();
        let kept = [0, 1, 2];
        let path = write_mapped_test_job(&base, library, &old, &new, &kept).await;
        let file = base.join("JobReports").join(FP).join(REPORT);
        let log = std::fs::read_to_string(&file).unwrap();
        let scanner_log = log.replace(
            r#""mtimeMs":1797175180796.809"#,
            r#""mtimeMs":1797175180796.8093"#,
        );
        assert_ne!(scanner_log, log);
        std::fs::write(&file, &scanner_log).unwrap();
        assert_eq!(
            verify(&path, library, &key, &new).await,
            Ok(Some(kept.into_iter().collect()))
        );
        let other = scanner_log.replace(
            r#"\"mtimeMs\":1797175180796.809"#,
            r#"\"mtimeMs\":1797175180796.8096"#,
        );
        assert_ne!(other, scanner_log);
        std::fs::write(&file, other).unwrap();
        assert_eq!(verify(&path, library, &key, &new).await, Ok(None));
    }

    #[tokio::test]
    async fn scanner_rounding_requires_matching_published_records_and_exact_files() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let library = Path::new(LIB);
        let (mut old, mut new) = (identity(11, 1000), identity(12, 900));
        old.mtime_ns = "1797175180796809103".into();
        new.mtime_ns = "1797177563674237842".into();
        let key = old.cache_key();
        let path = write_test_job(&base, library, &old, &new).await;
        let report_file = base.join("JobReports").join(FP).join(REPORT);
        let log = std::fs::read_to_string(&report_file).unwrap();
        let scanner_log = log
            .replace("1797175180796.809", "1797175180796.8093")
            .replace("1797177563674.2378", "1797177563674.238");
        assert_ne!(scanner_log, log);
        std::fs::write(&report_file, &scanner_log).unwrap();
        assert!(
            verify(&path, library, &key, &new).await.is_err(),
            "different final snapshots"
        );
        let mut db = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path))
            .await
            .unwrap();
        sqlx::query("UPDATE filejsondb SET json_data=replace(json_data, '1797177563674.2378','1797177563674.238')")
            .execute(&mut db).await.unwrap();
        assert_eq!(verify(&path, library, &key, &new).await, Ok(None));
        let mut changed = new.clone();
        changed.inode = Some(13);
        assert!(verify(&path, library, &key, &changed).await.is_err());
        changed = new.clone();
        changed.mtime_ns = "1797177563674238842".into();
        assert!(verify(&path, library, &key, &changed).await.is_err());
        std::fs::write(
            &report_file,
            scanner_log.replace("1797175180796.8093", "1797175180796.8088"),
        )
        .unwrap();
        assert!(
            verify(&path, library, &key, &new).await.is_err(),
            "arbitrary neighbouring timestamps may not pass"
        );
    }

    #[tokio::test]
    async fn missing_tdarr_database_stays_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("missing.db");
        assert!(
            verify(
                &path,
                Path::new(LIB),
                "v2:1:0:Some(1):Some(7)",
                &identity(19, 5)
            )
            .await
            .is_err()
        );
        assert!(!path.exists());
    }
}
