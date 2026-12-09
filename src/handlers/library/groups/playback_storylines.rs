//! Independent stories within one library franchise. The same membership drives
//! the release list and Companion. Titles and shared-universe edges are not identities.
use super::Entry;
use serde::Serialize;
use std::collections::{HashMap, HashSet};

struct Definition {
    parent: i64,
    anchor: i64,
    title: &'static str,
    route: &'static [i64],
    companions: &'static [i64],
}

// AniList release identities. Initium Iter introduces Babylonia. The remaining
// shorts and promotional material belong to the entry without extending its route.
const DEFINITIONS: &[Definition] = &[Definition {
    parent: 19603,
    anchor: 97815,
    title: "Fate/Grand Order",
    route: &[97815, 103276, 103277, 110851, 103275, 116756],
    companions: &[100728, 100729, 101184],
}];

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::handlers::library) struct PlaybackStoryline {
    pub anchor_id: i64,
    pub title: &'static str,
    pub release_ids: Vec<i64>,
    pub route_ids: Vec<i64>,
}

pub(in crate::handlers::library) fn groups(
    entries: &[Entry],
    owner: i64,
) -> Vec<PlaybackStoryline> {
    resolve(entries, owner, DEFINITIONS)
}

fn resolve(entries: &[Entry], owner: i64, definitions: &[Definition]) -> Vec<PlaybackStoryline> {
    let known: HashSet<_> = entries.iter().map(|entry| entry.provider_id).collect();
    let definitions: Vec<_> = definitions
        .iter()
        .filter(|d| known.contains(&d.parent) && known.contains(&d.anchor) && d.anchor != owner)
        .collect();
    if definitions.is_empty() {
        return Vec::new();
    }

    let mut assigned = HashMap::new();
    let mut reserved = HashSet::from([owner]);
    for definition in &definitions {
        reserved.insert(definition.parent);
        for id in definition
            .route
            .iter()
            .chain(definition.companions)
            .copied()
        {
            if known.contains(&id) && assigned.insert(id, definition.anchor).is_some() {
                return Vec::new(); // Conflicting editorial definitions cannot split a franchise.
            }
        }
    }
    if reserved.iter().any(|id| assigned.contains_key(id)) {
        return Vec::new();
    }

    let mut inferred = Vec::new();
    loop {
        let mut additions = Vec::new();
        for entry in entries {
            let id = entry.provider_id;
            if assigned.contains_key(&id) || reserved.contains(&id) {
                continue;
            }
            let parents = story_parents(entry);
            if let Some(first) = parents.first().and_then(|id| assigned.get(id))
                && parents.iter().all(|id| assigned.get(id) == Some(first))
                && !entry
                    .watch_predecessors
                    .iter()
                    .any(|id| entry.has_conflicting_predecessor(*id))
            {
                additions.push((entry, *first));
            }
        }
        if additions.is_empty() {
            break;
        }
        additions.sort_by_key(|(e, _)| (e.date.is_empty(), &e.date, e.provider_id));
        for (entry, anchor) in additions {
            inferred.push(entry);
            assigned.insert(entry.provider_id, anchor);
        }
    }
    definitions
        .into_iter()
        .map(|d| {
            let mut route_ids: Vec<_> = d
                .route
                .iter()
                .copied()
                .filter(|id| known.contains(id))
                .collect();
            // Extend only an unbranched continuation of the route's last known
            // release. A side story can belong here without becoming the next episode.
            while let Some(&tail) = route_ids.last() {
                let mut next = inferred.iter().filter(|e| {
                    assigned.get(&e.provider_id) == Some(&d.anchor)
                        && !route_ids.contains(&e.provider_id)
                        && e.watch_predecessors.contains(&tail)
                        && story_parents(e).iter().all(|id| *id == tail)
                });
                let Some(single) = next.next() else { break };
                if next.next().is_some() {
                    break;
                }
                route_ids.push(single.provider_id);
            }
            let mut release_ids = route_ids.clone();
            for id in d
                .companions
                .iter()
                .copied()
                .chain(inferred.iter().map(|e| e.provider_id))
            {
                if assigned.get(&id) == Some(&d.anchor) && !release_ids.contains(&id) {
                    release_ids.push(id);
                }
            }
            PlaybackStoryline {
                anchor_id: d.anchor,
                title: d.title,
                release_ids,
                route_ids,
            }
        })
        .collect()
}

fn story_parents(entry: &Entry) -> Vec<i64> {
    let mut parents: Vec<_> = entry
        .watch_predecessors
        .iter()
        .copied()
        .chain(
            entry
                .links
                .iter()
                .filter(|l| {
                    matches!(
                        l.label.as_str(),
                        "Sequel to" | "Side story of" | "Spin-off of" | "Summary of"
                    )
                })
                .map(|l| l.peer_id),
        )
        .collect();
    if parents.is_empty() {
        // A newly announced prequel can have only a forward link to the known story.
        parents.extend(
            entry
                .links
                .iter()
                .filter(|l| {
                    l.label == "Prequel to"
                        && entry
                            .links
                            .iter()
                            .filter(|other| other.peer_id == l.peer_id)
                            .all(|other| other.label == l.label)
                })
                .map(|l| l.peer_id),
        );
    }
    parents
}

#[cfg(test)]
mod tests {
    use super::*;
    fn entry(id: i64, parents: &[i64]) -> Entry {
        Entry {
            provider_id: id,
            title: "Identical display name".into(),
            watch_predecessors: parents.to_vec(),
            ..Default::default()
        }
    }

    #[test]
    fn prequels_and_side_stories_stay_distinct_from_shared_universe_links() {
        use super::super::RelationLabel;
        let linked = |id: i64, label: &str| {
            let mut item = entry(id, &[]);
            item.links.push(RelationLabel {
                label: label.into(),
                peer: "Known story".into(),
                peer_id: 2,
                outside: false,
                within_group: true,
            });
            item
        };
        let definitions = [Definition {
            parent: 1,
            anchor: 2,
            title: "Branch",
            route: &[2],
            companions: &[],
        }];
        let entries = [
            entry(1, &[]),
            entry(2, &[]),
            linked(3, "Prequel to"),
            linked(4, "Side story of"),
            linked(5, "Related to"),
            linked(6, "Alternative to"),
        ];
        let groups = resolve(&entries, 1, &definitions);
        assert_eq!(groups[0].release_ids, [2, 3, 4]);
        assert_eq!(groups[0].route_ids, [2]);
    }

    #[test]
    fn new_continuations_inherit_one_stable_storyline_only() {
        let fixtures = [
            Definition {
                parent: 1,
                anchor: 2,
                title: "An independent story",
                route: &[2],
                companions: &[],
            },
            Definition {
                parent: 1,
                anchor: 3,
                title: "Another story",
                route: &[3],
                companions: &[],
            },
        ];
        let entries = [
            entry(7, &[6]),
            entry(6, &[2]),
            entry(9, &[2, 3]),
            entry(8, &[]),
            entry(10, &[2, 40]),
            entry(2, &[]),
            entry(3, &[]),
            entry(1, &[]),
        ];
        let groups = resolve(&entries, 1, &fixtures);
        assert_eq!(groups[0].release_ids, [2, 6, 7]);
        assert_eq!(groups[0].route_ids, [2, 6, 7]);
        assert_eq!(groups[1].release_ids, [3]);
        assert!(resolve(&entries[..3], 7, &fixtures).is_empty());
    }
}
