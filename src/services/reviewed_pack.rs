//! Project exact torrent file names against the tracked releases in a pack.
//! The caller owns the native file list, library checks, and any changes.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::LazyLock;

use regex_lite::Regex;

use super::{media, post_processing};

/// Match a same-directory subtitle named for the exact video stem.
pub(crate) fn subtitle_companion(video: &str, subtitle: &str) -> bool {
    let video = Path::new(video);
    let path = Path::new(subtitle);
    if path.parent() != video.parent()
        || post_processing::validate_relative_path_fragment(subtitle).is_err()
        || !path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                ["srt", "ass", "ssa"]
                    .iter()
                    .any(|known| ext.eq_ignore_ascii_case(known))
            })
    {
        return false;
    }
    let (Some(video), Some(subtitle)) = (
        video.file_stem().and_then(|s| s.to_str()),
        path.file_stem().and_then(|s| s.to_str()),
    ) else {
        return false;
    };
    let video = video.to_ascii_lowercase();
    let subtitle = subtitle.to_ascii_lowercase();
    subtitle == video
        || subtitle
            .strip_prefix(&video)
            .is_some_and(|tail| tail.starts_with('.'))
}

#[derive(Clone, Debug)]
pub(crate) struct PackRelease {
    pub anilist_id: i64,
    pub title: String,
    pub aliases: Vec<String>,
    pub format: String,
    pub episodes: Option<i32>,
    pub slots: BTreeMap<i32, SlotState>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SlotState {
    Missing,
    Present,
    TargetMet,
    Unknown,
}

#[derive(Clone, Debug)]
pub(crate) struct PackFile {
    pub index: usize,
    pub name: String,
    pub evidence: FileEvidence,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FileEvidence {
    NotDownloaded,
    Unverified,
    Verified,
    Rejected,
}

impl FileEvidence {
    pub(crate) fn from_requirement_check(complete: bool, verdict: Option<bool>) -> Self {
        match (complete, verdict) {
            (false, _) => Self::NotDownloaded,
            (true, None) => Self::Unverified,
            (true, Some(true)) => Self::Verified,
            (true, Some(false)) => Self::Rejected,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PackRow {
    pub index: usize,
    pub name: String,
    pub assignment: Option<Assignment>,
    pub decision: Decision,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Assignment {
    pub anilist_id: i64,
    pub episode: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    Download,
    Eligible,
    Existing,
    TargetMet,
    Unverified,
    RequirementsUnmet,
    Review(ReviewReason),
    Ignore,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReviewReason {
    UnsafePath,
    DuplicateFile,
    Unmatched,
    ConflictingTitles,
    AlternateFolder,
    UnverifiedEpisode,
    DuplicateSlot,
    UnknownSlot,
}

impl Decision {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Download => "Missing · file available to download",
            Self::Eligible => "Missing · file passed requirements",
            Self::Existing => "File already in library",
            Self::TargetMet => "Current file meets the target",
            Self::Unverified => "File requirements unverified",
            Self::RequirementsUnmet => "File does not meet the requirements",
            Self::Review(ReviewReason::UnsafePath) => "File path could not be verified",
            Self::Review(ReviewReason::DuplicateFile) => "File appears more than once",
            Self::Review(ReviewReason::Unmatched) => "No exact tracked release match",
            Self::Review(ReviewReason::ConflictingTitles) => "Matches multiple tracked releases",
            Self::Review(ReviewReason::AlternateFolder) => {
                "Separate folder may contain another edition"
            }
            Self::Review(ReviewReason::UnverifiedEpisode) => "Episode number could not be verified",
            Self::Review(ReviewReason::DuplicateSlot) => "Several files match this episode",
            Self::Review(ReviewReason::UnknownSlot) => "Current library file could not be verified",
            Self::Ignore => "Not an importable video",
        }
    }
}

static EPISODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)^(?P<title>.+?)\s+(?P<dash>[-–—]\s+)?
        (?:s(?P<season>[0-9]{1,2})e|(?P<marker>e(?:p(?:isode)?)?[\s.]*))?
        (?P<number>[0-9]{1,4})['’′]?(?:v[0-9]{1,2})?$",
    )
    .expect("valid episode pattern")
});
static CHECKSUM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^[0-9a-f]{8}$").expect("valid checksum pattern"));

pub(super) fn identity(title: &str) -> String {
    let title = title.to_lowercase();
    let mut ordered = title.chars().peekable();
    let mut name = String::new();
    let mut previous_digit = false;
    while let Some(ch) = ordered.next() {
        match ch {
            '\'' | '‘' | '’' | 'ʼ' | '＇' => {}
            '.' if previous_digit && ordered.peek().is_some_and(char::is_ascii_digit) => {
                name.push('.')
            }
            '+' | '＋' => name.push('+'),
            _ if ch.is_alphanumeric() => name.push(ch),
            _ => name.push(' '),
        }
        previous_digit = ch.is_ascii_digit();
    }
    // Keep film edition numbers and the plus within compound versions.
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace(" +", "+")
        .replace("+ ", "+")
}

pub(super) fn release_tag(text: &str) -> bool {
    CHECKSUM.is_match(text)
        || text.split_whitespace().next().is_some()
            && text.split_whitespace().all(|token| {
                matches!(
                    token.to_ascii_lowercase().as_str(),
                    "480p"
                        | "576p"
                        | "720p"
                        | "960p"
                        | "1080p"
                        | "1440p"
                        | "2160p"
                        | "bd"
                        | "bluray"
                        | "bdrip"
                        | "web"
                        | "web-dl"
                        | "webrip"
                        | "remux"
                        | "x264"
                        | "x265"
                        | "h264"
                        | "h265"
                        | "avc"
                        | "hevc"
                        | "aac"
                        | "ac3"
                        | "eac3"
                        | "flac"
                        | "8bit"
                        | "10bit"
                        | "dual"
                        | "audio"
                        | "multi-subs"
                        | "multisub"
                )
            })
}

fn filename_heading(stem: &str) -> &str {
    let mut heading = stem.trim();
    if let Some((_, rest)) = heading.strip_prefix('[').and_then(|v| v.split_once(']')) {
        heading = rest.trim_start();
    }
    while let Some((prefix, tags)) = heading
        .strip_suffix(']')
        .and_then(|value| value.rsplit_once('['))
    {
        if !release_tag(tags) {
            break;
        }
        heading = prefix.trim_end();
    }
    heading
}

fn has_alias(entry: &PackRelease, key: &str) -> bool {
    entry.anilist_id > 0
        && !key.is_empty()
        && std::iter::once(&entry.title)
            .chain(&entry.aliases)
            .any(|alias| identity(alias) == key)
}

fn episode_heading(heading: &str) -> Option<(String, i32, Option<i32>)> {
    let heading = heading.replace('_', " ");
    let captures = EPISODE.captures(&heading)?;
    if ["dash", "season", "marker"]
        .iter()
        .all(|name| captures.name(name).is_none())
    {
        return None;
    }
    let title = identity(captures.name("title")?.as_str());
    let episode = captures.name("number")?.as_str().parse().ok()?;
    let season = captures
        .name("season")
        .and_then(|value| value.as_str().parse().ok());
    Some((title, episode, season))
}

struct ExactMatch<'a> {
    release: &'a PackRelease,
    episode: i32,
    hold: Option<ReviewReason>,
}

fn exact_file<'a>(
    name: &str,
    source_root: Option<&str>,
    parent_anilist_id: i64,
    releases: &'a [PackRelease],
) -> Result<Option<ExactMatch<'a>>, ReviewReason> {
    let (relative, filename) = relative_file(name, source_root)?;
    let video = Path::new(relative);
    if !post_processing::is_video_file(filename)
        || media::is_non_episodic_file(&filename.to_ascii_lowercase())
        || relative.split('/').any(|part| {
            matches!(
                part.to_ascii_lowercase().as_str(),
                "sample" | "samples" | "trailers"
            )
        })
    {
        return Ok(None);
    }
    let stem = video
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or(ReviewReason::UnsafePath)?;
    let heading = filename_heading(stem);
    let film_key = identity(heading);
    let numbered = episode_heading(heading);
    let mut candidates = releases.iter().filter_map(|release| {
        if release.format.eq_ignore_ascii_case("MOVIE") {
            return has_alias(release, &film_key).then(|| {
                let bonus_folder = relative.split('/').any(|part| {
                    matches!(
                        identity(part).as_str(),
                        "bonus" | "extras" | "special features"
                    )
                });
                ExactMatch {
                    release,
                    episode: 1,
                    hold: bonus_folder.then_some(ReviewReason::AlternateFolder),
                }
            });
        }
        let (title, episode, season) = numbered.as_ref()?;
        if !has_alias(release, title) {
            return None;
        }
        let valid_episode = season.is_none_or(|season| season == 1)
            && *episode > 0
            && release.episodes.is_some_and(|count| *episode <= count);
        let hold = if !valid_episode {
            Some(ReviewReason::UnverifiedEpisode)
        } else if !episode_folder_matches(relative, release, parent_anilist_id) {
            Some(ReviewReason::AlternateFolder)
        } else {
            None
        };
        Some(ExactMatch {
            release,
            episode: *episode,
            hold,
        })
    });
    let candidate = candidates.next().ok_or(ReviewReason::Unmatched)?;
    if candidates.next().is_some() {
        return Err(ReviewReason::ConflictingTitles);
    }
    Ok(Some(candidate))
}

