//! The recovery period: an incident closes only once its recovery has held,
//! and what a failure or a quiet region inside the hold does to it.

use super::test_support::{mbase, result, ts};
use super::*;

fn open_since(target_id: Uuid, started_at: DateTime<Utc>, regions_down: &[&str]) -> OpenIncident {
    OpenIncident {
        id: Uuid::now_v7(),
        target_id,
        started_at,
        region: None,
        regions_down: regions_down.iter().map(|r| r.to_string()).collect(),
        worst_status: CheckStatus::Down,
        recovering_since: None,
        recovered: Vec::new(),
        unconfirmed_since: None,
    }
}

fn run(t: Uuid, base: DateTime<Utc>, from: i64, to: i64, status: CheckStatus) -> Vec<CheckOutcome> {
    (from..=to)
        .step_by(30)
        .map(|o| result(t, ts(base, o), status))
        .collect()
}

/// The hold as the writer judges it at the newest result in view, for a
/// monitor checking every 30 seconds.
fn hold_at(period: ChronoDuration, by_region: &[(String, Vec<CheckOutcome>)]) -> Hold {
    let now = by_region
        .iter()
        .filter_map(|(_, results)| results.last())
        .map(|r| r.timestamp)
        .max()
        .expect("results in view");
    Hold {
        period,
        interval: ChronoDuration::seconds(30),
        now,
    }
}

/// The one recovering mark among `actions`, beside any stretches kept.
fn recovering(actions: &[Action]) -> Option<DateTime<Utc>> {
    let marks: Vec<Option<DateTime<Utc>>> = actions
        .iter()
        .filter_map(|a| match a {
            Action::Recovering { since, .. } => Some(*since),
            Action::Relapsed { .. } => None,
            other => panic!("expected Recovering, got {other:?}"),
        })
        .collect();
    match marks.as_slice() {
        [since] => *since,
        _ => panic!("expected one Recovering, got {actions:?}"),
    }
}

#[test]
fn a_failure_is_confirmed_only_by_checks_since_its_monitor_came_back() {
    let base = mbase();
    let t = Uuid::now_v7();
    let back = ts(base, 600);
    let open = OpenIncident {
        unconfirmed_since: Some(back),
        ..open_since(t, ts(base, 0), &["fra", "us"])
    };
    let confirmed = Action::Confirmed {
        incident_id: open.id,
        since: back,
    };
    let decide = |fra: Vec<CheckOutcome>, us: Vec<CheckOutcome>, quorum| {
        let by_region = [("fra".to_string(), fra), ("us".to_string(), us)];
        decide_multi(
            t,
            std::slice::from_ref(&open),
            &by_region,
            2,
            quorum,
            hold_at(ChronoDuration::minutes(3), &by_region),
        )
    };
    let before = || run(t, base, 0, 60, CheckStatus::Down);
    let since = |status| {
        let mut results = before();
        results.extend(run(t, base, 630, 630, status));
        results
    };

    assert_eq!(
        decide(before(), before(), 1),
        [],
        "what it failed before the pause shows nothing"
    );
    assert_eq!(
        decide(since(CheckStatus::Down), before(), 1),
        std::slice::from_ref(&confirmed)
    );
    assert_eq!(
        decide(since(CheckStatus::Down), before(), 2),
        [],
        "one region short of the quorum"
    );
    assert_eq!(
        decide(since(CheckStatus::Down), since(CheckStatus::Down), 2),
        [confirmed]
    );
    let back_up = decide(since(CheckStatus::Up), since(CheckStatus::Up), 1);
    assert!(
        !back_up
            .iter()
            .any(|a| matches!(a, Action::Confirmed { .. })),
        "{back_up:?}"
    );

    let settled = open_since(t, ts(base, 0), &["fra", "us"]);
    assert_eq!(
        decide_multi(
            t,
            &[settled],
            &[("fra".to_string(), since(CheckStatus::Down))],
            2,
            1,
            Hold::NONE,
        ),
        [],
        "nothing to confirm on an incident never left unconfirmed"
    );
}

