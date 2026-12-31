//! The Wanted page: Sonarr's Wanted → Missing / Quality cutoff unmet across
//! the whole library, with "search selected" / "search all".
//!
//! **Missing** is every aired, monitored episode of a monitored series
//! with no file on disk or active download. A complete library scan
//! supersedes historical completion tags. **Cutoff
//! unmet** is every file on disk below the quality cutoff for a series
//! that allows upgrades, the exact list the daily upgrade sweep would
//! target (`auto_search::build_upgrade_targets`). Both are computed on
//! request from the disk scan and the tag table; nothing is cached.
//!
//! The search runs the series' own auto-search (missing episodes plus
//! upgrade targets, batch probing included) one series at a time in a
//! detached task under `WANTED_SEARCH_LOCK`, reporting through the
//! sticky progress toast. Sonarr groups the same way: a season search
//! when several episodes of one season are missing, an episode search
//! otherwise; here the per-series auto-search makes that choice.

pub mod history;
mod transfers;
use transfers::Transfers;

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use askama::Template;
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{Html, IntoResponse, Response},
};
use axum_htmx::{HxBoosted, HxRequest};
use chrono::{DateTime, Utc};
use serde::Deserialize;

use crate::AppState;
use crate::models::log::LogCategory;
use crate::models::{
    config, edition_review, episode_airings, episode_tags, local_metadata, monitoring, series,
};
use crate::services::recent_episodes::{self, RetryStatus, RetryTiming};
use crate::services::source::{self, Resolution};
use crate::services::upgrade::outcomes;
use crate::services::{auto_search, logger, media, naming, progress};

/// Most series ids one search request may carry; a library is the
/// natural ceiling and the lookups run one per id.
const MAX_SEARCH_IDS: usize = 5_000;

/// Episode chips rendered per Wanted row before the rest collapses into
/// a "+N more" chip. Two rows of chips at desktop width; a series that
/// wants a hundred episodes is a batch case and the count beside the
/// buttons already says how many.
pub const SLOT_CHIPS_SHOWN: usize = 24;

/// One search at a time: a second "search all" while one runs is
/// refused with 409 rather than queued behind it.
pub static WANTED_SEARCH_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

/// One episode slot on the page.
#[derive(Clone, Debug, serde::Serialize)]
pub struct WantedSlot {
    pub episode: i32,
    /// `E05`.
    pub label: String,
    /// The file's quality for a cutoff-unmet slot, empty for missing.
    pub quality: String,
}

/// One series on the page with the slots it wants.
#[derive(Clone, Debug, serde::Serialize)]
pub struct WantedRow {
    pub series_id: i64,
    pub anilist_id: i64,
    pub title: String,
    pub cover_url: String,
    pub slots: Vec<WantedSlot>,
    #[serde(skip)]
    recovery: Vec<WantedRecovery>,
}

