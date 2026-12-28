//! Paced recovery for monitored episodes that have fallen out of current RSS.
//! This worker supplies demand only; the existing search and import gates decide
//! whether a source is usable. A queued source is never reported as an import.
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use serde_json::Value;
use sqlx::SqlitePool;
use tokio::time::Instant;

use crate::AppState;
use crate::models::{config, download_clients, library_activity, pending_grabs, series};
use crate::services::auto_search::ProviderResponses;
use crate::services::{custom_formats::CompiledCustomFormat, media};

mod pacing;
mod rejections;
mod retry;
pub(crate) use pacing::{RetryStatus, RetryTiming, retry_statuses};
pub(crate) use retry::{FailureCooldowns, TrialSources, failure_cooldowns, release_on_hold};

pub const TASK: &str = "recent_episode_search";
pub const STARTED: &str = "Automatic episode check started";
pub const FINISHED: &str = "Automatic episode check finished";
const RETRY_DISABLED: &str = "Automatic retry of failed downloads is disabled";
pub(crate) const COOLDOWN_HELD: &str = "Automatic recovery held";
pub(crate) const PACK_CHECK: &str = "Automatic season pack check started";
const PASS_LIMIT: usize = 12;
const PRIORITY_SHARE: usize = 4;
static RUN_LOCK: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(Default::default);

/// Carries the older-gap reservation across passes.
#[derive(Default)]
pub struct SearchTurn(usize);

/// One checked scan per release for Wanted and recovery. A completed tag is
/// historical evidence if a complete scan now shows a file loss. Keep it as
/// a fallback on incomplete scans, which never authorize automatic searches.
pub(crate) struct Inventory {
    pub files: HashMap<i64, Vec<media::EpisodeFile>>,
    pub tags: Vec<(i64, i32, String)>,
}

pub(crate) async fn inventory(
    db: &SqlitePool,
    root: &str,
    folders: Vec<(i64, media::LibraryFolder)>,
) -> Result<Inventory, sqlx::Error> {
    let ids: HashSet<_> = folders.iter().map(|(id, _)| *id).collect();
    let scope = serde_json::json!(ids).to_string();
    let (files, tags, pending) = tokio::join!(
        media::library_files(root.to_owned(), folders),
        sqlx::query_as::<_, (i64, i32, String)>(
            "SELECT series_id,episode_number,state FROM episode_quality_tags
             WHERE state IN ('grabbed','completed') AND series_id IN (SELECT value FROM json_each(?))",
        ).bind(scope).fetch_all(db),
        crate::models::grabbed_torrents::pending_library_slots(db),
    );
    let mut tags = tags?;
    tags.retain(|(id, _, state)| state == "grabbed" || !files.contains_key(id));
    tags.extend(
        pending?
            .into_iter()
            .filter(|(id, ..)| ids.contains(id))
            .map(|(id, ep, _)| (id, ep, "grabbed".to_owned())),
    );
    Ok(Inventory { files, tags })
}

// The same airing evidence is used during discovery and immediately before
// dispatch. Calendar timestamps win over date-only metadata. A finished series
// establishes that its declared episodes aired even without individual dates;
// zero represents that evidence, not a fabricated premiere date. Unknown and
// future episodes remain ineligible. Missing episodes never expire by age.
fn aired_targets(tail: &'static str) -> sqlx::AssertSqlSafe<String> {
    sqlx::AssertSqlSafe(format!("WITH monitored AS ({}), due AS (
    SELECT s.id AS series_id,s.anilist_id AS provider_id,m.episode_number AS episode,
      CASE WHEN a.airing_at<=0 THEN NULL
           WHEN a.airing_at IS NOT NULL THEN a.airing_at
           WHEN unixepoch(substr(e.aired,1,10)) IS NOT NULL THEN unixepoch(substr(e.aired,1,10))
           WHEN s.status IN('FINISHED','FINISHED_AIRING') AND m.episode_number<=s.episodes THEN 0 END AS airing_at,
      s.folder_name,s.title
    FROM series s JOIN monitored m ON m.series_id=s.id
    LEFT JOIN episode_airings a ON a.series_id=s.id AND a.episode=m.episode_number
    LEFT JOIN series_episode_metadata e ON e.series_id=s.id AND e.episode_number=m.episode_number
    WHERE s.monitor_mode!='none' AND m.episode_number>0
      AND s.status NOT IN('NOT_YET_RELEASED','NOT_YET_AIRED','UNRELEASED','UPCOMING')
      AND s.format IN('TV','TV_SHORT','ONA','OVA','MOVIE','SPECIAL','MUSIC')
      AND (s.format!='MOVIE' OR m.episode_number=1)
), aired AS (SELECT * FROM due WHERE airing_at<=unixepoch('now')) {tail}",
        crate::models::monitoring::monitored_slots()
    ))
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub(crate) struct Target {
    pub series_id: i64,
    pub provider_id: i64,
    pub episode: i32,
    pub airing_at: i64,
    pub folder_name: String,
    pub title: String,
}

