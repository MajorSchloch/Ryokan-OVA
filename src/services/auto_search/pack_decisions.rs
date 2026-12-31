//! One bounded, descriptive summary per upgrade search. These records are
//! never inputs to matching, ownership, scheduling or import decisions.
use std::{collections::BTreeMap, sync::Mutex};

use super::{BatchLookups, SearchResult, listing_key};
use crate::models::{
    library_activity::{self, Event},
    series::Series,
};
use crate::services::source::{Resolution, UpgradeRejection};
use crate::services::upgrade::outcomes::import_reason;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub(crate) const ACTION: &str = "Upgrade packs checked";
const LIMIT: usize = 128;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Reason {
    Availability,
    Previous,
    Blocked,
    Minimum,
    NoGain,
    BelowTarget,
    QualityUnknown,
    Policy,
    Score,
    Identity,
    OtherRelease,
    Numbering,
    FileTitle,
    FileNumber,
    Incomplete,
    Overlap,
    Competing,
    MissingIdentity,
    Changed,
    Budget,
    Unavailable,
    Ownership,
    Coverage,
    PrivateProof,
    Waiting,
    Inspection,
    Recheck,
    FileQuality,
    UnsafePath,
    Selected,
    Queued,
    Measuring,
}

impl Reason {
    pub fn message(self) -> &'static str {
        match self {
            Self::Availability => {
                "Availability or seeder count failed the automatic download rule."
            }
            Self::Previous => "Already tried for this release or used by an installed episode.",
            Self::Blocked => "On the blocklist for this source or release.",
            Self::Minimum => "The listing falls below the minimum resolution.",
            Self::NoGain => "Would not improve the installed file under the current requirements.",
            Self::BelowTarget => "The listing falls below the required upgrade target.",
            Self::QualityUnknown => "Resolution unknown. This search cannot test it privately.",
            Self::Policy => "Protected episode or release policy prevents replacement.",
            Self::Score => "Below the custom format score threshold.",
            Self::Identity => "Could not confirm the title, season or release date.",
            Self::OtherRelease => "Source evidence points to another release.",
            Self::FileTitle => "A video filename could not be matched to the full release title.",
            Self::FileNumber => {
                "A video filename does not give a clear episode number for this release."
            }
            Self::Incomplete => "The file list does not cover every episode in this release.",
            Self::Overlap => "Multiple files map to the same episode.",
            Self::Competing => "More than one release or numbering scheme fits the files.",
            Self::MissingIdentity => "No cached release matches the titles in the file list.",
            Self::Numbering => "Could not prove a unique episode mapping from the file list.",
            Self::Changed => "Saved source evidence changed. A new match is required.",
            Self::Budget => "Deferred to a later scan. This scan reached its file list limit.",
            Self::Unavailable => "Could not retrieve or verify the source file list.",
            Self::Ownership => "Existing download ownership or file selection is protected.",
            Self::Coverage => "The pack does not cover the exact episodes being retried.",
            Self::PrivateProof => {
                "Missing the exact automatic mapping required for receive-only reuse."
            }
            Self::Waiting => "Deferred. Another pack or inspection window took priority.",
            Self::Inspection => {
                "The client state, torrent metadata or file selection could not be verified."
            }
            Self::Recheck => "Final settings, ownership or worker checks did not confirm dispatch.",
            Self::FileQuality => {
                "A selected filename indicates lower quality or an incompatible disc source."
            }
            Self::UnsafePath => {
                "The receiver cannot safely use a folder or filename in this pack. Skipped before transfer."
            }
            Self::Selected => "Selected for final dispatch checks. See the upgrade result.",
            Self::Queued => {
                "Queued for receive-only verification. Import checks are still required."
            }
            Self::Measuring => {
                "No resolution label. Queued to measure each selected video before import."
            }
        }
    }

    pub fn mapping(error: &str) -> Self {
        if error.contains("budget reached") {
            Self::Budget
        } else if error.contains("changed") {
            Self::Changed
        } else if error.contains("source has no cached canonical identity") {
            Self::MissingIdentity
        } else if error.contains("multiple valid source roots")
            || error.contains("relative/reset numbering also fits")
        {
            Self::Competing
        } else if error.contains("overlap a canonical episode") {
            Self::Overlap
        } else if error.contains("no strict title/episode boundary")
            || error.contains("file has no identifiable episode number")
            || error.contains("conflicting episode evidence")
        {
            Self::FileNumber
        } else if error.contains("does not name the full canonical source root")
            || error.contains("full source title does not match the canonical root identity")
        {
            Self::FileTitle
        } else if error.contains("another Part/Cour source")
            || error.contains("another release")
            || error.contains("another entry")
            || error.contains("another source season")
            || error.contains("different entry")
        {
            Self::OtherRelease
        } else if error.contains("canonical identity") || error.contains("premiere") {
            Self::Identity
        } else if error.contains("unavailable") || error.contains("failed to fetch") {
            Self::Unavailable
        } else {
            Self::Numbering
        }
    }

    pub fn policy(reason: UpgradeRejection, resolution: Resolution) -> Self {
        match reason {
            UpgradeRejection::RequirementsMinimum if resolution == Resolution::Unknown => {
                Self::QualityUnknown
            }
            UpgradeRejection::RequirementsMinimum => Self::Minimum,
            UpgradeRejection::RequirementsNoImprovement
            | UpgradeRejection::RequirementsTargetMet
            | UpgradeRejection::RequirementsDowngrade => Self::NoGain,
            _ => Self::Policy,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Decision {
    id: u32,
    group: String,
    height: u16,
    mib: i64,
    reason: Reason,
    #[serde(skip_serializing_if = "Option::is_none")]
    prior: Option<(i32, String)>,
}

fn safe_group(s: &str) -> bool {
    (1..=28).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-' | b'_'))
}

impl Decision {
    pub fn explanation(&self) -> String {
        if self.reason == Reason::Previous
            && let Some((ep, code)) = &self.prior
            && let Some(reason) = import_reason(code)
        {
            return format!("E{ep:02} · {reason}");
        }
        self.reason.message().into()
    }

    pub fn label(&self) -> String {
        let group = if safe_group(&self.group) {
            &self.group
        } else {
            "Pack"
        };
        let resolution = Resolution::from_str(&self.height.to_string());
        let quality = if resolution == Resolution::Unknown {
            "Unlabelled"
        } else {
            resolution.as_str()
        };
        let size = if self.mib > 0 {
            format!(" · {:.1} GiB", self.mib as f64 / 1024.)
        } else {
            String::new()
        };
        format!("{group} · {quality}{size} · #{:08x}", self.id)
    }
}

#[derive(Default)]
pub(super) struct Audit(Mutex<BTreeMap<String, Decision>>);

impl BatchLookups {
    pub(crate) fn note(&self, row: &SearchResult, reason: Reason) {
        let Some(audit) = &self.audit else { return };
        let key = listing_key(row).to_ascii_lowercase();
        let mut rows = audit.0.lock().unwrap();
        if let Some(record) = rows.get_mut(&key) {
            // A promotion may supply a plain mapping even though exact proof
            // was deferred or failed. Retain the actual cause for this retry.
            if self.retry.is_some()
                && matches!(reason, Reason::Waiting | Reason::PrivateProof)
                && matches!(
                    record.reason,
                    Reason::Budget
                        | Reason::FileTitle
                        | Reason::FileNumber
                        | Reason::Incomplete
                        | Reason::Overlap
                        | Reason::Competing
                        | Reason::MissingIdentity
                        | Reason::OtherRelease
                        | Reason::Changed
                        | Reason::Unavailable
                )
            {
                return;
            }
            // A repeated alias or a later slot must not turn a selected
            // source into a rejection. Other phases refine earlier holds.
            if !matches!(
                record.reason,
                Reason::Selected | Reason::Queued | Reason::Measuring
            ) {
                record.reason = reason;
            }
            return;
        }
        let id = u32::from_be_bytes(Sha256::digest(key.as_bytes())[..4].try_into().unwrap());
        rows.insert(
            key,
            Decision {
                id,
                group: if safe_group(&row.group) {
                    row.group.clone()
                } else {
                    String::new()
                },
                height: row
                    .resolution
                    .trim_end_matches('p')
                    .parse()
                    .unwrap_or_default(),
                mib: row.size_bytes / 1_048_576,
                reason,
                prior: None,
            },
        );
    }

    // Snapshot the deciding episode before the next dispatch replaces its outcome.
    // Only attach a known rejection to the exact previous source in this search.
    pub(crate) async fn explain_previous(
        &self,
        db: &sqlx::SqlitePool,
        grab: &crate::models::grabbed_torrents::GrabbedTorrent,
        provider: i64,
        hash: &str,
    ) {
        let Some(audit) = &self.audit else { return };
        let row: Result<Option<(i32, String)>, _> = sqlx::query_as(
            "SELECT episode,import_rejection FROM episode_upgrade_outcomes
             WHERE series_id=? AND provider_id=? AND grab_id=? AND grabbed_at=?
             AND import_rejection IS NOT NULL AND episode IN (SELECT value FROM json_each(?))
             ORDER BY episode LIMIT 1",
        )
        .bind(grab.series_id)
        .bind(provider)
        .bind(grab.id)
        .bind(&grab.grabbed_at)
        .bind(serde_json::json!(grab.episode_numbers).to_string())
        .fetch_optional(db)
        .await;
        if let Ok(Some((ep, code))) = row
            && import_reason(&code).is_some()
            && let Some(pack) = audit.0.lock().unwrap().get_mut(&hash.to_ascii_lowercase())
            && pack.reason == Reason::Previous
        {
            if code == "unsafe_path" {
                pack.reason = Reason::UnsafePath;
            } else {
                pack.prior = Some((ep, code));
            }
        }
    }

    pub(crate) async fn save_checks(
        &self,
        db: &sqlx::SqlitePool,
        series: &Series,
        episodes: &[i32],
    ) {
        let Some(audit) = &self.audit else { return };
        let mut packs: Vec<_> = std::mem::take(&mut *audit.0.lock().unwrap())
            .into_values()
            .collect();
        if packs.is_empty() {
            return;
        }
        packs.sort_by_key(|r| {
            (
                match r.reason {
                    Reason::Selected | Reason::Queued | Reason::Measuring => 0,
                    Reason::Inspection
                    | Reason::Recheck
                    | Reason::FileQuality
                    | Reason::Coverage
                    | Reason::PrivateProof => 1,
                    Reason::Budget | Reason::Identity => 3,
                    _ => 2,
                },
                r.id,
            )
        });
        let omitted = packs.len().saturating_sub(LIMIT);
        packs.truncate(LIMIT);
        let mut event = Event::new(
            format!("upgrade:packs:{}:{}", series.id, rand::random::<u64>()),
            ACTION,
            Some(series.id),
            &series.title,
            "Checked upgrade packs. Open acquisition history in Wanted for individual decisions.",
        );
        event.provider_id = Some(series.anilist_id);
        event.detail =
            serde_json::json!({"episodes": episodes, "packs": packs, "omitted": omitted})
                .to_string();
        library_activity::append(db, event).await;
    }
}
