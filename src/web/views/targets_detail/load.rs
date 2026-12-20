use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use moka::future::Cache;
use uuid::Uuid;

use crate::app::AppState;
use crate::domain::{CheckResult, CheckStatus, Incident, OrgId, Target, status_word};
use crate::storage::{ClampedRange, TimeRange};
use crate::targets::{FailureNote, failure_note};
use crate::templates::format::fmt_ts;
use crate::web::error::{WebError, WebResult};
use crate::web::views::region_display::labeled_regions;

use super::charts::{
    KpiInputs, SPARK_SEGMENTS, bucket_counts, build_kpi_trend, confirmed_uptime_pct,
    status_segments,
};
use super::rows::{IncidentRow, KpiTrend, PingTally, ResultRow, StatusSeg, UptimeStatsView};
use super::{INCIDENTS_PAGE_LIMIT, RESULTS_PAGE_LIMIT, resolve_window, wider_status_window};

// Confirmed incidents over the longest window (90d) are few; this bounds the
// downtime read without truncating a realistic count.
const CONFIRMED_UPTIME_INCIDENT_CAP: usize = 2000;

// Decoupled from the user's chart range so the header badge reflects the
// monitor's actual current state, not "no data" when the user picked 1h
// but the last check was 2h ago.
pub(super) const LAST_RESULT_WINDOW_DAYS: i64 = 7;

/// Open incidents for this monitor. Counted, never inferred from the last
/// check: a monitor that fails once and recovers opens no incident, so
/// inferring would badge a tab with nothing in it. That accuracy costs one
/// indexed round trip per render, which the inferred version deliberately
/// avoided — worth it only because the inferred answer was wrong often enough
/// to send readers to an empty tab. A store error reads as 0, so the banner
/// hedges rather than asserting an incident it could not confirm.
pub(crate) async fn ongoing_for_target(state: &AppState, org: OrgId, target_id: Uuid) -> usize {
    state
        .incident_narration_store
        .count_ongoing_for_target(org, target_id)
        .await
        .unwrap_or(0) as usize
}

/// Names the rows with the titles operators gave them and the group incidents
/// they are part of. Only the operator page calls this: both are internal and
/// never reach a shared view. A failed lookup leaves the rows without them
/// rather than failing the page.
pub(super) async fn attach_titles(state: &AppState, org: OrgId, rows: &mut [IncidentRow]) {
    if rows.is_empty() {
        return;
    }
    let ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
    let store = &state.incident_narration_store;
    let (mut titles, mut parts) = match tokio::try_join!(
        store.titles(org, &ids),
        store.group_parts(org, &ids)
    ) {
        Ok(found) => found,
        Err(err) => {
            tracing::warn!(error = %err, "incident titles unavailable, listing rows without them");
            return;
        }
    };
    for row in rows {
        row.title = titles.remove(&row.id).unwrap_or_default();
        row.part_of = parts.remove(&row.id);
    }
}

/// Failures that never became an incident. Without them named, an empty
/// incidents tab reads as "nothing happened" beside an uptime card that agrees.
pub struct UnconfirmedFailures {
    pub failures: u64,
    pub transitions: u64,
    /// Regions that saw at least one failure, worst first.
    pub regions: Vec<String>,
    pub confirmations: u32,
    /// Regions that must agree, over the regions that reported — the same
    /// denominator the incident writer applies.
    pub quorum: usize,
    pub region_count: usize,
}

impl UnconfirmedFailures {
    /// `None` when there is nothing to explain.
    pub(super) fn new(
        flaps: &[crate::storage::traits::RegionFlaps],
        catalog: &[crate::storage::RegionOption],
        confirmations: u32,
        policy: crate::domain::RegionIncidentPolicy,
    ) -> Option<Self> {
        let failures: u64 = flaps.iter().map(|f| f.failures).sum();
        if failures == 0 {
            return None;
        }
        let mut failing: Vec<&crate::storage::traits::RegionFlaps> =
            flaps.iter().filter(|f| f.failures > 0).collect();
        failing.sort_by_key(|f| std::cmp::Reverse(f.failures));
        let region_count = flaps.len().max(1);
        Some(Self {
            failures,
            transitions: flaps.iter().map(|f| f.transitions).sum(),
            regions: failing
                .into_iter()
                .map(|f| {
                    catalog
                        .iter()
                        .find(|c| c.id == f.region)
                        .map(crate::web::views::region_display::region_label)
                        .unwrap_or_else(|| f.region.clone())
                })
                .collect(),
            confirmations,
            quorum: policy.required(region_count),
            region_count,
        })
    }
}

