//! Inspect one recycle entry only when the user opens it.
use super::*;
use crate::handlers::edition_review::FileFacts;
use crate::services::media_info;
use axum::http::StatusCode;
use std::path::{Path as FsPath, PathBuf};
use tokio::fs;

struct Row {
    label: &'static str,
    old: String,
    current: String,
    differs: bool,
}

impl Row {
    fn media(
        label: &'static str,
        old: &FileColumn,
        current: &FileColumn,
        value: fn(&FileFacts) -> &str,
    ) -> Self {
        let a = old.facts.as_ref().map(value);
        let b = current.facts.as_ref().map(value);
        Self {
            label,
            old: a.unwrap_or("Unverified").into(),
            current: b.unwrap_or("Unverified").into(),
            differs: matches!((a,b), (Some(left),Some(right)) if left != right),
        }
    }
}

#[derive(Template)]
#[template(path = "partials/library/recycle_comparison.html")]
struct Comparison {
    rows: Vec<Row>,
    old: FileColumn,
    current: FileColumn,
    companions: Vec<String>,
}

#[derive(Default)]
struct FileColumn {
    name: String,
    size: String,
    facts: Option<FileFacts>,
    message: String,
}

impl FileColumn {
    fn unavailable(message: &str) -> Self {
        Self {
            message: message.into(),
            ..Default::default()
        }
    }

    async fn inspect(db: &sqlx::SqlitePool, path: Result<PathBuf, &'static str>) -> Self {
        let path = match path {
            Ok(path) => path,
            Err(reason) => return Self::unavailable(reason),
        };
        let mut column = Self {
            name: path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            ..Default::default()
        };
        match media_info::inspect(db, &path).await {
            Ok(info) => {
                column.size = recycle::human_bytes(info.identity.size);
                column.facts = Some(FileFacts::from_info(&info));
            }
            Err(_) => column.message = "Could not verify the media tracks.".into(),
        }
        column
    }
}

pub async fn compare(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let (bin, root) = match bin_path(&state).await {
        Ok(paths) => paths,
        Err(response) => return *response,
    };
    let entry = match recycle::find_entry(&bin, &id).await {
        Ok(Some(entry)) => entry,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                "This recycle entry is no longer available.",
            )
                .into_response();
        }
        Err(reason) => {
            return (status_for(&reason), "Could not read the recycle entry.").into_response();
        }
    };
    if entry.manifest.kind == RecycleKind::SeriesFolder {
        return Html("This entry contains a release folder. Restore applies to the entire folder.")
            .into_response();
    }
    let original = FsPath::new(&entry.manifest.original_path);
    let old_path = recycled_video(FsPath::new(&bin), &entry).await;
    let current_path = current_video(&state.db, FsPath::new(&root), &entry).await;
    let (old, current) = tokio::join!(
        FileColumn::inspect(&state.db, old_path),
        FileColumn::inspect(&state.db, current_path)
    );
    let rows = vec![
        Row::media("Runtime", &old, &current, |f| &f.duration),
        Row::media("Resolution", &old, &current, |f| &f.quality),
        Row::media("Dialogue audio", &old, &current, |f| &f.audio),
        Row::media("Selectable subtitles", &old, &current, |f| &f.subtitles),
    ];
    let view = Comparison {
        rows,
        old,
        current,
        companions: entry
            .manifest
            .files
            .iter()
            .filter(|s| Some(s.as_str()) != original.file_name().and_then(|n| n.to_str()))
            .cloned()
            .collect(),
    };
    match view.render() {
        Ok(html) => Html(html).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn recycled_video(bin: &FsPath, entry: &RecycleEntry) -> Result<PathBuf, &'static str> {
    let missing = "The recycled video is unavailable.";
    let original = FsPath::new(&entry.manifest.original_path);
    let name = original
        .file_name()
        .and_then(|v| v.to_str())
        .ok_or(missing)?;
    if !media::is_library_file(original)
        || media::is_stream_stub(name)
        || !entry.manifest.files.iter().any(|f| f == name)
    {
        return Err(missing);
    }
    let expected = fs::canonicalize(bin)
        .await
        .map_err(|_| missing)?
        .join(&entry.date)
        .join(&entry.entry_id)
        .join(name);
    let path = fs::canonicalize(entry.dir.join(name))
        .await
        .map_err(|_| missing)?;
    if path != expected || !fs::metadata(&path).await.is_ok_and(|meta| meta.is_file()) {
        return Err(missing);
    }
    Ok(path)
}