pub fn enabled(cfg: &config::Config) -> bool {
    cfg.rss_master_enabled && cfg.recent_episode_search_enabled && cfg.post_processing_enabled
}

// An unusable RSS payload can predate the episode. Close that attempt
// without waiting for its stall timeout. Only 'aired' can enter recovery.
pub(crate) async fn monitored_airing(
    db: &mut sqlx::SqliteConnection,
    series_id: i64,
    provider_id: i64,
    episode: i32,
) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar(aired_targets(
        "SELECT airing_at FROM due WHERE series_id=? AND provider_id=? AND episode=? AND airing_at IS NOT NULL",
    ))
    .bind(series_id)
    .bind(provider_id)
    .bind(episode)
    .fetch_optional(db)
    .await
}

pub(crate) async fn monitored_aired_episodes(
    db: &SqlitePool,
    series_id: i64,
    provider_id: i64,
) -> Result<Vec<i32>, sqlx::Error> {
    sqlx::query_scalar(aired_targets(
        "SELECT episode FROM aired WHERE series_id=? AND provider_id=?",
    ))
    .bind(series_id)
    .bind(provider_id)
    .fetch_all(db)
    .await
}

pub(super) async fn verified_airing_series_id(
    db: &mut sqlx::SqliteConnection,
    provider_id: i64,
    episode: i32,
) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar(aired_targets(
        "SELECT aired.series_id FROM aired
         JOIN episode_airings a ON a.series_id=aired.series_id AND a.episode=aired.episode
         WHERE aired.provider_id=? AND aired.episode=? AND a.airing_at>0",
    ))
    .bind(provider_id)
    .bind(episode)
    .fetch_optional(db)
    .await
}

/// Latest recorded check for each episode of the current release identity.
pub(crate) async fn last_checks(
    db: &SqlitePool,
    series_ids: &[i64],
) -> Result<HashMap<(i64, i32), String>, sqlx::Error> {
    Ok(pacing::history(db, series_ids)
        .await?
        .into_iter()
        .map(|(key, row)| (key, row.description()))
        .collect())
}

/// Routes, when present, replace the parent grab's episode ownership.
pub(crate) async fn has_pending(db: &SqlitePool, sid: i64, ep: i32) -> Result<bool, String> {
    let pending: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM grabbed_torrents g WHERE g.state='pending' AND (
         (g.series_id=?1 AND NOT EXISTS(SELECT 1 FROM grabbed_torrent_series r WHERE r.grab_id=g.id)
          AND EXISTS(SELECT 1 FROM json_each(g.episode_numbers) WHERE value=?2)) OR
         EXISTS(SELECT 1 FROM grabbed_torrent_series r WHERE r.grab_id=g.id AND r.series_id=?1
          AND EXISTS(SELECT 1 FROM json_each(r.episode_numbers) WHERE value=?2))))",
    )
    .bind(sid)
    .bind(ep)
    .fetch_one(db)
    .await
    .map_err(|e| e.to_string())?;
    Ok(pending)
}

