//! Why a monitor is failing right now, read the same way by every surface
//! that says so.

use chrono::{DateTime, Duration, Utc};

use crate::domain::{
    CheckAdvice, CheckHint, CheckStatus, OrgId, Target, explain_check_error, is_refusal,
    status_word,
};
use crate::storage::traits::{ClampedRange, RegionNewest};
use crate::storage::{ResultsStore, TimeRange};

use super::status::FOLD_LOOKBACK_HOURS;

/// How far back "has it passed since it was set up" looks. A monitor failing
/// for longer than this reads as never having passed.
const SETUP_LOOKBACK_DAYS: i64 = 7;
/// Distinct errors past this many fold into a count.
const CAUSES_SHOWN: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureCause {
    pub text: String,
    pub regions: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureNote {
    /// Distinct errors, the one most regions report first.
    pub causes: Vec<FailureCause>,
    pub more_causes: usize,
    /// Regions the causes were read from. One needs no count beside its cause.
    pub region_count: usize,
    /// Set while every region fails the same way. A hint also needs no region
    /// to have passed since the monitor was created or last edited: after a
    /// pass the check has shown it fits the target, and the same error is news
    /// about the target instead. A diagnostic's guidance rests on evidence, so
    /// it holds either way, as does a refusal some regions get and others do
    /// not.
    pub advice: Option<CheckAdvice>,
    /// Region ids, sorted, while every failing region is refused and another
    /// gets through. The monitor page swaps in their labels.
    pub refused_regions: Vec<String>,
    /// What the monitor's `error` reads as when every region in view whose
    /// check reached no verdict says the same thing about the host. `None`
    /// when they differ, or when any of them is a fault on the probe's side.
    pub word: Option<&'static str>,
}

impl FailureNote {
    /// `region` narrows the causes to that region's own. The advice is a
    /// statement about the monitor, so it reads every region either way.
    /// `interval` is the monitor's check interval.
    fn fold(
        rows: &[RegionNewest],
        region: Option<&str>,
        at: DateTime<Utc>,
        interval: Duration,
    ) -> Option<Self> {
        // The denominator the status fold votes by: a region that stopped
        // reporting must not freeze its last verdict into the answer.
        let reporting_since = at - Duration::hours(FOLD_LOOKBACK_HOURS);
        let reporting: Vec<&RegionNewest> =
            rows.iter().filter(|r| r.at >= reporting_since).collect();
        let passed = rows.iter().any(|r| r.passed);
        let refused_regions = refused_regions(&reporting, interval);
        let advice =
            CheckAdvice::agreed(reporting.iter().map(|r| {
                CheckAdvice::of(r.error.as_deref(), r.diagnostic.as_ref().map(|d| d.kind))
            }))
            .filter(|advice| advice.hint().is_none() || !passed)
            .or_else(|| {
                (!refused_regions.is_empty())
                    .then_some(CheckAdvice::Hint(CheckHint::RefusedInSomeRegions))
            });

        let in_view: Vec<&RegionNewest> = reporting
            .into_iter()
            .filter(|r| region.is_none_or(|want| r.region == want))
            .collect();
        let mut causes: Vec<FailureCause> = Vec::new();
        for row in in_view.iter().filter(|r| r.status != CheckStatus::Up) {
            let Some(text) = explain_check_error(row.error.as_deref(), row.diagnostic.as_ref())
            else {
                continue;
            };
            match causes.iter_mut().find(|c| c.text == text) {
                Some(cause) => cause.regions += 1,
                None => causes.push(FailureCause { text, regions: 1 }),
            }
        }
        if causes.is_empty() {
            return None;
        }
        let mut words = in_view
            .iter()
            .filter(|r| r.status == CheckStatus::Error)
            .map(|r| status_word(r.status, r.error.as_deref()));
        let word = words
            .next()
            .filter(|first| *first != CheckStatus::Error.as_str())
            .filter(|first| words.all(|w| w == *first));
        causes.sort_by_key(|c| std::cmp::Reverse(c.regions));
        let more_causes = causes.len().saturating_sub(CAUSES_SHOWN);
        causes.truncate(CAUSES_SHOWN);
        Some(Self {
            causes,
            more_causes,
            region_count: in_view.len(),
            advice,
            refused_regions,
            word,
        })
    }
}

/// A pass counts only from a region still reporting alongside the refusals:
/// the last pass of a region gone quiet says nothing about the block. A slow
/// region still gets through, so it neither counts as passing nor breaks the
/// pattern.
fn refused_regions(reporting: &[&RegionNewest], interval: Duration) -> Vec<String> {
    let failing: Vec<&&RegionNewest> = reporting
        .iter()
        .filter(|r| matches!(r.status, CheckStatus::Down | CheckStatus::Error))
        .collect();
    let Some(newest_refusal) = failing.iter().map(|r| r.at).max() else {
        return Vec::new();
    };
    let live_since = newest_refusal - interval * 2;
    let split = reporting
        .iter()
        .any(|r| r.status == CheckStatus::Up && r.at >= live_since)
        && failing
            .iter()
            .all(|r| is_refusal(r.error.as_deref(), r.diagnostic.as_ref().map(|d| d.kind)));
    if !split {
        return Vec::new();
    }
    let mut regions: Vec<String> = failing.iter().map(|r| r.region.clone()).collect();
    regions.sort();
    regions
}

/// `status` is the one the caller shows for the monitor, read now or, for a
/// window with a fixed end, over `lookback`: the span before that end the
/// status was read from, already clamped to what the plan shows. Nothing is
/// read for a status that is not failing. `checked_every` is the rate the
/// monitor runs at once its plan and slowing apply. Best-effort: a failed read
/// costs the note, never the page around it.
pub async fn failure_note(
    results: &dyn ResultsStore,
    org: OrgId,
    target: &Target,
    status: &str,
    region: Option<&str>,
    lookback: Option<ClampedRange>,
    checked_every: std::time::Duration,
) -> Option<FailureNote> {
    if !matches!(status, "down" | "error" | "degraded") {
        return None;
    }
    // Current state is not history browsing, so the plan's window does not
    // apply, and a probe clock a little ahead of ours must not hide its newest
    // run. A fixed window holds nothing past its end, and an edit after that
    // end changed a check it never saw run; earlier edits are not kept, so such
    // a window reads from creation.
    let (floor, at, to, set_up) = match lookback {
        Some(range) => {
            let set_up = if target.updated_at <= range.to {
                target.updated_at
            } else {
                target.created_at
            };
            (range.from, range.to, range.to, set_up)
        }
        None => {
            let now = Utc::now();
            (
                now - Duration::days(SETUP_LOOKBACK_DAYS),
                now,
                now + Duration::minutes(5),
                target.updated_at,
            )
        }
    };
    let since = target.created_at.max(set_up).max(floor);
    let range = ClampedRange::unclamped(TimeRange { from: since, to });
    let rows = results
        .newest_by_region(org, target.id, range)
        .await
        .map_err(|err| tracing::warn!(error = %err, "failure note unavailable"))
        .ok()?;
    let interval =
        Duration::from_std(checked_every).unwrap_or_else(|_| Duration::hours(FOLD_LOOKBACK_HOURS));
    FailureNote::fold(&rows, region, at, interval)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{
        CheckDiagnostic, CheckDiagnosticKind, CheckHint, CheckResult, DiagnosticConfidence,
        EdgeProvider, NOT_RESPONDING, UNREACHABLE,
    };
    use crate::storage::{InMemorySink, ResultSink};
    use uuid::Uuid;

    const SILENT_HOST: CheckAdvice = CheckAdvice::Hint(CheckHint::IcmpNoReply);
    const INTERVAL: Duration = Duration::minutes(1);

    fn region(name: &str, status: CheckStatus, error: Option<&str>) -> RegionNewest {
        RegionNewest {
            region: name.into(),
            at: Utc::now(),
            status,
            error: error.map(str::to_owned),
            diagnostic: None,
            passed: false,
        }
    }

    fn silent(name: &str) -> RegionNewest {
        region(
            name,
            CheckStatus::Down,
            Some("no echo reply from 192.0.2.1 within 3000ms"),
        )
    }

    fn fold(rows: &[RegionNewest]) -> Option<FailureNote> {
        FailureNote::fold(rows, None, Utc::now(), INTERVAL)
    }

    #[test]
    fn regions_failing_alike_share_one_cause_and_a_hint() {
        let note = fold(&[silent("eu"), silent("us")]).unwrap();
        assert_eq!(
            note.causes,
            vec![FailureCause {
                text: "no echo reply from 192.0.2.1 within 3000ms".into(),
                regions: 2
            }]
        );
        assert_eq!(note.region_count, 2);
        assert_eq!(note.advice, Some(SILENT_HOST));
    }

    #[test]
    fn a_region_that_passes_makes_it_a_path_problem() {
        let mut up = region("us", CheckStatus::Up, None);
        up.passed = true;
        let note = fold(&[silent("eu"), up]).unwrap();
        assert_eq!(note.causes.len(), 1);
        assert_eq!(note.region_count, 2);
        assert_eq!(note.advice, None);
    }

    #[test]
    fn regions_failing_differently_list_each_cause_without_a_hint() {
        let refused = region("ap", CheckStatus::Down, Some("connection refused"));
        let note = fold(&[refused, silent("eu"), silent("us")]).unwrap();
        assert_eq!(note.causes[0].regions, 2);
        assert_eq!(note.causes[1].text, "connection refused");
        assert_eq!(note.advice, None);
    }

    #[test]
    fn a_pass_since_setup_retires_the_hint_but_not_the_cause() {
        let mut once_up = silent("eu");
        once_up.passed = true;
        let note = fold(&[once_up, silent("us")]).unwrap();
        assert_eq!(note.causes[0].regions, 2);
        assert_eq!(note.advice, None);
    }

    #[test]
    fn a_region_that_stopped_reporting_does_not_vote() {
        let mut stale = region("ap", CheckStatus::Down, Some("connection refused"));
        stale.at = Utc::now() - Duration::hours(FOLD_LOOKBACK_HOURS + 1);
        let note = fold(&[stale.clone(), silent("eu")]).unwrap();
        assert_eq!(note.region_count, 1);
        assert_eq!(note.advice, Some(SILENT_HOST));

        stale.passed = true;
        let note = fold(&[stale, silent("eu")]).unwrap();
        assert_eq!(
            note.advice, None,
            "a pass anywhere since setup still counts"
        );
    }

    fn blocked(name: &str) -> RegionNewest {
        RegionNewest {
            diagnostic: Some(CheckDiagnostic::access_interference(
                DiagnosticConfidence::High,
                Some(EdgeProvider::Cloudflare),
                Vec::new(),
            )),
            ..region(name, CheckStatus::Down, Some("unexpected status 403"))
        }
    }

    /// The better-evidenced failure must not end up with less help than a
    /// plain 403, which gets the generic hint.
    #[test]
    fn a_diagnosed_block_shows_its_guidance_in_place_of_the_hint() {
        let note = fold(&[blocked("eu"), blocked("us")]).unwrap();
        assert_eq!(
            note.causes[0].text,
            "unexpected status 403 · access-policy block detected at the Cloudflare edge"
        );
        let advice = note.advice.unwrap();
        assert_eq!(
            advice,
            CheckAdvice::Diagnosed(CheckDiagnosticKind::AccessInterference)
        );
        assert_ne!(advice.text(), CheckHint::AccessRefused.text());

        let plain = region("eu", CheckStatus::Down, Some("unexpected status 403"));
        assert_eq!(
            fold(std::slice::from_ref(&plain)).unwrap().advice,
            Some(CheckAdvice::Hint(CheckHint::AccessRefused))
        );
        // One region saw the block page, the other only the status.
        assert_eq!(fold(&[blocked("us"), plain]).unwrap().advice, None);
    }

    /// Evidence holds whatever the monitor's history: this is not setup advice.
    #[test]
    fn a_diagnosed_block_keeps_its_guidance_on_a_monitor_that_has_passed() {
        let mut once_up = blocked("eu");
        once_up.passed = true;
        let note = fold(&[once_up]).unwrap();
        assert_eq!(
            note.advice,
            Some(CheckAdvice::Diagnosed(
                CheckDiagnosticKind::AccessInterference
            ))
        );
    }

    const REFUSED_SOMEWHERE: CheckAdvice = CheckAdvice::Hint(CheckHint::RefusedInSomeRegions);

    fn passing(name: &str) -> RegionNewest {
        RegionNewest {
            passed: true,
            ..region(name, CheckStatus::Up, None)
        }
    }

    #[test]
    fn refused_in_some_regions_while_others_pass_names_them() {
        let rows = [
            blocked("eu"),
            passing("ap"),
            region("us", CheckStatus::Down, Some("unexpected status 403")),
        ];
        let both = vec!["eu".to_owned(), "us".to_owned()];
        let note = fold(&rows).unwrap();
        assert_eq!(note.advice, Some(REFUSED_SOMEWHERE));
        assert_eq!(note.refused_regions, both);

        let narrowed = FailureNote::fold(&rows, Some("eu"), Utc::now(), INTERVAL).unwrap();
        assert_eq!(narrowed.advice, Some(REFUSED_SOMEWHERE));
        assert_eq!(
            narrowed.refused_regions, both,
            "a statement about the monitor"
        );
    }

    #[test]
    fn a_region_failing_another_way_is_not_a_regional_block() {
        let note = fold(&[blocked("eu"), passing("ap"), silent("us")]).unwrap();
        assert_eq!(note.advice, None);
        assert!(note.refused_regions.is_empty());

        let note = fold(&[blocked("eu"), blocked("us")]).unwrap();
        assert!(note.refused_regions.is_empty(), "nowhere gets through");
    }

    #[test]
    fn a_pass_from_a_region_gone_quiet_does_not_make_a_block_regional() {
        let mut quiet = passing("ap");
        quiet.at = Utc::now() - INTERVAL * 3;
        let note = fold(&[blocked("eu"), blocked("us"), quiet.clone()]).unwrap();
        assert!(note.refused_regions.is_empty());
        assert_eq!(note.advice, None);

        quiet.at = Utc::now() - INTERVAL;
        let note = fold(&[blocked("eu"), blocked("us"), quiet]).unwrap();
        assert_eq!(note.advice, Some(REFUSED_SOMEWHERE));
    }

    #[test]
    fn a_slow_region_neither_passes_nor_breaks_a_regional_block() {
        let slow = region("ap", CheckStatus::Degraded, Some("slow response"));
        let note = fold(&[blocked("eu"), slow.clone(), passing("us")]).unwrap();
        assert_eq!(note.refused_regions, vec!["eu".to_owned()]);
        assert!(
            fold(&[blocked("eu"), slow])
                .unwrap()
                .refused_regions
                .is_empty()
        );
    }

    #[test]
    fn a_region_filter_narrows_causes_and_leaves_the_advice_alone() {
        let rows = [silent("eu"), silent("us")];
        let note = FailureNote::fold(&rows, Some("eu"), Utc::now(), INTERVAL).unwrap();
        assert_eq!(note.region_count, 1);
        assert_eq!(note.causes[0].regions, 1);
        assert_eq!(note.advice, Some(SILENT_HOST));
    }

    #[test]
    fn regions_that_could_not_connect_read_unreachable() {
        let reset = region("eu", CheckStatus::Error, Some("tls handshake reset"));
        let refused = region("us", CheckStatus::Error, Some("connection refused"));
        assert_eq!(
            fold(&[reset.clone(), refused]).unwrap().word,
            Some(UNREACHABLE)
        );

        let internal = region(
            "ap",
            CheckStatus::Error,
            Some("flow engine not configured on this node"),
        );
        assert_eq!(fold(&[reset.clone(), internal.clone()]).unwrap().word, None);
        assert_eq!(fold(&[internal, reset]).unwrap().word, None);
        assert_eq!(fold(&[silent("eu")]).unwrap().word, None);
    }

    /// A host refusing one region and hanging on another is doing two
    /// different things, and neither word covers both.
    #[test]
    fn regions_failing_the_host_differently_agree_on_no_word() {
        let refused = region("eu", CheckStatus::Error, Some("connection refused"));
        let quiet = region("us", CheckStatus::Error, Some("no response"));
        assert_eq!(
            fold(std::slice::from_ref(&quiet)).unwrap().word,
            Some(NOT_RESPONDING)
        );
        assert_eq!(fold(&[refused, quiet]).unwrap().word, None);
    }

    #[test]
    fn a_breaker_skip_keeps_the_failure_it_repeats() {
        let timeout = CheckResult::error(Uuid::nil(), Uuid::nil(), "connect timeout");
        let skipped = timeout.repeated_by_breaker();
        let rows = [
            region("eu", CheckStatus::Error, timeout.error.as_deref()),
            region("us", CheckStatus::Error, skipped.error.as_deref()),
        ];
        assert_eq!(fold(&rows).unwrap().word, Some(UNREACHABLE));
    }

    fn result(target: &Target, ago: Duration, error: Option<&str>) -> CheckResult {
        let mut result = CheckResult::error(target.id, Uuid::nil(), error.unwrap_or_default());
        result.timestamp = Utc::now() - ago;
        match error {
            Some(_) => result.status = CheckStatus::Down,
            None => {
                result.status = CheckStatus::Up;
                result.error = None;
            }
        }
        result
    }

    const SILENCE: Option<&str> = Some("no echo reply from 192.0.2.1 within 3000ms");

    async fn note_for(
        target: &Target,
        status: &str,
        results: &[CheckResult],
    ) -> Option<FailureNote> {
        let sink = InMemorySink::new();
        sink.write_batch(results).await.unwrap();
        failure_note(
            &sink,
            OrgId(Uuid::nil()),
            target,
            status,
            None,
            None,
            target.interval,
        )
        .await
    }

    fn monitor(created: Duration, edited: Duration) -> Target {
        let mut target = Target::sample(std::time::Duration::from_secs(60));
        target.created_at = Utc::now() - created;
        target.updated_at = Utc::now() - edited;
        target
    }

    #[tokio::test]
    async fn only_a_failing_status_is_explained() {
        let target = monitor(Duration::hours(1), Duration::hours(1));
        let failing = [result(&target, Duration::minutes(1), SILENCE)];
        for status in ["up", "", "waiting", "late"] {
            assert_eq!(note_for(&target, status, &failing).await, None, "{status}");
        }
        for status in ["down", "error", "degraded"] {
            let note = note_for(&target, status, &failing).await;
            assert_eq!(note.unwrap().advice, Some(SILENT_HOST), "{status}");
        }
    }

    #[tokio::test]
    async fn a_pass_counts_only_since_the_last_edit() {
        let target = monitor(Duration::days(30), Duration::hours(1));
        let before_edit = [
            result(&target, Duration::hours(2), None),
            result(&target, Duration::minutes(30), SILENCE),
        ];
        let note = note_for(&target, "down", &before_edit).await.unwrap();
        assert_eq!(note.advice, Some(SILENT_HOST));

        let after_edit = [
            result(&target, Duration::minutes(50), None),
            result(&target, Duration::minutes(10), SILENCE),
        ];
        let note = note_for(&target, "down", &after_edit).await.unwrap();
        assert_eq!(note.advice, None);
        assert_eq!(note.causes.len(), 1);
    }

    #[tokio::test]
    async fn a_pass_older_than_the_lookback_no_longer_counts() {
        let target = monitor(Duration::days(30), Duration::days(30));
        let recent = Duration::days(SETUP_LOOKBACK_DAYS - 1);
        let old = Duration::days(SETUP_LOOKBACK_DAYS + 1);
        for (passed, advice) in [(recent, None), (old, Some(SILENT_HOST))] {
            let results = [
                result(&target, passed, None),
                result(&target, Duration::minutes(1), SILENCE),
            ];
            let note = note_for(&target, "down", &results).await.unwrap();
            assert_eq!(note.advice, advice, "pass {passed} ago");
        }
    }

    /// The edit's timestamp comes from another clock, which may run a little
    /// ahead: the edit still hides what came before it.
    #[tokio::test]
    async fn an_edit_stamped_ahead_of_our_clock_still_hides_the_rows_before_it() {
        let mut target = monitor(Duration::days(2), Duration::zero());
        target.updated_at = Utc::now() + Duration::seconds(2);
        let failing = [result(&target, Duration::minutes(1), SILENCE)];
        assert_eq!(note_for(&target, "down", &failing).await, None);
    }

    /// A window with a fixed end reads its status as of that end, so the note
    /// explains the failure then: not a later check, not one an edit since has
    /// hidden, and nothing from before what the plan shows.
    #[tokio::test]
    async fn a_fixed_window_explains_the_failure_at_its_end() {
        let target = monitor(Duration::days(2), Duration::hours(1));
        let end = Utc::now() - Duration::hours(2);
        let mut then = CheckResult::error(target.id, Uuid::nil(), "body timeout");
        then.timestamp = end - Duration::hours(1);
        let mut just_after = CheckResult::error(target.id, Uuid::nil(), "connection refused");
        just_after.timestamp = end + Duration::minutes(2);
        let mut latest = just_after.clone();
        latest.timestamp = Utc::now() - Duration::minutes(1);
        let sink = InMemorySink::new();
        sink.write_batch(&[then, just_after, latest]).await.unwrap();
        let read = |lookback| {
            failure_note(
                &sink,
                OrgId(Uuid::nil()),
                &target,
                "error",
                None,
                lookback,
                target.interval,
            )
        };
        assert_eq!(read(None).await.unwrap().word, Some(UNREACHABLE));
        let lookback = ClampedRange::unclamped(TimeRange {
            from: end - Duration::days(SETUP_LOOKBACK_DAYS),
            to: end,
        });
        let past = read(Some(lookback))
            .await
            .expect("the edit since keeps no row out");
        assert_eq!(past.word, None);
        let clamped = ClampedRange::unclamped(TimeRange {
            from: end - Duration::minutes(30),
            to: end,
        });
        assert_eq!(read(Some(clamped)).await, None, "past the plan's floor");
        assert_eq!(
            past.causes[0].text,
            explain_check_error(Some("body timeout"), None).unwrap()
        );
    }

    #[test]
    fn nothing_failing_is_no_note() {
        assert_eq!(fold(&[region("eu", CheckStatus::Up, None)]), None);
        assert_eq!(fold(&[]), None);
    }

    #[test]
    fn causes_past_the_cap_fold_into_a_count() {
        let rows: Vec<RegionNewest> = ["a", "b", "c", "d"]
            .iter()
            .map(|n| {
                region(
                    n,
                    CheckStatus::Down,
                    Some(&format!("unexpected status 50{n}")),
                )
            })
            .collect();
        let note = fold(&rows).unwrap();
        assert_eq!(note.causes.len(), CAUSES_SHOWN);
        assert_eq!(note.more_causes, 1);
    }
}
