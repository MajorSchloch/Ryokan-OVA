//! Verify a special misfiled as an ordinary episode, including after a
//! transcode. A long runtime alone (e.g. a late subtitle cue) proves nothing.
use super::super::{nzbget_cleanup::Receipt, preservation::thumbnail};
use super::{FileIdentity, HOLD, Path, Slot, SqlitePool, checked, media_probe_cache};
use crate::services::release_numbering::{conflicting_numbered_special, regular_episode_format};
use std::time::Duration;

pub(super) fn abnormally_long(seconds: f64, expected: f64) -> bool {
    seconds.is_finite() && seconds > expected * 2.5 && seconds - expected > 300.0
}

// Retain the identity of this one proven import for the search only. A
// renamed listing can otherwise win again when the provisional tag is gone.
#[derive(Clone, sqlx::FromRow)]
pub(super) struct Source {
    hash: String,
    #[sqlx(flatten)]
    indexed: crate::models::grabbed_torrents::source_replay::IndexedSource,
}

impl Source {
    pub(super) fn matches(&self, result: &crate::services::nyaa::SearchResult) -> bool {
        (!result.info_hash.is_empty() && self.hash.eq_ignore_ascii_case(&result.info_hash))
            || self.indexed.matches(result.into())
    }
}

#[derive(sqlx::FromRow)]
struct Import {
    #[sqlx(flatten)]
    listing: Source,
    format: String,
    episodes: Option<i32>,
    torrent_name: String,
    source: String,
    grabbed_at: String,
    receipt: String,
}

// The original may already have been cleaned up. Check two independent
// language-tagged track clocks from its identity-bound probe in addition to
// the current video's running time. A rounded container duration isn't enough.
fn clocks_match(before: &str, after: &str, duration: f64) -> bool {
    let tracks = |json: &str| -> Option<(f64, std::collections::BTreeMap<String, String>)> {
        let probe: serde_json::Value = serde_json::from_str(json).ok()?;
        let mut video = None;
        let mut audio = std::collections::BTreeMap::new();
        for stream in probe["streams"].as_array()? {
            let tags = &stream["tags"];
            let Some(clock) = tags["DURATION"].as_str() else {
                continue;
            };
            let mut parts = clock.split(':');
            let time = parts.next()?.parse::<u32>().ok()? as f64 * 3600.
                + parts.next()?.parse::<u32>().ok()? as f64 * 60.
                + parts.next()?.parse::<f64>().ok()?;
            if !time.is_finite() || (time - duration).abs() > 10.0 {
                continue;
            }
            match stream["codec_type"].as_str()? {
                "video" if video.is_some() => return None,
                "video" => video = Some(time),
                "audio" => {
                    if let Some(lang) = tags["language"]
                        .as_str()
                        .filter(|l| !l.is_empty() && *l != "und")
                    {
                        audio.insert(lang.to_owned(), clock.to_owned());
                    }
                }
                _ => {}
            }
        }
        Some((video?, audio))
    };
    let (Some((v1, a1)), Some((v2, a2))) = (tracks(before), tracks(after)) else {
        return false;
    };
    (v1 - v2).abs() <= 0.1
        && a2
            .iter()
            .filter_map(|(lang, time)| (a1.get(lang) == Some(time)).then_some(time))
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            >= 2
}

