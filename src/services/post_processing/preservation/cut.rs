//! Independent, rejected NZBGet encodes only. This is intentionally separate
//! from packet preservation and must never establish a Tdarr lineage.
use super::{Policy, coverage, inspect, no_errors, sha256, target, tool};
use std::{path::Path, time::Duration};
use tokio::{
    io::AsyncReadExt,
    process::{Child, ChildStdout},
};

const PIXELS: usize = 160 * 90;
const BYTES: usize = PIXELS * 3 / 2;
const LIMIT: usize = 300_000;

// A routing hint only. An identical opening packet stays on the strict
// preservation path even if some other track is missing.
async fn first_packet(path: &Path) -> Result<String, String> {
    let mut child = tool("ffprobe")
        .args([
            "-select_streams",
            "V:0",
            "-read_intervals",
            "%+#1",
            "-show_packets",
            "-show_data_hash",
            "sha256",
            "-show_entries",
            "packet=data_hash",
            "-of",
            "default=nw=1:nk=1",
            "-i",
        ])
        .arg(path)
        .spawn()
        .map_err(|_| "Cannot inspect encoded video")?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or("Missing video packet output")?
        .take(128);
    let mut raw = String::new();
    let read = async {
        stdout
            .read_to_string(&mut raw)
            .await
            .map_err(|_| "Cannot read video packet".to_owned())
    };
    tokio::try_join!(read, no_errors(child.stderr.take()))?;
    if !child.wait().await.is_ok_and(|s| s.success())
        || !raw.trim().strip_prefix("SHA256:").is_some_and(sha256)
    {
        return Err("Missing or incomplete video packet identity".into());
    }
    Ok(raw.trim().to_ascii_lowercase())
}

pub(in crate::services::post_processing) async fn different_video(
    source: &Path,
    library: &Path,
) -> Result<bool, String> {
    tokio::time::timeout(Duration::from_secs(30), async {
        Ok(first_packet(source).await? != first_packet(library).await?)
    })
    .await
    .map_err(|_| "Video packet check timed out")?
}

