//! The pure decision: when one region's or many regions' results open or
//! close an incident, and when an open one escalates.

use chrono::TimeZone;

use crate::domain::{CheckDiagnostic, DiagnosticConfidence, DiagnosticEvidence, EdgeProvider};

use super::test_support::{mbase, result, ts};
use super::*;

fn akamai_blocked(target_id: Uuid, when: DateTime<Utc>) -> CheckOutcome {
    let mut blocked = result(target_id, when, CheckStatus::Down);
    blocked.error = Some("unexpected status 403".into());
    blocked.diagnostic = Some(CheckDiagnostic::access_interference(
        DiagnosticConfidence::High,
        Some(EdgeProvider::Akamai),
        vec![DiagnosticEvidence::BlockPage],
    ));
    blocked
}

fn tunnel_down(target_id: Uuid, when: DateTime<Utc>) -> CheckOutcome {
    let mut dead = result(target_id, when, CheckStatus::Down);
    dead.error = Some("unexpected status 530".into());
    dead.diagnostic = Some(CheckDiagnostic::origin_unreachable(
        vec![
            DiagnosticEvidence::EdgeServer,
            DiagnosticEvidence::ReferenceId,
            DiagnosticEvidence::OriginErrorCode,
        ],
        true,
    ));
    dead
}

// ── pure decide() ──────────────────────────────────────────────────────

#[test]
fn decide_no_results_is_noop() {
    let action = decide(None, &[], 2);
    assert_eq!(action, Action::None);
}

#[test]
fn decide_single_bad_then_recovery_does_not_open() {
    // [bad, up] — single bad swallowed by the 2-check threshold.
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let target = Uuid::now_v7();
    let results = vec![
        result(target, ts(base, 0), CheckStatus::Down),
        result(target, ts(base, 30), CheckStatus::Up),
    ];
    assert_eq!(decide(None, &results, 2), Action::None);
}

#[test]
fn decide_two_consecutive_bad_opens_incident() {
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let target = Uuid::now_v7();
    let results = vec![
        result(target, ts(base, 0), CheckStatus::Up),
        result(target, ts(base, 30), CheckStatus::Down),
        result(target, ts(base, 60), CheckStatus::Down),
    ];
    match decide(None, &results, 2) {
        Action::Open(new) => {
            assert_eq!(new.target_id, target);
            assert_eq!(new.started_at, ts(base, 30));
            assert_eq!(new.status_at_start, CheckStatus::Down);
            assert_eq!(new.check_count, 2);
        }
        other => panic!("expected Open, got {other:?}"),
    }
}

#[test]
fn a_skipped_check_samples_the_failure_it_repeats() {
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let target = Uuid::now_v7();
    let mut probed = result(target, base, CheckStatus::Error);
    probed.error = Some("connect timeout".into());
    let mut skipped = result(target, ts(base, 60), CheckStatus::Error);
    skipped.error = Some("served_stale: refresh_failed=circuit_open; connect timeout".into());

    match decide(None, &[probed, skipped], 2) {
        Action::Open(new) => assert_eq!(new.error_sample.as_deref(), Some("connect timeout")),
        other => panic!("expected Open, got {other:?}"),
    }
}

#[test]
fn decide_carries_access_diagnosis_into_incident_sample() {
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let target = Uuid::now_v7();
    let blocked = akamai_blocked(target, base);

    match decide(None, &[blocked], 1) {
        Action::Open(new) => assert_eq!(
            new.error_sample.as_deref(),
            Some(
                "unexpected status 403 · access-policy block detected at the Akamai edge · use an authenticated health endpoint, or allow this monitor through the edge's access rules"
            )
        ),
        other => panic!("expected Open, got {other:?}"),
    }
}

#[test]
fn decide_requires_cross_region_cause_consensus_and_reports_it() {
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let target = Uuid::now_v7();
    let by_region = ["eu", "us", "ap"].map(|region| {
        (
            region.to_string(),
            vec![
                akamai_blocked(target, base),
                akamai_blocked(target, ts(base, 30)),
            ],
        )
    });

    match decide_multi(target, &[], &by_region, 2, 2, Hold::NONE)
        .into_iter()
        .next()
    {
        Some(Action::Open(new)) => {
            let sample = new.error_sample.expect("diagnostic sample");
            assert!(sample.contains("3/3 failing regions agree"), "{sample}");
            assert!(sample.contains("authenticated health endpoint"), "{sample}");
            assert!(
                sample.chars().count() <= 200,
                "cause and remediation must survive notifier clipping: {sample}"
            );
            assert!(
                sample.find("authenticated health endpoint") < sample.find("regions agree"),
                "the fix outranks the tally when a long error text forces a clip: {sample}"
            );
        }
        other => panic!("expected Open, got {other:?}"),
    }
}

