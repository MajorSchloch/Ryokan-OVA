//! Editorial introductions for franchises with more than one plausible starting point.

use super::super::groups::Entry;

const UNLIMITED_BLADE_WORKS: i64 = 19603;
const BAKEMONOGATARI: i64 = 5081;
const DARKER_THAN_BLACK: i64 = 2025;
const KONOSUBA_SEASON_1: i64 = 21202;
const EVANGELION_TV: i64 = 30;

/// A provider release that also circulates as a numbered special of another release.
/// All three source fields must match the indexed episode before the companion can link it.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::handlers::library) struct SpecialSource {
    pub parent_id: i64,
    pub episode: i32,
    pub title: &'static str,
}

pub(in crate::handlers::library) struct CuratedGuide {
    pub first_watch: CuratedRoute<'static>,
    display_title: Option<&'static str>,
    pub special_sources: &'static [(i64, SpecialSource)],
    pub chronology: Option<CuratedRoute<'static>>,
    pub source_name: &'static str,
    pub source_url: &'static str,
}

impl CuratedGuide {
    pub(in crate::handlers::library) fn step(&self, id: i64) -> Option<&CuratedStep> {
        self.first_watch.step(id)
    }
}

pub(in crate::handlers::library) struct CuratedRoute<'a> {
    pub note: &'static str,
    pub steps: &'a [CuratedStep],
}

impl CuratedRoute<'_> {
    pub(in crate::handlers::library) fn step(&self, id: i64) -> Option<&CuratedStep> {
        self.steps.iter().find(|step| step.id == id)
    }

    pub(in crate::handlers::library) fn playback_steps<'a>(
        &'a self,
        entries: &'a [Entry],
    ) -> impl Iterator<Item = &'a CuratedStep> + 'a {
        self.steps.iter().filter(move |step| {
            !step.when_aired
                || entries.iter().any(|entry| {
                    entry.provider_id == step.id
                        && entry.related.as_ref().is_some_and(|release| {
                            matches!(release.status.as_str(), "FINISHED" | "RELEASING")
                        })
                })
        })
    }
}

pub(in crate::handlers::library) struct CuratedStep {
    pub id: i64,
    pub optional: bool,
    when_aired: bool,
    pub note: &'static str,
}

const fn step(id: i64, note: &'static str) -> CuratedStep {
    CuratedStep {
        id,
        optional: false,
        when_aired: false,
        note,
    }
}

const fn optional(id: i64, note: &'static str) -> CuratedStep {
    CuratedStep {
        optional: true,
        ..step(id, note)
    }
}

// The catalog can already place an announced sequel on the shelf before a
// provider confirms it has aired. Missing upcoming metadata never blocks the core guide.
const fn once_aired(id: i64, note: &'static str) -> CuratedStep {
    CuratedStep {
        when_aired: true,
        ..step(id, note)
    }
}

static FATE: CuratedGuide = CuratedGuide {
    display_title: Some("Fate"),
    special_sources: &[(
        21318,
        SpecialSource {
            parent_id: 20792,
            episode: 1,
            title: "Sunny Day",
        },
    )],
    first_watch: CuratedRoute {
        note: "Start with Unlimited Blade Works, then watch the Heaven’s Feel trilogy and Fate/Zero. Grand Order follows a separate story.",
        steps: &[
            step(
                UNLIMITED_BLADE_WORKS,
                "Start with the 2014 television adaptation.",
            ),
            step(20792, "Finish the television route before the films."),
            optional(21318, "An alternate ending to the television route."),
            step(
                20791,
                "The trilogy follows a different route through the same war.",
            ),
            step(21718, ""),
            step(21719, ""),
            step(10087, "The prequel provides context for both routes."),
            step(11741, ""),
            optional(
                356,
                "The 2006 adaptation offers another view of Saber’s route.",
            ),
        ],
    },
    chronology: None,
    source_name: "Anime In Order’s Fate guide",
    source_url: "https://animeinorder.com/fate-watch-order#recommended",
};

static KONOSUBA: CuratedGuide = CuratedGuide {
    display_title: Some("KonoSuba"),
    first_watch: CuratedRoute {
        note: "After season 2, watch Legend of Crimson and then Megumin’s prequel before season 3. Each season also has optional bonus episodes.",
        steps: &[
            step(KONOSUBA_SEASON_1, ""),
            optional(21574, "A bonus episode from season 1."),
            step(21699, ""),
            optional(97996, "A bonus episode from season 2."),
            step(
                102976,
                "The party visits Megumin’s home village after season 2.",
            ),
            step(
                150075,
                "Megumin’s prequel fits here once you know her village.",
            ),
            step(136804, "Return to Kazuma and the party."),
            optional(181244, "Two bonus episodes after season 3."),
            once_aired(187924, "Season 4 continues the main series."),
        ],
    },
    special_sources: &[],
    chronology: None,
    source_name: "Anime In Order’s KonoSuba guide",
    source_url: "https://animeinorder.com/konosuba-watch-order#recommended",
};

static EVANGELION: CuratedGuide = CuratedGuide {
    display_title: Some("Evangelion"),
    first_watch: CuratedRoute {
        note: "Finish the TV series and its theatrical ending, then watch the four Rebuild films in order.",
        steps: &[
            step(EVANGELION_TV, "Watch all 26 episodes."),
            optional(
                31,
                "Death & Rebirth recaps the series and previews the theatrical ending.",
            ),
            step(
                32,
                "The End of Evangelion gives the series its theatrical ending.",
            ),
            step(2759, "The Rebuild films begin here."),
            step(3784, ""),
            step(3785, ""),
            step(3786, ""),
        ],
    },
    special_sources: &[],
    chronology: None,
    source_name: "Anime In Order’s Evangelion guide",
    source_url: "https://animeinorder.com/evangelion-watch-order#recommended",
};

