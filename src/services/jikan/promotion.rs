//! Optional format evidence for Discover. Never put this partial lookup in
//! the detail cache or use it for release identity, acquisition or numbering.
use super::{FullAnime, FullResponse, HTTP_CLIENT, full_url, get_text, jikan_cooldown_remaining};
use crate::services::{anilist, shutdown};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio::time::timeout;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Commercial,
    Preview,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Pair {
    pub short: i64,
    pub parent: i64,
}

impl Pair {
    fn verify(self, anime: &FullAnime) -> Option<Kind> {
        if anime.mal_id != self.short || anime.episodes != Some(1) {
            return None;
        }
        let kind = match anime.anime_type.as_deref()? {
            "CM" => Kind::Commercial,
            "PV" => Kind::Preview,
            _ => return None,
        };
        let mut matched = false;
        for group in anime.relations.as_ref()? {
            for rel in &group.entry {
                if rel.media_type.eq_ignore_ascii_case("anime") {
                    if rel.mal_id != self.parent || group.relation != "Other" {
                        return None;
                    }
                    matched = true;
                }
            }
        }
        matched.then_some(kind)
    }
}

struct Cached {
    expires: Instant,
    kind: Option<Kind>,
}

static RESULTS: LazyLock<Mutex<HashMap<Pair, Cached>>> = LazyLock::new(Default::default);
static LOOKUP: Semaphore = Semaphore::const_new(1);

/// One exact request at most, with no related-title expansion or retries.
/// Selection pages only read the cache. A slow response can benefit the
/// next visit without delaying the rest of the franchise page.
pub(crate) async fn lookup(pair: Pair, fetch: bool) -> (Option<Kind>, bool) {
    {
        let mut cache = RESULTS.lock().unwrap();
        cache.retain(|_, entry| entry.expires > Instant::now());
        if let Some(result) = cache.get(&pair) {
            return (result.kind, false);
        }
        if !fetch
            || cache.len() >= 256
            || jikan_cooldown_remaining().is_some()
            || anilist::anilist_cooldown_active()
        {
            return (None, false);
        }
    }
    let Ok(permit) = LOOKUP.try_acquire() else {
        return (None, false);
    };
    let task = shutdown::spawn(async move {
        let _permit = permit;
        let result = timeout(Duration::from_secs(4), async {
            let body = get_text(&HTTP_CLIENT, &full_url(pair.short), 0)
                .await
                .ok()?;
            let reply: FullResponse = serde_json::from_str(&body).ok()?;
            pair.verify(&reply.data)
        })
        .await
        .ok()
        .flatten();
        let ttl = if result.is_some() { 3600 } else { 300 };
        RESULTS.lock().unwrap().insert(
            pair,
            Cached {
                expires: Instant::now() + Duration::from_secs(ttl),
                kind: result,
            },
        );
        result
    });
    match timeout(Duration::from_millis(300), task).await {
        Ok(done) => (done.ok().flatten(), false),
        Err(_) => (None, true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn promotion_needs_exact_identity_kind_count_and_uncontested_parent() {
        let pair = Pair {
            short: 1,
            parent: 2,
        };
        let reply = json!({
            "mal_id": 1, "type":"PV", "episodes":1,
            "relations":[{"relation":"Other","entry":[
                {"type":"manga","name":"Source","mal_id":3},
                {"type":"anime","name":"Parent","mal_id":2}
            ]}]
        });
        let check = |data| pair.verify(&serde_json::from_value(data).unwrap());
        assert_eq!(check(reply.clone()), Some(Kind::Preview));
        for (field, value) in [
            ("/mal_id", json!(5)),
            ("/type", json!("Special")),
            ("/episodes", json!(null)),
            ("/episodes", json!(2)),
            ("/relations/0/relation", json!("Sequel")),
            ("/relations/0/entry/1/mal_id", json!(4)),
            ("/relations/0/entry/1/type", json!("manga")),
            ("/relations/0/entry/0/type", json!("anime")),
        ] {
            let mut changed = reply.clone();
            *changed.pointer_mut(field).unwrap() = value;
            assert_eq!(check(changed), None, "{field}");
        }
    }
}
