//! Catch up episode NFOs after their provider publishes a real title.
//! The episode cache already uses release-relative numbers, including
//! remapped entries. Never reapply an offset or infer an ID from a name.

use super::{EpisodeNfoEntry, episode_nfo};
use crate::models::{log::LogCategory, series};
use crate::services::{
    anilist, jikan, logger, media, media_info::FileIdentity, post_processing, shutdown,
};
use roxmltree::Document;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

struct Release {
    root: PathBuf,
    folder: String,
    provider: i64,
    mal: Option<i64>,
    titles: HashMap<i32, String>,
}

async fn load(db: &SqlitePool, id: i64, slot: Option<i32>) -> Result<Option<Release>, sqlx::Error> {
    // A changed identity or interrupted refresh can leave old episode rows
    // behind. Require the current provider snapshot and its completed mapping.
    // Keep verified release roots even without any eligible titles (films,
    // for example). Only the original episode predicates enable a folder walk.
    type Row = (
        String,
        String,
        i64,
        Option<i64>,
        Option<i32>,
        Option<String>,
    );
    let rows = sqlx::query_as::<_, Row>(
        "SELECT cfg.media_root, s.folder_name, s.anilist_id, s.mal_id, e.episode_number,
                COALESCE(NULLIF(e.title_english,''), NULLIF(e.title,''), e.title_romaji)
         FROM series s JOIN config cfg ON cfg.id = 1
         JOIN series_metadata_cache c ON c.series_id=s.id AND c.provider_id=s.anilist_id
             AND c.mal_id IS s.mal_id
         LEFT JOIN series_episode_metadata e ON e.series_id=s.id AND e.cached_at >= c.cached_at
             AND s.format IN ('TV','TV_SHORT','ONA','OVA')
             AND (s.episodes > 1 OR (s.episodes IS NULL AND EXISTS (
                 SELECT 1 FROM series_episode_metadata WHERE series_id=s.id AND episode_number>1)))
             AND (s.episodes IS NULL OR e.episode_number<=s.episodes)
             AND e.source IN ('jikan','kitsu') AND (? IS NULL OR e.episode_number=?)
         WHERE s.id=? AND s.anilist_id!=0
             AND NOT EXISTS (SELECT 1 FROM series_metadata_mapping_holds WHERE series_id=s.id)",
    )
    .bind(slot)
    .bind(slot)
    .bind(id)
    .fetch_all(db)
    .await?;
    let Some((root, folder, provider, mal, ..)) = rows.first() else {
        return Ok(None);
    };
    if !Path::new(root).is_absolute() || !media::usable_library_path(folder) {
        return Ok(None);
    }
    let mut release = Release {
        root: root.into(),
        folder: folder.clone(),
        provider: *provider,
        mal: *mal,
        titles: HashMap::new(),
    };
    for (.., number, title) in rows {
        let (Some(number), Some(title)) = (number, title) else {
            continue;
        };
        let title = title.trim();
        if anilist::plausible_episode_count(number.into()).is_some()
            && jikan::has_episode_title(number, title)
            && title.len() <= 1024
            && !title
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{fffe}' | '\u{ffff}'))
        {
            release.titles.insert(number, title.to_owned());
        }
    }
    Ok((slot.is_none() || !release.titles.is_empty()).then_some(release))
}

fn read_nfo(path: &Path) -> Option<(fs::Metadata, String)> {
    const LIMIT: u64 = 256 * 1024;
    let file = fs::File::options()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > LIMIT {
        return None;
    }
    let mut xml = String::new();
    file.take(LIMIT + 1).read_to_string(&mut xml).ok()?;
    (xml.len() as u64 == meta.len()).then_some((meta, xml))
}

