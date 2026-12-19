//! Memoize only the pure embedded-stream parse for library pages. Every
//! request still reads the SQLite row, checks the video before and after,
//! reads live subtitles, and evaluates the current release policy.

use super::{FileIdentity, MediaInfo, parse_probe_json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, LazyLock, Mutex},
};

// Bound both the number of entries and their estimated memory. Charge the
// entire input (including discarded tags) plus space for owned stream fields.
// Neither the original JSON nor any external subtitle is retained.
const ENTRY_LIMIT: usize = 4096;
const BUDGET: usize = 96 << 20;
const MAX_INPUT: usize = 128 << 10;

type Key = [u8; 32];
static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Mutex::default);

#[derive(Default)]
struct Cache {
    entries: HashMap<Key, Arc<MediaInfo>>,
    oldest: VecDeque<(Key, usize)>,
    charged: usize,
}

impl Cache {
    fn insert(&mut self, key: Key, info: &MediaInfo, input_len: usize) {
        let streams = info.video.len() + info.audio.len() + info.subtitles.len();
        let cost = input_len + 1024 + streams * 512;
        if cost > BUDGET || self.entries.contains_key(&key) {
            return;
        }
        while self.entries.len() >= ENTRY_LIMIT || self.charged + cost > BUDGET {
            let Some((old, charge)) = self.oldest.pop_front() else {
                return;
            };
            self.entries.remove(&old);
            self.charged -= charge;
        }
        self.charged += cost;
        self.oldest.push_back((key, cost));
        self.entries.insert(key, Arc::new(info.clone()));
    }
}

pub(super) fn parse(json: &str, identity: &FileIdentity) -> Option<MediaInfo> {
    if json.len() > MAX_INPUT {
        return parse_probe_json(json, identity.clone(), true).ok();
    }
    // A re-probe can update the JSON without changing the video identity.
    let key: Key = Sha256::new()
        .chain_update(identity.cache_key())
        .chain_update([0])
        .chain_update(json)
        .finalize()
        .into();
    let cached = CACHE.lock().ok().and_then(|c| c.entries.get(&key).cloned());
    if let Some(cached) = cached {
        let mut info = (*cached).clone();
        info.inspected_at = chrono::Utc::now().to_rfc3339();
        return Some(info);
    }
    let info = parse_probe_json(json, identity.clone(), true).ok()?;
    if let Ok(mut cache) = CACHE.lock() {
        cache.insert(key, &info, json.len());
    }
    Some(info)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eviction_accounts_for_duplicate_fills_and_large_inputs() {
        let mut cache = Cache::default();
        let id = FileIdentity {
            size: 12,
            mtime_ns: "0".into(),
            device: None,
            inode: None,
        };
        let info = parse_probe_json(r#"{"streams":[{"codec_type":"video"}]}"#, id, true).unwrap();
        cache.insert([1; 32], &info, 10);
        let cost = cache.charged;
        cache.insert([1; 32], &info, 10);
        assert_eq!(cache.charged, cost);
        assert_eq!(cache.oldest.len(), 1);
        cache.insert([2; 32], &info, BUDGET);
        assert_eq!(cache.charged, cost);
        cache.insert([3; 32], &info, BUDGET - cost);
        assert!(cache.entries.contains_key(&[3; 32]));
        assert!(!cache.entries.contains_key(&[1; 32]));
        assert_eq!(cache.oldest.len(), 1);
        assert!(cache.charged <= BUDGET);
    }
}
