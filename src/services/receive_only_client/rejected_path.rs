//! A preflight failure is only recoverable if we can reproduce it from the
//! exact source and prove that the receiver never started the transfer.
use super::*;
use std::fs::File;

pub(in crate::services) async fn guard(
    key: &str,
    proof: &BoundSourceProof,
) -> Result<File, String> {
    let dir = receive_only::job_path(key)?;
    let (key, proof) = (key.to_owned(), proof.clone());
    tokio::task::spawn_blocking(move || verify(&dir, &key, &proof))
        .await
        .map_err(|e| e.to_string())?
}

fn verify(dir: &Path, key: &str, proof: &BoundSourceProof) -> Result<File, String> {
    checked_path(dir)?;
    let lock = File::open(dir).map_err(|e| e.to_string())?;
    lock.try_lock().map_err(|_| "Receiver still active")?;
    // The worker writes selection.json before starting a session. Even an
    // empty staging directory, a cancellation or an unknown entry is a hold.
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        if !matches!(
            entry.file_name().to_str(),
            Some("source.torrent" | "request.json" | "error.json")
        ) {
            return Err("Cannot confirm a pre-transfer rejection".into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if entry.metadata().map_err(|e| e.to_string())?.nlink() != 1 {
                return Err("Shared receiver metadata".into());
            }
        }
    }
    let (_, request) = saved_request(key, proof, dir)?;
    let error = read_metadata_file(&dir.join("error.json"), 4096)?;
    if !proof.origin()?.is_automatic()
        || hold_reason(&error, &request.info_hash)? != receive_only::filename::UNSAFE
        || !proof.published_files.iter().any(|name| {
            name.split('/')
                .any(|part| !receive_only::filename::valid(part))
        })
    {
        return Err("Receiver path rejection could not be reproduced".into());
    }
    Ok(lock)
}
