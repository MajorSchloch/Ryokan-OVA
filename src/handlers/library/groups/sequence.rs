//! A second adaptation can make a whole series appear as an alternative.
//! Recover only the contiguous TV/ONA run the library actually follows.
use super::{
    AnimeDetail, Entry, playback_storylines,
    series::Series,
    storylines::{Storyline, StorylineKind},
};
use crate::handlers::library::add_page::curated_guides;
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct Evidence {
    format: String,
    status: String,
    before: Option<i64>,
    after: Option<i64>,
    other: Vec<i64>,
}

impl Evidence {
    pub(super) fn from_detail(detail: &AnimeDetail) -> Option<Self> {
        if !matches!(detail.format.as_str(), "TV" | "ONA")
            || !matches!(
                detail.status.as_str(),
                "FINISHED" | "RELEASING" | "NOT_YET_RELEASED"
            )
        {
            return None;
        }
        let mut proof = Self {
            format: detail.format.clone(),
            status: detail.status.clone(),
            ..Self::default()
        };
        for link in detail.relations.iter().filter(|r| r.media_type == "ANIME") {
            if link.id <= 0 || link.id == detail.id {
                return None;
            }
            let slot = match link.relation_type.as_str() {
                "PREQUEL" => &mut proof.before,
                "SEQUEL" => &mut proof.after,
                "PARENT" | "PARENT_STORY" | "FULL_STORY" | "CONTAINS" => return None,
                _ => {
                    proof.other.push(link.id);
                    continue;
                }
            };
            if slot.replace(link.id).is_some_and(|id| id != link.id) {
                return None;
            }
        }
        Some(proof)
    }

    pub(super) fn matches(&self, series: &Series) -> bool {
        self.format == series.format && self.status == series.status
    }
}

pub(super) fn saved(entries: &[Entry], sections: &[Storyline]) -> Option<Vec<i64>> {
    let owner = entries.iter().find_map(|e| e.franchise_owner)?;
    let parent = entries
        .iter()
        .find(|e| e.provider_id == owner)?
        .franchise_page_id
        .as_deref()?;
    // Only this section falls back to the owner alone despite having an
    // ordered path. Never reinterpret an editorial guide or a separate story.
    let section = sections
        .iter()
        .find(|s| s.kind == StorylineKind::Alternative && s.releases.contains(&owner))?;
    if curated_guides::matching(entries).next().is_some()
        || !playback_storylines::groups(entries, owner).is_empty()
    {
        return None;
    }

    let mut saved = HashMap::new();
    for entry in entries.iter().filter(|e| e.series_id.is_some()) {
        let proof = entry.sequence.as_ref()?;
        if entry.provider_id <= 0
            || entry.library_provider_id != Some(entry.provider_id)
            || entry.franchise_owner != Some(owner)
            || entry.franchise_page_id.as_deref() != Some(parent)
        {
            return None;
        }
        if proof.status == "NOT_YET_RELEASED" {
            continue;
        }
        if saved.insert(entry.provider_id, (entry, proof)).is_some() {
            return None;
        }
    }
    if saved.len() < 2 || !saved.contains_key(&owner) {
        return None;
    }
    // Slice the complete path first. Filtering out a missing middle release
    // before checking adjacency would invent a shortcut.
    let start = section
        .releases
        .iter()
        .position(|id| saved.contains_key(id))?;
    let path = section.releases.get(start..start + saved.len())?;
    for (index, id) in path.iter().enumerate() {
        let (entry, proof) = saved.get(id)?;
        if proof.other.iter().any(|peer| saved.contains_key(peer))
            || entry.links.iter().any(|link| {
                matches!(
                    link.label.as_str(),
                    "Side story of" | "Summary of" | "Spin-off of"
                ) || (saved.contains_key(&link.peer_id)
                    && !matches!(link.label.as_str(), "Sequel to" | "Prequel to"))
            })
        {
            return None;
        }
        if index > 0 {
            let previous = path[index - 1];
            if proof.before != Some(previous) || saved[&previous].1.after != Some(*id) {
                return None;
            }
        }
    }
    Some(path.to_vec())
}