#[tokio::test]
async fn a_confirmation_drops_only_the_mark_it_was_decided_on() {
    let store = InMemoryIncidentStore::new();
    let org = OrgId(Uuid::now_v7());
    let t = Uuid::now_v7();
    let base = mbase();
    let id = store
        .insert_open(
            org,
            NewOpenIncident {
                target_id: t,
                started_at: ts(base, 0),
                status_at_start: CheckStatus::Down,
                check_count: 2,
                error_sample: None,
                region: None,
                regions_down: Vec::new(),
                regions_up: Vec::new(),
            },
        )
        .await
        .unwrap()
        .unwrap();
    store.mark_unconfirmed(id, ts(base, 900));
    store.confirm(org, id, ts(base, 600)).await.unwrap();
    assert_eq!(
        store.all_for(t)[0].unconfirmed_since,
        Some(ts(base, 900)),
        "it came back again after the decision"
    );
    store.confirm(org, id, ts(base, 900)).await.unwrap();
    assert_eq!(store.all_for(t)[0].unconfirmed_since, None);
}

#[test]
fn a_recovery_closes_only_once_it_has_held() {
    let base = mbase();
    let t = Uuid::now_v7();
    let open = open_since(t, ts(base, 0), &[]);
    let hold = ChronoDuration::minutes(5);
    let up_for = |secs: i64| {
        let mut results = run(t, base, 0, 30, CheckStatus::Down);
        results.extend(run(t, base, 60, 60 + secs, CheckStatus::Up));
        vec![(String::new(), results)]
    };

    let four = up_for(240);
    assert_eq!(
        recovering(&decide_multi(
            t,
            std::slice::from_ref(&open),
            &four,
            2,
            1,
            hold_at(hold, &four)
        )),
        Some(ts(base, 60)),
        "four minutes up is not yet five"
    );
    let five = up_for(300);
    match decide_multi(
        t,
        std::slice::from_ref(&open),
        &five,
        2,
        1,
        hold_at(hold, &five),
    )
    .as_slice()
    {
        [Action::Close { ended_at, .. }] => {
            assert_eq!(*ended_at, ts(base, 60), "the hold is not downtime");
        }
        other => panic!("expected Close, got {other:?}"),
    }
}

#[test]
fn a_monitor_checking_less_often_than_its_hold_closes_when_the_hold_is_up() {
    // Every fifteen minutes with one confirmation: no check falls inside a
    // three-minute hold, so it is not waited for.
    let base = mbase();
    let t = Uuid::now_v7();
    let open = open_since(t, ts(base, 0), &[]);
    let by_region = vec![(
        String::new(),
        vec![
            result(t, ts(base, 0), CheckStatus::Down),
            result(t, ts(base, 900), CheckStatus::Up),
        ],
    )];
    let hold = |now: i64| Hold {
        period: ChronoDuration::minutes(3),
        interval: ChronoDuration::minutes(15),
        now: ts(base, now),
    };
    assert_eq!(
        recovering(&decide_multi(
            t,
            std::slice::from_ref(&open),
            &by_region,
            1,
            1,
            hold(960)
        )),
        Some(ts(base, 900))
    );
    match decide_multi(
        t,
        std::slice::from_ref(&open),
        &by_region,
        1,
        1,
        hold(1_080),
    )
    .as_slice()
    {
        [Action::Close { ended_at, .. }] => assert_eq!(*ended_at, ts(base, 900)),
        other => panic!("expected Close, got {other:?}"),
    }
}

#[test]
fn a_failure_not_yet_confirmed_keeps_the_hold_from_passing() {
    // The latest check failed and the next one may confirm it, so closing
    // now would split one outage into two incidents.
    let base = mbase();
    let t = Uuid::now_v7();
    let open = open_since(t, ts(base, 0), &[]);
    let mut results = run(t, base, 0, 30, CheckStatus::Down);
    results.extend(run(t, base, 60, 90, CheckStatus::Up));
    results.extend(run(t, base, 120, 120, CheckStatus::Down));
    let hold = Hold {
        period: ChronoDuration::seconds(90),
        interval: ChronoDuration::seconds(30),
        now: ts(base, 160),
    };
    let by_region = vec![(String::new(), results.clone())];
    assert_eq!(
        recovering(&decide_multi(
            t,
            std::slice::from_ref(&open),
            &by_region,
            2,
            1,
            hold
        )),
        Some(ts(base, 60))
    );

    results.extend(run(t, base, 150, 150, CheckStatus::Up));
    let by_region = vec![(String::new(), results)];
    match decide_multi(t, std::slice::from_ref(&open), &by_region, 2, 1, hold).as_slice() {
        [Action::Close { ended_at, .. }] => assert_eq!(*ended_at, ts(base, 60)),
        other => panic!("expected Close, got {other:?}"),
    }
}

