//! Project the library's existing franchise boundaries and storylines for Jellyfin.
use super::{Entry, Group, storylines, watch_sequence};
use crate::handlers::library::add_page::curated_guides;
use serde::Serialize;
use sqlx::SqlitePool;
use std::collections::{HashMap, HashSet};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Catalog {
    schema_version: u8,
    franchises: Vec<Guide>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Guide {
    schema_version: u8,
    franchise_id: String,
    owner_id: i64,
    title: String,
    route_label: Option<&'static str>,
    route_note: Option<&'static str>,
    route: Vec<Release>,
    optional_branches: Vec<Section>,
    storylines: Vec<Section>,
    release_order: Vec<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    playback_storylines: Vec<super::playback_storylines::PlaybackStoryline>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Release {
    ani_list_id: i64,
    source_provider_id: Option<i64>,
    alias: Option<String>,
    title: String,
    format: &'static str,
    episodes: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    special_source: Option<&'static curated_guides::SpecialSource>,
    relation: &'static str,
    related_to: Option<i64>,
    note: Option<&'static str>,
}

#[derive(Serialize)]
struct Section {
    title: String,
    releases: Vec<Release>,
}

fn release(entry: &Entry, aliases: &HashMap<i64, String>, members: &HashSet<i64>) -> Release {
    let relationship = entry
        .links
        .iter()
        .filter(|link| link.within_group && members.contains(&link.peer_id))
        .filter_map(|link| {
            let (rank, kind) = match link.label.as_str() {
                "Spin-off of" => (0, "spin-off"),
                "Side story of" => (1, "side-story"),
                "Summary of" => (2, "recap"),
                "Alternative to" => (3, "alternate"),
                "Sequel to" if !entry.has_conflicting_predecessor(link.peer_id) => (4, "sequel"),
                "Prequel to" => (5, "prequel"),
                _ => return None,
            };
            Some((rank, kind, link.peer_id))
        })
        .min();
    Release {
        ani_list_id: entry.provider_id,
        source_provider_id: entry.library_provider_id,
        alias: entry.series_id.and_then(|id| aliases.get(&id)).cloned(),
        title: entry.title.clone(),
        episodes: entry.episodes.filter(|count| *count > 0),
        special_source: None,
        format: match entry.format.as_str() {
            "TV" | "TV_SHORT" => "tv",
            "ONA" => "ona",
            "OVA" => "ova",
            "MOVIE" => "movie",
            "SPECIAL" => "special",
            _ => "other",
        },
        relation: relationship.map_or("main", |(_, kind, _)| kind),
        related_to: relationship.map(|(_, _, id)| id),
        note: None,
    }
}

fn guide(group: Group, aliases: &HashMap<i64, String>) -> Option<Guide> {
    let entries: Vec<_> = group
        .entries
        .into_iter()
        .filter(|entry| entry.provider_id != 0 && !entry.title.trim().is_empty())
        .collect();
    // Include tracked sequels before their first import. The companion
    // checks which releases have indexed media before creating a series.
    if entries.iter().filter(|e| e.series_id.is_some()).count() < 2 {
        return None;
    }
    let members: HashSet<_> = entries.iter().map(|entry| entry.provider_id).collect();
    let owner_id = group
        .owner
        .filter(|owner| members.contains(owner))
        .unwrap_or(entries[0].provider_id);
    let franchise_id = match group.page_id {
        Some(id) => format!("ryokan:{id}"),
        None if owner_id > 0 => format!("anilist:{owner_id}"),
        None => format!("mal:{}", owner_id.unsigned_abs()),
    };
    let curated = curated_guides::available(&entries);
    let releases: Vec<_> = entries
        .iter()
        .map(|entry| {
            let mut release = release(entry, aliases, &members);
            release.special_source = curated.and_then(|guide| {
                guide
                    .special_sources
                    .iter()
                    .find(|(id, source)| {
                        *id == entry.provider_id && members.contains(&source.parent_id)
                    })
                    .map(|(_, source)| source)
            });
            release
        })
        .collect();
    let by_id: HashMap<_, _> = releases.iter().map(|r| (r.ani_list_id, r)).collect();
    let storylines = storylines::sections(&entries);
    let sections: Vec<_> = storylines
        .iter()
        .map(|section| Section {
            title: section.title.clone(),
            releases: section
                .releases
                .iter()
                .map(|id| by_id[id].clone())
                .collect(),
        })
        .collect();

    let mut route = Vec::new();
    let route_label;
    let mut route_note = None;
    let mut optional_branches = Vec::new();
    if let Some(curated) = curated {
        route_label = Some("First watch");
        route_note = Some(curated.first_watch.note);
        let mut optional = Vec::new();
        for step in curated.first_watch.steps {
            if let Some(&release) = by_id.get(&step.id) {
                let mut release = release.clone();
                release.note = (!step.note.is_empty()).then_some(step.note);
                if step.optional {
                    optional.push(release);
                } else {
                    route.push(release);
                }
            }
        }
        if !optional.is_empty() {
            optional_branches.push(Section {
                title: "Optional on this route".into(),
                releases: optional,
            });
        }
    } else if let Some(sequence) = watch_sequence(&entries).filter(|ids| ids.contains(&owner_id)) {
        route_label = Some("Watch sequence");
        route.extend(sequence.iter().map(|id| by_id[id].clone()));
    } else {
        // A branching graph does not establish a single watch order. The owner's
        // verified sequence can be viewed by premiere date without mixing continuities.
        route_label = Some("Release order");
        let main = storylines.iter().find(|s| {
            s.releases.contains(&owner_id)
                && matches!(
                    s.kind,
                    storylines::StorylineKind::Sequence | storylines::StorylineKind::Continuation
                )
        });
        let mut dated: Vec<_> = entries
            .iter()
            .filter(|e| {
                e.provider_id == owner_id
                    || main.is_some_and(|s| s.releases.contains(&e.provider_id))
                        && !e.date.is_empty()
            })
            .collect();
        dated.sort_by_key(|e| (e.date.is_empty(), &e.date, e.provider_id));
        route.extend(dated.into_iter().map(|e| by_id[&e.provider_id].clone()));
    }

    let mut assigned: HashSet<_> = route
        .iter()
        .chain(optional_branches.iter().flat_map(|s| &s.releases))
        .map(|r| r.ani_list_id)
        .collect();
    for section in &storylines {
        if matches!(
            section.kind,
            storylines::StorylineKind::Extras
                | storylines::StorylineKind::SpinOff
                | storylines::StorylineKind::Alternative
        ) {
            let remaining: Vec<_> = section
                .releases
                .iter()
                .filter(|id| assigned.insert(**id))
                .map(|id| by_id[id].clone())
                .collect();
            if !remaining.is_empty() {
                optional_branches.push(Section {
                    title: section.title.clone(),
                    releases: remaining,
                });
            }
        }
    }
    let mut placed = HashSet::new();
    let release_order = route
        .iter()
        .chain(sections.iter().flat_map(|section| &section.releases))
        .chain(&releases)
        .map(|r| r.ani_list_id)
        .filter(|id| placed.insert(*id))
        .collect();
    Some(Guide {
        schema_version: 1,
        franchise_id,
        owner_id,
        title: group.title,
        route_label,
        route_note,
        route,
        optional_branches,
        storylines: sections,
        release_order,
        playback_storylines: super::playback_storylines::groups(&entries, owner_id),
    })
}

pub(crate) async fn catalog(db: &SqlitePool) -> Result<Catalog, sqlx::Error> {
    let groups = super::load_groups(db, false, None).await?;
    let aliases: HashMap<_, _> = sqlx::query_as::<_, (i64, String)>(
        "SELECT series_id,folder_name FROM series_library_aliases",
    )
    .fetch_all(db)
    .await?
    .into_iter()
    .collect();
    Ok(Catalog {
        schema_version: 1,
        franchises: groups
            .groups
            .into_iter()
            .filter_map(|g| guide(g, &aliases))
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(ids: &[i64]) -> Group {
        Group {
            owner: Some(ids[0]),
            page_id: None,
            title: "Fixture".into(),
            tracked: ids.len(),
            outside: 0,
            entries: ids
                .iter()
                .map(|id| Entry {
                    provider_id: *id,
                    series_id: Some(*id),
                    title: format!("Release {id}"),
                    episodes: Some(4),
                    ..Entry::default()
                })
                .collect(),
        }
    }

    #[test]
    fn first_watch_places_origins_between_tv_seasons_and_preserves_the_bonus() {
        let projected = guide(sample(&[2025, 4182, 7338, 6573]), &HashMap::new()).unwrap();
        assert_eq!(
            projected
                .route
                .iter()
                .map(|r| r.ani_list_id)
                .collect::<Vec<_>>(),
            [2025, 7338, 6573]
        );
        assert_eq!(projected.route[1].episodes, Some(4));
        assert_eq!(projected.optional_branches[0].releases[0].ani_list_id, 4182);
    }

    #[test]
    fn complete_monogatari_guide_keeps_the_published_route_and_optional_compilation() {
        let pilot: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../contrib/jellyfin-companion/examples/monogatari.json"
        ))
        .unwrap();
        let route: Vec<_> = pilot["route"]
            .as_array()
            .unwrap()
            .iter()
            .map(|release| release["aniListId"].as_i64().unwrap())
            .collect();
        let compilation = pilot["optionalBranches"][0]["releases"][0]["aniListId"]
            .as_i64()
            .unwrap();
        let mut ids = route.clone();
        ids.push(compilation);
        let exported = guide(sample(&ids), &HashMap::new()).unwrap();
        assert_eq!(
            exported
                .route
                .iter()
                .map(|release| release.ani_list_id)
                .collect::<Vec<_>>(),
            route
        );
        assert_eq!(
            exported.optional_branches[0].releases[0].ani_list_id,
            compilation
        );
        let opening = guide(sample(&ids[..6]), &HashMap::new()).unwrap();
        assert_eq!(opening.route.len(), 6);
        assert_eq!(opening.route_label, Some("First watch"));
    }

    #[test]
    fn unknown_order_keeps_separate_branches_out_of_the_play_queue() {
        let projected = guide(sample(&[700001, 700002]), &HashMap::new()).unwrap();
        assert_eq!(projected.route_label, Some("Release order"));
        assert_eq!(projected.route.len(), 1);
        assert_eq!(projected.release_order.len(), 2);
    }

    #[test]
    fn a_chain_within_a_separate_storyline_does_not_replace_the_main_route() {
        let mut group = sample(&[111, 222, 333]);
        group.entries[2].watch_predecessors = vec![222];
        let projected = guide(group, &HashMap::new()).unwrap();
        assert_eq!(projected.route_label, Some("Release order"));
        assert_eq!(projected.route.len(), 1);
        assert_eq!(projected.route[0].ani_list_id, 111);
        assert_eq!(projected.release_order.len(), 3);
    }

    #[test]
    fn alternate_ending_exports_its_exact_special_reference_and_stays_optional() {
        let projected = guide(
            sample(&[19603, 20792, 21318, 20791, 21718, 21719, 10087, 11741]),
            &HashMap::new(),
        )
        .unwrap();
        assert!(!projected.route.iter().any(|r| r.ani_list_id == 21318));
        let source = projected.optional_branches[0].releases[0]
            .special_source
            .unwrap();
        assert_eq!(
            (source.parent_id, source.episode, source.title),
            (20792, 1, "Sunny Day")
        );
    }
}
