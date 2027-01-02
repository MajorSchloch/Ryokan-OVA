//! Project the library's existing franchise boundaries and storylines for Jellyfin.
use super::{Entry, Group, catalog_sequence, sequence, storylines};
use crate::handlers::library::add_page::curated_guides;
use serde::Serialize;
use sqlx::SqlitePool;
use std::collections::{HashMap, HashSet};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Catalog {
    schema_version: u8,
    franchises: Vec<Guide>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    registered_only: Vec<Guide>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Guide {
    #[serde(skip)]
    registered_only: bool,
    schema_version: u8,
    franchise_id: String,
    owner_id: i64,
    metadata_release_ids: Vec<i64>,
    title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    replaces_movie_title: Option<String>,
    route_label: Option<&'static str>,
    route_note: Option<&'static str>,
    route: Vec<Release>,
    optional_branches: Vec<Section>,
    storylines: Vec<Section>,
    release_order: Vec<i64>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    curated_release_order: bool,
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
    // Only an explicit guide decision can mark a release as skippable.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    optional: bool,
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
        optional: false,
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
    let title = group.display_title().to_owned();
    let replaces_movie_title =
        (group.television_title() == Some(title.as_str())).then(|| group.title.clone());
    let entries: Vec<_> = group
        .entries
        .into_iter()
        .filter(|entry| entry.provider_id != 0 && !entry.title.trim().is_empty())
        .collect();
    // A viewer may start with a later season. Publish its saved parent even
    // before another release is tracked. Companion verifies the season label,
    // indexed provider ID, source folder and playable files before grouping.
    let mut tracked = entries.iter().filter(|e| e.series_id.is_some());
    let first = tracked.next()?;
    let singleton = tracked.next().is_none();
    if singleton
        && (group.page_id.is_none()
            || first.franchise_name.is_none()
            || first.library_provider_id.is_none()
            || !first.series_id.is_some_and(|id| aliases.contains_key(&id)))
    {
        return None;
    }
    // After an intentional removal, an enrolled group can shrink to its
    // base release. Export its guide separately so it can keep receiving
    // updates without enrolling unrelated standalone titles.
    let registered_only = singleton
        && (!matches!(first.format.as_str(), "TV" | "TV_SHORT" | "ONA") || title == first.title);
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
    let matched = curated_guides::for_entries(&entries);
    let additional = curated_guides::additional_playback(&entries);
    let extra_route = additional
        .as_ref()
        .map(|(note, steps)| curated_guides::CuratedRoute { note, steps })
        .filter(|route| curated_guides::verified_route(&entries, route));
    let curated =
        matched.filter(|guide| curated_guides::verified_route(&entries, &guide.first_watch));
    let playback = curated
        .map(|guide| &guide.first_watch)
        .or(extra_route.as_ref());
    // An existing branch guide can identify known bonuses even if some of
    // its main entries are missing. Additional guides require full coverage.
    let labels = matched.map(|guide| &guide.first_watch).or(playback);
    let releases: Vec<_> = entries
        .iter()
        .map(|entry| {
            let mut release = release(entry, aliases, &members);
            release.optional = labels
                .and_then(|route| route.step(entry.provider_id))
                .is_some_and(|step| step.optional);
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
    // A promoted MAL identity is useful for browsing but cannot authenticate
    // a local AniList metadata source. Companion also validates the indexed item.
    let metadata_release_ids = group
        .metadata_release_ids
        .into_iter()
        .filter(|id| {
            by_id.get(id).is_some_and(|r| {
                r.source_provider_id == Some(*id)
                    && r.alias.as_ref().is_some_and(|a| !a.trim().is_empty())
                    && !r.optional
            })
        })
        .collect();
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
    let mut saved_sequence = false;
    let mut route_note = None;
    let mut optional_branches = Vec::new();
    if let Some(curated) = playback {
        route_label = Some("First watch");
        route_note = Some(curated.note);
        let mut optional = Vec::new();
        for step in curated.playback_steps(&entries) {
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
    } else if let Some(sequence) = catalog_sequence(&entries).filter(|ids| ids.contains(&owner_id))
    {
        route_label = Some("Watch sequence");
        route.extend(sequence.iter().map(|id| by_id[id].clone()));
    } else if let Some(sequence) = sequence::saved(&entries, &storylines) {
        saved_sequence = true;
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
    // The ordered shelf includes bonus releases where the guide places them.
    // The playback route above contains only recommended steps.
    let editorial_order = playback.into_iter().flat_map(|guide| {
        guide
            .steps
            .iter()
            .filter_map(|step| by_id.get(&step.id).copied())
    });
    let release_order = editorial_order
        // The saved sequence replaces an owner-only route. Keep its existing
        // shelf projection even when the owner is a later release.
        .chain(
            route
                .iter()
                .filter(|r| !saved_sequence || r.ani_list_id == owner_id),
        )
        .chain(sections.iter().flat_map(|section| &section.releases))
        .chain(&releases)
        .map(|r| r.ani_list_id)
        .filter(|id| placed.insert(*id))
        .collect();
    Some(Guide {
        registered_only,
        schema_version: 1,
        franchise_id,
        owner_id,
        metadata_release_ids,
        title,
        replaces_movie_title,
        route_label,
        route_note,
        route,
        optional_branches,
        storylines: sections,
        release_order,
        curated_release_order: playback.is_some(),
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
    let (registered_only, franchises) = groups
        .groups
        .into_iter()
        .filter_map(|g| guide(g, &aliases))
        .partition(|g| g.registered_only);
    Ok(Catalog {
        schema_version: 1,
        franchises,
        registered_only,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(ids: &[i64]) -> Group {
        Group {
            owner: Some(ids[0]),
            metadata_release_ids: Vec::new(),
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

    fn tracked(ids: &[i64]) -> Group {
        let mut group = sample(ids);
        for entry in &mut group.entries {
            entry.library_provider_id = Some(entry.provider_id);
        }
        group
    }

    #[test]
    fn authored_first_watch_orders_parts_and_keeps_side_films_optional() {
        let projected = guide(
            tracked(&[11757, 100182, 140999, 114308, 21403, 108759, 20594, 156631]),
            &HashMap::new(),
        )
        .unwrap();
        assert!(projected.curated_release_order);
        assert_eq!(projected.route_label, Some("First watch"));
        assert_eq!(
            projected
                .route
                .iter()
                .map(|r| r.ani_list_id)
                .collect::<Vec<_>>(),
            [11757, 20594, 21403, 100182, 108759, 114308]
        );
        assert!(
            projected.optional_branches[0]
                .releases
                .iter()
                .any(|r| r.ani_list_id == 140999 && r.optional)
        );
        assert_eq!(
            projected.release_order,
            [11757, 20594, 21403, 100182, 108759, 114308, 156631, 140999]
        );
        let projected = guide(
            tracked(&[21355, 189046, 119661, 163134, 108632]),
            &HashMap::new(),
        )
        .unwrap();
        assert!(projected.curated_release_order);
        assert_eq!(
            projected.release_order,
            [21355, 108632, 119661, 163134, 189046]
        );
    }

    #[test]
    fn starting_hints_missing_parts_and_unclassified_shelves_are_not_playback_orders() {
        let full = [21355, 108632, 119661, 163134, 189046];
        let mut mixed = tracked(&full);
        mixed.entries[1].library_provider_id = Some(-42);
        let mut later_only = tracked(&full);
        later_only.entries[0].series_id = None;
        for group in [
            mixed,
            later_only,
            tracked(&full[..4]),
            tracked(&[21355, 108632, 119661, 163134, 189046, 11757]),
            tracked(&[21355, 108632, 119661, 163134, 189046, 999999]),
        ] {
            let projected = guide(group, &HashMap::new()).unwrap();
            assert!(!projected.curated_release_order);
        }
    }

    #[test]
    fn metadata_requires_an_exact_provider_including_direct_mal_releases() {
        let mut group = sample(&[-700001, 700002]);
        group.metadata_release_ids = vec![-700001, 700002];
        group.entries[0].library_provider_id = Some(-700001);
        group.entries[1].library_provider_id = Some(-700002);
        let aliases = HashMap::from([(-700001, "Direct".into()), (700002, "Promoted".into())]);
        assert_eq!(
            guide(group, &aliases).unwrap().metadata_release_ids,
            [-700001]
        );
    }

    #[tokio::test]
    async fn future_storage_owner_does_not_displace_the_first_tracked_season() {
        let db = crate::test_support::in_memory_pool().await;
        // Simulate adopting the folder in reverse order with an upcoming owner.
        for id in [700003, 700002, 700001] {
            let row = crate::test_support::seed_series(&db, id, &format!("Adventure {id}")).await;
            sqlx::query("INSERT INTO series_library_aliases(series_id,folder_name) VALUES(?,?)")
                .bind(row)
                .bind(format!("Alias {id}"))
                .execute(&db)
                .await
                .unwrap();
        }
        sqlx::query("UPDATE series SET format='TV', status=CASE anilist_id
                WHEN 700003 THEN 'NOT_YET_RELEASED' ELSE 'FINISHED' END;
            INSERT INTO library_franchises(folder,owner_provider_id,page_id)
                VALUES ('Adventure',700003,'1234567890abcdef1234567890abcdef');
            INSERT INTO library_franchise_members(provider_id,folder) SELECT anilist_id,'Adventure' FROM series;
            INSERT INTO series_relations_cache(series_id,related_provider_id,title_romaji,format,media_type,relation_type)
                SELECT id,anilist_id-1,'Previous season','TV','ANIME','PREQUEL' FROM series WHERE anilist_id>700001;
            PRAGMA query_only=ON")
            .execute(&db).await.unwrap();
        let group = super::super::load_groups(&db, false, None)
            .await
            .unwrap()
            .groups
            .remove(0);
        assert_eq!(
            crate::handlers::library::summary::franchise_title_provider(&group),
            Some(700001)
        );
        let guide = catalog(&db).await.unwrap().franchises.remove(0);
        assert_eq!(guide.owner_id, 700003);
        assert_eq!(
            guide.franchise_id,
            "ryokan:1234567890abcdef1234567890abcdef"
        );
        assert_eq!(guide.release_order, [700001, 700002, 700003]);
        assert_eq!(
            serde_json::to_value(guide).unwrap()["metadataReleaseIds"],
            serde_json::json!([700001, 700002])
        );
    }

    #[tokio::test]
    async fn recap_keeps_its_identity_while_metadata_advances_from_local_sequel_to_original() {
        let db = crate::test_support::in_memory_pool().await;
        let second = crate::test_support::seed_series(&db, 700002, "Adventure 2").await;
        sqlx::query(
            "INSERT INTO series_library_aliases(series_id,folder_name) VALUES(?, 'Second')",
        )
        .bind(second)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query("UPDATE series SET format='TV', status='FINISHED';
            INSERT INTO library_franchises(folder,owner_provider_id,page_id)
                VALUES ('Adventure',700003,'1234567890abcdef1234567890abcdef');
            INSERT INTO library_franchise_members(provider_id,folder) VALUES (700002,'Adventure');
            INSERT INTO series_relations_cache(series_id,related_provider_id,title_romaji,format,media_type,relation_type)
                SELECT id,700001,'Adventure','TV','ANIME','PREQUEL' FROM series;
            INSERT INTO series_relations_cache(series_id,related_provider_id,title_romaji,format,media_type,relation_type)
                SELECT id,700003,'Recap','MOVIE','ANIME','PREQUEL' FROM series;
            INSERT INTO provider_relations_cache(provider_id,related_provider_id,title_romaji,format,media_type,relation_type)
                VALUES (700001,700003,'Recap','MOVIE','ANIME','SUMMARY')")
            .execute(&db).await.unwrap();
        let before = catalog(&db).await.unwrap().franchises.remove(0);
        assert_eq!(before.metadata_release_ids, [700002]);
        let first = crate::test_support::seed_series(&db, 700001, "Adventure").await;
        sqlx::query(
            "UPDATE series SET format='TV', status='FINISHED';
            INSERT INTO library_franchise_members(provider_id,folder) VALUES (700001,'Adventure')",
        )
        .execute(&db)
        .await
        .unwrap();
        // A missing alias cannot claim an indexed Jellyfin season.
        assert_eq!(
            catalog(&db).await.unwrap().franchises[0].metadata_release_ids,
            [700002]
        );
        sqlx::query("INSERT INTO series_library_aliases(series_id,folder_name) VALUES(?, 'First')")
            .bind(first)
            .execute(&db)
            .await
            .unwrap();
        let after = catalog(&db).await.unwrap().franchises.remove(0);
        assert_eq!(after.metadata_release_ids, [700001, 700002]);
        assert_eq!(after.owner_id, 700003);
        assert_eq!(after.franchise_id, before.franchise_id);
        assert_eq!(after.release_order, before.release_order);
    }

    #[tokio::test]
    async fn tv_owner_recovers_the_shared_title_without_moving_a_movie_named_folder() {
        let db = crate::test_support::in_memory_pool().await;
        let owner = crate::test_support::seed_series(&db, 700001, "The Crossing").await;
        let second = crate::test_support::seed_series(&db, 700002, "The Crossing 02").await;
        let page = "1234567890abcdef1234567890abcdef";
        sqlx::query(
            "UPDATE series SET format='TV', title_english=title;
            UPDATE series SET title_romaji='River Journey' WHERE anilist_id=700001;
            INSERT INTO library_franchises(folder,owner_provider_id,page_id)
                VALUES ('River Journey (Movie)',700001,'1234567890abcdef1234567890abcdef');
            INSERT INTO library_franchise_members(provider_id,folder) VALUES
                (700001,'River Journey (Movie)'),(700002,'River Journey (Movie)')",
        )
        .execute(&db)
        .await
        .unwrap();
        for (id, name) in [(owner, "First"), (second, "Second")] {
            sqlx::query("INSERT INTO series_library_aliases(series_id,folder_name) VALUES(?,?)")
                .bind(id)
                .bind(name)
                .execute(&db)
                .await
                .unwrap();
        }
        let saved = "River Journey (Movie)";
        assert_eq!(catalog(&db).await.unwrap().franchises[0].title, saved);
        sqlx::query("INSERT INTO series_relations_cache(series_id,related_provider_id,title_romaji,format,media_type,relation_type)
            VALUES (?,700003,'River Journey (Movie)','MOVIE','ANIME','PREQUEL')")
            .bind(owner).execute(&db).await.unwrap();
        let exported = catalog(&db).await.unwrap().franchises.remove(0);
        assert_eq!(exported.title, "River Journey");
        assert_eq!(exported.replaces_movie_title.as_deref(), Some(saved));
        assert_eq!(exported.owner_id, 700001);
        assert_eq!(exported.franchise_id, format!("ryokan:{page}"));
        let releases = exported
            .storylines
            .iter()
            .flat_map(|s| &s.releases)
            .collect::<Vec<_>>();
        assert!(
            releases
                .iter()
                .any(|r| r.ani_list_id == 700003 && r.title == saved && r.format == "movie")
        );
        assert!(
            releases
                .iter()
                .any(|r| r.ani_list_id == 700001 && r.alias.as_deref() == Some("First"))
        );
        assert_eq!(
            crate::handlers::library::navigation::parent_for_provider(&db, 700002)
                .await
                .unwrap(),
            Some((page.into(), "River Journey".into()))
        );
        assert_eq!(
            crate::models::library_layout::page_for_provider(&db, 700002)
                .await
                .unwrap(),
            Some((page.into(), saved.into()))
        );

        for change in [
            "INSERT INTO series_relations_cache(series_id,related_provider_id,title_romaji,format,media_type,relation_type)
             SELECT series_id,related_provider_id,title_romaji,format,media_type,'SIDE_STORY' FROM series_relations_cache",
            "DELETE FROM series_relations_cache WHERE relation_type='SIDE_STORY';
             UPDATE series SET format='MOVIE' WHERE anilist_id=700001",
            "UPDATE series SET format='TV'; UPDATE series_relations_cache SET relation_type='SIDE_STORY'",
            "UPDATE series_relations_cache SET relation_type='PREQUEL',title_romaji='Another Film'",
            "UPDATE series_relations_cache SET title_romaji='River Journey (Movie)'; UPDATE series SET title_romaji='Another Series'",
            "UPDATE series SET title_romaji='River Journey';
             INSERT INTO series_relations_cache(series_id,related_provider_id,title_romaji,format,media_type,relation_type)
             SELECT series_id,700004,title_romaji,format,media_type,relation_type FROM series_relations_cache",
        ] {
            sqlx::query(change).execute(&db).await.unwrap();
            let guide = catalog(&db).await.unwrap().franchises.remove(0);
            assert_eq!(guide.title, saved, "{change}");
            assert!(guide.replaces_movie_title.is_none());
        }
    }

    #[tokio::test]
    async fn a_lone_sequel_needs_saved_membership_and_an_exact_alias() {
        let db = crate::test_support::in_memory_pool().await;
        let id = crate::test_support::seed_series(&db, 700001, "An Adventure Season 3").await;
        sqlx::query("UPDATE series SET format = 'TV' WHERE id = ?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        assert!(catalog(&db).await.unwrap().franchises.is_empty());
        sqlx::query(
            "INSERT INTO library_franchises(folder, owner_provider_id, page_id)
             VALUES ('An Adventure', 700001, '1234567890abcdef1234567890abcdef');
             INSERT INTO library_franchise_members(provider_id, folder)
             VALUES (700001, 'An Adventure')",
        )
        .execute(&db)
        .await
        .unwrap();
        assert!(catalog(&db).await.unwrap().franchises.is_empty());
        sqlx::query("INSERT INTO series_library_aliases(series_id, folder_name) VALUES (?, ?)")
            .bind(id)
            .bind("An Adventure Season 3 (2025)")
            .execute(&db)
            .await
            .unwrap();
        let projected = catalog(&db).await.unwrap().franchises.pop().unwrap();
        assert_eq!(projected.title, "An Adventure");
        assert_eq!(
            projected.franchise_id,
            "ryokan:1234567890abcdef1234567890abcdef"
        );
        let only = &projected.route[0];
        assert_eq!(only.source_provider_id, Some(700001));
        assert_eq!(only.alias.as_deref(), Some("An Adventure Season 3 (2025)"));
        assert_eq!(only.title, "An Adventure Season 3");
        sqlx::query("UPDATE series SET format = 'MOVIE' WHERE id = ?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        let movie = catalog(&db).await.unwrap();
        assert!(movie.franchises.is_empty());
        assert_eq!(movie.registered_only.len(), 1);
        sqlx::query("UPDATE series SET format = 'TV', title = 'An Adventure', title_romaji = 'An Adventure' WHERE id = ?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        let base = catalog(&db).await.unwrap();
        assert!(base.franchises.is_empty());
        assert_eq!(base.registered_only[0].franchise_id, projected.franchise_id);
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
    fn konosuba_places_the_movie_and_megumin_between_seasons_and_marks_only_the_bonus_episodes() {
        let projected = guide(
            sample(&[
                21202, 136804, 21699, 150075, 181244, 102976, 97996, 21574, 187924,
            ]),
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(
            projected
                .route
                .iter()
                .map(|r| r.ani_list_id)
                .collect::<Vec<_>>(),
            [21202, 21699, 102976, 150075, 136804]
        );
        assert_eq!(
            projected.release_order,
            [
                21202, 21574, 21699, 97996, 102976, 150075, 136804, 181244, 187924
            ]
        );
        assert_eq!(
            projected.optional_branches[0]
                .releases
                .iter()
                .filter(|r| r.optional)
                .map(|r| r.ani_list_id)
                .collect::<Vec<_>>(),
            [21574, 97996, 181244]
        );
        assert!(projected.route.iter().all(|r| !r.optional));
        assert!(projected.playback_storylines.is_empty());
        let without_bonus = guide(
            sample(&[21202, 21699, 102976, 150075, 136804]),
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(without_bonus.route.len(), 5);
        assert_eq!(
            serde_json::to_value(without_bonus).unwrap()["curatedReleaseOrder"],
            true
        );
    }

    #[test]
    fn an_announced_continuation_joins_the_recommended_route_only_once_it_airs() {
        for (status, on_route) in [
            ("NOT_YET_RELEASED", false),
            ("RELEASING", true),
            ("FINISHED", true),
        ] {
            let mut group = sample(&[21202, 21699, 102976, 150075, 136804]);
            let detail = crate::services::anilist::parse_media_node(&serde_json::json!({
                "id": 187924, "title": {"english": "Fixture season 4"}, "type": "ANIME",
                "format": "TV", "status": status
            }))
            .unwrap();
            let mut cache = super::super::Catalog::default();
            cache.remember_detail(&detail, "english");
            group
                .entries
                .extend(cache.group(Some(detail.id)).pop().unwrap().entries);
            let projected = guide(group, &HashMap::new()).unwrap();
            assert!(projected.curated_release_order);
            assert_eq!(projected.release_order.last(), Some(&187924));
            assert_eq!(
                projected.route.iter().any(|r| r.ani_list_id == 187924),
                on_route
            );
        }
    }

    #[test]
    fn evangelion_keeps_the_theatrical_ending_and_rebuild_in_one_franchise() {
        let projected = guide(
            sample(&[30, 31, 32, 3786, 2759, 3784, 3785]),
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(
            projected
                .route
                .iter()
                .map(|r| r.ani_list_id)
                .collect::<Vec<_>>(),
            [30, 32, 2759, 3784, 3785, 3786]
        );
        assert_eq!(projected.optional_branches[0].releases[0].ani_list_id, 31);
        assert!(projected.optional_branches[0].releases[0].optional);
        assert!(projected.playback_storylines.is_empty());
    }

    #[test]
    fn partial_metadata_labels_known_bonuses_and_leaves_unclassified_releases_unmarked() {
        let projected = guide(sample(&[21202, 181244, 777777]), &HashMap::new()).unwrap();
        assert_ne!(projected.route_label, Some("First watch"));
        let json = serde_json::to_value(projected).unwrap();
        assert!(json.get("curatedReleaseOrder").is_none());
        let rows = json["storylines"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|section| section["releases"].as_array().unwrap());
        let by_id: HashMap<_, _> = rows
            .map(|row| (row["aniListId"].as_i64().unwrap(), row))
            .collect();
        assert_eq!(by_id[&181244]["optional"], true);
        assert!(by_id[&21202].get("optional").is_none());
        assert!(by_id[&777777].get("optional").is_none());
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
