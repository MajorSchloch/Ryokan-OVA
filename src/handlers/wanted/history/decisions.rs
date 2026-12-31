//! Only expose known decision codes. Activity details may also contain
//! download URLs, credentials, paths and free-form client errors.
use super::{Entry, Record};
use crate::services::{auto_search, recent_episodes, upgrade::outcomes};
use chrono::DateTime;
use serde_json::Value;
use std::collections::BTreeMap;

fn decision(code: &str) -> Option<&'static str> {
    Some(match code {
        "no_candidate" => "No eligible release",
        "numbering_hold" => "Unverified episode numbering",
        "source_hold" => "Unverified source or selection",
        "pack_retry_checked" => "No alternate pack queued",
        "pack_occupied" => "Pack already in client",
        "source_metadata_retry" => "Waiting for pack metadata",
        "unavailable" => "Source unavailable",
        "policy_hold" => "Upgrade requirements",
        "duplicate" => "Duplicate download",
        "no_client" => "No download client",
        "client_error" => "Download client failure",
        "import_stalled" => "Stalled import",
        "metadata_unavailable" => "Release metadata unavailable",
        "wrong_episode" => "Wrong episode",
        "subtitles" => "Selectable subtitle check failed",
        "dialogue_audio" => "Required audio missing",
        "resolution" => "Below minimum resolution",
        "target_audio" => "Target audio check failed",
        "media_requirements" | "requirements_rejected" => "File requirements unmet",
        "edition" => "Possible different cut",
        _ => return None,
    })
}

// Older recovery records have a human-readable reason, not a reason code.
// Match the known lead-in only. A title sample must never decide the category.
fn missing(reason: &str) -> Option<&'static str> {
    let text = reason
        .split_once(": ")
        .filter(|(label, _)| {
            *label == "Single"
                || label
                    .strip_prefix("Season pack (")
                    .and_then(|n| n.strip_suffix(" missing episodes)"))
                    .is_some_and(|n| n.parse::<u32>().is_ok())
                || label
                    .strip_prefix("Episode ")
                    .is_some_and(|n| n.parse::<i32>().is_ok())
        })
        .map_or(reason, |(_, reason)| reason);
    if text.starts_with(auto_search::verified_source::HOLD) {
        let only_excluded = text
            .split_once(" checked). ")
            .and_then(|(_, rest)| rest.strip_suffix(". No eligible alternative found."))
            .is_some_and(|causes| {
                causes.split(" · ").all(|cause| {
                    matches!(
                        cause,
                        "Source excluded by seeding policy"
                            | "Previously blocked mirror is still excluded by seeding policy"
                    )
                })
            });
        return if only_excluded {
            Some("Seeding policy exclusions")
        } else {
            decision("source_hold")
        };
    }
    if text.starts_with("Could not verify the release identity from ")
        || text
            .split_once(" release(s) looked close but none named the series exactly")
            .is_some_and(|(n, _)| n.parse::<usize>().is_ok())
    {
        return Some("Unverified title match");
    }
    if text.starts_with("Previous attempt is ")
        && text.contains("review it before another automatic download")
    {
        return Some("Previous attempt needs review");
    }
    if text.starts_with("source already exists in the client") {
        return Some("Source already in client");
    }
    if text.starts_with(
        "qBittorrent skipped every file. This torrent contained only ZIP or RAR archives",
    ) {
        return Some("Archive contains no playable video");
    }
    match text {
        auto_search::PACK_NUMBERING_HOLD => decision("numbering_hold"),
        "no matching release found" => decision("no_candidate"),
        "Download client not configured" | "no download client for indexer" => {
            decision("no_client")
        }
        "Source identity unavailable; no download started" => decision("source_hold"),
        "Release metadata is unavailable" => decision("metadata_unavailable"),
        "Automatic retry of failed downloads is disabled" => Some("Automatic retries disabled"),
        "Library files could not be checked completely" => Some("Incomplete library scan"),
        "Episode has a manual protection or a recorded download awaiting review" => {
            Some("Protected episode or pending review")
        }
        _ => None,
    }
}