async fn current_video(
    db: &sqlx::SqlitePool,
    root: &FsPath,
    entry: &RecycleEntry,
) -> Result<PathBuf, &'static str> {
    let untracked = "The original release is no longer tracked.";
    let id = entry
        .manifest
        .series_id
        .ok_or("The original release was not recorded.")?;
    let series = series::get_by_id(db, id)
        .await
        .map_err(|_| "Could not read the library.")?
        .ok_or(untracked)?;
    if !media::valid_library_location(root, &series.folder_name)
        || series::other_series_in_folder(db, id, &series.folder_name)
            .await
            .map_err(|_| "Could not check folder ownership.")?
            .is_some()
    {
        return Err("The library folder does not identify one release.");
    }
    let root = root.to_owned();
    let original = PathBuf::from(&entry.manifest.original_path);
    tokio::task::spawn_blocking(move || {
        match_current(&root, &series.folder_name, &(&series).into(), &original)
    })
    .await
    .map_err(|_| "Could not inspect the library folder.")?
}

fn match_current(
    root: &FsPath,
    folder: &str,
    release: &media::LibraryFolder,
    original: &FsPath,
) -> Result<PathBuf, &'static str> {
    let missing = "No current copy found in the original library folder.";
    let unclear = "The episode could not be matched to one current file.";
    let base = root.join(folder);
    let parent = original.parent().ok_or(missing)?;
    if !parent.starts_with(&base) {
        return Err(missing);
    }
    let root = root.canonicalize().map_err(|_| missing)?;
    let real_base = base.canonicalize().map_err(|_| missing)?;
    let real_parent = parent.canonicalize().map_err(|_| missing)?;
    if real_base == root || !real_base.starts_with(&root) || !real_parent.starts_with(&real_base) {
        return Err(missing);
    }
    let retired = media::parse_tracked_episode_file(original, &base, release).ok_or(unclear)?;
    let mut found = None;
    for node in parent.read_dir().map_err(|_| missing)? {
        let path = node.map_err(|_| unclear)?.path();
        if !media::is_library_file(&path) {
            continue;
        }
        let Some(current) = media::parse_tracked_episode_file(&path, &base, release) else {
            continue;
        };
        if retired.season_number.unwrap_or(1) != current.season_number.unwrap_or(1)
            || retired.is_special != current.is_special
            || current.episode_last < retired.episode_number
            || current.episode_number > retired.episode_last
        {
            continue;
        }
        let real = path.canonicalize().map_err(|_| unclear)?;
        if path.is_symlink()
            || found.is_some()
            || !real.starts_with(&real_base)
            || !real.is_file()
            || media::is_stream_stub(&current.filename)
            || retired.episodes() != current.episodes()
        {
            return Err(unclear);
        }
        found = Some(real);
    }
    found.ok_or(missing)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn compares_renamed_episodes_and_refuses_overlapping_editions() {
        let tmp = tempfile::tempdir().unwrap();
        let folder = "Franchise/Season Two";
        let release = media::LibraryFolder::from(folder);
        let dir = tmp.path().join(folder).join("Season 01");
        std::fs::create_dir_all(&dir).unwrap();
        let old = dir.join("Example - S01E06 - Original.mkv");
        let new = dir.join("Example - E06 - New.mkv");
        std::fs::write(&new, b"video").unwrap();
        assert_eq!(
            match_current(tmp.path(), folder, &release, &old).unwrap(),
            new.canonicalize().unwrap()
        );
        std::fs::write(dir.join("Example - S01E05-E06.mkv"), b"other").unwrap();
        assert!(match_current(tmp.path(), folder, &release, &old).is_err());
        assert!(
            match_current(
                tmp.path(),
                folder,
                &release,
                &tmp.path().join("Other/Example - E06.mkv")
            )
            .is_err()
        );
    }
}
