//! Display verified relationships independently of editorial watch routes.
use std::collections::{BTreeSet, HashMap, HashSet};

use serde::Deserialize;

use crate::handlers::library::groups::{
    self, Entry,
    storylines::{
        Storyline,
        branches::{BranchKind, TimelineEdge},
    },
};

use super::{
    branch_map::{Navigation, TimelineRelease},
    curated_guides::{self, CuratedGuide, CuratedRoute},
};

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(in crate::handlers::library) enum Timeline {
    FirstWatch,
    Story,
    Sequence,
    Premiere,
    #[default]
    #[serde(other)]
    Auto,
}

impl Timeline {
    pub fn from_param(value: &str) -> Self {
        match value {
            "first-watch" => Self::FirstWatch,
            "story" => Self::Story,
            "sequence" => Self::Sequence,
            "premiere" => Self::Premiere,
            _ => Self::Auto,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::FirstWatch => "first-watch",
            Self::Story => "story",
            Self::Sequence => "sequence",
            Self::Premiere => "premiere",
            Self::Auto => "",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::FirstWatch => "First watch",
            Self::Story => "Story chronology",
            Self::Sequence => "Known sequence",
            Self::Premiere | Self::Auto => "Premiere dates",
        }
    }

    pub fn query(self) -> String {
        if self == Self::Auto {
            String::new()
        } else {
            format!("&timeline={}", self.as_str())
        }
    }
}

pub(in crate::handlers::library) fn relation_filters(raw: &str) -> String {
    raw.split(',')
        .filter(|filter| {
            let Some((kind, mode)) = filter.split_once(':') else {
                return false;
            };
            matches!(
                kind,
                "sequence" | "spin-off" | "side-story" | "recap" | "alternative" | "related"
            ) && matches!(mode, "hide" | "highlight")
        })
        .take(6)
        .collect::<Vec<_>>()
        .join(",")
}

pub(super) fn graph_query(timeline: Timeline, relations: &str) -> String {
    let mut query = timeline.query();
    if !relations.is_empty() {
        query.push_str(&format!("&relations={}", urlencoding::encode(relations)));
    }
    query
}

pub(in crate::handlers::library) struct GraphView {
    pub timeline: Timeline,
    pub lenses: Vec<LensLink>,
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
    pub guidance: Option<Guidance>,
    pub has_guide: bool,
    pub relations: String,
}

pub(in crate::handlers::library) struct LensLink {
    pub label: &'static str,
    pub href: String,
    pub active: bool,
}

pub(in crate::handlers::library) struct GraphNode {
    pub release: TimelineRelease,
    pub step: Option<usize>,
    pub next: Option<i64>,
    pub role: &'static str,
    pub note: &'static str,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::handlers::library) struct GraphEdge {
    pub from: i64,
    pub to: i64,
    kind: BranchKind,
}

impl GraphEdge {
    pub fn slug(&self) -> &'static str {
        match self.kind {
            BranchKind::Sequence => "sequence",
            BranchKind::SpinOff => "spin-off",
            BranchKind::Recap => "recap",
            BranchKind::SideStory => "side-story",
            BranchKind::Alternative => "alternative",
            BranchKind::Related => "related",
        }
    }

    pub fn label(&self) -> &'static str {
        match self.kind {
            BranchKind::Sequence => "Prequel → sequel",
            BranchKind::SpinOff => "Spin-off",
            BranchKind::Recap => "Recap",
            BranchKind::SideStory => "Side story",
            BranchKind::Alternative => "Alternate version",
            BranchKind::Related => "Related",
        }
    }

    fn pair(&self) -> (i64, i64) {
        (self.from.min(self.to), self.from.max(self.to))
    }
}

pub(in crate::handlers::library) struct Guidance {
    pub note: &'static str,
    pub source_name: &'static str,
    pub source_url: &'static str,
    pub start: Option<GuideLink>,
    pub next: Option<GuideLink>,
    pub focus_note: &'static str,
    pub preview_entries: String,
}