fn verified_show_title(xml: &str, release: &Release) -> Option<String> {
    let doc = Document::parse(xml).ok()?;
    let root = doc.root_element();
    if !root.has_tag_name("tvshow")
        || root
            .children()
            .any(|n| n.has_tag_name("lockdata") || n.has_tag_name("lockedfields"))
    {
        return None;
    }
    let mut titles = root.children().filter(|n| n.has_tag_name("title"));
    let title = titles.next()?.text()?;
    if title.trim().is_empty() || titles.next().is_some() {
        return None;
    }
    let mut anilist = None;
    let mut mal = None;
    for node in root.children().filter(|n| n.has_tag_name("uniqueid")) {
        let slot = match node
            .attribute("type")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "anilist" => &mut anilist,
            "myanimelist" => &mut mal,
            _ => continue,
        };
        let id = node.text()?.trim().parse::<i64>().ok()?;
        if slot.replace(id).is_some() {
            return None;
        }
    }
    if mal.is_some() && mal != release.mal {
        return None;
    }
    // A MAL ID alone cannot distinguish multiple AniList entries on that ID.
    (anilist == Some(release.provider)
        || (anilist.is_none() && mal.is_some_and(|id| id > 0 && -id == release.provider)))
    .then(|| title.to_owned())
}

// The NFO is already parsed and its identity checked by verified_show_title.
// Accept only the old writer's exact header, plain fields in writer order and
// complete provider/artwork footer. Ratings and titles may have changed since
// import. Preserve their original bytes rather than re-rendering the document.
fn without_relative_fanart(xml: &str, release: &Release) -> Option<String> {
    fn field<'a>(rest: &mut &'a str, tag: &str) -> Option<&'a str> {
        let (value, tail) = rest
            .strip_prefix(&format!("  <{tag}>"))?
            .split_once(&format!("</{tag}>\n"))?;
        if value.contains(['<', '>']) {
            return None;
        }
        *rest = tail;
        Some(value)
    }

    let footer = super::series_footer(
        release.provider,
        release.mal,
        xml.contains("<poster>"),
        xml.contains("<banner>"),
        true,
        false,
    );
    let mut rest = xml
        .strip_prefix(super::SERIES_HEADER)?
        .strip_suffix(&footer)?;
    field(&mut rest, "title")?;
    field(&mut rest, "originaltitle")?;
    if !matches!(
        field(&mut rest, "status")?,
        "Unknown" | "Continuing" | "Ended"
    ) {
        return None;
    }
    for tag in ["plot", "year", "premiered", "rating", "runtime"] {
        let _ = field(&mut rest, tag);
    }
    let mut animation = false;
    while let Some(genre) = field(&mut rest, "genre") {
        animation |= genre.eq_ignore_ascii_case("Animation");
    }
    (rest.is_empty() && animation).then(|| xml.replacen(super::RELATIVE_FANART, "", 1))
}

fn mark_title(xml: &mut String, provider: i64, number: i32) {
    if let Some(end) = xml.find('\n') {
        xml.insert_str(
            end + 1,
            &format!("<!-- Ryokan episode title {provider} {number} -->\n"),
        );
    }
}

// An upgrade may replace the source sidecar while the grouped episode is
// still waiting for its title. Publish the same provider and slot on import.
async fn imported_xml(
    db: &SqlitePool,
    series: &series::Series,
    show: &str,
    entry: &EpisodeNfoEntry,
    runtime: Option<i32>,
) -> String {
    let number = entry.episode;
    if !jikan::has_episode_title(number, &entry.title) {
        return episode_nfo(
            show,
            1,
            &[EpisodeNfoEntry {
                title: String::new(),
                ..entry.clone()
            }],
            runtime,
            None,
        );
    }
    let mut xml = episode_nfo(show, 1, std::slice::from_ref(entry), runtime, None);
    match load(db, series.id, Some(number)).await {
        Ok(Some(verified))
            if verified.provider == series.anilist_id
                && verified.folder == series.folder_name
                && verified
                    .titles
                    .get(&number)
                    .is_some_and(|t| t == entry.title.trim()) =>
        {
            mark_title(&mut xml, verified.provider, number);
        }
        Err(error) => {
            tracing::warn!(series_id=series.id, %error, "Could not verify the imported episode title")
        }
        _ => {}
    }
    xml
}

