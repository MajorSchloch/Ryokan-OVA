//! A labelled re-edit is not a numbering scheme. Only reopen an installed
//! slot when two timed title cards identify *other* broadcast episodes.
//! Never split, redirect or infer coverage from the number on the cut.
use super::season::Installed;
use std::time::Duration;

use super::super::subtitle_guard::unlabelled::{extract_ass, timestamp_seconds};
use super::{HashMap, Path, SqlitePool, cached, checked, near, special};

pub(super) struct Broadcast {
    pub season: i32,
    pub references: HashMap<i32, Installed>,
    pub baseline: tokio::sync::OnceCell<Option<f64>>,
    titles: HashMap<String, Option<i32>>,
}

fn key(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

impl Broadcast {
    pub async fn load(db: &SqlitePool, series: i64, count: i32) -> Option<Self> {
        let season: i32 = sqlx::query_scalar(
            "SELECT COALESCE(tvdb_season,CASE WHEN cumulative_prior_episodes=0 THEN 1 END)
             FROM series WHERE id=? AND upper(format)='TV'",
        )
        .bind(series)
        .fetch_one(db)
        .await
        .ok()?;
        let rows: Vec<(i32, String)> = sqlx::query_as(
            "SELECT episode_number,title_english FROM series_episode_metadata
             WHERE series_id=? AND episode_number BETWEEN 1 AND ? ORDER BY episode_number",
        )
        .bind(series)
        .bind(count)
        .fetch_all(db)
        .await
        .ok()?;
        Self::new(season, count, rows)
    }

    fn new(season: i32, count: i32, rows: Vec<(i32, String)>) -> Option<Self> {
        if season < 1 || count < 3 || rows.len() != count as usize {
            return None;
        }
        let mut titles = HashMap::new();
        for (index, (episode, title)) in rows.into_iter().enumerate() {
            let name = key(&title);
            if episode != index as i32 + 1 || name.is_empty() {
                return None;
            }
            titles
                .entry(name)
                .and_modify(|v| *v = None)
                .or_insert(Some(episode));
        }
        Some(Self {
            season,
            references: HashMap::new(),
            baseline: Default::default(),
            titles,
        })
    }

    fn pair(&self, ass: &str, duration: f64, slot: i32) -> Option<(i32, i32)> {
        let mut cards = [None; 2];
        let mut styled = false;
        for line in ass.lines().filter_map(|s| s.strip_prefix("Dialogue:")) {
            let mut fields = line.splitn(10, ',').skip(1);
            let start = timestamp_seconds(fields.next()?)?;
            let end = timestamp_seconds(fields.next()?)?;
            let style = fields.next()?.trim();
            let text = fields.nth(5)?;
            // Strip presentation overrides, preserving words and line breaks.
            let mut rest = text;
            let mut visible = String::new();
            while let Some((before, after)) = rest.split_once('{') {
                visible.push_str(before);
                rest = after.split_once('}')?.1;
            }
            visible.push_str(rest);
            let name = key(&visible
                .replace("\\N", " ")
                .replace("\\n", " ")
                .replace("\\h", " "));
            let title_style = style.eq_ignore_ascii_case("Episode Title");
            // A short name spoken in dialogue is common. An unidentified
            // title card, a shared title, or a match to this slot vetoes repair.
            if name.is_empty() || (!title_style && name.chars().count() < 12) {
                continue;
            }
            let Some(&episode) = self.titles.get(&name) else {
                if title_style {
                    return None;
                }
                continue;
            };
            let episode = episode?;
            if episode == slot || name.chars().count() < 12 {
                return None;
            }
            let half = match start / duration {
                0.43..=0.55 => 0,
                0.88..=1.0 => 1,
                _ => return None,
            };
            if !(1.0..=15.0).contains(&(end - start))
                || end > duration + 1.0
                || cards[half].replace(episode).is_some_and(|e| e != episode)
            {
                return None;
            }
            styled |= title_style;
        }
        let [Some(a), Some(b)] = cards else {
            return None;
        };
        (styled && a.checked_add(1) == Some(b)).then_some((a, b))
    }

    pub async fn verify(
        &self,
        db: &SqlitePool,
        path: &Path,
        identity: &super::FileIdentity,
        expected: f64,
        slot: i32,
    ) -> Option<(i32, i32)> {
        let info = cached(db, path).await?;
        let duration = info.duration_seconds?;
        if &info.identity != identity || !near(duration, expected * 2.) || info.video.len() != 1 {
            return None;
        }
        // Compare like-language metadata only. This is separate from the
        // user's audio and selectable subtitle requirements for a new file.
        let tracks: Vec<_> = info
            .subtitles
            .iter()
            .filter(|s| {
                s.valid
                    && !s.external
                    && !s.forced
                    && !s.signs_only
                    && s.language.as_deref() == Some("en")
            })
            .collect();
        if !(1..=2).contains(&tracks.len()) {
            return None;
        }
        let mut found = None;
        for track in tracks {
            if track.codec != "ass" {
                return None;
            }
            let ass =
                tokio::time::timeout(Duration::from_secs(90), extract_ass(path, track.index?))
                    .await
                    .ok()??;
            let pair = self.pair(&ass, duration, slot)?;
            if found.replace(pair).is_some_and(|other| other != pair) {
                return None;
            }
        }
        if !special::has_picture(path, duration).await
            || checked(path).await.as_ref() != Some(identity)
        {
            return None;
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const MIDDLE: &str =
        r"Dialogue: 0,0:23:20.00,0:23:23.00,Default,,0,0,0,,{\pos(10,20)}The lost\Nstation";
    const END: &str = "Dialogue: 0,0:47:21.00,0:47:25.00,Episode Title,,0,0,0,,Snow, on the fields";
    fn names() -> Vec<(i32, String)> {
        [
            "Our first morning",
            "The lost station",
            "Snow on the fields",
            "Into the city",
        ]
        .into_iter()
        .enumerate()
        .map(|(i, name)| (i as i32 + 1, name.to_string()))
        .collect()
    }

    #[test]
    fn cards_prove_a_conflict_without_predicting_a_numbering_offset() {
        let c = Broadcast::new(1, 4, names()).unwrap();
        let both = format!("{MIDDLE}\n{END}");
        assert_eq!(c.pair(&both, 2900., 4), Some((2, 3)));
        // A premiere, a single preview, the current slot, or a spoken
        // line that happens to be a title must not be enough.
        assert_eq!(c.pair(END, 2900., 1), None);
        for slot in [2, 3] {
            assert_eq!(c.pair(&both, 2900., slot), None);
        }
        for text in [
            both.replace("Episode Title", "Default"),
            both.replace("Snow, on the fields", "Into the city"),
            both.replace("0:23", "0:43"),
            both.replace("0:47:25", "0:47:20"),
            both.replace("0:47:21", "invalid"),
            format!("{both}\n{END} extra text"),
            format!(
                "{both}\n{}",
                END.replace("Snow, on the fields", "Our first morning")
            ),
        ] {
            assert_eq!(c.pair(&text, 2900., 4), None, "{text}");
        }
    }

    #[test]
    fn ambiguous_short_or_incomplete_episode_metadata_cannot_prove_a_pair() {
        assert!(Broadcast::new(1, 5, names()).is_none());
        let mut rows = names();
        rows[0].1 = "The Lost Station!".into();
        let both = format!("{MIDDLE}\n{END}");
        assert!(
            Broadcast::new(1, 4, rows)
                .unwrap()
                .pair(&both, 2900., 4)
                .is_none()
        );
        let mut rows = names();
        rows[2].1 = "Snow".into();
        let short = both.replace("Snow, on the fields", "Snow");
        assert!(
            Broadcast::new(1, 4, rows)
                .unwrap()
                .pair(&short, 2900., 4)
                .is_none()
        );
    }
}
