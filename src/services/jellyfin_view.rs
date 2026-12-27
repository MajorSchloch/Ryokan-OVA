//! Optional filesystem view for Jellyfin. A release keeps its original flat
//! path while Ryokan owns its physical franchise path. No media is copied.
use super::media;
use crate::models::series;
use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
};

const STATE: &str = ".ryokan-library-view.json";
const COMPANION_CATALOG: &str = ".ryokan-franchises.json";
const TEMP_LINK: &str = ".ryokan-library-view-link";
const RELEASE_SCAN_DEPTH: usize = 8;
const RELEASE_SCAN_ENTRIES: usize = 10_000;
static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
type Links = BTreeMap<String, String>;
mod availability;
pub use availability::refresh_companion_availability;
mod imports;
pub(crate) use imports::ImportUpdates;
pub(crate) mod retirements;

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    version: u8,
    media_root: PathBuf,
    source_root: PathBuf,
    links: Links,
    pending: Option<Links>,
    /// Empty kept releases whose tracking rows no longer reserve their alias.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    reserved: Links,
}

fn error(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn directories(root: &Path) -> Result<Vec<String>, String> {
    fs::read_dir(root)
        .map_err(error)?
        .map(|entry| {
            let entry = entry.map_err(error)?;
            let meta = entry.file_type().map_err(error)?;
            if meta.is_symlink() && entry.path().is_dir() {
                return Err(
                    "Resolve linked top-level media folders before enabling the Jellyfin view"
                        .into(),
                );
            }
            Ok((meta.is_dir() && !meta.is_symlink())
                .then(|| entry.file_name().to_string_lossy().into_owned()))
        })
        .collect::<Result<Vec<_>, String>>()
        .map(|rows| rows.into_iter().flatten().collect())
}

async fn aliases(
    db: &SqlitePool,
    root: &Path,
    view: &Path,
) -> Result<(Links, HashSet<String>), String> {
    let previous: State = if view.join(STATE).exists() {
        serde_json::from_slice(&fs::read(view.join(STATE)).map_err(error)?).map_err(error)?
    } else {
        State::default()
    };
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await.map_err(error)?;
    let rows = sqlx::query("SELECT id,folder_name,season_year FROM series ORDER BY id")
        .fetch_all(&mut *tx)
        .await
        .map_err(error)?;
    let mut claimed: Vec<String> = Vec::new();
    for row in &rows {
        let path: String = row.get("folder_name");
        if path.is_empty() {
            continue;
        }
        if claimed
            .iter()
            .any(|other| media::library_paths_overlap(other, &path))
        {
            return Err("Library releases share a folder or a parent folder. Resolve their ownership before enabling the Jellyfin view".into());
        }
        claimed.push(path);
    }
    let mut parents: HashSet<String> = sqlx::query_scalar::<_, String>(
        "SELECT library_folder FROM release_follows WHERE library_folder != ''",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(error)?
    .into_iter()
    .collect();
    for row in &rows {
        let path: String = row.get("folder_name");
        if let Some((parent, _)) = path.split_once('/') {
            parents.insert(parent.into());
        }
    }
    let disk: HashSet<_> = directories(root)?
        .into_iter()
        .filter(|p| !parents.contains(p))
        .map(|p| p.to_ascii_lowercase())
        .collect();
    let mut taken: HashSet<String> =
        sqlx::query_scalar::<_, String>("SELECT lower(folder_name) FROM series_library_aliases")
            .fetch_all(&mut *tx)
            .await
            .map_err(error)?
            .into_iter()
            .collect();
    let registered = taken.clone();
    taken.extend(
        previous
            .links
            .keys()
            .chain(previous.pending.iter().flat_map(|p| p.keys()))
            .chain(previous.reserved.keys())
            .map(|name| name.to_ascii_lowercase()),
    );
    for row in rows {
        let id: i64 = row.get("id");
        let path: String = row.get("folder_name");
        if path.is_empty() {
            continue;
        }
        if !media::usable_library_path(&path) {
            return Err(format!("Invalid library path for series {id}"));
        }
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM series_library_aliases WHERE series_id=?)",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .map_err(error)?;
        if exists {
            continue;
        }
        let leaf = path.rsplit('/').next().unwrap();
        let retained = previous
            .links
            .iter()
            .chain(previous.pending.iter().flat_map(|p| p.iter()))
            .chain(previous.reserved.iter())
            .find(|(name, relative)| {
                **relative == path && !registered.contains(&name.to_ascii_lowercase())
            });
        let alias = retained.map(|(name, _)| name.clone()).unwrap_or_else(|| {
            series::unique_folder_among(leaf.into(), row.get("season_year"), |candidate| {
                taken.contains(&candidate.to_ascii_lowercase())
                    || (disk.contains(&candidate.to_ascii_lowercase())
                        && !path.eq_ignore_ascii_case(candidate))
            })
        });
        // A newly assigned alias must never inherit an old permission to
        // retire links. Invalidate in the same transaction, even for re-adds
        // whose alias changed. Restore deliberately disallows new triggers.
        sqlx::query(
            "DELETE FROM jellyfin_retirements WHERE alias=? COLLATE NOCASE
             OR folder=? COLLATE NOCASE OR source_provider_id=(SELECT anilist_id FROM series WHERE id=?)",
        )
        .bind(&alias)
        .bind(&path)
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(error)?;
        sqlx::query("INSERT INTO series_library_aliases(series_id,folder_name) VALUES(?,?)")
            .bind(id)
            .bind(&alias)
            .execute(&mut *tx)
            .await
            .map_err(error)?;
        taken.insert(alias.to_ascii_lowercase());
    }
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT a.folder_name,s.folder_name FROM series_library_aliases a JOIN series s ON s.id=a.series_id ORDER BY a.folder_name",
    ).fetch_all(&mut *tx).await.map_err(error)?;
    tx.commit().await.map_err(error)?;
    Ok((rows.into_iter().collect(), parents))
}

