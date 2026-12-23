use std::collections::{BTreeMap, HashMap, HashSet};

use crate::handlers::library::{
    availability::premiere_label,
    groups::{
        Entry,
        storylines::{
            Storyline,
            branches::{BranchKind, TimelineEdge},
        },
    },
};

use super::{facts, graph_view};

pub(in crate::handlers::library) struct BranchMap {
    pub graph: graph_view::GraphView,
    pub choices: Vec<BranchOption>,
    pub focus: i64,
    pub storyline_head: i64,
    pub focused: TimelineRelease,
    pub sequence: Vec<TimelineRelease>,
    pub groups: Vec<ConnectionGroup>,
    pub anisearch_path: String,
}

pub(in crate::handlers::library) struct Navigation<'a> {
    pub base: String,
    pub branch: Option<i64>,
    pub timeline: graph_view::Timeline,
    pub relations: &'a str,
}

impl Navigation<'_> {
    pub(super) fn path(&self, branch: i64, timeline: graph_view::Timeline) -> String {
        format!(
            "{}&branch={branch}{}",
            self.base,
            graph_view::graph_query(timeline, self.relations)
        )
    }

    pub(super) fn focus_path(&self, branch: i64, timeline: graph_view::Timeline) -> String {
        format!("{}#discover-branch-map", self.path(branch, timeline))
    }
}

pub(in crate::handlers::library) struct BranchOption {
    pub id: i64,
    pub title: String,
}

pub(in crate::handlers::library) struct TimelineRelease {
    pub id: i64,
    pub title: String,
    pub cover: String,
    pub facts: String,
    pub rating: Option<i32>,
    pub date: String,
    pub href: String,
    pub focus_href: String,
    pub active: bool,
}

pub(in crate::handlers::library) struct ConnectionGroup {
    pub label: &'static str,
    pub cards: Vec<ConnectionCard>,
}

pub(in crate::handlers::library) struct ConnectionCard {
    pub release: TimelineRelease,
    pub edges: Vec<ConnectionEdge>,
}

pub(in crate::handlers::library) struct ConnectionEdge {
    pub label: &'static str,
    pub target_title: String,
    pub target_href: String,
    pub solid: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Neighbor {
    id: i64,
    kind: BranchKind,
    outgoing: bool,
}

impl Neighbor {
    fn label(self) -> &'static str {
        use BranchKind::*;
        match (self.kind, self.outgoing) {
            (Sequence, true) => "Prequel to",
            (Sequence, false) => "Sequel to",
            (SpinOff, true) => "Parent of spin-off",
            (SpinOff, false) => "Spin-off of",
            (SideStory, true) => "Parent of side story",
            (SideStory, false) => "Side story of",
            (Recap, true) => "Original release for",
            (Recap, false) => "Recap of",
            (Alternative, _) => "Alternative to",
            (Related, _) => "Related to",
        }
    }