const MONOGATARI_STEPS: &[CuratedStep] = &[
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
    step(17074, ""),
    step(20593, ""),
    step(20918, ""),
    step(
        21520,
        "The final short leads into Owarimonogatari Second Season.",
    ),
    step(21262, ""),
    step(21745, ""),
    step(100815, "An epilogue to Final Season."),
    step(173533, ""),
    optional(
        181970,
        "Koyomi Vamp condenses the three Kizumonogatari films.",
    ),
];

const MONOGATARI_OPENING: CuratedGuide = CuratedGuide {
    display_title: None,
    special_sources: &[],
    first_watch: CuratedRoute {
        note: "This guide covers the opening releases. Start with Bakemonogatari and then watch the three films for the earlier story.",
        steps: MONOGATARI_STEPS.split_at(6).0,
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

static MONOGATARI: CuratedGuide = CuratedGuide {
    first_watch: CuratedRoute {
        note: "Start with Bakemonogatari and the three Kizumonogatari films. The route continues through Off & Monster Season.",
        steps: MONOGATARI_STEPS,
    },
    source_name: "Anime In Order’s Monogatari guide",
    source_url: "https://animeinorder.com/monogatari-watch-order#recommended",
    ..MONOGATARI_OPENING
};

static DARKER: CuratedGuide = CuratedGuide {
    display_title: None,
    first_watch: CuratedRoute {
        note: "Watch the four Origins episodes between the two TV seasons. The first season also has a standalone bonus episode.",
        steps: &[
            step(DARKER_THAN_BLACK, ""),
            optional(4182, "A bonus story from the first season."),
            step(
                7338,
                "These four episodes follow Hei and Yin between the TV seasons.",
            ),
            step(6573, ""),
        ],
    },
    special_sources: &[],
    chronology: None,
    source_name: "Darker than Black: Origins on AniList",
    source_url: "https://anilist.co/anime/7338",
};

pub(in crate::handlers::library) fn for_entries(
    entries: &[Entry],
) -> Option<&'static CuratedGuide> {
    let mut guides = matching(entries);
    let guide = guides.next()?;
    guides.next().is_none().then_some(guide)
}

/// Add Anime also has authored, multi-part guides. Project their exact
/// release IDs for playback, never inferred suggestions or edition choices.
pub(in crate::handlers::library) fn additional_playback(
    entries: &[Entry],
) -> Option<(&'static str, Vec<CuratedStep>)> {
    let mut matches = super::first_watch::matching(entries);
    let guide = matches.next()?;
    if matches.next().is_some()
        || matching(entries).next().is_some()
        || guide.steps.iter().any(|s| s.choose_one)
        || !entries
            .iter()
            .any(|e| e.provider_id == guide.steps[0].main[0].id && e.series_id.is_some())
        || entries
            .iter()
            .filter(|e| e.series_id.is_some())
            .any(|e| e.library_provider_id != Some(e.provider_id) || !guide.includes(e.provider_id))
    {
        return None;
    }
    let main = guide.core().map(|part| {
        if part.announced {
            once_aired(part.id, part.note)
        } else {
            step(part.id, part.note)
        }
    });
    // These are separate branches, some with their own prerequisites.
    // Interleaving them would offer a later film as a standalone bonus.
    let extras = guide
        .steps
        .iter()
        .flat_map(|s| &s.extras)
        .map(|p| optional(p.id, p.note));
    Some((guide.tip, main.chain(extras).collect()))
}

/// Even ambiguous or incomplete editorial matches rule out inferred playback.
const GUIDES: &[(i64, &CuratedGuide)] = &[
    (UNLIMITED_BLADE_WORKS, &FATE),
    (BAKEMONOGATARI, &MONOGATARI),
    (DARKER_THAN_BLACK, &DARKER),
    (KONOSUBA_SEASON_1, &KONOSUBA),
    (EVANGELION_TV, &EVANGELION),
];

pub(super) fn covers(id: i64) -> bool {
    GUIDES.iter().any(|(_, guide)| guide.step(id).is_some())
}

pub(in crate::handlers::library) fn matching(
    entries: &[Entry],
) -> impl Iterator<Item = &'static CuratedGuide> + '_ {
    GUIDES.iter().filter_map(move |&(id, guide)| {
        if !entries.iter().any(|entry| entry.provider_id == id) {
            return None;
        }
        if id == BAKEMONOGATARI && !verified_route(entries, &guide.first_watch) {
            return Some(&MONOGATARI_OPENING);
        }
        Some(guide)
    })
}

/// A franchise label can be known before every recommended release is cached.
pub(in crate::handlers::library) fn display_title(entries: &[Entry]) -> Option<&'static str> {
    for_entries(entries)?.display_title
}

pub(in crate::handlers::library) fn verified_route(
    entries: &[Entry],
    route: &CuratedRoute,
) -> bool {
    route
        .steps
        .iter()
        .any(|step| !step.optional && !step.when_aired)
        && route
            .steps
            .iter()
            .filter(|step| !step.optional && !step.when_aired)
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
                (356, true),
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