pub(crate) async fn retry_policy(
    db: &SqlitePool,
    cfg: &config::Config,
    sid: i64,
    ep: i32,
) -> Result<RetryPolicy, String> {
    let last: Option<(i64, String, String, bool)> = sqlx::query_as(
        "SELECT g.id,g.state, CASE WHEN g.failure_reason IN (?4,?5) AND (g.replacement_episode IS NOT NULL OR g.reviewed_at IS NOT NULL
           OR g.completed_seen_at IS NULL OR COALESCE(g.verification,'')='misgrab') THEN '' ELSE COALESCE(g.failure_reason,'') END,
         CASE WHEN g.failure_reason=?3 AND g.client_removed_at IS NOT NULL
           AND g.replacement_episode IS NULL AND COALESCE(g.verification,'')!='misgrab'
         THEN EXISTS(SELECT 1 FROM torrent_seed_reviews r
           WHERE r.client_id=g.download_client_id AND r.hash=lower(g.hash)
             AND r.retirement_owner=g.id AND r.retirement_attempt=g.grabbed_at
             AND r.retired_at IS NOT NULL AND r.blocked_at IS NOT NULL AND r.unblocked_at IS NULL)
         ELSE 0 END
         FROM grabbed_torrents g WHERE (
         (g.series_id=?1 AND NOT EXISTS(SELECT 1 FROM grabbed_torrent_series r WHERE r.grab_id=g.id)
          AND EXISTS(SELECT 1 FROM json_each(g.episode_numbers) WHERE value=?2)) OR
         EXISTS(SELECT 1 FROM grabbed_torrent_series r WHERE r.grab_id=g.id AND r.series_id=?1
          AND EXISTS(SELECT 1 FROM json_each(r.episode_numbers) WHERE value=?2))) ORDER BY g.grabbed_at DESC,g.id DESC LIMIT 1",
    ).bind(sid).bind(ep).bind(crate::services::post_processing::IMPORT_STALLED_REASON).bind(crate::services::post_processing::SOURCE_VIDEO_UNVERIFIED)
        .bind(crate::models::grabbed_torrents::excluded_archive::REASON)
        .fetch_optional(db).await.map_err(|e| e.to_string())?;
    let mut retry_partial_import = false;
    if let Some((id, state, reason, retired_stall)) =
        last.as_ref().filter(|(_, state, ..)| state != "pending")
    {
        if state == "imported"
            && crate::services::post_processing::checking_audio(db, cfg, sid, ep).await?
        {
            return Err("Waiting for the retained audio language check.".into());
        }
        let partial_attempts = retry::partial_import_attempts(db, sid, ep)
            .await
            .map_err(|error| error.to_string())?;
        let partial_miss = partial_attempts.iter().any(|attempt| attempt.id == *id);
        let retryable = *retired_stall
            || matches!(
                reason.as_str(),
                crate::services::redownload::CLIENT_ERROR_REASON
                    | crate::services::post_processing::SOURCE_VIDEO_UNVERIFIED
                    | crate::models::grabbed_torrents::RECEIVE_REJECTED
                    | crate::services::post_processing::REQUIREMENTS_REJECTED_REASON
                    | crate::models::grabbed_torrents::stalled::REASON
                    | crate::models::grabbed_torrents::excluded_archive::REASON
            );
        // NZBGet discarded this source before import. A user-cancelled
        // download remains a hold for the episode.
        let duplicate = state == "removed"
            && reason == crate::models::grabbed_torrents::NZBGET_DUPLICATE_REASON;
        if !(duplicate || partial_miss || state == "failed" && retryable) {
            return Err(format!(
                "Previous attempt is {state}; review it before another automatic download"
            ));
        }
        if !cfg.auto_redownload_failed {
            return Err(RETRY_DISABLED.into());
        }
        retry_partial_import = !partial_attempts.is_empty();
        if *retired_stall
            || retry_partial_import
            || reason == crate::services::post_processing::SOURCE_VIDEO_UNVERIFIED
            || reason == crate::models::grabbed_torrents::RECEIVE_REJECTED
            || reason == crate::models::grabbed_torrents::excluded_archive::REASON
        {
            if has_pending(db, sid, ep).await?
                || pending_grabs::has_selection_for_series(db, sid)
                    .await
                    .map_err(|e| e.to_string())?
            {
                return Err("A download, import, or file selection is already pending".into());
            }
            if !crate::models::edition_review::for_episode(db, sid, ep)
                .await
                .map_err(|e| e.to_string())?
                .is_empty()
            {
                return Err("Compare the files in Review before retrying this episode".into());
            }
        }
    }

    let now = chrono::Utc::now().timestamp();
    let mut cooldowns = retry::failure_cooldowns(db, &[sid], now)
        .await
        .map_err(|error| error.to_string())?;
    let protocol = cooldowns.protocols.remove(&sid);
    // The existing RSS queue-revision path still owns pending jobs. The
    // episode's hourly rate limit applies even to a revised source.
    if last
        .as_ref()
        .is_some_and(|(_, state, ..)| state == "pending")
    {
        cooldowns.releases.remove(&sid);
    }
    let needs_trial = cooldowns.needs_trial(sid, ep, now)? || retry_partial_import;
    if (needs_trial || protocol.is_some()) && !cfg.auto_redownload_failed {
        return Err(RETRY_DISABLED.into());
    }
    Ok(RetryPolicy {
        latest_grab_id: last.map(|row| row.0),
        single_file_trial: needs_trial,
        protocol,
    })
}

#[derive(Default)]
pub(crate) struct RetryPolicy {
    pub latest_grab_id: Option<i64>,
    pub single_file_trial: bool,
    pub protocol: Option<retry::ProtocolCooldown>,
}

impl RetryPolicy {
    pub fn check_protocol(
        &self,
        protocol: crate::services::release_availability::Protocol,
    ) -> Result<bool, String> {
        if let Some(hold) = &self.protocol {
            hold.check(protocol)?;
        }
        Ok(self.single_file_trial)
    }
}

pub(crate) async fn retry_allowed(
    db: &SqlitePool,
    cfg: &config::Config,
    sid: i64,
    ep: i32,
) -> Result<bool, String> {
    Ok(retry_policy(db, cfg, sid, ep).await?.single_file_trial)
}

