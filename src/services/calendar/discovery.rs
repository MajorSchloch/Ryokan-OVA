//! The background job owns the announcements snapshot. Browsing a dated
//! window fills a separate cache, shared by every filter on that window.
use crate::{
    models::{config, metadata_cache, series::parse_alternate_titles},
    services::{
        anilist::{
            RelatedEntry, detail_rating,
            discovery::{self, Catalogue, Premiere},
            valid_rating,
        },
        library_link::pick_title,
    },
};
use chrono::{Datelike, NaiveDate};
use sqlx::SqlitePool;
use std::{collections::HashMap, time::Duration};
use tokio::time::timeout;

const PERIOD: Duration = Duration::from_secs(12 * 3600);
const RETRY: Duration = Duration::from_secs(15 * 60);
const HISTORY_LIMIT: i64 = 48;
const HISTORY_TIMEOUT: Duration = Duration::from_secs(15);
static HISTORY_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Default)]
pub(crate) struct Snapshot {
    pub entries: Vec<Premiere>,
    pub refreshed_at: Option<i64>,
    pub failed: bool,
    pub truncated: bool,
}

pub(crate) async fn read(db: &SqlitePool) -> Result<Snapshot, String> {
    let row = sqlx::query_as::<_, (Option<String>, Option<i64>, bool)>(
        "SELECT entries,refreshed_at,failed FROM premiere_discovery WHERE id=1",
    )
    .fetch_optional(db)
    .await
    .map_err(|e| e.to_string())?;
    let Some((entries, refreshed_at, failed)) = row else {
        return Ok(Snapshot::default());
    };
    Ok(Snapshot {
        entries: entries
            .map(|s| serde_json::from_str(&s))
            .transpose()
            .map_err(|e| e.to_string())?
            .unwrap_or_default(),
        refreshed_at,
        failed,
        truncated: false,
    })
}

async fn cached_history(
    db: &SqlitePool,
    start: NaiveDate,
    end: NaiveDate,
) -> Result<(Snapshot, bool), String> {
    let row = sqlx::query_as::<_, (Option<String>, Option<i64>, bool, bool, bool)>(
        "SELECT entries,refreshed_at,failed,truncated,
            attempted_at > unixepoch() - CASE WHEN failed THEN ? ELSE ? END
         FROM premiere_history WHERE start_date=? AND end_date=?",
    )
    .bind(RETRY.as_secs() as i64)
    .bind(PERIOD.as_secs() as i64)
    .bind(start.to_string())
    .bind(end.to_string())
    .fetch_optional(db)
    .await
    .map_err(|e| e.to_string())?;
    let Some((entries, refreshed_at, failed, truncated, fresh)) = row else {
        return Ok((Snapshot::default(), false));
    };
    let snapshot = Snapshot {
        entries: serde_json::from_str(entries.as_deref().unwrap_or("[]"))
            .map_err(|e| e.to_string())?,
        refreshed_at,
        failed,
        truncated,
    };
    Ok((snapshot, fresh))
}

async fn save_history(
    db: &SqlitePool,
    start: NaiveDate,
    end: NaiveDate,
    catalogue: Option<&Catalogue>,
) -> Result<(), sqlx::Error> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    if let Some(catalogue) = catalogue {
        let entries =
            serde_json::to_string(&catalogue.entries).map_err(|e| sqlx::Error::Encode(e.into()))?;
        sqlx::query(
            "INSERT INTO premiere_history(start_date,end_date,entries,refreshed_at,attempted_at,truncated)
             VALUES(?,?,?,unixepoch(),unixepoch(),?)
             ON CONFLICT(start_date,end_date) DO UPDATE SET entries=excluded.entries,
                refreshed_at=excluded.refreshed_at,attempted_at=excluded.attempted_at,
                failed=0,truncated=excluded.truncated",
        )
        .bind(start.to_string())
        .bind(end.to_string())
        .bind(&entries)
        .bind(catalogue.truncated)
        .execute(&mut *tx)
        .await?;
        // Make split MAL identities visible even after this window is evicted.
        sqlx::query(
            "INSERT INTO discovery_media_ids(anilist_id,mal_id)
             SELECT value ->> '$.entry.id', value ->> '$.entry.id_mal' FROM json_each(?)
             WHERE value ->> '$.entry.id'>0 AND value ->> '$.entry.id_mal'>0
             ON CONFLICT(anilist_id) DO UPDATE SET mal_id=excluded.mal_id",
        )
        .bind(entries)
        .execute(&mut *tx)
        .await?;
    } else {
        sqlx::query(
            "INSERT INTO premiere_history(start_date,end_date,attempted_at,failed)
             VALUES(?,?,unixepoch(),1) ON CONFLICT(start_date,end_date)
             DO UPDATE SET attempted_at=excluded.attempted_at,failed=1",
        )
        .bind(start.to_string())
        .bind(end.to_string())
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "DELETE FROM premiere_history WHERE rowid IN (
            SELECT rowid FROM premiere_history ORDER BY attempted_at DESC,rowid DESC LIMIT -1 OFFSET ?
        )",
    )
    .bind(HISTORY_LIMIT)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// Inclusive dates. An empty successful page is distinct from a missing
