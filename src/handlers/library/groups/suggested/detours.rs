//! Evidence for the Add Anime guide. A side sequence has to end on its own.
//! Only a run of completed summaries can lead back to the main story.
use super::{Entry, Role, chronology, release_date};

pub(super) fn reliable(entry: &Entry) -> bool {
    let d = &entry.direct;
    !d.ambiguous
        && !d.outside
        && !d.format_conflict
        && entry.provider_id > 0
        && !matches!(entry.format.as_str(), "" | "MUSIC")
        && entry.related.as_ref().is_some_and(|release| {
            release.id == entry.provider_id
                && release.media_type == "ANIME"
                && release.format == entry.format
        })
}

fn pair(from: &Entry, to: &Entry) -> bool {
    from.provider_id != to.provider_id
        && reliable(from)
        && reliable(to)
        && from.direct.reports.get(&to.provider_id) == Some(&Role::Sequel)
        && to.direct.reports.get(&from.provider_id) == Some(&Role::Prequel)
        && !from
            .links
            .iter()
            .any(|link| link.peer_id == to.provider_id && link.label != "Prequel to")
        && !to.has_conflicting_predecessor(from.provider_id)
}

/// A display-only sequence can stop at a fork or start at a join. It can
/// never choose which of the competing links at that boundary to follow.
pub(in crate::handlers::library) fn linked(from: &Entry, to: &Entry) -> bool {
    !from.direct.branch
        && !to.direct.branch
        && from.direct.after.len() == 1
        && to.direct.before.len() == 1
        && pair(from, to)
        && chronology([from, to]).is_some()
}

/// The child's generic parent link alone does not distinguish a spin-off
/// from a side story. The parent's direct report supplies the exact role.
pub(in crate::handlers::library) fn typed_parent(
    entries: &[Entry],
    child: &Entry,
) -> Option<(i64, &'static str)> {
    if !child.direct.branch || !reliable(child) {
        return None;
    }
    let mut parents = child
        .direct
        .reports
        .iter()
        .filter(|(_, role)| matches!(role, Role::Parent | Role::FullStory));
    let (&id, &back) = parents.next()?;
    let parent = entries.iter().find(|e| e.provider_id == id)?;
    if parents.next().is_some() || !reliable(parent) {
        return None;
    }
    let label = match (parent.direct.reports.get(&child.provider_id)?, back) {
        (Role::Summary, Role::FullStory | Role::Parent) => "Summary of",
        (Role::SpinOff, Role::Parent) => "Spin-off of",
        (Role::SideStory, Role::Parent) => "Side story of",
        _ => return None,
    };
    // A competing one-sided parent report still vetoes this assignment.
    if child.links.iter().any(|link| match link.label.as_str() {
        "Related to" => link.peer_id != id,
        "Side story of" | "Spin-off of" | "Summary of" => link.peer_id != id || link.label != label,
        _ => link.peer_id == id,
    }) {
        return None;
    }
    Some((id, label))
}

/// No sequence is implied by these links. Side stories can premiere before
/// or alongside the parent, so compare no dates between siblings or parents.
pub(in crate::handlers::library) fn single_start(entries: &[Entry]) -> Option<&Entry> {
    let mut roots = entries.iter().filter(|e| !e.direct.branch);
    let root = roots.next()?;
    if entries.len() < 2 || roots.next().is_some() || root.direct.reports.len() != entries.len() - 1
    {
        return None;
    }
    chronology([root])?;
    for entry in entries {
        let d = &entry.direct;
        if !reliable(entry)
            || !d.before.is_empty()
            || !d.after.is_empty()
            || !d.alternatives.is_empty()
            || release_date(entry).is_none()
        {
            return None;
        }
        if entry.provider_id != root.provider_id
            && (d.reports.len() != 1
                || typed_parent(entries, entry)?.0 != root.provider_id
                || entry.links.iter().any(|l| l.peer_id != root.provider_id))
        {
            return None;
        }
    }
    Some(root)
}

pub(in crate::handlers::library) struct Detour {
    pub parent: i64,
    pub label: &'static str,
    pub releases: Vec<i64>,
    pub rejoin: Option<i64>,
}

pub(in crate::handlers::library) fn detours(entries: &[Entry]) -> Vec<Detour> {
    entries
        .iter()
        .filter(|entry| {
            let d = &entry.direct;
            d.branch && d.before.is_empty() && d.after.len() == 1
        })
        .filter_map(|first| trace(entries, first))
        .collect()
}

