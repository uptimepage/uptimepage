use uuid::Uuid;

use crate::config::EscalationConfig;
use crate::domain::{
    ExternalId, IncidentState, Linked, LinkedApp, NewIncidentNotification, NotificationReason,
    NotificationStatus, OrgId, UserId,
};
use crate::storage::{Actor, AppPress};

/// What the alert that starts damping a flapping monitor tells the
/// recipient, so alerts going quiet is never a surprise.
pub(crate) fn flap_note(cfg: &EscalationConfig) -> String {
    format!(
        "Flapping: {} failures in {}m, further alerts held unless an outage lasts {}m.",
        cfg.flap_max_opens,
        cfg.flap_window_secs.div_ceil(60),
        cfg.flap_hold_secs.div_ceil(60),
    )
}

/// One resolved paging destination: a concrete channel plus, when the rung
/// targeted a person or schedule, the responder it resolved to (recorded on the
/// notification row for the audit trail).
#[derive(Clone, Copy)]
pub(super) struct PageTarget {
    pub(super) channel_id: Uuid,
    pub(super) user_id: Option<UserId>,
}

/// Delivery errors echo transport response bodies (up to the outbound read
/// cap). The DB error column stays org-scoped, but the shared log stream must
/// not carry tenant-endpoint-controlled bulk or recipient addresses, so the
/// logged copy is address-masked and clipped.
pub(super) fn log_error_snippet(error: &str) -> String {
    const MAX_CHARS: usize = 256;
    let masked = error
        .split_whitespace()
        .map(|tok| match tok.find('@') {
            Some(at) if at > 0 && tok[at + 1..].contains('.') => "[redacted-address]",
            _ => tok,
        })
        .collect::<Vec<_>>()
        .join(" ");
    if masked.chars().count() > MAX_CHARS {
        let clipped: String = masked.chars().take(MAX_CHARS).collect();
        format!("{clipped}…")
    } else {
        masked
    }
}

/// Exponential retry backoff in seconds after `attempt` just failed:
/// `base * 2^(attempt-1)` capped at one hour. `None` once `attempt` reaches
/// `max_attempts` — the row is dead-lettered, not rescheduled.
pub(super) fn retry_delay_secs(
    attempt: i32,
    base_secs: u64,
    cap_secs: u64,
    max_attempts: u32,
) -> Option<u64> {
    if attempt >= max_attempts as i32 {
        return None;
    }
    let base = base_secs.max(1);
    let shift = (attempt.max(1) - 1).min(16) as u32;
    Some(base.saturating_mul(1u64 << shift).min(cap_secs.max(base)))
}

/// `"retry_after":N` seconds from a delivery error (Telegram and Discord 429
/// bodies); string-scanned because the error is already flattened, capped so a
/// hostile body can't park a retry for days.
pub(super) fn retry_after_hint(error: Option<&str>) -> Option<chrono::Duration> {
    const MAX_HINT_SECS: i64 = 3600;
    // Discord's sub-second hints floor to zero, which costs nothing: the value
    // only ever raises a backoff that has a floor of its own.
    crate::notifier::transport::json_int_field(error?, "retry_after")
        .filter(|secs| *secs >= 0)
        .map(|secs| chrono::Duration::seconds(secs.min(MAX_HINT_SECS)))
}

/// Wrap bare channel ids (the no-policy fallback + resolution paths) as page
/// targets with no attributed responder.
pub(super) fn channel_targets(channels: Vec<Uuid>) -> Vec<PageTarget> {
    channels
        .into_iter()
        .map(|channel_id| PageTarget {
            channel_id,
            user_id: None,
        })
        .collect()
}

/// Append a page target, deduped by channel so one channel is paged at most
/// once per rung. The first occurrence wins (it may carry a responder).
pub(super) fn push_target(out: &mut Vec<PageTarget>, channel_id: Uuid, user_id: Option<UserId>) {
    if out.iter().any(|t| t.channel_id == channel_id) {
        return;
    }
    out.push(PageTarget {
        channel_id,
        user_id,
    });
}

