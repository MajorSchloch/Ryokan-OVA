use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use crate::services::anilist::AnimeDetail;
use crate::services::indexers::{self, Indexer, IndexerSearchOutcome, Release, SearchQuery};
use crate::services::nyaa::{self, SearchOptions, SearchResult};

struct CachedIndexerQuery {
    indexer: Arc<dyn Indexer>,
    releases: Vec<Release>,
}

/// Raw provider results can cross episode boundaries within a pass. Older
/// gaps can also share an unsupported numbering verdict for the exact pack.
/// Positive proofs, ownership and client selection still run for each target.
#[derive(Default)]
pub(crate) struct ProviderResponses {
    nyaa: Mutex<HashMap<SearchOptions, Vec<SearchResult>>>,
    indexers: Mutex<HashMap<(i64, SearchQuery), CachedIndexerQuery>>,
    numbering_holds: Option<Mutex<HashSet<PackIdentity>>>,
}

#[derive(Hash, Eq, PartialEq)]
struct PackIdentity {
    owner: i64,
    mal: Option<i64>,
    count: Option<i32>,
    deferred: bool,
    hash: String,
    publication: String,
    title: String,
}

pub(crate) struct PackCheck<'a> {
    holds: &'a Mutex<HashSet<PackIdentity>>,
    key: PackIdentity,
}

impl PackCheck<'_> {
    pub(crate) fn held(&self) -> bool {
        self.holds.lock().unwrap().contains(&self.key)
    }

    pub(crate) fn record(self, reason: &str) {
        // Transient failures and exhausted publication budgets must retry.
        if super::unsupported_pack_range(reason) {
            self.holds.lock().unwrap().insert(self.key);
        }
    }
}

// Bound retained results even for prolific providers and large alias sets.
// A miss after the limit is an ordinary live query.
const MAX_QUERIES: usize = 1024;
const MAX_ROWS: usize = 12_288;

pub(crate) struct PrivateRetry {
    pub turn: u32,
    pub wanted: Vec<i32>,
    pub excluded: HashSet<String>,
    pub replacing: Option<i64>,
}

#[derive(Default)]
pub(crate) struct BatchLookups {
    pub(super) audit: Option<super::pack_decisions::Audit>,
    pub(crate) receive_only_backfill: bool,
    pub(crate) retry: Option<PrivateRetry>,
    pub(super) discovery: Option<Box<super::pack_discovery::Window>>,
    pub(crate) responses: Arc<ProviderResponses>,
    upgrade_entry_proofs: crate::services::source_numbering::loader::Resolver,
    upgrade_franchise_proofs: crate::services::source_numbering::loader::Resolver,
}

impl BatchLookups {
    pub(crate) fn set_private_retry(&mut self, retry: PrivateRetry) {
        self.retry = Some(retry);
        self.audit = Some(Default::default());
        self.receive_only_backfill = true;
    }

    pub(crate) fn for_missing_pack(shared: Option<Arc<ProviderResponses>>) -> Self {
        Self {
            receive_only_backfill: crate::services::receive_only::configured(),
            responses: shared.unwrap_or_default(),
            ..Self::default()
        }
    }

    pub(crate) fn upgrade_proofs(
        &self,
        franchise: bool,
    ) -> &crate::services::source_numbering::loader::Resolver {
        if franchise {
            &self.upgrade_franchise_proofs
        } else {
            &self.upgrade_entry_proofs
        }
    }
}

impl ProviderResponses {
    pub(crate) fn for_recovery() -> Arc<Self> {
        Arc::new(Self {
            numbering_holds: Some(Mutex::default()),
            ..Self::default()
        })
    }

