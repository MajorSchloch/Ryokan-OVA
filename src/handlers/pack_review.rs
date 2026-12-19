//! Review an existing paused torrent before changing its file selection.
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use askama::Template;
use axum::{
    Form,
    extract::{Path as RoutePath, State},
    http::StatusCode,
    response::{Html, IntoResponse, Response},
};
use axum_htmx::HxRequest;
use sha2::{Digest, Sha256};

use crate::AppState;
use crate::models::grabbed_torrents::migration_replay::{ReplayFile, ReplayPlan};
use crate::models::{config, grabbed_torrents, metadata_cache, reviewed_pack as stored, series};
use crate::services::download_client::{
    DownloadClient, DownloadFile, DownloadItem, DownloadItemState,
};
use crate::services::{
    language_preferences, media, media_info, media_requirements, post_processing,
    reviewed_pack::{self, Decision, FileEvidence, PackFile, PackRelease, SlotState},
};

#[derive(Template)]
#[template(path = "pack_review.html")]
struct PackReviewTemplate {
    page: String,
    title_language: String,
    grab_id: i64,
    title: String,
    parent_title: String,
    rows: Vec<PackReviewRow>,
    tv_ready: bool,
    tv_slots: usize,
    tv_total: i32,
    can_apply: bool,
    can_run: bool,
    fingerprint: String,
    message: String,
    error: String,
}

struct PackReviewRow {
    index: usize,
    name: String,
    target: String,
    release_url: String,
    slot: String,
    status: String,
    reason: String,
    current: String,
    can_approve: bool,
    checked: bool,
    tv_selected: bool,
}

struct Proposal {
    view: PackReviewTemplate,
    grab: grabbed_torrents::GrabbedTorrent,
    client: Arc<dyn DownloadClient>,
    files: Vec<DownloadFile>,
    tv: Vec<ReplayFile>,
    movies: BTreeMap<usize, MovieCandidate>,
    saved: Option<stored::Plan>,
}

struct MovieCandidate {
    route: ReplayFile,
    current_identity: String,
    try_upgrade: bool,
    policy: String,
}

struct CurrentMovie {
    path: PathBuf,
    identity: String,
    description: String,
    target_met: Option<bool>,
    allow_upgrades: bool,
    requirements_enabled: bool,
    policy: String,
}

async fn current_movie(
    state: &AppState,
    cfg: &config::Config,
    release: &series::Series,
) -> Option<CurrentMovie> {
    let files = media::scan_series_folder_checked(&cfg.media_root, release)
        .await
        .ok()?;
    let [file] = files.as_slice() else {
        return None;
    };
    if file.episode_number != 1 || file.episode_last != 1 {
        return None;
    }
    let root = tokio::fs::canonicalize(Path::new(&cfg.media_root).join(&release.folder_name))
        .await
        .ok()?;
    let path = tokio::fs::canonicalize(root.join(&file.filename))
        .await
        .ok()?;
    if !path.starts_with(&root) {
        return None;
    }
    let effective = language_preferences::effective_config(&state.db, cfg, release.id)
        .await
        .ok()?;
    let meta = tokio::fs::metadata(&path).await.ok()?;
    let identity = media_info::FileIdentity::from_metadata(&meta)
        .ok()?
        .cache_key();
    let info = media_info::inspect(&state.db, &path).await.ok();
    let verdict = info
        .as_ref()
        .map(|i| media_requirements::Policy::from_config(&effective).status(i));
    let description = match &verdict {
        Some(status) if status.enabled && status.target_met => {
            format!("{} · Target met", status.resolution)
        }
        Some(status) if status.enabled && status.minimum_met => {
            format!("{} · Minimum met", status.resolution)
        }
        Some(status) if status.enabled => "Requirements unmet".into(),
        _ => "Requirements unverified".into(),
    };
    Some(CurrentMovie {
        path,
        identity,
        description,
        target_met: verdict
            .filter(|status| status.enabled)
            .map(|status| status.target_met),
        allow_upgrades: release.allow_upgrades,
        requirements_enabled: effective.media_requirements_enabled,
        policy: format!("{:?}", media_requirements::Policy::from_config(&effective)),
    })
}