#[test]
fn a_check_due_inside_the_hold_must_have_passed() {
    // The clock is past the hold, but the checks that should have run inside
    // it are not in yet.
    let base = mbase();
    let t = Uuid::now_v7();
    let open = open_since(t, ts(base, 0), &[]);
    let mut results = run(t, base, 0, 30, CheckStatus::Down);
    results.extend(run(t, base, 60, 120, CheckStatus::Up));
    let by_region = vec![(String::new(), results)];
    let hold = Hold {
        period: ChronoDuration::minutes(5),
        interval: ChronoDuration::seconds(30),
        now: ts(base, 600),
    };
    assert_eq!(
        recovering(&decide_multi(
            t,
            std::slice::from_ref(&open),
            &by_region,
            2,
            1,
            hold
        )),
        Some(ts(base, 60))
    );
}

#[test]
fn the_recovering_mark_is_written_once_and_its_stretch_kept_when_the_failure_returns() {
    let base = mbase();
    let t = Uuid::now_v7();
    let mut open = open_since(t, ts(base, 0), &[]);
    open.recovering_since = Some(ts(base, 60));
    let hold = ChronoDuration::minutes(5);
    let mut results = run(t, base, 0, 30, CheckStatus::Down);
    results.extend(run(t, base, 60, 180, CheckStatus::Up));
    let by_region = vec![(String::new(), results.clone())];
    assert!(
        decide_multi(
            t,
            std::slice::from_ref(&open),
            &by_region,
            2,
            1,
            hold_at(hold, &by_region)
        )
        .is_empty(),
        "already marked from the same moment"
    );

    // Down again from 210: paging resumes, and 60–210 stays out of downtime.
    results.extend(run(t, base, 210, 240, CheckStatus::Down));
    let by_region = vec![(String::new(), results.clone())];
    assert_eq!(
        decide_multi(
            t,
            std::slice::from_ref(&open),
            &by_region,
            2,
            1,
            hold_at(hold, &by_region)
        ),
        [Action::Relapsed {
            incident_id: open.id,
            recovered: Recovered {
                from: ts(base, 60),
                until: ts(base, 210),
            },
        }]
    );

    // Back up again before the writer looked: the stretch is kept and the
    // new recovery marked in the same pass.
    results.extend(run(t, base, 270, 300, CheckStatus::Up));
    let by_region = vec![(String::new(), results)];
    assert_eq!(
        decide_multi(
            t,
            std::slice::from_ref(&open),
            &by_region,
            2,
            1,
            hold_at(hold, &by_region)
        ),
        [
            Action::Relapsed {
                incident_id: open.id,
                recovered: Recovered {
                    from: ts(base, 60),
                    until: ts(base, 210),
                },
            },
            Action::Recovering {
                incident_id: open.id,
                since: Some(ts(base, 270)),
            },
        ]
    );
}

#[test]
fn every_recovery_a_failure_ended_between_two_scans_is_kept_once() {
    // Up and down twice while the writer was away, then up again: no mark
    // was ever set, and both stretches it was back up in stay out of downtime.
    let base = mbase();
    let t = Uuid::now_v7();
    let mut open = open_since(t, ts(base, 0), &[]);
    let hold = ChronoDuration::minutes(5);
    let mut results = run(t, base, 0, 30, CheckStatus::Down);
    results.extend(run(t, base, 60, 90, CheckStatus::Up));
    results.extend(run(t, base, 120, 150, CheckStatus::Down));
    results.extend(run(t, base, 180, 210, CheckStatus::Up));
    results.extend(run(t, base, 240, 270, CheckStatus::Down));
    results.extend(run(t, base, 300, 330, CheckStatus::Up));
    let by_region = vec![(String::new(), results)];
    let stretch = |from, until| Action::Relapsed {
        incident_id: open.id,
        recovered: Recovered {
            from: ts(base, from),
            until: ts(base, until),
        },
    };
    let recovering = Action::Recovering {
        incident_id: open.id,
        since: Some(ts(base, 300)),
    };
    assert_eq!(
        decide_multi(
            t,
            std::slice::from_ref(&open),
            &by_region,
            2,
            1,
            hold_at(hold, &by_region)
        ),
        [stretch(60, 120), stretch(180, 240), recovering.clone()]
    );

    open.recovered = vec![Recovered {
        from: ts(base, 60),
        until: ts(base, 120),
    }];
    assert_eq!(
        decide_multi(
            t,
            std::slice::from_ref(&open),
            &by_region,
            2,
            1,
            hold_at(hold, &by_region)
        ),
        [stretch(180, 240), recovering],
        "a stretch already kept is not sent again"
    );
}