#[test]
fn cause_tally_counts_only_failing_regions() {
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let target = Uuid::now_v7();
    let blocked = || {
        vec![
            akamai_blocked(target, base),
            akamai_blocked(target, ts(base, 30)),
        ]
    };
    let healthy = || vec![result(target, base, CheckStatus::Up)];
    let sample_for = |by_region: &[(String, Vec<CheckOutcome>)], quorum| match decide_multi(
        target,
        &[],
        by_region,
        2,
        quorum,
        Hold::NONE,
    )
    .as_slice()
    {
        [Action::Open(new)] => new.error_sample.clone().expect("diagnostic sample"),
        other => panic!("expected Open, got {other:?}"),
    };

    let one_of_three = [
        ("eu".to_string(), blocked()),
        ("us".to_string(), healthy()),
        ("ap".to_string(), healthy()),
    ];
    let sample = sample_for(&one_of_three, 1);
    assert!(sample.contains("Akamai"), "{sample}");
    assert!(!sample.contains("regions agree"), "{sample}");

    let two_of_three = [
        ("eu".to_string(), blocked()),
        ("us".to_string(), blocked()),
        ("ap".to_string(), healthy()),
    ];
    let sample = sample_for(&two_of_three, 2);
    assert!(sample.contains("2/2 failing regions agree"), "{sample}");
}

#[test]
fn decide_names_the_failing_side_when_every_region_sees_a_dead_origin() {
    // The shape that prompted this: every region on 530, cause unnamed.
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let target = Uuid::now_v7();
    let by_region = ["eu-helsinki", "us-east", "apac-sg"].map(|region| {
        (
            region.to_string(),
            vec![tunnel_down(target, base), tunnel_down(target, ts(base, 30))],
        )
    });

    match decide_multi(target, &[], &by_region, 2, 2, Hold::NONE)
        .into_iter()
        .next()
    {
        Some(Action::Open(new)) => {
            let sample = new.error_sample.expect("diagnostic sample");
            assert!(
                sample.contains("origin tunnel down behind the Cloudflare edge"),
                "{sample}"
            );
            assert!(sample.contains("restart the tunnel daemon"), "{sample}");
            assert!(sample.contains("3/3 failing regions agree"), "{sample}");
        }
        other => panic!("expected Open, got {other:?}"),
    }
}

#[test]
fn decide_will_not_blame_the_edge_on_one_regions_evidence() {
    // Below quorum the incident must stay unattributed.
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let target = Uuid::now_v7();
    let mut ordinary = result(target, base, CheckStatus::Down);
    ordinary.error = Some("connection refused".into());
    let by_region = [
        (
            "eu-helsinki".to_string(),
            vec![tunnel_down(target, base), tunnel_down(target, ts(base, 30))],
        ),
        (
            "us-east".to_string(),
            vec![ordinary.clone(), ordinary.clone()],
        ),
        (
            "apac-sg".to_string(),
            vec![ordinary.clone(), ordinary.clone()],
        ),
    ];

    match decide_multi(target, &[], &by_region, 2, 2, Hold::NONE)
        .into_iter()
        .next()
    {
        Some(Action::Open(new)) => {
            let sample = new.error_sample.unwrap_or_default();
            assert!(!sample.contains("origin tunnel down"), "{sample}");
        }
        other => panic!("expected Open, got {other:?}"),
    }
}

#[test]
fn decide_does_not_promote_one_regions_guess_to_majority_cause() {
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let target = Uuid::now_v7();
    let mut ordinary = result(target, base, CheckStatus::Down);
    ordinary.error = Some("connection refused".into());
    let by_region = [
        (
            "eu".to_string(),
            vec![
                akamai_blocked(target, base),
                akamai_blocked(target, ts(base, 30)),
            ],
        ),
        ("us".to_string(), vec![ordinary.clone(), ordinary.clone()]),
        (
            "ap".to_string(),
            vec![result(target, base, CheckStatus::Up)],
        ),
    ];

    match decide_multi(target, &[], &by_region, 2, 2, Hold::NONE)
        .into_iter()
        .next()
    {
        Some(Action::Open(new)) => {
            let sample = new.error_sample.expect("protocol sample");
            assert!(!sample.contains("Akamai"), "{sample}");
            assert!(!sample.contains("failing regions agree"), "{sample}");
        }
        other => panic!("expected Open, got {other:?}"),
    }
}

