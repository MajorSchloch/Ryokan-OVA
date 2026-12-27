//! Read-only summaries of managed episode files and current requirement facts.
use crate::{
    models::{config, media_probe_cache, metadata_cache, series},
    services::{anilist, language_preferences, media, media_info, media_requirements},
};
use sqlx::SqlitePool;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

/// Collection totals before search, list and status filters. Episode numbers
/// are local to a release, while canonical paths can overlap across releases.
pub(super) struct LibraryTotals {
    pub franchises: Option<usize>,
    pub releases: usize,
    pub airing: usize,
    pub scanned: usize,
    pub episodes: usize,
    pub files: usize,
    pub size: String,
}

impl LibraryTotals {
    pub fn from_library(
        library: &[series::Series],
        progress: &HashMap<i64, super::CardProgress>,
    ) -> Self {
        let mut paths = HashMap::new();
        let mut scanned = 0;
        let mut episodes = 0;
        for release in library {
            let Some(files) = progress.get(&release.id).map(|p| &p.files) else {
                continue;
            };
            if !files.complete_scan {
                continue;
            }
            scanned += 1;
            episodes += files.episodes;
            for (path, &bytes) in &files.paths {
                paths.entry(path).or_insert(bytes);
            }
        }
        Self {
            franchises: None,
            releases: library.len(),
            airing: library
                .iter()
                .filter(|s| matches!(s.status.as_str(), "RELEASING" | "CURRENTLY_AIRING"))
                .count(),
            scanned,
            episodes,
            files: paths.len(),
            size: crate::services::recycle::human_bytes(paths.values().sum()),
        }
    }
}

#[derive(Clone, Debug, Default, serde::Serialize, utoipa::ToSchema)]
pub struct FileGate {
    pub state: &'static str,
    pub label: &'static str,
    pub reason: String,
}

#[derive(Clone, Debug, Default)]
pub struct FileSummary {
    pub files: usize,
    pub episodes: usize,
    pub bytes: u64,
    paths: HashMap<std::path::PathBuf, u64>,
    pub complete_scan: bool,
    pub target: usize,
    pub minimum: usize,
    pub unmet: usize,
    pub unverified: usize,
    /// Subset of unverified files with a known change since the last probe.
    pub changed: usize,
    pub specials: usize,
    pub disabled: usize,
    pub gates: HashMap<i32, FileGate>,
}
impl FileSummary {
    pub fn size(&self) -> String {
        if self.complete_scan {
            if self.bytes < 1024 {
                format!("{} B", self.bytes)
            } else {
                media::format_size(self.bytes)
            }
        } else {
            "Unavailable".into()
        }
    }
    pub fn quality(&self) -> String {
        if !self.complete_scan {
            return "File scan unavailable".into();
        }
        if self.files == 0 {
            return "No episode files".into();
        }
        let mut label = format!(
            "{} target · {} minimum only · {} unmet · {} unverified",
            self.target,
            self.minimum,
            self.unmet,
            self.unverified - self.changed,
        );
        if self.changed > 0 {
            label.push_str(&format!(" · {} awaiting recheck", self.changed));
        }
        if self.disabled > 0 {
            label.push_str(&format!(" · {} checks disabled", self.disabled));
        }
        if self.specials > 0 {
            label.push_str(&format!(
                " · {} outside episode checks",
                self.specials_label()
            ));
        }
        label
    }

    pub fn specials_label(&self) -> String {
        format!(
            "{} special{}",
            self.specials,
            if self.specials == 1 { "" } else { "s" }
        )
    }
    pub fn add(&mut self, other: &Self) {
        self.complete_scan &= other.complete_scan;

        self.episodes += other.episodes;
        for (path, bytes) in &other.paths {
            self.paths.entry(path.clone()).or_insert(*bytes);
        }
        self.bytes = self.paths.values().sum();
        self.files = self.paths.len();
        self.target += other.target;
        self.minimum += other.minimum;
        self.unmet += other.unmet;
        self.unverified += other.unverified;
        self.changed += other.changed;
        self.specials += other.specials;
        self.disabled += other.disabled;
    }
}

pub async fn load(
    db: &SqlitePool,
    root: &str,
    library: &[series::Series],
) -> Result<HashMap<i64, FileSummary>, sqlx::Error> {
    let files = super::inventory::scan(root, library).await;
    load_scanned(db, root, library, files).await
}

