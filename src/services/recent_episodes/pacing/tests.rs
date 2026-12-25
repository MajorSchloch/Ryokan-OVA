use super::*;

const NOW: i64 = 1_800_000_000;

fn target(age_seconds: i64) -> Target {
    Target {
        series_id: 1,
        provider_id: 101,
        episode: 6,
        airing_at: NOW - age_seconds,
        folder_name: "Example".into(),
        title: "Example".into(),
    }
}

fn finished(detail: &CheckDetail, reason: &str) -> CheckHistory {
    CheckHistory {
        series_id: 1,
        episode: 6,
        occurred_at: String::new(),
        action: FINISHED.into(),
        reason: reason.into(),
        started_airing_at: None,
        finished_reason: Some(reason.into()),
        finished_detail: Some(serde_json::to_string(detail).unwrap()),
    }
}

#[test]
fn repeats_delay_after_the_first_hold_with_separate_recent_and_older_caps() {
    let reason = "Episode 6: no matching release found";
    for (age, expected) in [
        (120, &[0, 1800, 3600, 3600, 3600, 3600, 3600][..]),
        (
            FRESH_FOR + 1,
            &[0, 1800, 3600, 7200, 14400, 28800, 28800][..],
        ),
    ] {
        let target = target(age);
        let mut last = None;
        for delay in expected {
            let detail = check_detail(&target, "held", reason, last.as_ref(), NOW);
            assert_eq!(detail.retry_at, (*delay > 0).then(|| NOW + delay));
            last = Some(finished(&detail, reason));
        }
    }
}

#[test]
fn older_gaps_keep_their_delay_when_the_latest_search_gives_a_different_reason() {
    let reasons = [
        "Episode 6: no matching release found",
        "Episode 6: Could not verify the release identity from 2 candidate titles.",
        "Episode 6: Could not verify any ranked torrent source (5 checked). Source excluded by seeding policy. No eligible alternative found.",
    ];
    for age in [FRESH_FOR, NOW] {
        let target = target(age);
        let mut last = None;
        for (i, delay) in [0, 1800, 3600, 7200, 14400, 28800, 28800]
            .into_iter()
            .enumerate()
        {
            let reason = reasons[i % reasons.len()];
            let detail = check_detail(&target, "held", reason, last.as_ref(), NOW);
            assert_eq!(detail.retry_at, (delay != 0).then_some(NOW + delay));
            let history = finished(&detail, reason);
            assert_eq!(
                history.visible_reason(target.airing_at),
                if i % 3 == 2 {
                    "The seeding policy blocked all 5 listings checked in the latest search."
                } else {
                    reason
                }
            );
            last = Some(history);
        }
        for (outcome, reason) in [
            ("error", "Provider unavailable"),
            ("held", RETRY_DISABLED),
            (
                "held",
                "Episode 6: Library files could not be checked completely",
            ),
            ("held", "Episode 6: Release identity or folder changed"),
            (
                "held",
                "Episode 6: Compare the files in Review before retrying this episode",
            ),
            (
                "held",
                "Episode 6: Episode identity, airing, or monitoring changed",
            ),
            (
                "held",
                "Episode 6: A download, import, or file selection is already pending",
            ),
            ("queued", "Awaiting import"),
        ] {
            let reset = check_detail(&target, outcome, reason, last.as_ref(), NOW);
            assert_eq!(reset.retry_at, None);
            let again = check_detail(
                &target,
                "held",
                reasons[0],
                Some(&finished(&reset, reason)),
                NOW,
            );
            assert_eq!(again.hold_streak, 1);
        }
        let mut changed = target;
        changed.airing_at += 1;
        assert_eq!(
            check_detail(&changed, "held", reasons[0], last.as_ref(), NOW).retry_at,
            None
        );
    }
}

#[test]
fn updated_title_hold_feedback_preserves_samples_and_retry_timing() {
    let mut target = target(120);
    let earlier = concat!(
        "Episode 6: 2 release(s) looked close but none named the series exactly, for example ",
        "\"Example: The Sequel\", \"Example OVA\". Add an alternate title on the series page ",
        "if one of them is right.; Extra search note"
    );
    let newer = concat!(
        "Episode 6: Could not verify the release identity from 1 candidate title. ",
        "Review \"Example Special\" in Interactive Search."
    );
    let first = finished(&check_detail(&target, "held", earlier, None, NOW), earlier);
    let old = finished(
        &check_detail(&target, "held", earlier, Some(&first), NOW),
        earlier,
    );
    let revised = concat!(
        "Episode 6: Could not verify the release identity from 2 candidate titles. ",
        "Review \"Example: The Sequel\", \"Example OVA\" in Interactive Search.; Extra search note"
    );
    assert_eq!(old.visible_reason(target.airing_at), revised);
    assert!(old.description().ends_with(revised));
    assert_eq!(old.retry_at(target.airing_at), Some(NOW + SHORT_DELAY));
    let repeat = check_detail(&target, "held", newer, Some(&old), NOW);
    assert_eq!(repeat.retry_at, Some(NOW + FRESH_DELAY_CAP));
    let previous = finished(&repeat, newer);
    assert_eq!(previous.visible_reason(target.airing_at), newer);
    assert_eq!(
        check_detail(&target, "held", "Needs review", Some(&previous), NOW).hold_streak,
        1
    );
    assert_eq!(
        check_detail(&target, "queued", "Queued", Some(&previous), NOW).hold_streak,
        0
    );
    target.airing_at += 30;
    assert_eq!(previous.retry_at(target.airing_at), None);
    assert!(old.visible_reason(target.airing_at).is_empty());
    assert_eq!(
        check_detail(&target, "held", newer, Some(&previous), NOW).hold_streak,
        1
    );
}

#[test]
fn source_identity_refusal_backs_off_without_treating_connectivity_errors_as_holds() {
    let target = target(120);
    let identity = finished(
        &check_detail(&target, "error", IDENTITY_UNAVAILABLE, None, NOW),
        IDENTITY_UNAVAILABLE,
    );
    assert_eq!(
        check_detail(&target, "error", IDENTITY_UNAVAILABLE, Some(&identity), NOW).retry_at,
        Some(NOW + SHORT_DELAY)
    );
    let reason = "Download client is currently unreachable";
    let previous = finished(&check_detail(&target, "error", reason, None, NOW), reason);
    assert_eq!(
        check_detail(&target, "error", reason, Some(&previous), NOW).retry_at,
        None
    );
}

#[test]
fn labelled_transient_holds_do_not_delay_a_fresh_check() {
    let target = target(120);
    for reason in [
        "Episode 6: Episode identity, airing, or monitoring changed",
        "Single: A download, import, or file selection is already pending",
    ] {
        let previous = finished(&check_detail(&target, "held", reason, None, NOW), reason);
        assert_eq!(
            check_detail(&target, "held", reason, Some(&previous), NOW).retry_at,
            None
        );
    }
}