#[test]
fn decide_three_bad_run_carries_count() {
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let target = Uuid::now_v7();
    let results = vec![
        result(target, ts(base, 0), CheckStatus::Error),
        result(target, ts(base, 30), CheckStatus::Down),
        result(target, ts(base, 60), CheckStatus::Down),
    ];
    match decide(None, &results, 2) {
        Action::Open(new) => {
            assert_eq!(new.check_count, 3);
            // Worst status in the confirmed run sets the kick-off status.
            assert_eq!(new.status_at_start, CheckStatus::Down);
        }
        other => panic!("expected Open, got {other:?}"),
    }
}

#[test]
fn decide_multi_worst_region_sets_status_not_earliest() {
    let b = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let t = Uuid::now_v7();
    // Region A degrades first; region B hard-fails later. The earliest
    // onset must not mask the hard failure.
    let by_region = [
        (
            "eu".to_string(),
            vec![
                result(t, ts(b, 0), CheckStatus::Degraded),
                result(t, ts(b, 30), CheckStatus::Degraded),
            ],
        ),
        (
            "us".to_string(),
            vec![
                result(t, ts(b, 10), CheckStatus::Down),
                result(t, ts(b, 40), CheckStatus::Down),
            ],
        ),
    ];
    match decide_multi(t, &[], &by_region, 2, 2, Hold::NONE)
        .into_iter()
        .next()
    {
        Some(Action::Open(new)) => {
            assert_eq!(new.status_at_start, CheckStatus::Down);
        }
        other => panic!("expected Open, got {other:?}"),
    }
}

/// A region one check behind the quorum joins the breakdown once it confirms;
/// silence adds nothing and a recovery removes nothing.
#[test]
fn the_breakdown_only_grows_while_open() {
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let t = Uuid::now_v7();
    let open = OpenIncident {
        id: Uuid::now_v7(),
        target_id: t,
        region: None,
        regions_down: vec!["fra".into(), "us".into()],
        started_at: ts(base, 0),
        worst_status: CheckStatus::Down,
        recovering_since: None,
        recovered: Vec::new(),
        unconfirmed_since: None,
    };
    let down = |offsets: &[i64]| -> Vec<CheckOutcome> {
        offsets
            .iter()
            .map(|o| result(t, ts(base, *o), CheckStatus::Down))
            .collect()
    };
    let region = |name: &str, results: Vec<CheckOutcome>| (name.to_string(), results);

    // Helsinki still one check in: nothing to write.
    let by_region = vec![
        region("fra", down(&[0, 30])),
        region("us", down(&[10, 40])),
        region("hel", down(&[50])),
    ];
    assert!(decide_multi(t, std::slice::from_ref(&open), &by_region, 2, 2, Hold::NONE).is_empty());

    // Its second failure lands: it joins.
    let by_region = vec![
        region("fra", down(&[0, 30])),
        region("us", down(&[10, 40])),
        region("hel", down(&[50, 80])),
    ];
    match decide_multi(t, std::slice::from_ref(&open), &by_region, 2, 2, Hold::NONE).as_slice() {
        [
            Action::Widen {
                incident_id,
                regions,
            },
        ] => {
            assert_eq!(*incident_id, open.id);
            assert_eq!(regions, &["hel"]);
        }
        other => panic!("expected Widen, got {other:?}"),
    }

    // Frankfurt recovering while the other two hold the quorum, or Helsinki
    // going quiet, changes nothing stored.
    let full = OpenIncident {
        regions_down: vec!["fra".into(), "us".into(), "hel".into()],
        ..open.clone()
    };
    for by_region in [
        vec![
            region("fra", vec![result(t, ts(base, 110), CheckStatus::Up)]),
            region("us", down(&[10, 40])),
            region("hel", down(&[50, 80])),
        ],
        vec![region("fra", down(&[0, 30])), region("us", down(&[10, 40]))],
        vec![],
    ] {
        assert!(
            decide_multi(t, std::slice::from_ref(&full), &by_region, 2, 2, Hold::NONE).is_empty(),
            "{by_region:?}"
        );
    }
}

#[test]
fn decide_two_good_closes_open_incident() {
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let target = Uuid::now_v7();
    let open = OpenIncident {
        id: Uuid::now_v7(),
        target_id: target,
        region: None,
        regions_down: Vec::new(),
        started_at: ts(base, 0),
        worst_status: CheckStatus::Down,
        recovering_since: None,
        recovered: Vec::new(),
        unconfirmed_since: None,
    };
    let results = vec![
        result(target, ts(base, 30), CheckStatus::Down),
        result(target, ts(base, 60), CheckStatus::Up),
        result(target, ts(base, 90), CheckStatus::Up),
    ];
    match decide(Some(&open), &results, 2) {
        Action::Close {
            incident_id,
            ended_at,
        } => {
            assert_eq!(incident_id, open.id);
            assert_eq!(ended_at, ts(base, 60));
        }
        other => panic!("expected Close, got {other:?}"),
    }
}