fn relative_file<'a>(
    name: &'a str,
    source_root: Option<&str>,
) -> Result<(&'a str, &'a str), ReviewReason> {
    if post_processing::validate_relative_path_fragment(name).is_err()
        || name.chars().any(char::is_control)
        || name.split('/').any(|part| part.is_empty() || part == ".")
    {
        return Err(ReviewReason::UnsafePath);
    }
    let relative = if let Some(root) = source_root {
        let (first, rest) = name.split_once('/').ok_or(ReviewReason::UnsafePath)?;
        if first != root {
            return Err(ReviewReason::UnsafePath);
        }
        rest
    } else {
        name
    };
    let filename = relative
        .rsplit('/')
        .next()
        .ok_or(ReviewReason::UnsafePath)?;
    Ok((relative, filename))
}

fn episode_folder_matches(relative: &str, release: &PackRelease, parent_anilist_id: i64) -> bool {
    let Some((folder, _)) = relative.rsplit_once('/') else {
        return true;
    };
    if folder.contains('/') {
        return false;
    }
    let folder = identity(filename_heading(folder));
    has_alias(release, &folder)
        || release.anilist_id == parent_anilist_id
            && matches!(folder.as_str(), "season 1" | "season 01")
}

fn slot_decision(state: SlotState, evidence: FileEvidence) -> Decision {
    match (state, evidence) {
        (SlotState::Present, _) => Decision::Existing,
        (SlotState::TargetMet, _) => Decision::TargetMet,
        (SlotState::Unknown, _) => Decision::Review(ReviewReason::UnknownSlot),
        (SlotState::Missing, FileEvidence::NotDownloaded) => Decision::Download,
        (SlotState::Missing, FileEvidence::Unverified) => Decision::Unverified,
        (SlotState::Missing, FileEvidence::Verified) => Decision::Eligible,
        (SlotState::Missing, FileEvidence::Rejected) => Decision::RequirementsUnmet,
    }
}