/// One current view of the release. Pack selection uses one library scan
/// for all candidates, then checks pending ownership and retry rules per slot.
struct DemandSlots {
    aired: HashMap<i32, i64>,
    protected: HashSet<i32>,
    available: HashSet<i32>,
}

impl DemandSlots {
    async fn load(db: &SqlitePool, cfg: &config::Config, t: &Target) -> Result<Self, String> {
        let aired = sqlx::query_as(aired_targets(
            "SELECT episode,airing_at FROM aired WHERE series_id=? AND provider_id=?",
        ))
        .bind(t.series_id)
        .bind(t.provider_id)
        .fetch_all(db)
        .await
        .map_err(|e| e.to_string())?;
        let tags = crate::models::episode_tags::get_for_series(db, t.series_id)
            .await
            .map_err(|e| e.to_string())?;
        let release = series::get_by_id(db, t.series_id)
            .await
            .map_err(|e| e.to_string())?
            .filter(|row| row.anilist_id == t.provider_id && row.folder_name == t.folder_name)
            .ok_or("Release identity or folder changed")?;
        let mut slots = media::library_slots(cfg.media_root.clone(), vec![(&release).into()]).await;
        let available = slots
            .remove(&t.folder_name)
            .ok_or("Library files could not be checked completely")?;
        if pending_grabs::has_selection_for_series(db, t.series_id)
            .await
            .map_err(|e| e.to_string())?
        {
            return Err("A download, import, or file selection is already pending".into());
        }
        Ok(Self {
            aired: aired.into_iter().collect(),
            protected: tags
                .into_iter()
                .filter(|(_, tag)| tag.manual_override || tag.state == "grabbed")
                .map(|(episode, _)| episode)
                .collect(),
            available,
        })
    }

    async fn check(
        &self,
        db: &SqlitePool,
        cfg: &config::Config,
        t: &Target,
    ) -> Result<bool, String> {
        if self.aired.get(&t.episode) != Some(&t.airing_at) {
            return Err("Episode identity, airing, or monitoring changed".into());
        }
        if self.protected.contains(&t.episode) {
            return Err(
                "Episode has a manual protection or a recorded download awaiting review".into(),
            );
        }
        if self.available.contains(&t.episode) {
            return Err("Episode is already available on disk".into());
        }
        if has_pending(db, t.series_id, t.episode).await? {
            return Err("A download, import, or file selection is already pending".into());
        }
        retry_allowed(db, cfg, t.series_id, t.episode).await
    }
}

async fn demand(
    db: &SqlitePool,
    cfg: &config::Config,
    t: &Target,
    origin: DemandOrigin,
) -> Result<(), String> {
    origin.check(cfg)?;
    DemandSlots::load(db, cfg, t)
        .await?
        .check(db, cfg, t)
        .await
        .map(|_| ())
}

/// Keep settings in memory, never in an activity record (they contain secrets).
/// A settings or identity change cancels a candidate scored before that change.
pub(crate) struct Demand {
    target: Target,
    origin: DemandOrigin,
    backfill: Vec<Target>,
    settings: Value,
    identity: Value,
    indexers: Value,
    clients: Vec<download_clients::DownloadClientRow>,
    cfs: Arc<Vec<CompiledCustomFormat>>,
}
#[derive(Clone, Copy)]
enum DemandOrigin {
    Scheduled,
    Add,
    LibrarySearch,
}

impl DemandOrigin {
    fn check(self, cfg: &config::Config) -> Result<(), String> {
        match self {
            Self::Scheduled if !enabled(cfg) => {
                Err("Automatic new episode recovery is disabled".into())
            }
            Self::Add if !cfg.auto_grab_on_add || !cfg.post_processing_enabled => {
                Err("Automatic search on add or import is disabled".into())
            }
            Self::LibrarySearch if !cfg.post_processing_enabled => {
                Err("Automatic import is disabled".into())
            }
            _ => Ok(()),
        }
    }
}

pub(crate) async fn indexer_settings(db: &SqlitePool) -> Result<Value, String> {
    let rows = crate::models::indexers::list_all(db)
        .await
        .map_err(|e| e.to_string())?;
    let mut value = serde_json::to_value(rows).map_err(|e| e.to_string())?;
    for row in value.as_array_mut().into_iter().flatten() {
        if let Some(row) = row.as_object_mut() {
            for key in [
                "rss_last_polled_at",
                "rss_last_poll_error",
                "rss_last_item_count",
                "caps_json",
                "caps_refreshed_at",
                "created_at",
                "updated_at",
            ] {
                row.remove(key);
            }
        }
    }
    Ok(value)
}
impl Demand {
    pub(crate) async fn capture(state: &AppState, target: Target) -> Result<Self, String> {
        Self::capture_for(state, target, DemandOrigin::Scheduled).await
    }

