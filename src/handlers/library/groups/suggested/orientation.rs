//! A starting point or a set of alternatives, never an ordered path. Only
//! Discover consumes this projection. No role grants a selection or a skip.
use super::{Entry, Role, release_date, typed_parent};
use crate::services::jikan::promotion::{Kind, Pair};
use std::collections::BTreeMap;

pub(in crate::handlers::library) struct Hint {
    pub starts: Vec<i64>,
    pub reason: &'static str,
    pub notes: BTreeMap<i64, &'static str>,
}

fn reports(a: &Entry, b: &Entry) -> Option<Role> {
    a.direct.reports.get(&b.provider_id).copied()
}

// Require direct reports at both ends, including the edges between extras.
// A neutral connection beyond the franchise boundary is not a prerequisite.
fn consistent(entries: &[Entry]) -> bool {
    use Role::*;
    let by_id: BTreeMap<_, _> = entries.iter().map(|e| (e.provider_id, e)).collect();
    entries.len() == by_id.len()
        && entries.iter().all(|e| {
            let d = &e.direct;
            !d.ambiguous
                && !d.hint_conflict
                && !d.format_conflict
                && !d.outside
                && e.provider_id > 0
                && !e.title.is_empty()
                && e.related.as_ref().is_some_and(|r| {
                    r.id == e.provider_id && r.media_type == "ANIME" && r.format == e.format
                })
                && release_date(e).is_some()
                && d.reports.iter().all(|(id, role)| {
                    let Some(peer) = by_id.get(id) else {
                        return matches!(role, Other | Character);
                    };
                    let Some(back) = reports(peer, e) else {
                        return false;
                    };
                    matches!(
                        (role, back),
                        (Prequel, Sequel)
                            | (Sequel, Prequel)
                            | (Alternative, Alternative)
                            | (Parent, SideStory | SpinOff | Other | Summary)
                            | (SideStory | SpinOff | Other | Summary, Parent)
                            | (FullStory, Summary)
                            | (Summary, FullStory)
                    )
                })
        })
}

fn short_pair(entries: &[Entry]) -> Option<(&Entry, &Entry)> {
    let [a, b] = entries else { return None };
    [(a, b), (b, a)].into_iter().find(|(short, parent)| {
        matches!(short.format.as_str(), "ONA" | "SPECIAL")
            && short.episodes == Some(1)
            && short
                .related
                .as_ref()
                .is_some_and(|r| r.episodes == Some(1))
            && matches!(
                parent.format.as_str(),
                "TV" | "TV_SHORT" | "ONA" | "MOVIE" | "OVA"
            )
            && (parent.format != "ONA" || parent.episodes.is_some_and(|n| n > 1))
            && [short, parent]
                .iter()
                .all(|e| matches!(release_date(e), Some((_, false))))
            && matches!(
                (reports(short, parent), reports(parent, short)),
                (Some(Role::Alternative), Some(Role::Alternative))
                    | (Some(Role::Parent), Some(Role::Other))
            )
    })
}

pub(in crate::handlers::library) fn promotion_pair(entries: &[Entry]) -> Option<Pair> {
    let (short, parent) = short_pair(entries)?;
    let pair = Pair {
        short: short.guide_mal?,
        parent: parent.guide_mal?,
    };
    (pair.short != pair.parent && consistent(entries)).then_some(pair)
}

pub(in crate::handlers::library) fn hint(entries: &[Entry], promo: Option<Kind>) -> Option<Hint> {
    if entries.len() < 2 || !consistent(entries) {
        return None;
    }
    if let Some(kind) = promo
        && let Some((short, parent)) = short_pair(entries)
    {
        let note = match kind {
            Kind::Preview => "Promotional video. You can skip it when starting the series.",
            Kind::Commercial => "Commercial. You can skip it when starting the series.",
        };
        return Some(Hint {
            starts: vec![parent.provider_id],
            reason: "The other listing is promotional. You can start with this release alone.",
            notes: BTreeMap::from([(short.provider_id, note)]),
        });
    }

    let mut starts = Vec::new();
    let mut notes = BTreeMap::new();
    let mut parents = Vec::new();
    let mut announcements = Vec::new();
    let mut unclear_child = false;
    for e in entries {
        let id = e.provider_id;
        if release_date(e)?.1 {
            announcements.push(e);
        } else if e.format == "MUSIC" {
            notes.insert(id, "Music video. You can skip it on a first watch.");
        } else if !matches!(
            e.format.as_str(),
            "TV" | "TV_SHORT" | "MOVIE" | "ONA" | "OVA" | "SPECIAL"
        ) {
            return None;
        } else if let Some((parent, role)) = typed_parent(entries, e) {
            parents.push(parent);
            notes.insert(
                id,
                match role {
                    "Side story of" => "Side story. You can leave it for later.",
                    "Spin-off of" => "Spin-off with a separate storyline.",
                    "Summary of" => "Recap. You can skip it if you watch the original.",
                    _ => return None,
                },
            );
        } else if e.direct.branch {
            // A parent reference alone cannot establish that the child is optional.
            let mut candidates = entries
                .iter()
                .filter(|p| matches!(reports(e, p), Some(Role::Parent | Role::FullStory)));
            let parent = candidates.next()?;
            if candidates.next().is_some() || reports(parent, e) != Some(Role::Other) {
                return None;
            }
            unclear_child = true;
            parents.push(parent.provider_id);
            notes.insert(id, "Related release. Its place in the story is unclear.");
        } else {
            starts.push(e);
        }
    }
    if starts.is_empty()
        || parents
            .iter()
            .any(|id| !starts.iter().any(|s| s.provider_id == *id))
    {
        return None;
    }
    // Never use date, title, popularity or library membership to break a tie.
    // In particular, two different adaptations need not cover the same material.
    for a in &starts {
        for b in &starts {
            if a.provider_id != b.provider_id && reports(a, b) != Some(Role::Alternative) {
                return None;
            }
        }
        for e in entries {
            if e.format == "MUSIC" && reports(a, e) != Some(Role::Sequel) {
                return None;
            }
        }
    }
    for e in announcements {
        let note = if let [main] = starts.as_slice() {
            match reports(main, e)? {
                Role::Sequel | Role::Prequel if e.format.is_empty() => {
                    "Announced. The format is still unknown."
                }
                Role::Prequel => "Upcoming prequel. You can start with the released story.",
                Role::Sequel => "Upcoming sequel. Check back when it airs.",
                _ => return None,
            }
        } else if starts
            .iter()
            .all(|a| reports(a, e) == Some(Role::Alternative))
        {
            "Announced alternative. Its coverage is still unclear."
        } else {
            return None;
        };
        notes.insert(e.provider_id, note);
    }
    let reason = if starts.len() > 1 {
        "These versions may cover different material. There’s no confirmed order between them."
    } else if starts[0]
        .direct
        .reports
        .values()
        .any(|r| *r == Role::Summary)
    {
        "The recaps cover this story again. You can skip them if you watch the original."
    } else if entries.iter().any(|e| e.format == "MUSIC") {
        "You can watch the original without the music video. The full viewing order is unconfirmed."
    } else if unclear_child {
        "A related release identifies this as its parent story. Its exact place is unclear."
    } else if parents.is_empty() {
        "The other releases are still upcoming. Their viewing order is unconfirmed."
    } else {
        "Side stories and spin-offs can wait until you’ve seen the main release."
    };
    Some(Hint {
        reason,
        starts: starts.iter().map(|s| s.provider_id).collect(),
        notes,
    })
}