#[test]
fn decide_single_good_does_not_close_open_incident() {
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let target = Uuid::now_v7();
    let open = OpenIncident {
        id: Uuid::now_v7(),
        target_id: target,
        region: None,
        regions_down: Vec::new(),
        started_at: ts(base, 0),
        worst_status: CheckStatus::Down,
        recovering_since: None,
        recovered: Vec::new(),
        unconfirmed_since: None,
    };
    let results = vec![
        result(target, ts(base, 30), CheckStatus::Down),
        result(target, ts(base, 60), CheckStatus::Up),
    ];
    assert_eq!(decide(Some(&open), &results, 2), Action::None);
}

#[test]
fn decide_recovery_run_before_incident_does_not_close() {
    // Stale up-rows pre-date the incident — shouldn't fool us into closing.
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let target = Uuid::now_v7();
    let open = OpenIncident {
        id: Uuid::now_v7(),
        target_id: target,
        region: None,
        regions_down: Vec::new(),
        started_at: ts(base, 1_000),
        worst_status: CheckStatus::Down,
        recovering_since: None,
        recovered: Vec::new(),
        unconfirmed_since: None,
    };
    let results = vec![
        result(target, ts(base, 0), CheckStatus::Up),
        result(target, ts(base, 30), CheckStatus::Up),
    ];
    // Tail-up exists but pre-dates incident.started_at → no action.
    assert_eq!(decide(Some(&open), &results, 2), Action::None);
}

#[test]
fn decide_isolated_good_blip_does_not_close_then_reopen() {
    // A flapping monitor: while an incident is open, one stray Up between bad
    // checks must not close it — a close would be followed by a reopen on the
    // next bad run, a page storm. Symmetric confirmation (a sustained good run
    // to close, a sustained bad run to reopen) keeps it one incident, so no
    // separate flap cooldown is needed.
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let target = Uuid::now_v7();
    let open = OpenIncident {
        id: Uuid::now_v7(),
        target_id: target,
        region: None,
        regions_down: Vec::new(),
        started_at: ts(base, 0),
        worst_status: CheckStatus::Down,
        recovering_since: None,
        recovered: Vec::new(),
        unconfirmed_since: None,
    };
    let results = vec![
        result(target, ts(base, 30), CheckStatus::Down),
        result(target, ts(base, 60), CheckStatus::Up),
        result(target, ts(base, 90), CheckStatus::Down),
        result(target, ts(base, 120), CheckStatus::Down),
    ];
    assert_eq!(decide(Some(&open), &results, 2), Action::None);
}

#[test]
fn decide_degraded_run_opens_incident() {
    // A degraded service is unhealthy: a sustained run opens an incident.
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let target = Uuid::now_v7();
    let results = vec![
        result(target, ts(base, 0), CheckStatus::Degraded),
        result(target, ts(base, 30), CheckStatus::Degraded),
        result(target, ts(base, 60), CheckStatus::Degraded),
    ];
    match decide(None, &results, 2) {
        Action::Open(new) => {
            assert_eq!(new.status_at_start, CheckStatus::Degraded);
            assert_eq!(new.check_count, 3);
            assert_eq!(new.started_at, ts(base, 0));
        }
        other => panic!("expected Open, got {other:?}"),
    }
}

#[test]
fn decide_degraded_run_does_not_close_open_incident() {
    // Degraded is not recovery; the incident stays open until a clean Up run.
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let target = Uuid::now_v7();
    let open = OpenIncident {
        id: Uuid::now_v7(),
        target_id: target,
        region: None,
        regions_down: Vec::new(),
        started_at: ts(base, 0),
        worst_status: CheckStatus::Down,
        recovering_since: None,
        recovered: Vec::new(),
        unconfirmed_since: None,
    };
    let results = vec![
        result(target, ts(base, 30), CheckStatus::Error),
        result(target, ts(base, 60), CheckStatus::Degraded),
        result(target, ts(base, 90), CheckStatus::Degraded),
    ];
    assert_eq!(decide(Some(&open), &results, 2), Action::None);
}