    async fn capture_for(
        state: &AppState,
        target: Target,
        origin: DemandOrigin,
    ) -> Result<Self, String> {
        let cfg = config::get_config(&state.db)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("Settings unavailable")?;
        let cfg = crate::services::language_preferences::effective_config(
            &state.db,
            &cfg,
            target.series_id,
        )
        .await?;
        demand(&state.db, &cfg, &target, origin).await?;
        let row = series::get_by_id(&state.db, target.series_id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("Release removed")?;
        if matches!(row.status.as_str(), "FINISHED" | "FINISHED_AIRING") {
            crate::services::source_numbering_grab::reconcile_retired_packs(
                state,
                &row,
                &HashSet::from([target.episode]),
                crate::models::grabbed_torrents::retired_pack::Purpose::MissingEpisode,
            )
            .await;
        }
        Ok(Self {
            settings: serde_json::to_value(cfg).map_err(|e| e.to_string())?,
            identity: serde_json::to_value(row).map_err(|e| e.to_string())?,
            indexers: indexer_settings(&state.db).await?,
            clients: download_clients::list_all(&state.db)
                .await
                .map_err(|e| e.to_string())?,
            cfs: state.custom_formats.read().await.clone(),
            target,
            origin,
            backfill: Vec::new(),
        })
    }
    /// Use the same monitored, aired and currently missing demand for a
    /// completed release added with Search now, independent of RSS.
    pub(crate) async fn for_series_pack(
        state: &AppState,
        cfg: &config::Config,
        detail: &crate::services::anilist::AnimeDetail,
        series_id: i64,
        wanted: &[i32],
        on_add: bool,
    ) -> Result<Option<Self>, String> {
        if !detail.is_finished() || wanted.len() < 2 {
            return Ok(None);
        }
        let candidates: Vec<Target> = sqlx::query_as(aired_targets(
            "SELECT * FROM aired WHERE series_id=? AND provider_id=? ORDER BY episode",
        ))
        .bind(series_id)
        .bind(detail.id)
        .fetch_all(&state.db)
        .await
        .map_err(|e| e.to_string())?;
        let candidates: Vec<_> = candidates
            .into_iter()
            .filter(|target| wanted.contains(&target.episode))
            .collect();
        let Some(first) = candidates.first().filter(|_| candidates.len() >= 2) else {
            return Ok(None);
        };
        let origin = if on_add {
            DemandOrigin::Add
        } else {
            DemandOrigin::LibrarySearch
        };
        let slots = DemandSlots::load(&state.db, cfg, first).await?;
        let mut eligible = None;
        for target in candidates {
            if matches!(slots.check(&state.db, cfg, &target).await, Ok(false)) {
                eligible = Some(target);
                break;
            }
        }
        let Some(target) = eligible else {
            return Ok(None);
        };
        let mut demand = Self::capture_for(state, target, origin).await?;
        let episodes = demand
            .admit_backfill(state, cfg, detail, Some(wanted))
            .await?;
        Ok((!episodes.is_empty()).then_some(demand))
    }

    pub(crate) fn backfill_episodes(&self) -> Vec<i32> {
        self.backfill.iter().map(|target| target.episode).collect()
    }

    pub(crate) fn covers(&self, episode: i32) -> bool {
        self.backfill.iter().any(|t| t.episode == episode)
    }

    /// One due episode can start a pack search for a finished release.
    /// The verified pack can fill other missing slots without a search
    /// for each one. Media-failure retries still use one-file trials.
    pub(crate) async fn admit_backfill(
        &mut self,
        state: &AppState,
        cfg: &config::Config,
        detail: &crate::services::anilist::AnimeDetail,
        wanted: Option<&[i32]>,
    ) -> Result<Vec<i32>, String> {
        self.origin.check(cfg)?;
        if self.settings != serde_json::to_value(cfg).map_err(|e| e.to_string())? {
            return Err("Settings changed before the pack search".into());
        }
        let recently_checked: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM library_activity WHERE series_id=? AND provider_id=?
             AND action=? AND occurred_at>=datetime('now','-1 hour'))",
        )
        .bind(self.target.series_id)
        .bind(self.target.provider_id)
        .bind(PACK_CHECK)
        .fetch_one(&state.db)
        .await
        .map_err(|e| e.to_string())?;
        if recently_checked && !matches!(self.origin, DemandOrigin::LibrarySearch) {
            return Ok(Vec::new());
        }
        let episodes = self
            .select_backfill(state, cfg, detail, wanted, self.target.episode)
            .await?;
        if episodes.is_empty() {
            return Ok(episodes);
        }
        let mut event = library_activity::Event::new(
            format!("recent:pack:{}:{}", detail.id, rand::random::<u64>()),
            PACK_CHECK,
            Some(self.target.series_id),
            &self.target.title,
            "Looking for one verified pack for the missing episodes of a finished release",
        );
        event.provider_id = Some(detail.id);
        event.detail = serde_json::json!({"episodes": episodes}).to_string();
        if !library_activity::try_append(&state.db, event)
            .await
            .map_err(|e| e.to_string())?
        {
            return Err("Could not record automatic season pack check".into());
        }
        Ok(episodes)
    }

    /// Selecting files from an already discovered pack does not issue an indexer search.
    pub(crate) async fn select_backfill(
        &mut self,
        state: &AppState,
        cfg: &config::Config,
        detail: &crate::services::anilist::AnimeDetail,
        wanted: Option<&[i32]>,
        anchor: i32,
    ) -> Result<Vec<i32>, String> {
        self.backfill.clear();
        let total = detail.episodes.unwrap_or_default();
        if !detail.is_finished()
            || self.target.provider_id != detail.id
            || total < 2
            || self.identity["episodes"].as_i64() != Some(i64::from(total))
            || !matches!(
                self.identity["status"].as_str(),
                Some("FINISHED" | "FINISHED_AIRING")
            )
        {
            return Ok(Vec::new());
        }
        let slots = DemandSlots::load(&state.db, cfg, &self.target).await?;
        let mut backfill = Vec::new();
        for (&episode, &airing_at) in &slots.aired {
            if !(1..=total).contains(&episode)
                || wanted.is_some_and(|episodes| !episodes.contains(&episode))
            {
                continue;
            }
            let target = Target {
                episode,
                airing_at,
                ..self.target.clone()
            };
            if matches!(slots.check(&state.db, cfg, &target).await, Ok(false)) {
                backfill.push(target);
            }
        }
        backfill.sort_unstable_by_key(|t| t.episode);
        if backfill.len() < 2 {
            return Ok(Vec::new());
        }
        let Some(target) = backfill.iter().find(|t| t.episode == anchor) else {
            return Ok(Vec::new());
        };
        self.target = target.clone();
        self.backfill = backfill;
        Ok(self.backfill_episodes())
    }

    pub(crate) async fn recheck(
        &self,
        state: &AppState,
        single_episode: Option<i32>,
    ) -> Result<config::Config, String> {
        let cfg = config::get_config(&state.db)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("Settings unavailable")?;
        let cfg = crate::services::language_preferences::effective_config(
            &state.db,
            &cfg,
            self.target.series_id,
        )
        .await?;
        let row = series::get_by_id(&state.db, self.target.series_id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("Release removed")?;
        if self.settings != serde_json::to_value(&cfg).map_err(|e| e.to_string())?
            || self.identity != serde_json::to_value(row).map_err(|e| e.to_string())?
            || self.indexers != indexer_settings(&state.db).await?
            || self.clients
                != download_clients::list_all(&state.db)
                    .await
                    .map_err(|e| e.to_string())?
            || !Arc::ptr_eq(&self.cfs, &state.custom_formats.read().await.clone())
        {
            return Err(
                "Settings or release identity changed during the search; it will be checked again"
                    .into(),
            );
        }
        if let Some(episode) = single_episode {
            // A series search can fall back to a different episode than the
            // one that started the pack check. Validate the actual selection.
            let target = std::iter::once(&self.target)
                .chain(&self.backfill)
                .find(|t| t.episode == episode)
                .ok_or("Episode is outside the original search")?;
            demand(&state.db, &cfg, target, self.origin).await?;
        } else {
            self.origin.check(&cfg)?;
            let slots = DemandSlots::load(&state.db, &cfg, &self.target).await?;
            for t in &self.backfill {
                if slots.check(&state.db, &cfg, t).await? {
                    return Err("An episode now needs a single-file retry".into());
                }
            }
        }
        Ok(cfg)
    }
}