#[derive(Default)]
struct ReleaseFiles {
    summary: FileSummary,
    episodes: Vec<(PathBuf, media::EpisodeFile)>,
}

pub(super) async fn load_scanned(
    db: &SqlitePool,
    root: &str,
    library: &[series::Series],
    mut files: super::inventory::CheckedFiles,
) -> Result<HashMap<i64, FileSummary>, sqlx::Error> {
    let cfg = config::get_config(db).await?.unwrap_or_default();
    let folders: Vec<_> = library
        .iter()
        .map(|s| (s.id, s.folder_name.clone()))
        .collect();
    let root = PathBuf::from(root);
    let recovery = PathBuf::from(&cfg.recycle_bin_path);
    // Keep filesystem work off the runtime. Only a fully checked release
    // can contribute files. Missing and unreadable roots stay unknown.
    let mut listings = tokio::task::spawn_blocking(move || {
        let mut listings = HashMap::new();
        if let Ok(real_root) = root.canonicalize() {
            let bin = recovery.canonicalize().ok();
            for (id, folder) in folders {
                if let Some(episodes) = files.remove(&id)
                    && let Ok(listing) = list_release(&real_root, &folder, bin.as_deref(), episodes)
                {
                    listings.insert(id, listing);
                }
            }
        }
        listings
    })
    .await
    .map_err(|_| sqlx::Error::Protocol("Library file scan failed".into()))?;
    let policies = language_preferences::resolve_snapshot(
        db,
        &cfg,
        &library.iter().map(|s| s.id).collect::<Vec<_>>(),
    )
    .await
    .map_err(sqlx::Error::Protocol)?;
    // Raw probes can include large, unrelated download and retired-file
    // records. Look up only the exact canonical paths we will display.
    let paths = listings
        .values()
        .flat_map(|l| l.episodes.iter())
        .filter_map(|(path, _)| path.to_str())
        .collect::<Vec<_>>();
    let probes = std::sync::Arc::new(media_probe_cache::get_many(db, &paths).await?);
    // Overlap filesystem waits across releases. A release always has one
    // directory listing per folder and at most one subtitle read in flight.
    use futures_util::{StreamExt, stream};
    let mut jobs = Vec::with_capacity(library.len());
    for row in library {
        let listing = listings.remove(&row.id).unwrap_or_default();
        let resolved = policies.get(&row.id).and_then(|p| p.as_ref().ok());
        let policy =
            media_requirements::Policy::from_config(resolved.map(|p| &p.config).unwrap_or(&cfg));
        jobs.push(summarize_release(
            row,
            listing,
            policy,
            resolved.is_none(),
            &probes,
        ));
    }
    Ok(stream::iter(jobs).buffer_unordered(4).collect().await)
}

