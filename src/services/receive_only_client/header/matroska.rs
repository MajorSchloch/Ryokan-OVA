//! Negative evidence requires complete Tracks. Ignore apparent video streams
//! inside truncated entries, SeekHead, attachments or clusters.
use std::{io::Write, process::Stdio, time::Duration};

fn vint(input: &mut &[u8], size: bool) -> Option<u64> {
    let n = input.first()?.leading_zeros() as usize + 1;
    if n > if size { 8 } else { 4 } {
        return None;
    }
    let bytes = input.split_off(..n)?;
    let value = bytes.iter().fold(0_u64, |v, &b| (v << 8) | u64::from(b));
    if !size {
        return Some(value);
    }
    let mask = (1 << (7 * n)) - 1;
    Some(if value & mask == mask {
        u64::MAX
    } else {
        value & mask
    })
}

fn element<'a>(input: &mut &'a [u8]) -> Option<(u64, &'a [u8])> {
    let id = vint(input, false)?;
    let len = usize::try_from(vint(input, true)?).ok()?;
    Some((id, input.split_off(..len)?))
}

fn field(mut input: &[u8], key: u64) -> Option<&[u8]> {
    let mut found = None;
    while !input.is_empty() {
        let (id, value) = element(&mut input)?;
        if id == key && found.replace(value).is_some() {
            return None;
        }
    }
    found
}

fn positive(input: &[u8], key: u64) -> Option<u32> {
    let bytes = field(input, key)?;
    if bytes.len() > 4 {
        return None;
    }
    let value = bytes.iter().fold(0, |v, &b| (v << 8) | u32::from(b));
    (value > 0).then_some(value)
}

pub(super) fn dimensions(mut bytes: &[u8]) -> Option<(u32, u32)> {
    if element(&mut bytes)?.0 != 0x1a45dfa3 || vint(&mut bytes, false)? != 0x18538067 {
        return None;
    }
    // Only the enclosing Segment may extend beyond the verified prefix.
    let length = vint(&mut bytes, true)?.min(bytes.len() as u64);
    let mut segment = &bytes[..length as usize];
    loop {
        let (id, mut tracks) = element(&mut segment)?;
        if id != 0x1654ae6b {
            continue;
        }
        let mut video = None;
        while !tracks.is_empty() {
            let (id, entry) = element(&mut tracks)?;
            if id == 0xae && positive(entry, 0x83)? == 1 {
                let v = field(entry, 0xe0)?;
                if video
                    .replace((positive(v, 0xb0)?, positive(v, 0xba)?))
                    .is_some()
                {
                    return None;
                }
            }
        }
        return video;
    }
}

/// Independently confirm the single video stream. Never put this short-lived
/// prefix into the media facts cache or probe a path the receiver can mutate.
pub(super) async fn confirmed(prefix: &[u8], dimensions: (u32, u32)) -> bool {
    let Ok(mut file) = tempfile::NamedTempFile::new() else {
        return false;
    };
    if file.write_all(prefix).is_err() {
        return false;
    }
    let mut probe = tokio::process::Command::new("ffprobe");
    probe
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .args([
            "-v",
            "error",
            "-f",
            "matroska",
            "-protocol_whitelist",
            "file",
            "-max_alloc",
            "16777216",
            "-analyzeduration",
            "2000000",
            "-probesize",
            "262144",
            "-select_streams",
            "v",
            "-show_entries",
            "stream=width,height:stream_disposition=attached_pic",
            "-of",
            "json",
        ])
        .arg(file.path());
    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(5), probe.output()).await else {
        return false;
    };
    out.status.success() && agrees(&out.stdout, dimensions)
}

fn agrees(json: &[u8], (w, h): (u32, u32)) -> bool {
    let Ok(report) = serde_json::from_slice::<serde_json::Value>(json) else {
        return false;
    };
    matches!(report["streams"].as_array().map(Vec::as_slice), Some([video])
        if video["width"] == w && video["height"] == h && video["disposition"]["attached_pic"] == 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn complete_single_track_and_agreement_required() {
        let start = b"\x1a\x45\xdf\xa3\x80\x18\x53\x80\x67\xff\x16\x54\xae\x6b";
        let video = b"\xae\x8d\x83\x81\x01\xe0\x88\xb0\x82\x02\xd0\xba\x82\x01\xe0";
        let valid = [start.as_slice(), &[0x8f], video].concat();
        for n in 0..valid.len() {
            assert_eq!(dimensions(&valid[..n]), None);
        }
        assert_eq!(dimensions(&valid), Some((720, 480)));
        assert_eq!(
            dimensions(&[start.as_slice(), &[0x9e], video, video].concat()),
            None
        );
        assert_eq!(
            dimensions(&[start.as_slice(), &[0xff], video].concat()),
            None
        );
        let report =
            br#"{"streams":[{"width":720,"height":480,"disposition":{"attached_pic":0}}]}"#;
        assert!(agrees(report, (720, 480)));
        assert!(!agrees(report, (720, 576)));
        assert!(!agrees(
            br#"{"streams":[{"width":720,"height":480,"disposition":{"attached_pic":1}}]}"#,
            (720, 480)
        ));
    }
}