/// Bookkeeping rows the engine writes to itself. None is a delivery.
pub fn is_damper_marker(transport: &str) -> bool {
    matches!(
        transport,
        DAMPED_TRANSPORT | RELEASED_TRANSPORT | UNREACHABLE_TRANSPORT | MAINTENANCE_TRANSPORT
    )
}

/// The first page of `episode`: the incident opening, or a reopen.
pub(super) fn opening_reason(episode: i64) -> NotificationReason {
    match episode {
        0 => NotificationReason::Opened,
        _ => NotificationReason::Reopened,
    }
}

/// A bookkeeping row recording what became of a page no channel was sent.
pub(super) fn marker_row(
    org: OrgId,
    incident_id: Uuid,
    transport: &str,
    reason: NotificationReason,
    episode: i64,
) -> NewIncidentNotification {
    NewIncidentNotification {
        org,
        incident_id,
        escalation_level: None,
        target_user_id: None,
        channel_id: None,
        transport: transport.to_string(),
        reason,
        status: NotificationStatus::Suppressed,
        attempt: 0,
        error: None,
        sent_at: None,
        episode,
    }
}

pub const DAMPED_TRANSPORT: &str = "damped";
pub const RELEASED_TRANSPORT: &str = "released";
pub const UNREACHABLE_TRANSPORT: &str = "unreachable";
pub const MAINTENANCE_TRANSPORT: &str = "maintenance";

/// Whether the damper runs on this path. A release already waited out the
/// hold, so re-damping it would silence the outage the hold exists to surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Damper {
    Apply,
    Skip,
}

/// What the flap damper does with one monitor's opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FlapState {
    Steady,
    /// Still pages: the operator learns of the flapping from the alert stream.
    Crossing,
    /// Recorded, not delivered.
    Damped,
}

/// `opens` counts the monitor's incident opens inside the flap window,
/// including the one being decided. `max` of 0 disables damping.
pub(super) fn flap_state(opens: u32, max: u32) -> FlapState {
    match max {
        0 => FlapState::Steady,
        _ if opens < max => FlapState::Steady,
        _ if opens == max => FlapState::Crossing,
        _ => FlapState::Damped,
    }
}

/// Is `episode` already being paged? True when an open-side page
/// (opened/reopened/escalated) was sent for it, which a release then has no
/// need to repeat. The episode is the incident's own, not inferred from a closing
/// notice or from when a page was recorded: a close that told nobody (a
/// recovery opt-out, a late resolve the reopen withdrew) must not silence the
/// reopen after it, and neither may the last episode's pages still going out.
pub(super) fn open_episode_active(
    rows: &[crate::domain::IncidentNotification],
    episode: i64,
) -> bool {
    rows.iter()
        // A held open is not an episode in progress: counting it would make
        // the release look like a duplicate signal. Keyed on the marker, not
        // `channel_id` — deleting a channel NULLs that on real delivered rows.
        .filter(|n| !is_damper_marker(&n.transport))
        .filter(|n| n.episode == episode)
        .any(|n| {
            matches!(
                n.reason,
                NotificationReason::Opened
                    | NotificationReason::Reopened
                    | NotificationReason::Escalated
            )
        })
}

/// Channels to send the all-clear to: every channel paged that has not
/// already been sent a resolution newer than its last open-side page. One
/// paged before a reopen that overtook the last close's notice hears this one.
pub(super) fn resolvable_channels(rows: &[crate::domain::IncidentNotification]) -> Vec<Uuid> {
    let mut out: Vec<Uuid> = Vec::new();
    let mut seen: Vec<Uuid> = Vec::new();
    for cid in rows.iter().filter_map(|n| n.channel_id) {
        if seen.contains(&cid) {
            continue;
        }
        seen.push(cid);
        let last_open = rows
            .iter()
            .filter(|n| {
                n.channel_id == Some(cid)
                    && matches!(
                        n.reason,
                        NotificationReason::Opened
                            | NotificationReason::Reopened
                            | NotificationReason::Escalated
                    )
            })
            .map(|n| n.created_at)
            .max();
        let Some(open_at) = last_open else { continue };
        let resolved_after = rows.iter().any(|n| {
            n.channel_id == Some(cid) && n.reason.closes_incident() && n.created_at >= open_at
        });
        if !resolved_after {
            out.push(cid);
        }
    }
    out
}