fn successor<'a>(entries: &'a [Entry], from: &Entry) -> Option<&'a Entry> {
    let after = &from.direct.after;
    if after.len() != 1 {
        return None;
    }
    let id = *after.first()?;
    let next = entries.iter().find(|e| e.provider_id == id)?;
    pair(from, next).then_some(next)
}

fn trace(entries: &[Entry], first: &Entry) -> Option<Detour> {
    let (parent, label) = typed_parent(entries, first)?;
    let root = entries.iter().find(|e| e.provider_id == parent)?;
    if root.direct.branch {
        return None;
    }
    // Establish the bypass independently. A summary is never used as the
    // missing connection between two releases.
    let rejoin = if label == "Summary of" {
        Some(successor(entries, root).filter(|e| !e.direct.branch)?)
    } else {
        None
    };
    let mut path = Vec::new();
    let mut current = first;
    loop {
        let d = &current.direct;
        if current.provider_id == parent
            || path.len() == entries.len()
            || !d.alternatives.is_empty()
            || current.links.iter().any(|l| l.label == "Alternative to")
        {
            return None;
        }
        if rejoin.is_some() {
            if d.edition_conflict
                || current.related.as_ref()?.status != "FINISHED"
                || typed_parent(entries, current)? != (parent, label)
            {
                return None;
            }
        } else if !path.is_empty() && d.branch {
            return None;
        }
        path.push(current);
        if rejoin.is_none() && d.after.is_empty() {
            chronology(path.iter().copied())?;
            break;
        }
        let next = successor(entries, current)?;
        let before = &next.direct.before;
        if let Some(join) = rejoin
            && next.provider_id == join.provider_id
        {
            // Both reciprocal edges were checked above. A third prequel
            // would leave a genuine choice unresolved.
            if before.len() != 2 {
                return None;
            }
            chronology(
                std::iter::once(root)
                    .chain(path.iter().copied())
                    .chain([join]),
            )?;
            break;
        }
        if before.len() != 1 {
            return None;
        }
        current = next;
    }
    Some(Detour {
        parent,
        label,
        releases: path.into_iter().map(|e| e.provider_id).collect(),
        rejoin: rejoin.map(|e| e.provider_id),
    })
}

#[cfg(test)]
mod tests {
    use super::super::{
        order,
        tests::{graph, ids},
    };
    use super::*;