async fn summarize_release(
    row: &series::Series,
    listing: ReleaseFiles,
    policy: media_requirements::Policy,
    policy_error: bool,
    probes: &std::sync::Arc<media_probe_cache::ProbeRows>,
) -> (i64, FileSummary) {
    let ReleaseFiles {
        mut summary,
        episodes: files,
    } = listing;
    let mut inspected = media_info::inspect_cached_batch(
        files.iter().map(|(path, _)| path.clone()).collect(),
        probes.clone(),
    )
    .await;
    let mut episodes = HashSet::new();
    for (path, file) in files {
        episodes.extend(file.episodes());
        let cached = path.to_str().and_then(|p| probes.get(p));
        let info = inspected.remove(&path);
        let gate = if policy_error {
            summary.unverified += 1;
            FileGate{state:"unverified",label:"Requirements unavailable",reason:"Correct this release's requirements in Settings before assuming it meets a gate.".into()}
        } else if !policy.enabled {
            if !policy.required_audio_languages.is_empty() && info.as_ref().is_none() {
                summary.unverified += 1;
                FileGate{state:"unverified",label:"Audio unverified",reason:"Quality gates are disabled; the configured audio language is still required and has not been verified.".into()}
            } else if info
                .as_ref()
                .is_some_and(|info| !policy.observe(info).audio_satisfied)
            {
                summary.unmet += 1;
                FileGate{state:"unmet",label:"Audio requirement unmet",reason:"Quality gates are disabled; the file still fails the required dialogue audio language.".into()}
            } else {
                summary.disabled += 1;
                FileGate{state:"disabled",label:"Quality checks disabled",reason:"Quality gates are disabled. Any configured audio requirement has been satisfied.".into()}
            }
        } else if let Some(info) = info {
            let status = policy.status(&info);
            if status.target_met {
                summary.target += 1;
                FileGate {
                    state: "target",
                    label: "Target met",
                    reason:
                        "Actual file meets the configured target. Target-based upgrades stop here."
                            .into(),
                }
            } else if status.minimum_met {
                summary.minimum += 1;
                FileGate {
                    state: "minimum",
                    label: "Minimum met",
                    reason: format!(
                        "{} Automatic upgrades are {}.",
                        status.reasons.join(" "),
                        if row.allow_upgrades { "enabled" } else { "off" }
                    ),
                }
            } else {
                summary.unmet += 1;
                FileGate {
                    state: "unmet",
                    label: "Requirements unmet",
                    reason: status.reasons.join(" "),
                }
            }
        } else {
            summary.unverified += 1;
            FileGate {
                state: "unverified",
                label: "Unverified",
                reason:
                    "Current stream facts are unavailable or stale. Inspect the file to verify it."
                        .into(),
            }
        };
        let mut gate = gate;
        if !policy_error
            && gate.state == "unverified"
            && let Some((identity, _)) = cached
            && let Ok(meta) = tokio::fs::metadata(&path).await
            && let Ok(current) = media_info::FileIdentity::from_metadata(&meta)
            && current.cache_key() != *identity
        {
            summary.changed += 1;
            gate.label = "Awaiting recheck";
            gate.reason = "This file changed since its last inspection. The library scan will recheck it automatically. Open file details to check it now.".into();
        }
        if policy.required_audio_languages.is_empty() {
            gate.reason
                .push_str(" Audio language check disabled: no requirement.");
        }
        if policy.required_languages.is_empty() {
            gate.reason
                .push_str(" Subtitle language check disabled: no requirement.");
        }
        if !policy.minimum_subtitle_check {
            gate.reason.push_str(" Minimum subtitle check disabled.");
        }
        if !policy.target_subtitle_check {
            gate.reason.push_str(" Target subtitle check disabled.");
        }
        for ep in file.episodes() {
            summary.gates.entry(ep).and_modify(|existing| {
                    *existing=FileGate{state:"unverified",label:"Multiple files",reason:"Several files cover this episode. Inspect the files before assuming its requirements are met.".into()};
                }).or_insert_with(||gate.clone());
        }
    }
    summary.episodes = episodes.len();
    (row.id, summary)
}

/// Count each canonical media path once, including specials and unparsed names.
/// Do not follow directory links into compatibility views or recovery folders.
fn list_release(
    real_root: &Path,
    folder: &str,
    bin: Option<&Path>,
    scan: media::CheckedRelease,
) -> Result<ReleaseFiles, String> {
    let media::CheckedRelease {
        episodes: files,
        media_paths,
    } = scan;
    let base = real_root.join(folder);
    let mut listing = ReleaseFiles::default();
    let summary = &mut listing.summary;
    if !base.try_exists().map_err(|e| e.to_string())? {
        summary.complete_scan =
            files.is_empty() && media_paths.is_none_or(|paths| paths.is_empty());
        return Ok(listing);
    }
    let real_base = base.canonicalize().map_err(|e| e.to_string())?;
    if !real_base.starts_with(real_root) || real_base == real_root {
        return Err("Invalid release location".into());
    }
    let mut paths = HashMap::new();
    let direct = media_paths.is_some();
    if let Some(relative_paths) = media_paths {
        // The checked walk already visited every entry. Validate the paths
        // again for changes between inventory and summary, without a second
        // traversal or a second canonicalization for each episode.
        for relative in relative_paths {
            let path = real_base.join(relative);
            if bin.is_some_and(|bin| path.starts_with(bin)) {
                continue;
            }
            if path.canonicalize().map_err(|e| e.to_string())? != path {
                return Err("Library path changed during scan".into());
            }
            let metadata = path.symlink_metadata().map_err(|e| e.to_string())?;
            if !metadata.is_file() {
                return Err("Library file changed during scan".into());
            }
            let bytes = if media::is_stream_stub(path.to_str().unwrap_or_default()) {
                0
            } else {
                metadata.len()
            };
            paths.insert(path, bytes);
        }
    } else {
        paths = walk_media_paths(&real_base, bin)?;
    }
    summary.paths = paths;
    summary.bytes = summary.paths.values().sum();
    summary.files = summary.paths.len();
    summary.complete_scan = true;
    let mut seen = HashSet::new();
    for file in files {
        let path = if direct {
            real_base.join(&file.filename)
        } else if let Ok(path) = base.join(&file.filename).canonicalize() {
            path
        } else {
            summary.complete_scan = false;
            continue;
        };
        if summary.paths.contains_key(&path) && seen.insert(path.clone()) {
            listing.episodes.push((path, file));
        }
    }
    // The checked scan intentionally excludes season zero. Keep those bytes
    // in the library total without attaching their checks to regular slots.
    // Unrecognized files outside Specials still need attention.
    summary.specials = summary
        .paths
        .keys()
        .filter(|path| {
            !seen.contains(*path)
                && path.strip_prefix(&real_base).is_ok_and(|relative| {
                    media::path_names_specials(relative)
                        || relative
                            .file_name()
                            .and_then(|name| name.to_str())
                            .and_then(|name| {
                                media::parse_library_episode_span(&name.to_lowercase())
                            })
                            .is_some_and(|span| span.season == Some(0))
                })
        })
        .count();
    summary.unverified = summary.files - listing.episodes.len() - summary.specials;
    Ok(listing)
}

