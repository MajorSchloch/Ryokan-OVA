//! Conservative first-watch suggestions for Add Anime. The branch map can
//! show one-sided links, but we need both releases to name each other here.
use super::{BTreeSet, Entry, HashSet, RelatedEntry, sequence_within};
use chrono::NaiveDate;

#[derive(Default)]
pub(super) struct Direct {
    before: Option<i64>,
    after: Option<i64>,
    ambiguous: bool,
    branch: bool,
}

impl Direct {
    // Browsing keeps the library's stored labels. A contradictory fresh
    // search result must not turn a future release into a checked box.
    pub(super) fn check_metadata(
        &mut self,
        saved: Option<&RelatedEntry>,
        status: &str,
        date: Option<&str>,
    ) {
        let Some(saved) = saved else { return };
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
        let slot = match peer.relation_type.as_str() {
            "PREQUEL" => &mut self.before,
            "SEQUEL" => &mut self.after,
            "PARENT" | "PARENT_STORY" | "FULL_STORY" => {
                self.branch = true;
                return;
            }
            "CONTAINS" => {
                self.ambiguous = true;
                return;
            }
            _ => return,
        };
        if peer.id <= 0 || owner == peer.id || slot.replace(peer.id).is_some_and(|id| id != peer.id)
        {
            self.ambiguous = true;
        }
    }

    pub(super) fn validate(
        &mut self,
        neighbors: &BTreeSet<(i64, &'static str)>,
        members: &HashSet<i64>,
    ) {
        self.branch |= neighbors.iter().any(|&(_, label)| {
            matches!(
                label,
                "Side story of" | "Spin-off of" | "Summary of" | "Related to"
            )
        });
        self.ambiguous |= neighbors.iter().any(|&(peer, label)| match label {
            "Sequel to" => self.before != Some(peer) || !members.contains(&peer),
            "Prequel to" => self.after != Some(peer) || !members.contains(&peer),
            _ => false,
        });
    }
}

/// Require a single complete chain. Release dates are a veto, never a way
/// to choose a direction, order disconnected titles or break a tie.
pub(in crate::handlers::library) fn order(entries: &[Entry]) -> Option<Vec<&Entry>> {
    // A series of side stories may have its own sequels. Separate it only
    // when the catalogue explicitly identifies those entries as branches.
    let main: HashSet<_> = entries
        .iter()
        .filter(|e| !e.direct.branch)
        .map(|e| e.provider_id)
        .collect();
    let ids = sequence_within(entries, &main)?;
    if main.len() != ids.len() {
        return None;
    }
    let mut previous: &str = "";
    let mut upcoming = false;
    let mut path = Vec::with_capacity(ids.len());
    for id in &ids {
        let entry = entries.iter().find(|e| e.provider_id == *id)?;
        if entry.direct.ambiguous
            || [entry.direct.before, entry.direct.after]
                .into_iter()
                .flatten()
                .any(|peer| !main.contains(&peer))
            || entry.links.iter().any(|link| {
                main.contains(&link.peer_id)
                    && !matches!(link.label.as_str(), "Sequel to" | "Prequel to")
            })
        {
            return None;
        }
        let release = entry.related.as_ref()?;
        if let Some(date) = release.release_date.as_deref()
            && !entry.date.starts_with(date)
        {
            return None;
        }
        match release.status.as_str() {
            "NOT_YET_RELEASED" if !path.is_empty() => upcoming = true,
            "RELEASING" | "FINISHED" if !upcoming => {}
            _ => return None,
        }
        // Only announcements may lack a full date. Compare as much as is
        // known without inventing a January 1 premiere for an unknown day.
        let date = entry.date.as_str();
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
        if date < previous && !previous.starts_with(date) || date.len() == 10 && date == previous {
            return None;
        }
        previous = previous.max(date);
        path.push(entry);
    }
    Some(path)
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

    fn graph(edges: &[(i64, &str, i64)]) -> Catalog {
        let mut catalog = Catalog::default();
        for id in 1..=4 {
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

    fn ids(catalog: Catalog) -> Option<Vec<i64>> {
        let group = catalog.group(Some(1)).pop()?;
        Some(
            order(&group.entries)?
                .iter()
                .map(|e| e.provider_id)
                .collect(),
        )
    }

    const PAIR: &[(i64, &str, i64)] = &[(1, "SEQUEL", 2), (2, "PREQUEL", 1)];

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
            .check_metadata(e.related.as_ref(), "NOT_YET_RELEASED", None);
        assert_eq!(ids(c), None);
    }
}