#[test]
fn decide_trailing_degraded_extends_a_bad_run() {
    // [Down, Down, Degraded] is still three unhealthy checks in a row.
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let target = Uuid::now_v7();
    let results = vec![
        result(target, ts(base, 0), CheckStatus::Down),
        result(target, ts(base, 30), CheckStatus::Down),
        result(target, ts(base, 60), CheckStatus::Degraded),
    ];
    match decide(None, &results, 2) {
        Action::Open(new) => {
            assert_eq!(new.check_count, 3);
            assert_eq!(new.status_at_start, CheckStatus::Down);
            assert_eq!(new.started_at, ts(base, 0));
        }
        other => panic!("expected Open, got {other:?}"),
    }
}

#[test]
fn decide_degraded_within_a_bad_run_carries_count() {
    // [Down, Degraded, Down, Down] is one unbroken unhealthy run of 4.
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let target = Uuid::now_v7();
    let results = vec![
        result(target, ts(base, 0), CheckStatus::Down),
        result(target, ts(base, 30), CheckStatus::Degraded),
        result(target, ts(base, 60), CheckStatus::Down),
        result(target, ts(base, 90), CheckStatus::Down),
    ];
    match decide(None, &results, 2) {
        Action::Open(new) => {
            assert_eq!(new.check_count, 4);
            assert_eq!(new.started_at, ts(base, 0));
        }
        other => panic!("expected Open, got {other:?}"),
    }
}

#[test]
fn decide_trailing_degraded_does_not_close() {
    // A single Up between bad checks, ending Degraded, is not a recovery run.
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let target = Uuid::now_v7();
    let open = OpenIncident {
        id: Uuid::now_v7(),
        target_id: target,
        region: None,
        regions_down: Vec::new(),
        started_at: ts(base, 0),
        worst_status: CheckStatus::Down,
        recovering_since: None,
        recovered: Vec::new(),
        unconfirmed_since: None,
    };
    let results = vec![
        result(target, ts(base, 30), CheckStatus::Down),
        result(target, ts(base, 60), CheckStatus::Up),
        result(target, ts(base, 90), CheckStatus::Degraded),
    ];
    assert_eq!(decide(Some(&open), &results, 2), Action::None);
}

#[test]
fn decide_running_twice_with_same_data_is_idempotent_for_open() {
    // After an Open, the caller writes it back. Re-running decide() with
    // the same results but now-known open incident produces Action::None.
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let target = Uuid::now_v7();
    let results = vec![
        result(target, ts(base, 0), CheckStatus::Down),
        result(target, ts(base, 30), CheckStatus::Down),
    ];
    match decide(None, &results, 2) {
        Action::Open(_) => {}
        other => panic!("expected Open, got {other:?}"),
    }
    let open = OpenIncident {
        id: Uuid::now_v7(),
        target_id: target,
        region: None,
        regions_down: Vec::new(),
        started_at: ts(base, 0),
        worst_status: CheckStatus::Down,
        recovering_since: None,
        recovered: Vec::new(),
        unconfirmed_since: None,
    };
    // Same input, but now we know about the open incident; trailing 'up'
    // run length is 0, so nothing happens.
    assert_eq!(decide(Some(&open), &results, 2), Action::None);
}

// ── multi-region decide_multi() ─────────────────────────────────────────

#[test]
fn any_down_opens_from_a_single_bad_region_among_healthy() {
    // The original interleave bug: one region down while another is up. A
    // blended stream could let the healthy region's rows mask it; per-region
    // evaluation opens correctly.
    let b = mbase();
    let t = Uuid::now_v7();
    let by_region = vec![
        (
            "eu".to_string(),
            vec![
                result(t, ts(b, 0), CheckStatus::Down),
                result(t, ts(b, 30), CheckStatus::Down),
            ],
        ),
        (
            "us".to_string(),
            vec![
                result(t, ts(b, 0), CheckStatus::Up),
                result(t, ts(b, 30), CheckStatus::Up),
            ],
        ),
    ];
    match decide_multi(t, &[], &by_region, 2, 1, Hold::NONE).as_slice() {
        [Action::Open(n)] => {
            assert_eq!(n.region, None, "combined incident is region-agnostic");
            assert_eq!(n.started_at, ts(b, 0));
            assert_eq!(n.status_at_start, CheckStatus::Down);
        }
        other => panic!("expected one Open, got {other:?}"),
    }
}