pub(in crate::handlers::library) struct GuideLink {
    pub title: String,
    pub href: String,
}

fn verified_route(entries: &[Entry], route: &CuratedRoute) -> bool {
    route.steps.iter().any(|step| !step.optional)
        && route
            .steps
            .iter()
            .filter(|step| !step.optional)
            .all(|step| entries.iter().any(|entry| entry.provider_id == step.id))
}

fn available_guide(entries: &[Entry]) -> Option<&'static CuratedGuide> {
    curated_guides::for_entries(entries).filter(|guide| verified_route(entries, &guide.first_watch))
}

pub(super) fn recommended_start(entries: &[Entry], timeline: Timeline) -> Option<i64> {
    let guide = available_guide(entries);
    let route = match timeline {
        Timeline::Auto if guide.is_none() => {
            return groups::watch_sequence(entries)?.first().copied();
        }
        Timeline::Auto | Timeline::FirstWatch => &guide?.first_watch,
        Timeline::Story => guide?
            .chronology
            .as_ref()
            .filter(|route| verified_route(entries, route))?,
        Timeline::Sequence => return groups::watch_sequence(entries)?.first().copied(),
        Timeline::Premiere => return None,
    };
    route
        .steps
        .iter()
        .find(|step| !step.optional)
        .map(|step| step.id)
}

fn confirmed_sequence(entries: &[Entry], sections: &[Storyline], focus: i64) -> Option<Vec<i64>> {
    groups::watch_sequence(entries).or_else(|| {
        sections
            .iter()
            .find(|section| {
                section.kind.can_select()
                    && section.releases.len() > 1
                    && section.releases.contains(&focus)
            })
            .map(|section| section.releases.clone())
    })
}

fn graph_edges(sections: &[Storyline], edges: &[TimelineEdge]) -> Vec<GraphEdge> {
    let links = edges.iter().map(|link| GraphEdge {
        from: link.from_release,
        to: link.to_release,
        kind: link.edge.kind,
    });
    let continuations = sections
        .iter()
        .filter(|section| section.kind.can_select())
        .flat_map(|section| section.releases.windows(2))
        .map(|pair| GraphEdge {
            from: pair[0],
            to: pair[1],
            kind: BranchKind::Sequence,
        });
    let mut graph: BTreeSet<_> = links.chain(continuations).collect();
    let specific: HashSet<_> = graph
        .iter()
        .filter(|link| link.kind != BranchKind::Related)
        .map(GraphEdge::pair)
        .collect();
    graph.retain(|link| link.kind != BranchKind::Related || !specific.contains(&link.pair()));
    graph.into_iter().collect()
}

