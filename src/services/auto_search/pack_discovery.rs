//! Remember lookup order, never proof. Replacement jobs for the same selection
//! share publication history, but retain independent native inspection turns.
use std::sync::Mutex;

use super::{BatchLookups, SearchResult};
use crate::services::source_numbering::loader::Resolver;

const RECENT_LIMIT: usize = 96;

fn remember(recent: &mut Vec<String>, hashes: Vec<String>) {
    for mut hash in hashes {
        if hash.len() != 40 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        hash.make_ascii_lowercase();
        recent.retain(|h| h != &hash);
        recent.push(hash);
    }
    recent.drain(..recent.len().saturating_sub(RECENT_LIMIT));
}

// Older installations already have several overlapping per-job windows.
// Combine them oldest first, even if this job has already had its own scan.
// An ordinary release scan (grab 0) has no exact selection and stays separate.
async fn previous_lookups(
    db: &sqlx::SqlitePool,
    sid: i64,
    provider: i64,
    grab: i64,
    wanted: &[i32],
) -> Result<Vec<String>, String> {
    let rows = sqlx::query_scalar::<_, String>(
        "SELECT d.recent FROM upgrade_pack_discovery d
         JOIN grabbed_torrents g ON g.id=d.retry_grab AND g.series_id=d.series_id
         WHERE d.series_id=? AND d.provider_id=? AND d.retry_grab<?
           AND g.state='failed' AND g.hash LIKE 'receive-%' AND g.episode_numbers=?
           AND CASE WHEN json_valid(g.release_mapping) THEN
               json_extract(g.release_mapping,'$.stranded_upgrade')=1 AND
               json_extract(g.release_mapping,'$.bound_source.target_anilist_id')=d.provider_id
           END
         ORDER BY d.retry_grab DESC LIMIT ?",
    )
    .bind(sid)
    .bind(provider)
    .bind(grab)
    .bind(serde_json::json!(wanted).to_string())
    .bind(RECENT_LIMIT as i64)
    .fetch_all(db)
    .await
    .map_err(|e| e.to_string())?;
    let mut recent = Vec::new();
    for row in rows.into_iter().rev() {
        if let Ok(hashes) = serde_json::from_str(&row) {
            remember(&mut recent, hashes);
        }
    }
    Ok(recent)
}

pub(super) struct Window {
    sid: i64,
    provider: i64,
    grab: i64,
    turn: u32,
    recent: Vec<String>,
    pub early: Resolver,
    unmarked: Mutex<Vec<String>>,
}

impl Window {
    pub fn last_seen(&self, row: &SearchResult) -> Option<usize> {
        self.recent
            .iter()
            .position(|hash| hash.eq_ignore_ascii_case(&row.info_hash))
    }

    // With more results than the history holds, vary the order of the
    // unseen ties too. Otherwise the oldest evictions always win.
    pub fn rotate_ties<T>(&self, rows: &mut [T], limit: usize) {
        if self.recent.len() >= RECENT_LIMIT && rows.len() > limit {
            let shift = (self.turn as usize % rows.len().div_ceil(limit)) * limit;
            rows.rotate_left(shift);
        }
    }

    pub fn prioritize_unseen(&self, rows: &mut [SearchResult]) {
        if !self.recent.is_empty() {
            rows.sort_by_cached_key(|row| self.last_seen(row));
        }
    }

    pub fn note_unmarked(&self, hash: &str) {
        let mut seen = self.unmarked.lock().unwrap();
        if !seen.iter().any(|h| h.eq_ignore_ascii_case(hash)) {
            seen.push(hash.to_ascii_lowercase());
        }
    }
}

impl BatchLookups {
    pub(crate) async fn resume_discovery(
        &mut self,
        db: &sqlx::SqlitePool,
        sid: i64,
        provider: i64,
        grab: i64,
    ) -> Result<(), String> {
        self.audit = Some(Default::default());
        let saved: Option<(u32, String)> = sqlx::query_as(
            "SELECT turn,recent FROM upgrade_pack_discovery
             WHERE series_id=? AND provider_id=? AND retry_grab=?",
        )
        .bind(sid)
        .bind(provider)
        .bind(grab)
        .fetch_optional(db)
        .await
        .map_err(|e| e.to_string())?;
        let mut recent = Vec::new();
        let mut turn = saved.as_ref().map_or(0, |(turn, _)| *turn);
        if let Some(retry) = &mut self.retry {
            recent = previous_lookups(db, sid, provider, grab, &retry.wanted).await?;
            // Stalled transfers take their inspection turn from worker progress.
            if retry.replacing.is_some() || saved.is_none() {
                turn = retry.turn;
            } else {
                retry.turn = turn;
            }
        }
        if let Some((_, hashes)) = saved {
            remember(
                &mut recent,
                serde_json::from_str(&hashes).map_err(|e| e.to_string())?,
            );
        }
        self.discovery = Some(Box::new(Window {
            sid,
            provider,
            grab,
            turn,
            recent,
            early: Resolver::default(),
            unmarked: Mutex::default(),
        }));
        Ok(())
    }

    pub(super) fn lookup_turn(&self) -> u32 {
        // A legacy checked job already tried window zero. Continue through
        // unseen ties in window order, even after the first cursor write.
        self.discovery
            .as_ref()
            .map_or_else(|| self.retry.as_ref().map_or(0, |r| r.turn), |w| w.turn)
    }

