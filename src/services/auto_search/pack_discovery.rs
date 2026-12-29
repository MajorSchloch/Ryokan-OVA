//! Remember lookup order, never proof. A release search and each rejected
//! receive-only job have independent cursors. No URLs or file facts persist.
use std::sync::Mutex;

use super::{BatchLookups, SearchResult};
use crate::services::source_numbering::loader::Resolver;

const RECENT_LIMIT: usize = 96;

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
        let (turn, recent) = if let Some((turn, recent)) = saved {
            (
                turn,
                serde_json::from_str(&recent).map_err(|e| e.to_string())?,
            )
        } else {
            (self.retry.as_ref().map_or(0, |r| r.turn), Vec::new())
        };
        if let Some(retry) = &mut self.retry {
            retry.turn = turn;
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
        let mut spent = self.upgrade_proofs(false).spent_window().await;
        spent.extend(self.upgrade_proofs(true).spent_window().await);
        spent.extend(window.early.spent_window().await);
        spent.extend(window.unmarked.lock().unwrap().iter().cloned());
        // A private job can also exhaust the separate native inspection limit
        // on cached proofs. Its next inspection window must advance regardless.
        if spent.is_empty() && self.retry.is_none() {
            return Ok(());
        }
        let mut recent = window.recent.clone();
        for hash in &spent {
            recent.retain(|h| h != hash);
            recent.push(hash.clone());
        }
        recent.drain(..recent.len().saturating_sub(RECENT_LIMIT));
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
        if !spent.is_empty() {
            crate::services::logger::info(
                db,
                crate::models::log::LogCategory::AutoSearch,
                "Pack lookup limit reached. Untested sources go first on the next upgrade scan.",
                &format!(
                    "series={}, checked={}, recent={}",
                    window.sid,
                    spent.len(),
                    recent.len()
                ),
            )
            .await;
        }
        Ok(())
    }
}