fn save(root: &Path, state: &State) -> Result<(), String> {
    let mut file = tempfile::NamedTempFile::new_in(root).map_err(error)?;
    serde_json::to_writer(&mut file, state).map_err(error)?;
    file.flush().map_err(error)?;
    file.as_file().sync_all().map_err(error)?;
    file.persist(root.join(STATE)).map_err(error)?;
    fs::File::open(root)
        .and_then(|f| f.sync_all())
        .map_err(error)
}

fn available(root: &Path, relative: &str) -> Result<bool, String> {
    if !media::valid_library_location(root, relative) {
        return Err(format!("Invalid or linked media path: {relative}"));
    }
    match root.join(relative).symlink_metadata() {
        Ok(meta) if meta.is_dir() && !meta.is_symlink() => Ok(true),
        Ok(_) => Err(format!(
            "The media path is no longer a real directory: {relative}"
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(error(e)),
    }
}

fn has_playable_media(path: &Path) -> Result<bool, String> {
    let mut walker = walkdir::WalkDir::new(path)
        // Release roots must be real directories. A season can be linked to
        // another drive, as in Ryokan's ordinary library scan.
        .follow_links(true)
        .max_depth(RELEASE_SCAN_DEPTH)
        .into_iter();
    let mut incomplete = false;
    for index in 0.. {
        let Some(entry) = walker.next() else { break };
        if index >= RELEASE_SCAN_ENTRIES {
            return Err(format!(
                "Too many entries to check for media in {}",
                path.display()
            ));
        }
        let entry = match entry {
            Ok(entry) => entry,
            // A linked ancestor is already part of this scan.
            Err(e) if e.loop_ancestor().is_some() => continue,
            Err(e) => return Err(format!("Cannot check for media in {}: {e}", path.display())),
        };
        if entry.depth() > 0 && entry.file_name().as_encoded_bytes().starts_with(b".") {
            if entry.file_type().is_dir() {
                walker.skip_current_dir();
            }
            continue;
        }
        if entry.file_type().is_dir() && entry.depth() == RELEASE_SCAN_DEPTH {
            incomplete = true;
        }
        if entry.file_type().is_file() && playable_extension(entry.path()) {
            let metadata = entry.metadata().map_err(error)?;
            if metadata.len() > 0 {
                return Ok(true);
            }
        }
    }
    if incomplete {
        return Err(format!(
            "Media directory is too deep to verify: {}",
            path.display()
        ));
    }
    Ok(false)
}

fn playable_extension(path: &Path) -> bool {
    // The view also serves untracked files that Ryokan does not import.
    let jellyfin_video = |ext: &str| {
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "mov" | "mpeg" | "mpg" | "m2ts" | "mts" | "vob" | "iso" | "asf" | "ogv" | "rmvb"
        )
    };
    media::is_library_file(path)
        || path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(jellyfin_video)
}

fn checked_visibility(path: &Path) -> Option<bool> {
    match has_playable_media(path) {
        Ok(visible) => Some(visible),
        Err(error) => {
            let key = format!("jellyfin-view-scan:{}", path.display());
            if super::logger::first_in_window(&key, std::time::Duration::from_secs(3600)) {
                tracing::warn!(%error, "Could not check a Jellyfin view source; its visibility is unchanged");
            }
            None
        }
    }
}

fn sync_files(
    root: &Path,
    view: &Path,
    source: &Path,
    aliases: Links,
    mut parents: HashSet<String>,
) -> Result<(bool, Links), String> {
    let root = root.canonicalize().map_err(error)?;
    if !view.is_absolute()
        || !source.is_absolute()
        || source == Path::new("/")
        || source == view
        || source == root
        || view.starts_with(&root)
        || root.starts_with(view)
    {
        return Err("The Jellyfin view and source mount must be separate absolute paths outside the media root".into());
    }
    if view.is_symlink() {
        return Err("The Jellyfin view directory cannot be a link".into());
    }
    fs::create_dir_all(view).map_err(error)?;
    let actual = view.canonicalize().map_err(error)?;
    if actual.starts_with(&root) || root.starts_with(&actual) {
        return Err("The Jellyfin view overlaps the media root".into());
    }
    let file = view.join(STATE);
    if file.is_symlink() {
        return Err("The Jellyfin view state cannot be a link".into());
    }
    let old = if file.exists() {
        let state: State =
            serde_json::from_slice(&fs::read(&file).map_err(error)?).map_err(error)?;
        if state.version != 1 || state.media_root != root || state.source_root != source {
            return Err("The Jellyfin view belongs to another media root or source mount".into());
        }
        state
    } else {
        State {
            version: 1,
            media_root: root.clone(),
            source_root: source.into(),
            ..State::default()
        }
    };
    for links in std::iter::once(&old.links)
        .chain(old.pending.iter())
        .chain(std::iter::once(&old.reserved))
    {
        for (name, relative) in links {
            if !media::usable_folder_name(name) || !media::usable_library_path(relative) {
                return Err("Invalid path in the Jellyfin view state".into());
            }
        }
    }
    let mut current = Links::new();
    let mut interrupted_link = false;
    for entry in fs::read_dir(view).map_err(error)? {
        let entry = entry.map_err(error)?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| "A Jellyfin view name is not valid text")?;
        if name == STATE {
            continue;
        }
        if entry.file_type().map_err(error)?.is_file()
            && (name == COMPANION_CATALOG || availability::managed(&entry.path())?)
        {
            continue;
        }
        let target = fs::read_link(entry.path())
            .map_err(|_| format!("Unmanaged file in Jellyfin view: {name}"))?;
        let owned = old
            .links
            .iter()
            .chain(old.pending.iter().flat_map(|p| p.iter()))
            .any(|(alias, relative)| {
                (name == *alias || name == TEMP_LINK) && target == source.join(relative)
            });
        if !owned {
            return Err(format!(
                "A Jellyfin view link changed outside Ryokan: {name}"
            ));
        }
        if name == TEMP_LINK {
            interrupted_link = true;
            continue;
        }
        let relative = target
            .strip_prefix(source)
            .map_err(error)?
            .to_string_lossy()
            .into_owned();
        current.insert(name, relative);
    }
    let mut owners = Links::new();
    let mut tracked = HashSet::new();
    for (name, relative) in aliases {
        if available(&root, &relative)? {
            tracked.insert(name.clone());
            owners.insert(name, relative);
        }
    }
    // Retain untracked files, including a title removed from Ryokan with files kept.
    for (name, relative) in old
        .links
        .iter()
        .chain(old.pending.iter().flat_map(|p| p.iter()))
        .chain(old.reserved.iter())
    {
        if available(&root, relative)? {
            owners
                .entry(name.clone())
                .or_insert_with(|| relative.clone());
        }
    }
    // A kept nested release still owns its franchise parent after its
    // tracking row is removed. Do not expose that parent as another release
    // or let it displace the retained alias with the same name.
    parents.extend(owners.values().filter_map(|relative| {
        relative
            .split_once('/')
            .map(|(parent, _)| parent.to_string())
    }));
    let mut desired = Links::new();
    let mut reserved = Links::new();
    for (name, relative) in &owners {
        let target = match checked_visibility(&root.join(relative)) {
            Some(true) => Some(relative),
            Some(false) => None,
            // An incomplete scan cannot prove an existing link should be
            // removed. Keep only a link that was verified in the view above.
            None => current.get(name),
        };
        if let Some(target) = target {
            if target != relative
                && let Some((parent, _)) = target.split_once('/')
            {
                parents.insert(parent.to_string());
            }
            desired.insert(name.clone(), target.clone());
        } else if !tracked.contains(name) && name != relative {
            // A flat passthrough folder reserves its own name on disk.
            reserved.insert(name.clone(), relative.clone());
        }
    }
    for name in directories(&root)? {
        if parents.contains(&name)
            || !media::usable_folder_name(&name)
            || owners.get(&name) == Some(&name)
            || checked_visibility(&root.join(&name)) != Some(true)
        {
            continue;
        }
        if owners
            .iter()
            .any(|(alias, relative)| alias.eq_ignore_ascii_case(&name) && relative != &name)
        {
            return Err(format!(
                "An untracked folder conflicts with Jellyfin alias {name}"
            ));
        }
        desired.insert(name.clone(), name);
    }
    if interrupted_link {
        fs::remove_file(view.join(TEMP_LINK)).map_err(error)?;
    }
    let changed = current != desired;
    if old.pending.is_none() && !changed && old.links == desired && old.reserved == reserved {
        return Ok((false, desired));
    }
    let state = State {
        version: 1,
        media_root: root,
        source_root: source.into(),
        links: current.clone(),
        pending: Some(desired.clone()),
        reserved,
    };
    save(view, &state)?;
    for (name, relative) in &desired {
        if current.get(name) == Some(relative) {
            continue;
        }
        let temporary = view.join(TEMP_LINK);
        std::os::unix::fs::symlink(source.join(relative), &temporary).map_err(error)?;
        fs::rename(&temporary, view.join(name)).map_err(error)?;
    }
    for name in current.keys().filter(|name| !desired.contains_key(*name)) {
        fs::remove_file(view.join(name)).map_err(error)?;
    }
    let committed = State {
        links: desired,
        pending: None,
        ..state
    };
    save(view, &committed)?;
    Ok((changed, committed.links))
}