/// An alternate folder does not compete for a root slot. Two exact claims
/// for the same slot in the accepted scope require an explicit decision.
pub(crate) fn project(
    parent_anilist_id: i64,
    source_root: Option<&str>,
    releases: &[PackRelease],
    files: &[PackFile],
) -> Vec<PackRow> {
    let mut index_counts = BTreeMap::new();
    let mut name_counts = BTreeMap::new();
    for file in files {
        *index_counts.entry(file.index).or_insert(0) += 1;
        *name_counts.entry(file.name.as_str()).or_insert(0) += 1;
    }
    let mut slots = BTreeMap::new();
    let mut rows = Vec::with_capacity(files.len());
    for file in files {
        let index = file.index;
        let name = file.name.clone();
        let (assignment, decision) =
            if index_counts[&index] > 1 || name_counts[file.name.as_str()] > 1 {
                (None, Decision::Review(ReviewReason::DuplicateFile))
            } else {
                match exact_file(&name, source_root, parent_anilist_id, releases) {
                    Ok(Some(ExactMatch {
                        release: entry,
                        episode,
                        hold,
                    })) => {
                        let assignment = Assignment {
                            anilist_id: entry.anilist_id,
                            episode,
                        };
                        let decision = if let Some(reason) = hold {
                            Decision::Review(reason)
                        } else {
                            slots
                                .entry(assignment)
                                .or_insert_with(Vec::new)
                                .push(rows.len());
                            let state = entry
                                .slots
                                .get(&episode)
                                .copied()
                                .unwrap_or(SlotState::Unknown);
                            slot_decision(state, file.evidence)
                        };
                        (Some(assignment), decision)
                    }
                    Ok(None) => (None, Decision::Ignore),
                    Err(reason) => (None, Decision::Review(reason)),
                }
            };
        rows.push(PackRow {
            index,
            name,
            assignment,
            decision,
        });
    }
    for claims in slots.values().filter(|claims| claims.len() > 1) {
        for &index in claims {
            rows[index].decision = Decision::Review(ReviewReason::DuplicateSlot);
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "[Lab] Synthetic Collection";

    fn release(id: i64, title: &str, format: &str, count: i32, state: SlotState) -> PackRelease {
        PackRelease {
            anilist_id: id,
            title: title.to_string(),
            aliases: Vec::new(),
            format: format.to_string(),
            episodes: Some(count),
            slots: (1..=count).map(|ep| (ep, state)).collect(),
        }
    }

    fn file(index: usize, relative: &str, evidence: FileEvidence) -> PackFile {
        PackFile {
            index,
            name: format!("{ROOT}/{relative}"),
            evidence,
        }
    }

    #[test]
    fn maps_unique_main_run_without_selecting_alternate_cut_or_film_replacements() {
        let releases = [
            release(1, "Synthetic Signal", "TV", 26, SlotState::Missing),
            release(
                2,
                "Synthetic Signal: The Last Door",
                "MOVIE",
                1,
                SlotState::TargetMet,
            ),
            release(
                3,
                "Synthetic Signal: 1.11 - The First Door",
                "MOVIE",
                1,
                SlotState::Present,
            ),
            release(
                4,
                "Synthetic Signal: 2.22 - The Next Door",
                "MOVIE",
                1,
                SlotState::TargetMet,
            ),
            release(
                5,
                "Synthetic Signal: 3.0+1.0 - The Final Door",
                "MOVIE",
                1,
                SlotState::Present,
            ),
        ];
        let mut files: Vec<_> = (1..=26)
            .map(|ep| {
                let prime = if (21..=24).contains(&ep) { "'" } else { "" };
                file(
                    ep as usize - 1,
                    &format!("[Lab] Synthetic Signal - {ep:02}{prime}.mkv"),
                    FileEvidence::Verified,
                )
            })
            .collect();
        for ep in [25, 26] {
            files.push(file(
                files.len(),
                &format!("[Lab] Additional Cuts (Edited)/[Lab] Synthetic Signal - {ep}′.mkv"),
                FileEvidence::Verified,
            ));
        }
        for movie in [
            "[Lab] Additional Cuts/[Lab] Synthetic Signal - The Last Door",
            "[Lab] Film Collection/[Lab] Synthetic Signal 1.11 - The First Door",
            "[Lab] Film Collection/[Lab] Synthetic Signal 2.22 - The Next Door",
            "[Lab] Film Collection/[Lab] Synthetic Signal 3.33 - Unknown Door",
            "[Lab] Film Collection/[Lab] Synthetic Signal 3.0+1.11 - The Final Door",
        ] {
            files.push(file(
                files.len(),
                &format!("{movie}.mkv"),
                FileEvidence::Verified,
            ));
        }

        let rows = project(1, Some(ROOT), &releases, &files);
        for (ep, row) in (1..=26).zip(&rows) {
            assert_eq!(
                row.assignment,
                Some(Assignment {
                    anilist_id: 1,
                    episode: ep
                })
            );
            assert_eq!(row.decision, Decision::Eligible, "{}", row.name);
        }
        for row in &rows[26..28] {
            assert_eq!(
                row.decision,
                Decision::Review(ReviewReason::AlternateFolder)
            );
        }
        for (row, id, decision) in [
            (&rows[28], 2, Decision::TargetMet),
            (&rows[29], 3, Decision::Existing),
            (&rows[30], 4, Decision::TargetMet),
        ] {
            assert_eq!(
                row.assignment,
                Some(Assignment {
                    anilist_id: id,
                    episode: 1
                })
            );
            assert_eq!(row.decision, decision);
        }
        for row in &rows[31..] {
            assert!(row.assignment.is_none());
            assert_eq!(row.decision, Decision::Review(ReviewReason::Unmatched));
        }
    }

    #[test]
    fn holds_competing_ranges_and_unknown_library_state() {
        let entry = release(1, "Glass Harbor", "TV", 7, SlotState::Missing);
        let disputed = release(2, "Glass Harbor: North", "ONA", 4, SlotState::Missing);
        let mut releases = vec![entry, disputed];
        releases[0].slots.insert(6, SlotState::Unknown);
        let files = [
            file(0, "Glass Harbor - 01 [1080p].mkv", FileEvidence::Verified),
            file(1, "Glass Harbor - 01v2.mkv", FileEvidence::Unverified),
            file(2, "Glass Harbor - 02-03.mkv", FileEvidence::Verified),
            file(3, "Glass Harbor - 02.2.mkv", FileEvidence::Verified),
            file(4, "Glass Harbor - 04.mkv", FileEvidence::NotDownloaded),
            file(5, "Glass Harbor - 05.mkv", FileEvidence::Rejected),
            file(6, "Glass Harbor - S01E06.mkv", FileEvidence::Verified),
            file(7, "Glass Harbor - S02E07.mkv", FileEvidence::Verified),
            file(8, "Glass Harbor - 08.mkv", FileEvidence::Verified),
            file(
                9,
                "Glass Harbor North/Glass Harbor North - 01.mkv",
                FileEvidence::Unverified,
            ),
            file(
                10,
                "Glass Harbor - 07 [Alternative Cut].mkv",
                FileEvidence::Verified,
            ),
            file(11, "Glass Harbor - 00.mkv", FileEvidence::Verified),
            file(12, "Glass Harbor - 02.ass", FileEvidence::Verified),
            file(13, "Samples/Glass Harbor - 02.mkv", FileEvidence::Verified),
            file(14, "../Glass Harbor - 02.mkv", FileEvidence::Verified),
        ];
        let actual: Vec<_> = project(1, Some(ROOT), &releases, &files)
            .into_iter()
            .map(|row| row.decision)
            .collect();
        use Decision::*;
        use ReviewReason::*;
        assert_eq!(
            actual,
            [
                Review(DuplicateSlot),
                Review(DuplicateSlot),
                Review(Unmatched),
                Review(Unmatched),
                Download,
                RequirementsUnmet,
                Review(UnknownSlot),
                Review(UnverifiedEpisode),
                Review(UnverifiedEpisode),
                Unverified,
                Review(Unmatched),
                Review(UnverifiedEpisode),
                Ignore,
                Ignore,
                Review(UnsafePath),
            ]
        );
    }

    #[test]
    fn rejects_manifest_duplicates_and_conflicting_aliases() {
        let first = release(1, "Rain Clock", "TV", 8, SlotState::Missing);
        let mut second = release(2, "Cloud Clock", "TV", 8, SlotState::Missing);
        second.aliases.push("Rain Clock".to_string());
        let releases = [first, second];
        let files = [
            file(0, "Rain Clock - 01.mkv", FileEvidence::Verified),
            file(1, "Rain Clock - 02.mkv", FileEvidence::Verified),
            file(1, "Cloud Clock - 02.mkv", FileEvidence::Verified),
            file(3, "Cloud Clock - 03.mkv", FileEvidence::Verified),
            file(4, "Cloud Clock - 03.mkv", FileEvidence::Verified),
        ];
        let rows = project(1, Some(ROOT), &releases, &files);
        assert_eq!(
            rows[0].decision,
            Decision::Review(ReviewReason::ConflictingTitles)
        );
        assert!(rows[1..].iter().all(|row| row.assignment.is_none()
            && row.decision == Decision::Review(ReviewReason::DuplicateFile)));
    }
}