#[test]
fn a_recovering_incident_whose_regions_go_quiet_keeps_its_mark() {
    // fra recovered and then stopped reporting; us still fails alone, below
    // the majority hel keeps. Nothing says the outage came back.
    let base = mbase();
    let t = Uuid::now_v7();
    let mut open = open_since(t, ts(base, 0), &["fra", "us"]);
    open.recovering_since = Some(ts(base, 60));
    let by_region = vec![
        (
            "hel".to_string(),
            run(t, base, 1_200, 1_500, CheckStatus::Up),
        ),
        (
            "us".to_string(),
            run(t, base, 1_200, 1_500, CheckStatus::Down),
        ),
    ];
    assert!(
        decide_multi(
            t,
            std::slice::from_ref(&open),
            &by_region,
            2,
            2,
            hold_at(ChronoDuration::minutes(5), &by_region)
        )
        .is_empty()
    );
}

#[test]
fn a_failure_inside_the_hold_keeps_one_incident() {
    // A service that comes back for three minutes and falls over again is one
    // outage: the second failure restarts the hold instead of opening anew.
    let base = mbase();
    let t = Uuid::now_v7();
    let open = open_since(t, ts(base, 0), &[]);
    let hold = ChronoDuration::minutes(5);
    let mut results = run(t, base, 0, 30, CheckStatus::Down);
    results.extend(run(t, base, 60, 240, CheckStatus::Up));
    results.extend(run(t, base, 270, 300, CheckStatus::Down));
    results.extend(run(t, base, 330, 600, CheckStatus::Up));
    let by_region = vec![(String::new(), results.clone())];
    assert_eq!(
        recovering(&decide_multi(
            t,
            std::slice::from_ref(&open),
            &by_region,
            2,
            1,
            hold_at(hold, &by_region)
        )),
        Some(ts(base, 330)),
        "the hold restarted at the second recovery"
    );

    results.extend(run(t, base, 630, 630, CheckStatus::Up));
    let by_region = vec![(String::new(), results)];
    match decide_multi(
        t,
        std::slice::from_ref(&open),
        &by_region,
        2,
        1,
        hold_at(hold, &by_region),
    )
    .as_slice()
    {
        [
            Action::Relapsed { recovered, .. },
            Action::Close { ended_at, .. },
        ] => {
            assert_eq!(
                *recovered,
                Recovered {
                    from: ts(base, 60),
                    until: ts(base, 270)
                },
                "the three minutes it was back up are not downtime"
            );
            assert_eq!(*ended_at, ts(base, 330));
        }
        other => panic!("expected the stretch kept and Close, got {other:?}"),
    }
}

#[test]
fn a_flapping_quorum_folds_into_one_incident_while_one_region_stays_up() {
    // Two of three regions fail, recover, and fail again; the third never
    // fails. Its long good run is not a recovery, so it neither closes the
    // incident early nor dates the end.
    let base = mbase();
    let t = Uuid::now_v7();
    let open = open_since(t, ts(base, 0), &["fra", "us"]);
    let hold = ChronoDuration::minutes(10);
    let flapping = |tail: i64| {
        let mut results = run(t, base, 0, 30, CheckStatus::Down);
        results.extend(run(t, base, 60, 300, CheckStatus::Up));
        results.extend(run(t, base, 330, 390, CheckStatus::Down));
        results.extend(run(t, base, 420, tail, CheckStatus::Up));
        results
    };
    let regions = |tail: i64| {
        vec![
            ("fra".to_string(), flapping(tail)),
            ("hel".to_string(), run(t, base, 0, tail, CheckStatus::Up)),
            ("us".to_string(), flapping(tail)),
        ]
    };

    let short = regions(990);
    assert_eq!(
        recovering(&decide_multi(
            t,
            std::slice::from_ref(&open),
            &short,
            2,
            2,
            hold_at(hold, &short)
        )),
        Some(ts(base, 420)),
        "nine and a half minutes since the second recovery"
    );
    let held = regions(1_020);
    match decide_multi(
        t,
        std::slice::from_ref(&open),
        &held,
        2,
        2,
        hold_at(hold, &held),
    )
    .as_slice()
    {
        [
            Action::Relapsed { recovered, .. },
            Action::Close { ended_at, .. },
        ] => {
            assert_eq!(recovered.from, ts(base, 60));
            assert_eq!(recovered.until, ts(base, 330));
            assert_eq!(*ended_at, ts(base, 420));
        }
        other => panic!("expected the stretch kept and Close, got {other:?}"),
    }
}

