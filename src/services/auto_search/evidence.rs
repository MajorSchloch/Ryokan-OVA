//! Per-search diagnostics. Only counts enter activity history. A query can
//! reuse another episode's responses, so these are observations, not requests.
use std::{cell::RefCell, collections::HashSet, future::Future};

use serde::{Deserialize, Serialize};

#[derive(Default, Debug, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Evidence {
    pub episode_search: bool,
    pub pack_search: bool,
    pub listings: Option<usize>,
    pub indexers: usize,
    pub indexers_with_errors: usize,
    pub ranked: usize,
    pub packs_ranked: usize,
    pub blocked: usize,
    pub policy_exclusions: usize,
    pub title_holds: usize,
}

#[derive(Default)]
struct Trace {
    counts: Evidence,
    // None represents the built-in Nyaa search.
    indexers: HashSet<Option<i64>>,
    errors: HashSet<Option<i64>>,
}

tokio::task_local! {
    static TRACE: RefCell<Trace>;
}

/// A fresh scope even for concurrent or nested searches. Unrelated paths
/// (including interactive previews) do not allocate a trace or write events.
pub(crate) fn capture<T>(work: impl Future<Output = T>) -> impl Future<Output = (T, Evidence)> {
    // Keep the search state machine off the stack of the enclosing scheduler.
    let work = Box::pin(work);
    TRACE.scope(RefCell::default(), async {
        let result = work.await;
        let mut trace = TRACE.with(RefCell::take);
        trace.counts.indexers = trace.indexers.len();
        trace.counts.indexers_with_errors = trace.errors.len();
        (result, trace.counts)
    })
}

pub(super) fn observe(f: impl FnOnce(&mut Evidence)) {
    let _ = TRACE.try_with(|trace| f(&mut trace.borrow_mut().counts));
}

pub(super) fn indexer(id: Option<i64>, error: bool) {
    let _ = TRACE.try_with(|trace| {
        let mut trace = trace.borrow_mut();
        trace.indexers.insert(id);
        if error {
            trace.errors.insert(id);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn concurrent_searches_keep_separate_counts_and_deduplicate_indexers() {
        observe(|e| e.ranked = 100);
        let ((_, pack), (_, single)) = tokio::join!(
            capture(async {
                indexer(Some(4), true);
                tokio::task::yield_now().await;
                indexer(Some(4), false);
                indexer(None, false);
                observe(|e| e.packs_ranked += 3);
            }),
            capture(async {
                indexer(Some(4), false);
                observe(|e| e.ranked += 2);
            })
        );
        assert_eq!((pack.indexers, pack.indexers_with_errors), (2, 1));
        assert_eq!((pack.packs_ranked, pack.ranked), (3, 0));
        assert_eq!((single.indexers, single.indexers_with_errors), (1, 0));
        assert_eq!((single.packs_ranked, single.ranked), (0, 2));
    }
}