fn decoder(path: &Path) -> Result<Child, String> {
    tool("ffmpeg")
        .args([
            "-nostdin",
            "-xerror",
            "-threads",
            "2",
            "-filter_threads",
            "1",
            "-noautorotate",
            "-i",
        ])
        .arg(path)
        .args([
            "-map",
            "0:V:0",
            "-vf",
            "scale=160:90:flags=area,format=yuv420p",
            "-fps_mode",
            "passthrough",
            "-threads",
            "1",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .spawn()
        .map_err(|_| "Cannot start full episode decode".into())
}

async fn frame(pipe: &mut ChildStdout, bytes: &mut [u8]) -> Result<bool, String> {
    if pipe
        .read(&mut bytes[..1])
        .await
        .map_err(|_| "Cannot read video")?
        == 0
    {
        return Ok(false);
    }
    pipe.read_exact(&mut bytes[1..])
        .await
        .map_err(|_| "Incomplete decoded frame")?;
    Ok(true)
}

// Require agreement on every frame, including the credits. A global average
// would hide a short edit or a difference local to one area of the picture.
fn similar(a: &[u8], b: &[u8]) -> bool {
    [0..PIXELS, PIXELS..PIXELS * 5 / 4, PIXELS * 5 / 4..BYTES]
        .into_iter()
        .all(|plane| {
            let mut sum = 0usize;
            for (&x, &y) in a[plane.clone()].iter().zip(&b[plane.clone()]) {
                let diff = x.abs_diff(y);
                if diff > 24 {
                    return false;
                }
                sum += usize::from(diff);
            }
            sum <= 3 * plane.len()
        })
}

fn moving(a: &[u8], b: &[u8]) -> bool {
    let count = PIXELS / 50;
    a[..PIXELS]
        .iter()
        .zip(&b[..PIXELS])
        .filter(|(x, y)| x.abs_diff(**y) > 24)
        .take(count)
        .count()
        == count
}

fn distributed(changes: &[bool]) -> bool {
    let n = changes.len();
    n >= 48
        && (0..3).all(|i| {
            changes[n * i / 3..n * (i + 1) / 3]
                .iter()
                .filter(|v| **v)
                .count()
                >= 4
        })
}

async fn pictures(mut left: ChildStdout, mut right: ChildStdout) -> Result<usize, String> {
    let mut a = vec![0; BYTES];
    let mut b = vec![0; BYTES];
    let mut previous_a = vec![0; BYTES];
    let mut previous_b = vec![0; BYTES];
    let mut count = 0;
    let mut changes = Vec::new();
    loop {
        match tokio::try_join!(frame(&mut left, &mut a), frame(&mut right, &mut b))? {
            (false, false) => break,
            (true, true) if count < LIMIT => (),
            _ => return Err("Unequal or excessive video frame counts".into()),
        }
        if !similar(&a, &b) {
            return Err(format!(
                "Different picture at frame {}. Check the episode and cut",
                count + 1
            ));
        }
        changes.push(count > 0 && moving(&a, &previous_a) && moving(&b, &previous_b));
        std::mem::swap(&mut previous_a, &mut a);
        std::mem::swap(&mut previous_b, &mut b);
        count += 1;
    }
    if !distributed(&changes) {
        return Err("Too little changing video to establish the episode".into());
    }
    Ok(count)
}

async fn compare(source: &Path, library: &Path, policy: &Policy) -> Result<usize, String> {
    let old = inspect(source).await?;
    let new = inspect(library).await?;
    if old
        .attachments
        .iter()
        .any(|a| a[2] != "ttf" && a[2] != "otf")
    {
        return Err("The rejected download contains non-font attachments".into());
    }
    let dimensions = |v: &super::Inventory| {
        let n = |index: usize| {
            v.video[index]
                .as_u64()
                .map(u128::from)
                .ok_or("Missing video dimensions")
        };
        Ok::<_, &str>((n(1)?, n(2)?))
    };
    let (w, h) = dimensions(&old)?;
    let (width, height) = dimensions(&new)?;
    if (old.duration - new.duration).abs() > 0.25
        || old.video[5] != new.video[5]
        || w * height != width * h
    {
        return Err("Different runtime or picture shape. Check the cut".into());
    }
    coverage::verify(library, new.duration, policy).await?;
    let mut left = decoder(source)?;
    let mut right = decoder(library)?;
    let (count, (), ()) = tokio::try_join!(
        pictures(
            left.stdout.take().ok_or("Missing original pictures")?,
            right.stdout.take().ok_or("Missing library pictures")?
        ),
        no_errors(left.stderr.take()),
        no_errors(right.stderr.take())
    )?;
    for mut child in [left, right] {
        if !child.wait().await.is_ok_and(|s| s.success()) {
            return Err("Full episode decode failed".into());
        }
    }

    // Passthrough preserves frame order but rawvideo has no timestamps.
    // Independently verify complete presentation clocks on both inputs.
    let a = target::decode(source, old.duration).await?;
    let b = target::decode(library, new.duration).await?;
    if a.len() != count || b.len() != count {
        return Err("Decoded pictures and frame timestamps disagree".into());
    }
    target::compare_times(&a, &b)?;
    Ok(count)
}

pub(in crate::services::post_processing) async fn verify(
    source: &Path,
    library: &Path,
    policy: &Policy,
) -> Result<usize, String> {
    tokio::time::timeout(Duration::from_secs(900), compare(source, library, policy))
        .await
        .map_err(|_| "Episode comparison timed out")?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn different_encode_needs_motion_in_both_pictures_throughout() {
        let mut a = vec![128; BYTES];
        let mut b = a.clone();
        let static_frame = a.clone();
        a[..PIXELS / 50].fill(112);
        b[..PIXELS / 50].fill(144);
        assert!(similar(&a, &static_frame) && similar(&b, &static_frame));
        assert!(moving(&a, &b));
        assert!(!moving(&static_frame, &static_frame));
        let mut frames = vec![true; 120];
        assert!(distributed(&frames));
        frames[40..].fill(false);
        assert!(!distributed(&frames));
    }
}
