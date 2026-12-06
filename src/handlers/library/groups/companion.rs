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
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Release {
    ani_list_id: i64,
    source_provider_id: Option<i64>,
    alias: Option<String>,
    title: String,
    format: &'static str,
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
    let releases: Vec<_> = entries
        .iter()
        .map(|entry| release(entry, aliases, &members))
        .collect();
    let by_id: HashMap<_, _> = releases.iter().map(|r| (r.ani_list_id, r)).collect();
    let sections: Vec<_> = storylines::sections(&entries)
        .into_iter()
        .map(|section| Section {
            title: section.title,
            releases: section
                .releases
                .iter()
                .map(|id| by_id[id].clone())
                .collect(),
        })
        .collect();

    let mut route = Vec::new();
    let mut route_label = None;
    let mut route_note = None;
    if let Some(curated) = curated_guides::available(&entries) {
        route_label = Some("First watch");
        route_note = Some(curated.first_watch.note);
        route.extend(curated.first_watch.steps.iter().filter_map(|step| {
            if step.optional {
                return None;
            }
            let mut release = (**by_id.get(&step.id)?).clone();
            release.note = (!step.note.is_empty()).then_some(step.note);
            Some(release)
        }));
    } else if let Some(sequence) = watch_sequence(&entries) {
        route_label = Some("Watch sequence");
        route.extend(sequence.iter().map(|id| by_id[id].clone()));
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
        optional_branches: Vec::new(),
        storylines: sections,
        release_order,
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