/// Channels told that a member failed below its group's rule and not yet
/// told that it ended, in any episode: a group delete starts a new one, and
/// the notice sits in the one before. A channel whose notice never arrived is
/// owed no all-clear.
pub(super) fn noticed_channels(rows: &[crate::domain::IncidentNotification]) -> Vec<Uuid> {
    let mut out: Vec<Uuid> = Vec::new();
    let told = |n: &&crate::domain::IncidentNotification| {
        n.reason == NotificationReason::BelowRule && n.status == NotificationStatus::Sent
    };
    for cid in rows.iter().filter(told).filter_map(|n| n.channel_id) {
        if out.contains(&cid) {
            continue;
        }
        let last = rows
            .iter()
            .filter(told)
            .filter(|n| n.channel_id == Some(cid))
            .map(|n| n.created_at)
            .max();
        let ended_after = rows.iter().any(|n| {
            n.channel_id == Some(cid)
                && n.reason.closes_incident()
                && last.is_some_and(|at| n.created_at >= at)
        });
        if !ended_after {
            out.push(cid);
        }
    }
    out
}

/// Where an incident stands when a queued page is about to go out late.
#[derive(Debug, Clone, Copy)]
pub(super) struct Standing {
    pub(super) state: IncidentState,
    /// Back up and waiting out its recovery period.
    pub(super) recovering: bool,
    /// Waiting below its group's rule.
    pub(super) waiting: bool,
}

/// A queued page becomes stale if the incident moved past the state it
/// describes before delivery succeeded: an outage notice once the incident is
/// resolved, or a recovery notice once it has reopened. A page that would only
/// raise the alarm further is stale while the monitor is back up. A notice
/// below the rule is stale once its member no longer waits: its group, or its
/// own monitor, has paged for it since.
pub(super) fn reason_is_stale(reason: NotificationReason, now: Standing) -> bool {
    let state = now.state;
    match reason {
        NotificationReason::Opened
        | NotificationReason::Reopened
        | NotificationReason::MemberDown => state == IncidentState::Resolved,
        NotificationReason::BelowRule => state == IncidentState::Resolved || !now.waiting,
        NotificationReason::Escalated => state == IncidentState::Resolved || now.recovering,
        // A reminder only says "still unacknowledged", which an ack ends.
        NotificationReason::Reminder => state != IncidentState::Triggered || now.recovering,
        NotificationReason::Resolved
        | NotificationReason::MonitorDeleted
        | NotificationReason::GroupDeleted => state != IncidentState::Resolved,
        NotificationReason::NoData | NotificationReason::DataResumed => false,
    }
}

/// Who a Pushover acknowledgement is recorded as. A failed lookup names
/// nobody: taking the page matters more than naming who took it.
pub(super) fn pushover_acknowledger(sender: Option<ExternalId>, linked: Linked) -> Actor {
    match sender {
        Some(sender) => Actor::App(AppPress {
            app: LinkedApp::Pushover,
            sender,
            member: linked.member(),
        }),
        // Pushover names whoever acknowledged; a receipt without it has no one
        // to tell apart, so it counts like a signed link.
        None => Actor::Link,
    }
}

