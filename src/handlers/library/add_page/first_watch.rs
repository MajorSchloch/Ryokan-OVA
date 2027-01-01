//! Editorial advice for Add Anime. IDs refer only to releases in the resolved
//! franchise. An edition mentioned in prose never creates a mapping or a grab.
use super::{
    curated_guides,
    discovery::{Franchise, FranchiseRelease},
};
use crate::handlers::library::groups::Entry;

pub(super) struct Guide {
    pub steps: &'static [Step],
    pub tip: &'static str,
    pub source: &'static str,
}

pub(super) struct Step {
    pub title: &'static str,
    pub reason: &'static str,
    pub main: &'static [Part],
    pub extras: &'static [Part],
    pub extra_heading: &'static str,
    pub edition: Option<&'static str>,
}

pub(super) struct Part {
    pub id: i64,
    pub name: &'static str,
    pub note: &'static str,
    pub after: Option<(i64, &'static str)>,
    // An announced entry may be missing altogether from older catalogues.
    pub announced: bool,
}

const fn part(id: i64, name: &'static str) -> Part {
    Part {
        id,
        name,
        note: "",
        after: None,
        announced: false,
    }
}

const fn extra(id: i64, name: &'static str, note: &'static str) -> Part {
    Part {
        note,
        ..part(id, name)
    }
}

const fn announced(id: i64, name: &'static str) -> Part {
    Part {
        announced: true,
        ..part(id, name)
    }
}

const fn step(title: &'static str, reason: &'static str, main: &'static [Part]) -> Step {
    Step {
        title,
        reason,
        main,
        extras: &[],
        extra_heading: "",
        edition: None,
    }
}

static SWORD_ART: Guide = Guide {
    tip: "Keep Ordinal Scale between Season 2 and Alicization. The Progressive films and Gun Gale spin-off are optional.",
    source: "https://www.crunchyroll.com/news/guides/2026/11/29/sword-art-online-watch-order",
    steps: &[
        Step {
            extra_heading: "Extra Edition and the Progressive films",
            extras: &[
                extra(
                    20021,
                    "Extra Edition",
                    "Mostly a recap with a new underwater quest. Skip it if you remember Season 1.",
                ),
                extra(
                    124140,
                    "Aria of a Starless Night",
                    "The first Progressive film revisits early Aincrad from Asuna’s perspective.",
                ),
                Part {
                    after: Some((124140, "Aria of a Starless Night")),
                    ..extra(
                        140999,
                        "Scherzo of Deep Night",
                        "The second Progressive film continues Aria. Neither film is needed for Season 2.",
                    )
                },
            ],
            ..step(
                "Season 1",
                "Start here for Kirito and Asuna’s story in Aincrad and Fairy Dance.",
                &[part(11757, "Sword Art Online")],
            )
        },
        Step {
            extra_heading: "Alternative Gun Gale Online",
            extras: &[
                extra(
                    100183,
                    "Gun Gale Online",
                    "Alternative follows a different cast in the same game. Skip this branch to stay with Kirito.",
                ),
                Part {
                    after: Some((100183, "Alternative Gun Gale Online")),
                    ..extra(
                        167141,
                        "Gun Gale Online II",
                        "Continue here after the first season of Alternative.",
                    )
                },
            ],
            ..step(
                "Season 2",
                "Continue with Sword Art Online II. It introduces Gun Gale Online in the main story.",
                &[part(20594, "Sword Art Online II")],
            )
        },
        step(
            "Ordinal Scale",
            "Watch this movie before Alicization. Characters and technology from the film return later.",
            &[part(21403, "Ordinal Scale")],
        ),
        step(
            "Alicization",
            "Start the Underworld story here, before either War of Underworld part.",
            &[part(100182, "Alicization")],
        ),
        step(
            "War of Underworld",
            "Add both parts in order to finish Alicization.",
            &[
                part(108759, "War of Underworld"),
                Part {
                    after: Some((108759, "War of Underworld Part 1")),
                    ..part(114308, "War of Underworld Part 2")
                },
            ],
        ),
        // https://www.swordart-online.net/integral/
        step(
            "Integral Domain",
            "This film follows the end of Alicization.",
            &[announced(156631, "Integral Domain")],
        ),
    ],
};

static RE_ZERO: Guide = Guide {
    tip: "Pick one Season 1 edition and both halves of Season 2. You can skip the Break Time shorts and Isekai Quartet crossover without losing the main plot.",
    source: "https://www.animeinorder.com/re-zero-watch-order",
    steps: &[
        Step {
            extra_heading: "Memory Snow and The Frozen Bond",
            edition: Some(
                "The 25 broadcast episodes and the 13 longer episodes of the Director’s Cut tell the same story. Their episode numbers don’t line up.",
            ),
            extras: &[extra(
                100049,
                "Re:Zero OVAs",
                "One listing covers both films. Memory Snow is a light side story after broadcast episode 11. The Frozen Bond is worth watching after Season 1 for Emilia and Puck’s backstory. You can go straight to Season 2.",
            )],
            ..step(
                "Season 1",
                "Start with the TV broadcast if you’re new to Re:Zero.",
                &[part(21355, "Season 1 broadcast")],
            )
        },
        step(
            "Season 2",
            "Add both parts. The first 13 episodes lead directly into the next 12.",
            &[
                part(108632, "Season 2 Part 1"),
                Part {
                    after: Some((108632, "Season 2 Part 1")),
                    ..part(119661, "Season 2 Part 2")
                },
            ],
        ),
        step(
            "Season 3",
            "One release covers both the Attack and Counterattack arcs.",
            &[part(163134, "Season 3")],
        ),
        step(
            "Season 4",
            "Continue after the Counterattack arc. Both chapters share this listing.",
            &[part(189046, "Season 4")],
        ),
        step(
            "Season 5",
            "Continue here after finishing Season 4.",
            &[announced(219904, "Season 5")],
        ),
    ],
};

impl Guide {
    pub fn core(&self) -> impl Iterator<Item = &Part> {
        self.steps.iter().flat_map(|step| step.main)
    }

    pub fn includes(&self, id: i64) -> bool {
        self.core()
            .chain(self.steps.iter().flat_map(|step| step.extras))
            .any(|part| part.id == id)
    }

    pub fn has_gap(&self, group: &Franchise) -> bool {
        self.core()
            .any(|part| !part.announced && group.release(&part.id).is_none())
    }

    pub fn all_tracked(&self, group: &Franchise) -> bool {
        self.core().all(|part| {
            group.tracked(&part.id) || (part.announced && group.release(&part.id).is_none())
        })
    }

    pub fn recommends(&self, release: &FranchiseRelease) -> bool {
        !release.row.existing
            && !release.upcoming
            && self
                .core()
                .any(|part| part.id == release.id && (!part.announced || release.airing_confirmed))
    }
}

impl Step {
    pub fn show_extras(
        &self,
        group: &Franchise,
        selected: &std::collections::HashSet<i64>,
    ) -> bool {
        self.extras.iter().any(|part| {
            selected.contains(&part.id)
                || (group.tracked(&part.id)
                    && part.after.is_some_and(|(id, _)| !group.tracked(&id)))
        })
    }
}

pub(super) fn for_entries(entries: &[Entry]) -> Option<&'static Guide> {
    let mut matched = [&SWORD_ART, &RE_ZERO].into_iter().filter(|guide| {
        entries
            .iter()
            .any(|entry| entry.provider_id == guide.steps[0].main[0].id)
    });
    let guide = matched.next()?;
    if matched.next().is_some() || curated_guides::matching(entries).next().is_some() {
        return None;
    }
    Some(guide)
}