async fn publish_catalog(db: &SqlitePool, view: PathBuf, root: &Path) -> Result<(), String> {
    let changes = retirements::snapshot(db, root).await?;
    let catalog = crate::handlers::library::groups::companion::catalog(db)
        .await
        .map_err(error)?;
    tokio::task::spawn_blocking(move || {
        let path = view.join(COMPANION_CATALOG);
        if path.is_symlink() {
            return Err("The Jellyfin companion catalog cannot be a link".into());
        }
        let json = changes.encode(catalog, 8 * 1024 * 1024)?;
        if fs::read(&path).is_ok_and(|old| old == json) {
            return Ok(());
        }
        let mut file = tempfile::NamedTempFile::new_in(&view).map_err(error)?;
        file.write_all(&json).map_err(error)?;
        // The read-only Jellyfin mount can use a different service UID.
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o644))
            .map_err(error)?;
        file.as_file().sync_all().map_err(error)?;
        file.persist(path).map_err(error)?;
        Ok(())
    })
    .await
    .map_err(error)?
}

async fn sync_layout_with_paths(
    db: &SqlitePool,
    root: PathBuf,
    view: PathBuf,
    source: PathBuf,
) -> Result<(bool, Links), String> {
    let _lock = LOCK.lock().await;
    let (aliases, parents) = aliases(db, &root, &view).await?;
    let target = view.clone();
    let media_root = root.clone();
    let layout =
        tokio::task::spawn_blocking(move || sync_files(&root, &view, &source, aliases, parents))
            .await
            .map_err(error)??;
    if let Err(error) = availability::publish(db, target.clone()).await {
        tracing::warn!(%error, "Could not export Jellyfin episode availability");
    }
    if let Err(error) = publish_catalog(db, target, &media_root).await {
        tracing::warn!(%error, "Could not export the Jellyfin franchise catalog");
    }
    Ok(layout)
}