/// Whether an incident on this monitor would reach anybody. Mirrors the paging
/// path in `escalation::engine`: an effective policy (the monitor's own or the
/// org default) wins, and without one the bound channels are the only route.
/// A store error reads as "someone is reachable" so a failed lookup never
/// accuses a monitor that in fact alerts fine.
pub(super) async fn alerts_nobody(state: &AppState, org: OrgId, target: &Target) -> bool {
    // Settling this first is one indexed lookup against a read of every
    // channel in the org.
    match state
        .escalation_policy_store
        .resolve_for_target(org, target.id)
        .await
    {
        Ok(Some(_)) | Err(_) => return false,
        Ok(None) => {}
    }
    !binds_a_live_channel(state, org, target).await
}

/// A channel pages only while it is there and able to deliver; the sweep
/// skips the rest, so counting a dead one as coverage would hide the very
/// monitor this warning exists for.
async fn binds_a_live_channel(state: &AppState, org: OrgId, target: &Target) -> bool {
    // One read, not one per candidate: the binding and the tag rule are both
    // answered from the same rows.
    let Ok(channels) = state.notification_channel_store.list(org).await else {
        return true;
    };
    let folded: Vec<String> = target.tags.iter().map(|t| t.to_lowercase()).collect();
    channels.iter().any(|c| {
        c.can_deliver()
            && (target.alerts.iter().any(|b| b.channel_id == c.id)
                || crate::domain::matches_folded(&c.auto_bind_tags, &folded))
    })
}

/// Best-effort: a failed read costs the flap column, never the page.
pub(super) async fn flaps_by_region(
    state: &AppState,
    org: OrgId,
    target_id: Uuid,
) -> std::collections::HashMap<String, u64> {
    load_flaps(state, org, target_id)
        .await
        .into_iter()
        .map(|f| (f.region, f.transitions))
        .collect()
}

/// Flaps always cover this window, whatever range or region the page is showing:
/// the label is fixed, so the number behind it has to be. Also caps the raw read
/// a 30d page would otherwise widen — measured on the busiest production
/// monitor, 24h costs 17 ms against 233 ms for 30d.
pub(super) const FLAP_WINDOW_HOURS: i64 = 24;

pub(super) async fn load_flaps(
    state: &AppState,
    org: OrgId,
    target_id: Uuid,
) -> Vec<crate::storage::traits::RegionFlaps> {
    let to = Utc::now();
    let window = TimeRange {
        from: to - chrono::Duration::hours(FLAP_WINDOW_HOURS),
        to,
    };
    let Ok(clamped) = state.quotas.clamp_raw(org, window).await else {
        return Vec::new();
    };
    state
        .results_store
        .flap_counts(org, target_id, clamped)
        .await
        .unwrap_or_default()
}

/// Snapshot of the per-target live region: uptime stats + recent rows +
/// last-seen status. Cached in `LiveDataCache` for 5s; both
/// the full-page detail view and the htmx live-partial poll read from
/// it so a burst of either kind collapses to one CH round-trip. Inner
/// fields are `Arc` so a cache hit clones a pointer instead of the
/// full row vector + uptime struct per request.
pub struct LiveData {
    pub uptime: Arc<UptimeStatsView>,
    pub kpi: Arc<KpiTrend>,
    /// Recent rows for the public share page's results table. The owner detail
    /// dropped its table for the ribbon, but both surfaces share this loader.
    pub result_rows: Arc<[ResultRow]>,
    pub results_has_more: bool,
    /// What the status reads as: an `error` the target caused says what the
    /// target did, by [`reads_as`].
    pub last_status: &'static str,
    /// Why `last_status` is failing, read as of the same moment, so a cache hit
    /// carries it too and the banner agrees with the badge.
    pub failure: Option<FailureNote>,
    pub last_at_iso: Arc<str>,
    /// Per-bucket status strip over the window; drives the timeline under the header.
    pub segments: Arc<[StatusSeg]>,
    /// `None` for the kinds nobody pings.
    pub pings: Option<PingTally>,
}

