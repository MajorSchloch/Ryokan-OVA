//! A failed job's InterDir is not a completed download path. Bind the raw
//! shared directory to native history and leave the NZBGet job untouched.
use super::{BTreeSet, Job, NzbgetClient, Path, json, valid_directory_path};
use crate::services::download_client::cleanup_inventory;
use serde::{Deserialize, Serialize};

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedIntermediate {
    pub nzb_id: i64,
    pub name: String,
    pub category: String,
    pub job_key: String,
    pub dest_dir: String,
    pub status: String,
    pub history_time: i64,
    pub file_count: u32,
    pub file_size_mb: u64,
    pub failed_articles: u64,
    pub remaining_file_count: u32,
    pub par_status: String,
}

// The config response can contain credentials. Read only the directory
// settings, and never include the response or deserialization errors in logs.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Setting {
    name: String,
    value: String,
}

fn verify_root(settings: &[Setting], root: &Path) -> Result<(), String> {
    let value = |name: &str| {
        let mut matches = settings
            .iter()
            .filter(|s| s.name.eq_ignore_ascii_case(name));
        let value = &matches.next()?.value;
        matches.next().is_none().then_some(Path::new(value))
    };
    let dir = |name: &str| {
        let raw = value(name)?;
        let path = if let Ok(rest) = raw.strip_prefix("${MainDir}") {
            value("MainDir")?.join(rest)
        } else {
            raw.to_owned()
        };
        valid_directory_path(&path).then_some(path)
    };
    if root.parent().is_none()
        || dir("InterDir").as_deref() != Some(root)
        || !dir("DestDir").is_some_and(|dest| !dest.starts_with(root) && !root.starts_with(&dest))
    {
        return Err("The shared root must match NZBGet's separate intermediate directory".into());
    }
    Ok(())
}

// Keep these requirements local to cleanup. Older versions can still
// download and import jobs even when they cannot supply a full receipt.
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct History {
    #[serde(flatten)]
    job: Job,
    history_time: i64,
    file_count: u32,
    #[serde(rename = "FileSizeMB")]
    file_size_mb: u64,
    failed_articles: u64,
    remaining_file_count: u32,
    health: Option<i32>,
    critical_health: i32,
    mark_status: String,
    move_status: String,
    script_status: String,
    url_status: String,
    dupe_status: Option<String>,
}

impl History {
    fn terminal(&self) -> bool {
        let job = &self.job;
        if job.kind != "NZB"
            || job.id <= 0
            || self.history_time <= 0
            || self.file_count == 0
            || self.file_size_mb == 0
            || self.remaining_file_count > self.file_count
            || job.final_dir.as_deref() != Some("")
            || self.failed_articles == 0
            || !matches!(self.dupe_status.as_deref(), None | Some("NONE"))
            || self.mark_status != "NONE"
            || self.move_status != "NONE"
            || self.script_status != "NONE"
            || self.url_status != "SUCCESS"
            || job.unpack_status != "NONE"
        {
            return false;
        }
        match (
            job.status.as_str(),
            job.delete_status.as_str(),
            job.par_status.as_str(),
        ) {
            ("FAILURE/HEALTH", "HEALTH", "NONE" | "FAILURE") => self
                .health
                .is_some_and(|health| (0..self.critical_health).contains(&health)),
            ("FAILURE/PAR", "NONE", "FAILURE") => true,
            _ => false,
        }
    }

    fn exact_child(&self, root: &Path) -> bool {
        let job = &self.job;
        let Some(dir) = job.job_dir(&job.dest_dir) else {
            return false;
        };
        // The numeric suffix belongs to the directory name. It is not
        // evidence of an NZBID, and can differ from the actual history ID.
        dir.file_name().is_some_and(|leaf| {
            root.join(leaf).as_os_str() == dir.as_os_str()
                && leaf.to_str() != Some(&job.name)
                && !job.name.starts_with('.')
        })
    }

    fn receipt(&self) -> FailedIntermediate {
        let job = &self.job;
        FailedIntermediate {
            nzb_id: job.id,
            name: job.name.clone(),
            category: job.category.clone(),
            job_key: job.dupe_key.clone(),
            dest_dir: job.dest_dir.clone(),
            status: job.status.clone(),
            history_time: self.history_time,
            file_count: self.file_count,
            file_size_mb: self.file_size_mb,
            failed_articles: self.failed_articles,
            remaining_file_count: self.remaining_file_count,
            par_status: job.par_status.clone(),
        }
    }
}

impl NzbgetClient {
    pub(super) async fn verify_intermediate(
        &self,
        key: &str,
        root: &Path,
    ) -> Result<FailedIntermediate, String> {
        if !self.owns_key(key) {
            return Err("This job does not belong to this Ryokan client".into());
        }
        verify_root(
            &self
                .rpc::<Vec<Setting>>("config", json!([]))
                .await
                .map_err(|_| "Cannot verify NZBGet's intermediate directory")?,
            root,
        )?;
        // Read the queue last so a job returned to the queue from history
        // during the check cannot masquerade as a terminal failure.
        let history = self
            .rpc::<Vec<History>>("history", json!([true]))
            .await
            .map_err(|_| "NZBGet history is unavailable")?;
        let queue = self
            .rpc::<Vec<Job>>("listgroups", json!([0]))
            .await
            .map_err(|_| "NZBGet queue is unavailable")?;
        let (index, owner) = history
            .iter()
            .enumerate()
            .find(|(_, h)| h.job.dupe_key == key)
            .filter(|(_, h)| h.job.category == self.category && h.terminal() && h.exact_child(root))
            .ok_or(
                "NZBGet did not confirm a terminal failure in the shared intermediate directory",
            )?;
        let mut roots = BTreeSet::new();
        let mut visible_dirs = BTreeSet::new();
        // Ryokan gives a later attempt the same URL digest with a new
        // random suffix. Check both kinds of retry, across all categories.
        let release = &key[..key.len() - 32];
        let others = history
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != index)
            .map(|(_, h)| (&h.job, true))
            .chain(queue.iter().map(|j| (j, false)));
        for (job, past) in others {
            if job.id == owner.job.id
                || job
                    .dupe_key
                    .get(..release.len())
                    .is_some_and(|s| s.eq_ignore_ascii_case(release))
                || job.name.eq_ignore_ascii_case(&owner.job.name)
            {
                return Err("Another NZBGet job may retry or share this intermediate".into());
            }
            job.add_inventory(past, &self.local_path, &mut roots, &mut visible_dirs)?;
        }
        cleanup_inventory::ensure_disjoint(&owner.job.dest_dir, roots, visible_dirs).await?;
        Ok(owner.receipt())
    }
}
