//! Only unmatched boundary frames can be padding. The reduced picture
//! comparison identifies candidates but cannot prove they are empty.
use super::super::{Inventory, no_errors, tool};
use std::{collections::BTreeSet, path::Path};
use tokio::{io::AsyncReadExt, process::Command};

pub(super) const MAX_SECONDS: f64 = 6.0;

#[derive(Default, Debug, serde::Serialize)]
pub(super) struct Edges {
    pub(super) leading: usize,
    pub(super) trailing: usize,
}

impl Edges {
    pub(super) fn any(&self) -> bool {
        self.leading != 0 || self.trailing != 0
    }

    pub(super) fn content<'a>(
        &self,
        times: &'a [u64],
        frames: usize,
        duration: f64,
    ) -> Result<(&'a [u64], f64), String> {
        if frames < 2
            || times.len() > super::LIMIT
            || times.len() != self.leading + frames + self.trailing
        {
            return Err("Decoded pictures and frame timestamps disagree".into());
        }
        let content = &times[self.leading..times.len() - self.trailing];
        let head = (content[0] - times[0]) as f64 / 1e6;
        let tail = if self.trailing > 0 {
            duration - times[times.len() - self.trailing] as f64 / 1e6
        } else {
            0.0
        };
        if self.any() && times[times.len() - 1] as f64 / 1e6 >= duration {
            return Err("Video extends beyond the declared padding interval".into());
        }
        if head + tail > MAX_SECONDS {
            return Err("Extra black frames exceed the padding limit".into());
        }
        Ok((content, duration - head - tail))
    }

    pub(super) async fn verify(
        &self,
        path: &Path,
        media: &Inventory,
        times: &[u64],
    ) -> Result<(), String> {
        if !self.any() {
            return Ok(());
        }
        let stop = times.len() - self.trailing;
        let start = if self.leading > 0 {
            times[self.leading] as f64 / 1e6
        } else {
            0.0
        };
        let end = if self.trailing > 0 {
            times[stop] as f64 / 1e6
        } else {
            media.duration
        };
        if media
            .chapters
            .iter()
            .any(|(a, b, _)| *b <= start || *a >= end)
        {
            return Err("Separate chapter in possible padding".into());
        }

        // Select by decoded frame index, without seeking, resizing or
        // applying display rotation. Inspect all three planes.
        let filter = format!(
            "select='lt(n,{})+gte(n,{stop})',format=yuv444p,signalstats,metadata=print:file=-",
            self.leading
        );
        let mut video = decode(path);
        video.args([
            "-map",
            "0:V:0",
            "-vf",
            &filter,
            "-fps_mode",
            "passthrough",
            "-enc_time_base:v",
            "1:1000000",
            "-f",
            "null",
            "-",
        ]);
        let stats = evidence(video, 2 << 20).await?;
        if !black_frames(&stats, self.leading + self.trailing) {
            return Err("Possible padding contains picture detail".into());
        }
        let subtitles: BTreeSet<_> = media
            .tracks
            .iter()
            .filter(|t| t.kind == "subtitle")
            .map(|t| t.index)
            .collect();
        if !subtitles.is_empty() {
            let mut cues = tool("ffprobe");
            cues.args([
                "-select_streams",
                "s",
                "-show_packets",
                "-show_entries",
                "packet=stream_index,pts_time,duration_time",
                "-of",
                "csv=p=0",
                "-i",
            ])
            .arg(path);
            let packets = evidence(cues, 4 << 20).await?;
            if !inside(&packets, &subtitles, start, end) {
                return Err("Subtitle cues in possible padding or unknown cue timing".into());
            }
        }
        // Decode every channel of every soundtrack. Never infer silence
        // from the language tag or a quiet mixdown.
        for track in media.tracks.iter().filter(|t| t.kind == "audio") {
            let channels = track.properties[3]
                .as_u64()
                .ok_or("Unknown audio channels")?;
            let rate = track.properties[5]
                .as_str()
                .and_then(|v| v.parse::<u32>().ok())
                .filter(|v| *v > 0)
                .ok_or("Unknown audio rate")?;
            for (filter, seconds) in [
                (format!("atrim=end={start:.6}"), start),
                (format!("atrim=start={end:.6}"), media.duration - end),
            ] {
                if seconds <= 0.0 {
                    continue;
                }
                let mut audio = decode(path);
                audio.args([
                    "-map",
                    &format!("0:{}", track.index),
                    "-af",
                    &filter,
                    "-c:a",
                    "pcm_f32le",
                    "-f",
                    "f32le",
                    "pipe:1",
                ]);
                let pcm = evidence(audio, 32 << 20).await?;
                let span = pcm.len() as f64 / (4.0 * channels as f64 * f64::from(rate));
                if pcm.is_empty()
                    || (span - seconds).abs() > 0.003
                    || pcm.len() % 4 != 0
                    || pcm
                        .chunks_exact(4)
                        .any(|s| f32::from_le_bytes([s[0], s[1], s[2], s[3]]) != 0.0)
                {
                    return Err("Audio in possible padding or incomplete silence evidence".into());
                }
            }
        }
        Ok(())
    }
}