#[cfg(test)]
mod tests {
    use super::super::{companion, load_groups, watch_sequence};
    use crate::{
        models::metadata_cache,
        services::anilist,
        test_support::{in_memory_pool, seed_series},
    };
    use serde_json::{Value, json};
    use sqlx::SqlitePool;

    const FIRST: i64 = 810003;
    const OWNER: i64 = 810002;
    const NEXT: i64 = 810001;
    const FILM: i64 = 810004;
    const REMAKE: i64 = 810005;

    async fn cache(db: &SqlitePool, id: i64, links: &[(&str, i64)]) {
        let node = |key| {
            json!({"id":key,"type":"ANIME","title":{"romaji":format!("Entry {key}")},
            "format":if key >= FILM {"MOVIE"} else {"ONA"},
            "status":if key == NEXT {"NOT_YET_RELEASED"} else {"FINISHED"},"episodes":12})
        };
        let mut media = node(id);
        media["relations"] = json!({"edges":links.iter().map(|(kind,peer)| {
            json!({"relationType":kind,"node":node(*peer)})
        }).collect::<Vec<_>>()});
        let detail = anilist::parse_media_node(&media).unwrap();
        metadata_cache::upsert_provider(db, id, None, &detail)
            .await
            .unwrap();
    }

    async fn franchise() -> SqlitePool {
        let db = in_memory_pool().await;
        sqlx::query("INSERT INTO library_franchises(folder,owner_provider_id,page_id) VALUES('Show',?,'0123456789abcdef0123456789abcdef')")
            .bind(OWNER).execute(&db).await.unwrap();
        for key in [OWNER, FIRST, NEXT] {
            seed_series(&db, key, &format!("Entry {key}")).await;
            sqlx::query(
                "INSERT INTO library_franchise_members(provider_id,folder) VALUES(?,'Show')",
            )
            .bind(key)
            .execute(&db)
            .await
            .unwrap();
        }
        sqlx::query("UPDATE series SET format='ONA', status=CASE WHEN anilist_id=? THEN 'NOT_YET_RELEASED' ELSE 'FINISHED' END")
            .bind(NEXT).execute(&db).await.unwrap();
        cache(&db, FIRST, &[("SEQUEL", OWNER), ("ALTERNATIVE", FILM)]).await;
        cache(&db, OWNER, &[("PREQUEL", FIRST), ("SEQUEL", NEXT)]).await;
        cache(&db, NEXT, &[("PREQUEL", OWNER)]).await;
        cache(&db, FILM, &[("SEQUEL", REMAKE)]).await;
        db
    }

    async fn projection(db: &SqlitePool, expected: &[i64]) -> Value {
        let groups = load_groups(db, false, None).await.unwrap();
        let group = &groups.groups[0];
        let sequence = watch_sequence(&group.entries);
        assert_eq!(
            sequence.as_deref(),
            (expected.len() > 1).then_some(expected)
        );
        let result = serde_json::to_value(companion::catalog(db).await.unwrap()).unwrap();
        let guide = &result["franchises"][0];
        assert_eq!(guide["ownerId"], OWNER);
        assert!(guide.get("curatedReleaseOrder").is_none());
        let keys = |r: &Value| r["aniListId"].as_i64().unwrap();
        assert_eq!(
            guide["route"]
                .as_array()
                .unwrap()
                .iter()
                .map(keys)
                .collect::<Vec<_>>(),
            expected
        );
        assert!(
            guide["optionalBranches"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|b| b["releases"].as_array().unwrap())
                .all(|r| !expected.contains(&keys(r)))
        );
        guide.clone()
    }

