//! Recover context for entries made before the manifest recorded a reason.
//! Never change history or use this association to authorize a deletion.
use super::{RecycleEntry, RecycleKind};
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct History {
    pub reason: String,
    pub note: String,
    pub inferred: bool,
}

#[derive(sqlx::FromRow)]
struct Replacement {
    series_id: i64,
    action: String,
    detail: String,
    at: i64,
}

impl Replacement {
    fn previous_files(&self) -> Option<Vec<String>> {
        if self.action == "Replaced" {
            // Older manual imports store a debug list of paths at the end.
            let (prefix, files) = self.detail.split_once(" · Previous files: ")?;
            if !prefix.starts_with("Episodes ") {
                return None;
            }
            serde_json::from_str(files).ok()
        } else {
            #[derive(serde::Deserialize)]
            struct Import {
                previous_files: Vec<String>,
            }
            serde_json::from_str::<Import>(&self.detail)
                .ok()
                .map(|d| d.previous_files)
        }
    }
}

pub(super) async fn load(
    db: &sqlx::SqlitePool,
    entries: &[RecycleEntry],
) -> HashMap<String, History> {
    let ids: Vec<_> = entries.iter().map(|e| &e.entry_id).collect();
    let direct = sqlx::query_as::<_, (String, String, String)>(
        "SELECT recycle_entry_id,reason,note FROM library_activity
         WHERE recycle_entry_id IN (SELECT value FROM json_each(?))
         AND action IN ('Recycled','Deleted') ORDER BY id",
    )
    .bind(serde_json::json!(ids).to_string())
    .fetch_all(db)
    .await
    .unwrap_or_else(|error| {
        tracing::warn!(%error, "Could not read recycle reasons");
        Vec::new()
    });
    let mut result: HashMap<_, _> = direct
        .into_iter()
        .map(|(key, reason, note)| {
            (
                key,
                History {
                    reason,
                    note,
                    inferred: false,
                },
            )
        })
        .collect();
    let mut candidates = Vec::new();
    for entry in entries {
        let h = result.entry(entry.entry_id.clone()).or_default();
        if h.reason.trim().is_empty() {
            h.reason = entry.manifest.reason.trim().to_owned();
        }
        if entry.manifest.kind == RecycleKind::Episode
            && let Some(sid) = entry.manifest.series_id
        {
            candidates.push((sid, entry.manifest.recycled_at));
        }
    }
    if candidates.is_empty() {
        return result;
    }
    // A batch can finish several minutes after the first file was moved.
    let events = sqlx::query_as::<_, Replacement>(
        "SELECT series_id,action,detail,unixepoch(occurred_at) AS at FROM library_activity
         WHERE action IN ('Upgraded','Replaced') AND series_id IN
           (SELECT json_extract(value,'$[0]') FROM json_each(?))
         AND unixepoch(occurred_at) BETWEEN ? AND ?",
    )
    .bind(serde_json::json!(candidates).to_string())
    .bind(candidates.iter().map(|c| c.1).min())
    .bind(
        candidates
            .iter()
            .map(|c| c.1)
            .max()
            .map(|t| t.saturating_add(WINDOW)),
    )
    .fetch_all(db)
    .await
    .unwrap_or_else(|error| {
        tracing::warn!(%error, "Could not read replacement history");
        Vec::new()
    });
    associate(entries, &events, &mut result);
    result
}

const WINDOW: i64 = 600;

fn associate(
    entries: &[RecycleEntry],
    events: &[Replacement],
    result: &mut HashMap<String, History>,
) {
    let mut by_path: HashMap<_, Vec<_>> = HashMap::new();
    for e in entries
        .iter()
        .filter(|e| e.manifest.kind == RecycleKind::Episode)
    {
        if let Some(id) = e.manifest.series_id {
            by_path
                .entry((id, e.manifest.original_path.as_str()))
                .or_default()
                .push(e);
        }
    }
    let mut matches: HashMap<&str, Option<&str>> = HashMap::new();
    for event in events {
        for path in event.previous_files().unwrap_or_default() {
            let Some(copies) = by_path.get(&(event.series_id, path.as_str())) else {
                continue;
            };
            let mut possible = copies.iter().filter(|e| {
                (0..=WINDOW).contains(&event.at.saturating_sub(e.manifest.recycled_at))
            });
            let Some(first) = possible.next() else {
                continue;
            };
            if possible.next().is_some() {
                continue;
            }
            matches
                .entry(&first.entry_id)
                .and_modify(|v| *v = None)
                .or_insert(Some(&event.action));
        }
    }
    for (id, action) in matches {
        let Some(h) = result.get_mut(id) else {
            continue;
        };
        if !h.reason.is_empty() {
            continue;
        }
        h.reason = match action {
            Some("Replaced") => "A manual import replaced this file.",
            Some("Upgraded") => "An upgrade replaced this file.",
            _ => continue,
        }
        .to_owned();
        h.inferred = true;
    }
}