/// Keyed on the monitor's last edit too: the failure note's setup hint reads
/// it, and an edit must not be answered from the entry it just made wrong.
pub type LiveDataCache = Cache<(OrgId, Uuid, DateTime<Utc>, &'static str), Arc<LiveData>>;

pub fn live_data_cache() -> LiveDataCache {
    // ~10k targets x 4 range presets; only viewed targets land here.
    Cache::builder()
        .time_to_live(std::time::Duration::from_secs(5))
        .max_capacity(40_000)
        .build()
}

#[derive(Clone, Copy)]
pub struct CustomWindow {
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
}

/// Cached front door for [`load_live_data`]. Returns a moka-shared
/// `Arc<LiveData>` keyed on `(org, target_id, updated_at, range_key)`. Preset
/// ranges are cached for 5s; ad-hoc `from`/`to` windows skip the cache
/// (one-off queries shouldn't pollute the shared bucket). Both the
/// full-page `index` and the htmx `live_partial` go through here so a
/// burst of either request type collapses to a single CH round-trip.
pub(crate) async fn load_live_data_cached(
    state: &AppState,
    cache: &LiveDataCache,
    org: OrgId,
    target: &Target,
    range_key: &'static str,
    custom: CustomWindow,
    region: Option<&str>,
) -> WebResult<Arc<LiveData>> {
    let CustomWindow {
        from: custom_from,
        to: custom_to,
    } = custom;
    // A region-filtered view skips the shared cache (selection is rare, not
    // worth widening the key) — same call as the custom-window path.
    let cacheable = custom_from.is_none() && custom_to.is_none() && region.is_none();
    let load = async {
        let (from, to) = resolve_window(range_key, custom_from, custom_to);
        load_live_data(state, org, target, from, to, custom_to.is_some(), region)
            .await
            .map(Arc::new)
    };
    if cacheable {
        cache
            .try_get_with((org, target.id, target.updated_at, range_key), load)
            .await
            .map_err(WebError::from_shared)
    } else {
        load.await
    }
}

/// Cheapest possible read of "what status is this monitor in right
/// now?" — one row from the last [`LAST_RESULT_WINDOW_DAYS`] days.
/// Used by the incidents tab so the header badge doesn't require the
/// full uptime + recent-results scan `load_live_data` performs.
async fn latest_result(
    state: &AppState,
    org: OrgId,
    target_id: Uuid,
    window: TimeRange,
) -> WebResult<Option<CheckResult>> {
    // Current-status badge, not history browsing — exempt from the plan clamp.
    Ok(state
        .results_store
        .list_results(org, target_id, ClampedRange::unclamped(window), 1, 0, None)
        .await?
        .into_iter()
        .next())
}

// Shared "what does the live detail region show?" loader. The full-page
// `index` handler enriches it with chrome (range options, config JSON,
// header strings); the `live_partial` handler returns it as-is for htmx
// polling. Keeping the query graph in one place keeps the partial
// byte-identical to the section the full page renders.
async fn load_live_data(
    state: &AppState,
    org: OrgId,
    target: &Target,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    fixed_end: bool,
    region: Option<&str>,
) -> WebResult<LiveData> {
    let target_id = target.id;
    let passive = target.check.is_passive();
    // Cap `to` at now: a monitor has no future samples, and an unbounded `to`
    // would let the span (hence the spark series length) grow without limit.
    let time_range = state
        .quotas
        .clamp_raw(
            org,
            TimeRange {
                from,
                to: to.min(Utc::now()),
            },
        )
        .await?;
    let span = time_range.to - time_range.from;
    let prior_range = state
        .quotas
        .clamp_raw(
            org,
            TimeRange {
                from: time_range.from - span,
                to: time_range.from,
            },
        )
        .await?;
    // A fixed end is history browsing: the status read as of it, and the note
    // beside it, go through the plan's clamp like the rest of the window.
    let fixed_lookback = if fixed_end {
        Some(
            state
                .quotas
                .clamp_raw(org, status_window(time_range.inner().to))
                .await?,
        )
    } else {
        None
    };
    let spark_bucket_seconds = state.results_store.bucket_width(
        org,
        time_range.from,
        (span.num_seconds() / SPARK_SEGMENTS).max(60) as u32,
    );
    // Confirmed downtime drives uptime only for the all-regions view; a region
    // filter keeps the raw per-region sample rate and needs no incident reads.
    let confirmed = region.is_none();

    let (mut uptime, mut results, avail, prior, cur_incidents, prior_incidents, pings, folded) = tokio::try_join!(
        state
            .results_store
            .uptime(org, target_id, time_range, region),
        state.results_store.list_results(
            org,
            target_id,
            time_range,
            RESULTS_PAGE_LIMIT + 1,
            0,
            region
        ),
        state.results_store.availability_buckets(
            org,
            target_id,
            time_range,
            spark_bucket_seconds,
            region
        ),
        state
            .results_store
            .uptime(org, target_id, prior_range, region),
        confirmed_incidents(state, org, target_id, time_range, confirmed),
        confirmed_incidents(state, org, target_id, prior_range, confirmed),
        // Commentary: losing it must not lose the page.
        async {
            if !passive {
                return Ok(None);
            }
            Ok(Some(
                match state
                    .results_store
                    .heartbeat_ping_count(org, target_id, time_range)
                    .await
                {
                    Ok(Some(n)) => PingTally::Counted(n),
                    Ok(None) => PingTally::Unavailable,
                    Err(err) => {
                        tracing::warn!(error = %err, "heartbeat ping count unavailable");
                        PingTally::Unavailable
                    }
                },
            ))
        },
        async {
            let window = fixed_lookback.map_or_else(
                || status_window(time_range.inner().to),
                |range| range.inner(),
            );
            Ok(current_status(state, org, target, window, region).await)
        },
    )?;
    if confirmed && uptime.total > 0 {
        uptime.uptime_pct = Some(confirmed_uptime_pct(&cur_incidents, time_range));
    }
    let kpi = build_kpi_trend(KpiInputs {
        current: &uptime,
        prior: &prior,
        cur_incidents: &cur_incidents,
        prior_incidents: &prior_incidents,
        avail: &avail,
        range: time_range,
        prior_range,
        spark_bucket_seconds,
        confirmed,
    });
    // The strip shows raw per-bucket check outcomes so short error/degraded
    // patches stay visible, even when they never breached the incident
    // threshold the confirmed headline uptime is measured against. Empty
    // buckets read as grey gaps, not green.
    let segments: Arc<[StatusSeg]> = status_segments(
        &bucket_counts(&avail, time_range, spark_bucket_seconds),
        time_range,
        spark_bucket_seconds,
    )
    .into();
    let results_has_more = results.len() > RESULTS_PAGE_LIMIT;
    if results_has_more {
        results.truncate(RESULTS_PAGE_LIMIT);
    }

    // Last-known status when the window is empty — current-status, not history.
    let latest_outside_window = if results.is_empty()
        && let Some(window) = wider_status_window(from, to)
    {
        let window = if fixed_end {
            state.quotas.clamp_raw(org, window).await?
        } else {
            ClampedRange::unclamped(window)
        };
        state
            .results_store
            .list_results(org, target_id, window, 1, 0, region)
            .await?
            .into_iter()
            .next()
    } else {
        None
    };
    let latest_for_badge = results.first().or(latest_outside_window.as_ref());
    let last_status = folded
        .map(CheckStatus::as_str)
        .or(latest_for_badge.map(|r| r.status.as_str()))
        .unwrap_or("");
    let row_word = latest_for_badge.map(|r| status_word(r.status, r.error.as_deref()));
    let last_at_iso: Arc<str> = latest_for_badge
        .map(|r| fmt_ts(r.timestamp))
        .unwrap_or_default()
        .into();
    let result_rows: Arc<[ResultRow]> = results
        .into_iter()
        .map(ResultRow::from)
        .collect::<Vec<_>>()
        .into();
    let failure =
        labeled_failure_note(state, org, target, last_status, region, fixed_lookback).await;
    let last_status = reads_as(last_status, folded.is_some(), failure.as_ref(), row_word);

    Ok(LiveData {
        uptime: Arc::new(uptime.into()),
        kpi: Arc::new(kpi),
        result_rows,
        results_has_more,
        last_status,
        failure,
        last_at_iso,
        segments,
        pings,
    })
}

/// [`failure_note`] with its refused regions as the page labels them.
async fn labeled_failure_note(
    state: &AppState,
    org: OrgId,
    target: &Target,
    status: &str,
    region: Option<&str>,
    lookback: Option<ClampedRange>,
) -> Option<FailureNote> {
    let mut note = failure_note(
        state.results_store.as_ref(),
        org,
        target,
        status,
        region,
        lookback,
        crate::quotas::effective_interval(&state.quotas, org, target).await,
    )
    .await?;
    if !note.refused_regions.is_empty() {
        let catalog = state.regions_detailed().await.unwrap_or_default();
        note.refused_regions = labeled_regions(&catalog, std::mem::take(&mut note.refused_regions))
            .into_iter()
            .map(|r| r.label)
            .collect();
    }
    Some(note)
}

/// The badge's window: current status as of `to`, whatever history range the
/// page shows, so a region checked less often than the range still votes.
fn status_window(to: DateTime<Utc>) -> TimeRange {
    TimeRange {
        from: to - Duration::days(LAST_RESULT_WINDOW_DAYS),
        to,
    }
}

/// What the badge's status reads as. A fold across regions reads the word its
/// failing regions agree on, from the note, and `error` without one: the
/// newest row is one region and cannot speak for the rest. A single stored
/// result the badge fell back to reads its own word, since the note lets go of
/// a result the fold has stopped counting.
pub(super) fn reads_as(
    status: &'static str,
    folded: bool,
    note: Option<&FailureNote>,
    row_word: Option<&'static str>,
) -> &'static str {
    if status != CheckStatus::Error.as_str() {
        return status;
    }
    let word = if folded {
        note.and_then(|n| n.word)
    } else {
        row_word
    };
    word.unwrap_or(status)
}

