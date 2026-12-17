//! Choose among already-ranked results before the download client can own a job.
use crate::models::log::LogCategory;
use crate::services::{
    download_client::source_guard::{SourceCheckError, SourceChecks},
    logger,
    nyaa::SearchResult,
    recent_episodes::TrialSources,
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
    pub resolved_at_retry: bool,
}

pub(crate) async fn select(
    db: &SqlitePool,
    ranked: Vec<SearchResult>,
    availability: &Policy,
    prefer_metainfo: impl Fn(&SearchResult) -> bool,
) -> Result<Selection, String> {
    RankedSources::new(ranked)
        .next(db, availability, prefer_metainfo, false, None)
        .await
}

/// Keep the ranked results and source-check budget across a proven native
/// duplicate. A client collision does not require another indexer search.
pub(crate) struct RankedSources {
    remaining: std::vec::IntoIter<SearchResult>,
    checks: SourceChecks,
}

impl RankedSources {
    pub(crate) fn new(ranked: Vec<SearchResult>) -> Self {
        Self {
            remaining: ranked.into_iter(),
            checks: SourceChecks::ranked(),
        }
    }

    pub(crate) async fn next(
        &mut self,
        db: &SqlitePool,
        availability: &Policy,
        prefer_metainfo: impl Fn(&SearchResult) -> bool,
        retrying: bool,
        trial: Option<&TrialSources>,
    ) -> Result<Selection, String> {
        let mut reasons = Vec::new();
        for mut result in self.remaining.by_ref() {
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
            let verification = self
                .checks
                .prepare(
                    db,
                    ("indexer", result.indexer_id),
                    url,
                    &result.info_hash,
                    (retrying || trial.is_some()) && result.info_hash.is_empty(),
                )
                .await;
            let reason = match verification {
                Ok((verified, hash)) => {
                    // A proxy can reveal a previously failed torrent behind a
                    // different name. Check it before spending the hourly trial.
                    let resolved = result.info_hash.is_empty() && !hash.is_empty();
                    let resolved_at_retry = resolved && (retrying || trial.is_some());
                    if resolved_at_retry {
                        result.info_hash.clone_from(&hash);
                    }
                    if resolved && has_source_history(db, &hash).await? {
                        "This torrent has a previous grab or saved file selection".to_string()
                    } else if let Some(trial) = trial
                        && let Err(reason) =
                            trial.check(&result.info_hash, &result.title, (&result).into())
                    {
                        reason
                    } else {
                        return Ok(Selection {
                            verified_url: Some(verified),
                            resolved_at_retry,
                            candidate: Some(result),
                            hold: None,
                        });
                    }
                }
                Err(SourceCheckError::Unavailable(reason)) => return Err(reason),
                Err(error) => error.to_string(),
            };
            logger::info(
                db,
                LogCategory::AutoSearch,
                "Skipped source before download",
                &format!("{} | {} | {reason}", result.indexer_name, result.title),
            )
            .await;
            reasons.push(reason);
        }
        Ok(Selection {
            hold: (!reasons.is_empty()).then(|| {
                let count = reasons.len();
                reasons.sort();
                reasons.dedup();
                reasons.truncate(3);
                format!("{HOLD} ({count} checked). {}", reasons.join(" · "))
            }),
            ..Default::default()
        })
    }
}

/// A previously anonymous listing did not pass the normal hash-based pack
/// gates. Never use it to adopt, reassign or retry a known torrent.
pub(crate) async fn has_source_history(db: &SqlitePool, hash: &str) -> Result<bool, String> {
    let owned: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM grabbed_torrents
         WHERE hash=?1 COLLATE NOCASE OR retired_pack_hash=?1)
         OR EXISTS(SELECT 1 FROM pending_grabs WHERE info_hash=?1 COLLATE NOCASE)",
    )
    .bind(hash)
    .fetch_one(db)
    .await
    .map_err(|e| format!("Source history unavailable: {e}"))?;
    Ok(owned || crate::models::source_numbering::has_bound_history(db, hash).await?)
}
