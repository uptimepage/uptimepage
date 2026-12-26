//! Where an open incident's escalation walk stands: the level that pages
//! next, when and whom, or why it waits.

use chrono::{DateTime, Duration, Utc};
use uuid::Uuid;

use crate::app::AppState;
use crate::domain::{
    EscalationDecision, EscalationPolicy, IncidentNotification, IncidentOrigin, IncidentState,
    NotificationStatus, OpsIncident, OrgId, next_step,
};
use crate::escalation::engine::SUPPRESSED_ESCALATION_RETRY_SECS;
use crate::escalation::is_damper_marker;
use crate::web::error::WebResult;
use crate::web::views::escalation_targets::{Pageable, Pageables};

pub struct Ladder {
    pub policy_id: Uuid,
    pub policy: String,
    pub standing: Standing,
}

pub enum Standing {
    /// `level` pages at `at` unless someone acknowledges first.
    Next {
        level: i32,
        /// The walk is back at a level it has paged before.
        again: bool,
        at: DateTime<Utc>,
        targets: Vec<Pageable>,
        /// What would put the page off, were it still so at `at`.
        unless: Option<&'static str>,
    },
    /// `level` is put off for as long as `why` holds.
    Waiting { level: i32, why: &'static str },
    /// Every level has had its turn and nobody took the incident.
    Finished { reached: bool },
}

impl Standing {
    pub fn reaches_someone(&self) -> bool {
        match self {
            Self::Next { targets, .. } => targets.iter().any(|t| t.reaches),
            Self::Waiting { .. } => true,
            Self::Finished { reached } => *reached,
        }
    }
}

/// Soft: the page is read mid-outage, so a failed lookup drops this line and
/// nothing else.
pub(super) async fn ladder(
    state: &AppState,
    org: OrgId,
    inc: &OpsIncident,
    pages: &[IncidentNotification],
) -> Option<Ladder> {
    match load(state, org, inc, pages).await {
        Ok(ladder) => ladder,
        Err(e) => {
            tracing::warn!(error = ?e, incident_id = %inc.id, "incident escalation unavailable");
            None
        }
    }
}

async fn load(
    state: &AppState,
    org: OrgId,
    inc: &OpsIncident,
    pages: &[IncidentNotification],
) -> WebResult<Option<Ladder>> {
    let Some(policy_id) = walking(inc) else {
        return Ok(None);
    };
    let Some(policy) = state.escalation_policy_store.get(org, policy_id).await? else {
        return Ok(None);
    };
    let standing = match step(&policy, inc) {
        None => return Ok(None),
        Some(Step::Finished) => {
            let Some(episode) = state.incident_ops_store.generation(org, inc.id).await? else {
                return Ok(None);
            };
            Standing::Finished {
                reached: got_through(pages, episode),
            }
        }
        Some(Step::Page { level, again, at }) => match waits_for(state, org, inc).await? {
            Some(why) if parked(at, Utc::now()) => Standing::Waiting { level, why },
            unless => Standing::Next {
                level,
                again,
                at,
                unless,
                targets: targets_of(&policy, level, &Pageables::load(state, org, at).await?),
            },
        },
    };
    Ok(Some(Ladder {
        policy_id,
        policy: policy.name,
        standing,
    }))
}

/// The policy an incident is still walking: unacknowledged, and paged on its
/// own rather than through its group's incident.
fn walking(inc: &OpsIncident) -> Option<Uuid> {
    (inc.state == IncidentState::Triggered
        && inc.group.group_incident_id.is_none()
        && !inc.group.waits())
    .then_some(inc.escalation_policy_id)
    .flatten()
}

#[derive(Debug, PartialEq, Eq)]
enum Step {
    Page {
        level: i32,
        again: bool,
        at: DateTime<Utc>,
    },
    Finished,
}

/// `None` when no walk is under way: nothing has paged and nothing is due.
fn step(policy: &EscalationPolicy, inc: &OpsIncident) -> Option<Step> {
    match next_step(
        &policy.steps,
        policy.repeat_count,
        inc.escalation_level,
        inc.escalation_round,
    ) {
        EscalationDecision::Page { level, round, .. } => Some(Step::Page {
            level,
            again: round > 0,
            at: inc.next_escalation_at?,
        }),
        EscalationDecision::Exhausted => (inc.escalation_level > 0).then_some(Step::Finished),
    }
}

fn targets_of(policy: &EscalationPolicy, level: i32, pageables: &Pageables) -> Vec<Pageable> {
    policy
        .steps
        .iter()
        .filter(|s| s.level == level)
        .flat_map(|s| &s.targets)
        .filter_map(|t| pageables.find(t))
        .cloned()
        .collect()
}

/// The engine judges a step only when it falls due, and one it puts off comes
/// back within the retry; a step further out than that still has its own time.
fn parked(at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    at <= now + Duration::seconds(SUPPRESSED_ESCALATION_RETRY_SECS)
}

/// Whether any page of `episode` was delivered or is still being tried. The
/// engine moves past a level that reached no channel, so a finished walk alone
/// does not say anyone was paged.
fn got_through(pages: &[IncidentNotification], episode: i64) -> bool {
    pages
        .iter()
        .filter(|n| n.episode == episode && !is_damper_marker(&n.transport))
        .any(|n| match n.status {
            NotificationStatus::Sent | NotificationStatus::Queued => true,
            NotificationStatus::Failed => n.next_attempt_at.is_some(),
            NotificationStatus::Suppressed => false,
        })
}

/// Why the engine would put a due step off, by the rules it applies when one
/// falls due.
async fn waits_for(
    state: &AppState,
    org: OrgId,
    inc: &OpsIncident,
) -> crate::error::Result<Option<&'static str>> {
    if inc.recovering_since.is_some() {
        return Ok(Some("the failure is cleared"));
    }
    let (watched, why) = match inc.origin {
        IncidentOrigin::Alert => {
            let source = match inc.alert.source_id() {
                Some(id) => state.alert_source_store.get(org, id).await?,
                None => None,
            };
            (
                source.is_some_and(|s| s.enabled && s.plan_hold_at.is_none()),
                "its alert source is off",
            )
        }
        IncidentOrigin::Group => (
            state.incident_ops_store.group_watched(org, inc.id).await?,
            "every member still down is off or in maintenance",
        ),
        IncidentOrigin::Monitor | IncidentOrigin::Manual => {
            let target = match inc.target_id {
                Some(id) => state.target_store.get(org, id).await?,
                None => None,
            };
            match target {
                None => (false, "its monitor is gone"),
                Some(t) if !t.enabled => (false, "its monitor is off"),
                Some(t) => (
                    !state.maintenance_store.alerts_suppressed(org, t.id).await?,
                    "its monitor is in maintenance",
                ),
            }
        }
    };
    Ok((!watched).then_some(why))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{EscalationStep, NotificationReason};

