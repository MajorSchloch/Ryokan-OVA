//! A follow with no local releases belongs on the franchise shelf. It never
//! becomes a series, an episode demand, or a member of a custom release list.
use super::{FranchiseCard, availability, groups, series};
use crate::models::release_follows::Follow;
use sqlx::SqlitePool;
use std::collections::{HashMap, HashSet};

#[derive(sqlx::FromRow)]
pub(super) struct Poster {
    #[sqlx(flatten)]
    follow: Follow,
    pub cover_url: String,
    pub titles: String,
    pub rating: Option<i32>,
}

pub(super) struct Follows {
    pub editors: HashMap<usize, String>,
    pub by_root: HashMap<i64, Poster>,
    pub standalone: Vec<FranchiseCard>,
}

pub(super) async fn load(
    db: &SqlitePool,
    groups: &[groups::Group],
) -> Result<Follows, sqlx::Error> {
    let posters: Vec<Poster> = sqlx::query_as(
        "SELECT f.*, COALESCE(p.cover_url,'') AS cover_url, COALESCE(p.titles,'') AS titles, p.rating,
                (SELECT count(*) FROM release_follow_baseline b WHERE b.follow_id=f.id) AS baseline_count
         FROM release_follows f LEFT JOIN release_follow_posters p
           ON p.follow_id=f.id AND p.anilist_id=f.anilist_id
         WHERE f.tv OR f.movies OR f.ovas ORDER BY f.id",
    )
    .fetch_all(db)
    .await?;
    // Use exact local IDs, including unambiguous legacy MAL mappings. An
    // exclusion can identify a franchise on this shelf without monitoring it.
    let mut members = HashMap::<i64, HashSet<i64>>::new();
    if !posters.is_empty() && !groups.is_empty() {
        let links: Vec<(i64, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{} SELECT f.follow_id, l.series_id FROM local_anilist_ids l JOIN (
                SELECT id AS follow_id, anilist_id FROM release_follows
                UNION SELECT follow_id, anilist_id FROM franchise_choices WHERE selected=1
                UNION SELECT follow_id, anilist_id FROM release_follow_baseline
                UNION SELECT r.follow_id, r.anilist_id FROM followed_releases r
                    WHERE NOT EXISTS (SELECT 1 FROM franchise_choices c
                        WHERE c.anilist_id=r.anilist_id AND c.selected=0)
             ) f USING(anilist_id)",
            series::LOCAL_ANILIST_IDS
        )))
        .fetch_all(db)
        .await?;
        for (follow, series) in links {
            members.entry(follow).or_default().insert(series);
        }
    }
    let mut editors = HashMap::new();
    let mut by_root = HashMap::new();
    let mut standalone = Vec::new();
    for poster in posters {
        let root = poster.follow.anilist_id;
        let linked = members.get(&poster.follow.id);
        let mut represented = false;
        for (index, group) in groups.iter().enumerate() {
            if group.owner == Some(root)
                || group.entries.iter().any(|entry| {
                    entry.provider_id == root
                        || entry
                            .series_id
                            .is_some_and(|id| linked.is_some_and(|ids| ids.contains(&id)))
                })
            {
                // Multiple legacy follows may share a shelf. Never pick an
                // arbitrary editor when another follow also matches.
                editors
                    .entry(index)
                    .and_modify(|url| *url = "/library/follows".to_owned())
                    .or_insert_with(|| poster.editor());
                represented = true;
            }
        }
        if represented {
            by_root.insert(root, poster);
        } else {
            standalone.push(poster.card());
        }
    }
    Ok(Follows {
        editors,
        by_root,
        standalone,
    })
}

impl Poster {
    fn editor(&self) -> String {
        let f = &self.follow;
        if f.revision > 0 {
            format!(
                "/library/groups/{}/preview?future=1&return_to=%2F",
                f.anilist_id
            )
        } else {
            format!("/library/follows#follow-{}", f.id)
        }
    }

    fn card(self) -> FranchiseCard {
        let edit_follow = Some(self.editor());
        let f = self.follow;
        // The exact ID anchors discovery. Searching the provider title also
        // finds later seasons beyond the first set of relation edges.
        let title = self.titles.lines().next().unwrap_or(&f.title);
        let query = title.split_once(": ").map_or(title, |(base, _)| base);
        let mut progress = availability::aggregate(std::iter::empty());
        progress.following = true;
        let formats = [
            (f.tv, "TV & online"),
            (f.movies, "Movies"),
            (f.ovas, "OVAs"),
            (f.alternatives, "Alternatives"),
        ]
        .into_iter()
        .filter_map(|(enabled, label)| enabled.then_some(label))
        .collect::<Vec<_>>()
        .join(" · ");
        FranchiseCard {
            path: format!(
                "/discover?source=al&q={}&franchise_id={}",
                urlencoding::encode(query),
                f.anilist_id
            ),
            edit_follow,
            future_only: f.baseline_count > 0,
            search_titles: format!("{}\n{}", f.title, self.titles),
            alternate_titles: super::super::summary::display_aliases(&f.title, &self.titles),
            title: f.title,
            cover_url: self.cover_url,
            provider_rating: self.rating,
            progress,
            formats,
            added_date: availability::added_label(&f.started_on),
            added_at: f.started_on,
            ..Default::default()
        }
    }
}