fn decode(path: &Path) -> Command {
    let mut cmd = tool("ffmpeg");
    cmd.args([
        "-nostdin",
        "-xerror",
        "-threads",
        "2",
        "-filter_threads",
        "1",
        "-copyts",
        "-noautorotate",
        "-i",
    ])
    .arg(path);
    cmd
}

async fn evidence(mut cmd: Command, limit: u64) -> Result<Vec<u8>, String> {
    let mut child = cmd.spawn().map_err(|_| "Cannot inspect edge padding")?;
    let mut pipe = child
        .stdout
        .take()
        .ok_or("Missing padding evidence")?
        .take(limit + 1);
    let mut data = Vec::new();
    let read = async {
        pipe.read_to_end(&mut data)
            .await
            .map_err(|_| "Incomplete padding evidence".to_owned())?;
        if data.len() as u64 > limit {
            return Err("Padding evidence exceeds limit".to_owned());
        }
        Ok(())
    };
    tokio::try_join!(read, no_errors(child.stderr.take()))?;
    if !child.wait().await.is_ok_and(|s| s.success()) {
        return Err("Padding check failed".into());
    }
    Ok(data)
}

fn black_frames(bytes: &[u8], expected: usize) -> bool {
    let Ok(data) = std::str::from_utf8(bytes) else {
        return false;
    };
    let mut frames = data.split("frame:").skip(1);
    let valid = (0..expected).all(|_| {
        frames.next().is_some_and(|frame| {
            ["YMIN", "YMAX", "UMIN", "UMAX", "VMIN", "VMAX"]
                .iter()
                .all(|key| {
                    let mut values = frame.lines().filter_map(|line| {
                        line.strip_prefix("lavfi.signalstats.")?
                            .strip_prefix(key)?
                            .strip_prefix('=')
                    });
                    let neutral = if key.starts_with('Y') { 16 } else { 128 };
                    values
                        .next()
                        .and_then(|v| v.parse::<u8>().ok())
                        .is_some_and(|v| v.abs_diff(neutral) <= 1)
                        && values.next().is_none()
                })
        })
    });
    valid && frames.next().is_none()
}

fn inside(bytes: &[u8], tracks: &BTreeSet<u64>, start: f64, end: f64) -> bool {
    let Ok(data) = std::str::from_utf8(bytes) else {
        return false;
    };
    let mut seen = BTreeSet::new();
    for line in data.lines() {
        let Some((id, times)) = line.split_once(',') else {
            return false;
        };
        let Some((pts, duration)) = times.split_once(',') else {
            return false;
        };
        let (Ok(id), Ok(t), Ok(d)) = (
            id.parse::<u64>(),
            pts.parse::<f64>(),
            duration.parse::<f64>(),
        ) else {
            return false;
        };
        if !(tracks.contains(&id) && t >= start && d > 0.0 && t + d <= end) {
            return false;
        }
        seen.insert(id);
    }
    &seen == tracks
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn different_encode_needs_complete_cues_and_the_entire_padding_interval() {
        let check = |bytes: &[u8]| inside(bytes, &BTreeSet::from([1, 4]), 0.5, 2.);
        assert!(check(b"1,0.5,0.1\n4,1.0,1.0\n"));
        assert!(!check(b"1,0.5,0.1\n"));
        assert!(!check(b"1,0.5,0.1\n4,1.0,N/A\n"));
        assert!(!check(b"1,0.5,0.1\n4,1.0,1.01\n"));
        assert!(!check(b"1,0.499,0.1\n4,1.0,1.0\n"));
        let edges = Edges {
            leading: 0,
            trailing: 2,
        };
        assert!(
            edges
                .content(&[0, 40_000, 80_000, 120_000], 2, 0.11)
                .is_err()
        );
    }
}
