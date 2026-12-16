use crate::{
    AppState,
    models::{edition_review, grabbed_torrents},
};
use std::collections::HashMap;

pub(crate) struct CaseLink {
    pub(crate) href: String,
    pub(crate) label: String,
}

pub(crate) type Cases = HashMap<i64, Vec<CaseLink>>;

/// Keep the queue badge, poster filters and direct case links in agreement.
pub(crate) async fn actionable_cases(state: &AppState) -> Result<Cases, sqlx::Error> {
    let (episodes, misgrabs, companion) = tokio::try_join!(
        edition_review::open_episodes(&state.db),
        grabbed_torrents::held_case_ids(&state.db),
        crate::services::jellyfin::decisions::open(state),
    )?;
    let mut cases = Cases::new();
    for case in episodes {
        if !state
            .edition_decisions
            .is_pending(case.series_id, case.episode)
        {
            cases.entry(case.series_id).or_default().push(CaseLink {
                href: format!("/system/edition-review/{}", case.id),
                label: format!("Compare files for E{:02}", case.episode),
            });
        }
    }
    for (id, series_id, name) in misgrabs {
        cases.entry(series_id).or_default().push(CaseLink {
            href: format!("/review/misgrabs/{id}"),
            label: format!("Check title match for {name}"),
        });
    }
    for case in companion.cases {
        cases.entry(case.series_id).or_default().push(CaseLink {
            href: format!("/review#companion-{}", case.id),
            label: format!("Choose Jellyfin progress for E{:02}", case.episode),
        });
    }
    Ok(cases)
}

pub(crate) async fn pending_count(state: &AppState) -> Option<usize> {
    actionable_cases(state)
        .await
        .ok()
        .map(|cases| cases.values().map(Vec::len).sum())
}
