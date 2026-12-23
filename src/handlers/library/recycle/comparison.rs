//! Inspect one recycle entry only when the user opens it.
use super::assessment::{self, Assessment};
use super::*;
use crate::handlers::edition_review::FileFacts;
use crate::services::media_info;
use crate::services::media_requirements::Policy;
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
    summary: (&'static str, &'static str, String),
    guidance: String,
    requirements: String,
    rows: Vec<Row>,
    old: FileColumn,
    current: FileColumn,
    companions: Vec<String>,
}

struct FileColumn {
    assessment: Assessment,
    info: Option<media_info::MediaInfo>,
    name: String,
    size: String,
    facts: Option<FileFacts>,
    message: String,
}

impl FileColumn {
    fn unavailable(message: &str) -> Self {
        Self {
            message: message.into(),
            assessment: Assessment::new(None, None),
            info: None,
            facts: None,
            name: String::new(),
            size: String::new(),
        }
    }

    async fn inspect(
        db: &sqlx::SqlitePool,
        path: Result<PathBuf, &'static str>,
        policy: Option<&Policy>,
    ) -> Self {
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
            ..Self::unavailable("")
        };
        match media_info::inspect(db, &path).await {
            Ok(info) => {
                column.size = recycle::human_bytes(info.identity.size);
                column.facts = Some(FileFacts::from_info(&info));
                column.assessment = Assessment::new(policy, Some(&info));
                column.info = Some(info);
            }
            Err(_) => column.message = "Could not verify the media tracks.".into(),
        }
        column
    }
}

pub async fn compare(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let Ok(Some(cfg)) = config::get_config(&state.db).await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let bin = &cfg.recycle_bin_path;
    if bin.trim().is_empty() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let entry = match recycle::find_entry(bin, &id).await {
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
        let bin = PathBuf::from(bin);
        return match tokio::task::spawn_blocking(move || folder_details(&bin, &entry)).await {
            Ok(Some(contents)) => match contents.render() {
                Ok(html) => Html(html).into_response(),
                Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            },
            _ => Html(
                "Could not verify every file in this folder. Keep it until you can check its contents."
            ).into_response(),
        };
    }
    let original = FsPath::new(&entry.manifest.original_path);
    let old_path = recycled_video(FsPath::new(bin), &entry).await;
    let live = library::lookup(&state.db, &cfg, std::slice::from_ref(&entry))
        .await
        .remove(&id);
    let policy = live.as_ref().and_then(|v| v.policy.as_ref());
    let current_path = live
        .as_ref()
        .map(|v| v.path.clone())
        .unwrap_or(Err("Could not identify the original release."));
    let (old, current) = tokio::join!(
        FileColumn::inspect(&state.db, old_path, policy),
        FileColumn::inspect(&state.db, current_path, policy)
    );
    let rows = vec![
        Row::media("Runtime", &old, &current, |f| &f.duration),
        Row::media("Resolution", &old, &current, |f| &f.quality),
        Row::media("Dialogue audio", &old, &current, |f| &f.audio),
        Row::media("Selectable subtitles", &old, &current, |f| &f.subtitles),
    ];
    let view = Comparison {
        summary: summary(&entry, live.as_ref(), current.info.as_ref()),
        guidance: assessment::guidance(old.info.as_ref(), current.info.as_ref(), policy),
        requirements: policy.map(assessment::requirements).unwrap_or_default(),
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

#[derive(Template)]
#[template(path = "partials/library/recycle_folder.html")]
struct FolderDetails {
    videos: Vec<String>,
    other: usize,
}

// Show the full scope of a folder action. Never descend through links, or
// report a partial scan as an empty folder.
fn folder_details(bin: &FsPath, entry: &RecycleEntry) -> Option<FolderDetails> {
    let name = FsPath::new(&entry.manifest.original_path)
        .file_name()?
        .to_str()?;
    if entry.manifest.files.len() != 1 || entry.manifest.files[0] != name {
        return None;
    }
    let expected = bin
        .canonicalize()
        .ok()?
        .join(&entry.date)
        .join(&entry.entry_id)
        .join(name);
    let base = entry.dir.join(name).canonicalize().ok()?;
    if base != expected {
        return None;
    }
    let mut stack = vec![base.clone()];
    let mut budget = 5000usize;
    let mut videos = Vec::new();
    let mut other = 0;
    while let Some(dir) = stack.pop() {
        if dir.strip_prefix(&base).ok()?.components().count() > 10 {
            return None;
        }
        for item in dir.read_dir().ok()? {
            budget = budget.checked_sub(1)?;
            let item = item.ok()?;
            let ty = item.file_type().ok()?;
            if ty.is_dir() {
                stack.push(item.path());
            } else if !ty.is_file() {
                return None;
            } else if media::is_library_file(&item.path()) {
                videos.push(
                    item.path()
                        .strip_prefix(&base)
                        .ok()?
                        .to_string_lossy()
                        .into_owned(),
                );
            } else {
                other += 1
            }
        }
    }
    videos.sort();
    Some(FolderDetails { videos, other })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn folder_scope_distinguishes_empty_nested_and_unreadable_entries() {
        let temp = tempfile::tempdir().unwrap();
        let entry = RecycleEntry {
            entry_id: "abcd1234".into(),
            date: "2026-01-01".into(),
            dir: temp.path().join("2026-01-01/abcd1234"),
            manifest: recycle::RecycleManifest {
                kind: RecycleKind::SeriesFolder,
                series_id: None,
                series_title: "Example".into(),
                original_path: "/media/Example".into(),
                reason: String::new(),
                recycled_at: 0,
                size_bytes: 0,
                files: vec!["Example".into()],
            },
        };
        let dir = entry.dir.join("Example/Season 01");
        assert!(folder_details(temp.path(), &entry).is_none());
        fs::create_dir_all(&dir).unwrap();
        let empty = folder_details(temp.path(), &entry).unwrap();
        assert!(empty.videos.is_empty() && empty.other == 0);
        fs::write(dir.join("E02.mkv"), b"").unwrap();
        fs::write(dir.join("E02.en.srt"), b"").unwrap();
        let list = folder_details(temp.path(), &entry).unwrap();
        assert_eq!(list.videos, vec!["Season 01/E02.mkv"]);
        assert_eq!(list.other, 1);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(temp.path(), dir.join("link")).unwrap();
            assert!(folder_details(temp.path(), &entry).is_none());
        }
    }
}
