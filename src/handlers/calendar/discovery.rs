//! The default view uses the saved upcoming list. Explicit dates select a
//! four-week premiere window. All filtering and library checks stay local.
use super::navigation::{Parameter, in_bounds, valid_date};
use crate::{
    models::{config, series},
    services::{
        anilist::{discovery::Premiere, valid_rating},
        calendar::discovery,
    },
};
use askama::Template;
use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::Html,
};
use chrono::{Duration, NaiveDate, Utc};
use sqlx::SqlitePool;
use std::collections::BTreeMap;

const FORMATS: [&str; 7] = ["TV", "TV_SHORT", "MOVIE", "OVA", "ONA", "SPECIAL", "MUSIC"];
const WINDOW: Duration = Duration::weeks(4);

struct Filters {
    formats: Vec<&'static str>,
    library: &'static str,
    search: String,
    min_rating: Option<i32>,
}

impl Filters {
    fn parse(query: &[(String, String)]) -> Self {
        let value = |key| {
            query
                .iter()
                .find(|(k, _)| k == key)
                .map_or("", |(_, v)| v.as_str())
        };
        Self {
            formats: FORMATS
                .into_iter()
                .filter(|f| query.iter().any(|(k, v)| k == "format" && v == f))
                .collect(),
            library: match value("library") {
                "tracked" => "tracked",
                "outside" => "outside",
                "" if value("hide_tracked") == "true" => "outside",
                _ => "all",
            },
            search: value("search").trim().chars().take(128).collect(),
            min_rating: valid_rating(value("min_rating").parse().ok()),
        }
    }

    fn parameters(&self) -> Vec<Parameter> {
        let mut params = Vec::new();
        let mut add = |name: &str, value: &str| {
            params.push(Parameter {
                name: name.into(),
                value: value.into(),
            })
        };
        if !self.search.is_empty() {
            add("search", &self.search);
        }
        for format in &self.formats {
            add("format", format);
        }
        if self.library != "all" {
            add("library", self.library);
        }
        if let Some(min) = self.min_rating {
            add("min_rating", &min.to_string());
        }
        params
    }
}

struct Navigation {
    start: NaiveDate,
    end: Option<NaiveDate>,
    previous: Option<String>,
    today: String,
    next: Option<String>,
    upcoming: String,
    reset: String,
    parameters: Vec<Parameter>,
    invalid_date: bool,
}

impl Navigation {
    fn new(date: Option<&str>, filters: &Filters, today: NaiveDate) -> Self {
        let parsed = date.and_then(valid_date);
        let start = parsed.unwrap_or(today);
        let parameters = filters.parameters();
        let path = |anchor: Option<NaiveDate>, fields: &[Parameter]| {
            let mut query = Vec::new();
            if let Some(day) = anchor {
                query.push(format!("date={day}"));
            }
            for param in fields {
                query.push(format!(
                    "{}={}",
                    param.name,
                    urlencoding::encode(&param.value)
                ));
            }
            let mut url = "/calendar/upcoming".to_owned();
            if !query.is_empty() {
                url.push('?');
                url.push_str(&query.join("&"));
            }
            url
        };
        let dated = |day| in_bounds(day).map(|d| path(Some(d), &parameters));
        Self {
            start,
            end: parsed.map(|day| day + WINDOW - Duration::days(1)),
            previous: dated(start - WINDOW),
            today: path(parsed.map(|_| today), &parameters),
            // From All upcoming the first forward window starts today.
            next: dated(if parsed.is_some() {
                start + WINDOW
            } else {
                today
            }),
            upcoming: path(None, &parameters),
            reset: path(parsed, &[]),
            parameters,
            invalid_date: date.is_some() && parsed.is_none(),
        }
    }
}

struct Card {
    original: Option<String>,
    id: i64,
    title: String,
    format: String,
    cover: String,
    date: String,
    library_id: Option<i64>,
    rating: Option<i32>,
    franchise: Option<discovery::FranchiseLink>,
}

struct Day {
    date: NaiveDate,
    cards: Vec<Card>,
}

#[derive(Template)]
#[template(path = "calendar_discovery.html")]
struct DiscoveryPage {
    page: &'static str,
    title_language: String,
    days: Vec<Day>,
    announced: Vec<Card>,
    filters: Filters,
    navigation: Navigation,
    refreshed: Option<String>,
    failed: bool,
    truncated: bool,
}

fn announced_date(item: &Premiere) -> String {
    let date = item.date.as_deref().unwrap_or_default();
    if date.len() == 7 {
        // No day is known. The YYYY-MM value is itself a complete label.
        return date.to_owned();
    }
    let year = date.parse::<i32>().ok().or(item.entry.season_year);
    let season = match item.season.as_str() {
        "WINTER" => "Winter",
        "SPRING" => "Spring",
        "SUMMER" => "Summer",
        "FALL" => "Fall",
        _ => "",
    };
    match year {
        Some(y) if !season.is_empty() && item.entry.season_year.is_none_or(|sy| sy == y) => {
            format!("{season} {y}")
        }
        Some(y) => y.to_string(),
        None => "Date TBA".into(),
    }
}

