//! Advisory scheduler state. Only result.json and the independent importer
//! checks can establish completion. Never use preallocated file lengths.
use super::Request;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Progress {
    pub request: Request,
    pub checked: u64,
    pub sampled_at: u64,
    pub idle_turns: u32,
    pub retry_at: Option<u64>,
    pub partial: bool,
}

impl Progress {
    pub fn valid(&self, request: &Request, now: u64) -> bool {
        &self.request == request
            && self.sampled_at <= now
            && request
                .files
                .iter()
                .try_fold(0u64, |n, f| n.checked_add(f.size))
                .is_some_and(|n| n > 0 && self.checked <= n)
            && (self.checked == 0 || self.partial)
            && self
                .retry_at
                .is_none_or(|t| t == self.sampled_at.saturating_add(delay(self.idle_turns)))
    }

    pub fn can_rotate(&self, now: u64) -> bool {
        !self.partial
            && self.checked == 0
            && self.idle_turns >= 3
            && self.retry_at.is_some_and(|retry| retry > now)
    }
}

pub(crate) fn delay(idle_turns: u32) -> u64 {
    match idle_turns {
        0 => 30, // a productive job yielding to other work
        1 => 300,
        2 => 900,
        _ => 3600,
    }
}