async fn lookup(client: &dyn DownloadClient, hash: &str) -> Result<DownloadItem, String> {
    let items = client.list_scoped_fresh().await?;
    let mut found = items
        .into_iter()
        .filter(|item| item.hash.eq_ignore_ascii_case(hash));
    let item = found
        .next()
        .ok_or("The download client no longer has this torrent.")?;
    if found.next().is_some() {
        return Err("More than one download has this identity.".into());
    }
    Ok(item)
}

fn paused(item: &DownloadItem) -> bool {
    item.state_kind == DownloadItemState::Paused && item.progress < 1.0
}

fn manifest(files: &[DownloadFile]) -> Result<BTreeMap<String, i64>, String> {
    let names: BTreeMap<_, _> = files.iter().map(|f| (f.name.clone(), f.size)).collect();
    if names.len() != files.len() || names.is_empty() || names.len() > 2000 {
        return Err("The torrent file list is empty, too large, or has duplicate paths.".into());
    }
    Ok(names)
}

fn file_route(name: &str, release: &series::Series, episode: i32) -> ReplayFile {
    let basename = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(name);
    let (resolution, source, release_group) = post_processing::quality_from_name(basename);
    ReplayFile {
        name: name.into(),
        series_id: release.id,
        anilist_id: release.anilist_id,
        season: 1,
        first: episode,
        last: episode,
        title: String::new(),
        resolution,
        source,
        release_group,
    }
}