/// snapshot, and a failed page never publishes the preceding pages.
pub(crate) async fn history(
    db: &SqlitePool,
    start: NaiveDate,
    end: NaiveDate,
) -> Result<Snapshot, String> {
    if start.year() < 1 || end.year() > 9999 || !(0..31).contains(&(end - start).num_days()) {
        return Err("Invalid premiere date range".into());
    }
    let (mut snapshot, fresh) = cached_history(db, start, end).await?;
    if !fresh {
        // Serialize only misses. Two tabs reaching the same window spend one
        // pagination budget, and no database lock is held during the request.
        if let Ok(_guard) = timeout(HISTORY_TIMEOUT, HISTORY_LOCK.lock()).await {
            let (latest, fresh) = cached_history(db, start, end).await?;
            snapshot = latest;
            if !fresh {
                let result = timeout(HISTORY_TIMEOUT, discovery::fetch_dated(start, end))
                    .await
                    .unwrap_or_else(|_| Err("AniList premiere request timed out".into()));
                if let Err(error) = &result {
                    tracing::warn!(%error, %start, %end, "Could not load dated anime premieres");
                }
                save_history(db, start, end, result.as_ref().ok())
                    .await
                    .map_err(|e| e.to_string())?;
                snapshot = cached_history(db, start, end).await?.0;
            }
        } else {
            snapshot.failed = true;
        }
    }
    if snapshot.failed && snapshot.refreshed_at.is_none() {
        // An older announcement snapshot may still contain dates in this
        // window. It cannot establish that the window is empty or complete.
        let mut fallback = read(db).await?;
        fallback.entries.retain(|p| p.in_range(start, end));
        if !fallback.entries.is_empty() {
            fallback.failed = true;
            fallback.truncated = true;
            return Ok(fallback);
        }
    }
    Ok(snapshot)
}

#[derive(Default)]
pub(crate) struct PageContext {
    pub rating: Option<i32>,
    pub aliases: Vec<String>,
    pub genres: Vec<String>,
    pub franchise: Option<FranchiseLink>,
    has_exact_detail: bool,
    english_label: Option<String>,
}

/// A label for browsing only. Never feed an inferred name back into metadata,
/// aliases, setup, source matching or file names.
pub(crate) fn premiere_title<'a>(
    item: &'a Premiere,
    lang: &str,
    context: Option<&'a PageContext>,
) -> &'a str {
    let entry = &item.entry;
    let english = if entry.title_english.trim().is_empty() && lang == "english" {
        context
            .and_then(|c| c.english_label.as_deref())
            .unwrap_or_default()
    } else {
        &entry.title_english
    };
    pick_title(lang, english, &entry.title_romaji, &entry.title_native)
}

