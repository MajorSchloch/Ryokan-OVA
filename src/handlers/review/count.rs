use crate::{
    AppState,
    models::{edition_review, grabbed_torrents},
};

/// Count one decision per episode or held wrong-title download.
pub(crate) async fn pending_count(state: &AppState) -> Option<usize> {
    let (episodes, misgrabs) = tokio::join!(
        edition_review::open_episodes(&state.db),
        grabbed_torrents::list_held_misgrabs(&state.db, "english", None),
    );
    let editions = episodes
        .ok()?
        .into_iter()
        .filter(|case| {
            !state
                .edition_decisions
                .is_pending(case.series_id, case.episode)
        })
        .count();
    Some(editions + misgrabs.ok()?.len())
}