pub(crate) async fn write_import_episode_nfo(
    db: &SqlitePool,
    series: &series::Series,
    path: &Path,
    show: &str,
    season: i32,
    entries: &[EpisodeNfoEntry],
    runtime: Option<i32>,
) -> io::Result<()> {
    if let [entry] = entries
        && season == 1
        && entry.episode > 0
        && matches!(series.format.as_str(), "TV" | "TV_SHORT" | "ONA" | "OVA")
        && series.episodes != Some(1)
        && super::publishes_jellyfin_view()
    {
        return tokio::fs::write(path, imported_xml(db, series, show, entry, runtime).await).await;
    }
    super::write_multi_episode_nfo(path, show, season, entries, runtime).await
}

fn revised(xml: &str, show: &str, provider: i64, number: i32, title: &str) -> Option<String> {
    let doc = Document::parse(xml).ok()?;
    let root = doc.root_element();
    let field = |key: &str| {
        root.children()
            .find(|n| n.has_tag_name(key))
            .and_then(|n| n.text())
    };
    let runtime = field("runtime").map(str::parse::<i32>).transpose().ok()?;
    let entry = EpisodeNfoEntry {
        episode: number,
        title: String::new(),
        aired: field("aired").unwrap_or_default().to_owned(),
    };
    // Round-trip the original through the very same writer. This excludes
    // edited titles, locks, extra fields, movies, specials and multiple slots.
    if xml != episode_nfo(show, 1, std::slice::from_ref(&entry), runtime, None) {
        return None;
    }
    let mut updated = episode_nfo(
        show,
        1,
        &[EpisodeNfoEntry {
            title: title.into(),
            ..entry
        }],
        runtime,
        None,
    );
    mark_title(&mut updated, provider, number);
    Some(updated)
}

fn replace(path: &Path, old: &fs::Metadata, xml: &str) -> io::Result<bool> {
    let Ok(identity) = FileIdentity::from_metadata(old) else {
        return Ok(false);
    };
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    tmp.write_all(xml.as_bytes())?;
    let new = tmp.as_file().metadata()?;
    if (new.uid(), new.gid()) != (old.uid(), old.gid()) {
        std::os::unix::fs::chown(tmp.path(), Some(old.uid()), Some(old.gid()))?;
    }
    tmp.as_file().set_permissions(old.permissions())?;
    tmp.as_file().sync_all()?;
    let current = path.symlink_metadata()?;
    if !current.is_file()
        || current.nlink() != 1
        || path.canonicalize()? != path
        || current.permissions() != old.permissions()
        || (current.ctime(), current.ctime_nsec()) != (old.ctime(), old.ctime_nsec())
        || FileIdentity::from_metadata(&current).ok() != Some(identity)
    {
        return Ok(false);
    }
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(true)
}

fn visit(release: Release, apply: bool, stopping: impl Fn() -> bool) -> io::Result<(usize, bool)> {
    if stopping() {
        return Ok((0, false));
    }
    let dir = release.root.canonicalize()?.join(&release.folder);
    if dir.canonicalize().ok().as_deref() != Some(dir.as_path()) {
        return Ok((0, false));
    }
    let path = dir.join("tvshow.nfo");
    let Some((meta, xml)) = read_nfo(&path) else {
        return Ok((0, false));
    };
    let Some(show) = verified_show_title(&xml, &release) else {
        return Ok((0, false));
    };
    let titles = if release.titles.is_empty() {
        0
    } else {
        visit_titles(&release, &dir, &show, apply, &stopping)?
    };
    // Only the NFO is replaced. The backdrop itself may be hardlinked
    // to banner.jpg by our artwork writer and must remain untouched.
    let backdrop = if !stopping()
        && !meta.permissions().readonly()
        && meta.nlink() == 1
        && xml.contains(super::RELATIVE_FANART)
        && dir
            .join("backdrop.jpg")
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() > 0)
        && let Some(updated) = without_relative_fanart(&xml, &release)
    {
        !apply || replace(&path, &meta, &updated)?
    } else {
        false
    };
    Ok((titles, backdrop))
}