    type Edge = (i64, &'static str, i64);
    const MAIN: &[Edge] = &[(1, "SEQUEL", 2), (2, "PREQUEL", 1)];
    const RECAP: &[Edge] = &[
        (1, "SEQUEL", 3),
        (3, "PREQUEL", 1),
        (1, "SUMMARY", 2),
        (2, "PARENT", 1),
        (2, "SEQUEL", 3),
        (3, "PREQUEL", 2),
    ];
    const DOUBLE: &[Edge] = &[
        (1, "SEQUEL", 4),
        (4, "PREQUEL", 1),
        (1, "SUMMARY", 2),
        (2, "FULL_STORY", 1),
        (1, "SUMMARY", 3),
        (3, "PARENT", 1),
        (2, "SEQUEL", 3),
        (3, "PREQUEL", 2),
        (3, "SEQUEL", 4),
        (4, "PREQUEL", 3),
    ];
    const SPIN_OFF: &[Edge] = &[
        (1, "SEQUEL", 2),
        (2, "PREQUEL", 1),
        (1, "SPIN_OFF", 3),
        (3, "PARENT", 1),
        (3, "SEQUEL", 4),
        (4, "PREQUEL", 3),
    ];

    fn entries(edges: &[Edge]) -> Vec<Entry> {
        graph(edges).group(Some(1)).pop().unwrap().entries
    }

    fn require_every_report(edges: &[Edge]) {
        for i in 0..edges.len() {
            let mut missing = edges.to_vec();
            missing.remove(i);
            assert_eq!(ids(graph(&missing)), None, "missing {:?}", edges[i]);
        }
    }

    #[test]
    fn bypasses_only_explicit_recaps_and_preserves_every_original_link() {
        assert_eq!(ids(graph(RECAP)), Some(vec![1, 3]));
        assert_eq!(ids(graph(DOUBLE)), Some(vec![1, 4]));
        require_every_report(RECAP);
        require_every_report(DOUBLE);
        let mut group = entries(&[DOUBLE, &[(4, "SEQUEL", 5), (5, "PREQUEL", 4)]].concat());
        group.reverse();
        let steps = order(&group).unwrap();
        assert_eq!(
            steps
                .iter()
                .map(|s| s.release.provider_id)
                .collect::<Vec<_>>(),
            [1, 4, 5]
        );
        assert_eq!(steps[1].release.watch_predecessors, [1, 3]);
        assert!(steps.iter().all(|s| s.alternative.is_none()));
        let detours = detours(&group);
        assert_eq!(detours.len(), 1);
        let route = &detours[0];
        assert_eq!(
            (route.parent, route.label, route.rejoin),
            (1, "Summary of", Some(4))
        );
        assert_eq!(route.releases, [2, 3]);
    }

    #[test]
    fn refuses_side_story_joins_extra_prequels_forks_and_later_rejoins() {
        for role in ["SPIN_OFF", "SIDE_STORY", "OTHER", "ALTERNATIVE"] {
            let mut changed = RECAP.to_vec();
            changed[2].1 = role;
            assert_eq!(ids(graph(&changed)), None, "{role}");
        }
        for extra in [
            &[(4, "SUMMARY", 2)][..],
            &[(2, "PARENT", 4)],
            &[(2, "ALTERNATIVE", 4)],
            &[(4, "ALTERNATIVE", 2)],
            &[(2, "OTHER", 3)],
            &[(1, "OTHER", 2)],
            &[(4, "SEQUEL", 3), (3, "PREQUEL", 4)],
            &[(2, "SEQUEL", 4), (4, "PREQUEL", 2)],
            &[(1, "SEQUEL", 4), (4, "PREQUEL", 1)],
        ] {
            assert_eq!(ids(graph(&[RECAP, extra].concat())), None, "{extra:?}");
        }
        let later = [
            &RECAP[..4],
            &[
                (2, "SEQUEL", 4),
                (4, "PREQUEL", 2),
                (3, "SEQUEL", 4),
                (4, "PREQUEL", 3),
            ],
        ]
        .concat();
        assert_eq!(ids(graph(&later)), None);
        let mut different_parent = DOUBLE.to_vec();
        different_parent[4].0 = 5;
        different_parent[5].2 = 5;
        assert_eq!(ids(graph(&different_parent)), None);
    }

    #[test]
    fn recap_must_be_complete_and_fit_strictly_between_parent_and_join() {
        for (status, date) in [
            ("RELEASING", "2002-01-01"),
            ("NOT_YET_RELEASED", ""),
            ("FINISHED", "2001-01-01"),
            ("FINISHED", "2003-01-01"),
            ("FINISHED", "2002-02-29"),
            ("FINISHED", "2002-01"),
        ] {
            let mut c = graph(RECAP);
            let e = c.entries.get_mut(&2).unwrap();
            e.date = date.into();
            let r = e.related.as_mut().unwrap();
            r.release_date = None;
            r.status = status.into();
            assert_eq!(ids(c), None, "{status} {date}");
        }
        for (status, format, date) in [
            ("RELEASING", "TV", None),
            ("FINISHED", "OVA", None),
            ("FINISHED", "TV", Some("2002-02-01")),
        ] {
            let mut c = graph(RECAP);
            let e = c.entries.get_mut(&2).unwrap();
            e.direct
                .check_metadata(e.related.as_ref(), status, format, date);
            assert_eq!(ids(c), None);
        }
    }

    #[test]
    fn detached_series_keeps_its_own_sequels_and_extras() {
        assert_eq!(ids(graph(SPIN_OFF)), Some(vec![1, 2]));
        require_every_report(SPIN_OFF);
        let more = [
            SPIN_OFF,
            &[
                (4, "SEQUEL", 5),
                (5, "PREQUEL", 4),
                (3, "SIDE_STORY", 6),
                (6, "PARENT", 3),
            ],
        ]
        .concat();
        let mut c = graph(&more);
        let end = c.entries.get_mut(&5).unwrap();
        end.date.clear();
        let rel = end.related.as_mut().unwrap();
        rel.status = "NOT_YET_RELEASED".into();
        rel.release_date = None;
        let group = c.group(Some(3)).pop().unwrap();
        let steps = order(&group.entries).unwrap();
        assert_eq!(
            steps
                .iter()
                .map(|s| s.release.provider_id)
                .collect::<Vec<_>>(),
            [1, 2]
        );
        let optional = detours(&group.entries);
        assert_eq!(optional.len(), 1);
        let route = &optional[0];
        assert_eq!(
            (route.parent, route.label, route.rejoin),
            (1, "Spin-off of", None)
        );
        assert_eq!(route.releases, [3, 4, 5]);
    }

    #[test]
    fn detached_series_cannot_hide_a_choice_cycle_merge_or_conflict() {
        for extra in [
            &[(2, "SPIN_OFF", 3)][..],
            &[(3, "PARENT_STORY", 2)],
            &[(4, "ALTERNATIVE", 2)],
            &[(2, "ALTERNATIVE", 4)],
            &[(3, "OTHER", 4)],
            &[(4, "SEQUEL", 3), (3, "PREQUEL", 4)],
            &[(4, "SEQUEL", 2), (2, "PREQUEL", 4)],
            &[(3, "SEQUEL", 5), (5, "PREQUEL", 3)],
            &[(2, "SEQUEL", 4), (4, "PREQUEL", 2)],
        ] {
            assert_eq!(ids(graph(&[SPIN_OFF, extra].concat())), None, "{extra:?}");
        }
        let mut c = graph(SPIN_OFF);
        let last = c.entries.get_mut(&4).unwrap();
        last.date = "2001-12-01".into();
        last.related.as_mut().unwrap().release_date = Some(last.date.clone());
        assert_eq!(ids(c), None);
    }

    #[test]
    fn a_single_parent_requires_every_extra_to_agree_both_ways() {
        let extras = [
            (2, "SIDE_STORY", 1),
            (1, "PARENT_STORY", 2),
            (2, "SPIN_OFF", 3),
            (3, "PARENT", 2),
            (2, "SUMMARY", 4),
            (4, "FULL_STORY", 2),
        ];
        assert_eq!(ids(graph(&extras)), Some(vec![2]));
        require_every_report(&extras);
        assert_eq!(ids(graph(&[])), None);
        for extra in [
            (1, "SEQUEL", 3),
            (3, "ALTERNATIVE", 4),
            (2, "OTHER", 5),
            (4, "PARENT", 2),
            (1, "PARENT", 4),
            (3, "CONTAINS", 5),
        ] {
            let mut edges = extras.to_vec();
            edges.push(extra);
            assert_eq!(ids(graph(&edges)), None, "{extra:?}");
        }
        let mut c = graph(&extras);
        c.entries
            .get_mut(&2)
            .unwrap()
            .related
            .as_mut()
            .unwrap()
            .status = "NOT_YET_RELEASED".into();
        assert_eq!(ids(c), None);
    }

    #[test]
    fn stretches_need_a_unique_direct_pair_and_consistent_metadata() {
        let check = |edges: &[Edge]| {
            let group = entries(edges);
            linked(&group[0], &group[1])
        };
        assert!(check(MAIN));
        assert!(check(&[MAIN, &[(1, "ALTERNATIVE", 3)]].concat()));
        assert!(!check(&MAIN[..1]));
        assert!(!check(&MAIN[1..]));
        for extra in [
            &[(1, "SEQUEL", 3), (3, "PREQUEL", 1)][..],
            &[(3, "SEQUEL", 2), (2, "PREQUEL", 3)],
            &[(2, "OTHER", 1)],
            &[(1, "SUMMARY", 2)],
            &[(3, "SPIN_OFF", 1)],
        ] {
            assert!(!check(&[MAIN, extra].concat()), "{extra:?}");
        }
        for (status, date, format, ok) in [
            ("NOT_YET_RELEASED", "2002", "TV", true),
            ("NOT_YET_RELEASED", "", "TV", true),
            ("NOT_YET_RELEASED", "", "", false),
            ("RELEASING", "2002-01-01", "TV", true),
            ("FINISHED", "2001-01-01", "TV", false),
            ("FINISHED", "2002-01", "TV", false),
            ("FINISHED", "2002-01-01", "MUSIC", false),
        ] {
            let mut group = entries(MAIN);
            let end = &mut group[1];
            end.date = date.into();
            end.format = format.into();
            let rel = end.related.as_mut().unwrap();
            rel.status = status.into();
            rel.format = format.into();
            rel.release_date = None;
            assert_eq!(linked(&group[0], &group[1]), ok, "{status} {date} {format}");
        }
    }
}