fn sequel_label(id: i64, format: &str, romaji: &str, relations: &[RelatedEntry]) -> Option<String> {
    if format != "TV" || id <= 0 {
        return None;
    }
    let mut parents = relations.iter().filter(|r| {
        r.media_type == "ANIME"
            && matches!(
                r.relation_type.as_str(),
                "PREQUEL" | "PARENT" | "PARENT_STORY" | "FULL_STORY"
            )
    });
    let previous = parents.next()?;
    let english = previous.title_english.trim();
    let original = previous.title_romaji.trim();
    if parents.next().is_some()
        || previous.relation_type != "PREQUEL"
        || previous.id <= 0
        || previous.id == id
        || previous.format != "TV"
        || english.is_empty()
        || original.is_empty()
    {
        return None;
    }
    // Require a literal shared title and a season marker on the release.
    // The position in a relation graph does not imply a season number.
    if let Some(suffix) = romaji
        .strip_prefix(original)
        .and_then(|s| s.strip_prefix(' '))
    {
        let n = match suffix {
            "2nd Season" | "Season 2" => 2,
            "3rd Season" | "Season 3" => 3,
            s => (4..=20).find(|n| s == format!("{n}th Season") || s == format!("Season {n}"))?,
        };
        return Some(format!("{english} · Season {n}"));
    }
    // Keep an explicit edition mark verbatim only when the predecessor
    // uses the same mark in both languages and both Romaji stems agree.
    let (base, old) = original.rsplit_once(' ')?;
    let (translated, mark) = english.rsplit_once(' ')?;
    let (stem, new) = romaji.rsplit_once(' ')?;
    let edition =
        |s: &str| (1..=4).contains(&s.chars().count()) && s.chars().all(char::is_uppercase);
    (base == stem && old == mark && old != new && edition(old) && edition(new))
        .then(|| format!("{translated} · {new}"))
}

#[derive(Clone)]
pub(crate) struct FranchiseLink {
    pub title: String,
    pub href: String,
    pub label: &'static str,
}

pub(crate) fn reference_link(
    id: i64,
    relations: &[RelatedEntry],
    lang: &str,
) -> Option<FranchiseLink> {
    let rank = |relation: &RelatedEntry| match relation.relation_type.as_str() {
        "PARENT" | "PARENT_STORY" => 0,
        "FULL_STORY" => 1,
        "PREQUEL" => 2,
        _ => 3,
    };
    let mut relations = relations
        .iter()
        .filter(|rel| rel.id > 0 && rel.id != id && rel.media_type == "ANIME" && rank(rel) < 3);
    let best_rank = relations.clone().map(rank).min()?;
    let best = relations.find(|relation| rank(relation) == best_rank)?;
    if relations.any(|relation| rank(relation) == best_rank && relation.id != best.id) {
        return None;
    }
    let title = pick_title(
        lang,
        &best.title_english,
        &best.title_romaji,
        &best.title_native,
    );
    let label = match best_rank {
        0 => "Part of",
        1 => "Summary of",
        _ => "Sequel to",
    };
    (!title.trim().is_empty()).then(|| FranchiseLink {
        title: title.to_owned(),
        href: format!("/discover?franchise_id={id}"),
        label,
    })
}

async fn contexts(
    db: &SqlitePool,
    ids: &[i64],
    lang: &str,
) -> Result<HashMap<i64, PageContext>, sqlx::Error> {
    let mut data = HashMap::new();
    if ids.is_empty() {
        return Ok(data);
    }
    for (id, detail) in metadata_cache::exact_cached_details(db, ids).await? {
        let rating = detail_rating(&detail);
        let franchise = reference_link(id, &detail.relations, lang);
        let english_label = if detail.title_english.trim().is_empty() {
            sequel_label(id, &detail.format, &detail.title_romaji, &detail.relations)
        } else {
            Some(detail.title_english.clone())
        };
        let aliases = [
            detail.title_english,
            detail.title_romaji,
            detail.title_native,
        ]
        .into_iter()
        .chain(detail.synonyms)
        .filter(|name| !name.is_empty())
        .collect();
        data.insert(
            id,
            PageContext {
                rating,
                aliases,
                genres: detail.genres,
                franchise,
                has_exact_detail: true,
                english_label,
            },
        );
    }
    let requested = serde_json::json!(ids).to_string();
    let manual_aliases: Vec<(i64, String)> = sqlx::query_as(
        "SELECT s.anilist_id,s.alternate_titles FROM json_each(?) i
         JOIN series s ON s.anilist_id=i.value WHERE s.alternate_titles<>''",
    )
    .bind(&requested)
    .fetch_all(db)
    .await?;
    for (id, raw) in manual_aliases {
        data.entry(id)
            .or_default()
            .aliases
            .extend(parse_alternate_titles(&raw));
    }
    let franchises: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT m.provider_id, f.folder, f.page_id
         FROM json_each(?) AS ids JOIN library_franchise_members m ON m.provider_id=ids.value
         JOIN library_franchises f ON f.folder=m.folder WHERE f.page_id IS NOT NULL AND f.page_id<>''",
    )
    .bind(&requested)
    .fetch_all(db)
    .await?;
    for (id, title, page_id) in franchises {
        data.entry(id).or_default().franchise = Some(FranchiseLink {
            title,
            href: format!("/franchises/{page_id}"),
            label: "Franchise",
        });
    }
    Ok(data)
}