fn metrics(v: &Value) -> Vec<String> {
    let Some(s) = v.get("search").and_then(|data| {
        serde_json::from_value::<auto_search::evidence::Evidence>(data.clone()).ok()
    }) else {
        return vec![];
    };
    let mut parts = vec![];
    if let Some(total) = s.listings {
        parts.push(format!("{total} results before deduplication"));
    }
    if s.pack_search {
        parts.push(format!("Pack search · {} ranked", s.packs_ranked));
    }
    if s.episode_search {
        parts.push(format!("Episode search · {} ranked", s.ranked));
    }
    if s.indexers > 0 {
        parts.push(format!(
            "{} indexer{}",
            s.indexers,
            if s.indexers == 1 { "" } else { "s" }
        ));
    }
    if s.indexers_with_errors > 0 {
        parts.push(format!("{} with errors", s.indexers_with_errors));
    }
    if s.blocked > 0 {
        parts.push(format!("{} blocklist exclusions", s.blocked));
    }
    if s.policy_exclusions > 0 {
        parts.push(format!(
            "{} excluded by seeding policy",
            s.policy_exclusions
        ));
    }
    if s.title_holds > 0 {
        parts.push(format!("{} unverified titles", s.title_holds));
    }
    parts
}

fn positive(v: &Value) -> Option<i32> {
    i32::try_from(v.as_i64()?).ok().filter(|n| *n > 0)
}

fn slots(v: &Value) -> Vec<i32> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(positive)
        .collect()
}