fn walk_media_paths(real_base: &Path, bin: Option<&Path>) -> Result<HashMap<PathBuf, u64>, String> {
    let mut paths = HashMap::new();
    for entry in walkdir::WalkDir::new(real_base)
        .follow_links(false)
        .max_depth(33)
        .into_iter()
        .filter_entry(|e| bin.is_none_or(|bin| !e.path().starts_with(bin)))
    {
        let entry = entry.map_err(|e| e.to_string())?;
        if entry.depth() > 32 {
            return Err("Media scan depth exceeded".into());
        }
        if entry.file_type().is_dir() {
            continue;
        }
        let path = entry.path();
        if !media::is_library_file(path) {
            continue;
        }
        let real = path.canonicalize().map_err(|e| e.to_string())?;
        if !real.starts_with(real_base) || bin.is_some_and(|bin| real.starts_with(bin)) {
            continue;
        }
        let metadata = real.metadata().map_err(|e| e.to_string())?;
        if !metadata.is_file() {
            continue;
        }
        let bytes = if media::is_stream_stub(path.to_str().unwrap_or_default()) {
            0
        } else {
            metadata.len()
        };
        paths.insert(real, bytes);
    }
    Ok(paths)
}

/// Provider synonyms help recognition and browsing; acquisition aliases remain
/// governed by the existing release-specific matcher.
pub async fn titles(
    db: &SqlitePool,
    library: &[series::Series],
) -> Result<HashMap<i64, String>, sqlx::Error> {
    let cached:HashMap<i64,String>=sqlx::query_as::<_,(i64,String)>("SELECT s.id,COALESCE(c.detail_json,p.detail_json,'{}') FROM series s LEFT JOIN series_metadata_cache c ON c.series_id=s.id LEFT JOIN provider_metadata_cache p ON p.provider_id=s.anilist_id").fetch_all(db).await?.into_iter().collect();
    Ok(library
        .iter()
        .map(|s| {
            let mut names = vec![
                s.title.clone(),
                s.title_english.clone(),
                s.title_romaji.clone(),
                s.title_native.clone(),
            ];
            names.extend(s.alternate_title_list());
            if let Some(value) = cached
                .get(&s.id)
                .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
            {
                append_provider_titles(&mut names, &value);
            }
            (s.id, names.join("\n"))
        })
        .collect())
}

fn append_provider_titles(names: &mut Vec<String>, detail: &serde_json::Value) {
    for field in ["title_english", "title_romaji", "title_native"] {
        if let Some(title) = detail.get(field).and_then(|v| v.as_str()) {
            names.push(title.into());
        }
    }
    if let Some(synonyms) = detail.get("synonyms").and_then(|v| v.as_array()) {
        names.extend(
            synonyms
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned)),
        );
    }
}

/// Cached provider titles for outside-library releases on a franchise page.
pub async fn provider_titles(
    db: &SqlitePool,
    ids: &[i64],
) -> Result<HashMap<i64, String>, sqlx::Error> {
    let rows=sqlx::query_as::<_,(i64,String)>("SELECT provider_id,detail_json FROM provider_metadata_cache WHERE provider_id IN(SELECT value FROM json_each(?))").bind(serde_json::to_string(ids).unwrap_or_default()).fetch_all(db).await?;
    Ok(rows
        .into_iter()
        .map(|(id, json)| {
            let mut names = Vec::new();
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&json) {
                append_provider_titles(&mut names, &value);
            }
            (id, names.join("\n"))
        })
        .collect())
}