async fn targets(db: &SqlitePool, cfg: &config::Config) -> Result<Vec<Target>, String> {
    crate::models::monitoring::record_aired_slots(db)
        .await
        .map_err(|e| e.to_string())?;
    sqlx::query_as(aired_targets(
        "SELECT * FROM aired a
         ORDER BY COALESCE((SELECT MAX(h.id) FROM library_activity h WHERE h.series_id=a.series_id
          AND h.provider_id=a.provider_id AND h.action=?1 AND json_valid(h.detail)
          AND json_extract(h.detail,'$.episode')=a.episode),0),
          CASE WHEN a.airing_at>=unixepoch('now')-?2 THEN 0 ELSE 1 END,
          a.airing_at DESC,a.series_id,a.episode",
    ))
    .bind(STARTED)
    .bind(i64::from(cfg.recent_episode_search_days.clamp(1, 30)) * 86400)
    .fetch_all(db)
    .await
    .map_err(|e| e.to_string())
}

fn next_target(
    recent: &mut VecDeque<Target>,
    older: &mut VecDeque<Target>,
    checked: usize,
) -> Option<Target> {
    // Reserve every fourth search for older gaps when both queues have work.
    // A skipped slot never spends that queue's share.
    if checked % PRIORITY_SHARE == PRIORITY_SHARE - 1 {
        older.pop_front().or_else(|| recent.pop_front())
    } else {
        recent.pop_front().or_else(|| older.pop_front())
    }
}

