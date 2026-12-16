use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};

use super::{positive_ratio, sha256};

#[derive(Default)]
struct Stream {
    exact: Sha256,
    seen_tb: bool,
    has_packet: bool,
    aac: Option<AacStream>,
}

#[derive(Default)]
struct AacStream {
    content: Sha256,
    timing: Vec<(i64, u64)>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct PacketProof {
    exact: String,
    aac: Option<(String, Vec<(i64, u64)>)>,
}

impl PacketProof {
    // Supplemental Tdarr path only. Both inputs must already have the
    // exact two-byte stereo AAC-LC decoder configuration for this rate.
    pub(super) fn matches_clock(&self, other: &Self, rate: u32) -> bool {
        let (Some((a, x)), Some((b, y))) = (&self.aac, &other.aac) else {
            return false;
        };
        a == b && sample_clock(x, y, rate)
    }

    pub(super) fn matches(&self, other: &Self, mapped: bool, aac_lc_rate: Option<u32>) -> bool {
        if self.exact == other.exact {
            return true;
        }
        let (Some((a, x)), Some((b, y))) = (&self.aac, &other.aac) else {
            return false;
        };
        if !mapped
            || a != b
            || x.len() != y.len()
            || x.first().map(|v| v.0) != y.first().map(|v| v.0)
        {
            return false;
        }
        // Matroska stores these AAC packets in milliseconds. Compare each
        // original timestamp against the same packet in the encode, so small
        // per-packet differences cannot add up to drift. DTS equals PTS on
        // every packet in both streams and the encoded bytes determine order.
        let end = |list: &[(i64, u64)]| list.last().and_then(|(p, d)| p.checked_add_unsigned(*d));
        let rounded = end(x).zip(end(y)).is_some_and(|(a, b)| a.abs_diff(b) <= 1)
            && x.iter()
                .zip(y)
                .all(|((ap, ad), (bp, bd))| ap.abs_diff(*bp) <= 1 && ad.abs_diff(*bd) <= 1);
        rounded || aac_lc_rate.is_some_and(|rate| regrouped_aac_lc(x, y, rate))
    }
}

// Accept groups of at most eight AAC frames between anchors.
// Test the actual packet starts and durations. Repeated
// rounding within a group must never accumulate across group boundaries.
// The input may itself be grouped. Anchor it to the absolute sample clock,
// then require the new groups to return to the exact input timestamps.
fn sample_clock(input: &[(i64, u64)], output: &[(i64, u64)], rate: u32) -> bool {
    const SAMPLES_MS: i128 = 1024 * 1000;
    if !matches!(rate, 44100 | 48000)
        || input.len() < 8
        || input.len() != output.len()
        || input[0].0 != 0
        || output[0].0 != 0
    {
        return false;
    }
    let rate = i128::from(rate);
    let step = SAMPLES_MS / rate;
    let mut runs = [0; 2];
    for (i, (&(a, da), &(b, db))) in input.iter().zip(output).enumerate() {
        let a = i128::from(a);
        let b = i128::from(b);
        let end_delta = (a + i128::from(da) - b - i128::from(db)).abs();
        if (a - b).abs() > 4
            || end_delta > 4
            || (i + 1 == input.len() && ((a - b).abs() > 2 || end_delta > 2))
        {
            return false;
        }
        let nominal = i as i128 * SAMPLES_MS;
        for (j, stream) in [input, output].into_iter().enumerate() {
            let (p, d) = stream[i];
            let delta = i128::from(p) * rate - nominal;
            let near_clock = delta.abs() * 100 <= rate * 51;
            if delta < -4 * rate
                || delta * 100 > 51 * rate
                || !(step..=step + 1).contains(&i128::from(d))
            {
                return false;
            }
            if i == 0 {
                continue;
            }
            let (prev, len) = stream[i - 1];
            let elapsed = i128::from(p) - i128::from(prev);
            if !(step..=step + 4).contains(&elapsed) {
                return false;
            }
            let anchor = if j == 0 { near_clock } else { a == b };
            if anchor {
                runs[j] = 0;
            } else {
                runs[j] += 1;
                if runs[j] > 7 || elapsed != i128::from(len) {
                    return false;
                }
            }
        }
    }
    true
}

// A remux can move a small millisecond correction to the end of a short
// group of AAC packets. Require an exact common timestamp on both sides,
// a flat early offset in between, and continuous 1024-sample AAC-LC audio.
// The caller already proved identical ordered payloads and an explicit map.
fn regrouped_aac_lc(source: &[(i64, u64)], output: &[(i64, u64)], rate: u32) -> bool {
    const FRAME: i128 = 1024 * 1000; // samples multiplied by ms/s
    if !matches!(rate, 44100 | 48000) || source.is_empty() {
        return false;
    }
    let rate = i128::from(rate);
    let step = FRAME / rate;
    let origin = i128::from(source[0].0);
    if source.last() != output.last() {
        return false;
    }

    // Keep at least 99% of PTS exact. At most seven early packets
    // may precede the next shared timestamp, regardless of track length.
    let shift_budget = source.len() / 100;
    let mut duration_delta = 0_i128;
    let mut shifted = 0;
    let mut run = 0;
    let mut offset = 0;
    for (i, (&(old, old_len), &(new, new_len))) in source.iter().zip(output).enumerate() {
        let continuous = |pts: i64, len: u64| {
            let elapsed = (i128::from(pts) - origin) * rate;
            // Each timestamp must remain within a quarter frame of the
            // sample clock, including across long runs of identical PTS.
            (elapsed - i as i128 * FRAME).abs() <= FRAME / 4
                && (step..=step + 1).contains(&i128::from(len))
        };
        if !continuous(old, old_len) || !continuous(new, new_len) {
            return false;
        }
        duration_delta += i128::from(old_len) - i128::from(new_len);
        if duration_delta.abs() > 2 {
            return false;
        }
        if i == 0 {
            continue;
        }
        let old_step = i128::from(old) - i128::from(source[i - 1].0);
        let new_step = i128::from(new) - i128::from(output[i - 1].0);
        // No holes, compressed steps, or jumps disguised by matching endpoints.
        let steps = step..=step + 4;
        if !steps.contains(&old_step) || !steps.contains(&new_step) {
            return false;
        }
        if old == new {
            run = 0;
            continue;
        }
        let early = i128::from(old) - i128::from(new);
        shifted += 1;
        run += 1;
        if !(1..=2).contains(&early)
            || new_step != step
            || (run > 1 && early != offset)
            || early + i128::from(old_len) - i128::from(new_len) > 2
            || run > 7
            || shifted > shift_budget
        {
            return false;
        }
        offset = early;
    }
    true
}

#[cfg(test)]
impl From<&str> for PacketProof {
    fn from(exact: &str) -> Self {
        Self {
            exact: exact.into(),
            aac: None,
        }
    }
}

pub(super) async fn read_hashes(
    mut reader: impl AsyncBufRead + Unpin,
    aac: &[bool],
) -> Result<Vec<PacketProof>, String> {
    let mut streams: Vec<_> = aac.iter().map(|_| Stream::default()).collect();
    // At most eight MiB of timestamp pairs per file, plus Vec capacity.
    // Once exhausted, remaining streams can still pass by exact digest.
    let mut timing_budget = 512 * 1024;
    let mut line = Vec::new();
    let mut total_bytes = 0_u64;
    loop {
        line.clear();
        let size = (&mut reader)
            .take(4097)
            .read_until(b'\n', &mut line)
            .await
            .map_err(|_| "Cannot read packet digest")?;
        if size == 0 {
            break;
        }
        total_bytes += size as u64;
        if total_bytes > 512 << 20 {
            return Err("Packet evidence exceeds the verification limit".into());
        }
        if size > 4096 || line.last() != Some(&b'\n') {
            return Err("Invalid packet digest line".into());
        }
        let entry = std::str::from_utf8(&line)
            .map_err(|_| "Invalid packet digest")?
            .trim();
        if let Some(tb) = entry.strip_prefix("#tb ") {
            let (idx, rate) = tb.split_once(':').ok_or("Missing packet time base")?;
            if !positive_ratio(rate.trim()) {
                return Err("Invalid packet time base".into());
            }
            let i = idx.parse::<usize>().map_err(|_| "Unknown track number")?;
            let s = streams.get_mut(i).ok_or("Unknown track number")?;
            if s.seen_tb {
                return Err("Duplicate packet time base".into());
            }
            s.exact.update(rate.trim().as_bytes());
            s.exact.update(b"\n");
            s.seen_tb = true;
            if aac[i] && rate.trim() == "1/1000" {
                s.aac = Some(AacStream::default());
            }
        } else if !entry.starts_with('#') {
            let (idx, fields) = entry.split_once(',').ok_or("Invalid packet fields")?;
            let s = idx
                .trim()
                .parse::<usize>()
                .ok()
                .and_then(|i| streams.get_mut(i))
                .ok_or("Unknown packet stream")?;
            let mut values = fields.splitn(4, ',').map(str::trim);
            let dts = values
                .next()
                .and_then(|v| v.parse::<i64>().ok())
                .filter(|v| *v != i64::MIN)
                .ok_or("Invalid packet DTS")?;
            let pts = values
                .next()
                .and_then(|v| v.parse::<i64>().ok())
                .filter(|v| *v != i64::MIN)
                .ok_or("Invalid packet PTS")?;
            let duration = values
                .next()
                .and_then(|v| v.parse::<u64>().ok())
                .ok_or("Invalid packet duration")?;
            // Include the complete framehash suffix (size, SHA-256 and side data).
            let payload = values.next().ok_or("Missing packet data")?;
            let mut data = payload.split(',').map(str::trim);
            let bytes = data
                .next()
                .and_then(|v| v.parse::<u64>().ok())
                .ok_or("Missing packet size")?;
            if !s.seen_tb || !data.next().is_some_and(sha256) {
                return Err("Incomplete packet evidence".into());
            }
            s.exact.update(fields.as_bytes());
            s.exact.update(b"\n");
            s.has_packet |= bytes > 0;
            if let Some(aac) = &mut s.aac {
                if dts != pts
                    || duration == 0
                    || bytes == 0
                    || pts.checked_add_unsigned(duration).is_none()
                    || aac
                        .timing
                        .last()
                        .is_some_and(|(previous, _)| *previous >= pts)
                    || timing_budget == 0
                {
                    s.aac = None;
                } else {
                    timing_budget -= 1;
                    aac.timing.push((pts, duration));
                    aac.content.update(payload.as_bytes());
                    aac.content.update(b"\n");
                }
            }
        }
    }
    streams
        .into_iter()
        .map(|s| {
            if !s.seen_tb || !s.has_packet {
                return Err("Cannot verify an empty or unreadable track".into());
            }
            Ok(PacketProof {
                exact: hex::encode(s.exact.finalize()),
                aac: s.aac.map(|a| (hex::encode(a.content.finalize()), a.timing)),
            })
        })
        .collect()
}
