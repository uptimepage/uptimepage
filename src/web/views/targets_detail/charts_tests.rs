//! The KPI tiles' trend: the spark, and deltas against the window before.

use super::charts::{KpiInputs, build_kpi_trend};
use super::*;
use crate::domain::metrics::AvailabilityBucket;
use crate::storage::{ClampedRange, UptimeStats};

fn kpi_ranges() -> (ClampedRange, ClampedRange) {
    let base = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    let range = ClampedRange::unclamped(TimeRange {
        from: base,
        to: base + Duration::hours(1),
    });
    let prior = ClampedRange::unclamped(TimeRange {
        from: base - Duration::hours(1),
        to: base,
    });
    (range, prior)
}

fn stats(total: u64, up: u64, down: u64, error: u64, pct: f64) -> UptimeStats {
    UptimeStats {
        total,
        up,
        down,
        degraded: 0,
        error,
        uptime_pct: Some(pct),
    }
}

fn trend(
    current: &UptimeStats,
    prior: &UptimeStats,
    avail: &[AvailabilityBucket],
    range: ClampedRange,
    prior_range: ClampedRange,
    confirmed: bool,
) -> KpiTrend {
    build_kpi_trend(KpiInputs {
        current,
        prior,
        cur_incidents: &[],
        prior_incidents: &[],
        avail,
        range,
        prior_range,
        spark_bucket_seconds: 60,
        confirmed,
    })
}

fn one_bucket(range: ClampedRange, total: u64, up: u64) -> [AvailabilityBucket; 1] {
    [AvailabilityBucket {
        bucket_ts: range.from.timestamp(),
        total,
        up,
    }]
}

#[test]
fn build_kpi_trend_deltas_vs_prior() {
    let (range, prior_range) = kpi_ranges();
    let avail = one_bucket(range, 100, 99);
    let kpi = trend(
        &stats(100, 99, 1, 0, 99.0),
        &stats(100, 95, 3, 2, 95.0),
        &avail,
        range,
        prior_range,
        false,
    );
    assert!(!kpi.spark_path.is_empty());
    assert_eq!(kpi.uptime_delta.unwrap().body, "+4.00 pp");
    assert_eq!(kpi.up_delta.unwrap().body, "+4");
    assert_eq!(kpi.down_delta.unwrap().body, "-2");
    assert_eq!(kpi.error_delta.unwrap().body, "-2");
}

#[test]
fn build_kpi_trend_no_prior_keeps_spark_drops_deltas() {
    let (range, prior_range) = kpi_ranges();
    let avail = one_bucket(range, 100, 99);
    let kpi = trend(
        &stats(100, 99, 1, 0, 99.0),
        &stats(0, 0, 0, 0, 0.0),
        &avail,
        range,
        prior_range,
        false,
    );
    assert!(!kpi.spark_path.is_empty());
    assert!(kpi.uptime_delta.is_none());
    assert!(kpi.up_delta.is_none());
}

#[test]
fn build_kpi_trend_empty_current_drops_deltas() {
    let (range, prior_range) = kpi_ranges();
    let avail = one_bucket(range, 0, 0);
    // No samples this window: an empty current must not read as -100pp.
    let kpi = trend(
        &stats(0, 0, 0, 0, 0.0),
        &stats(100, 95, 3, 2, 95.0),
        &avail,
        range,
        prior_range,
        false,
    );
    assert!(kpi.uptime_delta.is_none());
    assert!(kpi.up_delta.is_none());
}

#[test]
fn build_kpi_trend_truncated_prior_drops_deltas() {
    let base = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    let range = ClampedRange::unclamped(TimeRange {
        from: base,
        to: base + Duration::hours(1),
    });
    // Prior shortened by the retention floor (30m vs the 1h current).
    let prior_range = ClampedRange::unclamped(TimeRange {
        from: base - Duration::minutes(30),
        to: base,
    });
    let avail = one_bucket(range, 100, 99);
    let kpi = trend(
        &stats(100, 99, 1, 0, 99.0),
        &stats(50, 48, 1, 1, 96.0),
        &avail,
        range,
        prior_range,
        false,
    );
    assert!(!kpi.spark_path.is_empty());
    assert!(
        kpi.up_delta.is_none(),
        "skewed unequal-window counts dropped"
    );
}

#[test]
fn confirmed_spark_decomposes_headline_not_raw_ratio() {
    let (range, prior_range) = kpi_ranges();
    // Raw bucket reads 50% up, but no confirmed incident overlaps it.
    let avail = one_bucket(range, 100, 50);
    let current = stats(100, 50, 50, 0, 50.0);
    let prior = stats(100, 100, 0, 0, 100.0);
    let confirmed = trend(&current, &prior, &avail, range, prior_range, true);
    let raw = trend(&current, &prior, &avail, range, prior_range, false);
    assert_ne!(confirmed.spark_path, raw.spark_path);
    // Confirmed: flat at the top (no incident → 100%). Raw: mid (50%).
    assert!(
        confirmed.spark_path.ends_with(" 0.0"),
        "confirmed flat-top: {}",
        confirmed.spark_path
    );
    assert!(
        raw.spark_path.ends_with(" 11.0"),
        "raw 50% mid: {}",
        raw.spark_path
    );
}
