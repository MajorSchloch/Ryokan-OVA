//! Conservative first-watch suggestions for Add Anime. The branch map can
//! show one-sided links, but we need both releases to name each other here.
use super::{BTreeSet, Entry, HashSet, RelatedEntry, sequence_within};
use chrono::NaiveDate;
use std::collections::BTreeMap;

mod detours;
pub(in crate::handlers::library) mod orientation;
pub(in crate::handlers::library) use detours::{detours, linked, single_start, typed_parent};

// Keep the direction as reported. The pair of browsing labels synthesized
// from one report is not evidence that the peer agrees.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Prequel,
    Sequel,
    Alternative,
    Parent,
    FullStory,
    SpinOff,
    SideStory,
    Summary,
    Character,
    Other,
}

#[derive(Default)]
pub(super) struct Direct {
    before: BTreeSet<i64>,
    after: BTreeSet<i64>,
    alternatives: BTreeSet<i64>,
    reports: BTreeMap<i64, Role>,
    ambiguous: bool,
    outside: bool,
    format_conflict: bool,
    edition_conflict: bool,
    pub(super) hint_conflict: bool,
    branch: bool,
}

impl Direct {
    // Browsing keeps the library's stored labels. A contradictory fresh
    // search result must not turn a future release into a checked box.
    pub(super) fn check_metadata(
        &mut self,
        saved: Option<&RelatedEntry>,
        status: &str,
        format: &str,
        date: Option<&str>,
    ) {
        let Some(saved) = saved else { return };
        // An ordinary season may be airing. Both editions of a choice
        // must agree with the available evidence that they are complete.
        self.format_conflict |= !format.is_empty() && format != saved.format;
        self.edition_conflict |=
            (!status.is_empty() && status != "FINISHED") || self.format_conflict;
        let aired = |status: &str| matches!(status, "FINISHED" | "RELEASING");
        if !status.is_empty() && saved.status != status && !(aired(&saved.status) && aired(status))
        {
            self.ambiguous = true;
        }
        if let (Some(a), Some(b)) = (saved.release_date.as_deref(), date)
            && !a.starts_with(b)
            && !b.starts_with(a)
        {
            self.ambiguous = true;
        }
    }

    pub(super) fn record(&mut self, owner: i64, peer: &RelatedEntry) {
        if peer.id <= 0 || owner == peer.id {
            self.ambiguous = true;
            return;
        }
        let role = match peer.relation_type.as_str() {
            "PREQUEL" => {
                self.before.insert(peer.id);
                Role::Prequel
            }
            "SEQUEL" => {
                self.after.insert(peer.id);
                Role::Sequel
            }
            "ALTERNATIVE" => {
                self.alternatives.insert(peer.id);
                Role::Alternative
            }
            "PARENT" | "PARENT_STORY" => Role::Parent,
            "FULL_STORY" => Role::FullStory,
            "SIDE_STORY" => Role::SideStory,
            "SPIN_OFF" => Role::SpinOff,
            "SUMMARY" => Role::Summary,
            "CONTAINS" => {
                self.ambiguous = true;
                return;
            }
            "CHARACTER" => Role::Character,
            "OTHER" => Role::Other,
            _ => {
                self.hint_conflict = true;
                Role::Other
            }
        };
        self.branch |= matches!(role, Role::Parent | Role::FullStory);
        if let Some(old) = self.reports.insert(peer.id, role)
            && old != role
        {
            // Existing orders treat neutral connections alike. Only the
            // fallback distinguishes an explicit OTHER from a shared character.
            if matches!(
                (old, role),
                (Role::Other, Role::Character) | (Role::Character, Role::Other)
            ) {
                self.hint_conflict = true;
            } else {
                self.ambiguous = true;
            }
        }
    }

    pub(super) fn validate(
        &mut self,
        neighbors: &BTreeSet<(i64, &'static str)>,
        members: &HashSet<i64>,
    ) {
        self.outside |= neighbors
            .iter()
            .any(|&(peer, label)| !label.is_empty() && !members.contains(&peer));
        self.branch |= neighbors.iter().any(|&(_, label)| {
            matches!(
                label,
                "Side story of" | "Spin-off of" | "Summary of" | "Related to"
            )
        });
        self.edition_conflict |= neighbors
            .iter()
            .any(|&(peer, label)| label == "Alternative to" && !self.alternatives.contains(&peer));
        self.ambiguous |= neighbors.iter().any(|&(peer, label)| match label {
            "Sequel to" => !self.before.contains(&peer) || !members.contains(&peer),
            "Prequel to" => !self.after.contains(&peer) || !members.contains(&peer),
            _ => false,
        });
    }
}

pub(in crate::handlers::library) struct Step<'a> {
    pub release: &'a Entry,
    pub alternative: Option<&'a Entry>,
}

