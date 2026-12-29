//! Read-only episode facts shared by the grouped and table views.
use crate::{
    models::series::Series,
    services::{anilist::plausible_episode_count, media},
};
use sqlx::SqlitePool;
use std::collections::{BTreeSet, HashMap};

#[derive(Default)]
pub(super) struct Inventory {
    pub on_disk: Option<usize>,
    pub have: Option<std::collections::HashSet<i32>>,
    pub aired: BTreeSet<i32>,
    pub upcoming: BTreeSet<i32>,
    pub future_frontier: Option<i32>,
    pub next_known: Option<(i64, i32, bool)>,
    pub missing: Option<Vec<i32>>,
}

pub(super) type CheckedFiles = HashMap<i64, media::CheckedRelease>;

pub(super) async fn scan(root: &str, library: &[Series]) -> CheckedFiles {
    let folders = library.iter().map(|s| (s.id, s.into())).collect();
    media::checked_library(root.to_owned(), folders, true).await
}

pub(super) async fn load(
    db: &SqlitePool,
    root: &str,
    library: &[Series],
) -> Result<HashMap<i64, Inventory>, sqlx::Error> {
    Ok(load_with_files(db, root, library).await?.0)
}

pub(super) async fn load_with_files(
    db: &SqlitePool,
    root: &str,
    library: &[Series],
) -> Result<(HashMap<i64, Inventory>, CheckedFiles), sqlx::Error> {
    let now = chrono::Utc::now().timestamp();
    let (disk, schedules) = tokio::join!(
        scan(root, library),
        crate::models::episode_airings::schedules(db, now)
    );
    let mut schedules = schedules?;
    let mut inventory = HashMap::new();
    for s in library {
        let mut schedule = schedules.remove(&s.id).unwrap_or_default();
        let total = s.episodes.and_then(|n| plausible_episode_count(n.into()));
        if matches!(s.status.as_str(), "FINISHED" | "FINISHED_AIRING")
            && let Some(total) = total
        {
            schedule.aired.extend(1..=total);
        }
        schedule
            .aired
            .retain(|ep| !schedule.upcoming.contains(ep) && total.is_none_or(|n| *ep <= n));
        let slots = disk
            .get(&s.id)
            .map(|files| media::episode_slots(&files.episodes));
        let aired = schedule.aired.clone();
        let missing = slots.as_ref().and_then(|have| {
            let enough = !schedule.aired.is_empty()
                || matches!(s.status.as_str(), "NOT_YET_RELEASED" | "NOT_YET_AIRED")
                || schedule.upcoming.contains(&1)
                || total.is_some_and(|n| (1..=n).all(|ep| have.contains(&ep)));
            enough.then(|| {
                schedule
                    .aired
                    .into_iter()
                    .filter(|ep| !have.contains(ep))
                    .collect()
            })
        });
        inventory.insert(
            s.id,
            Inventory {
                on_disk: slots.as_ref().map(|s| s.len()),
                have: slots,
                aired,
                upcoming: schedule.upcoming,
                future_frontier: schedule.future_frontier,
                next_known: schedule.next_known,
                missing,
            },
        );
    }
    Ok((inventory, disk))
}