/// A Pushover acknowledgement earns its account a link offer only when it
/// joined the list and nobody linked that account: not on a repeat, not when
/// it named a member, and not when the lookup could not tell.
pub(super) fn offers_pushover_link(listed: bool, linked: Linked) -> bool {
    listed && linked.invites_link()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pushover_acknowledgement_names_only_a_linked_member_and_never_waits() {
        let sender = crate::security::app_link::external_id("s3cret", "ukey");
        let olena = UserId(Uuid::now_v7());
        let press = |member| {
            Actor::App(AppPress {
                app: LinkedApp::Pushover,
                sender,
                member,
            })
        };
        assert_eq!(
            pushover_acknowledger(Some(sender), Linked::Member(olena)),
            press(Some(olena))
        );
        for nobody in [Linked::Unlinked, Linked::Outsider, Linked::Unknown] {
            assert_eq!(
                pushover_acknowledger(Some(sender), nobody),
                press(None),
                "{nobody:?}"
            );
        }
        assert_eq!(pushover_acknowledger(None, Linked::Unknown), Actor::Link);
    }

    #[test]
    fn only_a_new_acknowledgement_from_an_unlinked_pushover_account_is_offered_a_link() {
        assert!(offers_pushover_link(true, Linked::Unlinked));
        assert!(!offers_pushover_link(false, Linked::Unlinked), "a repeat");
        let olena = Linked::Member(UserId(Uuid::now_v7()));
        for linked in [olena, Linked::Outsider, Linked::Unknown] {
            assert!(!offers_pushover_link(true, linked), "{linked:?}");
        }
    }

    fn standing(state: IncidentState) -> Standing {
        Standing {
            state,
            recovering: false,
            waiting: false,
        }
    }

    #[test]
    fn a_queued_reminder_is_dropped_once_someone_acknowledges() {
        use IncidentState::{Acknowledged, Resolved, Triggered};
        assert!(!reason_is_stale(
            NotificationReason::Reminder,
            standing(Triggered)
        ));
        assert!(reason_is_stale(
            NotificationReason::Reminder,
            standing(Acknowledged)
        ));
        assert!(reason_is_stale(
            NotificationReason::Reminder,
            standing(Resolved)
        ));
        // An opening page still lands on an acknowledged incident: the
        // responder took it, they did not learn about it twice.
        assert!(!reason_is_stale(
            NotificationReason::Opened,
            standing(Acknowledged)
        ));
    }

    #[test]
    fn a_queued_alarm_is_dropped_while_the_monitor_is_back_up() {
        let recovering = Standing {
            state: IncidentState::Triggered,
            recovering: true,
            waiting: false,
        };
        assert!(reason_is_stale(NotificationReason::Reminder, recovering));
        assert!(reason_is_stale(NotificationReason::Escalated, recovering));
        // The outage did happen; its closing notice will follow this one.
        assert!(!reason_is_stale(NotificationReason::Opened, recovering));
    }

    #[test]
    fn a_queued_notice_below_the_rule_is_dropped_once_its_member_stops_waiting() {
        let waiting = Standing {
            waiting: true,
            ..standing(IncidentState::Triggered)
        };
        assert!(!reason_is_stale(NotificationReason::BelowRule, waiting));
        assert!(reason_is_stale(
            NotificationReason::BelowRule,
            standing(IncidentState::Triggered)
        ));
        assert!(reason_is_stale(
            NotificationReason::BelowRule,
            standing(IncidentState::Resolved)
        ));
    }

    fn row(
        channel: Uuid,
        reason: NotificationReason,
        status: NotificationStatus,
        minute: i64,
    ) -> crate::domain::IncidentNotification {
        crate::domain::IncidentNotification {
            id: Uuid::now_v7(),
            incident_id: Uuid::nil(),
            escalation_level: None,
            target_user_id: None,
            channel_id: Some(channel),
            transport: "webhook".into(),
            reason,
            status,
            attempt: 1,
            error: None,
            episode: 0,
            created_at: chrono::DateTime::UNIX_EPOCH + chrono::Duration::minutes(minute),
            sent_at: None,
            next_attempt_at: None,
            provider_receipt: None,
            acked_at: None,
        }
    }

    #[test]
    fn a_recovery_is_owed_only_where_the_last_notice_arrived_and_was_not_closed() {
        use NotificationReason::{BelowRule, Opened, Resolved};
        use NotificationStatus::{Failed, Sent, Suppressed};
        let [told, failed, retired, closed, again, paged] = [(); 6].map(|()| Uuid::now_v7());
        let rows = [
            row(told, BelowRule, Sent, 0),
            row(failed, BelowRule, Failed, 0),
            row(retired, BelowRule, Suppressed, 0),
            row(closed, BelowRule, Sent, 0),
            row(closed, Resolved, Sent, 5),
            row(again, BelowRule, Sent, 0),
            row(again, Resolved, Sent, 5),
            row(again, BelowRule, Sent, 9),
            row(paged, Opened, Sent, 0),
        ];
        assert_eq!(noticed_channels(&rows), [told, again]);
    }
}
