//! Independent, rejected download encodes only. This is intentionally separate
//! from packet preservation and must never establish a Tdarr lineage.
use super::{Policy, coverage, inspect, no_errors, sha256, target, tool};
use std::{path::Path, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Child,
};

mod padding;

#[derive(Debug, serde::Serialize)]
pub(in crate::services::post_processing) struct Comparison {
    pub(in crate::services::post_processing) frames: usize,
    source_minus_library_us: i64,
    source_padding: padding::Edges,
    library_padding: padding::Edges,
}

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
            // Avoid rounding two distinct PTS to the same output tick.
            // The original clocks are checked separately via ffprobe.
            "-enc_time_base:v",
            "1:1000000",
            "-threads",
            "1",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .spawn()
        .map_err(|_| "Cannot start full episode decode".into())
}

async fn frame(pipe: &mut (impl AsyncRead + Unpin), bytes: &mut [u8]) -> Result<bool, String> {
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

// These are only candidates. A second, full-resolution check must confirm
// any excess frames and verify empty audio and subtitle intervals.
fn black(picture: &[u8]) -> bool {
    picture[..PIXELS].iter().all(|v| v.abs_diff(16) <= 1)
        && picture[PIXELS..].iter().all(|v| v.abs_diff(128) <= 1)
}

#[derive(Default)]
struct Alignment {
    frames: usize,
    source: padding::Edges,
    library: padding::Edges,
}

async fn pictures<T: AsyncRead + Unpin>(mut left: T, mut right: T) -> Result<Alignment, String> {
    let mut a = vec![0; BYTES];
    let mut b = vec![0; BYTES];
    let mut previous_a = vec![0; BYTES];
    let mut previous_b = vec![0; BYTES];
    let mut changes = Vec::new();
    let mut alignment = Alignment::default();
    let (mut l, mut r) = tokio::try_join!(frame(&mut left, &mut a), frame(&mut right, &mut b))?;

    // Prefer the original pairing. Encoders can disagree by one or two
    // levels on the first frame of a fade. Never turn that into a skip.
    while l && r && black(&a) && black(&b) && changes.len() < LIMIT {
        changes.push(false);
        (l, r) = tokio::try_join!(frame(&mut left, &mut a), frame(&mut right, &mut b))?;
    }
    if l && r && !similar(&a, &b) {
        while l && black(&a) && alignment.source.leading < LIMIT {
            alignment.source.leading += 1;
            l = frame(&mut left, &mut a).await?;
        }
        while r && black(&b) && alignment.library.leading < LIMIT {
            alignment.library.leading += 1;
            r = frame(&mut right, &mut b).await?;
        }
    }

    // Never resynchronize after the first picture. Only a black suffix
    // beyond the other decoder's EOF can be extra padding.
    let mut first = true;
    while l && r {
        if changes.len() + alignment.source.leading.max(alignment.library.leading) >= LIMIT {
            return Err("Too many frames to compare".into());
        }
        if !similar(&a, &b) {
            return Err(format!(
                "Different picture at frame {}. Check the episode and cut",
                changes.len() + 1
            ));
        }
        changes.push(!first && moving(&a, &previous_a) && moving(&b, &previous_b));
        first = false;
        std::mem::swap(&mut previous_a, &mut a);
        std::mem::swap(&mut previous_b, &mut b);
        (l, r) = tokio::try_join!(frame(&mut left, &mut a), frame(&mut right, &mut b))?;
    }
    for (mut more, pipe, picture, edges) in [
        (l, &mut left, &mut a, &mut alignment.source),
        (r, &mut right, &mut b, &mut alignment.library),
    ] {
        while more {
            if !black(picture) || changes.len() + edges.leading + edges.trailing >= LIMIT {
                return Err("Extra video is not empty black padding".into());
            }
            edges.trailing += 1;
            more = frame(pipe, picture).await?;
        }
    }
    if !distributed(&changes) {
        return Err("Too little changing video to establish the episode".into());
    }
    alignment.frames = changes.len();
    Ok(alignment)
}

impl Alignment {
    fn clocks(self, a: &[u64], b: &[u64], old: f64, new: f64) -> Result<Comparison, String> {
        let (left, source_duration) = self.source.content(a, self.frames, old)?;
        let (right, library_duration) = self.library.content(b, self.frames, new)?;
        if self.source.any() && self.library.any() {
            return Err("Extra frames on opposite ends require review".into());
        }

        if (source_duration - library_duration).abs() > 0.25 {
            return Err("Runtime differs after accounting for padding".into());
        }

        // Accept a single origin shift, plus one Matroska tick of
        // rounding over the entire episode, never cumulative drift.
        let shift = left[0] as i64 - right[0] as i64;
        let (mut lo, mut hi) = (shift, shift);
        for (&x, &y) in left.iter().zip(right) {
            let delta = x as i64 - y as i64;
            lo = lo.min(delta);
            hi = hi.max(delta);
        }
        // Preserve the existing exact-endpoint case, which allows a
        // millisecond of interior rounding in either direction.
        if target::compare_times(left, right).is_err() && hi - lo > 1_000 {
            return Err("Video timing changes within the episode".into());
        }
        Ok(Comparison {
            frames: self.frames,
            source_minus_library_us: shift,
            source_padding: self.source,
            library_padding: self.library,
        })
    }
}

async fn compare(source: &Path, library: &Path, policy: &Policy) -> Result<Comparison, String> {
    let old = inspect(source).await?;
    let new = super::stream_inventory(&super::inspect_streams(library).await?, true)?;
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
    if (old.duration - new.duration).abs() > padding::MAX_SECONDS + 0.25
        || old.video[5] != new.video[5]
        || w * height != width * h
    {
        return Err("Different runtime or picture shape. Check the cut".into());
    }
    coverage::verify(library, new.duration, policy).await?;
    let mut left = decoder(source)?;
    let mut right = decoder(library)?;
    let (alignment, (), ()) = tokio::try_join!(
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
    let proof = alignment.clocks(&a, &b, old.duration, new.duration)?;
    proof.source_padding.verify(source, &old, &a).await?;
    proof.library_padding.verify(library, &new, &b).await?;
    Ok(proof)
}

pub(in crate::services::post_processing) async fn verify(
    source: &Path,
    library: &Path,
    policy: &Policy,
) -> Result<Comparison, String> {
    // This opt-in path decodes both videos twice, once for the picture
    // comparison and again for presentation times. HD transcodes can take
    // longer than 15 minutes on a busy server. Keep a single bounded budget
    // and let the cleanup worker cancel the read-only work on shutdown.
    tokio::time::timeout(
        Duration::from_secs(30 * 60),
        compare(source, library, policy),
    )
    .await
    .map_err(|_| "Episode comparison timed out")?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn different_encode_never_resyncs_on_a_fade_or_an_interior_black_frame() {
        let single = |luma| {
            let mut out = vec![128; BYTES];
            out[..PIXELS].fill(luma);
            out
        };
        let mut a = single(16);
        let mut b = a.clone();
        a.extend(single(17));
        b.extend(single(18));
        for n in 0..50 {
            let picture = single(if n % 2 == 0 { 80 } else { 160 });
            a.extend(&picture);
            b.extend(&picture);
        }
        let proof = pictures(a.as_slice(), b.as_slice()).await.unwrap();
        assert_eq!(proof.frames, 52);
        assert!(!proof.source.any() && !proof.library.any());
        b.extend(single(80));
        assert!(pictures(a.as_slice(), b.as_slice()).await.is_err());
        b.truncate(a.len());
        b.splice(21 * BYTES..21 * BYTES, single(16));
        assert!(pictures(a.as_slice(), b.as_slice()).await.is_err());
    }

    #[test]
    fn different_encode_accepts_one_origin_with_rounding_but_not_drift() {
        let shifted = [43_000, 84_000, 126_000, 167_000];
        let reference = [0, 42_000, 83_000, 125_000];
        let check = |a: &[u64], b: &[u64]| {
            Alignment {
                frames: 4,
                ..Default::default()
            }
            .clocks(a, b, 0.21, 0.21)
        };
        assert!(target::compare_times(&shifted, &reference).is_err());
        assert!(check(&[0, 41_000, 79_000, 120_000], &[0, 40_000, 80_000, 120_000]).is_ok());
        assert_eq!(
            check(&shifted, &reference).unwrap().source_minus_library_us,
            43_000
        );
        assert_eq!(
            check(&reference, &shifted).unwrap().source_minus_library_us,
            -43_000
        );
        assert!(check(&shifted[..3], &reference).is_err());
        assert!(check(&[43_000, 84_000, 128_000, 167_000], &reference).is_err());
        assert!(check(&[43_000, 85_000, 127_000, 170_000], &reference).is_err());
    }

    #[test]
    fn different_encode_limits_all_padding_and_rejects_opposing_edges() {
        let t: Vec<_> = (0..200).map(|i| i * 40_000).collect();
        let head_tail = |h, t| padding::Edges {
            leading: h,
            trailing: t,
        };
        let check = |src, lib, frames, b: &[u64]| {
            Alignment {
                frames,
                source: src,
                library: lib,
            }
            .clocks(&t, b, 8., b.len() as f64 * 0.04)
        };
        assert!(check(head_tail(75, 75), head_tail(0, 0), 50, &t[..50]).is_ok());
        assert!(check(head_tail(76, 75), head_tail(0, 0), 49, &t[..49]).is_err());
        assert!(check(head_tail(5, 0), head_tail(0, 5), 195, &t).is_err());
        assert!(check(head_tail(2, 2), head_tail(0, 0), 197, &t[..197]).is_err());
    }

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
