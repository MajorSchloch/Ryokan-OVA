//! Current policy is independent of the historical reason for recycling.
use crate::handlers::edition_review::FileFacts;
use crate::services::{
    language_preferences,
    media_info::MediaInfo,
    media_requirements::{self, Policy},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Check {
    Target,
    Minimum,
    Fails,
    Unknown,
    Off,
}

pub(super) struct Assessment {
    pub check: Check,
    pub detail: String,
}

impl Assessment {
    pub fn label(&self) -> &'static str {
        match self.check {
            Check::Target => "Target met",
            Check::Minimum => "Minimum met",
            Check::Fails => "Minimum not met",
            Check::Unknown => "Unverified",
            Check::Off => "Quality checks off",
        }
    }

    pub fn new(policy: Option<&Policy>, info: Option<&MediaInfo>) -> Self {
        let unknown = |detail: &str| Self {
            check: Check::Unknown,
            detail: detail.into(),
        };
        let Some(info) = info else {
            return unknown("File details unavailable.");
        };
        let Some(p) = policy else {
            return unknown("Release settings unavailable.");
        };
        let status = p.status(info);
        let audio = || {
            language_preferences::summary(
                &p.required_audio_languages.join(","),
                &p.audio_language_match,
                "No audio requirement",
            )
        };
        let subs = || {
            language_preferences::summary(
                &p.required_languages.join(","),
                &p.language_match,
                "No subtitle requirement",
            )
        };
        let mut reasons = vec![];
        if !status.audio_languages_satisfied {
            reasons.push(format!("Could not verify {} dialogue.", audio()));
        }
        if !status.selectable_subtitles_satisfied
            && (!p.enabled || p.minimum_subtitle_check || p.target_subtitle_check)
        {
            reasons.push(format!("Could not verify selectable {} subtitles.", subs()));
        }
        // Advanced mode still enforces the configured dialogue and subtitle languages.
        if !p.enabled {
            return if reasons.is_empty() {
                Self {
                    check: Check::Off,
                    detail: "Resolution checks are disabled.".into(),
                }
            } else {
                Self {
                    check: if p.minimum_failure_is_content_rejection(info) {
                        Check::Fails
                    } else {
                        Check::Unknown
                    },
                    detail: reasons.join(" "),
                }
            };
        }
        if status.target_met {
            return Self {
                check: Check::Target,
                detail: format!("{} · Meets the current target.", status.resolution),
            };
        }
        if !status.target_audio_languages_satisfied {
            let target =
                language_preferences::summary(&p.target_audio_languages.join(","), "all", "");
            reasons.push(format!("Target also requires {target} audio."));
        }
        let video = p.observe(info).resolution;
        if video == crate::services::source::Resolution::Unknown {
            reasons.push("Could not verify the video resolution.".into());
        } else if video.rank() < p.minimum_resolution.rank() {
            reasons.push(format!("Below the {} minimum.", status.minimum_resolution));
        } else if video.rank() < p.target_resolution.rank() {
            reasons.push(format!("Below the {} target.", status.target_resolution));
        }
        if reasons.is_empty() {
            return unknown("Check the configured media requirements.");
        }
        let check = if status.minimum_met {
            Check::Minimum
        } else if p.minimum_failure_is_content_rejection(info) {
            Check::Fails
        } else {
            Check::Unknown
        };
        Self {
            check,
            detail: reasons.join(" "),
        }
    }
}

pub(super) fn requirements(p: &Policy) -> String {
    let audio = if p.required_audio_languages.is_empty() {
        "No audio requirement".to_string()
    } else {
        format!(
            "{} audio",
            language_preferences::summary(
                &p.required_audio_languages.join(","),
                &p.audio_language_match,
                ""
            )
        )
    };
    let subs = if p.required_languages.is_empty() {
        "No subtitle requirement".to_string()
    } else if !p.enabled || p.minimum_subtitle_check || p.target_subtitle_check {
        let mode = if !p.enabled || p.minimum_subtitle_check {
            ""
        } else {
            " at target"
        };
        format!(
            "Selectable {} subtitles{mode}",
            language_preferences::summary(&p.required_languages.join(","), &p.language_match, "")
        )
    } else {
        "Subtitle checks off".to_string()
    };
    if !p.enabled {
        return format!("Resolution checks off · {audio} · {subs}");
    }
    let mut rules = format!(
        "{} minimum · {} target · {audio} · {subs}",
        p.minimum_resolution.as_str(),
        p.target_resolution.as_str()
    );
    if !p.target_audio_languages.is_empty() {
        rules.push_str(&format!(
            " · {} audio at target",
            language_preferences::summary(&p.target_audio_languages.join(","), "all", "")
        ));
    }
    rules
}

pub(super) fn guidance(
    old: Option<&MediaInfo>,
    current: Option<&MediaInfo>,
    policy: Option<&Policy>,
) -> String {
    let Some(new) = current else {
        return "Keep the recycled copy until you locate or verify a replacement. It may be your only copy.".into();
    };
    let Some(previous) = old else {
        return "Check the recycled file before deleting it. Its contents could not be verified."
            .into();
    };
    let Some(policy) = policy else {
        return "Current requirements are unavailable. Keep both copies until you can compare them."
            .into();
    };
    let a = policy.observe(previous);
    let b = policy.observe(new);
    if media_requirements::edition_conflict(&a, &b).is_some()
        || media_requirements::edition_conflict(&b, &a).is_some()
    {
        return "These may be different cuts. One is substantially shorter. Check the episode content before giving up either version.".into();
    }
    let current_check = Assessment::new(Some(policy), Some(new)).check;
    match current_check {
        Check::Fails | Check::Unknown => {
            return "Keep the recycled copy until the library file passes your minimum checks."
                .into();
        }
        Check::Off => {
            return "Quality checks are disabled. Compare both editions before deciding.".into();
        }
        _ => {}
    }
    let mut differences = Vec::new();
    for (kind, old, current) in [
        (
            "audio",
            FileFacts::dialogue(previous),
            FileFacts::dialogue(new),
        ),
        (
            "subtitles",
            FileFacts::selectable(previous),
            FileFacts::selectable(new),
        ),
    ] {
        let extra = old.difference(&current).copied().collect::<Vec<_>>();
        if !extra.is_empty() {
            differences.push(format!("{} {kind}", extra.join(", ")));
        }
    }
    if !differences.is_empty() {
        return format!(
            "Only the recycled copy lists {}. Keep it if you want those tracks, even though the library copy meets your minimum.",
            differences.join(" and ")
        );
    }
    if current_check == Check::Minimum
        && Assessment::new(Some(policy), Some(previous)).check == Check::Target
    {
        return "The recycled copy meets your target. The library copy only meets your minimum. Compare both before deciding.".into();
    }
    "The library copy meets your minimum. These checks cannot prove the two edits are identical. Keep the recycled copy if you might want to undo the change.".into()
}