pub(crate) async fn page_context(
    db: &SqlitePool,
    ids: &[i64],
) -> Result<HashMap<i64, PageContext>, sqlx::Error> {
    let lang = config::get_naming_prefs(db).await.title_language;
    contexts(db, ids, &lang).await
}

pub(crate) async fn premiere_contexts(
    db: &SqlitePool,
    items: &[Premiere],
) -> Result<HashMap<i64, PageContext>, sqlx::Error> {
    let lang = config::get_naming_prefs(db).await.title_language;
    let ids: Vec<_> = items.iter().map(|item| item.entry.id).collect();
    let mut data = contexts(db, &ids, &lang).await?;
    for item in items {
        let id = item.entry.id;
        let context = data.entry(id).or_default();
        context.rating = context.rating.or(valid_rating(item.entry.average_score));
        if context.genres.is_empty() {
            context.genres.clone_from(&item.genres);
        }
        if !context.has_exact_detail && item.entry.title_english.trim().is_empty() {
            context.english_label = sequel_label(
                id,
                &item.entry.format,
                &item.entry.title_romaji,
                item.relations.as_deref().unwrap_or_default(),
            );
        }
        if context.franchise.is_none() && !context.has_exact_detail {
            context.franchise = item
                .relations
                .as_deref()
                .and_then(|relations| reference_link(id, relations, &lang));
        }
    }
    Ok(data)
}