#[test]
fn a_region_up_throughout_does_not_close_an_outage_the_others_are_still_in() {
    // The window opens long after the incident did, so the region that never
    // failed has a good run reaching back past every other region's recovery.
    // One good check from the failing regions is not a confirmed recovery.
    let base = mbase();
    let t = Uuid::now_v7();
    let open = open_since(t, ts(base, 0), &["fra", "us"]);
    let failing_then = |ups: i64| {
        let mut results = run(t, base, 1_200, 1_470, CheckStatus::Down);
        results.extend(run(t, base, 1_500, 1_500 + 30 * (ups - 1), CheckStatus::Up));
        results
    };
    let regions = |ups: i64| {
        vec![
            ("fra".to_string(), failing_then(ups)),
            (
                "hel".to_string(),
                run(t, base, 1_200, 1_530, CheckStatus::Up),
            ),
            ("us".to_string(), failing_then(ups)),
        ]
    };

    assert!(
        decide_multi(
            t,
            std::slice::from_ref(&open),
            &regions(1),
            2,
            2,
            Hold::NONE
        )
        .is_empty(),
        "a single good check each"
    );
    match decide_multi(
        t,
        std::slice::from_ref(&open),
        &regions(2),
        2,
        2,
        Hold::NONE,
    )
    .as_slice()
    {
        [Action::Close { ended_at, .. }] => assert_eq!(*ended_at, ts(base, 1_500)),
        other => panic!("expected Close, got {other:?}"),
    }
}

#[test]
fn a_lone_region_failing_during_the_hold_is_not_part_of_the_outage() {
    // fra and us were the outage and have recovered; hel confirms a failure of
    // its own while the hold runs. Below quorum, it neither widens the
    // breakdown into a total outage nor ends the hold.
    let base = mbase();
    let t = Uuid::now_v7();
    let open = open_since(t, ts(base, 0), &["fra", "us"]);
    let hold = ChronoDuration::minutes(5);
    let recovered = || {
        let mut results = run(t, base, 0, 30, CheckStatus::Down);
        results.extend(run(t, base, 60, 240, CheckStatus::Up));
        results
    };
    let mut hel = run(t, base, 0, 150, CheckStatus::Up);
    hel.extend(run(t, base, 180, 240, CheckStatus::Down));
    let by_region = vec![
        ("fra".to_string(), recovered()),
        ("hel".to_string(), hel),
        ("us".to_string(), recovered()),
    ];
    assert_eq!(
        recovering(&decide_multi(
            t,
            std::slice::from_ref(&open),
            &by_region,
            2,
            2,
            hold_at(hold, &by_region)
        )),
        Some(ts(base, 60)),
        "no Widen, and the hold is still running"
    );
}

#[test]
fn a_region_still_failing_alone_does_not_keep_the_outage_open() {
    // fra is blocked for good and us recovered before the window: one region
    // down is below the majority, so the outage is over even though nothing
    // in view saw it end.
    let base = mbase();
    let t = Uuid::now_v7();
    let open = open_since(t, ts(base, 0), &["fra", "us"]);
    let by_region = vec![
        (
            "fra".to_string(),
            run(t, base, 1_200, 1_500, CheckStatus::Down),
        ),
        (
            "hel".to_string(),
            run(t, base, 1_200, 1_500, CheckStatus::Up),
        ),
        (
            "us".to_string(),
            run(t, base, 1_200, 1_500, CheckStatus::Up),
        ),
    ];
    match decide_multi(t, std::slice::from_ref(&open), &by_region, 2, 2, Hold::NONE).as_slice() {
        [Action::Close { ended_at, .. }] => assert_eq!(*ended_at, ts(base, 1_200)),
        other => panic!("expected Close, got {other:?}"),
    }
}