#[test]
fn any_down_stays_open_while_one_region_still_bad() {
    let b = mbase();
    let t = Uuid::now_v7();
    let open = OpenIncident {
        id: Uuid::now_v7(),
        target_id: t,
        started_at: ts(b, 0),
        region: None,
        regions_down: vec!["eu".into()],
        worst_status: CheckStatus::Down,
        recovering_since: None,
        recovered: Vec::new(),
        unconfirmed_since: None,
    };
    let by_region = vec![
        (
            "eu".to_string(),
            vec![
                result(t, ts(b, 30), CheckStatus::Down),
                result(t, ts(b, 60), CheckStatus::Up),
                result(t, ts(b, 90), CheckStatus::Up),
            ],
        ),
        (
            "us".to_string(),
            vec![
                result(t, ts(b, 60), CheckStatus::Down),
                result(t, ts(b, 90), CheckStatus::Down),
            ],
        ),
    ];
    let actions = decide_multi(t, &[open], &by_region, 2, 1, Hold::NONE);
    assert!(
        !actions.iter().any(|a| matches!(a, Action::Close { .. })),
        "must not close while a region is still down: {actions:?}"
    );
    assert!(
        matches!(actions.as_slice(), [Action::Widen { regions, .. }] if regions == &["us"]),
        "the region that confirmed after the open joins: {actions:?}"
    );
}

#[test]
fn any_down_closes_when_all_regions_recovered() {
    let b = mbase();
    let t = Uuid::now_v7();
    let open = OpenIncident {
        id: Uuid::now_v7(),
        target_id: t,
        started_at: ts(b, 0),
        region: None,
        regions_down: Vec::new(),
        worst_status: CheckStatus::Down,
        recovering_since: None,
        recovered: Vec::new(),
        unconfirmed_since: None,
    };
    let by_region = vec![
        (
            "eu".to_string(),
            vec![
                result(t, ts(b, 30), CheckStatus::Down),
                result(t, ts(b, 60), CheckStatus::Up),
                result(t, ts(b, 90), CheckStatus::Up),
            ],
        ),
        (
            "us".to_string(),
            vec![
                result(t, ts(b, 120), CheckStatus::Up),
                result(t, ts(b, 150), CheckStatus::Up),
            ],
        ),
    ];
    match decide_multi(t, std::slice::from_ref(&open), &by_region, 2, 1, Hold::NONE).as_slice() {
        [
            Action::Close {
                incident_id,
                ended_at,
            },
        ] => {
            assert_eq!(*incident_id, open.id);
            // Latest region recovery onset wins.
            assert_eq!(*ended_at, ts(b, 120));
        }
        other => panic!("expected one Close, got {other:?}"),
    }
}

#[test]
fn quorum_needs_two_regions_before_opening() {
    let b = mbase();
    let t = Uuid::now_v7();
    let one_bad = vec![
        (
            "eu".to_string(),
            vec![
                result(t, ts(b, 0), CheckStatus::Down),
                result(t, ts(b, 30), CheckStatus::Down),
            ],
        ),
        (
            "us".to_string(),
            vec![
                result(t, ts(b, 0), CheckStatus::Up),
                result(t, ts(b, 30), CheckStatus::Up),
            ],
        ),
    ];
    assert!(
        decide_multi(t, &[], &one_bad, 2, 2, Hold::NONE).is_empty(),
        "one region down is below quorum"
    );

    let two_bad = vec![
        (
            "eu".to_string(),
            vec![
                result(t, ts(b, 0), CheckStatus::Down),
                result(t, ts(b, 30), CheckStatus::Down),
            ],
        ),
        (
            "us".to_string(),
            vec![
                result(t, ts(b, 60), CheckStatus::Down),
                result(t, ts(b, 90), CheckStatus::Down),
            ],
        ),
    ];
    match decide_multi(t, &[], &two_bad, 2, 2, Hold::NONE).as_slice() {
        [Action::Open(n)] => {
            assert_eq!(n.region, None);
            // Opens when the quorum-th (second) region went bad.
            assert_eq!(n.started_at, ts(b, 60));
        }
        other => panic!("expected one Open, got {other:?}"),
    }
}

#[test]
fn quorum_closes_when_back_below_threshold() {
    // One region still down, but below a quorum of 2 → the combined incident
    // clears (the per-region policy is the one that keeps it open).
    let b = mbase();
    let t = Uuid::now_v7();
    let open = OpenIncident {
        id: Uuid::now_v7(),
        target_id: t,
        started_at: ts(b, 0),
        region: None,
        regions_down: Vec::new(),
        worst_status: CheckStatus::Down,
        recovering_since: None,
        recovered: Vec::new(),
        unconfirmed_since: None,
    };
    let by_region = vec![
        (
            "eu".to_string(),
            vec![
                result(t, ts(b, 30), CheckStatus::Down),
                result(t, ts(b, 60), CheckStatus::Up),
                result(t, ts(b, 90), CheckStatus::Up),
            ],
        ),
        (
            "us".to_string(),
            vec![
                result(t, ts(b, 60), CheckStatus::Down),
                result(t, ts(b, 90), CheckStatus::Down),
            ],
        ),
    ];
    match decide_multi(t, std::slice::from_ref(&open), &by_region, 2, 2, Hold::NONE).as_slice() {
        [Action::Close { incident_id, .. }] => assert_eq!(*incident_id, open.id),
        other => panic!("expected one Close, got {other:?}"),
    }
}

