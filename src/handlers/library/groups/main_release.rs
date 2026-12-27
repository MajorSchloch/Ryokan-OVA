//! Pick a source for the franchise poster, synopsis and rating. A folder can
//! be created by a future season or a recap and must keep its original key.
use super::{Entry, Group, catalog_sequence, playback_storylines, sequence_within};
use crate::handlers::library::add_page::curated_guides;
use std::collections::{HashMap, HashSet};

pub(super) fn candidates(entries: &[Entry], owner: Option<i64>) -> Vec<i64> {
    let branches = playback_storylines::groups(entries, owner.unwrap_or_default());
    let eligible = |e: &Entry| {
        e.series_id.is_some()
            && !e.upcoming
            && !e.title.trim().is_empty()
            && !branches
                .iter()
                .any(|b| b.release_ids.contains(&e.provider_id))
    };
    // Editorial routes can identify a main film or OVA even when the provider
    // calls it an alternative. Never borrow a bonus or a detached storyline.
    if let Some(guide) = curated_guides::available(entries) {
        return guide
            .first_watch
            .playback_steps(entries)
            .filter(|s| !s.optional)
            .filter(|s| entries.iter().any(|e| e.provider_id == s.id && eligible(e)))
            .map(|s| s.id)
            .collect();
    }

    let guide = curated_guides::for_entries(entries);
    let mut pool: Vec<_> = entries
        .iter()
        .filter(|e| eligible(e) && !e.is_extra())
        .filter(|e| {
            !guide
                .and_then(|g| g.step(e.provider_id))
                .is_some_and(|s| s.optional)
        })
        .filter(|e| e.is_series() || matches!(e.format.as_str(), "MOVIE" | "OVA"))
        .collect();
    if pool.iter().any(|e| e.is_series()) {
        pool.retain(|e| e.is_series());
    }
    let ids: HashSet<_> = pool.iter().map(|e| e.provider_id).collect();
    if ids.len() <= 1 {
        return ids.into_iter().collect();
    }

    // A season can name both the original and a recap as its prequels.
    // Resolve the main candidates independently, then try the full chain
    // for gaps bridged by an untracked season or an intervening film.
    if let Some(mut chain) = sequence_within(entries, &ids)
        .filter(|chain| chain.len() == ids.len())
        .or_else(|| catalog_sequence(entries))
        && ids.iter().all(|id| chain.contains(id))
    {
        chain.retain(|id| ids.contains(id));
        // A prequel made years later is not the original release. Compare
        // only shared precision so "2024" cannot leapfrog "2024-01-15".
        if let Some(width) = [10, 7, 4]
            .into_iter()
            .find(|&n| pool.iter().all(|e| e.date.get(..n).is_some()))
        {
            let dates: HashMap<_, _> = pool
                .iter()
                .map(|e| (e.provider_id, &e.date[..width]))
                .collect();
            chain.sort_by_key(|id| dates[id]);
        }
        return chain;
    }
    // Disconnected continuities or conflicting edges. Keep an eligible
    // existing source, otherwise leave Companion's metadata alone.
    owner.filter(|id| ids.contains(id)).into_iter().collect()
}

impl Group {
    /// An illustration can still be useful when the graph is ambiguous,
    /// but don't present a recap or future owner's score as the main one.
    pub(in crate::handlers::library) fn unresolved_main(&self) -> bool {
        self.metadata_release_ids.is_empty()
            && self
                .entries
                .iter()
                .any(|e| e.series_id.is_some() && e.is_series() && !e.upcoming && !e.is_extra())
    }
}

impl Entry {
    pub(in crate::handlers::library) fn is_series(&self) -> bool {
        matches!(self.format.as_str(), "TV" | "TV_SHORT" | "ONA")
    }

    pub(in crate::handlers::library) fn is_extra(&self) -> bool {
        // Inspect every edge. A sequel label can mask a second recap or
        // side-story relation in the condensed label shown in the UI.
        self.links.iter().any(|link| {
            link.within_group
                && matches!(
                    link.label.as_str(),
                    "Side story of" | "Spin-off of" | "Summary of" | "Related to"
                )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::RelationLabel;
    use super::*;

    fn local(id: i64, format: &str, year: i32) -> Entry {
        Entry {
            series_id: Some(id),
            format: format.into(),
            date: year.to_string(),
            ..Entry::titled(id, format!("Release {id}"))
        }
    }

    #[test]
    fn avoid_extras_and_late_prequels_without_overriding_film_only_groups() {
        let mut recap = local(1, "TV", 2010);
        recap.links.push(RelationLabel {
            label: "Summary of".into(),
            peer: "Original".into(),
            peer_id: 2,
            outside: false,
            within_group: true,
        });
        let mut original = local(2, "ONA", 2011);
        let prequel = local(3, "ONA", 2017);
        original.watch_predecessors.push(3);
        let movie = local(4, "MOVIE", 2009);
        assert_eq!(candidates(std::slice::from_ref(&movie), Some(4)), [4]);
        assert_eq!(
            candidates(&[movie, recap, original, prequel], Some(1)),
            [2, 3]
        );
    }

    #[test]
    fn a_partial_premiere_does_not_demote_the_original() {
        let mut first = local(2, "TV", 2024);
        first.date = "2024-01-15".into();
        let mut second = local(1, "TV", 2024);
        second.watch_predecessors.push(2);
        assert_eq!(candidates(&[second, first], Some(1)), [2, 1]);
    }

    #[test]
    fn disconnected_series_keep_a_valid_owner_and_never_use_a_future_one_as_proof() {
        let mut third = local(3, "TV", 2021);
        third.upcoming = true;
        let rows = [local(1, "TV", 2010), local(2, "TV", 2010), third];
        assert_eq!(candidates(&rows, Some(2)), [2]);
        assert!(candidates(&rows, Some(3)).is_empty());
        let group = Group {
            owner: Some(3),
            page_id: None,
            title: "Fixture".into(),
            tracked: 3,
            outside: 0,
            metadata_release_ids: candidates(&rows, Some(3)),
            entries: rows.into(),
        };
        assert!(group.unresolved_main());
        assert_eq!(
            crate::handlers::library::summary::franchise_title_provider(&group),
            None
        );
    }
}
