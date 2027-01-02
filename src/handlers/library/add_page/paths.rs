//! Add Anime's partial guidance is for browsing only. Unlike a full first-watch
//! route, a connected stretch never recommends additions or claims a starting point.
use std::collections::{HashMap, HashSet};

use super::{
    AddPage, ReleaseOrder,
    discovery::{FranchiseRelease, ReleaseSection},
    first_watch::{self, Guide},
};
use crate::handlers::library::groups::{Entry, suggested};

pub(super) struct Context {
    pub focus: Option<i64>,
    pub ordered: bool,
    pub label: &'static str,
}

impl Context {
    pub fn focused(&self, id: &i64) -> bool {
        self.focus == Some(*id)
    }
}

pub(super) struct Outline {
    focus: i64,
    groups: Vec<(Vec<i64>, &'static str, bool)>,
}

impl Outline {
    pub(super) fn sections(
        self,
        rows: impl Iterator<Item = FranchiseRelease>,
    ) -> Vec<ReleaseSection> {
        let mut rows: HashMap<_, _> = rows.map(|row| (row.id, row)).collect();
        let mut sections = Vec::new();
        for (ids, label, ordered) in self.groups {
            let Some(&head) = ids.first() else { continue };
            let releases: Vec<_> = ids.iter().map(|id| rows.remove(id).unwrap()).collect();
            let title = if ordered || ids.len() == 1 {
                releases[0].row.title.clone()
            } else {
                label.to_owned()
            };
            let mut section = ReleaseSection::new(format!("path-{head}"), title, releases);
            section.path = Some(Context {
                focus: ids.contains(&self.focus).then_some(self.focus),
                ordered,
                label,
            });
            sections.push(section);
        }
        debug_assert!(rows.is_empty());
        sections
    }
}

// Use direct evidence for both ends of each edge. A fork or a join ends a
// stretch. Dates only veto links, they never join two unrelated components.
fn stretches(entries: &[Entry]) -> Vec<Vec<i64>> {
    let by_id: HashMap<_, _> = entries.iter().map(|e| (e.provider_id, e)).collect();
    let mut next = HashMap::new();
    let mut preceded = HashSet::new();
    for to in entries {
        if let [id] = to.watch_predecessors.as_slice()
            && let Some(from) = by_id.get(id)
            && suggested::linked(from, to)
        {
            next.insert(*id, to.provider_id);
            preceded.insert(to.provider_id);
        }
    }
    let mut paths = Vec::new();
    for e in entries {
        let id = e.provider_id;
        if preceded.contains(&id) || !next.contains_key(&id) {
            continue;
        }
        let mut path = vec![id];
        let mut current = id;
        while let Some(step) = next.remove(&current) {
            path.push(step);
            current = step;
        }
        // A date mismatch can hide the closing edge of a cycle. Check
        // the unfiltered predecessors before presenting what remains.
        let mut pending = e.watch_predecessors.clone();
        let mut ancestors = HashSet::new();
        while let Some(peer) = pending.pop() {
            if ancestors.insert(peer)
                && let Some(entry) = by_id.get(&peer)
            {
                pending.extend(&entry.watch_predecessors);
            }
        }
        if !ancestors.contains(&id) {
            paths.push(path);
        }
    }
    paths
}

pub(super) fn outline(
    entries: &[Entry],
    seed: i64,
    view: &AddPage,
    guide: Option<&Guide>,
) -> Option<Outline> {
    if !matches!(view.order, ReleaseOrder::Auto | ReleaseOrder::Storylines)
        || view.guide_input.is_some()
        || entries.len() < 2
        || entries
            .iter()
            .any(|e| first_watch::editorial(e.provider_id))
    {
        return None;
    }
    let focus = entries
        .iter()
        .find(|e| e.provider_id == seed || e.library_provider_id == Some(seed))?
        .provider_id;
    // Keep an explicit visit to a branch on that branch. When opening a
    // main release, the full guide (including version choices) takes priority.
    if guide.is_some_and(|g| g.core().any(|p| p.id == focus)) {
        return None;
    }

    let mut groups = Vec::new();
    let mut placed = HashSet::new();
    // Keep an already verified main path intact across recap joins. Never
    // flatten competing editions into consecutive steps.
    if let Some(guide) = guide
        && guide.steps.len() >= 2
        && !guide.steps.iter().any(|step| step.choose_one)
    {
        let main: Vec<_> = guide.core().map(|p| p.id).collect();
        placed.extend(main.iter().copied());
        groups.push((main, "Main story", true));
    }
    for branch in suggested::detours(entries) {
        if branch.rejoin.is_none() {
            placed.extend(branch.releases.iter().copied());
            let label = if branch.label == "Spin-off of" {
                "Spin-off sequence"
            } else {
                "Side story sequence"
            };
            groups.push((branch.releases, label, true));
        }
    }
    for path in stretches(entries) {
        if path.iter().any(|id| placed.contains(id)) {
            continue;
        }
        placed.extend(path.iter().copied());
        let all_formats = |formats: &[&str]| {
            entries
                .iter()
                .filter(|e| path.contains(&e.provider_id))
                .all(|e| formats.contains(&e.format.as_str()))
        };
        let label = if all_formats(&["MOVIE"]) {
            "Movie path"
        } else if all_formats(&["TV", "TV_SHORT"]) {
            "TV path"
        } else {
            "Sequel path"
        };
        groups.push((path, label, true));
    }
    if groups.is_empty() {
        return None;
    }

    let mut extras = Vec::new();
    let mut recaps = Vec::new();
    let mut other = Vec::new();
    let mut tracked = HashSet::new();
    for e in entries {
        let id = e.provider_id;
        if e.series_id.is_some() {
            tracked.insert(id);
        }
        if placed.contains(&id) {
            continue;
        }
        let role = suggested::typed_parent(entries, e).map(|(_, label)| label);
        if id == focus {
            let label = match role {
                Some("Summary of") => "Recap",
                Some("Side story of") => "Side story",
                Some("Spin-off of") => "Spin-off",
                _ => "Position unclear",
            };
            groups.push((vec![id], label, false));
        } else {
            match role {
                Some("Summary of") => recaps.push(id),
                Some("Side story of" | "Spin-off of") => extras.push(id),
                _ => other.push(id),
            }
        }
    }
    groups.sort_by_key(|(ids, _, _)| {
        (
            !ids.contains(&focus),
            !ids.iter().any(|id| tracked.contains(id)),
        )
    });
    groups.extend([
        (extras, "Side stories and spin-offs", false),
        (recaps, "Recaps", false),
        (other, "No confirmed position", false),
    ]);
    Some(Outline { focus, groups })
}
