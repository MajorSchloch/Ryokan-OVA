use super::{
    Request,
    progress::{Progress, delay},
    read_regular,
};
use anyhow::{Result, ensure};
use std::{
    io::Write,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(super) fn previous(job: &Path, request: &Request) -> Result<Option<Progress>> {
    let path = job.join("progress.json");
    if !path.try_exists()? {
        return Ok(None);
    }
    let status: Progress = serde_json::from_slice(&read_regular(&path, 2 << 20)?)?;
    ensure!(
        status.valid(request, now()),
        "invalid transfer progress or selection"
    );
    Ok(Some(status))
}

pub(super) fn save(job: &Path, status: &Progress) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(job)?;
    tmp.write_all(&serde_json::to_vec(status)?)?;
    tmp.persist(job.join("progress.json"))?;
    Ok(())
}

pub(super) struct Turn {
    pub status: Progress,
    high_water: u64,
    last_change: u64,
}

impl Turn {
    pub fn new(request: &Request, previous: Option<Progress>, checked: u64) -> Self {
        // Rechecking existing pieces on restart is not new progress.
        let mut status = previous.unwrap_or_else(|| Progress {
            request: request.clone(),
            idle_turns: 0,
            sampled_at: 0,
            retry_at: None,
            checked: 0,
            partial: false,
        });
        status.partial |= checked != 0;
        status.checked = checked;
        status.retry_at = None;
        Self {
            status,
            high_water: checked,
            last_change: 0,
        }
    }

    // Use monotonic time for the running turn. Persist only wall-clock
    // deadlines so a restart cannot erase the backoff.
    pub fn sample(&mut self, elapsed: u64, now: u64, checked: u64, fetched: u64) -> bool {
        let p = &mut self.status;
        p.partial |= checked != 0 || fetched != 0;
        p.checked = checked;
        p.sampled_at = now;
        if checked > self.high_water {
            self.last_change = elapsed;
            self.high_water = checked;
            p.idle_turns = 0;
        }
        let idle = elapsed.saturating_sub(self.last_change) >= if p.partial { 300 } else { 180 };
        if idle || elapsed >= 3600 {
            p.idle_turns = if idle {
                p.idle_turns.saturating_add(1)
            } else {
                0
            };
            p.retry_at = Some(now.saturating_add(delay(p.idle_turns)));
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn request() -> Request {
        Request {
            info_hash: "a".repeat(40),
            files: vec![crate::SelectedFile {
                index: 7,
                name: "episode.mkv".into(),
                size: 10000,
            }],
        }
    }

    #[test]
    fn dry_turns_back_off_across_restarts_without_releasing_partial_data() {
        let dir = tempfile::tempdir().unwrap();
        let req = request();
        for (i, wait) in [300, 900, 3600, 3600].into_iter().enumerate() {
            let time = (i as u64 + 1) * 4000;
            let mut turn = Turn::new(&req, previous(dir.path(), &req).unwrap(), 0);
            assert!(!turn.sample(179, time - 1, 0, 0));
            assert!(turn.sample(180, time, 0, 0));
            assert_eq!(turn.status.retry_at, Some(time + wait));
            assert_eq!(turn.status.can_rotate(time), i >= 2);
            assert!(!turn.status.can_rotate(time + wait));
            save(dir.path(), &turn.status).unwrap();
        }
        let mut other = request();
        other.files[0].index += 1;
        assert!(previous(dir.path(), &other).is_err());
        let mut turn = Turn::new(&req, previous(dir.path(), &req).unwrap(), 0);
        assert!(!turn.sample(180, 20180, 0, 12));
        assert!(turn.sample(300, 20300, 0, 12));
        assert!(!turn.status.can_rotate(20300));
        let mut turn = Turn::new(&req, Some(turn.status), 100);
        assert!(turn.sample(300, 25000, 100, 0));
        assert!(!turn.status.can_rotate(25000));
        assert_eq!(turn.status.retry_at, Some(28600));
    }

    #[test]
    fn productive_transfer_continues_past_thirty_minutes_but_shares_the_queue() {
        let mut turn = Turn::new(&request(), None, 100);
        for minute in 1..60 {
            assert!(!turn.sample(minute * 60, minute * 60, 100 + minute, minute));
        }
        assert!(turn.sample(3600, 3600, 160, 60));
        assert_eq!(turn.status.retry_at, Some(3630));
        assert_eq!(turn.status.idle_turns, 0);
    }
}