impl WantedRow {
    pub fn count(&self) -> usize {
        self.slots.len()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct WantedRecovery {
    pub(crate) episodes: String,
    pub(crate) reason: String,
    pub(crate) label: &'static str,
    pub(crate) after: Option<DateTime<Utc>>,
}

pub(crate) fn recovery_episode_label(episodes: &[i32]) -> String {
    episodes
        .chunk_by(|first, next| first.checked_add(1) == Some(*next))
        .map(|range| match range {
            [one] => format!("E{one:02}"),
            [first, .., last] => format!("E{first:02}-E{last:02}"),
            [] => unreachable!("chunk_by never yields an empty range"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn attach_recovery(rows: &mut [WantedRow], statuses: &HashMap<(i64, i32), RetryStatus>) {
    for row in rows {
        row.recovery =
            recovery_groups(row.series_id, row.slots.iter().map(|s| s.episode), statuses);
    }
}

/// Episodes arrive in ascending order from both Wanted and the franchise inventory.
pub(crate) fn recovery_groups(
    series_id: i64,
    episodes: impl Iterator<Item = i32>,
    statuses: &HashMap<(i64, i32), RetryStatus>,
) -> Vec<WantedRecovery> {
    let mut groups = HashMap::<_, Vec<i32>>::new();
    for episode in episodes {
        let Some(status) = statuses.get(&(series_id, episode)) else {
            groups
                .entry(("", "Automatic check details unavailable", None))
                .or_default()
                .push(episode);
            continue;
        };
        let (label, after) = match status.timing {
            RetryTiming::After(at) => match DateTime::from_timestamp(at, 0) {
                Some(time) => ("Retry after", Some(time)),
                None => ("Retry time unavailable", None),
            },
            RetryTiming::NextPass => ("Eligible for the next automatic pass", None),
            RetryTiming::Checking => ("Automatic check in progress", None),
            RetryTiming::Blocked => ("No automatic retry scheduled", None),
        };
        groups
            .entry((status.reason.as_str(), label, after))
            .or_default()
            .push(episode);
    }
    let mut groups: Vec<_> = groups.into_iter().collect();
    // Show reasons from previous checks ahead of episodes waiting for a first check.
    groups.sort_by_key(|((reason, _, _), episodes)| (reason.is_empty(), episodes[0]));
    groups
        .into_iter()
        .map(|((reason, label, after), episodes)| WantedRecovery {
            episodes: recovery_episode_label(&episodes),
            reason: reason.to_string(),
            label,
            after,
        })
        .collect()
}

fn attach_upgrade_outcomes(
    rows: &mut [WantedRow],
    statuses: &HashMap<(i64, i32), outcomes::Status>,
    reviews: &[edition_review::OpenEpisode],
) {
    let reviews: HashSet<_> = reviews
        .iter()
        .map(|review| (review.series_id, review.episode))
        .collect();
    for row in rows {
        let mut groups = HashMap::<_, Vec<i32>>::new();
        for slot in &row.slots {
            let key = (row.series_id, slot.episode);
            let status = statuses
                .get(&key)
                .filter(|status| status.provider_id == row.anilist_id);
            let group = if reviews.contains(&key) {
                ("Edition review required", "", None)
            } else if let Some(status) = status {
                (
                    "Last automatic upgrade check",
                    status.reason.as_str(),
                    Some(status.checked_at),
                )
            } else {
                continue;
            };
            groups.entry(group).or_default().push(slot.episode);
        }
        let mut groups: Vec<_> = groups.into_iter().collect();
        groups.sort_by_key(|(_, episodes)| episodes[0]);
        row.recovery = groups
            .into_iter()
            .map(|((label, reason, after), episodes)| WantedRecovery {
                episodes: recovery_episode_label(&episodes),
                reason: reason.to_string(),
                label,
                after,
            })
            .collect();
    }
}

/// Missing rows from the library-wide inputs. Pure, so the rule is
/// testable without a database: a series is included when its monitor
/// mode is not `none`; an episode when it is monitored, has aired
/// (calendar time, episode date, then the historic aired count or
/// episode total), is not on disk (season 1 or unseasoned files
/// only, the library card rule), is not a completed tag row, and is
/// not a `grabbed` tag row (downloading). Titles follow
/// `title_language` like every other page.
///
/// Episode-specific dates override estimates from the aired count.
pub fn build_missing_rows(
    library: &[series::Series],
    disk: &HashMap<i64, Vec<media::EpisodeFile>>,
    tag_rows: &[(i64, i32, String)],
    aired: &HashMap<i64, i64>,
    precise_airings: &HashMap<(i64, i32), bool>,
    monitored: &HashMap<i64, HashSet<i32>>,
    title_language: &str,
) -> Vec<WantedRow> {
    let mut completed: HashMap<i64, HashSet<i32>> = HashMap::new();
    let mut grabbed: HashMap<i64, HashSet<i32>> = HashMap::new();
    for (sid, ep, state) in tag_rows {
        if state == "grabbed" {
            grabbed.entry(*sid).or_default().insert(*ep);
        } else {
            completed.entry(*sid).or_default().insert(*ep);
        }
    }
    let mut rows = Vec::new();
    for s in library {
        if s.monitor_mode == "none"
            || matches!(
                s.status.as_str(),
                "NOT_YET_RELEASED" | "NOT_YET_AIRED" | "UNRELEASED" | "UPCOMING"
            )
        {
            continue;
        }
        // Includes confirmed calendar slots for all-mode releases whose
        // total is still unknown. No remaining monitored demand means skip.
        let Some(monitored_eps) = monitored.get(&s.id) else {
            continue;
        };
        let total = i64::from(s.episodes.unwrap_or(0));
        let bound = match aired.get(&s.id) {
            _ if matches!(s.status.as_str(), "FINISHED" | "FINISHED_AIRING") && total > 0 => total,
            Some(&n) if n > 0 => n,
            _ => total,
        };
        let mut have: HashSet<i32> = HashSet::new();
        if let Some(files) = disk.get(&s.id) {
            for f in files {
                if f.episode_number <= 0 {
                    continue;
                }
                if total > 0 && matches!(f.season_number, Some(n) if n != 1) {
                    continue;
                }
                have.extend(f.episodes());
            }
        }
        if let Some(eps) = completed.get(&s.id) {
            have.extend(eps);
        }
        let downloading = grabbed.get(&s.id);
        let mut wanted: Vec<i32> = monitored_eps
            .iter()
            .copied()
            .filter(|ep| {
                *ep >= 1
                    && precise_airings
                        .get(&(s.id, *ep))
                        .copied()
                        .unwrap_or(i64::from(*ep) <= bound)
            })
            .filter(|ep| !have.contains(ep))
            .filter(|ep| !downloading.is_some_and(|d| d.contains(ep)))
            .collect();
        if wanted.is_empty() {
            continue;
        }
        wanted.sort_unstable();
        rows.push(WantedRow {
            series_id: s.id,
            anilist_id: s.anilist_id,
            title: naming::SeriesNames::from_series(s).preferred_title(title_language),
            cover_url: s.cover_url.clone(),
            slots: wanted
                .into_iter()
                .map(|ep| WantedSlot {
                    episode: ep,
                    label: format!("E{ep:02}"),
                    quality: String::new(),
                })
                .collect(),
            recovery: Vec::new(),
        });
    }
    rows.sort_by_key(|r| r.title.to_lowercase());
    rows
}

/// Cutoff-unmet rows: the upgrade sweep's targets, per series that
/// allows upgrades, with the file's current quality on each slot. An
/// episode whose tag row is `grabbed` has an upgrade downloading and
/// leaves the list, as a missing episode does. Pure: the tag rows
/// come in (`tags_by_series`), so the page loads them once for the
/// library and the search menu once for its series.
fn build_cutoff_rows(
    cfg: &config::Config,
    library: &[series::Series],
    disk: &HashMap<i64, Vec<media::EpisodeFile>>,
    tags_by_series: &HashMap<i64, HashMap<i32, episode_tags::EpisodeQualityTag>>,
    observations: &HashMap<i64, HashMap<i32, crate::services::media_requirements::Observed>>,
) -> Vec<WantedRow> {
    let requirements = crate::services::media_requirements::Policy::from_config(cfg);
    let (cutoff_source, cutoff_is_remux, cutoff_is_bdmv) =
        source::parse_cutoff_source(&cfg.cutoff_source);
    let cutoff_resolution = Resolution::from_str(&cfg.cutoff_resolution);
    let empty = HashMap::new();
    let mut rows = Vec::new();
    for s in library {
        if !s.allow_upgrades {
            continue;
        }
        let Some(files) = disk.get(&s.id).filter(|f| !f.is_empty()) else {
            continue;
        };
        let tags = tags_by_series.get(&s.id).unwrap_or(&empty);
        let on_disk: Vec<i32> = files.iter().flat_map(|f| f.episodes()).collect();
        let targets = if requirements.enabled {
            let empty_observations = HashMap::new();
            auto_search::build_requirements_upgrade_targets(
                files,
                &on_disk,
                tags,
                &requirements,
                observations.get(&s.id).unwrap_or(&empty_observations),
            )
        } else {
            auto_search::build_upgrade_targets(
                files,
                &on_disk,
                cutoff_source,
                cutoff_resolution,
                cutoff_is_remux,
                cutoff_is_bdmv,
                tags,
            )
        };
        let slots: Vec<WantedSlot> = targets
            .into_iter()
            .filter_map(|(t, existing)| match t {
                auto_search::SearchTarget::Episode(ep) => Some(WantedSlot {
                    episode: ep,
                    label: format!("E{ep:02}"),
                    quality: if requirements.enabled {
                        observations
                            .get(&s.id)
                            .and_then(|files| files.get(&ep))
                            .map(|file| {
                                format!(
                                    "{} · required selectable subtitles {}",
                                    file.resolution.as_str(),
                                    if file.subtitles_satisfied {
                                        "present"
                                    } else {
                                        "unverified or missing"
                                    }
                                )
                            })
                            .unwrap_or_else(|| existing.label())
                    } else {
                        existing.label()
                    },
                }),
                auto_search::SearchTarget::Single => None,
            })
            .collect();
        if slots.is_empty() {
            continue;
        }
        rows.push(WantedRow {
            series_id: s.id,
            anilist_id: s.anilist_id,
            title: naming::SeriesNames::from_series(s).preferred_title(&cfg.title_language),
            cover_url: s.cover_url.clone(),
            slots,
            recovery: Vec::new(),
        });
    }
    rows.sort_by_key(|r| r.title.to_lowercase());
    rows
}

async fn observe_library(
    state: &AppState,
    configs: &HashMap<i64, config::Config>,
    library: &[series::Series],
    disk: &HashMap<i64, Vec<media::EpisodeFile>>,
) -> HashMap<i64, HashMap<i32, crate::services::media_requirements::Observed>> {
    use futures_util::{StreamExt, stream};
    // Own each job's inputs so the buffered futures also satisfy the
    // HTTP handlers' Send requirement across their entire lifetime.
    let jobs: Vec<_> = library
        .iter()
        .filter(|series| series.allow_upgrades)
        .filter_map(|series| {
            let cfg = configs
                .get(&series.id)
                .filter(|cfg| cfg.media_requirements_enabled)?;
            disk.get(&series.id).map(|files| {
                (
                    series.id,
                    series.folder_name.clone(),
                    files.clone(),
                    cfg.clone(),
                )
            })
        })
        .collect();
    let db = state.db.clone();
    stream::iter(jobs)
        .map(move |(series_id, folder_name, files, cfg)| {
            let db = db.clone();
            async move {
                let observations = crate::services::media_requirements::observe_wanted_files(
                    &db,
                    &cfg,
                    &folder_name,
                    &files,
                )
                .await;
                (series_id, observations)
            }
        })
        .buffer_unordered(4)
        .collect()
        .await
}

async fn effective_cutoff_rows(
    state: &AppState,
    cfg: &config::Config,
    library: &[series::Series],
    disk: &HashMap<i64, Vec<media::EpisodeFile>>,
    tags: &HashMap<i64, HashMap<i32, episode_tags::EpisodeQualityTag>>,
) -> Vec<WantedRow> {
    let ids: Vec<_> = library.iter().map(|release| release.id).collect();
    let configs =
        match crate::services::language_preferences::resolve_snapshot(&state.db, cfg, &ids).await {
            Ok(value) => value
                .into_iter()
                .filter_map(|(id, p)| p.ok().map(|p| (id, p.config)))
                .collect(),
            Err(reason) => {
                logger::warn(
                    &state.db,
                    LogCategory::Library,
                    "Wanted check held: release language settings unavailable",
                    &reason,
                )
                .await;
                return Vec::new();
            }
        };
    let observed = observe_library(state, &configs, library, disk).await;
    let mut rows = Vec::new();
    for release in library {
        if let Some(cfg) = configs.get(&release.id) {
            rows.extend(build_cutoff_rows(
                cfg,
                std::slice::from_ref(release),
                disk,
                tags,
                &observed,
            ));
        }
    }
    rows.sort_by_key(|row| row.title.to_lowercase());
    rows
}

#[derive(Deserialize, Default)]
pub struct WantedQuery {
    pub tab: Option<String>,
}

/// `missing` unless the query says `cutoff`.
fn tab_name(tab: Option<&str>) -> String {
    match tab {
        Some("cutoff") => "cutoff".to_string(),
        _ => "missing".to_string(),
    }
}

#[derive(Default)]
struct WantedRows {
    rows: Vec<WantedRow>,
    incomplete: bool,
}

/// Both the tab and the single-release menu use the same inventory. Scope
/// the menu's metadata queries and disk reads to just the selected release.
async fn rows_for(
    state: &AppState,
    cfg: &config::Config,
    library: &[series::Series],
    tab: &str,
) -> Result<WantedRows, sqlx::Error> {
    let folders: Vec<(i64, media::LibraryFolder)> = library
        .iter()
        .filter(|s| !s.folder_name.is_empty())
        .map(|s| (s.id, s.into()))
        .collect();
    let db = &state.db;
    let single = match library {
        [s] => Some(s.id),
        _ => None,
    };
    if tab == "cutoff" {
        let disk = media::scan_series_folders_batch(&cfg.media_root, folders).await;
        let tags = match single {
            Some(id) => HashMap::from([(id, episode_tags::get_for_series(db, id).await?)]),
            None => episode_tags::get_for_all_series(db).await?,
        };
        return Ok(WantedRows {
            rows: effective_cutoff_rows(state, cfg, library, &disk, &tags).await,
            incomplete: false,
        });
    }
    let (aired, dates, inventory, mut monitored) = tokio::try_join!(
        async {
            match single {
                Some(id) => Ok(HashMap::from([(
                    id,
                    local_metadata::aired_episode_count(db, id).await?,
                )])),
                None => local_metadata::aired_episode_counts(db).await,
            }
        },
        episode_airings::aired_by_episode(db, single),
        recent_episodes::inventory(db, &cfg.media_root, folders),
        async {
            match single {
                Some(id) => Ok(HashMap::from([(
                    id,
                    monitoring::get_monitored_episode_numbers(db, id)
                        .await?
                        .into_iter()
                        .collect(),
                )])),
                None => monitoring::get_monitored_all_series(db).await,
            }
        },
    )?;
    // Without a configured library the catalog still works from tags. Once
    // configured, unreadable folders must never look like verified gaps.
    let mut incomplete = false;
    if !cfg.media_root.is_empty() {
        for s in library {
            if s.monitor_mode != "none"
                && !inventory.files.contains_key(&s.id)
                && monitored.remove(&s.id).is_some_and(|eps| !eps.is_empty())
            {
                incomplete = true;
            }
        }
    }
    Ok(WantedRows {
        rows: build_missing_rows(
            library,
            &inventory.files,
            &inventory.tags,
            &aired,
            &dates,
            &monitored,
            &cfg.title_language,
        ),
        incomplete,
    })
}

#[derive(Deserialize)]
pub struct SearchMenuQuery {
    pub series_id: i64,
    pub tab: Option<String>,
}

#[derive(Template)]
#[template(path = "partials/wanted/isearch_menu.html")]
struct WantedSearchMenu {
    episodes: Vec<i32>,
    episodes_csv: String,
    /// `Episodes 3-11` / `Episodes 3, 5, 7` / `All 9 wanted episodes`.
    range_label: String,
    /// `episodes` when more than one is wanted, else `episode`.
    default_choice: &'static str,
    default_label: String,
}

/// `Episode 5` for one, `Episodes 3-11` for a run, `Episodes 3, 5, 7`
/// for a few, else `All 9 wanted episodes`.
fn wanted_range_label(episodes: &[i32]) -> String {
    match episodes {
        [] => String::new(),
        [one] => format!("Episode {one}"),
        [first, .., last] if (last - first) as usize == episodes.len() - 1 => {
            format!("Episodes {first}-{last}")
        }
        few if few.len() <= 4 => format!(
            "Episodes {}",
            few.iter()
                .map(|e| e.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        many => format!("All {} wanted episodes", many.len()),
    }
}

/// `GET /wanted/search-menu?series_id=&tab=`: the interactive search
/// modal's "Search for" dropdown for one series, rendered here rather
/// than built from `<option>`s so it wears Ryokan's own control recipe
/// and scrolls inside itself on a phone. Batch releases first, then the
/// whole wanted set as one episode-set search, then each episode. The
/// default pick is the set (the one episode when only one is wanted),
/// so batches show up only when asked for.
pub async fn search_menu(
    State(state): State<AppState>,
    Query(q): Query<SearchMenuQuery>,
) -> Result<Html<String>, (StatusCode, String)> {
    let tab = tab_name(q.tab.as_deref());
    let cfg = config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let series = series::get_by_id(&state.db, q.series_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or((StatusCode::NOT_FOUND, "Series not found".to_string()))?;
    let Ok(WantedRows {
        rows,
        incomplete: false,
    }) = rows_for(&state, &cfg, std::slice::from_ref(&series), &tab).await
    else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "Could not check the library. Try again after the next scan.".to_owned(),
        ));
    };
    let Some(row) = rows.into_iter().next() else {
        return Err((
            StatusCode::NOT_FOUND,
            "Nothing is wanted for this series on this tab.".to_string(),
        ));
    };
    let episodes: Vec<i32> = row.slots.iter().map(|s| s.episode).collect();
    let range_label = wanted_range_label(&episodes);
    let default_choice = if episodes.len() > 1 {
        "episodes"
    } else {
        "episode"
    };
    let tmpl = WantedSearchMenu {
        episodes_csv: episodes
            .iter()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
            .join(","),
        episodes,
        default_label: range_label.clone(),
        range_label,
        default_choice,
    };
    tmpl.render()
        .map(Html)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

#[derive(Template)]
#[template(path = "wanted.html")]
struct WantedPageTemplate {
    page: String,
    title_language: String,
    tab: String,
    rows: Vec<WantedRow>,
    provider_ratings: HashMap<i64, i32>,
    library_is_empty: bool,
    /// `config.grab_preview_mode`, for the interactive search modal's
    /// batch grabs: `never` skips the file picker, as on the series page.
    grab_preview_mode: String,
    requirements_enabled: bool,
    inventory_incomplete: bool,
    recovery_unavailable: bool,
    transfers: Transfers,
}

#[derive(Template)]
#[template(path = "partials/wanted/list.html")]
struct WantedListPartial {
    tab: String,
    rows: Vec<WantedRow>,
    provider_ratings: HashMap<i64, i32>,
    library_is_empty: bool,
    requirements_enabled: bool,
    inventory_incomplete: bool,
    recovery_unavailable: bool,
    transfers: Transfers,
}

/// `GET /wanted?tab=missing|cutoff`. An HTMX (non-boost) request gets
/// the list partial for the tab swap; anything else the full page.
pub async fn page(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    HxBoosted(is_boosted): HxBoosted,
    Query(q): Query<WantedQuery>,
) -> Html<String> {
    crate::handlers::navigation_timing::mark("setup");
    let tab = tab_name(q.tab.as_deref());
    let cfg = config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let library = series::get_all(&state.db).await;
    let load_failed = library.is_err();
    let library = library.unwrap_or_default();
    let library_is_empty = library.is_empty();
    crate::handlers::navigation_timing::mark("catalog");
    let (result, transfers) = tokio::join!(
        rows_for(&state, &cfg, &library, &tab),
        transfers::load(&state.db, &cfg, &library)
    );
    let WantedRows {
        mut rows,
        incomplete,
    } = result.unwrap_or_else(|error| {
        tracing::warn!(%error, "Could not load Wanted inventory");
        WantedRows {
            incomplete: true,
            ..Default::default()
        }
    });
    let inventory_incomplete = incomplete || load_failed;
    let provider_ids: Vec<_> = rows
        .iter()
        .map(|row| row.anilist_id)
        .chain(transfers.rows.iter().map(|job| job.anilist_id))
        .collect();
    let provider_ratings =
        super::library::summary::provider_ratings(&state.db, &provider_ids).await;
    crate::handlers::navigation_timing::mark("inventory");
    let mut recovery_unavailable = false;
    if !rows.is_empty() {
        let series_ids: Vec<_> = rows.iter().map(|row| row.series_id).collect();
        if tab == "missing" {
            match recent_episodes::retry_statuses(&state.db, &cfg, &series_ids).await {
                Ok(statuses) => attach_recovery(&mut rows, &statuses),
                Err(_) => recovery_unavailable = true,
            }
        } else {
            let (statuses, reviews) = tokio::join!(
                outcomes::latest(&state.db, &series_ids),
                edition_review::open_episodes(&state.db),
            );
            recovery_unavailable = statuses.is_err() || reviews.is_err();
            attach_upgrade_outcomes(
                &mut rows,
                &statuses.unwrap_or_default(),
                &reviews.unwrap_or_default(),
            );
        }
    }
    crate::handlers::navigation_timing::mark("recovery");
    if is_htmx && !is_boosted {
        let partial = WantedListPartial {
            tab,
            rows,
            provider_ratings,
            library_is_empty,
            requirements_enabled: cfg.media_requirements_enabled,
            inventory_incomplete,
            recovery_unavailable,
            transfers,
        };
        return Html(partial.render().unwrap_or_default());
    }
    let tmpl = WantedPageTemplate {
        page: "wanted".to_string(),
        title_language: cfg.title_language.clone(),
        tab,
        rows,
        provider_ratings,
        library_is_empty,
        grab_preview_mode: cfg.grab_preview_mode.clone(),
        requirements_enabled: cfg.media_requirements_enabled,
        inventory_incomplete,
        recovery_unavailable,
        transfers,
    };
    Html(tmpl.render().unwrap_or_default())
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct WantedSearchRequest {
    /// Library series ids (`series.id`), searched in the order given.
    pub series_ids: Vec<i64>,
    /// `missing` (default) or `cutoff`. The cutoff tab's search builds
    /// its upgrade targets from every file on disk, not only the
    /// monitored episodes, so it can reach what the tab lists.
    #[serde(default)]
    pub tab: Option<String>,
}

/// `POST /api/wanted/search?progress_id=<id>`: run each series' own
/// auto-search (missing monitored episodes plus upgrade targets), one
/// series at a time, in a detached task. Returns as soon as the task
/// is queued; progress arrives on the sticky toast.
#[utoipa::path(
    post,
    path = "/api/wanted/search",
    tag = "Library",
    summary = "Search for the wanted episodes of the given series",
    description = "Runs each series' auto-search one after another in the background. Pass ?progress_id= to follow it on /api/progress/{id}. 409 when a wanted search is already running.",
    request_body = WantedSearchRequest,
    responses(
        (status = 202, description = "Search queued", body = serde_json::Value),
        (status = 409, description = "A wanted search is already running", body = serde_json::Value),
    ),
)]
pub async fn search(
    State(state): State<AppState>,
    Query(q): Query<crate::handlers::library::search::AutoSearchQuery>,
    Json(req): Json<WantedSearchRequest>,
) -> Response {
    if req.series_ids.len() > MAX_SEARCH_IDS {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "message": format!("At most {MAX_SEARCH_IDS} series per search.")
            })),
        )
            .into_response();
    }
    // The lock first, so a refused request registers no progress job;
    // then the job, before any lookup, so the toast's stream finds it
    // (the page opens the stream as it sends the request).
    let Ok(guard) = WANTED_SEARCH_LOCK.try_lock() else {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "ok": false,
                "message": "A wanted search is already running. Wait for it to finish."
            })),
        )
            .into_response();
    };
    let handle = match progress::sanitize_progress_id(q.progress_id.as_deref()) {
        Some(id) => Some(state.progress.register(id).await),
        None => None,
    };
    let include_disk_upgrades = req.tab.as_deref() == Some("cutoff");
    let mut seen: HashSet<i64> = HashSet::new();
    let mut targets: Vec<(i64, String)> = Vec::new();
    for id in req.series_ids {
        if !seen.insert(id) {
            continue;
        }
        // The library id: `auto_search_series` reads an id as an
        // internal one first, so the AniList id passed here searched
        // (and grabbed for) whichever series had that internal id.
        if let Ok(Some(row)) = series::get_by_id(&state.db, id).await {
            targets.push((row.id, row.title));
        }
    }
    if targets.is_empty() {
        if let Some(h) = &handle {
            h.emit("done", "error", "No series to search", None, true)
                .await;
        }
        drop(guard);
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "message": "No series to search."})),
        )
            .into_response();
    }
    let queued = targets.len();
    let state_for_task = state.clone();
    crate::services::shutdown::spawn(async move {
        let _guard = guard;
        let state = state_for_task;
        let total = targets.len();
        let handle_for_loop = handle.clone();
        let state_for_loop = state.clone();
        // The loop runs in its own task so a panic inside one series'
        // search still ends with a terminal event: a toast with no
        // end would spin forever and its job would never be swept.
        let loop_task = tokio::spawn(async move {
            let state = state_for_loop;
            let handle = handle_for_loop;
            let mut grabbed = 0usize;
            let mut errors = 0usize;
            for (i, (series_id, title)) in targets.into_iter().enumerate() {
                if crate::services::shutdown::stopping() {
                    break;
                }
                if let Some(h) = &handle {
                    h.emit(
                        "search",
                        "info",
                        format!("Searching {title}"),
                        Some(format!("{} of {total}", i + 1)),
                        false,
                    )
                    .await;
                }
                // Not wrapped in `progress::scope` on purpose: the
                // series search's own `progress::emit` calls (its
                // terminal "done" included) are no-ops here, so only
                // this task writes to the toast.
                let result = crate::handlers::library::search::auto_search_series(
                    State(state.clone()),
                    Path(series_id),
                    Query(crate::handlers::library::search::AutoSearchQuery {
                        progress_id: None,
                        include_disk_upgrades,
                        by: None,
                    }),
                )
                .await;
                match result {
                    Ok(report) => grabbed += report.0.grabbed.len(),
                    Err((_, e)) => {
                        errors += 1;
                        logger::warn(
                            &state.db,
                            LogCategory::AutoSearch,
                            &format!("Wanted search: '{title}' failed"),
                            &e,
                        )
                        .await;
                    }
                }
            }
            (grabbed, errors)
        });
        let (summary, kind) = match loop_task.await {
            Ok((grabbed, _)) if crate::services::shutdown::stopping() => (
                format!("Search interrupted by shutdown after {grabbed} grabs"),
                "warn",
            ),
            Ok((grabbed, errors)) => {
                let summary = format!(
                    "Searched {total} series, grabbed {grabbed} release{}{}",
                    if grabbed == 1 { "" } else { "s" },
                    if errors > 0 {
                        format!(", {errors} failed")
                    } else {
                        String::new()
                    }
                );
                let kind = if errors == total {
                    "error"
                } else if errors == 0 {
                    "success"
                } else {
                    "warn"
                };
                (summary, kind)
            }
            Err(join_error) => (
                format!("Wanted search stopped early: {join_error}"),
                "error",
            ),
        };
        if kind == "error" {
            logger::error(&state.db, LogCategory::AutoSearch, &summary, "").await;
        } else {
            logger::info(&state.db, LogCategory::AutoSearch, &summary, "").await;
        }
        if let Some(h) = &handle {
            h.emit("done", kind, summary, None, true).await;
        }
    });
    (
        StatusCode::ACCEPTED,
        Json(serde_json::json!({"ok": true, "queued": queued})),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn wanted_http_handlers_keep_send_futures() {
        fn assert_send<T: Send>(_: T) {}
        let state = crate::test_support::build_test_app_state(
            crate::test_support::in_memory_pool().await,
            None,
        );
        assert_send(page(
            State(state.clone()),
            HxRequest(false),
            HxBoosted(false),
            Query(WantedQuery::default()),
        ));
        assert_send(search_menu(
            State(state),
            Query(SearchMenuQuery {
                series_id: 1,
                tab: Some("cutoff".into()),
            }),
        ));
    }

    fn show(id: i64, monitor_mode: &str, episodes: Option<i32>, status: &str) -> series::Series {
        series::Series {
            is_adult: false,
            id,
            anilist_id: id * 10,
            mal_id: None,
            title: format!("Show {id}"),
            title_romaji: String::new(),
            title_english: String::new(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "TV".to_string(),
            status: status.to_string(),
            episodes,
            season_year: None,
            end_year: None,
            folder_name: format!("Show {id}"),
            monitor_mode: monitor_mode.to_string(),
            allow_upgrades: true,
            allow_pt_upgrades: false,
            custom_query_tokens: String::new(),
            restrict_to_uploader: String::new(),
            alternate_titles: String::new(),
            cumulative_prior_episodes: 0,
            monitor_mode_manual_override: false,
            user_score: None,
            added_at: String::new(),
        }
    }

    fn file(ep: i32, last: i32, season: Option<i32>) -> media::EpisodeFile {
        media::EpisodeFile {
            filename: format!("Show - S01E{ep:02}.mkv"),
            episode_number: ep,
            episode_last: last,
            season_number: season,
            quality: String::new(),
            size_bytes: 1,
            size_display: String::new(),
            modified_secs: None,
            is_special: false,
        }
    }

    #[test]
    fn requirement_rows_follow_actual_deficits_and_the_series_switch() {
        use crate::services::media_requirements::Observed;
        let cfg = config::Config {
            media_requirements_enabled: true,
            ..Default::default()
        };
        let mut disabled = show(2, "all", Some(2), "FINISHED");
        disabled.allow_upgrades = false;
        let library = vec![show(1, "all", Some(4), "FINISHED"), disabled];
        let disk = HashMap::from([
            (
                1,
                vec![
                    file(1, 1, Some(1)),
                    file(2, 2, Some(1)),
                    file(3, 3, Some(1)),
                    file(4, 4, Some(1)),
                ],
            ),
            (2, vec![file(1, 1, Some(1))]),
        ]);
        let observed = HashMap::from([
            (
                1,
                HashMap::from([
                    (
                        1,
                        Observed {
                            resolution: Resolution::R1080p,
                            subtitles_satisfied: true,
                            audio_satisfied: true,
                            present_target_audio: 0,
                            wrong_episode: false,
                            duration_seconds: None,
                        },
                    ),
                    (
                        2,
                        Observed {
                            resolution: Resolution::R1080p,
                            subtitles_satisfied: false,
                            audio_satisfied: true,
                            present_target_audio: 0,
                            wrong_episode: false,
                            duration_seconds: None,
                        },
                    ),
                    (
                        3,
                        Observed {
                            resolution: Resolution::R720p,
                            subtitles_satisfied: true,
                            audio_satisfied: true,
                            present_target_audio: 0,
                            wrong_episode: false,
                            duration_seconds: None,
                        },
                    ),
                ]),
            ),
            (
                2,
                HashMap::from([(
                    1,
                    Observed {
                        resolution: Resolution::R720p,
                        subtitles_satisfied: false,
                        audio_satisfied: true,
                        present_target_audio: 0,
                        wrong_episode: false,
                        duration_seconds: None,
                    },
                )]),
            ),
        ]);
        let rows = build_cutoff_rows(&cfg, &library, &disk, &HashMap::new(), &observed);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].series_id, 1);
        assert_eq!(
            rows[0]
                .slots
                .iter()
                .map(|slot| slot.episode)
                .collect::<Vec<_>>(),
            [2, 3]
        );
        assert!(rows[0].slots[0].quality.contains("unverified or missing"));
        assert!(rows[0].slots[1].quality.contains("720"));
    }

    #[tokio::test]
    async fn wanted_displays_upgrade_holds_for_the_current_release_only() {
        use crate::services::upgrade::outcomes::Outcome;
        let db = crate::test_support::in_memory_pool().await;
        let id = crate::test_support::seed_series(&db, 2904, "Code Geass R2").await;
        let release = series::get_by_id(&db, id).await.unwrap().unwrap();
        outcomes::record(
            &db,
            &release,
            &[(1, Outcome::NumberingHold), (2, Outcome::NumberingHold)],
        )
        .await
        .unwrap();
        let render = |provider_id, statuses: &HashMap<_, _>| {
            let mut rows = vec![WantedRow {
                series_id: id,
                anilist_id: provider_id,
                title: release.title.clone(),
                cover_url: String::new(),
                slots: (1..=2)
                    .map(|episode| WantedSlot {
                        episode,
                        label: format!("E{episode:02}"),
                        quality: "1080p".into(),
                    })
                    .collect(),
                recovery: Vec::new(),
            }];
            attach_upgrade_outcomes(&mut rows, statuses, &[]);
            WantedListPartial {
                tab: "cutoff".into(),
                rows,
                provider_ratings: HashMap::new(),
                library_is_empty: false,
                requirements_enabled: true,
                inventory_incomplete: false,
                recovery_unavailable: false,
                transfers: Transfers::default(),
            }
            .render()
            .unwrap()
        };
        let current = render(
            release.anilist_id,
            &outcomes::latest(&db, &[id]).await.unwrap(),
        );
        assert!(current.contains("Last automatic upgrade check"));
        assert!(current.contains("E01-E02"));
        assert_eq!(
            current
                .matches("Could not verify episode numbering")
                .count(),
            1
        );

        sqlx::query("UPDATE series SET anilist_id=1519 WHERE id=?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        let new_release = series::get_by_id(&db, id).await.unwrap().unwrap();
        outcomes::record(&db, &new_release, &[(1, Outcome::NoEligibleCandidate)])
            .await
            .unwrap();
        outcomes::record(&db, &release, &[(1, Outcome::NumberingHold)])
            .await
            .unwrap();
        let statuses = outcomes::latest(&db, &[id]).await.unwrap();
        let after = render(new_release.anilist_id, &statuses);
        assert!(after.contains("No eligible replacement was found"));
        assert!(!after.contains("Could not verify episode numbering"));
        assert!(!render(release.anilist_id, &statuses).contains("Last automatic upgrade check"));
    }

    #[test]
    fn missing_rows_follow_the_library_card_rule() {
        let library = vec![
            show(1, "all", Some(12), "RELEASING"),
            show(2, "none", Some(12), "FINISHED"),
            show(3, "all", Some(12), "NOT_YET_RELEASED"),
            show(4, "future", None, "RELEASING"),
        ];
        let mut disk = HashMap::new();
        // Series 1: E01-E02 on disk (E02 half of a range), E03 as a
        // season-2 file that does not count.
        disk.insert(1, vec![file(1, 2, Some(1)), file(3, 3, Some(2))]);
        // Series 4: no files.
        let tag_rows = vec![
            (1, 4, "completed".to_string()),
            (1, 5, "grabbed".to_string()),
            (4, 1, "grabbed".to_string()),
        ];
        let mut aired = HashMap::new();
        aired.insert(1, 7); // 7 of 12 have aired
        aired.insert(4, 3);
        let mut monitored = HashMap::new();
        monitored.insert(1, (1..=12).collect::<HashSet<i32>>());
        monitored.insert(2, (1..=12).collect::<HashSet<i32>>());
        monitored.insert(3, (1..=12).collect::<HashSet<i32>>());
        monitored.insert(4, [2, 3, 9].into_iter().collect::<HashSet<i32>>());
        let rows = build_missing_rows(
            &library,
            &disk,
            &tag_rows,
            &aired,
            &HashMap::new(),
            &monitored,
            "romaji",
        );
        let by_id: HashMap<i64, Vec<i32>> = rows
            .iter()
            .map(|r| (r.series_id, r.slots.iter().map(|s| s.episode).collect()))
            .collect();
        // 1-2 on disk, 4 completed, 5 downloading, 8+ not aired: 3, 6, 7.
        assert_eq!(by_id.get(&1), Some(&vec![3, 6, 7]));
        assert!(!by_id.contains_key(&2), "monitor mode none");
        assert!(!by_id.contains_key(&3), "not yet released");
        // Aired bound 3 with no episode total: 2 and 3 wanted, 9 not
        // aired, 1 not monitored.
        assert_eq!(by_id.get(&4), Some(&vec![2, 3]));
        assert_eq!(rows[0].slots[0].label, "E03");
        assert_eq!(rows[0].count(), 3);
    }

    #[test]
    fn wanted_groups_matching_recovery_statuses_and_shows_earliest_retry() {
        let mut rows = build_missing_rows(
            &[show(1, "all", Some(6), "FINISHED")],
            &HashMap::new(),
            &[(1, 3, "completed".to_string())],
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::from([(1, (1..=6).collect())]),
            "romaji",
        );
        let after = DateTime::parse_from_rfc3339("2026-11-22T12:15:00Z")
            .unwrap()
            .timestamp();
        let status = |reason: &str, timing| RetryStatus {
            reason: reason.into(),
            timing,
        };
        attach_recovery(
            &mut rows,
            &HashMap::from([
                (
                    (1, 1),
                    status("Held <candidate>", RetryTiming::After(after)),
                ),
                (
                    (1, 2),
                    status("Held <candidate>", RetryTiming::After(after)),
                ),
                ((1, 3), status("Already imported", RetryTiming::Blocked)),
                ((1, 4), status("Needs review", RetryTiming::Blocked)),
                ((1, 5), status("", RetryTiming::Checking)),
                ((1, 6), status("", RetryTiming::NextPass)),
            ]),
        );
        let html = WantedListPartial {
            tab: "missing".into(),
            rows,
            provider_ratings: HashMap::new(),
            library_is_empty: false,
            requirements_enabled: false,
            inventory_incomplete: false,
            recovery_unavailable: false,
            transfers: Transfers::default(),
        }
        .render()
        .unwrap();
        assert!(html.contains("<strong>E01-E02</strong>"), "{html}");
        assert!(html.contains("Held &#60;candidate&#62;"), "{html}");
        assert!(
            html.contains("Retry after <time datetime=\"2026-11-22T12:15:00+00:00\">"),
            "{html}"
        );
        assert!(html.contains("No automatic retry scheduled"), "{html}");
        assert!(html.contains("Needs review"), "{html}");
        assert!(html.contains("<summary>More automatic check details</summary>"));
        assert!(html.contains("Automatic check in progress"), "{html}");
        assert!(
            html.contains("Eligible for the next automatic pass"),
            "{html}"
        );
        assert!(!html.contains("Already imported"), "{html}");
    }

    #[tokio::test]
    async fn wanted_uses_exact_cached_release_ratings_for_rows_and_transfers() {
        use crate::test_support::{
            build_test_app_state, in_memory_pool, seed_grabbed_torrent, seed_series,
        };
        let db = in_memory_pool().await;
        for provider_id in [701, 702] {
            let id = seed_series(&db, provider_id, &format!("Release {provider_id}")).await;
            sqlx::query("UPDATE series SET monitor_mode='all', episodes=1 WHERE id=?")
                .bind(id)
                .execute(&db)
                .await
                .unwrap();
            monitoring::set_episode_monitored(&db, id, 1, true)
                .await
                .unwrap();
        }
        let pending = seed_series(&db, 703, "Downloading").await;
        seed_grabbed_torrent(&db, pending, "hash", "Downloading", &[1]).await;
        for (id, score) in [(701, 84), (703, 91)] {
            let detail = crate::services::anilist::parse_media_node(&serde_json::json!({
                "id": id, "averageScore": score
            }))
            .unwrap();
            crate::models::metadata_cache::upsert_provider(&db, id, None, &detail)
                .await
                .unwrap();
        }

        let state = build_test_app_state(db, None);
        for partial in [false, true] {
            let Html(html) = page(
                State(state.clone()),
                HxRequest(partial),
                HxBoosted(false),
                Query(WantedQuery::default()),
            )
            .await;
            let document = scraper::Html::parse_document(&html);
            let badges = |selector| {
                document
                    .select(&scraper::Selector::parse(selector).unwrap())
                    .map(|badge| badge.text().last().unwrap().trim().to_owned())
                    .collect::<Vec<_>>()
            };
            assert!(html.contains("Release 702"));
            assert_eq!(
                badges(".wanted-row-slots a[href='/anime/anilist/701?episode=1'] .wanted-slot"),
                ["E01"]
            );
            assert_eq!(badges(".wanted-row-heading .provider-rating"), ["84%"]);
            assert_eq!(badges(".wanted-transfers .provider-rating"), ["91%"]);
        }
    }

    #[tokio::test]
    async fn page_renders_both_tabs_and_the_partial() {
        use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        // Empty library: the empty state names the library.
        let html = page(
            State(state.clone()),
            HxRequest(false),
            HxBoosted(false),
            Query(WantedQuery::default()),
        )
        .await
        .0;
        assert!(html.contains("id=\"wanted-page\""), "full page rendered");
        assert!(html.contains("Quality cutoff unmet"), "{html}");
        assert!(
            html.contains("id=\"wanted-isearch-modal\""),
            "the interactive search modal ships with the page"
        );
        assert!(
            html.contains("id=\"grab-picker-modal\""),
            "a batch grab from the modal needs the file picker"
        );
        assert!(html.contains("any series in your library yet"), "{html}");
        // A monitored series with no files: every aired episode is
        // missing on the Missing tab, nothing on the cutoff tab.
        let id = seed_series(&db, 1, "Show").await;
        sqlx::query("UPDATE series SET monitor_mode = 'all', episodes = 3 WHERE id = ?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        for ep in 1..=3 {
            sqlx::query(
                "INSERT INTO episode_monitor_state (series_id, episode_number, monitored) VALUES (?, ?, 1)",
            )
            .bind(id)
            .bind(ep)
            .execute(&db)
            .await
            .unwrap();
        }
        let partial = page(
            State(state.clone()),
            HxRequest(true),
            HxBoosted(false),
            Query(WantedQuery {
                tab: Some("missing".to_string()),
            }),
        )
        .await
        .0;
        assert!(!partial.contains("id=\"wanted-page\""), "partial only");
        assert!(
            partial.contains("E01") && partial.contains("E03"),
            "{partial}"
        );
        assert!(partial.contains("3 missing"), "{partial}");
        // Both search buttons per row: the auto-search by series id,
        // the interactive one by AniList id with the episodes it lists.
        assert!(
            partial.contains("data-wanted-search-one=\"1\""),
            "{partial}"
        );
        assert!(partial.contains("data-wanted-isearch=\"1\""), "{partial}");
        assert!(
            partial.contains(">Auto search<") && partial.contains(">Interactive<"),
            "{partial}"
        );
        let cutoff = page(
            State(state),
            HxRequest(true),
            HxBoosted(false),
            Query(WantedQuery {
                tab: Some("cutoff".to_string()),
            }),
        )
        .await
        .0;
        assert!(cutoff.contains("Nothing is below the cutoff"), "{cutoff}");
    }

    #[tokio::test]
    async fn calendar_only_monitoring_wanted_matches_menu_without_a_known_total() {
        use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};
        let db = in_memory_pool().await;
        let id = seed_series(&db, 1, "Example").await;
        sqlx::query("UPDATE series SET format='ONA',monitor_mode='all',episodes=NULL,status='RELEASING' WHERE id=?")
            .bind(id).execute(&db).await.unwrap();
        sqlx::query(
            "INSERT INTO episode_airings(series_id,episode,airing_at)
             VALUES (?1,1,unixepoch()-60),(?1,2,unixepoch()-30),(?1,4,unixepoch()+3600)",
        )
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
        monitoring::set_episode_monitored(&db, id, 2, false)
            .await
            .unwrap();
        let state = build_test_app_state(db, None);
        let release = series::get_by_id(&state.db, id).await.unwrap().unwrap();
        let cfg = config::Config::default();
        let result = rows_for(&state, &cfg, std::slice::from_ref(&release), "missing")
            .await
            .unwrap();
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].slots.len(), 1);
        assert_eq!(result.rows[0].slots[0].episode, 1);
        let menu = search_menu(
            State(state),
            Query(SearchMenuQuery {
                series_id: id,
                tab: None,
            }),
        )
        .await
        .unwrap()
        .0;
        assert!(menu.contains("data-episode=\"1\""));
    }

    #[tokio::test]
    async fn missing_page_and_search_menu_prefer_precise_airings_over_sparse_metadata() {
        use crate::models::episode_airings::EpisodeAiring;
        use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};

        let db = in_memory_pool().await;
        let id = seed_series(&db, 1, "Fixture Series").await;
        sqlx::query("UPDATE series SET monitor_mode='all', episodes=8 WHERE id=?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        for episode in 1..=8 {
            monitoring::set_episode_monitored(&db, id, episode, true)
                .await
                .unwrap();
        }
        sqlx::query(
            "INSERT INTO series_episode_metadata(series_id, episode_number, aired)
             VALUES(?1,1,'2024-04-01'),(?1,2,'2024-04-08'),(?1,3,'2024-04-15'),
                   (?1,4,'2024-04-22'),(?1,5,'2024-04-29')",
        )
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
        let now = Utc::now().timestamp();
        let airings =
            [(5, now + 3600), (7, now - 3600), (8, now + 7200)].map(|(episode, airing_at)| {
                EpisodeAiring {
                    series_id: id,
                    episode,
                    airing_at,
                    duration_minutes: 24,
                }
            });
        episode_airings::upsert_for_series(&db, id, &airings)
            .await
            .unwrap();
        let state = build_test_app_state(db, None);

        let html = page(
            State(state.clone()),
            HxRequest(true),
            HxBoosted(false),
            Query(WantedQuery::default()),
        )
        .await
        .0;
        let menu = search_menu(
            State(state),
            Query(SearchMenuQuery {
                series_id: id,
                tab: None,
            }),
        )
        .await
        .unwrap()
        .0;
        for episode in 1..=8 {
            let is_missing = matches!(episode, 1..=4 | 7);
            assert_eq!(html.contains(&format!(">E{episode:02}</span>")), is_missing);
            assert_eq!(
                menu.contains(&format!("data-episode=\"{episode}\"")),
                is_missing
            );
        }
    }

    #[tokio::test]
    async fn search_menu_lists_batch_first_then_the_set_then_each_episode() {
        use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};
        let db = in_memory_pool().await;
        let id = seed_series(&db, 1, "Show").await;
        sqlx::query("UPDATE series SET monitor_mode = 'all', episodes = 3 WHERE id = ?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        for ep in 1..=3 {
            sqlx::query(
                "INSERT INTO episode_monitor_state (series_id, episode_number, monitored) VALUES (?, ?, 1)",
            )
            .bind(id)
            .bind(ep)
            .execute(&db)
            .await
            .unwrap();
        }
        let state = build_test_app_state(db.clone(), None);
        let html = search_menu(
            State(state.clone()),
            Query(SearchMenuQuery {
                series_id: id,
                tab: None,
            }),
        )
        .await
        .expect("menu renders")
        .0;
        // The trigger repeats the default label above the list, so
        // order the items by their attributes rather than their text.
        let batch = html
            .find("data-isearch-choice=\"batch\"")
            .expect("batch entry");
        let set = html
            .find("data-isearch-choice=\"episodes\"")
            .expect("set entry");
        let single = html.find("data-episode=\"3\"").expect("single entry");
        assert!(html.contains("Episodes 1-3"), "{html}");
        assert!(
            batch < set && set < single,
            "batch, then the set, then episodes\n{html}"
        );
        assert!(html.contains("data-episodes=\"1,2,3\""), "{html}");
        assert!(
            html.contains("data-isearch-choice=\"episodes\"") && html.contains("data-default"),
            "the set is the default pick\n{html}"
        );
        for ep in 1..=3 {
            assert!(html.contains(&format!("data-episode=\"{ep}\"")), "{html}");
        }
        // An unknown series is a 404, as is one with nothing wanted.
        let missing = search_menu(
            State(state.clone()),
            Query(SearchMenuQuery {
                series_id: 999,
                tab: None,
            }),
        )
        .await;
        assert_eq!(missing.err().map(|e| e.0), Some(StatusCode::NOT_FOUND));
        let nothing = search_menu(
            State(state),
            Query(SearchMenuQuery {
                series_id: id,
                tab: Some("cutoff".to_string()),
            }),
        )
        .await;
        assert_eq!(nothing.err().map(|e| e.0), Some(StatusCode::NOT_FOUND));
    }

    #[test]
    fn wanted_range_label_shapes() {
        assert_eq!(wanted_range_label(&[5]), "Episode 5");
        assert_eq!(wanted_range_label(&[3, 4, 5]), "Episodes 3-5");
        assert_eq!(wanted_range_label(&[3, 5, 7]), "Episodes 3, 5, 7");
        assert_eq!(
            wanted_range_label(&[1, 3, 5, 7, 9]),
            "All 5 wanted episodes"
        );
    }

    #[tokio::test]
    async fn search_with_no_known_series_is_a_bad_request() {
        use crate::test_support::{build_test_app_state, in_memory_pool};
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let resp = search(
            State(state),
            Query(crate::handlers::library::search::AutoSearchQuery::default()),
            Json(WantedSearchRequest {
                series_ids: vec![999],
                tab: None,
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn search_is_refused_while_one_is_running() {
        use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};
        let db = in_memory_pool().await;
        let id = seed_series(&db, 1, "Show").await;
        let state = build_test_app_state(db, None);
        let held = WANTED_SEARCH_LOCK.lock().await;
        let resp = search(
            State(state),
            Query(crate::handlers::library::search::AutoSearchQuery::default()),
            Json(WantedSearchRequest {
                series_ids: vec![id],
                tab: Some("cutoff".to_string()),
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        drop(held);
    }

    #[test]
    fn missing_rows_sort_by_title() {
        let mut b = show(1, "all", Some(2), "FINISHED");
        b.title = "beta".to_string();
        let mut a = show(2, "all", Some(2), "FINISHED");
        a.title = "Alpha".to_string();
        let monitored: HashMap<i64, HashSet<i32>> =
            [(1, [1].into()), (2, [1].into())].into_iter().collect();
        let rows = build_missing_rows(
            &[b, a],
            &HashMap::new(),
            &[],
            &HashMap::new(),
            &HashMap::new(),
            &monitored,
            "romaji",
        );
        let titles: Vec<&str> = rows.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, vec!["Alpha", "beta"]);
    }
}