#[test]
fn a_stray_failed_check_neither_restarts_the_hold_nor_moves_the_end() {
    let base = mbase();
    let t = Uuid::now_v7();
    let open = open_since(t, ts(base, 0), &[]);
    let hold = ChronoDuration::minutes(10);
    let mut results = run(t, base, 0, 30, CheckStatus::Down);
    results.extend(run(t, base, 60, 270, CheckStatus::Up));
    results.extend(run(t, base, 300, 300, CheckStatus::Down));
    results.extend(run(t, base, 330, 660, CheckStatus::Up));
    let by_region = vec![(String::new(), results)];
    match decide_multi(
        t,
        std::slice::from_ref(&open),
        &by_region,
        2,
        1,
        hold_at(hold, &by_region),
    )
    .as_slice()
    {
        [Action::Close { ended_at, .. }] => assert_eq!(*ended_at, ts(base, 60)),
        other => panic!("expected Close, got {other:?}"),
    }
}

#[test]
fn another_regions_blip_is_not_the_recovery_of_the_one_that_failed() {
    // Any-down: fra has been failing for two hours and passes one check; hel
    // had a single timeout minutes ago. fra has not confirmed a recovery.
    let base = mbase();
    let t = Uuid::now_v7();
    let open = open_since(t, ts(base, 0), &["fra"]);
    let mut fra = run(t, base, 7_000, 7_170, CheckStatus::Down);
    fra.extend(run(t, base, 7_200, 7_200, CheckStatus::Up));
    let mut hel = run(t, base, 7_000, 7_050, CheckStatus::Up);
    hel.extend(run(t, base, 7_080, 7_080, CheckStatus::Down));
    hel.extend(run(t, base, 7_110, 7_200, CheckStatus::Up));
    let by_region = vec![("fra".to_string(), fra), ("hel".to_string(), hel)];
    assert!(decide_multi(t, std::slice::from_ref(&open), &by_region, 2, 1, Hold::NONE).is_empty());
}

#[test]
fn a_lone_region_recovering_during_the_hold_does_not_redate_the_end() {
    let base = mbase();
    let t = Uuid::now_v7();
    let open = open_since(t, ts(base, 0), &["fra", "us"]);
    let hold = ChronoDuration::minutes(5);
    let recovered = || {
        let mut results = run(t, base, 0, 30, CheckStatus::Down);
        results.extend(run(t, base, 60, 360, CheckStatus::Up));
        results
    };
    let mut hel = run(t, base, 0, 150, CheckStatus::Up);
    hel.extend(run(t, base, 180, 240, CheckStatus::Down));
    hel.extend(run(t, base, 270, 360, CheckStatus::Up));
    let by_region = vec![
        ("fra".to_string(), recovered()),
        ("hel".to_string(), hel),
        ("us".to_string(), recovered()),
    ];
    match decide_multi(
        t,
        std::slice::from_ref(&open),
        &by_region,
        2,
        2,
        hold_at(hold, &by_region),
    )
    .as_slice()
    {
        [Action::Close { ended_at, .. }] => assert_eq!(*ended_at, ts(base, 60)),
        other => panic!("expected Close, got {other:?}"),
    }
}

#[test]
fn a_region_that_stops_reporting_is_no_evidence_of_a_recovery() {
    // fra and us opened it; us has gone quiet while fra still fails. With us
    // out of the vote one failing region is below the majority, but hel never
    // failed, so nothing has seen the outage end.
    let base = mbase();
    let t = Uuid::now_v7();
    let open = open_since(t, ts(base, 0), &["fra", "us"]);
    let fra = run(t, base, 1_200, 1_500, CheckStatus::Down);
    let hel = run(t, base, 1_200, 1_500, CheckStatus::Up);
    let quiet = vec![
        ("fra".to_string(), fra.clone()),
        ("hel".to_string(), hel.clone()),
    ];
    assert!(decide_multi(t, std::slice::from_ref(&open), &quiet, 2, 2, Hold::NONE).is_empty());

    let back = vec![
        ("fra".to_string(), fra),
        ("hel".to_string(), hel),
        (
            "us".to_string(),
            run(t, base, 1_440, 1_500, CheckStatus::Up),
        ),
    ];
    match decide_multi(t, std::slice::from_ref(&open), &back, 2, 2, Hold::NONE).as_slice() {
        [Action::Close { ended_at, .. }] => assert_eq!(*ended_at, ts(base, 1_440)),
        other => panic!("expected Close, got {other:?}"),
    }
}