pub(super) async fn confirmed(
    db: &SqlitePool,
    slot: &Slot<'_>,
    path: &Path,
    identity: &FileIdentity,
    duration: f64,
) -> Result<Option<Source>, String> {
    let incomplete = || format!("{HOLD}. Cannot verify the installed special.");
    // A discarded replacement can remove its provisional tag. The completed
    // history and exact receipt still identify the installed file. A present
    // tag must explicitly allow automatic classification.
    let imports: Vec<Import> = sqlx::query_as(
        "SELECT s.format,s.episodes,g.torrent_name,g.grabbed_at,g.nzbget_cleanup_receipt AS receipt,
                g.hash,g.indexer_id,g.source_identity,g.source_url,i.kind AS indexer_kind,i.url AS indexer_url,
                json_extract(g.imported_source_paths,'$[0]') AS source
         FROM series s LEFT JOIN episode_quality_tags t ON t.series_id=s.id AND t.episode_number=?1
         JOIN episode_grab_history h ON h.id=(SELECT max(id) FROM episode_grab_history
            WHERE series_id=s.id AND episode_number=?1 AND state='completed')
         JOIN grabbed_torrents g ON g.series_id=s.id AND g.torrent_name=h.release_title
         LEFT JOIN indexers i ON i.id=g.indexer_id
         WHERE s.folder_name=?2 AND s.allow_upgrades=1
           AND (t.series_id IS NULL OR t.manual_override=0)
           AND h.file_name=?3 AND h.is_batch=0 AND g.state='imported' AND g.is_batch=0
           AND g.episode_numbers=json_array(?1) AND g.nzbget_cleanup_receipt IS NOT NULL
           AND g.imported_episode_coverage=json_object(CAST(s.id AS TEXT),json_array(?1))
           AND CASE WHEN json_valid(g.imported_source_paths) THEN json_array_length(g.imported_source_paths)=1 ELSE 0 END
         LIMIT 2")
        .bind(slot.episode).bind(slot.folder).bind(path.file_name().and_then(|n| n.to_str()))
        .fetch_all(db).await.map_err(|_|incomplete())?;
    let Ok([record]) = <[_; 1]>::try_from(imports) else {
        return Ok(None);
    };
    let source = Path::new(&record.source);
    if !regular_episode_format(&record.format, record.episodes)
        || !conflicting_numbered_special(&record.torrent_name)
        || !source
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(conflicting_numbered_special)
    {
        return Ok(None);
    }
    let receipt: Receipt = serde_json::from_str(&record.receipt).map_err(|_| incomplete())?;
    let Some((original, installed)) = receipt.single_import(&record.grabbed_at, source, path)
    else {
        return Ok(None);
    };
    if identity.cache_key() != installed {
        let before = media_probe_cache::get_identified(db, &record.source, original).await;
        let after = media_probe_cache::get_identified(
            db,
            path.to_str().ok_or_else(incomplete)?,
            &identity.cache_key(),
        )
        .await;
        if !matches!((before, after), (Some(a), Some(b)) if clocks_match(&a, &b, duration)) {
            return Ok(None);
        }
    }
    // A real decoded frame beyond even a double-length episode rules out
    // stray audio and subtitle timestamps extending the container timeline.
    if !has_picture(path, duration).await {
        return Err(incomplete());
    }
    if checked(path).await.as_ref() != Some(identity) {
        return Err(incomplete());
    }
    Ok(Some(record.listing))
}

pub(super) async fn has_picture(path: &Path, duration: f64) -> bool {
    matches!(
        tokio::time::timeout(
            Duration::from_secs(30),
            thumbnail(path, duration * 0.9, "0:v:0"),
        )
        .await,
        Ok(Ok(_))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn double_length_or_late_subtitles_do_not_prove_a_special() {
        assert!(!abnormally_long(3000., 1450.));
        assert!(abnormally_long(4500., 1450.));
        let input = r#"{"streams":[{"codec_type":"video","tags":{"DURATION":"01:15:00.1"}},
        {"codec_type":"audio","tags":{"DURATION":"01:15:01.2","language":"aaa"}},
        {"codec_type":"audio","tags":{"DURATION":"01:14:59.3","language":"bbb"}}]}"#;
        let padded = input.replace("01:14:59.3", "01:15:01.2");
        assert!(!clocks_match(&padded, &padded, 4500.));
        assert!(clocks_match(input, &input.replace("00.1", "00.15"), 4500.));
        assert!(!clocks_match(
            input,
            &input.replace("01:15:00", "00:24:00"),
            4500.
        ));
        assert!(!clocks_match(input, &input.replace("59.3", "59.7"), 4500.));
        assert!(!clocks_match(input, &input.replace("bbb", "aaa"), 4500.));
    }
}