/// A region-filtered view shows that region's own results, so the badge above
/// them must not fold across the regions it is hiding.
async fn current_status(
    state: &AppState,
    org: OrgId,
    target: &Target,
    range: TimeRange,
    region: Option<&str>,
) -> Option<CheckStatus> {
    if region.is_some() {
        return None;
    }
    crate::targets::folded_status_of(state.results_store.as_ref(), org, range, target).await
}

/// Confirmed incidents for the downtime read, or an empty vec (no DB hit) when
/// the view is region-filtered and uses the raw rate instead. Kept separate so
/// `load_live_data` can fan out current + prior reads in one `try_join`.
async fn confirmed_incidents(
    state: &AppState,
    org: OrgId,
    target_id: Uuid,
    range: ClampedRange,
    confirmed: bool,
) -> crate::error::Result<Vec<Incident>> {
    if !confirmed {
        return Ok(Vec::new());
    }
    state
        .incident_narration_store
        .list_for_target(
            org,
            target_id,
            range.inner(),
            CONFIRMED_UPTIME_INCIDENT_CAP,
            0,
            false,
        )
        .await
}

/// The incidents-tab data for one monitor: the header badge's live status, the
/// page of incident rows, and the derived ongoing count. Loaded by
/// [`load_incidents_data`] so the operator incidents page and the public share
/// view render the same dataset from one query graph.
pub(crate) struct IncidentsData {
    pub last_status: &'static str,
    pub failure: Option<FailureNote>,
    pub last_at_iso: String,
    pub rows: Vec<IncidentRow>,
    pub has_more: bool,
    pub ongoing_count: usize,
}

