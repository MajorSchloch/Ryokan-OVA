use std::collections::{BTreeMap, HashSet};

use roxmltree::{Document, ParsingOptions};

use crate::services::post_processing::is_video_file;

pub(super) const NZB_LIMIT: usize = 16 << 20;
const NAMESPACE: &str = "http://www.newzbin.com/DTD/2003/nzb";
const MISMATCH: &str = "Usenet mirror does not match the verified video manifest";

/// Accept individually posted yEnc files whose names and declared decoded
/// sizes match the entire pack. Submit only the selected video files and
/// the PAR2 volumes that name those videos specifically.
pub(super) fn select(
    bytes: &[u8],
    videos: &BTreeMap<&str, u64>,
    wanted: &HashSet<&str>,
) -> Result<Vec<u8>, &'static str> {
    if bytes.len() > NZB_LIMIT || wanted.is_empty() {
        return Err(MISMATCH);
    }
    let xml = std::str::from_utf8(bytes).map_err(|_| MISMATCH)?;
    // Allow the normal external NZB doctype. No resolver or internal
    // definitions are needed by the subset; reject those before parsing.
    if xml.contains("<!ENTITY") || xml.contains("<!ATTLIST") {
        return Err("NZB contains unsupported XML declarations");
    }
    let doc = Document::parse_with_options(
        xml,
        ParsingOptions {
            allow_dtd: true,
            nodes_limit: 500_000,
            ..Default::default()
        },
    )
    .map_err(|_| "Usenet indexer did not return a supported NZB")?;
    let root = doc.root_element();
    if !root.has_tag_name((NAMESPACE, "nzb")) {
        return Err("Usenet indexer did not return a supported NZB");
    }

    let mut seen = HashSet::new();
    let mut output = format!(r#"<?xml version="1.0" encoding="UTF-8"?><nzb xmlns="{NAMESPACE}">"#);
    for file in root.children().filter(roxmltree::Node::is_element) {
        if file.has_tag_name((NAMESPACE, "head")) {
            continue;
        }
        if !file.has_tag_name((NAMESPACE, "file")) {
            return Err(MISMATCH);
        }
        let subject = file.attribute("subject").ok_or(MISMATCH)?;
        let (name, size) = yenc_file(subject).ok_or(MISMATCH)?;
        if !seen.insert(name) {
            return Err(MISMATCH);
        }
        if is_video_file(name) && videos.get(name) != Some(&size) {
            return Err(MISMATCH);
        }
        if !wanted.contains(name) && !wanted.iter().any(|video| repair_for(name, video)) {
            continue;
        }
        let mut groups = false;
        let mut segments = false;
        for child in file.children().filter(roxmltree::Node::is_element) {
            let tag = if child.has_tag_name((NAMESPACE, "groups")) && !groups {
                groups = true;
                "group"
            } else if child.has_tag_name((NAMESPACE, "segments")) && !segments {
                segments = true;
                "segment"
            } else {
                return Err(MISMATCH);
            };
            let mut items = child
                .children()
                .filter(roxmltree::Node::is_element)
                .peekable();
            if items.peek().is_none()
                || items.any(|item| {
                    !item.has_tag_name((NAMESPACE, tag))
                        || item.children().any(|node| node.is_element())
                        || item.text().is_none_or(|value| value.trim().is_empty())
                })
            {
                return Err(MISMATCH);
            }
        }
        if !groups || !segments {
            return Err(MISMATCH);
        }
        // Copy the selected file element as written. The output declares
        // the standard default namespace and needs no DTD or metadata.
        let raw = &xml[file.range()];
        if !raw
            .strip_prefix("<file")
            .is_some_and(|tail| tail.starts_with(char::is_whitespace))
        {
            return Err(MISMATCH);
        }
        output.push_str(raw);
    }
    if !videos.keys().all(|name| seen.contains(name)) || !wanted.is_subset(&seen) {
        return Err(MISMATCH);
    }
    output.push_str("</nzb>");
    // Reject entries that depended on a declaration or inherited prefix
    // beyond the default namespace.
    Document::parse(&output).map_err(|_| "Selected NZB entries are not self-contained")?;
    Ok(output.into_bytes())
}

fn yenc_file(subject: &str) -> Option<(&str, u64)> {
    let (heading, tail) = subject.rsplit_once("\" yEnc")?;
    let (_, name) = heading.rsplit_once('"')?;
    let (size, _) = tail.split_once('(')?;
    let size = size.trim().parse().ok()?;
    super::plain_filename(name).then_some((name, size))
}

fn repair_for(candidate: &str, video: &str) -> bool {
    let Some((stem, _)) = video.rsplit_once('.') else {
        return false;
    };
    let Some((name, ext)) = candidate.rsplit_once('.') else {
        return false;
    };
    if !ext.eq_ignore_ascii_case("par2") {
        return false;
    }
    name == stem
        || name
            .strip_prefix(stem)
            .and_then(|tail| tail.strip_prefix(".vol"))
            .and_then(|volume| volume.split_once('+'))
            .is_some_and(|(first, count)| {
                !first.is_empty()
                    && first.bytes().all(|b| b.is_ascii_digit())
                    && !count.is_empty()
                    && count.bytes().all(|b| b.is_ascii_digit())
            })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(entries: &[(&str, u64)]) -> String {
        let entries: String = entries.iter().map(|(name, length)| {
            format!(r#"<file subject="&quot;{name}&quot; yEnc {length} (1/1)"><groups><group>alt.test</group></groups><segments><segment number="1" bytes="10">fixture@test</segment></segments></file>"#)
        }).collect();
        format!(r#"<nzb xmlns="{NAMESPACE}">{entries}</nzb>"#)
    }

    #[test]
    fn usenet_mirror_requires_every_video_name_and_exact_declared_size() {
        let source = BTreeMap::from([("episode1.mkv", 42), ("episode2.mkv", 43)]);
        let wanted = HashSet::from(["episode2.mkv"]);
        for entries in [
            vec![("episode2.mkv", 43)],
            vec![("episode1.mkv", 41), ("episode2.mkv", 43)],
            vec![("episode1.mkv", 42), ("episode2.mkv", 43), ("extra.mkv", 1)],
            vec![
                ("episode1.mkv", 42),
                ("episode2.mkv", 43),
                ("episode2.mkv", 43),
            ],
        ] {
            assert!(select(doc(&entries).as_bytes(), &source, &wanted).is_err());
        }
        let matching = doc(&[("episode1.mkv", 42), ("episode2.mkv", 43)]);
        assert!(select(matching.as_bytes(), &source, &wanted).is_ok());
        let nested = matching.replace("<group>alt.test</group>", "<group><file/></group>");
        assert!(select(nested.as_bytes(), &source, &wanted).is_err());
    }
}