    #[tokio::test]
    async fn selecting_the_other_adaptation_keeps_its_own_next_step() {
        use crate::handlers::library::{add_page::branch_map, groups::storylines};
        let db = franchise().await;
        let groups = load_groups(&db, false, None).await.unwrap();
        let entries = &groups.groups[0].entries;
        let sections = storylines::sections(entries);
        let edges = storylines::branches::timeline_edges(entries, &sections);
        for (branch, start, next) in [(None, FIRST, OWNER), (Some(FILM), FILM, REMAKE)] {
            let navigation = branch_map::Navigation {
                base: String::new(),
                branch,
                timeline: Default::default(),
                relations: "",
            };
            let view = branch_map::build(
                entries,
                &sections,
                &edges,
                &navigation,
                OWNER,
                |_| String::new(),
                |_| String::new(),
            )
            .unwrap();
            assert_eq!(view.focus, start);
            let first = view
                .graph
                .nodes
                .iter()
                .find(|node| node.step == Some(1))
                .unwrap();
            assert_eq!((first.release.id, first.next), (start, Some(next)));
        }
    }

    #[tokio::test]
    async fn saved_sequence_preserves_shelf_and_requires_both_directions() {
        let db = franchise().await;
        let guide = projection(&db, &[FIRST, OWNER]).await;
        assert_eq!(guide["routeLabel"], "Watch sequence");
        assert_eq!(guide["releaseOrder"][0], OWNER);
        // The inverse label still exists on the graph after either report is removed.
        cache(&db, FIRST, &[("ALTERNATIVE", FILM)]).await;
        let previous = projection(&db, &[OWNER]).await;
        assert_eq!(previous["releaseOrder"], guide["releaseOrder"]);
        cache(&db, FIRST, &[("ALTERNATIVE", FILM), ("SEQUEL", OWNER)]).await;
        cache(&db, OWNER, &[("SEQUEL", NEXT)]).await;
        projection(&db, &[OWNER]).await;
    }

    #[tokio::test]
    async fn saved_sequence_never_chooses_between_branches_or_conflicting_roles() {
        let db = franchise().await;
        for conflict in [
            ("SEQUEL", 810006),
            ("SIDE_STORY", OWNER),
            ("OTHER", OWNER),
            ("PREQUEL", OWNER),
            ("PARENT", FILM),
            ("CONTAINS", FILM),
        ] {
            cache(
                &db,
                FIRST,
                &[("SEQUEL", OWNER), ("ALTERNATIVE", FILM), conflict],
            )
            .await;
            projection(&db, &[OWNER]).await;
        }
    }

    #[tokio::test]
    async fn saved_sequence_requires_contiguous_released_members_with_direct_identity() {
        let db = franchise().await;
        let mut groups = load_groups(&db, false, None).await.unwrap();
        let entries = &mut groups.groups[0].entries;
        let position = |id| entries.iter().position(|e| e.provider_id == id).unwrap();
        let first = position(FIRST);
        let owner = position(OWNER);
        let next = position(NEXT);
        entries[first].franchise_page_id = Some("different".into());
        assert!(watch_sequence(entries).is_none());
        entries[first].franchise_page_id = entries[owner].franchise_page_id.clone();
        entries[first].library_provider_id = Some(-1);
        assert!(watch_sequence(entries).is_none());
        entries[first].library_provider_id = Some(FIRST);
        entries[next].sequence.as_mut().unwrap().status = "RELEASING".into();
        assert_eq!(watch_sequence(entries), Some(vec![FIRST, OWNER, NEXT]));
        for e in entries.iter_mut() {
            e.franchise_owner = Some(FIRST);
        }
        entries[owner].series_id = None;
        assert!(watch_sequence(entries).is_none());
        sqlx::query("UPDATE series SET format='OVA' WHERE anilist_id=?")
            .bind(FIRST)
            .execute(&db)
            .await
            .unwrap();
        projection(&db, &[OWNER]).await;
    }
}
