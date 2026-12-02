//! Choose among already-ranked results before the download client can own a job.
use crate::models::log::LogCategory;
use crate::services::{
    download_client::source_guard::{SourceCheckError, SourceChecks},
    logger,
    nyaa::SearchResult,
    release_availability::{Policy, Protocol},
};
use sqlx::SqlitePool;

pub(crate) const HOLD: &str = "Could not verify any ranked torrent source";

pub(crate) fn grab_url(result: &SearchResult, prefer_metainfo: bool) -> &str {
    if (prefer_metainfo && !result.torrent.is_empty()) || result.magnet.is_empty() {
        &result.torrent
    } else {
        &result.magnet
    }
}

#[derive(Default)]
pub(crate) struct Selection {
    pub candidate: Option<SearchResult>,
    /// Only for the native add. The original URL remains the source receipt.
    pub verified_url: Option<String>,
    pub hold: Option<String>,
}

pub(crate) async fn select(
    db: &SqlitePool,
    ranked: Vec<SearchResult>,
    availability: &Policy,
    prefer_metainfo: impl Fn(&SearchResult) -> bool,
) -> Result<Selection, String> {
    let mut checks = SourceChecks::default();
    let mut last_reason = None;
    for result in ranked {
        // Bound packs use their own full-manifest verification at dispatch.
        if availability.result_protocol(&result) != Protocol::Torrent
            || result
                .release_mapping
                .as_ref()
                .is_some_and(|m| m.bound_source().is_some())
        {
            return Ok(Selection {
                candidate: Some(result),
                ..Default::default()
            });
        }
        let url = grab_url(&result, prefer_metainfo(&result));
        let verification = checks
            .prepare(db, ("indexer", result.indexer_id), url, &result.info_hash)
            .await;
        let reason = match verification {
            Ok(verified) => {
                return Ok(Selection {
                    verified_url: Some(verified),
                    candidate: Some(result),
                    hold: None,
                });
            }
            Err(SourceCheckError::Unavailable(reason)) => return Err(reason),
            Err(SourceCheckError::Indexer(reason) | SourceCheckError::Candidate(reason)) => reason,
        };
        logger::info(
            db,
            LogCategory::AutoSearch,
            "Skipped source before download",
            &format!("{} | {} | {reason}", result.indexer_name, result.title),
        )
        .await;
        last_reason = Some(reason);
    }
    Ok(Selection {
        hold: last_reason.map(|reason| format!("{HOLD}. {reason}")),
        ..Default::default()
    })
}