    fn group(self) -> GroupKind {
        use BranchKind::*;
        match (self.kind, self.outgoing) {
            (Sequence, _) => GroupKind::Sequence,
            (SpinOff, true) => GroupKind::SpinOff,
            (SideStory, true) => GroupKind::SideStory,
            (SpinOff | SideStory, false) => GroupKind::Parent,
            (Recap, true) => GroupKind::Recap,
            (Recap, false) => GroupKind::Original,
            (Alternative, _) => GroupKind::Alternative,
            (Related, _) => GroupKind::Related,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum GroupKind {
    Sequence,
    SpinOff,
    Parent,
    Recap,
    Original,
    SideStory,
    Alternative,
    Related,
}

impl GroupKind {
    fn label(self) -> &'static str {
        match self {
            Self::Sequence => "Prequels and sequels",
            Self::SpinOff => "Spin-offs",
            Self::Parent => "Parent releases",
            Self::Recap => "Recaps",
            Self::Original => "Original releases",
            Self::SideStory => "Side stories",
            Self::Alternative => "Alternative versions",
            Self::Related => "Other connections",
        }
    }
}

fn exact_neighbors(edges: &[TimelineEdge]) -> HashMap<i64, Vec<Neighbor>> {
    let mut neighbors: HashMap<i64, Vec<Neighbor>> = HashMap::new();
    for link in edges {
        neighbors
            .entry(link.from_release)
            .or_default()
            .push(Neighbor {
                id: link.to_release,
                kind: link.edge.kind,
                outgoing: true,
            });
        neighbors
            .entry(link.to_release)
            .or_default()
            .push(Neighbor {
                id: link.from_release,
                kind: link.edge.kind,
                outgoing: false,
            });
    }
    neighbors
}

pub(in crate::handlers::library) fn build(
    entries: &[Entry],
    sections: &[Storyline],
    edges: &[TimelineEdge],
    navigation: &Navigation<'_>,
    representative: i64,
    release_href: impl Fn(&Entry) -> String,
    cover: impl Fn(&Entry) -> String,
) -> Option<BranchMap> {
    let connected_heads: HashSet<_> = edges
        .iter()
        .flat_map(|link| [link.edge.from, link.edge.to])
        .collect();
    let storylines: HashMap<_, _> = sections
        .iter()
        .filter(|section| section.kind.can_select())
        .flat_map(|section| section.releases.iter().map(move |&id| (id, section)))
        .collect();
    let neighbors = exact_neighbors(edges);
    let choices: Vec<_> = entries
        .iter()
        .map(|entry| BranchOption {
            id: entry.provider_id,
            title: entry.title.clone(),
        })
        .collect();
    let focus = navigation
        .branch
        .filter(|id| choices.iter().any(|choice| choice.id == *id))
        .or_else(|| graph_view::recommended_start(entries, navigation.timeline))
        .or_else(|| {
            storylines
                .get(&representative)
                .map(|section| section.head())
                .filter(|head| connected_heads.contains(head))
        })
        .or_else(|| {
            connected_heads
                .contains(&representative)
                .then_some(representative)
        })
        .or_else(|| {
            choices
                .iter()
                .find(|choice| connected_heads.contains(&choice.id))
                .map(|choice| choice.id)
        })
        .or_else(|| {
            choices
                .iter()
                .find(|choice| choice.id == representative)
                .map(|choice| choice.id)
        })
        .or_else(|| choices.first().map(|choice| choice.id))?;

    let sequence_ids = storylines.get(&focus).map_or_else(
        || std::slice::from_ref(&focus),
        |section| section.releases.as_slice(),
    );
    let storyline_head = sequence_ids[0];
    let sequence_positions: HashMap<_, _> = sequence_ids
        .iter()
        .enumerate()
        .map(|(index, &id)| (id, index))
        .collect();
    let entries_by_id: HashMap<_, _> = entries
        .iter()
        .map(|entry| (entry.provider_id, entry))
        .collect();
    let focus_href = |id| navigation.focus_path(id, navigation.timeline);
    let release = |id| {
        let entry = entries_by_id[&id];
        let date = premiere_label(&entry.date);
        TimelineRelease {
            id,
            title: entry.title.clone(),
            cover: cover(entry),
            facts: facts(&entry.format, entry.episodes, None),
            rating: entry.rating,
            date: if date == "TBA" { String::new() } else { date },
            href: release_href(entry),
            focus_href: focus_href(id),
            active: id == focus,
        }
    };

    // Each directly connected release gets one card. A specific link to the
    // focus determines its group, while links to other sequence members remain
    // visible on the same card.
    let mut direct = HashMap::new();
    for neighbor in neighbors.get(&focus).into_iter().flatten() {
        if !sequence_positions.contains_key(&neighbor.id) {
            let group = neighbor.group();
            direct
                .entry(neighbor.id)
                .and_modify(|existing: &mut GroupKind| *existing = (*existing).min(group))
                .or_insert(group);
        }
    }
    let mut groups: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for entry in entries {
        let id = entry.provider_id;
        let Some(kind) = direct.get(&id) else {
            continue;
        };
        let mut ties: Vec<_> = neighbors[&id]
            .iter()
            .copied()
            .filter(|neighbor| sequence_positions.contains_key(&neighbor.id))
            .collect();
        let specific_targets: HashSet<_> = ties
            .iter()
            .filter(|tie| tie.kind != BranchKind::Related)
            .map(|tie| tie.id)
            .collect();
        ties.retain(|tie| tie.kind != BranchKind::Related || !specific_targets.contains(&tie.id));
        ties.sort_unstable_by_key(|tie| (sequence_positions[&tie.id], tie.kind, tie.outgoing));
        ties.dedup();
        let edges = ties
            .into_iter()
            .map(|tie| ConnectionEdge {
                label: tie.label(),
                target_title: entries_by_id[&tie.id].title.clone(),
                target_href: focus_href(tie.id),
                solid: tie.kind == BranchKind::Sequence,
            })
            .collect();
        groups.entry(*kind).or_default().push(ConnectionCard {
            release: release(id),
            edges,
        });
    }
    let groups: Vec<_> = groups
        .into_iter()
        .map(|(kind, cards)| ConnectionGroup {
            label: kind.label(),
            cards,
        })
        .collect();
    let displayed_provider_ids = sequence_ids.iter().copied().chain(
        groups
            .iter()
            .flat_map(|group| group.cards.iter().map(|card| card.release.id)),
    );

    Some(BranchMap {
        graph: graph_view::GraphView::build(entries, sections, edges, navigation, focus, release),
        choices,
        focus,
        storyline_head,
        focused: release(focus),
        sequence: sequence_ids.iter().copied().map(release).collect(),
        anisearch_path: super::detail::anisearch::relations_path(focus, displayed_provider_ids),
        groups,
    })
}