/// Only collapse a fork when the two complete adaptations name each other
/// directly and have exactly the same two neighbors. An inverse label added
/// for browsing, a similar title or a shared prequel alone is insufficient.
fn adaptations<'a>(entries: &'a [Entry], fork: &Entry) -> Option<(&'a Entry, &'a Entry)> {
    let next = &fork.direct.after;
    if next.len() != 2 {
        return None;
    }
    let find = |format: &str| {
        entries
            .iter()
            .find(|e| next.contains(&e.provider_id) && e.format == format)
    };
    let tv = find("TV")?;
    let film = find("MOVIE")?;
    for (edition, other) in [(tv, film), (film, tv)] {
        let d = &edition.direct;
        let release = edition.related.as_ref()?;
        if d.branch
            || d.edition_conflict
            || release.status != "FINISHED"
            || release.format != edition.format
            || d.before != BTreeSet::from([fork.provider_id])
            || d.after.len() != 1
            || d.alternatives != BTreeSet::from([other.provider_id])
        {
            return None;
        }
    }
    let join = entries
        .iter()
        .find(|e| tv.direct.after.contains(&e.provider_id))?;
    (tv.direct.after == film.direct.after && &join.direct.before == next).then_some((tv, film))
}

pub(in crate::handlers::library) fn order(entries: &[Entry]) -> Option<Vec<Step<'_>>> {
    let mut main: HashSet<_> = entries
        .iter()
        .filter(|e| !e.direct.branch)
        .map(|e| e.provider_id)
        .collect();
    if main.len() == 1 {
        return Some(vec![Step {
            release: single_start(entries)?,
            alternative: None,
        }]);
    }
    // Project the order only. Keep the original links, including the recap
    // prequel at a join, available to the branch map and the review page.
    let optional = detours(entries);
    for route in &optional {
        for id in &route.releases {
            main.remove(id);
        }
    }
    if optional.iter().any(|route| {
        !main.contains(&route.parent) || route.rejoin.is_some_and(|id| !main.contains(&id))
    }) {
        return None;
    }
    let mut forks = entries
        .iter()
        .filter(|e| main.contains(&e.provider_id) && e.direct.after.len() > 1);
    let pair = if let Some(fork) = forks.next() {
        if forks.next().is_some() {
            return None;
        }
        Some(adaptations(entries, fork)?)
    } else {
        None
    };
    for entry in entries.iter().filter(|e| main.contains(&e.provider_id)) {
        let d = &entry.direct;
        if d.ambiguous
            || (!optional.is_empty() && !detours::reliable(entry))
            || d.after.iter().any(|peer| !main.contains(peer))
            || d.before.iter().any(|peer| {
                !main.contains(peer)
                    && !optional.iter().any(|route| {
                        route.rejoin == Some(entry.provider_id)
                            && route.releases.last() == Some(peer)
                    })
            })
            || entry.links.iter().any(|link| {
                main.contains(&link.peer_id)
                    && !matches!(link.label.as_str(), "Sequel to" | "Prequel to")
                    && !(link.label == "Alternative to"
                        && pair.is_some_and(|(tv, film)| {
                            [tv.provider_id, film.provider_id].contains(&entry.provider_id)
                        }))
            })
        {
            return None;
        }
    }
    // Prove both routes independently, including the dates on both versions.
    if let Some((tv, film)) = pair {
        main.remove(&tv.provider_id);
        path(entries, &main)?;
        main.insert(tv.provider_id);
        main.remove(&film.provider_id);
    }
    Some(
        path(entries, &main)?
            .into_iter()
            .map(|release| Step {
                release,
                alternative: pair
                    .filter(|(tv, _)| tv.provider_id == release.provider_id)
                    .map(|(_, film)| film),
            })
            .collect(),
    )
}

/// Dates are a veto, never a way to connect titles or break a tie.
fn path<'a>(entries: &'a [Entry], main: &HashSet<i64>) -> Option<Vec<&'a Entry>> {
    let ids = sequence_within(entries, main)?;
    if main.len() != ids.len() {
        return None;
    }
    let path = ids
        .into_iter()
        .map(|id| entries.iter().find(|e| e.provider_id == id))
        .collect::<Option<Vec<_>>>()?;
    chronology(path.iter().copied())?;
    Some(path)
}

