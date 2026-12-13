//! Builders the writer's tests share.

use chrono::TimeZone;

use super::*;

pub(super) fn ts(base: DateTime<Utc>, secs: i64) -> DateTime<Utc> {
    base + ChronoDuration::seconds(secs)
}

pub(super) fn result(target_id: Uuid, when: DateTime<Utc>, status: CheckStatus) -> CheckOutcome {
    CheckOutcome {
        target_id,
        timestamp: when,
        status,
        error: None,
        diagnostic: None,
    }
}

pub(super) fn mbase() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap()
}