pub async fn sync_with_paths(
    db: &SqlitePool,
    root: PathBuf,
    view: PathBuf,
    source: PathBuf,
) -> Result<bool, String> {
    Ok(sync_layout_with_paths(db, root, view, source).await?.0)
}

/// Refresh storylines after a metadata sweep without scanning the media folders.
pub async fn refresh_companion_catalog(db: &SqlitePool) -> Result<(), String> {
    let (Some(view), Some(_)) = (
        super::paths::env_nonblank("RYOKAN_JELLYFIN_VIEW_ROOT"),
        super::paths::env_nonblank("RYOKAN_JELLYFIN_VIEW_SOURCE"),
    ) else {
        return Ok(());
    };
    let view = PathBuf::from(view);
    let _lock = LOCK.lock().await;
    if view.join(STATE).is_file() {
        let cfg = crate::models::config::get_config(db)
            .await
            .map_err(error)?
            .ok_or("Missing media configuration")?;
        publish_catalog(db, view, Path::new(&cfg.media_root)).await?;
    }
    Ok(())
}

/// Both variables are required. The source root names the real-media mount
/// inside Jellyfin; it can differ from the media root inside Ryokan. Report
/// a change only when the visible links have changed.
pub async fn sync(db: &SqlitePool, media_root: &str) -> Result<bool, String> {
    Ok(sync_layout(db, media_root).await?.0)
}

// Keep the exact aliases committed by this sync, even when no link changed.
// The symlink targets refer to a mount visible only inside Jellyfin.
async fn sync_layout(db: &SqlitePool, media_root: &str) -> Result<(bool, Option<Links>), String> {
    let view = super::paths::env_nonblank("RYOKAN_JELLYFIN_VIEW_ROOT");
    let source = super::paths::env_nonblank("RYOKAN_JELLYFIN_VIEW_SOURCE");
    match (view, source) {
        (None, None) => Ok((false, None)),
        (Some(view), Some(source)) if !media_root.is_empty() => {
            let (changed, links) =
                sync_layout_with_paths(db, media_root.into(), view.into(), source.into()).await?;
            Ok((changed, Some(links)))
        }
        _ => Err("Set both Jellyfin view paths and the Ryokan media root".into()),
    }
}

#[cfg(test)]
#[path = "jellyfin_view_tests.rs"]
mod tests;