fn release_date(entry: &Entry) -> Option<(&str, bool)> {
    let release = entry.related.as_ref()?;
    let date = entry.date.as_str();
    if release
        .release_date
        .as_deref()
        .is_some_and(|d| !date.starts_with(d))
    {
        return None;
    }
    let upcoming = match release.status.as_str() {
        "NOT_YET_RELEASED" => true,
        "RELEASING" | "FINISHED" => false,
        _ => return None,
    };
    // Only announcements may lack a full date. Compare as much as is
    // known without inventing a January 1 premiere for an unknown day.
    match date.len() {
        0 if upcoming => {}
        4 | 7 if upcoming => {
            let suffix = if date.len() == 4 { "-01-01" } else { "-01" };
            NaiveDate::parse_from_str(&format!("{date}{suffix}"), "%Y-%m-%d").ok()?;
        }
        10 => {
            NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
        }
        _ => return None,
    }
    Some((date, upcoming))
}

fn chronology<'a>(path: impl IntoIterator<Item = &'a Entry>) -> Option<()> {
    let mut previous: &str = "";
    let mut upcoming = false;
    for (index, entry) in path.into_iter().enumerate() {
        let (date, announced) = release_date(entry)?;
        if (announced && index == 0) || (upcoming && !announced) {
            return None;
        }
        upcoming |= announced;
        if date < previous && !previous.starts_with(date) || date.len() == 10 && date == previous {
            return None;
        }
        previous = previous.max(date);
    }
    Some(())
}

/// Only attach a branch to a step when its role and parent are unambiguous.
pub(in crate::handlers::library) fn branch(entry: &Entry) -> Option<(i64, &'static str)> {
    let mut links = entry.links.iter().filter(|l| l.label != "Related to");
    let link = links.next()?;
    if !link.within_group
        || links.next().is_some()
        || entry.links.iter().any(|l| l.peer_id != link.peer_id)
    {
        return None;
    }
    let note = match link.label.as_str() {
        "Side story of" => "Side story linked to this release.",
        "Spin-off of" => "Spin-off with a separate storyline.",
        "Summary of" => "Recap of this release.",
        _ => return None,
    };
    Some((link.peer_id, note))
}

#[cfg(test)]
mod tests {
    use super::super::Catalog;
    use super::*;
    use crate::services::anilist;
    use serde_json::json;

    pub(super) fn graph(edges: &[(i64, &str, i64)]) -> Catalog {
        let mut catalog = Catalog::default();
        let ids: BTreeSet<_> = edges
            .iter()
            .flat_map(|&(from, _, to)| [from, to])
            .chain([1])
            .collect();
        for id in ids {
            let node = json!({"id":id,"title":{"romaji":format!("Part {id}")},"type":"ANIME","status":"FINISHED","format":"TV","startDate":{"year":2000+id,"month":1,"day":1}});
            catalog.remember_detail(&anilist::parse_media_node(&node).unwrap(), "english");
        }
        for &(from, role, to) in edges {
            let mut peer = catalog.entries[&to].related.clone().unwrap();
            peer.relation_type = role.to_owned();
            catalog.relation(from, &peer, "english");
        }
        catalog
    }

    pub(super) fn ids(catalog: Catalog) -> Option<Vec<i64>> {
        let group = catalog.group(Some(1)).pop()?;
        Some(
            order(&group.entries)?
                .iter()
                .map(|e| e.release.provider_id)
                .collect(),
        )
    }

    const PAIR: &[(i64, &str, i64)] = &[(1, "SEQUEL", 2), (2, "PREQUEL", 1)];