impl GraphView {
    pub(super) fn build(
        entries: &[Entry],
        sections: &[Storyline],
        edges: &[TimelineEdge],
        navigation: &Navigation<'_>,
        focus: i64,
        release: impl Fn(i64) -> TimelineRelease,
    ) -> Self {
        let guide = available_guide(entries);
        let first = guide.map(|guide| &guide.first_watch);
        let story = guide
            .and_then(|guide| guide.chronology.as_ref())
            .filter(|route| verified_route(entries, route));
        let sequence = (first.is_none() || navigation.timeline == Timeline::Sequence)
            .then(|| confirmed_sequence(entries, sections, focus))
            .flatten();
        let (timeline, route) = match navigation.timeline {
            Timeline::Story if story.is_some() => (Timeline::Story, story),
            Timeline::Auto | Timeline::FirstWatch if first.is_some() => {
                (Timeline::FirstWatch, first)
            }
            Timeline::Auto | Timeline::Sequence if sequence.is_some() => (Timeline::Sequence, None),
            _ => (Timeline::Premiere, None),
        };
        let lenses = [
            (Timeline::FirstWatch, first.is_some()),
            (Timeline::Story, story.is_some()),
            (Timeline::Sequence, sequence.is_some()),
            (Timeline::Premiere, true),
        ]
        .into_iter()
        .filter(|&(_, available)| available)
        .map(|(lens, _)| LensLink {
            label: lens.label(),
            href: navigation.focus_path(focus, lens),
            active: lens == timeline,
        })
        .collect();

        let positions: HashMap<_, _> = match route {
            Some(route) => route
                .steps
                .iter()
                .filter(|step| !step.optional)
                .enumerate()
                .map(|(index, step)| (step.id, index + 1))
                .collect(),
            None if timeline == Timeline::Sequence => sequence
                .iter()
                .flatten()
                .enumerate()
                .map(|(index, id)| (*id, index + 1))
                .collect(),
            None => {
                let mut dated: Vec<_> = entries
                    .iter()
                    .filter(|entry| !entry.date.is_empty())
                    .collect();
                dated.sort_by(|left, right| {
                    left.date
                        .cmp(&right.date)
                        .then(left.provider_id.cmp(&right.provider_id))
                });
                dated
                    .into_iter()
                    .enumerate()
                    .map(|(index, entry)| (entry.provider_id, index + 1))
                    .collect()
            }
        };
        let next_for = |id| {
            if let Some(route) = route.filter(|_| timeline == Timeline::FirstWatch) {
                let position = route.steps.iter().position(|step| step.id == id)?;
                return route.steps[position + 1..]
                    .iter()
                    .find(|step| !step.optional)
                    .map(|step| step.id);
            }
            let sequence = sequence
                .as_ref()
                .filter(|_| timeline == Timeline::Sequence)?;
            let position = sequence.iter().position(|step| *step == id)?;
            sequence.get(position + 1).copied()
        };
        let nodes = entries
            .iter()
            .map(|entry| {
                let id = entry.provider_id;
                let step = positions.get(&id).copied();
                let item = route.and_then(|route| route.steps.iter().find(|item| item.id == id));
                let optional = item.is_some_and(|item| item.optional);
                let role = match (timeline, step, optional) {
                    (Timeline::FirstWatch | Timeline::Sequence, Some(1), _) => "Start here",
                    (_, _, true) => "Optional",
                    _ => "",
                };
                GraphNode {
                    release: release(id),
                    step,
                    next: next_for(id),
                    role,
                    note: item.map_or("", |item| item.note),
                }
            })
            .collect();

        let guide_link = |id| {
            let item = release(id);
            GuideLink {
                title: item.title,
                href: item.focus_href,
            }
        };
        let guidance = guide
            .zip(route)
            .map(|(guide, route)| {
                let is_first_watch = timeline == Timeline::FirstWatch;
                let start = is_first_watch
                    .then(|| {
                        route
                            .steps
                            .iter()
                            .find(|step| !step.optional)
                            .map(|step| guide_link(step.id))
                    })
                    .flatten();
                let mut preview_entries = String::new();
                if is_first_watch {
                    use std::fmt::Write;
                    for step in route
                        .steps
                        .iter()
                        .filter(|step| entries.iter().any(|entry| entry.provider_id == step.id))
                    {
                        let prefix = if step.optional { "?" } else { "" };
                        writeln!(preview_entries, "{prefix}{}", step.id).expect("write to String");
                    }
                }
                Guidance {
                    note: route.note,
                    source_name: guide.source_name,
                    source_url: guide.source_url,
                    start,
                    next: next_for(focus).map(guide_link),
                    focus_note: route
                        .steps
                        .iter()
                        .find(|step| step.id == focus)
                        .map_or("", |step| step.note),
                    preview_entries,
                }
            })
            .or_else(|| {
                let sequence = sequence
                    .as_ref()
                    .filter(|_| timeline == Timeline::Sequence)?;
                Some(Guidance {
                    note: "This sequence follows confirmed prequel and sequel links.",
                    source_name: "",
                    source_url: "",
                    start: sequence.first().copied().map(guide_link),
                    next: next_for(focus).map(guide_link),
                    focus_note: "",
                    preview_entries: String::new(),
                })
            });

        Self {
            timeline,
            lenses,
            nodes,
            edges: graph_edges(sections, edges),
            guidance,
            has_guide: guide.is_some(),
            relations: navigation.relations.to_owned(),
        }
    }
}