    pub(crate) fn pack_check(
        &self,
        detail: &AnimeDetail,
        candidate: &SearchResult,
        deferred: bool,
    ) -> Option<PackCheck<'_>> {
        let holds = self.numbering_holds.as_ref()?;
        if candidate.indexer_id.is_some() || !candidate.is_batch {
            return None;
        }
        Some(PackCheck {
            holds,
            key: PackIdentity {
                owner: detail.id,
                mal: detail.id_mal,
                count: detail.episodes,
                deferred,
                hash: candidate.info_hash.to_ascii_lowercase(),
                publication: nyaa::view_page_url(&candidate.link)?,
                title: candidate.title.clone(),
            },
        })
    }

    pub(super) async fn nyaa(&self, options: SearchOptions) -> Result<Vec<SearchResult>, String> {
        if let Some(results) = self.nyaa.lock().unwrap().get(&options) {
            return Ok(results.clone());
        }
        let results = nyaa::search(&options, 1).await?.results;
        let mut cached = self.nyaa.lock().unwrap();
        if cached.len() < MAX_QUERIES
            && cached.values().map(Vec::len).sum::<usize>() + results.len() <= MAX_ROWS
        {
            cached.insert(options, results.clone());
        }
        Ok(results)
    }

    pub(super) async fn indexers(
        &self,
        indexers: &[Arc<dyn Indexer>],
        query: &SearchQuery,
    ) -> Vec<IndexerSearchOutcome> {
        let mut outcomes = HashMap::new();
        let mut pending = Vec::new();
        {
            let cached = self.indexers.lock().unwrap();
            for indexer in indexers {
                let id = indexer.id();
                if let Some(hit) = cached.get(&(id, query.clone()))
                    && Arc::ptr_eq(&hit.indexer, indexer)
                {
                    outcomes.insert(
                        id,
                        IndexerSearchOutcome {
                            indexer_id: id,
                            indexer_name: indexer.name().to_string(),
                            result: Ok(hit.releases.clone()),
                        },
                    );
                } else {
                    pending.push(indexer.clone());
                }
            }
        }

        let fresh = indexers::fan_out_search(&pending, query).await;
        let mut cached = self.indexers.lock().unwrap();
        let mut rows = if pending.is_empty() {
            0
        } else {
            cached.values().map(|q| q.releases.len()).sum::<usize>()
        };
        for (indexer, outcome) in pending.into_iter().zip(fresh) {
            let id = outcome.indexer_id;
            if let Ok(releases) = &outcome.result
                && cached.len() < MAX_QUERIES
                && rows + releases.len() <= MAX_ROWS
            {
                rows += releases.len();
                cached.insert(
                    (id, query.clone()),
                    CachedIndexerQuery {
                        indexer,
                        releases: releases.clone(),
                    },
                );
            }
            outcomes.insert(id, outcome);
        }
        // Preserve the fan-out's configured order when only some providers retry.
        indexers
            .iter()
            .filter_map(|indexer| outcomes.remove(&indexer.id()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::indexers::IndexerCaps;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TestIndexer {
        id: i64,
        requests: AtomicUsize,
        fail_first: bool,
    }

    #[async_trait::async_trait]
    impl Indexer for TestIndexer {
        fn id(&self) -> i64 {
            self.id
        }

        fn name(&self) -> &str {
            "Test indexer"
        }

        fn priority(&self) -> i32 {
            0
        }

        fn is_private_tracker(&self) -> bool {
            false
        }

        async fn caps(&self) -> Result<IndexerCaps, String> {
            unreachable!("batch lookups only use search")
        }

        async fn search(&self, _: &SearchQuery) -> Result<Vec<Release>, String> {
            let request = self.requests.fetch_add(1, Ordering::Relaxed);
            if request == 0 && self.fail_first {
                return Err("temporary outage".into());
            }
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn batch_lookup_reuses_empty_success_and_retries_only_the_failed_indexer() {
        let stable = Arc::new(TestIndexer {
            id: 1,
            requests: AtomicUsize::new(0),
            fail_first: false,
        });
        let transient = Arc::new(TestIndexer {
            id: 2,
            requests: AtomicUsize::new(0),
            fail_first: true,
        });
        let indexers: Vec<Arc<dyn Indexer>> = vec![stable.clone(), transient.clone()];
        let query = SearchQuery {
            q: "A series batch".into(),
            ..Default::default()
        };
        let lookups = ProviderResponses::default();
        let first = lookups.indexers(&indexers, &query).await;
        assert!(first[0].result.as_ref().is_ok_and(Vec::is_empty));
        assert!(first[1].result.is_err());

        for _ in 0..2 {
            let outcomes = lookups.indexers(&indexers, &query).await;
            assert_eq!(
                outcomes.iter().map(|r| r.indexer_id).collect::<Vec<_>>(),
                [1, 2]
            );
            assert!(
                outcomes
                    .iter()
                    .all(|r| r.result.as_ref().is_ok_and(Vec::is_empty))
            );
        }
        assert_eq!(stable.requests.load(Ordering::Relaxed), 1);
        assert_eq!(transient.requests.load(Ordering::Relaxed), 2);

        let replaced = Arc::new(TestIndexer {
            id: 1,
            requests: AtomicUsize::new(0),
            fail_first: false,
        });
        let updated: Vec<Arc<dyn Indexer>> = vec![replaced.clone()];
        lookups.indexers(&updated, &query).await;
        lookups
            .indexers(
                &updated,
                &SearchQuery {
                    categories: vec![5070],
                    ..query.clone()
                },
            )
            .await;
        assert_eq!(replaced.requests.load(Ordering::Relaxed), 2);

        ProviderResponses::default()
            .indexers(&indexers, &query)
            .await;
        assert_eq!(stable.requests.load(Ordering::Relaxed), 2);
        assert_eq!(transient.requests.load(Ordering::Relaxed), 3);
    }
}