    #[test]
    fn both_adaptations_need_independent_proof_of_the_same_position() {
        let edges = [
            (1, "SEQUEL", 2),
            (1, "SEQUEL", 3),
            (2, "PREQUEL", 1),
            (3, "PREQUEL", 1),
            (2, "ALTERNATIVE", 3),
            (3, "ALTERNATIVE", 2),
            (2, "SEQUEL", 4),
            (3, "SEQUEL", 4),
            (4, "PREQUEL", 2),
            (4, "PREQUEL", 3),
        ];
        let make = |links: &[_]| {
            let mut c = graph(links);
            let film = c.entries.get_mut(&2).unwrap();
            film.format = "MOVIE".into();
            film.related.as_mut().unwrap().format = film.format.clone();
            c
        };
        assert_eq!(ids(make(&edges)), Some(vec![1, 3, 4]));
        assert_eq!(ids(graph(&edges)), None); // Two TV branches.
        for (status, format) in [("RELEASING", "MOVIE"), ("FINISHED", "OVA")] {
            let mut c = make(&edges);
            let film = c.entries.get_mut(&2).unwrap();
            film.direct
                .check_metadata(film.related.as_ref(), status, format, None);
            assert_eq!(ids(c), None);
        }
        let mut c = make(&edges);
        c.neighbors
            .entry(2)
            .or_default()
            .insert((99, "Alternative to"));
        assert_eq!(ids(c), None);
        for i in 0..edges.len() {
            let mut incomplete = edges.to_vec();
            incomplete.remove(i);
            assert_eq!(ids(make(&incomplete)), None, "missing {:?}", edges[i]);
        }
        let mut c = make(&edges);
        let film = c.entries.get_mut(&2).unwrap();
        film.date = "2005-02-01".into();
        film.related.as_mut().unwrap().release_date = Some(film.date.clone());
        assert_eq!(ids(c), None);
        let mut c = make(&edges);
        c.entries
            .get_mut(&2)
            .unwrap()
            .related
            .as_mut()
            .unwrap()
            .status = "RELEASING".into();
        assert_eq!(ids(c), None);
    }

    #[test]
    fn rejects_one_sided_forked_conflicting_or_reversed_links() {
        assert_eq!(ids(graph(PAIR)), Some(vec![1, 2]));
        assert_eq!(ids(graph(&PAIR[..1])), None);
        for extra in [
            &[(2, "SEQUEL", 1), (1, "PREQUEL", 2)][..],
            &[(1, "SEQUEL", 3), (3, "PREQUEL", 1)],
            &[(3, "SEQUEL", 2), (2, "PREQUEL", 3)],
            &[(1, "ALTERNATIVE", 2)],
            &[(1, "SIDE_STORY", 2)],
            &[(2, "SEQUEL", 2)],
            &[(2, "PREQUEL", 3)],
            &[(3, "SEQUEL", 1), (1, "PREQUEL", 3)],
        ] {
            assert_eq!(ids(graph(&[PAIR, extra].concat())), None, "{extra:?}");
        }
    }

    #[test]
    fn side_series_can_have_its_own_sequels_but_must_not_rejoin_the_main_order() {
        let links = [
            PAIR,
            &[
                (1, "SPIN_OFF", 3),
                (2, "SIDE_STORY", 4),
                (3, "SEQUEL", 4),
                (4, "PREQUEL", 3),
            ],
        ]
        .concat();
        assert_eq!(ids(graph(&links)), Some(vec![1, 2]));
        assert_eq!(
            ids(graph(
                &[&links[..], &[(2, "SEQUEL", 3), (3, "PREQUEL", 2)]].concat()
            )),
            None
        );
    }

    #[test]
    fn rejects_cross_franchise_sequences_and_inconsistent_status_or_dates() {
        let mut c = graph(&[PAIR, &[(2, "SEQUEL", 3), (3, "PREQUEL", 2)]].concat());
        for id in 1..=3 {
            c.entries.get_mut(&id).unwrap().franchise_page_id =
                Some(if id == 3 { "other" } else { "here" }.into());
        }
        assert_eq!(ids(c), None);
        for (status, date, ok) in [
            ("FINISHED", "2002", false),
            ("FINISHED", "2001-01-01", false),
            ("CANCELLED", "2002-01-01", false),
            ("NOT_YET_RELEASED", "2000", false),
            ("NOT_YET_RELEASED", "2002-09", true),
            ("NOT_YET_RELEASED", "", true),
        ] {
            let mut c = graph(PAIR);
            let e = c.entries.get_mut(&2).unwrap();
            e.date = date.to_owned();
            let rel = e.related.as_mut().unwrap();
            rel.release_date = None;
            rel.status = status.to_owned();
            assert_eq!(ids(c).is_some(), ok, "{status} {date}");
        }
        let mut c = graph(PAIR);
        let e = c.entries.get_mut(&2).unwrap();
        e.direct
            .check_metadata(e.related.as_ref(), "NOT_YET_RELEASED", "TV", None);
        assert_eq!(ids(c), None);
    }
}
