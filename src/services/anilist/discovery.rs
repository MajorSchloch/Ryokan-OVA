//! Bounded catalogues of announcements and dated premieres. Media gives one
//! premiere per entry, even for releases with no episode schedule.
use super::{
    AnimeEntry, HTTP_CLIENT, RelatedEntry, anilist_cooldown_active, anilist_post,
    classify_anilist_failure, cooldown_from_headers, extract_graphql_error, parse_genres,
    parse_media_relations, parse_search_entry, premiere_date,
    rate_limit::{ANILIST_COOLDOWN_DEFAULT, AniListFailureKind},
    record_rate_limit_headers, set_cooldown_until_now_plus, throttle_before_anilist_request,
};
use crate::services::http_body::CappedBody;
use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Debug, Serialize, Deserialize)]
pub struct Premiere {
    pub entry: AnimeEntry,
    pub date: Option<String>,
    pub season: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub genres: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relations: Option<Vec<RelatedEntry>>,
}

impl Premiere {
    pub(crate) fn in_range(&self, start: NaiveDate, end: NaiveDate) -> bool {
        self.date
            .as_deref()
            .and_then(|s| s.parse::<NaiveDate>().ok())
            .is_some_and(|date| (start..=end).contains(&date))
    }
}

pub(crate) struct Catalogue {
    pub entries: Vec<Premiere>,
    pub truncated: bool,
}

const PAGES: usize = 4;
const PAGE_SIZE: usize = 50;
const QUERY: &str = "query UpcomingAnime($page:Int!, $perPage:Int!) {
    Page(page:$page,perPage:$perPage) {
        pageInfo { hasNextPage }
        media(type:ANIME,status:NOT_YET_RELEASED,sort:[POPULARITY_DESC,ID]) { ...Premiere }
    }
}";
const DATED_QUERY: &str = "query AnimePremieres($page:Int!, $perPage:Int!, $after:FuzzyDateInt!, $before:FuzzyDateInt!) {
    Page(page:$page,perPage:$perPage) {
        pageInfo { hasNextPage }
        media(type:ANIME,startDate_greater:$after,startDate_lesser:$before,sort:[POPULARITY_DESC,ID]) { ...Premiere }
    }
}";
const FIELDS: &str = "fragment Premiere on Media {
    id idMal title { english romaji native } format status episodes coverImage { large }
    startDate { year month day } season seasonYear averageScore genres
    relations { edges {
        relationType(version: 2)
        node {
            id idMal type format status episodes seasonYear
            title { romaji english native } coverImage { large } startDate { year month day }
        }
    } }
}";

pub async fn fetch() -> Result<Vec<Premiere>, String> {
    Ok(fetch_pages(QUERY, json!({})).await?.entries)
}

fn date_number(date: NaiveDate) -> i32 {
    date.year() * 10_000 + date.month() as i32 * 100 + date.day() as i32
}

pub(crate) async fn fetch_dated(start: NaiveDate, end: NaiveDate) -> Result<Catalogue, String> {
    // Both provider bounds are exclusive. Validate again locally since a
    // FuzzyDateInt can also denote a whole month or year.
    let variables = json!({
        "after": date_number(start.pred_opt().ok_or("Invalid premiere start date")?),
        "before": date_number(end.succ_opt().ok_or("Invalid premiere end date")?),
    });
    let mut catalogue = fetch_pages(DATED_QUERY, variables).await?;
    catalogue.entries.retain(|p| p.in_range(start, end));
    Ok(catalogue)
}

async fn fetch_pages(query: &str, mut variables: Value) -> Result<Catalogue, String> {
    let query = format!("{query}\n{FIELDS}");
    variables["perPage"] = json!(PAGE_SIZE);
    let mut entries = BTreeMap::new();
    let mut truncated = false;
    for page in 1..=PAGES {
        if anilist_cooldown_active() {
            return Err("AniList rate-limit cooldown active".into());
        }
        throttle_before_anilist_request().await;
        variables["page"] = json!(page);
        let response = anilist_post(&HTTP_CLIENT)
            .json(&json!({"query":query,"variables":variables}))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = response.status();
        let headers = response.headers().clone();
        record_rate_limit_headers(&headers);
        let text = response.text_capped().await.map_err(|e| e.to_string())?;
        let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if !status.is_success() || extract_graphql_error(&body).is_some() {
            let (kind, message) = classify_anilist_failure(status, &text);
            if kind == AniListFailureKind::RateLimited || status.is_server_error() {
                set_cooldown_until_now_plus(cooldown_from_headers(
                    &headers,
                    ANILIST_COOLDOWN_DEFAULT,
                ));
            }
            return Err(message);
        }
        let data = &body["data"]["Page"];
        let more = data["pageInfo"]["hasNextPage"]
            .as_bool()
            .ok_or("Missing AniList page information")?;
        let media = data["media"]
            .as_array()
            .ok_or("Missing AniList media list")?;
        truncated |= (more && page == PAGES) || media.len() > PAGE_SIZE;
        for node in media.iter().take(PAGE_SIZE) {
            let entry = parse_search_entry(node).ok_or("Missing AniList entry ID")?;
            entries.insert(
                entry.id,
                Premiere {
                    entry,
                    date: premiere_date(&node["startDate"]),
                    season: node["season"].as_str().unwrap_or_default().into(),
                    genres: parse_genres(node),
                    relations: Some(parse_media_relations(node)),
                },
            );
        }
        if !more {
            break;
        }
    }
    Ok(Catalogue {
        entries: entries.into_values().collect(),
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dated_premieres_require_an_exact_day_inside_the_window() {
        let start = NaiveDate::from_ymd_opt(2024, 2, 29).unwrap();
        let end = NaiveDate::from_ymd_opt(2024, 3, 1).unwrap();
        let mut premiere = Premiere {
            entry: parse_search_entry(&json!({"id": 13, "status": "FINISHED"})).unwrap(),
            date: None,
            season: String::new(),
            genres: Vec::new(),
            relations: None,
        };
        assert!(!premiere.in_range(start, end));
        for date in ["2024", "2024-02", "2024-02-28", "2024-02-30", "2024-03-02"] {
            premiere.date = Some(date.to_string());
            assert!(!premiere.in_range(start, end), "{date}");
        }
        for date in [start, end] {
            premiere.date = Some(date.to_string());
            assert!(premiere.in_range(start, end), "{date}");
        }
    }

    #[test]
    fn premiere_genres_are_optional_in_saved_snapshots() {
        let node = json!({"id": 7, "genres": ["Comedy", null, " Mystery ", "  "]});
        let old_snapshot = json!({
            "entry": parse_search_entry(&node).unwrap(),
            "date": "2027-01-02",
            "season": "WINTER"
        });
        let mut premiere: Premiere = serde_json::from_value(old_snapshot).unwrap();
        assert!(premiere.genres.is_empty());
        assert!(
            serde_json::to_value(&premiere)
                .unwrap()
                .get("genres")
                .is_none()
        );

        premiere.genres = parse_genres(&node);
        let saved = serde_json::to_string(&premiere).unwrap();
        let restored: Premiere = serde_json::from_str(&saved).unwrap();
        assert_eq!(restored.genres, ["Comedy", "Mystery"]);
    }
}
