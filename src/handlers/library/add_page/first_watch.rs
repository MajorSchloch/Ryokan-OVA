//! First-watch advice for Add Anime. IDs refer only to releases in the resolved
//! franchise. An edition mentioned in prose never creates a mapping or a grab.
use super::{
    curated_guides,
    discovery::{Franchise, FranchiseRelease},
};
use crate::handlers::library::groups::{Entry, suggested};
use std::{borrow::Cow, sync::LazyLock};

pub(super) type Route = Cow<'static, Guide>;

#[derive(Clone)]
pub(super) struct Guide {
    pub steps: Vec<Step>,
    pub tip: &'static str,
    pub source: Option<&'static str>,
}

#[derive(Clone)]
pub(super) struct Step {
    pub title: &'static str,
    pub reason: &'static str,
    pub main: Vec<Part>,
    pub extras: Vec<Part>,
    pub extra_heading: &'static str,
    pub edition: Option<&'static str>,
    pub choose_one: bool,
}

#[derive(Clone)]
pub(super) struct Part {
    pub id: i64,
    pub name: &'static str,
    pub note: &'static str,
    pub after: Option<(i64, &'static str)>,
    manual_only: bool,
    // An announced entry may be missing altogether from older catalogues.
    pub announced: bool,
}

const fn part(id: i64, name: &'static str) -> Part {
    Part {
        id,
        name,
        note: "",
        after: None,
        manual_only: false,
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

fn step(title: &'static str, reason: &'static str, main: Vec<Part>) -> Step {
    Step {
        title,
        reason,
        main,
        extras: vec![],
        extra_heading: "",
        edition: None,
        choose_one: false,
    }
}

static SWORD_ART: LazyLock<Guide> = LazyLock::new(|| Guide {
    tip: "Keep Ordinal Scale between Season 2 and Alicization. The Progressive films and Gun Gale spin-off are optional.",
    source: Some("https://www.crunchyroll.com/news/guides/2026/11/29/sword-art-online-watch-order"),
    steps: vec![
        Step {
            extra_heading: "Extra Edition and the Progressive films",
            extras: vec![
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
                vec![part(11757, "Sword Art Online")],
            )
        },
        Step {
            extra_heading: "Alternative Gun Gale Online",
            extras: vec![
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
                vec![part(20594, "Sword Art Online II")],
            )
        },
        step(
            "Ordinal Scale",
            "Watch this movie before Alicization. Characters and technology from the film return later.",
            vec![part(21403, "Ordinal Scale")],
        ),
        step(
            "Alicization",
            "Start the Underworld story here, before either War of Underworld part.",
            vec![part(100182, "Alicization")],
        ),
        step(
            "War of Underworld",
            "Add both parts in order to finish Alicization.",
            vec![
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
            vec![announced(156631, "Integral Domain")],
        ),
    ],
});

static RE_ZERO: LazyLock<Guide> = LazyLock::new(|| Guide {
    tip: "Pick one Season 1 edition and both halves of Season 2. You can skip the Break Time shorts and Isekai Quartet crossover without losing the main plot.",
    source: Some("https://www.animeinorder.com/re-zero-watch-order"),
    steps: vec![
        Step {
            extra_heading: "Memory Snow and The Frozen Bond",
            edition: Some(
                "The 25 broadcast episodes and the 13 longer episodes of the Director’s Cut tell the same story. Their episode numbers don’t line up.",
            ),
            extras: vec![extra(
                100049,
                "Re:Zero OVAs",
                "One listing covers both films. Memory Snow is a light side story after broadcast episode 11. The Frozen Bond is worth watching after Season 1 for Emilia and Puck’s backstory. You can go straight to Season 2.",
            )],
            ..step(
                "Season 1",
                "Start with the TV broadcast if you’re new to Re:Zero.",
                vec![part(21355, "Season 1 broadcast")],
            )
        },
        step(
            "Season 2",
            "Add both parts. The first 13 episodes lead directly into the next 12.",
            vec![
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
            vec![part(163134, "Season 3")],
        ),
        step(
            "Season 4",
            "Continue after the Counterattack arc. Both chapters share this listing.",
            vec![part(189046, "Season 4")],
        ),
        step(
            "Season 5",
            "Continue here after finishing Season 4.",
            vec![announced(219904, "Season 5")],
        ),
    ],
});

impl Guide {
    pub fn core(&self) -> impl Iterator<Item = &Part> {
        self.steps.iter().flat_map(|step| &step.main)
    }

    pub fn includes(&self, id: i64) -> bool {
        self.core()
            .chain(self.steps.iter().flat_map(|step| &step.extras))
            .any(|part| part.id == id)
    }

    pub fn has_gap(&self, group: &Franchise) -> bool {
        self.core()
            .any(|part| !part.announced && group.release(&part.id).is_none())
    }

    pub fn all_tracked(&self, group: &Franchise) -> bool {
        self.steps.iter().all(|step| {
            if step.choose_one {
                return step.has_version(group);
            }
            step.main.iter().all(|part| {
                group.tracked(&part.id) || (part.announced && group.release(&part.id).is_none())
            })
        })
    }

    pub fn recommends(&self, release: &FranchiseRelease) -> bool {
        !release.row.existing
            && !release.upcoming
            && self.core().any(|part| {
                part.id == release.id
                    && !part.manual_only
                    && (!part.announced || release.airing_confirmed)
            })
    }
}

impl Step {
    pub fn has_version(&self, group: &Franchise) -> bool {
        self.main.iter().any(|part| group.tracked(&part.id))
    }

    pub fn selected_versions(&self, selected: &std::collections::HashSet<i64>) -> usize {
        self.main
            .iter()
            .filter(|part| selected.contains(&part.id))
            .count()
    }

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

fn editorial_guides() -> [&'static Guide; 2] {
    [&SWORD_ART, &RE_ZERO]
}

pub(super) fn matching(entries: &[Entry]) -> impl Iterator<Item = &'static Guide> + '_ {
    editorial_guides().into_iter().filter(|guide| {
        entries
            .iter()
            .any(|entry| entry.provider_id == guide.steps[0].main[0].id)
    })
}

pub(super) fn editorial(id: i64) -> bool {
    curated_guides::covers(id) || editorial_guides().iter().any(|guide| guide.includes(id))
}

pub(super) fn for_entries(entries: &[Entry]) -> Option<Route> {
    // The branch map has its own editorial paths. Never replace one with a
    // best guess, even when only some of its releases are currently listed.
    if curated_guides::matching(entries).next().is_some() {
        return None;
    }
    let mut matched = matching(entries);
    if let Some(guide) = matched.next() {
        return matched.next().is_none().then_some(Cow::Borrowed(guide));
    }

    // A detached branch can contain an editorial title, even when the
    // guide's anchor is absent. Check the original group before pruning.
    if entries.iter().any(|entry| editorial(entry.provider_id)) {
        return None;
    }
    let sequence = suggested::order(entries)?;
    let branches = suggested::detours(entries);
    let mut steps = Vec::new();
    for item in sequence {
        let entry = item.release;
        let id = entry.provider_id;
        let title = if steps.is_empty() {
            "Start here"
        } else if item.alternative.is_some() {
            "Choose one version"
        } else if entry.related.as_ref()?.status == "NOT_YET_RELEASED" {
            "Coming up"
        } else {
            "Watch next"
        };
        let at_step = |parent| {
            parent == id
                || item
                    .alternative
                    .is_some_and(|film| film.provider_id == parent)
        };
        let mut extras: Vec<_> = entries
            .iter()
            .filter_map(|other| {
                let (parent, note) = suggested::branch(other)?;
                at_step(parent).then(|| extra(other.provider_id, "", note))
            })
            .collect();
        // Keep the entire optional sequence visible in its verified order.
        // No release in it becomes a default selection.
        for branch in branches.iter().filter(|branch| at_step(branch.parent)) {
            for (index, &release) in branch.releases.iter().enumerate() {
                let note = match (branch.label, index) {
                    ("Summary of", _) => {
                        "Recap. If you watched the full story, continue to the next step."
                    }
                    ("Spin-off of", 0) => "A separate spin-off starts here.",
                    (_, 0) => "A separate side story starts here.",
                    _ => "Continues the optional story above.",
                };
                extras.push(extra(release, "", note));
            }
        }
        let mut main = vec![suggested_part(entry)];
        if let Some(film) = item.alternative {
            let mut other = suggested_part(film);
            // Suggest the TV version for a fresh start only. Never route
            // around a skip, exclusion or existing choice of either edition.
            main[0].manual_only |= film.series_id.is_some() || other.manual_only;
            other.manual_only = true;
            main.push(other);
        }
        steps.push(Step {
            extras,
            choose_one: item.alternative.is_some(),
            ..step(title, "", main)
        });
    }
    Some(Cow::Owned(Guide {
        steps,
        tip: "",
        source: None,
    }))
}

fn suggested_part(entry: &Entry) -> Part {
    let mut main = part(entry.provider_id, "");
    if entry.series_id.is_none() && (entry.excluded || entry.choice == Some(false)) {
        main.manual_only = true;
        main.note = if entry.excluded {
            "Excluded from sync. Select this release manually to add it."
        } else {
            "Previously skipped. Select this release manually to add it."
        };
    }
    main
}
