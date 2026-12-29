use anyhow::{Context, Result, ensure};
use librqbit::{
    AddTorrent, AddTorrentOptions, ByteBuf, Session, SessionOptions, torrent_from_bytes_ext,
};
use serde::{Deserialize, Serialize};
mod payload;
mod progress;
mod schedule;
use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    fs::{self, File},
    io::{self, Read, Write},
    net::SocketAddr,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SelectedFile {
    index: usize,
    name: String,
    size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
    info_hash: String,
    files: Vec<SelectedFile>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HeaderPause {
    request: Request,
    uploaded_bytes: u64,
}

fn header_pause_requested(job: &Path, input: &[u8]) -> bool {
    read_regular(&job.join("header-pause.json"), 1024 * 1024).is_ok_and(|bytes| bytes == input)
}

#[derive(Serialize, Deserialize)]
struct VerifiedFile {
    #[serde(flatten)]
    file: SelectedFile,
    sha256: String,
}

#[derive(Serialize, Deserialize)]
struct ResultReceipt {
    info_hash: String,
    files: Vec<VerifiedFile>,
    uploaded_bytes: u64,
}

fn read_regular(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_file() && metadata.nlink() == 1,
        "expected a private regular file"
    );
    ensure!(metadata.len() <= limit, "input exceeds size limit");
    let mut bytes = Vec::new();
    File::open(path)?.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == metadata.len(),
        "input changed during read"
    );
    Ok(bytes)
}