/// Load the incidents tab's dataset for `(org, target_id)` over `time_range`
/// from the confirmed materialised incidents.
pub(crate) async fn load_incidents_data(
    state: &AppState,
    org: OrgId,
    target: &Target,
    time_range: TimeRange,
) -> WebResult<IncidentsData> {
    let target_id = target.id;
    let range = state.quotas.clamp_raw(org, time_range).await?;
    // The incidents tab needs only the badge's `last_status` from the live
    // region — not the uptime stats or 60 recent rows. Probe one row instead of
    // running the full live loader; a 90d preset would otherwise scan the entire
    // window for the same single field.
    let now_window = status_window(Utc::now());
    let (latest, mut incidents, folded) = tokio::try_join!(
        latest_result(state, org, target_id, now_window),
        async {
            state
                .incident_narration_store
                .list_for_target(
                    org,
                    target_id,
                    range.inner(),
                    INCIDENTS_PAGE_LIMIT + 1,
                    0,
                    false,
                )
                .await
                .map_err(WebError::from)
        },
        async { Ok(current_status(state, org, target, now_window, None).await) },
    )?;
    let raw_status = latest.as_ref().map_or("", |r| r.status.as_str());
    let last_at_iso = latest
        .as_ref()
        .map(|r| fmt_ts(r.timestamp))
        .unwrap_or_default();
    let last_status = folded.map_or(raw_status, CheckStatus::as_str);
    let failure = labeled_failure_note(state, org, target, last_status, None, None).await;
    let row_word = latest
        .as_ref()
        .map(|r| status_word(r.status, r.error.as_deref()));
    let last_status = reads_as(last_status, folded.is_some(), failure.as_ref(), row_word);

    let has_more = incidents.len() > INCIDENTS_PAGE_LIMIT;
    if has_more {
        incidents.truncate(INCIDENTS_PAGE_LIMIT);
    }
    // Counted org-wide for the monitor, not from the page above it: an open
    // incident that started before the selected window is still open now.
    let ongoing_count = ongoing_for_target(state, org, target_id).await;

    Ok(IncidentsData {
        last_status,
        failure,
        last_at_iso,
        rows: incidents.into_iter().map(IncidentRow::from).collect(),
        has_more,
        ongoing_count,
    })
}
