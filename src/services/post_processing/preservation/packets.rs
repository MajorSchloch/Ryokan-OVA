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
    pub(super) fn matches(&self, other: &Self, mapped: bool) -> bool {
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
        end(x).zip(end(y)).is_some_and(|(a, b)| a.abs_diff(b) <= 1)
            && x.iter()
                .zip(y)
                .all(|((ap, ad), (bp, bd))| ap.abs_diff(*bp) <= 1 && ad.abs_diff(*bd) <= 1)
    }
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
