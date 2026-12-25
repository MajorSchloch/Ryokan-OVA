//! Some mappings attach two complete seasons to the same entry, or one
//! complete episode list to two entries. Only consider that exact collision.
//! A curated redirect identifies the two provider pairs and their boundary.
//! The live AniList relation and the dates in the MAL list must also agree.

use std::collections::{HashMap, HashSet};

use super::MalEpisodePlan;
use crate::services::{
    anilist::{AnimeDetail, MAX_PLAUSIBLE_EPISODES},
    anime_relations::{self, Rule},
};
use chrono::NaiveDate;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    al: i64,
    mal: i64,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Pair {
    first: Entry,
    second: Entry,
    count: i32,
}

impl Pair {
    fn from_rule(rule: &Rule) -> Option<Self> {
        let first = Entry {
            al: rule.src.anilist?,
            mal: rule.src.mal?,
        };
        let second = Entry {
            al: rule.dst.anilist?,
            mal: rule.dst.mal?,
        };
        let count = rule.dst_range.end?;
        (first.al != second.al
            && first.mal != second.mal
            && (2..=MAX_PLAUSIBLE_EPISODES).contains(&count)
            && rule.dst_range.start == 1
            && rule.src_range.start == count + 1
            && rule.src_range.end == Some(2 * count))
        .then_some(Self {
            first,
            second,
            count,
        })
    }

    fn collision(&self, data: &serde_json::Value, plans: &HashMap<i64, MalEpisodePlan>) -> bool {
        let owners = [self.first, self.second];
        let range = format!("1-{}", self.count);
        let mut edges = Vec::new();
        for entry in owners {
            let Some(plan) = plans.get(&entry.al) else {
                continue;
            };
            if plan.unsupported {
                return false;
            }
            for source in &plan.sources {
                if !owners.iter().any(|e| e.mal == source.mal_id) {
                    return false;
                }
                let row = &data[format!("mal:{}", source.mal_id)][format!("anilist:{}", entry.al)];
                // Check the original interval. Open ranges can look finite after parsing.
                if row.as_object().is_none_or(|obj| obj.len() != 1) || row[&range] != range {
                    return false;
                }
                edges.push(Entry {
                    al: entry.al,
                    mal: source.mal_id,
                });
            }
        }
        // Exactly one correct link and one duplicated link. Reject full swaps,
        // third-party links and any extra ranges on either MAL entry.
        if edges.len() != 2 || edges.iter().filter(|e| owners.contains(e)).count() != 1 {
            return false;
        }
        owners.iter().all(|owner| {
            let Some(links) = data.get(format!("mal:{}", owner.mal)) else {
                return true;
            };
            links.as_object().is_some_and(|links| {
                links
                    .iter()
                    .filter(|(key, value)| {
                        key.starts_with("anilist:")
                            && !value.as_object().is_some_and(|v| v.is_empty())
                    })
                    .count()
                    == edges.iter().filter(|edge| edge.mal == owner.mal).count()
            })
        })
    }

    pub(super) fn title_source(&self, entry_id: i64, detail: &AnimeDetail) -> Option<TitleSource> {
        let (this, sibling, direction) = if detail.id == self.first.al {
            (self.first, self.second, "SEQUEL")
        } else {
            (self.second, self.first, "PREQUEL")
        };
        if entry_id != detail.id
            || detail.id != this.al
            || detail.id_mal != Some(this.mal)
            || detail.format != "TV"
            || detail.status != "FINISHED"
            || detail.episodes != Some(self.count)
        {
            return None;
        }
        let mut links = detail.relations.iter().filter(|r| {
            r.media_type == "ANIME"
                && (r.id == sibling.al
                    || r.id_mal == Some(sibling.mal)
                    || r.id_mal == Some(this.mal)
                    || (r.relation_type == direction && r.format == "TV"))
        });
        let link = links.next()?;
        if links.next().is_some()
            || link.id != sibling.al
            || link.id_mal != Some(sibling.mal)
            || link.relation_type != direction
            || link.format != "TV"
            || link.status != "FINISHED"
            || link.episodes != Some(self.count)
        {
            return None;
        }
        let start = detail.release_date.as_deref()?.parse::<NaiveDate>().ok()?;
        let other = link.release_date.as_deref()?.parse::<NaiveDate>().ok()?;
        let is_first = this == self.first;
        if start == other || (start < other) != is_first {
            return None;
        }
        Some(TitleSource {
            mal_id: this.mal,
            count: self.count,
            start,
            next: is_first.then_some(other),
        })
    }
}

static PAIRS: std::sync::LazyLock<Vec<Pair>> = std::sync::LazyLock::new(|| {
    anime_relations::parse(anime_relations::RULES_TEXT)
        .rules
        .iter()
        .filter_map(Pair::from_rule)
        .collect()
});

pub(super) fn has_rule(id: i64) -> bool {
    PAIRS
        .iter()
        .any(|pair| id == pair.first.al || id == pair.second.al)
}

pub(super) fn candidates(
    data: &serde_json::Value,
    plans: &HashMap<i64, MalEpisodePlan>,
) -> HashMap<i64, Pair> {
    let mut pairs = HashMap::new();
    let mut ambiguous = HashSet::new();
    for &pair in PAIRS.iter() {
        if pair.collision(data, plans) {
            for id in [pair.first.al, pair.second.al] {
                if pairs.insert(id, pair).is_some() {
                    ambiguous.insert(id);
                }
            }
        }
    }
    pairs.retain(|_, pair| {
        !ambiguous.contains(&pair.first.al) && !ambiguous.contains(&pair.second.al)
    });
    pairs
}

pub(crate) struct TitleSource {
    pub(crate) mal_id: i64,
    pub(crate) count: i32,
    start: NaiveDate,
    next: Option<NaiveDate>,
}

impl TitleSource {
    pub(crate) fn confirms(
        &self,
        episodes: &HashMap<i32, crate::services::jikan::EpisodeInfo>,
    ) -> bool {
        if episodes.len() != self.count as usize {
            return false;
        }
        let mut last = None;
        for n in 1..=self.count {
            let Some(ep) = episodes.get(&n) else {
                return false;
            };
            let Ok(aired) = ep.aired.parse::<NaiveDate>() else {
                return false;
            };
            if !crate::services::jikan::has_episode_title(n, &ep.title)
                || (n == 1 && aired != self.start)
                || last.is_some_and(|date| aired <= date)
                || self.next.is_some_and(|date| aired >= date)
            {
                return false;
            }
            last = Some(aired);
        }
        true
    }
}

#[cfg(test)]
mod tests;