async fn proposal(state: &AppState, id: i64) -> Result<Proposal, String> {
    let grab = grabbed_torrents::get_by_id(&state.db, id)
        .await
        .map_err(|e| e.to_string())?
        .filter(|g| {
            g.is_batch && g.state == "pending" && g.verification.as_deref() == Some("verified")
        })
        .ok_or("This pending batch is not eligible for pack review.")?;
    if grabbed_torrents::get_release_mapping(&state.db, id)
        .await?
        .is_some()
        || grabbed_torrents::get_migration_replay(&state.db, id)
            .await?
            .is_some()
        || grabbed_torrents::client_removed_at(&state.db, id)
            .await
            .is_some()
    {
        return Err("This job already has a source proof or has left its client.".into());
    }
    let client = state
        .client_by_id(
            grab.download_client_id
                .ok_or("The download has no saved client.")?,
        )
        .await
        .filter(|client| client.sonarr_impl_name() == "QBittorrent")
        .ok_or("Pack review requires the original qBittorrent client.")?;
    let item = lookup(&*client, &grab.hash).await?;
    let files = client.get_files(&grab.hash).await?;
    manifest(&files)?;
    let saved = stored::get(&state.db, id).await?;
    if saved
        .as_ref()
        .is_some_and(|plan| plan.grabbed_at != grab.grabbed_at)
    {
        return Err("The grab generation changed after the pack review.".into());
    }
    let parent = series::get_by_id(&state.db, grab.series_id)
        .await
        .map_err(|e| e.to_string())?
        .filter(|row| media::is_tv_format(&row.format))
        .ok_or("The main TV release is no longer in the library.")?;
    let total = parent
        .episodes
        .filter(|n| (1..=500).contains(n))
        .ok_or("The TV episode count is unknown.")?;
    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("The library configuration is unavailable.")?;
    let siblings: Vec<i64> = sqlx::query_scalar(
        "SELECT provider_id FROM library_franchise_members WHERE folder =
            (SELECT folder FROM library_franchise_members WHERE provider_id=?)",
    )
    .bind(parent.anilist_id)
    .fetch_all(&state.db)
    .await
    .map_err(|e| e.to_string())?;
    let mut related: Vec<_> = series::get_all(&state.db)
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|r| r.id == parent.id || (r.format == "MOVIE" && siblings.contains(&r.anilist_id)))
        .collect();
    related.sort_by_key(|r| r.id);
    let slots = media::library_slots(
        cfg.media_root.clone(),
        related.iter().map(media::LibraryFolder::from).collect(),
    )
    .await;
    let mut releases = Vec::with_capacity(related.len());
    let mut currents = HashMap::new();
    for release in &related {
        let mut aliases = vec![
            release.title_romaji.clone(),
            release.title_english.clone(),
            release.title_native.clone(),
        ];
        if let Ok(Some(cached)) = metadata_cache::get_by_series_id(&state.db, release.id).await {
            aliases.extend(cached.detail.synonyms);
        }
        let current = if release.format == "MOVIE"
            && slots
                .get(&release.folder_name)
                .is_some_and(|s| s.contains(&1))
        {
            current_movie(state, &cfg, release).await
        } else {
            None
        };
        let count = if release.format == "MOVIE" { 1 } else { total };
        let present = (1..=count)
            .map(|ep| {
                let value = match slots.get(&release.folder_name) {
                    None => SlotState::Unknown,
                    Some(s) if !s.contains(&ep) => SlotState::Missing,
                    Some(_)
                        if current
                            .as_ref()
                            .is_some_and(|movie| movie.target_met == Some(true)) =>
                    {
                        SlotState::TargetMet
                    }
                    Some(_) => SlotState::Present,
                };
                (ep, value)
            })
            .collect();
        if let Some(movie) = current {
            currents.insert(release.id, movie);
        }
        releases.push(PackRelease {
            anilist_id: release.anilist_id,
            title: release.title.clone(),
            aliases,
            format: release.format.clone(),
            episodes: Some(count),
            slots: present,
        });
    }
    let source_root = Path::new(&item.content_path)
        .file_name()
        .and_then(|s| s.to_str());
    let entries: Vec<_> = files
        .iter()
        .enumerate()
        .map(|(index, file)| PackFile {
            index,
            name: file.name.clone(),
            evidence: FileEvidence::from_requirement_check(file.progress >= 1.0, None),
        })
        .collect();
    let mappings = reviewed_pack::project(parent.anilist_id, source_root, &releases, &entries);
    let mut tv = Vec::new();
    let mut tv_slots = BTreeSet::new();
    let mut movies = BTreeMap::new();
    let rows: Vec<_> = mappings.into_iter().map(|row| {
        let mut display = PackReviewRow {
            index: row.index, name: row.name, target: String::new(), release_url: String::new(),
            slot: String::new(), status: row.decision.label().into(), reason: String::new(),
            current: String::new(), can_approve: false, checked: false, tv_selected: false,
        };
        let Some(assignment) = row.assignment else { return display };
        let Some(release) = related.iter().find(|r| r.anilist_id == assignment.anilist_id) else { return display };
        display.target = release.title.clone();
        display.release_url = format!("/series/{}", release.id);
        display.slot = if release.format == "MOVIE" { "Movie".into() } else { format!("E{:02}", assignment.episode) };
        if matches!(row.decision, Decision::Review(_) | Decision::Ignore) {
            return display;
        }
        if release.id == parent.id {
            tv_slots.insert(assignment.episode);
            if matches!(row.decision, Decision::Download | Decision::Eligible | Decision::Unverified)
                && releases.iter().find(|candidate| candidate.anilist_id == assignment.anilist_id)
                    .and_then(|candidate| candidate.slots.get(&assignment.episode)) == Some(&SlotState::Missing)
            {
                display.status = "Use for missing".into();
                display.tv_selected = true;
                tv.push(file_route(&display.name, release, assignment.episode));
            } else {
                display.status = "Keep current".into();
            }
        } else if let Some(current) = currents.get(&release.id) {
            display.current = format!("{} · {}", current.path.file_name().unwrap_or_default().to_string_lossy(), current.description);
            let try_upgrade = current.allow_upgrades && current.target_met == Some(false);
            display.status = if try_upgrade { "Check for improvement" } else { "Keep current" }.into();
            display.reason = if try_upgrade {
                "Replace only if the file passes the requirements and improves the current copy."
            } else {
                "Keep the current file unless you approve this match and the pack file passes the requirements."
            }.into();
            display.can_approve = current.requirements_enabled;
            movies.insert(display.index, MovieCandidate {
                route: file_route(&display.name, release, 1),
                current_identity: current.identity.clone(),
                try_upgrade,
                policy: current.policy.clone(),
            });
        } else {
            display.status = "Needs review".into();
            display.reason = "The current movie file or its slot could not be verified.".into();
        }
        if let Some(plan) = &saved {
            display.checked = plan.approved_movies.contains(&display.name);
            display.tv_selected = release.id == parent.id && plan.routes.files.iter().any(|f| f.name == display.name);
            display.can_approve = false;
        }
        display
    }).collect();
    let tv_ready = tv_slots.len() == total as usize;
    let capability: Vec<_> = movies
        .values()
        .map(|m| (&m.route, &m.current_identity, m.try_upgrade, &m.policy))
        .collect();
    let fingerprint = hex::encode(Sha256::digest(
        serde_json::to_vec(&(
            id,
            &grab.hash,
            files
                .iter()
                .map(|f| (&f.name, f.size, f.wanted))
                .collect::<Vec<_>>(),
            &tv,
            &capability,
        ))
        .map_err(|e| e.to_string())?,
    ));
    let hold: Option<String> = if saved.is_some() {
        sqlx::query_scalar("SELECT reason FROM library_activity WHERE grab_id=? AND action='Held' ORDER BY id DESC LIMIT 1")
            .bind(id).fetch_optional(&state.db).await.map_err(|e| e.to_string())?
    } else {
        None
    };
    let message = if hold.is_some() {
        "The pack is held for review. Ryokan kept the source files."
    } else if saved.is_some() {
        "The reviewed selection is saved. Ryokan will check every selected TV file before it imports the pack."
    } else if !paused(&item) {
        "Pause the incomplete torrent in Downloads before you apply a selection."
    } else if !tv_ready {
        "The file list does not provide a unique assignment for every TV episode."
    } else {
        ""
    };
    Ok(Proposal {
        view: PackReviewTemplate {
            page: "downloads".into(),
            title_language: cfg.title_language,
            grab_id: id,
            title: grab.torrent_name.clone(),
            parent_title: parent.title,
            rows,
            tv_ready,
            tv_slots: tv_slots.len(),
            tv_total: total,
            can_apply: saved.is_none() && paused(&item) && tv_ready && !tv.is_empty(),
            can_run: saved.is_some() && paused(&item),
            fingerprint,
            message: message.into(),
            error: hold.unwrap_or_default(),
        },
        grab,
        client,
        files,
        tv,
        movies,
        saved,
    })
}