async fn load(db: &SqlitePool, query: &[(String, String)]) -> Result<DiscoveryPage, String> {
    let filters = Filters::parse(query);
    let date = query
        .iter()
        .find(|(k, _)| k == "date")
        .map(|(_, v)| v.as_str());
    let navigation = Navigation::new(date, &filters, Utc::now().date_naive());
    let snapshot = if let Some(end) = navigation.end {
        discovery::history(db, navigation.start, end)
            .await
            .unwrap_or_else(|err| {
                tracing::warn!(%err, "Cannot load dated premieres");
                discovery::Snapshot::default()
            })
    } else {
        discovery::read(db).await?
    };
    let context = discovery::premiere_contexts(db, &snapshot.entries)
        .await
        .unwrap_or_default();
    let needle = filters.search.to_lowercase();
    let lang = config::get_naming_prefs(db).await.title_language;
    let tracked = series::library_ids_by_anilist(db)
        .await
        .map_err(|e| e.to_string())?;
    let mut dated = BTreeMap::<NaiveDate, Vec<Card>>::new();
    let mut announced = Vec::new();
    for item in snapshot.entries {
        let entry = &item.entry;
        let exact = item.date.as_ref().and_then(|s| s.parse::<NaiveDate>().ok());
        if exact.is_some_and(|d| d < navigation.start)
            || navigation
                .end
                .is_some_and(|end| exact.is_none_or(|d| d > end))
        {
            continue;
        }
        let id = tracked.get(&entry.id).copied();
        let info = context.get(&entry.id);
        let rating = info
            .and_then(|info| info.rating)
            .or_else(|| valid_rating(entry.average_score));
        if (filters.library == "outside" && id.is_some())
            || (filters.library == "tracked" && id.is_none())
            || (!filters.formats.is_empty() && !filters.formats.contains(&entry.format.as_str()))
            || filters
                .min_rating
                .is_some_and(|min| rating.is_none_or(|score| score < min))
        {
            continue;
        }
        let title = discovery::premiere_title(&item, &lang, info);
        if !needle.is_empty()
            && !title.to_lowercase().contains(&needle)
            && ![
                &entry.title_english,
                &entry.title_romaji,
                &entry.title_native,
            ]
            .into_iter()
            .chain(info.into_iter().flat_map(|info| &info.aliases))
            .chain(
                info.and_then(|info| info.franchise.as_ref())
                    .map(|link| &link.title),
            )
            .any(|name| name.to_lowercase().contains(&needle))
        {
            continue;
        }
        let card = Card {
            original: (lang == "english"
                && entry.title_english.trim().is_empty()
                && !entry.title_romaji.is_empty()
                && title != entry.title_romaji)
                .then(|| entry.title_romaji.clone()),
            title: title.to_owned(),
            id: entry.id,
            format: entry.format.replace('_', " "),
            cover: entry.cover_url.clone(),
            date: if exact.is_none() {
                announced_date(&item)
            } else {
                String::new()
            },
            library_id: id,
            rating,
            franchise: info
                .and_then(|info| info.franchise.as_ref())
                .filter(|link| link.title.trim().to_lowercase() != title.trim().to_lowercase())
                .cloned(),
        };
        match exact {
            Some(date) => dated.entry(date).or_default().push(card),
            None => announced.push(card),
        }
    }
    let days = dated
        .into_iter()
        .map(|(date, mut cards)| {
            cards.sort_by_cached_key(|c| c.title.to_lowercase());
            Day { date, cards }
        })
        .collect();
    announced.sort_by_cached_key(|c| c.title.to_lowercase());
    Ok(DiscoveryPage {
        page: "calendar",
        title_language: lang,
        days,
        announced,
        navigation,
        filters,
        refreshed: snapshot
            .refreshed_at
            .and_then(|at| chrono::DateTime::from_timestamp(at, 0))
            .map(|d| d.format("%Y-%m-%d %H:%M UTC").to_string()),
        failed: snapshot.failed,
        truncated: snapshot.truncated,
    })
}

pub async fn page(
    State(db): State<SqlitePool>,
    Query(query): Query<Vec<(String, String)>>,
) -> Result<Html<String>, StatusCode> {
    let view = load(&db, &query).await.map_err(|err| {
        tracing::error!(%err, "Cannot load upcoming anime");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    view.render()
        .map(Html)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previous_includes_yesterday_and_dated_steps_are_reversible() {
        let filters = Filters::parse(&[]);
        for (now, previous, yesterday) in [
            ("2026-01-01", "2025-12-04", "2025-12-31"),
            ("2024-03-01", "2024-02-02", "2024-02-29"),
            ("2025-03-31", "2025-03-03", "2025-03-30"),
        ] {
            let today = now.parse().unwrap();
            let default = Navigation::new(None, &filters, today);
            assert!(default.end.is_none());
            let earlier = Navigation::new(Some(previous), &filters, today);
            assert_eq!(default.previous.as_ref(), Some(&earlier.reset));
            assert_eq!(earlier.end.unwrap().to_string(), yesterday);
            assert_eq!(earlier.next.as_ref(), default.next.as_ref());
            assert_eq!(earlier.next.as_ref(), Some(&earlier.today));
            let current = Navigation::new(Some(now), &filters, today);
            assert_eq!(current.previous, default.previous);
            let next = current.next.unwrap();
            let next_date = next.split_once("date=").unwrap().1;
            let following = Navigation::new(Some(next_date), &filters, today);
            assert_eq!(current.end.unwrap().succ_opt(), Some(following.start));
            assert_eq!(following.previous.as_ref(), Some(&current.reset));
        }
    }

    #[test]
    fn invalid_premiere_dates_use_the_local_view_and_extreme_steps_are_disabled() {
        let filters = Filters::parse(&[]);
        let today = "2024-02-29".parse().unwrap();
        let nav = |date| Navigation::new(Some(date), &filters, today);
        for bad in ["2025-02-29", "1969-12-31", "2101-01-01", "x", ""] {
            let view = nav(bad);
            assert!(view.invalid_date);
            assert!(view.end.is_none());
            assert_eq!(view.start, today);
        }
        assert!(nav("1970-01-01").previous.is_none());
        assert!(nav("2100-12-31").next.is_none());
    }
}