#[test]
fn quorum_clamps_to_live_region_count() {
    // quorum=3 but only 2 regions report → clamps to 2, so a both-down
    // outage still opens instead of waiting for a third region that
    // doesn't exist.
    let b = mbase();
    let t = Uuid::now_v7();
    let by_region = vec![
        (
            "eu".to_string(),
            vec![
                result(t, ts(b, 0), CheckStatus::Down),
                result(t, ts(b, 30), CheckStatus::Down),
            ],
        ),
        (
            "us".to_string(),
            vec![
                result(t, ts(b, 0), CheckStatus::Down),
                result(t, ts(b, 30), CheckStatus::Down),
            ],
        ),
    ];
    match decide_multi(t, &[], &by_region, 2, 3, Hold::NONE).as_slice() {
        [Action::Open(_)] => {}
        other => panic!("expected Open (quorum clamped to live count), got {other:?}"),
    }
}

// ── escalation ─────────────────────────────────────────────────────────

fn open_at(target_id: Uuid, started_at: DateTime<Utc>, worst: CheckStatus) -> OpenIncident {
    OpenIncident {
        id: Uuid::now_v7(),
        target_id,
        started_at,
        region: None,
        regions_down: Vec::new(),
        worst_status: worst,
        recovering_since: None,
        recovered: Vec::new(),
        unconfirmed_since: None,
    }
}

/// A degraded outage that turns hard down raises the incident, so the status
/// page stops calling a major outage degraded performance.
#[test]
fn a_worse_confirmed_status_escalates_the_open_incident() {
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let t = Uuid::now_v7();
    let open = open_at(t, ts(base, 0), CheckStatus::Degraded);
    let mut down = result(t, ts(base, 60), CheckStatus::Down);
    down.error = Some("marked down: all trunks down".into());
    let by_region = vec![(
        String::new(),
        vec![result(t, ts(base, 0), CheckStatus::Degraded), down],
    )];
    assert_eq!(
        decide_multi(t, std::slice::from_ref(&open), &by_region, 1, 1, Hold::NONE),
        vec![Action::Escalate {
            incident_id: open.id,
            error_sample: Some("marked down: all trunks down".into()),
        }]
    );
}

/// A diagnosed failure escalates with the diagnosis, not the bare status line,
/// the same cause an incident opening on it would carry.
#[test]
fn an_escalation_keeps_the_diagnosed_cause() {
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let t = Uuid::now_v7();
    let open = open_at(t, ts(base, 0), CheckStatus::Degraded);
    let by_region = vec![(
        String::new(),
        vec![
            result(t, ts(base, 0), CheckStatus::Degraded),
            tunnel_down(t, ts(base, 60)),
        ],
    )];
    let opening = match decide_multi(t, &[], &by_region, 1, 1, Hold::NONE).as_slice() {
        [Action::Open(new)] => new.error_sample.clone(),
        other => panic!("expected Open, got {other:?}"),
    };
    match decide_multi(t, std::slice::from_ref(&open), &by_region, 1, 1, Hold::NONE).as_slice() {
        [Action::Escalate { error_sample, .. }] => {
            assert_eq!(*error_sample, opening);
            assert_ne!(error_sample.as_deref(), Some("unexpected status 530"));
        }
        other => panic!("expected Escalate, got {other:?}"),
    }
}