fn visit_titles(
    release: &Release,
    dir: &Path,
    show: &str,
    apply: bool,
    stopping: impl Fn() -> bool,
) -> io::Result<usize> {
    let folder = media::LibraryFolder::from(&release.folder);
    let mut unique = HashMap::new();
    // A second file covering the same number makes the slot ambiguous,
    // even if that file is a stream stub or spans multiple episodes.
    for (i, entry) in walkdir::WalkDir::new(dir)
        .follow_root_links(false)
        .into_iter()
        .enumerate()
    {
        // A partial walk cannot establish that an episode is unique.
        if stopping() {
            return Ok(0);
        }
        let entry = entry?;
        if i >= 10_000 || entry.depth() > 8 || entry.file_type().is_symlink() {
            return Ok(0);
        }
        let path = entry.path();
        if entry.file_type().is_file()
            && media::is_library_file(path)
            && let Some(file) = media::parse_tracked_episode_file(path, dir, &folder)
            && !file.is_special
            && file.is_own_season()
        {
            for number in file.episodes() {
                if release.titles.contains_key(&number) {
                    let single = !file.is_multi_episode()
                        && !media::is_stream_stub(&file.filename)
                        && file.size_bytes > 0;
                    unique
                        .entry(number)
                        .and_modify(|v| *v = None)
                        .or_insert_with(|| single.then(|| path.to_owned()));
                }
            }
        }
    }
    let mut count = 0;
    for (number, video) in unique {
        // Finish each atomic replacement under its locks. The next sweep
        // safely rediscovers any remaining placeholders.
        if stopping() {
            break;
        }
        let Some(video) = video else { continue };
        let path = video.with_extension("nfo");
        let Some((meta, xml)) = read_nfo(&path) else {
            continue;
        };
        if meta.permissions().readonly() || meta.nlink() != 1 || !xml.contains("<title>Episode ") {
            continue;
        }
        let Some(updated) = revised(
            &xml,
            show,
            release.provider,
            number,
            &release.titles[&number],
        ) else {
            continue;
        };
        if !apply {
            return Ok(1);
        }
        if video.symlink_metadata()?.is_file() && replace(&path, &meta, &updated)? {
            count += 1;
        }
    }
    Ok(count)
}