pub async fn refresh(db: &SqlitePool) -> Result<(), String> {
    match discovery::fetch().await {
        Ok(items) => {
            let json = serde_json::to_string(&items).map_err(|e| e.to_string())?;
            let mut tx = db
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(|e| e.to_string())?;
            // Save identities from the outgoing snapshot, including snapshots
            // published before this table existed. Older tabs can still post them.
            sqlx::query("INSERT INTO discovery_media_ids(anilist_id, mal_id)
                SELECT item.value ->> '$.entry.id', item.value ->> '$.entry.id_mal'
                FROM premiere_discovery, json_each(CASE WHEN json_valid(entries) THEN entries END) item
                WHERE item.type='object' AND item.value ->> '$.entry.id'>0 AND item.value ->> '$.entry.id_mal'>0
                ON CONFLICT(anilist_id) DO UPDATE SET mal_id=excluded.mal_id")
                .execute(&mut *tx).await.map_err(|e| e.to_string())?;
            sqlx::query("INSERT INTO premiere_discovery(id,entries,refreshed_at,failed) VALUES(1,?,unixepoch(),0)
                ON CONFLICT(id) DO UPDATE SET entries=excluded.entries,refreshed_at=excluded.refreshed_at,failed=0")
                .bind(json).execute(&mut *tx).await.map_err(|e| e.to_string())?;
            tx.commit().await.map_err(|e| e.to_string())?;
            Ok(())
        }
        Err(err) => {
            sqlx::query(
                "INSERT INTO premiere_discovery(id,failed) VALUES(1,1)
                ON CONFLICT(id) DO UPDATE SET failed=1",
            )
            .execute(db)
            .await
            .map_err(|e| e.to_string())?;
            Err(err)
        }
    }
}

pub async fn run(db: &SqlitePool) {
    // Keep a fresh snapshot across restarts without spending more API calls.
    if let Ok(snapshot) = read(db).await
        && !snapshot.failed
        && snapshot.entries.iter().all(|item| item.relations.is_some())
        && let Some(at) = snapshot.refreshed_at
    {
        let age = chrono::Utc::now().timestamp().saturating_sub(at).max(0) as u64;
        tokio::time::sleep(PERIOD.saturating_sub(Duration::from_secs(age))).await;
    }
    while !crate::services::shutdown::stopping() {
        let delay = match refresh(db).await {
            Ok(()) => PERIOD,
            Err(err) => {
                tracing::warn!(%err, "Upcoming anime refresh failed");
                RETRY
            }
        };
        tokio::time::sleep(delay).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::in_memory_pool;

    fn premiere(id: i64, date: &str) -> Premiere {
        serde_json::from_value(serde_json::json!({
            "entry": {
                "id": id, "id_mal": 200, "title_romaji": "Title", "title_english": "",
                "title_native": "", "cover_url": "", "format": "TV", "status": "FINISHED",
                "status_display": "Finished", "source": "anilist", "average_score": 87
            },
            "date": date, "season": "WINTER"
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn dated_premieres_keep_the_last_success_and_retry_failures_sooner() {
        let db = in_memory_pool().await;
        let start = NaiveDate::from_ymd_opt(2024, 12, 31).unwrap();
        let end = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();
        let catalogue = Catalogue {
            entries: vec![premiere(1, "2024-12-31"), premiere(2, "2025-01-01")],
            truncated: true,
        };
        save_history(&db, start, end, Some(&catalogue))
            .await
            .unwrap();
        assert!(read(&db).await.unwrap().refreshed_at.is_none());
        let identities: Vec<i64> = sqlx::query_scalar(
            "SELECT anilist_id FROM discovery_media_ids WHERE mal_id=200 ORDER BY anilist_id",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(identities, [1, 2]);

        sqlx::query("UPDATE premiere_history SET attempted_at=unixepoch()-3600,refreshed_at=42")
            .execute(&db)
            .await
            .unwrap();
        let (saved, fresh) = cached_history(&db, start, end).await.unwrap();
        assert!(fresh && !saved.failed && saved.truncated);
        save_history(&db, start, end, None).await.unwrap();
        let stale = history(&db, start, end).await.unwrap();
        assert!(stale.failed && stale.truncated);
        assert_eq!(stale.refreshed_at, Some(42));
        assert_eq!(stale.entries.len(), 2);
        assert_eq!(stale.entries[0].entry.average_score, Some(87));
        sqlx::query("UPDATE premiere_history SET attempted_at=unixepoch()-3600")
            .execute(&db)
            .await
            .unwrap();
        assert!(!cached_history(&db, start, end).await.unwrap().1);
        let empty = Catalogue {
            entries: Vec::new(),
            truncated: false,
        };
        save_history(&db, start, end, Some(&empty)).await.unwrap();
        let current = history(&db, start, end).await.unwrap();
        assert!(!current.failed && !current.truncated);
        assert!(current.refreshed_at.is_some() && current.entries.is_empty());
    }

    #[tokio::test]
    async fn dated_premieres_distinguish_unavailable_windows_from_partial_announcements() {
        let db = in_memory_pool().await;
        let date = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();
        save_history(&db, date, date, None).await.unwrap();
        let missing = history(&db, date, date).await.unwrap();
        assert!(missing.failed && missing.refreshed_at.is_none());
        sqlx::query("INSERT INTO premiere_discovery(id,entries,refreshed_at) VALUES(1,?,42)")
            .bind(
                serde_json::to_string(&[
                    premiere(1, "2024-12-31"),
                    premiere(2, "2025-01-01"),
                    premiere(3, "2025-01"),
                ])
                .unwrap(),
            )
            .execute(&db)
            .await
            .unwrap();
        let partial = history(&db, date, date).await.unwrap();
        assert!(partial.failed && partial.truncated);
        assert_eq!(partial.refreshed_at, Some(42));
        assert_eq!(partial.entries.len(), 1);
        assert_eq!(partial.entries[0].entry.id, 2);
        assert_eq!(read(&db).await.unwrap().entries.len(), 3);
    }
}
