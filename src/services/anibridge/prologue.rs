//! Some providers count two short segments per regular episode, with a
//! separate prologue. A ratio is never a rule for mapping individual files.
//! Require direct, complete special + regular ranges in other namespaces.

use std::collections::{BTreeMap, HashMap};

use serde_json::Value;

use super::{MalEpisodePlan, episode_mappings, parse_episode_range};
use crate::services::anilist::MAX_PLAUSIBLE_EPISODES;
use crate::services::anime_relations;

#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub(crate) struct Plan {
    pub count: i32,
    pub primary_mal: i64,
    prologue_mal: i64,
    // Preserve which providers agreed so identity changes invalidate a receipt.
    shows: BTreeMap<String, i64>,
}

pub(crate) async fn lookup(id: i64) -> Result<Option<Plan>, String> {
    Ok(episode_mappings().await?.prologues.get(&id).cloned())
}

pub(super) fn candidates(data: &Value, plans: &HashMap<i64, MalEpisodePlan>) -> HashMap<i64, Plan> {
    let Some(entries) = data.as_object() else {
        return HashMap::new();
    };
    let mut groups: HashMap<i64, Vec<(&str, &Value)>> = HashMap::new();
    for (key, targets) in entries {
        if !matches!(
            key.split(':').next(),
            Some("anidb" | "tmdb_show" | "tvdb_show" | "mal")
        ) {
            continue;
        }
        for target in targets.as_object().into_iter().flat_map(|o| o.keys()) {
            let Some(id) = target
                .strip_prefix("anilist:")
                .and_then(|n| n.parse::<i64>().ok())
            else {
                continue;
            };
            if plans.get(&id).is_some_and(|p| p.unsupported) {
                groups.entry(id).or_default().push((key, targets));
            }
        }
    }
    groups
        .into_iter()
        .filter_map(|(id, rows)| Some((id, resolve(id, &rows)?)))
        .collect()
}

fn resolve(id: i64, rows: &[(&str, &Value)]) -> Option<Plan> {
    let target = format!("anilist:{id}");
    let mut primary = None;
    let mut prologue = None;
    let mut pairs = BTreeMap::new();
    let mut regular = None;
    for &(key, targets) in rows {
        let targets = targets.as_object()?;
        let ranges = targets.get(&target)?.as_object()?;
        if ranges.len() != 1 {
            return None;
        }
        let (from, to) = ranges.iter().next()?;
        let (start, end) = parse_episode_range(from)?;
        let to = to.as_str()?;
        let mut parts = key.split(':');
        let provider = parts.next()?;
        let show = parts.next()?.parse::<i64>().ok().filter(|n| *n > 0)?;
        let component = parts.next();
        if start != 1 || parts.next().is_some() {
            return None;
        }
        // The same show can list unrelated specials at later positions.
        // Never allow another owner to claim any part of the range we use.
        for (other, edges) in targets {
            if other == &target || !other.starts_with("anilist:") {
                continue;
            }
            let edges = edges.as_object()?;
            if edges.is_empty()
                || edges
                    .keys()
                    .any(|k| parse_episode_range(k).is_none_or(|(a, _)| a <= end))
            {
                return None;
            }
        }
        let special = end == 1 && to == "1";
        if provider == "mal" {
            if component.is_some() {
                return None;
            }
            if special {
                if prologue.replace(show).is_some() {
                    return None;
                }
            } else {
                let (first, count) = parse_episode_range(to.strip_suffix("|2")?)?;
                if first != 2
                    || !(3..=MAX_PLAUSIBLE_EPISODES).contains(&count)
                    || end != 2 * (count - 1)
                    || primary.replace((show, count)).is_some()
                {
                    return None;
                }
            }
            continue;
        }
        let (seen_show, seen_special, seen_main) =
            pairs.entry(provider).or_insert((show, false, false));
        if *seen_show != show {
            return None;
        }
        match (provider, component?, special) {
            ("anidb", "S", true) | ("tmdb_show" | "tvdb_show", "s0", true) if !*seen_special => {
                *seen_special = true
            }
            ("anidb", "R", false) | ("tmdb_show" | "tvdb_show", "s1", false) if !*seen_main => {
                let (first, last) = parse_episode_range(to)?;
                if first != 2 || end != last - 1 || regular.replace(last).is_some_and(|n| n != last)
                {
                    return None;
                }
                *seen_main = true;
            }
            _ => return None,
        }
    }
    let (primary_mal, count) = primary?;
    let prologue_mal = prologue?;
    if primary_mal == prologue_mal
        || regular? != count
        || pairs.len() < 2
        || has_redirect(id, [primary_mal, prologue_mal])
        || pairs.values().any(|(_, s, r)| !*s || !*r)
    {
        return None;
    }
    Some(Plan {
        count,
        primary_mal,
        prologue_mal,
        shows: pairs
            .into_iter()
            .map(|(k, (show, _, _))| (k.to_owned(), show))
            .collect(),
    })
}

// The ordinary offset index deliberately drops episode-zero redirects.
// Check both sides of the original rules before treating 00 as a prologue.
fn has_redirect(id: i64, mal: [i64; 2]) -> bool {
    static RULES: std::sync::LazyLock<anime_relations::RuleFile> =
        std::sync::LazyLock::new(|| anime_relations::parse(anime_relations::RULES_TEXT));
    RULES.rules.iter().any(|rule| {
        [rule.src, rule.dst]
            .iter()
            .any(|owner| owner.anilist == Some(id) || owner.mal.is_some_and(|m| mal.contains(&m)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn episode_zero_can_belong_to_another_entry() {
        assert!(has_redirect(19759, [10, 11]));
        assert!(has_redirect(100, [10, 19759]));
    }

    #[test]
    fn only_direct_consistent_pairs_can_support_a_prologue() {
        let data = json!({
         "mal:10":{"anilist:100":{"1-14":"2-8|2"}},
         "mal:11":{"anilist:100":{"1":"1"}},
         "anidb:12:R":{"anilist:100":{"1-7":"2-8"}},
         "anidb:12:S":{"anilist:100":{"1":"1"}},
         "tvdb_show:13:s1":{"anilist:100":{"1-7":"2-8"}},
         "tvdb_show:13:s0":{"anilist:100":{"1":"1"},"anilist:200":{"16":"1"}}
        });
        let parse = |data: &Value| super::super::build_cache(data);
        let cache = parse(&data);
        assert!(cache.mal_episode_plans[&100].source_slots().is_err());
        assert_eq!(cache.prologues[&100].count, 8);
        for (key, value) in [
            ("mal:10", json!({"anilist:100":{"1-12":"2-8|2"}})),
            ("mal:11", json!({"anilist:100":{"1":"2"}})),
            (
                "tvdb_show:13:s0",
                json!({"anilist:100":{"1":"1"},"anilist:200":{"1":"1"}}),
            ),
            ("anidb:12:R", json!({"anilist:100":{"1-7":"1-7"}})),
            ("tmdb_show:20:s1", json!({"anilist:100":{"1-7":"1-7"}})),
        ] {
            let mut bad = data.clone();
            bad[key] = value;
            assert!(parse(&bad).prologues.is_empty(), "{key}");
        }
        let mut one = data;
        one.as_object_mut()
            .unwrap()
            .retain(|k, _| !k.starts_with("anidb"));
        assert!(parse(&one).prologues.is_empty());
    }
}