#[test]
fn escalation_diagnostics_require_quorum_and_keep_region_agreement() {
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let target = Uuid::now_v7();
    let regions = ["eu-helsinki", "us-east", "apac-sg"];
    let mut open = open_at(target, base, CheckStatus::Degraded);
    open.regions_down = regions.iter().map(|region| region.to_string()).collect();

    for diagnosed_regions in 1..=3 {
        let by_region: Vec<_> = regions
            .iter()
            .enumerate()
            .map(|(index, region)| {
                let mut down = tunnel_down(target, ts(base, 60));
                if index >= diagnosed_regions {
                    down.diagnostic = None;
                }
                (
                    region.to_string(),
                    vec![result(target, base, CheckStatus::Degraded), down],
                )
            })
            .collect();
        let opening = match decide_multi(target, &[], &by_region, 2, 2, Hold::NONE).as_slice() {
            [Action::Open(new)] => new.error_sample.clone(),
            other => panic!("expected Open, got {other:?}"),
        };
        match decide_multi(
            target,
            std::slice::from_ref(&open),
            &by_region,
            2,
            2,
            Hold::NONE,
        )
        .as_slice()
        {
            [
                Action::Escalate {
                    incident_id,
                    error_sample,
                },
            ] => {
                assert_eq!(*incident_id, open.id);
                assert_eq!(*error_sample, opening);
                let sample = error_sample.as_deref().expect("escalation cause");
                if diagnosed_regions >= 2 {
                    assert!(sample.contains("origin tunnel down behind the Cloudflare edge"));
                    assert!(sample.contains("restart the tunnel daemon"));
                    assert!(
                        sample.contains(&format!("{diagnosed_regions}/3 failing regions agree"))
                    );
                } else {
                    assert_eq!(sample, "unexpected status 530");
                }
            }
            other => panic!("expected Escalate, got {other:?}"),
        }
    }
}

/// Escalation takes the quorum an opening needs: one region going hard down
/// while the others recover is not an outage the policy would call.
#[test]
fn one_region_below_quorum_does_not_escalate() {
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let t = Uuid::now_v7();
    let regions = ["eu-helsinki", "us-east", "apac-sg"];
    let mut open = open_at(t, base, CheckStatus::Degraded);
    open.regions_down = regions.iter().map(|r| r.to_string()).collect();
    let down = |n: usize| -> Vec<(String, Vec<CheckOutcome>)> {
        regions
            .iter()
            .enumerate()
            .map(|(i, region)| {
                let last = if i < n {
                    CheckStatus::Down
                } else {
                    CheckStatus::Up
                };
                (
                    region.to_string(),
                    vec![
                        result(t, ts(base, 0), CheckStatus::Degraded),
                        result(t, ts(base, 60), CheckStatus::Degraded),
                        result(t, ts(base, 120), last),
                    ],
                )
            })
            .collect()
    };
    assert_eq!(
        decide_multi(t, std::slice::from_ref(&open), &down(1), 2, 2, Hold::NONE),
        vec![],
        "one recovery check closes nothing, and one region escalates nothing"
    );
    assert!(matches!(
        decide_multi(t, std::slice::from_ref(&open), &down(2), 2, 2, Hold::NONE).as_slice(),
        [Action::Escalate { .. }]
    ));
}

/// An error is as often our probe as the service, so it never turns a
/// degraded incident into an outage.
#[test]
fn an_error_does_not_escalate_a_degraded_incident() {
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let t = Uuid::now_v7();
    let open = open_at(t, ts(base, 0), CheckStatus::Degraded);
    let by_region = vec![(
        String::new(),
        vec![
            result(t, ts(base, 0), CheckStatus::Degraded),
            result(t, ts(base, 60), CheckStatus::Error),
        ],
    )];
    assert!(decide_multi(t, std::slice::from_ref(&open), &by_region, 1, 1, Hold::NONE).is_empty());
}

/// The cause is the newest failure's, so a second set landing before the
/// writer's tick is the one the incident opens with.
#[test]
fn an_incident_opens_with_the_newest_cause() {
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let t = Uuid::now_v7();
    let mut first = result(t, ts(base, 0), CheckStatus::Degraded);
    first.error = Some("marked degraded: one trunk of two".into());
    let mut second = result(t, ts(base, 10), CheckStatus::Down);
    second.error = Some("marked down: all trunks down".into());
    match decide_multi(
        t,
        &[],
        &[(String::new(), vec![first, second])],
        1,
        1,
        Hold::NONE,
    )
    .as_slice()
    {
        [Action::Open(new)] => {
            assert_eq!(new.status_at_start, CheckStatus::Down);
            assert_eq!(
                new.error_sample.as_deref(),
                Some("marked down: all trunks down")
            );
        }
        other => panic!("expected Open, got {other:?}"),
    }
}

/// The row keeps the worst the outage was: an improvement is the close's
/// business, and an equal status writes nothing.
#[test]
fn escalation_never_lowers_and_never_repeats() {
    let base = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
    let t = Uuid::now_v7();
    let open = open_at(t, ts(base, 0), CheckStatus::Down);
    let by_region = vec![(
        String::new(),
        vec![
            result(t, ts(base, 0), CheckStatus::Down),
            result(t, ts(base, 60), CheckStatus::Degraded),
        ],
    )];
    assert!(decide_multi(t, std::slice::from_ref(&open), &by_region, 1, 1, Hold::NONE).is_empty());
}