fn publish(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("missing parent")?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(path)?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

fn segment(raw: &[u8]) -> Result<&str> {
    let value = std::str::from_utf8(raw)?;
    ensure!(
        !value.is_empty()
            && !matches!(value, "." | "..")
            && !value.contains(['/', '\\', ':'])
            && !value.chars().any(char::is_control),
        "unsafe native filename"
    );
    Ok(value)
}

struct Manifest {
    root: String,
    info_only: Vec<u8>,
    regular: HashSet<PathBuf>,
    dirs: HashSet<PathBuf>,
}

fn validate(bytes: &[u8], request: &Request) -> Result<Manifest> {
    let parsed = torrent_from_bytes_ext::<ByteBuf>(bytes)?;
    ensure!(
        parsed.meta.info_hash.as_string() == request.info_hash,
        "source info hash mismatch"
    );
    let info = parsed.meta.info;
    ensure!(
        !info.private,
        "private torrents require a different discovery method"
    );
    ensure!(
        info.length.is_none() && info.symlink_path.is_none() && info.attr.is_none(),
        "expected a plain multi-file torrent"
    );
    let root = segment(info.name.as_ref().context("missing torrent root")?.as_ref())?.to_owned();
    let files = info.files.context("missing torrent file manifest")?;
    ensure!(
        !files.is_empty() && files.len() <= 16384,
        "invalid file count"
    );
    ensure!(
        !request.files.is_empty() && request.files.len() <= files.len(),
        "invalid selection"
    );
    let mut regular = HashSet::new();
    let mut dirs = HashSet::new();
    let mut native = Vec::with_capacity(files.len());
    let mut total = 0u64;
    for f in files {
        ensure!(
            f.attr.is_none() && f.symlink_path.is_none() && !f.path.is_empty() && f.path.len() < 64,
            "padding, links or unsafe file paths in manifest"
        );
        let mut path = PathBuf::from(&root);
        for component in &f.path {
            dirs.insert(path.clone());
            path.push(segment(component.as_ref())?);
        }
        ensure!(regular.insert(path.clone()), "duplicate native path");
        total = total
            .checked_add(f.length)
            .context("torrent size overflow")?;
        native.push((path, f.length));
    }
    ensure!(dirs.is_disjoint(&regular), "file collides with directory");
    ensure!(
        (16384..=64 * 1024 * 1024).contains(&info.piece_length)
            && total > 0
            && total.div_ceil(info.piece_length as u64) == (info.pieces.len() / 20) as u64
            && info.pieces.len() % 20 == 0,
        "invalid piece manifest"
    );
    let mut seen = HashSet::new();
    for f in &request.files {
        let (path, size) = native.get(f.index).context("invalid native index")?;
        ensure!(
            seen.insert(f.index) && path.to_str() == Some(&f.name) && *size == f.size && *size > 0,
            "selected index, path or size mismatch"
        );
    }
    // Only the info dictionary is authenticated by a v1 info hash. In particular,
    // never let an announce URL or web seed from a downloaded manifest select a network endpoint.
    let mut info_only = b"d4:info".to_vec();
    info_only.extend_from_slice(parsed.info_bytes.as_ref());
    info_only.push(b'e');
    Ok(Manifest {
        root,
        info_only,
        regular,
        dirs,
    })
}

fn inspect_tree(output: &Path, relative: &Path, manifest: &Manifest) -> Result<()> {
    for entry in fs::read_dir(output.join(relative))? {
        let entry = entry?;
        let path = relative.join(entry.file_name());
        let meta = fs::symlink_metadata(entry.path())?;
        if meta.is_dir() {
            ensure!(
                manifest.dirs.contains(&path),
                "unexpected staging directory"
            );
            inspect_tree(output, &path, manifest)?;
        } else {
            ensure!(
                meta.is_file() && meta.nlink() == 1 && manifest.regular.contains(&path),
                "unexpected file or link in staging"
            );
        }
    }
    Ok(())
}

fn verify_files(job: &Path, output: &Path, request: &Request) -> Result<Vec<VerifiedFile>> {
    request
        .files
        .iter()
        .map(|f| {
            let path = output.join(&f.name);
            let meta = fs::symlink_metadata(&path)?;
            ensure!(
                meta.is_file() && meta.nlink() == 1 && meta.len() == f.size,
                "unexpected completed file"
            );
            let completed = File::open(&path)?;
            let unchanged = |other: fs::Metadata| {
                other.is_file()
                    && other.nlink() == 1
                    && other.len() == meta.len()
                    && other.dev() == meta.dev()
                    && other.ino() == meta.ino()
                    && (other.ctime(), other.ctime_nsec()) == (meta.ctime(), meta.ctime_nsec())
            };
            ensure!(
                unchanged(completed.metadata()?),
                "completed file changed before verification"
            );
            let sha256 = payload::checksum(&completed, f.size, || cancelled(job))?;
            completed.sync_all()?;
            ensure!(
                unchanged(fs::symlink_metadata(&path)?),
                "file changed during verification"
            );
            Ok(VerifiedFile {
                file: f.clone(),
                sha256,
            })
        })
        .collect()
}

fn hold(path: &Path, hash: Option<&str>, error: anyhow::Error) -> anyhow::Error {
    let receipt =
        serde_json::json!({"info_hash": hash, "reason": error.to_string(), "retryable": false});
    if let Err(write_error) = publish(path, receipt.to_string().as_bytes()) {
        return error.context(format!(
            "could not record permanent verification failure ({write_error})"
        ));
    }
    error
}

fn marker_exists(path: &Path) -> io::Result<bool> {
    // Only the presence of this entry matters. Never follow a link in the marker.
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn cancelled(job: &Path) -> io::Result<bool> {
    marker_exists(&job.join("cancelled"))
}

async fn wait_for_cancel(job: &Path) -> io::Result<()> {
    loop {
        if cancelled(job)? {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn run(job: &Path, local_peers: Vec<SocketAddr>) -> Result<()> {
    ensure!(
        job.is_absolute() && job.parent().and_then(Path::file_name) == Some(OsStr::new("jobs")),
        "expected an absolute jobs/<id> directory"
    );
    let id = job
        .file_name()
        .and_then(OsStr::to_str)
        .context("missing job ID")?;
    ensure!(valid_job_id(id), "invalid job ID");
    if !job.try_exists()? {
        return Ok(());
    }
    ensure!(
        job.canonicalize()? == job && fs::symlink_metadata(job)?.is_dir(),
        "unsafe job directory"
    );
    let lock = File::open(job)?;
    match lock.try_lock() {
        Ok(()) => (),
        Err(fs::TryLockError::WouldBlock) => return Ok(()),
        Err(fs::TryLockError::Error(e)) => return Err(e.into()),
    }
    let input = job.join("request.json");
    let torrent = job.join("source.torrent");
    if cancelled(job)? || !input.try_exists()? || !torrent.try_exists()? {
        return Ok(());
    }
    let error = job.join("error.json");
    if error.try_exists()? {
        anyhow::bail!("job was held during source verification");
    }
    let input_bytes = read_regular(&input, 1024 * 1024)?;
    let source_bytes = read_regular(&torrent, 8 * 1024 * 1024)?;
    let request: Request = serde_json::from_slice(&input_bytes).map_err(|e| {
        hold(
            &error,
            None,
            anyhow::Error::new(e).context("invalid request"),
        )
    })?;
    let manifest =
        validate(&source_bytes, &request).map_err(|e| hold(&error, Some(&request.info_hash), e))?;
    let output = job.join("output");
    let staging = job.join("staging");
    let binding = job.join("selection.json");
    if binding.try_exists()? {
        let saved: Request = serde_json::from_slice(&read_regular(&binding, 1024 * 1024)?)?;
        ensure!(saved == request, "refusing to change a started job");
    } else {
        ensure!(
            [&staging, &output].iter().all(
                |p| fs::symlink_metadata(p).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            ),
            "staging already exists without an ownership record"
        );
        publish(&binding, &serde_json::to_vec(&request)?)?;
    }
    let result = job.join("result.json");
    if result.try_exists()? {
        let saved: ResultReceipt =
            serde_json::from_slice(&read_regular(&result, 2 * 1024 * 1024)?)?;
        ensure!(
            saved.info_hash == request.info_hash
                && saved.uploaded_bytes == 0
                && saved.files.iter().map(|f| &f.file).eq(&request.files),
            "inconsistent result"
        );
        return Ok(());
    }
    let ack = job.join("header-paused.json");
    if marker_exists(&ack)? {
        let saved: HeaderPause = serde_json::from_slice(&read_regular(&ack, 2 << 20)?)?;
        ensure!(
            saved.request == request && saved.uploaded_bytes == 0,
            "inconsistent header pause"
        );
        return Ok(());
    }
    let previous = schedule::previous(job, &request)?;
    let cooling_down = previous
        .as_ref()
        .and_then(|p| p.retry_at)
        .is_some_and(|t| t > schedule::now());
    if cooling_down && !header_pause_requested(job, &input_bytes) {
        return Ok(());
    }
    if output.try_exists()? {
        ensure!(
            fs::symlink_metadata(&output)?.is_dir(),
            "unsafe staging root"
        );
        ensure!(
            !staging.try_exists()?,
            "both committed and incomplete staging exist"
        );
        fs::rename(&output, &staging)?;
    }
    if staging.try_exists()? {
        ensure!(
            fs::symlink_metadata(&staging)?.is_dir(),
            "unsafe private staging"
        );
        inspect_tree(&staging, Path::new(""), &manifest)?;
    } else {
        fs::create_dir(&staging)?;
    }
    let transfer_started = Instant::now();
    let session = Session::new_with_opts(
        staging.clone(),
        SessionOptions {
            disable_upload: true,
            disable_dht: !local_peers.is_empty(),
            disable_dht_persistence: true,
            ..Default::default()
        },
    )
    .await?;
    let indices: Vec<usize> = request.files.iter().map(|file| file.index).collect();
    let expected_paths = manifest.regular;
    let added = session
        .add_torrent(
            AddTorrent::from_bytes(manifest.info_only),
            Some(AddTorrentOptions {
                paused: true,
                overwrite: true,
                only_files: Some(indices.clone()),
                sub_folder: Some(manifest.root),
                disable_trackers: true,
                initial_peers: Some(local_peers),
                ..Default::default()
            }),
        )
        .await?;
    let handle = added
        .into_handle()
        .context("missing native torrent handle")?;
    ensure!(
        handle.info_hash().as_string() == request.info_hash && handle.only_files() == Some(indices),
        "native torrent identity or selection changed"
    );
    let mut header_paused = false;
    let mut live_meter = None;
    let transfer = async {
        handle.wait_until_initialized().await?;
        if cancelled(job)? {
            return Ok(None);
        }
        let selected = |progress: &[u64]| {
            request
                .files
                .iter()
                .try_fold(0u64, |sum, f| {
                    let bytes = *progress.get(f.index)?;
                    (bytes <= f.size).then_some(())?;
                    sum.checked_add(bytes)
                })
                .context("missing or invalid selected piece counts")
        };
        let initial = handle.stats();
        let checked = selected(&initial.file_progress)?;
        // A restart rechecks the partial pieces while still paused. Never
        // contact a peer to acknowledge a pending request, even on cooldown.
        if !initial.finished && checked > 0 && header_pause_requested(job, &input_bytes) {
            header_paused = true;
            return Ok(None);
        }
        if cooling_down {
            return Ok(None);
        }
        let mut turn = schedule::Turn::new(&request, previous, checked);
        session.unpause(&handle).await?;
        let started = Instant::now();
        let mut tick = tokio::time::interval(Duration::from_secs(10));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let done = handle.wait_until_completed();
        tokio::pin!(done);
        loop {
            tokio::select! {
                biased;
                outcome = &mut done => {
                    outcome?;
                    return Ok::<_, anyhow::Error>(Some(handle.stats()));
                }
                _ = tick.tick() => {
                    let stats = handle.stats();
                    ensure!(stats.uploaded_bytes == 0 && stats.error.is_none(), "transfer safety check failed");
                    if stats.finished { continue; }
                    let received = stats.live.context("missing transfer stats")?.snapshot.fetched_bytes;
                    let yield_turn = turn.sample(started.elapsed().as_secs(), schedule::now(),
                        selected(&stats.file_progress)?, received);
                    if turn.status.checked > 0 && header_pause_requested(job, &input_bytes) {
                        // Paused stats omit the live upload counter. Keep it
                        // through session shutdown for the final safety check.
                        live_meter = Some(handle.live().context("missing live upload meter")?);
                        header_paused = true;
                    }
                    if yield_turn || header_paused {
                        session.pause(&handle).await?;
                        let paused = handle.stats();
                        ensure!(paused.uploaded_bytes == 0 && paused.error.is_none(), "unsafe transfer pause");
                        turn.status.checked = selected(&paused.file_progress)?;
                        turn.status.partial |= turn.status.checked > 0;
                    }
                    schedule::save(job, &turn.status)?;
                    if header_paused {
                        return Ok(None);
                    }
                    if yield_turn {
                        eprintln!("Receive-only job {id} yielded checked={} idle_turns={} retry_at={:?} alternate_window={}",turn.status.checked,turn.status.idle_turns,turn.status.retry_at,turn.status.can_rotate(schedule::now()));
                        return Ok(None);
                    }
                }
            }
        }
    };
    let completed = tokio::select! {
        biased;
        stopped = wait_for_cancel(job) => {
            stopped?;
            None
        }
        outcome = transfer => outcome?,
    };
    session.stop().await;
    if header_paused && !cancelled(job)? {
        let paused = handle.stats();
        let uploaded_bytes =
            live_meter.map_or(paused.uploaded_bytes, |live| live.get_uploaded_bytes());
        ensure!(
            uploaded_bytes == 0
                && paused.uploaded_bytes == 0
                && paused.error.is_none()
                && matches!(paused.state, librqbit::TorrentStatsState::Paused),
            "unsafe header pause"
        );
        ensure!(
            read_regular(&input, 1024 * 1024)? == input_bytes
                && read_regular(&torrent, 8 * 1024 * 1024)? == source_bytes
                && serde_json::from_slice::<Request>(&read_regular(&binding, 1024 * 1024)?)?
                    == request,
            "header pause binding changed"
        );
        if !cancelled(job)? && header_pause_requested(job, &input_bytes) {
            publish(
                &ack,
                &serde_json::to_vec(&HeaderPause {
                    request,
                    uploaded_bytes,
                })?,
            )?;
        }
        return Ok(());
    }
    let Some(stats) = completed else {
        return Ok(());
    };
    if cancelled(job)? {
        return Ok(());
    }
    ensure!(
        stats.finished
            && stats.error.is_none()
            && stats.uploaded_bytes == 0
            && request
                .files
                .iter()
                .all(|f| stats.file_progress.get(f.index) == Some(&f.size)),
        "native completion, selection or upload check failed"
    );
    let transfer_ms = transfer_started.elapsed().as_millis();
    let verify_started = Instant::now();
    let files = verify_files(job, &staging, &request)?;
    eprintln!(
        "Receive-only job {id} files={} bytes={} transfer_and_pieces_ms={transfer_ms} checksum_and_sync_ms={}",
        files.len(),
        files.iter().map(|f| f.file.size).sum::<u64>(),
        verify_started.elapsed().as_millis()
    );
    if cancelled(job)? {
        return Ok(());
    }
    // Adjacent files can share a BEP3 piece. Only selected files leave private staging.
    let selected: HashSet<_> = request.files.iter().map(|f| Path::new(&f.name)).collect();
    for path in expected_paths {
        if !selected.contains(path.as_path()) {
            match fs::remove_file(staging.join(path)) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
    }
    if cancelled(job)? {
        return Ok(());
    }
    fs::rename(&staging, &output)?;
    if cancelled(job)? {
        return Ok(());
    }
    publish(
        &result,
        &serde_json::to_vec(&ResultReceipt {
            info_hash: request.info_hash,
            files,
            uploaded_bytes: stats.uploaded_bytes,
        })?,
    )
}

fn watch(spool: &Path, once: bool) -> Result<()> {
    ensure!(
        spool.is_absolute() && spool.canonicalize()? == spool && spool.is_dir(),
        "expected an existing private spool directory"
    );
    let executable = std::env::current_exe()?;
    let jobs = spool.join("jobs");
    let mut retry_at = HashMap::new();
    loop {
        match fs::symlink_metadata(&jobs) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
            Ok(md) => {
                ensure!(md.is_dir(), "unsafe jobs directory");
                let mut ready = Vec::new();
                for entry in fs::read_dir(&jobs)? {
                    let entry = entry?;
                    let path = entry.path();
                    let name = entry.file_name();
                    if !entry.file_type()?.is_dir()
                        || !name.to_str().is_some_and(valid_job_id)
                        || !path.join("request.json").is_file()
                        || !path.join("source.torrent").is_file()
                        || cancelled(&path)?
                        || path.join("result.json").exists()
                        || path.join("error.json").exists()
                        || marker_exists(&path.join("header-paused.json"))?
                    {
                        continue;
                    }
                    ready.push(path);
                }
                ready.sort();
                retry_at.retain(|path, _| ready.binary_search(path).is_ok());
                for job in ready {
                    if retry_at.get(&job).is_some_and(|t| *t > Instant::now()) {
                        continue;
                    }
                    // Avoid starting children during a persisted cooldown. The child
                    // rechecks the full binding and deadline under its directory lock.
                    if let Ok(bytes) = read_regular(&job.join("progress.json"), 2 << 20)
                        && let Ok(p) = serde_json::from_slice::<progress::Progress>(&bytes)
                        && p.valid(&p.request, schedule::now())
                        && p.retry_at.is_some_and(|t| t > schedule::now())
                        && !fs::symlink_metadata(job.join("header-pause.json"))
                            .is_ok_and(|m| m.is_file() && m.nlink() == 1)
                    {
                        continue;
                    }
                    let mut child = Command::new(&executable).arg(&job).spawn()?;
                    let started = Instant::now();
                    let success = loop {
                        if let Some(status) = child.try_wait()? {
                            break status.success();
                        }
                        // Emergency bound for a wedged initializer, transfer or verifier.
                        if started.elapsed() >= Duration::from_secs(5400) {
                            child.kill()?;
                            child.wait()?;
                            eprintln!(
                                "Receive watchdog expired for {:?}; partial pieces stay in staging",
                                job.file_name()
                            );
                            break false;
                        }
                        thread::sleep(Duration::from_secs(1));
                    };
                    if !success {
                        retry_at.insert(job, Instant::now() + Duration::from_secs(300));
                    }
                }
            }
        }
        if once {
            return Ok(());
        }
        thread::sleep(Duration::from_secs(30));
    }
}

fn valid_job_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let job = args
        .next()
        .context("usage: ryokan-receive-only /spool/jobs/<job-id>")?;
    if job == "--watch" || job == "--scan-once" {
        let spool = args.next().context("expected spool root")?;
        ensure!(args.next().is_none(), "unexpected scanner argument");
        return watch(Path::new(&spool), job == "--scan-once");
    }
    #[cfg(feature = "loopback-fixture")]
    let peers = args
        .by_ref()
        .map(|value| {
            let peer: SocketAddr = value.to_str().context("peer encoding")?.parse()?;
            ensure!(peer.ip().is_loopback(), "test peers must be loopback");
            Ok(peer)
        })
        .collect::<Result<Vec<_>>>()?;
    #[cfg(not(feature = "loopback-fixture"))]
    let peers = Vec::new();
    ensure!(args.next().is_none(), "unexpected argument");
    run(Path::new(&job), peers).await
}