pub async fn run_once(state: &AppState, turn: &mut SearchTurn) -> Result<String, String> {
    let _run = RUN_LOCK
        .try_lock()
        .map_err(|_| "Missing episode check is already running")?;
    let started = Instant::now();
    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("Settings unavailable")?;
    if !enabled(&cfg) {
        return Ok("Automatic missing episode recovery is disabled".into());
    }
    let deadline = started + Duration::from_secs(cfg.rss_interval_minutes.clamp(1, 60) as u64 * 60);
    let mut candidates = targets(&state.db, &cfg).await?;
    let series_ids: Vec<_> = candidates
        .iter()
        .map(|t| t.series_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let checks = pacing::history(&state.db, &series_ids)
        .await
        .map_err(|e| e.to_string())?;
    let now = chrono::Utc::now().timestamp();
    let cooldowns = retry::failure_cooldowns(&state.db, &series_ids, now)
        .await
        .map_err(|e| e.to_string())?;
    let provider_ids: Vec<_> = candidates
        .iter()
        .map(|target| target.provider_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let releases = series::get_by_anilist_ids(&state.db, &provider_ids)
        .await
        .map_err(|e| e.to_string())?;
    let inventory = inventory(
        &state.db,
        &cfg.media_root,
        releases.values().map(|s| (s.id, s.into())).collect(),
    )
    .await
    .map_err(|e| e.to_string())?;
    let mut occupied: HashSet<_> = inventory.tags.into_iter().map(|(s, e, _)| (s, e)).collect();
    for (&sid, files) in &inventory.files {
        occupied.extend(media::episode_slots(files).into_iter().map(|ep| (sid, ep)));
    }
    // Count only current gaps, including when every slot is in backoff.
    // The final demand check still re-reads disk and ownership at dispatch.
    let mut deferred = 0;
    let mut incomplete = HashSet::new();
    candidates.retain(|t| {
        if !inventory.files.contains_key(&t.series_id) {
            incomplete.insert(t.series_id);
            return false;
        }
        let key = (t.series_id, t.episode);
        if occupied.contains(&key) {
            return false;
        }
        if checks
            .get(&key)
            .and_then(|check| check.retry_at(t.airing_at))
            .is_some_and(|at| at > now)
        {
            deferred += 1;
            return false;
        }
        true
    });
    let recent_cutoff = now - i64::from(cfg.recent_episode_search_days.clamp(1, 30)) * 86400;
    let (mut recent, mut older): (VecDeque<_>, VecDeque<_>) = candidates
        .into_iter()
        .partition(|t| t.airing_at > 0 && t.airing_at >= recent_cutoff);
    let mut checked = 0;
    let mut queued = 0;
    let mut held = 0;
    let mut errors = 0;
    let mut cooldown_series = HashSet::new();
    let mut pack_checks = HashSet::new();
    // A season can have many due episodes. A metadata timeout should only
    // spend its retry once for this release in this pass.
    let mut pack_timeouts = HashMap::new();
    // One older release can trigger a season search followed by multiple
    // individual fallbacks. Never reuse results for new airings or another pass.
    let mut responses = HashMap::new();
    let mut cooldown_episodes = 0;
    // Complete the admitted search and its history before stopping. Always
    // allow one search so a slow discovery scan cannot prevent progress.
    while checked < PASS_LIMIT
        && !crate::services::shutdown::stopping()
        && (checked == 0 || Instant::now() < deadline)
        && let Some(t) = next_target(&mut recent, &mut older, turn.0)
    {
        if cooldown_series.contains(&t.series_id) {
            continue;
        }
        if has_pending(&state.db, t.series_id, t.episode).await? {
            continue;
        }
        if let Some(cooldown) = cooldowns.releases.get(&t.series_id) {
            let mut event = library_activity::Event::new(
                format!(
                    "recent:cooldown:{}:{}:{}",
                    t.series_id, t.provider_id, cooldown.retry_at
                ),
                COOLDOWN_HELD,
                Some(t.series_id),
                &t.title,
                &cooldown.reason,
            );
            event.provider_id = Some(t.provider_id);
            event.detail = serde_json::json!({"scope":"release","outcome":"held","retry_at":cooldown.retry_at}).to_string();
            library_activity::try_append(&state.db, event)
                .await
                .map_err(|e| e.to_string())?;
            cooldown_series.insert(t.series_id);
            continue;
        }
        if cooldowns
            .episodes
            .get(&(t.series_id, t.episode))
            .is_some_and(|hold| hold.retry_at > now)
        {
            cooldown_episodes += 1;
            continue;
        }
        let key = format!(
            "recent:{}:{}:{}",
            t.provider_id,
            t.episode,
            rand::random::<u64>()
        );
        let mut event = library_activity::Event::new(
            format!("{key}:start"),
            STARTED,
            Some(t.series_id),
            &t.title,
            "Checking a monitored aired episode missing from the library",
        );
        event.provider_id = Some(t.provider_id);
        event.detail = serde_json::json!({"episode":t.episode,"airing_at":t.airing_at}).to_string();
        if !library_activity::try_append(&state.db, event)
            .await
            .map_err(|e| e.to_string())?
        {
            return Err("Could not record automatic episode check".into());
        }
        checked += 1;
        turn.0 = (turn.0 + 1) % PRIORITY_SHARE;
        let check_finished_pack = t.airing_at < recent_cutoff && pack_checks.insert(t.series_id);
        let release = (t.series_id, t.provider_id);
        let shared = if t.airing_at >= recent_cutoff {
            None
        } else if older
            .iter()
            .any(|other| (other.series_id, other.provider_id) == release)
        {
            Some(Arc::clone(
                responses
                    .entry(release)
                    .or_insert_with(ProviderResponses::for_recovery),
            ))
        } else {
            // Drop this release's data after its last gap. A lone gap can
            // also reuse the initial pack lookup in its own fallback.
            Some(
                responses
                    .remove(&release)
                    .unwrap_or_else(ProviderResponses::for_recovery),
            )
        };
        let (outcome, search) = crate::services::auto_search::evidence::capture(
            crate::handlers::library::search::run_recent_missing_target(
                state,
                t.clone(),
                check_finished_pack,
                checks.contains_key(&(t.series_id, t.episode)),
                shared,
                pack_timeouts.entry(release).or_default(),
            ),
        )
        .await;
        let (status, reason) = match outcome {
            Ok(report) if !report.grabbed.is_empty() => {
                queued += 1;
                (
                    "queued",
                    format!(
                        "{} release queued; awaiting download and verified import",
                        report.grabbed.len()
                    ),
                )
            }
            Ok(report) => {
                held += 1;
                (
                    "held",
                    report
                        .skipped
                        .into_iter()
                        .chain(report.notes)
                        .collect::<Vec<_>>()
                        .join("; "),
                )
            }
            Err(reason) => {
                errors += 1;
                ("error", reason)
            }
        };
        let mut event = library_activity::Event::new(
            format!("{key}:finish"),
            FINISHED,
            Some(t.series_id),
            &t.title,
            &reason,
        );
        event.provider_id = Some(t.provider_id);
        let mut detail = serde_json::to_value(pacing::check_detail(
            &t,
            status,
            &reason,
            checks.get(&(t.series_id, t.episode)),
            chrono::Utc::now().timestamp(),
        ))
        .map_err(|e| e.to_string())?;
        detail["search"] = serde_json::json!(search);
        event.detail = detail.to_string();
        if !library_activity::try_append(&state.db, event)
            .await
            .map_err(|e| e.to_string())?
        {
            return Err("Could not record automatic episode outcome".into());
        }
    }
    let mut summary = format!(
        "Checked {checked} missing episodes: {queued} queued, {held} held, {errors} errors. Queued releases still require verified import."
    );
    if crate::services::shutdown::stopping() && (!recent.is_empty() || !older.is_empty()) {
        summary.push_str(" Search interrupted by shutdown.");
    }
    if !incomplete.is_empty() {
        summary.push_str(&format!(
            " Incomplete library scans for {} release(s).",
            incomplete.len()
        ));
    }
    if deferred > 0 {
        let noun = if deferred == 1 { "episode" } else { "episodes" };
        summary.push_str(&format!(
            " Skipped individual searches for {deferred} {noun} in retry backoff."
        ));
    }
    if cooldown_episodes > 0 {
        let noun = if cooldown_episodes == 1 {
            "episode"
        } else {
            "episodes"
        };
        summary.push_str(&format!(" Hourly retry held {cooldown_episodes} {noun}."));
    }
    if !cooldown_series.is_empty() {
        let count = cooldown_series.len();
        let noun = if count == 1 { "release" } else { "releases" };
        summary.push_str(&format!(" Retry cooldown held {count} {noun}."));
    }
    if errors > 0 {
        Err(summary)
    } else {
        Ok(summary)
    }
}

#[cfg(test)]
mod tests;