impl Record {
    pub(super) fn entries(&self) -> Vec<Entry> {
        let Ok(at) = chrono::NaiveDateTime::parse_from_str(&self.occurred_at, "%Y-%m-%d %H:%M:%S")
        else {
            return vec![];
        };
        let v: Value = serde_json::from_str(&self.detail).unwrap_or_default();
        let mut episodes = slots(&v["episodes"]);
        episodes.extend(positive(&v["episode"]));
        let mut e = Entry::new(at.and_utc(), episodes);
        match self.action.as_str() {
            crate::services::redownload::REPLACEMENT_FINISHED => {
                e.stage = "Replacement search";
                e.status = match v["outcome"].as_str() {
                    Some("queued") => "Queued",
                    Some("stopped") => "Stopped",
                    Some("held") => "Held",
                    Some("error") => "Error",
                    _ => "Result unavailable",
                };
                e.metrics = metrics(&v);
            }
            auto_search::pack_decisions::ACTION => {
                e.stage = "Upgrade packs";
                e.status = "Checked";
                e.packs = serde_json::from_value(v["packs"].clone()).unwrap_or_default();
                if let Some(extra) = v["omitted"].as_u64().filter(|n| *n > 0) {
                    e.explanation = format!("{extra} additional listings omitted.");
                }
            }
            recent_episodes::FINISHED => {
                e.stage = "Episode check";
                match v["outcome"].as_str() {
                    Some("queued") => e.status = "Queued",
                    Some("held")
                        if self.reason.starts_with(
                            "Settings or release identity changed during the search",
                        ) =>
                    {
                        e.status = "Deferred";
                        e.explanation =
                            "Settings or release identity changed during the search.".into();
                    }
                    Some(result @ ("held" | "error")) => {
                        e.status = if result == "error" { "Error" } else { "Held" };
                        e.blocker = missing(&self.reason);
                        if e.blocker.is_none() {
                            e.explanation = "See Activity for the recorded reason.".into();
                        }
                    }
                    _ => e.status = "Result unavailable",
                }
                e.metrics = metrics(&v);
            }
            recent_episodes::PACK_CHECK => {
                e.stage = "Season pack";
                e.status = "Started";
            }
            recent_episodes::COOLDOWN_HELD => {
                e.stage = "Release cooldown";
                e.status = "Waiting";
            }
            "Automatic source retry attempted" => {
                e.stage = "Alternative source";
                e.status = "Attempted";
            }
            "Retry requested" => {
                e.stage = "Retry";
                e.status = "Requested";
            }
            "Search completed" => {
                e.stage = "Auto search";
                e.metrics = metrics(&v);
                let a = v["grabbed"].as_array();
                let b = v["skipped"].as_array();
                e.status = if v["cancelled"] == true {
                    "Stopped"
                } else {
                    "Finished"
                };
                if let (Some(a), Some(b)) = (a, b) {
                    e.explanation = format!("{} queued · {} held or skipped", a.len(), b.len());
                }
            }
            "Search failed" => {
                e.stage = "Auto search";
                e.status = "Error";
                e.metrics = metrics(&v);
            }
            "Queued" | "Already queued" | "Upgrade queued" => {
                e.stage = if self.reason.starts_with("RSS ") {
                    "RSS"
                } else {
                    "Download"
                };
                e.status = match self.action.as_str() {
                    "Already queued" => "Already queued",
                    "Upgrade queued" => "Upgrade queued",
                    _ => "Queued",
                };
            }
            "Imported" | "Upgraded" => {
                e.stage = "Library";
                e.status = if self.action == "Imported" {
                    "Imported"
                } else {
                    "Upgraded"
                };
            }
            "Held" => {
                e.stage = "Import";
                e.status = "Held";
                let reason = self.reason.as_str();
                e.blocker = if reason.starts_with("Paused a stalled download.") {
                    e.stage = "Download";
                    Some("Stalled download")
                } else if reason.starts_with("The subtitle check was interrupted.")
                    || reason.starts_with("The retained subtitle check could not complete")
                    || reason.starts_with("Import protection: unlabelled English subtitle review: unlabelled subtitle inspection timed out") {
                    Some("Subtitle verification interrupted")
                } else if reason.starts_with("Import protection: unlabelled English subtitle review:") {
                    Some("Subtitle language unverified")
                } else if reason.starts_with("Episode mapping:") {
                    decision("numbering_hold")
                } else if reason.starts_with("Import protection:") {
                    Some("Import protection")
                } else {
                    None
                };
            }
            "Download file rejected" => {
                e.stage = "File inspection";
                e.status = "Rejected";
            }
            "Failed" | outcomes::FINISHED => {
                let upgrade = self.action == outcomes::FINISHED;
                e.stage = if upgrade {
                    "Upgrade check"
                } else {
                    "Verification"
                };
                e.status = if upgrade { "Held" } else { "Failed" };
                let mut groups = BTreeMap::<_, Vec<i32>>::new();
                if let Some(checks) = v["checks"].as_object() {
                    for (key, value) in checks {
                        if upgrade {
                            let eps = slots(value);
                            if !eps.is_empty() {
                                groups.entry(key.as_str()).or_default().extend(eps);
                            }
                        } else if let (Ok(n), Some(code)) = (key.parse::<i32>(), value.as_str())
                            && n > 0
                        {
                            groups.entry(code).or_default().push(n);
                        }
                    }
                }
                if !groups.is_empty() {
                    return groups
                        .into_iter()
                        .map(|(key, episodes)| {
                            let mut row = Entry::new(at.and_utc(), episodes);
                            row.stage = e.stage;
                            if upgrade && key == "queued" {
                                row.status = "Queued";
                            } else {
                                row.status = e.status;
                                row.blocker = decision(key);
                            }
                            row
                        })
                        .collect();
                }
                if !upgrade {
                    e.stage = "Download";
                    e.blocker = match self.reason.as_str() {
                        crate::models::grabbed_torrents::REQUIREMENTS_FAILURE => {
                            decision("media_requirements")
                        }
                        reason => decision(reason),
                    };
                }
            }
            _ => return vec![],
        }
        e.retry_at = v["retry_at"]
            .as_i64()
            .and_then(|t| DateTime::from_timestamp(t, 0));
        vec![e]
    }
}
