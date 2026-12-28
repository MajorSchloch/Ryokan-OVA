//! A release can be a one-feature movie on its provider and S00E05 in a
//! franchise collection. The source number alone cannot identify which movie.
use super::{MappedFile, NumberingBasis, ReleaseMapping, SOURCE_SXXEXX, episode_mapping, media};
use crate::models::series::{self, Series};
use crate::services::reviewed_pack::{identity, release_tag};

fn movie_owner(owner: &Series) -> bool {
    owner.format.eq_ignore_ascii_case("MOVIE") && owner.episodes == Some(1) && owner.anilist_id > 0
}

fn canonical(owner: &Series, heading: &str) -> bool {
    [
        &owner.title,
        &owner.title_english,
        &owner.title_romaji,
        &owner.title_native,
    ]
    .into_iter()
    .any(|title| !heading.is_empty() && identity(title) == heading)
}

// Keep parenthetical title qualifiers. Only a leading release group and known
// technical tags may disappear when establishing the feature's complete name.
fn strip_release_tags(mut heading: &str) -> &str {
    while let Some(last) = heading.chars().last() {
        let open = match last {
            ']' => '[',
            ')' => '(',
            '}' => '{',
            _ => break,
        };
        let Some((prefix, tag)) = heading[..heading.len() - 1].rsplit_once(open) else {
            break;
        };
        // Some uploaders put the languages and subtitle types in a separate
        // tag. Keep any unknown words (they may name a different cut).
        if !(release_tag(tag)
            || tag
                .split([',', ' ', '-'])
                .filter(|w| !w.is_empty())
                .all(|word| {
                    release_tag(word)
                        || matches!(
                            word.to_ascii_lowercase().as_str(),
                            "multi"
                                | "sub"
                                | "subs"
                                | "dub"
                                | "dubs"
                                | "japanese"
                                | "english"
                                | "repack"
                        )
                }))
        {
            break;
        }
        heading = prefix.trim_end();
    }
    heading
}

fn source_feature(title: &str) -> Option<(i32, String)> {
    if title.len() > media::MAX_RELEASE_TITLE_BYTES {
        return None;
    }
    if title.contains('|') {
        return None;
    }
    let title = title.trim();
    let title = if crate::services::post_processing::is_video_file(title) {
        title.rsplit_once('.')?.0
    } else {
        title
    };
    let title = strip_release_tags(title);
    let title = title.strip_prefix('[').map_or(Some(title), |rest| {
        rest.split_once(']').map(|(_, text)| text)
    })?;
    let span = media::parse_episode_span(&title.to_lowercase())?;
    if span.season != Some(0) || span.first < 1 || span.first != span.last {
        return None;
    }
    let mut markers = SOURCE_SXXEXX.find_iter(title);
    let marker = markers.next()?;
    if markers.next().is_some() {
        return None;
    }
    let mut name = title[..marker.start()].to_owned();
    let suffix = title[marker.end()..]
        .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '.' | '-' | '_' | ':'));
    let suffix = if suffix
        .get(..5)
        .is_some_and(|s| s.eq_ignore_ascii_case("movie"))
        && suffix
            .get(5..)?
            .starts_with(|c: char| c.is_whitespace() || c == ':')
    {
        &suffix[5..]
    } else {
        suffix
    };
    name.push(' ');
    name.push_str(suffix);
    Some((span.first, identity(&name)))
}

impl ReleaseMapping {
    pub(crate) async fn movie_for_listing(
        db: &mut sqlx::SqliteConnection,
        series_id: i64,
        title: &str,
        episodes: &[i32],
    ) -> Result<Option<Self>, sqlx::Error> {
        if title.len() > media::MAX_RELEASE_TITLE_BYTES
            || !SOURCE_SXXEXX
                .captures(title)
                .is_some_and(|c| c[1].parse::<i32>() == Ok(0))
        {
            return Ok(None);
        }
        let Some(owner) = series::get_by_id(db, series_id).await? else {
            return Ok(None);
        };
        if !movie_owner(&owner) {
            return Ok(None);
        }
        let mut titles = title.split('|');
        let feature = titles.next().unwrap_or_default();
        let Some((raw, heading)) = source_feature(feature).filter(|(raw, name)| {
            canonical(&owner, name)
                && titles
                    .all(|other| canonical(&owner, &identity(strip_release_tags(other.trim()))))
                && (episodes.is_empty() || episodes == [1] || episodes == [*raw])
        }) else {
            // The client can already own this job. Keep it tracked; import
            // preflight holds an unproved movie special before any file write.
            return Ok(None);
        };
        let mapping = Self {
            version: 1,
            anilist_id: owner.anilist_id,
            tv_series: false,
            source_first: raw,
            source_last: raw,
            target_first: 1,
            source_season: Some(0),
            basis: NumberingBasis::MovieSpecial,
            provider_heading: Some(heading),
            bound_source: None,
            grouped_upgrade: false,
            stranded_upgrade: false,
            paused_parent: None,
            missing_backfill: false,
            usenet_mirror: None,
        };
        mapping
            .validate()
            .map_err(|e| sqlx::Error::Decode(e.into()))?;
        Ok(Some(mapping))
    }

    pub(super) fn resolve_movie_file(
        &self,
        filename: &str,
        owner: &Series,
    ) -> Result<MappedFile, String> {
        self.validate()?;
        if !movie_owner(owner)
            || owner.anilist_id != self.anilist_id
            || !self.provider_heading().is_some_and(|h| canonical(owner, h))
            || !source_feature(filename)
                .is_some_and(|(raw, h)| raw == self.source_first && canonical(owner, &h))
        {
            return Err("Episode mapping: the video does not identify the same single feature as the listing".into());
        }
        episode_mapping::resolve_file(&[self.rule()], self.source_first, self.source_last)
            .map_err(|e| e.to_string())
    }
}