pub async fn backfill(db: &SqlitePool) -> Result<(), String> {
    if shutdown::stopping() {
        return Ok(());
    }
    let ids = sqlx::query_scalar::<_, i64>("SELECT series_id FROM series_metadata_cache")
        .fetch_all(db)
        .await
        .map_err(|e| e.to_string())?;
    let mut total = 0;
    let mut backdrops = 0;
    'releases: for id in ids {
        // Most sweeps find nothing to do. Take the import and removal locks
        // only for affected releases, then recheck the complete mapping.
        for apply in [false, true] {
            if shutdown::stopping() {
                break 'releases;
            }
            let locks = if apply {
                tokio::select! {
                    biased;
                    _ = shutdown::requested() => break 'releases,
                    locks = post_processing::lock_importers() => Some(locks),
                }
            } else {
                None
            };
            let Some(release) = load(db, id, None).await.map_err(|e| e.to_string())? else {
                break;
            };
            if apply
                && series::other_series_in_folder(db, id, &release.folder)
                    .await
                    .map_err(|e| e.to_string())?
                    .is_some()
            {
                break;
            }
            let result = tokio::task::spawn_blocking(move || {
                let _locks = locks;
                visit(release, apply, shutdown::stopping)
            })
            .await
            .map_err(|e| e.to_string())?;
            match result {
                Ok((0, false)) => break,
                Ok((n, backdrop)) if apply => {
                    total += n;
                    backdrops += usize::from(backdrop);
                }
                Ok(_) => (),
                Err(error) => {
                    tracing::warn!(series_id=id,%error,"Could not update Jellyfin sidecars. The next refresh will retry.");
                    break;
                }
            }
        }
    }
    if shutdown::stopping() {
        tracing::info!(
            updated = total,
            "Leaving remaining episode title checks for the next refresh"
        );
    }
    if backdrops > 0 {
        logger::info(
            db,
            LogCategory::Jellyfin,
            &format!("Removed obsolete backdrop references from {backdrops} series NFOs"),
            "",
        )
        .await;
    }
    if total > 0 {
        logger::info(
            db,
            LogCategory::Jellyfin,
            &format!("Updated {total} placeholder episode titles"),
            "",
        )
        .await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{in_memory_pool, seed_series};
    use std::os::unix::fs::symlink;

    fn placeholder(number: i32) -> String {
        episode_nfo(
            "A & B",
            1,
            &[EpisodeNfoEntry {
                episode: number,
                title: String::new(),
                aired: "-".into(),
            }],
            Some(24),
            None,
        )
    }

    #[test]
    fn refuses_edited_locked_and_ambiguous_sidecars() {
        let xml = placeholder(7);
        for value in [
            xml.replace("Episode 7", "My title"),
            xml.replace("A &amp; B", "Another show"),
            xml.replace("<title>", "<lockdata>true</lockdata><title>"),
            xml.replace("<season>1", "<season>0"),
            xml.replace("<episode>7", "<episode>8"),
            xml.clone() + &placeholder(8),
        ] {
            assert!(revised(&value, "A & B", 10, 7, "Replacement").is_none());
        }
    }

    #[test]
    fn shutdown_leaves_only_complete_titles_and_the_next_scan_finishes() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("Show/Season 01");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.parent().unwrap().join("tvshow.nfo"),
            r#"<tvshow><title>A &amp; B</title><uniqueid type="anilist">42</uniqueid></tvshow>"#,
        )
        .unwrap();
        let path = |n| dir.join(format!("Show - E{n:02} - Episode {n} [1080p WEB].nfo"));
        for n in 1..=2 {
            fs::write(path(n).with_extension("mkv"), b"fixture").unwrap();
            fs::write(path(n), placeholder(n)).unwrap();
        }
        let release = || Release {
            root: temp.path().canonicalize().unwrap(),
            folder: "Show".into(),
            provider: 42,
            mal: None,
            titles: [(1, "First".into()), (2, "Second".into())].into(),
        };
        // Either slot may be visited first. Signal as soon as one is published.
        let published = || {
            (1..=2)
                .filter(|&n| {
                    let xml = fs::read_to_string(path(n)).unwrap();
                    let title = if n == 1 { "First" } else { "Second" };
                    let expected = revised(&placeholder(n), "A & B", 42, n, title).unwrap();
                    assert!(xml == placeholder(n) || xml == expected);
                    xml == expected
                })
                .count()
        };
        assert_eq!(
            visit(release(), true, || published() > 0).unwrap(),
            (1, false)
        );
        assert_eq!(published(), 1);
        assert_eq!(visit(release(), true, || false).unwrap(), (1, false));
        assert_eq!(published(), 2);
        assert_eq!(visit(release(), true, || false).unwrap(), (0, false));
    }

    #[tokio::test]
    async fn repairs_only_the_generated_backdrop_reference_once_even_without_episode_titles() {
        let db = in_memory_pool().await;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("Film");
        fs::create_dir(&dir).unwrap();
        sqlx::query("INSERT INTO config(id,media_root) VALUES(1,?)")
            .bind(temp.path().to_str().unwrap())
            .execute(&db)
            .await
            .unwrap();
        let id = seed_series(&db, 42, "Film").await;
        sqlx::query("UPDATE series SET format='MOVIE', episodes=1, mal_id=43 WHERE id=?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO series_metadata_cache(series_id,provider_id,mal_id,detail_json) VALUES(?,42,43,'{}')")
            .bind(id).execute(&db).await.unwrap();
        let path = dir.join("tvshow.nfo");
        let row = series::get_by_id(&db, id).await.unwrap().unwrap();
        super::super::write_series_nfo(&path, &row, None, "english", true, true, false)
            .await
            .unwrap();
        let current = fs::read_to_string(&path)
            .unwrap()
            .replace("<title>Film</title>", "<title>Older title</title>")
            .replace("  <genre>", "  <rating>7.5</rating>\n  <genre>");
        let legacy = current.replace(
            "</tvshow>",
            "  <fanart>\n    <thumb>backdrop.jpg</thumb>\n  </fanart>\n</tvshow>",
        );
        fs::write(&path, &legacy).unwrap();
        backfill(&db).await.unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            legacy,
            "no local backdrop"
        );

        let banner = dir.join("banner.jpg");
        let art = dir.join("backdrop.jpg");
        fs::write(&banner, b"artwork").unwrap();
        symlink(&banner, &art).unwrap();
        backfill(&db).await.unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), legacy);
        fs::remove_file(&art).unwrap();
        fs::hard_link(&banner, &art).unwrap();
        let other = seed_series(&db, 43, "Film/Other").await;
        backfill(&db).await.unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), legacy, "shared folder");
        series::update_folder(&db, other, "Other").await.unwrap();
        let link = temp.path().join("saved.nfo");
        fs::hard_link(&path, &link).unwrap();
        backfill(&db).await.unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), legacy);
        fs::remove_file(&path).unwrap();
        symlink(&link, &path).unwrap();
        backfill(&db).await.unwrap();
        assert!(path.is_symlink());
        assert_eq!(fs::read_to_string(&link).unwrap(), legacy);
        fs::remove_file(&path).unwrap();
        for custom in [
            legacy.replace(">42<", ">84<"),
            legacy.replace(
                "  <art>",
                "  <uniqueid type=\"AniList\">42</uniqueid>\n  <art>",
            ),
            legacy.replace("  <art>", "  <lockedfields>Images</lockedfields>\n  <art>"),
            legacy.replace("  <art>", "  <custom>Keep</custom>\n  <art>"),
            legacy.replace(
                "  <fanart>",
                "  <fanart><thumb>other.jpg</thumb></fanart>\n  <fanart>",
            ),
            legacy.replace("poster.jpg", "custom.png"),
            legacy.replace("backdrop.jpg", "https://example.test/other.jpg"),
        ] {
            fs::write(&path, &custom).unwrap();
            backfill(&db).await.unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), custom);
        }
        fs::write(&path, &legacy).unwrap();
        backfill(&db).await.unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), current);
        // The banner write may have failed independently of the backdrop.
        let banner_field = "    <banner>banner.jpg</banner>\n";
        assert!(legacy.contains(banner_field));
        fs::write(&path, legacy.replace(banner_field, "")).unwrap();
        backfill(&db).await.unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            current.replace(banner_field, "")
        );
        assert_eq!(
            art.metadata().unwrap().ino(),
            banner.metadata().unwrap().ino()
        );
        assert_eq!(fs::read(art).unwrap(), b"artwork");
        let inode = path.metadata().unwrap().ino();
        backfill(&db).await.unwrap();
        assert_eq!(path.metadata().unwrap().ino(), inode);
    }

    #[tokio::test]
    async fn updates_only_unique_verified_episodes_once() {
        let db = in_memory_pool().await;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("Franchise/Show/Season 01");
        fs::create_dir_all(&dir).unwrap();
        sqlx::query("INSERT INTO config(id,media_root) VALUES(1,?)")
            .bind(temp.path().to_str().unwrap())
            .execute(&db)
            .await
            .unwrap();
        let id = seed_series(&db, 42, "A & B").await;
        sqlx::query(
            "UPDATE series SET folder_name='Franchise/Show', format='ONA', episodes=12 WHERE id=?",
        )
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO series_metadata_cache(series_id,provider_id,detail_json) VALUES(?,42,'{}')")
            .bind(id).execute(&db).await.unwrap();
        let tvshow = dir.parent().unwrap().join("tvshow.nfo");
        fs::write(
            &tvshow,
            r#"<tvshow><title>A &amp; B</title><uniqueid type="anilist">42</uniqueid></tvshow>"#,
        )
        .unwrap();
        let path = |n| dir.join(format!("Show - E{n:02} - Episode {n} [1080p WEB].nfo"));
        for number in 1..=11 {
            fs::write(path(number).with_extension("mkv"), b"fixture").unwrap();
            fs::write(path(number), placeholder(number)).unwrap();
            sqlx::query("INSERT INTO series_episode_metadata(series_id,episode_number,title,source) VALUES (?,?,?,'jikan')")
                .bind(id).bind(number).bind(format!("Day & Night <{number}>")).execute(&db).await.unwrap();
        }
        fs::write(dir.join("Show - S01E01.mkv"), b"second copy").unwrap();
        fs::write(dir.join("Show - S01E02-E03.mkv"), b"double").unwrap();
        fs::write(
            path(4),
            placeholder(4).replace("Episode 4", "A custom name"),
        )
        .unwrap();
        sqlx::query("UPDATE series_episode_metadata SET title='Episode 5' WHERE episode_number=5")
            .execute(&db)
            .await
            .unwrap();
        fs::hard_link(path(6), temp.path().join("kept.nfo")).unwrap();
        sqlx::query("INSERT INTO series_metadata_mapping_holds(series_id,provider_id,title_json,reason) VALUES (?,42,'{}','ambiguous')")
            .bind(id).execute(&db).await.unwrap();
        backfill(&db).await.unwrap();
        assert_eq!(fs::read_to_string(path(7)).unwrap(), placeholder(7));
        let row = series::get_by_id(&db, id).await.unwrap().unwrap();
        let mut entry = EpisodeNfoEntry {
            episode: 7,
            title: "Day & Night <7>".into(),
            aired: "-".into(),
        };
        assert!(
            !imported_xml(&db, &row, "A & B", &entry, Some(24))
                .await
                .contains("<!-- Ryokan")
        );
        sqlx::query("DELETE FROM series_metadata_mapping_holds")
            .execute(&db)
            .await
            .unwrap();
        backfill(&db).await.unwrap();
        for n in 1..=11 {
            let xml = fs::read_to_string(path(n)).unwrap();
            let original = placeholder(n);
            let expected = match n {
                1..=3 | 5..=6 => original,
                4 => original.replace("Episode 4", "A custom name"),
                _ => original
                    .replace(
                        "<episodedetails>",
                        &format!("<!-- Ryokan episode title 42 {n} -->\n<episodedetails>"),
                    )
                    .replace(
                        &format!("Episode {n}"),
                        &format!("Day &amp; Night &lt;{n}&gt;"),
                    ),
            };
            assert_eq!(xml, expected);
            assert_eq!(fs::read(path(n).with_extension("mkv")).unwrap(), b"fixture");
        }
        let inode = path(11).metadata().unwrap().ino();
        // A replacement before Companion's first pass must carry the exact
        // same metadata as a backfill, including the verified title marker.
        assert_eq!(
            imported_xml(&db, &row, "A & B", &entry, Some(24)).await,
            fs::read_to_string(path(7)).unwrap()
        );
        entry.title = "An unrelated name".into();
        assert!(
            !imported_xml(&db, &row, "A & B", &entry, Some(24))
                .await
                .contains("<!-- Ryokan")
        );
        for generic in ["TBA", "Episode 007", "Episode 13"] {
            entry.title = generic.into();
            assert_eq!(
                imported_xml(&db, &row, "A & B", &entry, Some(24)).await,
                placeholder(7)
            );
        }
        backfill(&db).await.unwrap();
        assert_eq!(path(11).metadata().unwrap().ino(), inode);
        let target = temp.path().join("other.nfo");
        fs::rename(path(7), &target).unwrap();
        fs::write(&target, placeholder(7)).unwrap();
        symlink(&target, path(7)).unwrap();
        backfill(&db).await.unwrap();
        assert!(path(7).is_symlink());
        assert_eq!(fs::read_to_string(target).unwrap(), placeholder(7));
    }
}