#[test]
fn a_quiet_region_does_not_backdate_the_recovery_of_the_one_still_reporting() {
    let base = mbase();
    let t = Uuid::now_v7();
    let open = open_since(t, ts(base, 0), &["fra", "us"]);
    let mut fra = run(t, base, 1_200, 1_290, CheckStatus::Down);
    fra.extend(run(t, base, 1_320, 1_500, CheckStatus::Up));
    let by_region = vec![
        ("fra".to_string(), fra),
        (
            "hel".to_string(),
            run(t, base, 1_200, 1_500, CheckStatus::Up),
        ),
    ];
    match decide_multi(t, std::slice::from_ref(&open), &by_region, 2, 2, Hold::NONE).as_slice() {
        [Action::Close { ended_at, .. }] => assert_eq!(*ended_at, ts(base, 1_320)),
        other => panic!("expected Close, got {other:?}"),
    }
}

#[test]
fn with_every_failing_region_quiet_the_regions_still_reporting_decide() {
    // fra was the only region failing and has stopped reporting, as when it is
    // taken off the monitor; hel and us both pass.
    let base = mbase();
    let t = Uuid::now_v7();
    let open = open_since(t, ts(base, 0), &["fra"]);
    let by_region = vec![
        (
            "hel".to_string(),
            run(t, base, 1_200, 1_500, CheckStatus::Up),
        ),
        (
            "us".to_string(),
            run(t, base, 1_230, 1_500, CheckStatus::Up),
        ),
    ];
    match decide_multi(t, std::slice::from_ref(&open), &by_region, 2, 1, Hold::NONE).as_slice() {
        [Action::Close { ended_at, .. }] => assert_eq!(*ended_at, ts(base, 1_230)),
        other => panic!("expected Close, got {other:?}"),
    }
}

#[test]
fn with_every_failing_region_quiet_a_reporter_not_yet_confirmed_up_keeps_it_open() {
    let base = mbase();
    let t = Uuid::now_v7();
    let open = open_since(t, ts(base, 0), &["fra"]);
    let by_region = vec![
        (
            "hel".to_string(),
            run(t, base, 1_200, 1_500, CheckStatus::Up),
        ),
        (
            "us".to_string(),
            run(t, base, 1_500, 1_500, CheckStatus::Down),
        ),
    ];
    assert!(decide_multi(t, std::slice::from_ref(&open), &by_region, 2, 1, Hold::NONE).is_empty());
}

#[test]
fn with_every_failing_region_quiet_the_hold_runs_from_the_last_reporter_up() {
    // us failed on its own, below the majority, and passes again from 1_320:
    // the regions still reporting have only all been up since then.
    let base = mbase();
    let t = Uuid::now_v7();
    let open = open_since(t, ts(base, 0), &["fra"]);
    let hold = ChronoDuration::minutes(5);
    let window = |to| {
        let mut us = run(t, base, 1_200, 1_290, CheckStatus::Down);
        us.extend(run(t, base, 1_320, to, CheckStatus::Up));
        vec![
            ("hel".to_string(), run(t, base, 1_200, to, CheckStatus::Up)),
            ("us".to_string(), us),
        ]
    };
    let early = window(1_500);
    assert_eq!(
        recovering(&decide_multi(
            t,
            std::slice::from_ref(&open),
            &early,
            2,
            2,
            hold_at(hold, &early)
        )),
        Some(ts(base, 1_320))
    );
    let late = window(1_620);
    match decide_multi(
        t,
        std::slice::from_ref(&open),
        &late,
        2,
        2,
        hold_at(hold, &late),
    )
    .as_slice()
    {
        [Action::Close { ended_at, .. }] => assert_eq!(*ended_at, ts(base, 1_320)),
        other => panic!("expected Close, got {other:?}"),
    }
}
