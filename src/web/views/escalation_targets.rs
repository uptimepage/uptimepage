//! What an escalation level can page, named as the pages show it: the policy
//! builder's choices, and who an open incident's next level reaches.

use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::app::AppState;
use crate::domain::{
    EscalationStep, EscalationTarget, EscalationTargetType, NotificationChannel,
    OnCallScheduleDetail, OrgId, resolve_on_call,
};
use crate::web::error::WebResult;
use crate::web::views::on_call_roster::{MemberChoice, Roster, org_members};

/// Said of a person no page can reach.
const NO_CHANNELS: &str = "no paging channels";

/// One channel, schedule or person a level can page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pageable {
    pub id: Uuid,
    pub name: String,
    /// Who a schedule puts on call, or why the target cannot carry a page.
    pub note: Option<String>,
    /// A page to it gets through to a channel that delivers.
    pub reaches: bool,
}

/// Everything the org's levels can page, as it stands at one instant.
pub struct Pageables {
    pub channels: Vec<Pageable>,
    pub schedules: Vec<Pageable>,
    pub people: Vec<Pageable>,
}

impl Pageables {
    pub async fn load(state: &AppState, org: OrgId, at: DateTime<Utc>) -> WebResult<Self> {
        let (channels, schedules, members) = tokio::try_join!(
            async { Ok(state.notification_channel_store.list(org).await?) },
            async { Ok(state.on_call_store.current(org, at).await?) },
            org_members(state, org),
        )?;
        Ok(Self::new(&channels, &schedules, &members, at))
    }

    fn new(
        channels: &[NotificationChannel],
        schedules: &[OnCallScheduleDetail],
        members: &[MemberChoice],
        at: DateTime<Utc>,
    ) -> Self {
        let roster = Roster::new(members);
        Self {
            channels: channels
                .iter()
                .map(|c| Pageable {
                    id: c.id,
                    name: c.name.clone(),
                    note: c.delivery_block().map(str::to_owned),
                    reaches: c.can_deliver(),
                })
                .collect(),
            schedules: schedules.iter().map(|d| schedule(d, &roster, at)).collect(),
            people: members
                .iter()
                .map(|m| Pageable {
                    id: m.id.0,
                    name: m.email.clone(),
                    note: (!m.reachable).then(|| NO_CHANNELS.to_owned()),
                    reaches: m.reachable,
                })
                .collect(),
        }
    }

    /// What `step` pages, without targets deleted since it was saved.
    pub fn of(&self, step: &EscalationStep) -> Vec<Pageable> {
        step.targets
            .iter()
            .filter_map(|t| self.find(t))
            .cloned()
            .collect()
    }

    /// `None` for a target deleted since the level was saved.
    pub fn find(&self, target: &EscalationTarget) -> Option<&Pageable> {
        let (among, id) = match target.target_type {
            EscalationTargetType::Channel => (&self.channels, target.channel_id),
            EscalationTargetType::Schedule => (&self.schedules, target.schedule_id),
            EscalationTargetType::User => (&self.people, target.user_id),
        };
        among.iter().find(|p| Some(p.id) == id)
    }
}

fn schedule(d: &OnCallScheduleDetail, roster: &Roster, at: DateTime<Utc>) -> Pageable {
    let on_call = resolve_on_call(&d.schedule, &d.layers, &d.overrides, at);
    let who: Vec<String> = on_call
        .iter()
        .map(|u| match roster.short(u) {
            name if roster.reachable(u) => name.to_owned(),
            name => format!("{name} ({NO_CHANNELS})"),
        })
        .collect();
    Pageable {
        id: d.schedule.id,
        name: d.schedule.name.clone(),
        note: Some(if who.is_empty() {
            "no one on call".to_owned()
        } else {
            who.join(", ")
        }),
        reaches: on_call.iter().any(|u| roster.reachable(u)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{OnCallLayer, OnCallParticipant, OnCallSchedule, RotationType, UserId};

    fn t(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    fn uid(n: u128) -> UserId {
        UserId(Uuid::from_u128(n))
    }

    /// Hands off every day at 09:00 UTC, user 1 first.
    fn daily(participants: &[u128]) -> OnCallScheduleDetail {
        OnCallScheduleDetail {
            schedule: OnCallSchedule {
                id: Uuid::from_u128(50),
                name: "Primary".into(),
                timezone: "UTC".into(),
                created_at: t("2026-01-01T00:00:00Z"),
                updated_at: t("2026-01-01T00:00:00Z"),
            },
            layers: vec![OnCallLayer {
                id: Uuid::nil(),
                name: None,
                rotation_type: RotationType::Daily,
                rotation_length_secs: 86_400,
                handoff_at: t("2026-09-01T09:00:00Z"),
                layer_order: 0,
                windows: vec![],
                created_at: t("2026-01-01T00:00:00Z"),
                participants: participants
                    .iter()
                    .zip(0..)
                    .map(|(n, position)| OnCallParticipant {
                        id: Uuid::nil(),
                        user_id: uid(*n),
                        position,
                    })
                    .collect(),
            }],
            overrides: vec![],
        }
    }

    fn on_call_at(d: OnCallScheduleDetail, at: &str) -> Pageable {
        let members = [
            MemberChoice {
                id: uid(1),
                email: "olena@example.com".into(),
                reachable: true,
            },
            MemberChoice {
                id: uid(2),
                email: "taras@example.com".into(),
                reachable: false,
            },
        ];
        Pageables::new(&[], &[d], &members, t(at))
            .schedules
            .remove(0)
    }

    #[test]
    fn a_schedule_names_who_it_pages_at_that_moment() {
        let before = on_call_at(daily(&[1, 2]), "2026-09-01T10:00:00Z");
        assert_eq!(before.note.as_deref(), Some("olena"));
        assert!(before.reaches);
        let after = on_call_at(daily(&[1, 2]), "2026-09-02T10:00:00Z");
        assert_eq!(after.note.as_deref(), Some("taras (no paging channels)"));
        assert!(!after.reaches);
    }

    #[test]
    fn a_schedule_with_no_one_on_call_reaches_no_one() {
        let empty = on_call_at(daily(&[]), "2026-09-01T10:00:00Z");
        assert_eq!(empty.note.as_deref(), Some("no one on call"));
        assert!(!empty.reaches);
    }
}