    fn t(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    fn policy(levels: i32, repeat_count: i32) -> EscalationPolicy {
        EscalationPolicy {
            id: Uuid::from_u128(1),
            name: "Production".into(),
            description: None,
            repeat_count,
            steps: (1..=levels)
                .map(|level| EscalationStep {
                    id: Uuid::nil(),
                    level,
                    delay_secs: 300,
                    targets: vec![],
                })
                .collect(),
            created_at: t("2026-01-01T00:00:00Z"),
            updated_at: t("2026-01-01T00:00:00Z"),
        }
    }

    fn at_level(level: i32, round: i32, next: Option<&str>) -> OpsIncident {
        let mut inc = OpsIncident::sample(IncidentState::Triggered);
        inc.escalation_policy_id = Some(Uuid::from_u128(1));
        inc.escalation_level = level;
        inc.escalation_round = round;
        inc.next_escalation_at = next.map(t);
        inc
    }

    #[test]
    fn the_next_level_is_the_one_the_walk_reaches() {
        let due = "2026-12-01T10:05:00Z";
        let page = |level, again| {
            Some(Step::Page {
                level,
                again,
                at: t(due),
            })
        };
        assert_eq!(
            step(&policy(2, 0), &at_level(1, 0, Some(due))),
            page(2, false)
        );
        assert_eq!(
            step(&policy(2, 1), &at_level(2, 0, Some(due))),
            page(1, true)
        );
    }

    #[test]
    fn a_walk_past_its_last_level_is_finished_and_an_empty_policy_never_began() {
        assert_eq!(
            step(&policy(2, 0), &at_level(2, 0, None)),
            Some(Step::Finished)
        );
        assert_eq!(step(&policy(0, 0), &at_level(0, 0, None)), None);
        assert_eq!(step(&policy(2, 0), &at_level(1, 0, None)), None);
    }

    #[test]
    fn a_step_is_parked_only_once_the_engine_could_have_put_it_off() {
        let now = t("2026-12-01T10:00:00Z");
        assert!(parked(t("2026-12-01T09:59:00Z"), now));
        assert!(parked(t("2026-12-01T10:01:00Z"), now));
        assert!(!parked(t("2026-12-01T10:05:00Z"), now));
    }

    #[test]
    fn a_page_got_through_when_this_episode_delivered_one_or_still_tries() {
        let page = |status, next_attempt_at| IncidentNotification {
            id: Uuid::nil(),
            incident_id: Uuid::nil(),
            escalation_level: Some(1),
            target_user_id: None,
            channel_id: Some(Uuid::nil()),
            transport: "webhook".into(),
            reason: NotificationReason::Opened,
            status,
            attempt: 1,
            error: None,
            episode: 1,
            created_at: t("2026-12-01T10:00:00Z"),
            sent_at: None,
            next_attempt_at,
            provider_receipt: None,
            acked_at: None,
        };
        let retry = Some(t("2026-12-01T10:01:00Z"));
        assert!(got_through(&[page(NotificationStatus::Sent, None)], 1));
        assert!(got_through(&[page(NotificationStatus::Failed, retry)], 1));
        assert!(!got_through(&[page(NotificationStatus::Failed, None)], 1));
        assert!(!got_through(&[page(NotificationStatus::Sent, None)], 2));
        assert!(!got_through(&[], 1));
    }

    #[test]
    fn an_acknowledged_incident_and_a_group_member_walk_nothing() {
        let mut inc = at_level(1, 0, Some("2026-12-01T10:05:00Z"));
        assert_eq!(walking(&inc), Some(Uuid::from_u128(1)));
        inc.group.group_incident_id = Some(Uuid::from_u128(2));
        assert_eq!(walking(&inc), None);
        inc.group.group_incident_id = None;
        inc.state = IncidentState::Acknowledged;
        assert_eq!(walking(&inc), None);
    }
}
