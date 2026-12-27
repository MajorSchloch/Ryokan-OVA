//! Shared read strategy only. Worker and importer each open the file themselves,
//! prove its identity, and compute a fresh digest. No shared verification state.
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read};

const CHUNK: usize = 512 * 1024;
const WINDOW: u64 = 2 * 1024 * 1024;

/// One sequential reader. Keep at most two windows of explicit hints outstanding.
/// Hints are advisory: unsupported filesystems still take the same checked read path.
pub(crate) fn checksum(
    mut input: &File,
    expected: u64,
    mut cancelled: impl FnMut() -> io::Result<bool>,
) -> io::Result<String> {
    #[cfg(target_os = "linux")]
    use rustix::fs::{Advice, fadvise};
    #[cfg(target_os = "linux")]
    let _ = fadvise(input, 0, None, Advice::Sequential);

    let mut buffer = vec![0; CHUNK];
    let mut digest = Sha256::new();
    let mut count = 0;
    let mut hinted = 0u64;
    loop {
        if count + WINDOW >= hinted && hinted < expected {
            if cancelled()? {
                return Err(io::Error::other("Receive-only verification was cancelled"));
            }
            let len = (expected - hinted).min(WINDOW);
            #[cfg(target_os = "linux")]
            let _ = fadvise(
                input,
                hinted,
                std::num::NonZeroU64::new(len),
                Advice::WillNeed,
            );
            hinted += len;
        }
        let n = match input.read(&mut buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if n == 0 {
            break;
        }
        count += n as u64;
        if count > expected {
            break;
        }
        digest.update(&buffer[..n]);
    }
    if count != expected {
        return Err(io::Error::other("File size changed during verification"));
    }
    Ok(hex::encode(digest.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, Write};

    #[test]
    fn receive_only_checks_the_last_partial_chunk_and_exact_length() {
        let mut file = tempfile::tempfile().unwrap();
        let mut bytes = vec![0x5a; 5 * CHUNK + 7];
        let len = bytes.len() as u64;
        bytes[5 * CHUNK + 6] = 0x7d;
        file.write_all(&bytes).unwrap();
        file.rewind().unwrap();
        let digest = checksum(&file, len, || Ok(false)).unwrap();
        assert_eq!(digest, hex::encode(Sha256::digest(&bytes)));
        for wrong in [len - 1, len + 1] {
            file.rewind().unwrap();
            assert!(checksum(&file, wrong, || Ok(false)).is_err());
        }
        file.seek(io::SeekFrom::End(-1)).unwrap();
        file.write_all(&[0x5a]).unwrap();
        file.rewind().unwrap();
        assert_ne!(digest, checksum(&file, len, || Ok(false)).unwrap());
    }

    #[test]
    fn receive_only_cancellation_interrupts_a_large_file() {
        let mut file = tempfile::tempfile().unwrap();
        file.set_len(4 * WINDOW).unwrap();
        let mut polls = 0;
        let result = checksum(&file, 4 * WINDOW, || {
            polls += 1;
            Ok(polls == 3)
        });
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        assert!(file.stream_position().unwrap() < 4 * WINDOW);
    }
}