fn render(view: PackReviewTemplate, status: StatusCode) -> Response {
    match view.render() {
        Ok(html) => (status, Html(html)).into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response(),
    }
}

pub async fn page(State(state): State<AppState>, RoutePath(id): RoutePath<i64>) -> Response {
    match proposal(&state, id).await {
        Ok(value) => render(value.view, StatusCode::OK),
        Err(error) => (StatusCode::CONFLICT, error).into_response(),
    }
}

async fn commit(
    state: &AppState,
    p: &Proposal,
    form: &BTreeMap<String, String>,
) -> Result<(), String> {
    if form.get("fingerprint") != Some(&p.view.fingerprint) {
        return Err("The download or a library file changed. Check the updated preview.".into());
    }
    let plan = match form.get("action").map(String::as_str) {
        Some("resume") if p.view.can_run => p
            .saved
            .clone()
            .ok_or("The saved selection is unavailable.")?,
        Some("apply") if p.view.can_apply => {
            let mut routes = p.tv.clone();
            let mut incumbents = BTreeMap::new();
            let mut approved_movies = Vec::new();
            let allowed: BTreeSet<_> = p
                .view
                .rows
                .iter()
                .filter(|row| row.can_approve)
                .map(|row| row.index)
                .collect();
            let approvals: BTreeSet<_> = form
                .iter()
                .filter(|(_, value)| value.as_str() == "on")
                .filter_map(|(key, _)| key.strip_prefix("movie_"))
                .map(|raw| raw.parse::<usize>().map_err(|_| "Invalid movie selection."))
                .collect::<Result<_, _>>()?;
            if !approvals.is_subset(&allowed) {
                return Err("A selected movie is no longer eligible.".into());
            }
            for (index, movie) in &p.movies {
                if approvals.contains(index) || movie.try_upgrade {
                    routes.push(movie.route.clone());
                    incumbents.insert(movie.route.name.clone(), movie.current_identity.clone());
                    if approvals.contains(index) {
                        approved_movies.push(movie.route.name.clone());
                    }
                }
            }
            let sidecars = p
                .files
                .iter()
                .filter_map(|file| {
                    let mut videos = routes
                        .iter()
                        .filter(|route| reviewed_pack::subtitle_companion(&route.name, &file.name));
                    let video = videos.next()?;
                    videos
                        .next()
                        .is_none()
                        .then(|| (file.name.clone(), video.name.clone()))
                })
                .collect();
            let plan = stored::Plan {
                version: 1,
                parent: p.grab.series_id,
                parent_episode_count: p.view.tv_total,
                client_id: p
                    .grab
                    .download_client_id
                    .ok_or("The original download client is unavailable.")?,
                hash: p.grab.hash.to_ascii_lowercase(),
                manifest: manifest(&p.files)?,
                grabbed_at: p.grab.grabbed_at.clone(),
                routes: ReplayPlan {
                    version: 1,
                    files: routes,
                },
                sidecars,
                incumbents,
                approved_movies,
            };
            stored::save(&state.db, p.grab.id, &plan).await?;
            plan
        }
        _ => return Err("Pause the torrent and reopen the preview before applying it.".into()),
    };
    p.client.pause(&plan.hash).await?;
    let item = lookup(&*p.client, &plan.hash).await?;
    let files = p.client.get_files(&plan.hash).await?;
    if !paused(&item) || manifest(&files)? != plan.manifest {
        return Err("The saved plan is on hold because the torrent changed.".into());
    }
    let selected: BTreeSet<_> = plan
        .routes
        .files
        .iter()
        .map(|f| f.name.as_str())
        .chain(plan.sidecars.keys().map(String::as_str))
        .collect();
    let mut set_wanted = Vec::new();
    let mut set_unwanted = Vec::new();
    for (i, file) in files.iter().enumerate() {
        match (file.wanted, selected.contains(file.name.as_str())) {
            (false, true) => set_wanted.push(i),
            (true, false) => set_unwanted.push(i),
            _ => (),
        }
    }
    if !set_unwanted.is_empty() {
        p.client
            .set_file_wanted(&plan.hash, &set_unwanted, false)
            .await?;
    }
    if !set_wanted.is_empty() {
        p.client
            .set_file_wanted(&plan.hash, &set_wanted, true)
            .await?;
    }
    plan.bind(&p.client.get_files(&plan.hash).await?)?;
    let item = lookup(&*p.client, &plan.hash).await?;
    if item.state_kind == DownloadItemState::PausedComplete && item.progress == 1.0 {
        // Deselection can complete a stopped job if every kept file is ready.
        // The importer will apply the same saved plan without a client resume.
        return Ok(());
    }
    if !paused(&item) {
        return Err(
            "The reviewed selection is on hold because the download is no longer paused.".into(),
        );
    }
    p.client.resume(&plan.hash).await?;
    Ok(())
}

pub async fn apply(
    State(state): State<AppState>,
    RoutePath(id): RoutePath<i64>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<BTreeMap<String, String>>,
) -> Response {
    match crate::services::shutdown::spawn(async move {
        let _importers = post_processing::lock_importers().await;
        let value = proposal(&state, id).await?;
        match commit(&state, &value, &form).await {
            Ok(()) => Ok::<_, String>(crate::handlers::responses::htmx_aware_redirect(
                is_htmx,
                &format!("/downloads/pack-review/{id}"),
            )),
            Err(error) => {
                let mut view = proposal(&state, id).await.map_or(value.view, |p| p.view);
                view.error = error;
                Ok(render(view, StatusCode::CONFLICT))
            }
        }
    })
    .await
    {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => (StatusCode::CONFLICT, error).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Pack review could not complete.",
        )
            .into_response(),
    }
}
