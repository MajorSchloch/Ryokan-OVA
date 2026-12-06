//! Editorial introductions for franchises with more than one plausible starting point.

use super::super::groups::Entry;

const UNLIMITED_BLADE_WORKS: i64 = 19603;
const BAKEMONOGATARI: i64 = 5081;

pub(in crate::handlers::library) struct CuratedGuide {
    pub first_watch: CuratedRoute,
    pub chronology: Option<CuratedRoute>,
    pub source_name: &'static str,
    pub source_url: &'static str,
}

pub(in crate::handlers::library) struct CuratedRoute {
    pub note: &'static str,
    pub steps: &'static [CuratedStep],
}

pub(in crate::handlers::library) struct CuratedStep {
    pub id: i64,
    pub optional: bool,
    pub note: &'static str,
}

const fn step(id: i64, note: &'static str) -> CuratedStep {
    CuratedStep {
        id,
        optional: false,
        note,
    }
}

static FATE: CuratedGuide = CuratedGuide {
    first_watch: CuratedRoute {
        note: "This guide covers the core anime routes. Start with the 2014 series and save Fate/Zero until after the films to preserve their reveals.",
        steps: &[
            step(
                UNLIMITED_BLADE_WORKS,
                "Start with the 2014 television adaptation.",
            ),
            step(20792, "Finish the television route before the films."),
            CuratedStep {
                id: 21318,
                optional: true,
                note: "An alternate ending to the television route.",
            },
            step(
                20791,
                "The trilogy follows a different route through the same war.",
            ),
            step(21718, ""),
            step(21719, ""),
            step(10087, "The prequel provides context for both routes."),
            step(11741, ""),
        ],
    },
    chronology: None,
    source_name: "AnimeChrono’s Fate guide",
    source_url: "https://www.animechrono.com/franchise/fate",
};

static MONOGATARI: CuratedGuide = CuratedGuide {
    first_watch: CuratedRoute {
        note: "This guide covers the opening releases. Start with Bakemonogatari and then watch the three films for the earlier story.",
        steps: &[
            step(
                BAKEMONOGATARI,
                "Begin with the series introduction and its first five arcs.",
            ),
            step(9260, "Go back to the events that precede Bakemonogatari."),
            step(21399, ""),
            step(21400, ""),
            step(
                11597,
                "Return to the main story after the events of Bakemonogatari.",
            ),
            step(
                15689,
                "Watch this earlier story before Monogatari Series: Second Season.",
            ),
        ],
    },
    chronology: Some(CuratedRoute {
        note: "This order follows the events of the same opening releases. The films and Nekomonogatari Black occur before Bakemonogatari.",
        steps: &[
            step(9260, "The first film opens this part of the timeline."),
            step(21399, ""),
            step(21400, ""),
            step(15689, "Set before the events of Bakemonogatari."),
            step(BAKEMONOGATARI, ""),
            step(11597, ""),
        ],
    }),
    source_name: "Crunchyroll News’ Monogatari guide",
    source_url: "https://www.crunchyroll.com/news/guides/2024/3/10/a-guide-to-all-monogatari-arcs-in-order",
};

pub(super) fn for_entries(entries: &[Entry]) -> Option<&'static CuratedGuide> {
    let contains = |id| entries.iter().any(|entry| entry.provider_id == id);
    match (contains(UNLIMITED_BLADE_WORKS), contains(BAKEMONOGATARI)) {
        (true, false) => Some(&FATE),
        (false, true) => Some(&MONOGATARI),
        _ => None,
    }
}

pub(in crate::handlers::library) fn verified_route(
    entries: &[Entry],
    route: &CuratedRoute,
) -> bool {
    route.steps.iter().any(|step| !step.optional)
        && route
            .steps
            .iter()
            .filter(|step| !step.optional)
            .all(|step| entries.iter().any(|entry| entry.provider_id == step.id))
}

pub(in crate::handlers::library) fn available(entries: &[Entry]) -> Option<&'static CuratedGuide> {
    for_entries(entries).filter(|guide| verified_route(entries, &guide.first_watch))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    fn entries<const N: usize>(ids: [i64; N]) -> [Entry; N] {
        ids.map(|provider_id| {
            let mut entry = Entry::default();
            entry.provider_id = provider_id;
            entry
        })
    }

    #[test]
    fn only_exact_unambiguous_anchors_select_a_guide() {
        assert!(for_entries(&entries([20791, 9260])).is_none());
        assert!(for_entries(&entries([UNLIMITED_BLADE_WORKS, BAKEMONOGATARI])).is_none());
        assert_eq!(
            for_entries(&entries([UNLIMITED_BLADE_WORKS]))
                .unwrap()
                .first_watch
                .steps[0]
                .id,
            UNLIMITED_BLADE_WORKS,
        );
        assert_eq!(
            for_entries(&entries([BAKEMONOGATARI]))
                .unwrap()
                .first_watch
                .steps[0]
                .id,
            BAKEMONOGATARI,
        );
    }

    #[test]
    fn alternate_fate_ending_is_optional_and_prequel_comes_last() {
        let guide = for_entries(&entries([UNLIMITED_BLADE_WORKS])).unwrap();
        assert!(guide.chronology.is_none());
        assert_eq!(
            guide
                .first_watch
                .steps
                .iter()
                .map(|entry| (entry.id, entry.optional))
                .collect::<Vec<_>>(),
            [
                (19603, false),
                (20792, false),
                (21318, true),
                (20791, false),
                (21718, false),
                (21719, false),
                (10087, false),
                (11741, false),
            ],
        );
    }

    #[test]
    fn monogatari_story_order_places_earlier_events_before_the_first_watch_anchor() {
        let guide = for_entries(&entries([BAKEMONOGATARI])).unwrap();
        let chronology = guide.chronology.as_ref().unwrap();
        let ids = |route: &CuratedRoute| route.steps.iter().map(|step| step.id).collect::<Vec<_>>();
        assert_eq!(ids(chronology), [9260, 21399, 21400, 15689, 5081, 11597]);
        assert_eq!(
            ids(&guide.first_watch).into_iter().collect::<HashSet<_>>(),
            ids(chronology).into_iter().collect::<HashSet<_>>(),
        );
    }
}