    pub(crate) async fn finish_discovery(&self, db: &sqlx::SqlitePool) -> Result<(), String> {
        let Some(window) = self.discovery.as_deref() else {
            return Ok(());
        };
        if crate::services::shutdown::stopping() {
            return Ok(());
        }
        // A handoff can end the search before a fourth lookup hits the cap.
        let private = self.retry.is_some();
        let mut spent = self.upgrade_proofs(false).spent_window(private).await;
        spent.extend(self.upgrade_proofs(true).spent_window(private).await);
        spent.extend(window.early.spent_window(private).await);
        // Recognizing an unmarked pack is only a preliminary check. If it
        // then ran out of exact proof slots, refreshing its age here would
        // put it behind the same advertised packs on every retry. Failed
        // preliminary checks still rotate, as do all real proof attempts.
        spent.extend(
            window
                .unmarked
                .lock()
                .unwrap()
                .iter()
                .filter(|hash| !self.upgrade_proofs(false).deferred_publication(hash))
                .cloned(),
        );
        // A private job can also exhaust the separate native inspection limit
        // on cached proofs. Its next inspection window must advance regardless.
        if spent.is_empty() && self.retry.is_none() {
            return Ok(());
        }
        let mut recent = window.recent.clone();
        let checked = spent.len();
        remember(&mut recent, spent);
        sqlx::query("INSERT INTO upgrade_pack_discovery (series_id,provider_id,retry_grab,turn,recent)
            SELECT id,anilist_id,?,?,? FROM series WHERE id=? AND anilist_id=?
            ON CONFLICT(series_id,retry_grab) DO UPDATE SET provider_id=excluded.provider_id, turn=excluded.turn, recent=excluded.recent")
            .bind(window.grab)
            .bind(window.turn.wrapping_add(1))
            .bind(serde_json::json!(recent).to_string())
            .bind(window.sid)
            .bind(window.provider)
            .execute(db)
            .await
            .map_err(|e|e.to_string())?;
        if checked > 0 {
            crate::services::logger::info(
                db,
                crate::models::log::LogCategory::AutoSearch,
                "Saved pack lookup order. Untested sources go first on the next upgrade scan.",
                &format!(
                    "series={}, checked={}, recent={}",
                    window.sid,
                    checked,
                    recent.len()
                ),
            )
            .await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{services::auto_search::PrivateRetry, test_support};

    fn retry(replacing: Option<i64>) -> BatchLookups {
        let mut scope = BatchLookups::default();
        scope.set_private_retry(PrivateRetry {
            wanted: vec![1, 2, 8, 10, 12, 20],
            turn: 0,
            excluded: Default::default(),
            replacing,
        });
        scope
    }

    #[tokio::test]
    async fn replacement_merges_only_matching_windows_and_keeps_its_own_turn() {
        let db = test_support::in_memory_pool().await;
        let sid = test_support::seed_series(&db, 701, "Quiet Horizon").await;
        let wanted = "[1,2,8,10,12,20]";
        for (id, provider, episodes, stranded) in [
            (1, 701, wanted, true),
            (2, 701, "[1,2]", true),
            (3, 702, wanted, true),
            (4, 701, wanted, false),
            (5, 701, wanted, true),
            (6, 701, wanted, true),
        ] {
            sqlx::query(
                "INSERT INTO grabbed_torrents
                (id,series_id,hash,state,episode_numbers,release_mapping)
                VALUES(?,?,?,'failed',?,?)",
            )
            .bind(id)
            .bind(sid)
            .bind(format!("receive-{id:032x}"))
            .bind(episodes)
            .bind(
                serde_json::json!({"stranded_upgrade":stranded,
                    "bound_source":{"target_anilist_id":provider}})
                .to_string(),
            )
            .execute(&db)
            .await
            .unwrap();
            let hashes = match id {
                1 => vec!["a".repeat(40), "b".repeat(40)],
                5 => vec!["A".repeat(40), "c".repeat(40)],
                _ => vec!["d".repeat(40)],
            };
            sqlx::query(
                "INSERT INTO upgrade_pack_discovery
                (series_id,provider_id,retry_grab,turn,recent) VALUES(?,701,?,?,?)",
            )
            .bind(sid)
            .bind(id)
            .bind(id)
            .bind(serde_json::json!(hashes).to_string())
            .execute(&db)
            .await
            .unwrap();
        }
        // Existing rows can overlap after a server update. Recent duplicates
        // move to the back. A newer job must not affect a prior job's retry.
        for replacing in [None, Some(5)] {
            let mut scope = retry(replacing);
            scope.resume_discovery(&db, sid, 701, 5).await.unwrap();
            assert_eq!(scope.lookup_turn(), if replacing.is_some() { 0 } else { 5 });
            let window = scope.discovery.as_ref().unwrap();
            assert_eq!(
                window.recent,
                ["b".repeat(40), "a".repeat(40), "c".repeat(40)]
            );
        }
        let mut next = retry(None);
        next.resume_discovery(&db, sid, 701, 7).await.unwrap();
        assert_eq!(next.lookup_turn(), 0);
        assert_eq!(next.discovery.unwrap().recent.len(), 4);
    }

    #[test]
    fn repeated_handoffs_keep_the_newest_distinct_lookups_bounded() {
        let mut recent = Vec::new();
        remember(
            &mut recent,
            (0..RECENT_LIMIT).map(|i| format!("{i:040x}")).collect(),
        );
        remember(
            &mut recent,
            vec!["0".repeat(40), "invalid".into(), "f".repeat(40)],
        );
        assert_eq!(recent.len(), RECENT_LIMIT);
        assert_eq!(recent[0], format!("{:040x}", 2));
        assert_eq!(recent[RECENT_LIMIT - 2], "0".repeat(40));
        assert_eq!(recent[RECENT_LIMIT - 1], "f".repeat(40));
    }
}