pub(super) fn franchise_title_provider(group: &super::groups::Group) -> Option<i64> {
    if let Some(&main) = group.metadata_release_ids.first() {
        return Some(main);
    }
    if group.unresolved_main() {
        return None;
    }
    match group.owner {
        Some(id) if id != 0 => Some(id),
        _ if group.page_id.is_none() => group
            .entries
            .iter()
            .find(|entry| entry.series_id.is_some())
            .or_else(|| group.entries.first())
            .map(|entry| entry.provider_id),
        _ => None,
    }
}

pub(crate) async fn provider_ratings(db: &SqlitePool, provider_ids: &[i64]) -> HashMap<i64, i32> {
    match metadata_cache::exact_cached_details(db, provider_ids).await {
        Ok(details) => details
            .into_iter()
            .filter_map(|(id, detail)| anilist::detail_rating(&detail).map(|rating| (id, rating)))
            .collect(),
        Err(error) => {
            tracing::debug!(%error, "Could not read cached provider ratings");
            HashMap::new()
        }
    }
}

/// The main release supplies display aliases. Other releases still contribute
/// to franchise search independently of the names printed on its poster.
pub(super) async fn franchise_owner_titles(
    db: &SqlitePool,
    groups: &[super::groups::Group],
    library: &HashMap<i64, &series::Series>,
) -> Result<HashMap<i64, String>, sqlx::Error> {
    let mut owners = HashMap::<i64, Vec<String>>::new();
    for group in groups {
        // Keep cached alternate names of an untracked storage owner searchable.
        if let Some(owner) = group.owner {
            owners.entry(owner).or_default();
        }
        let Some(provider_id) = franchise_title_provider(group) else {
            continue;
        };
        let names = owners.entry(provider_id).or_default();
        if let Some(entry) = group
            .entries
            .iter()
            .find(|entry| entry.provider_id == provider_id)
        {
            if let Some(row) = entry.series_id.and_then(|id| library.get(&id)) {
                names.extend([
                    row.title_english.clone(),
                    row.title_romaji.clone(),
                    row.title.clone(),
                ]);
                names.extend(row.alternate_title_list());
                names.push(row.title_native.clone());
            }
            names.push(entry.title.clone());
            if let Some(detail) = &entry.related {
                names.extend([
                    detail.title_english.clone(),
                    detail.title_romaji.clone(),
                    detail.title_native.clone(),
                ]);
            }
        }
    }
    let ids: Vec<_> = owners.keys().copied().collect();
    let scope = serde_json::to_string(&ids).unwrap_or_else(|_| "[]".into());
    let cached = sqlx::query_as::<_, (i64, String)>(
        "SELECT provider_id, detail_json FROM series_metadata_cache
         WHERE provider_id IN (SELECT value FROM json_each(?1))
         UNION ALL SELECT provider_id, detail_json FROM provider_metadata_cache
         WHERE provider_id IN (SELECT value FROM json_each(?1))",
    )
    .bind(scope)
    .fetch_all(db)
    .await?;
    for (provider_id, raw) in cached {
        if let Ok(detail) = serde_json::from_str::<serde_json::Value>(&raw)
            && detail.get("id").and_then(serde_json::Value::as_i64) == Some(provider_id)
            && let Some(names) = owners.get_mut(&provider_id)
        {
            append_provider_titles(names, &detail);
        }
    }
    Ok(owners
        .into_iter()
        .map(|(id, names)| (id, names.join("\n")))
        .collect())
}

pub(super) fn franchise_display_aliases(
    group: &super::groups::Group,
    owner_titles: &HashMap<i64, String>,
) -> Vec<String> {
    let names = franchise_title_provider(group)
        .and_then(|id| owner_titles.get(&id))
        .map_or("", String::as_str);
    display_aliases(group.display_title(), names)
}

pub(super) fn display_aliases(title: &str, names: &str) -> Vec<String> {
    let mut seen = HashSet::from([title.trim().to_lowercase()]);
    names
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty() && seen.insert(name.to_lowercase()))
        .take(2)
        .map(str::to_owned)
        .collect()
}
