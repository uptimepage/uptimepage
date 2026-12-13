//! Row types read from the incident tables, the columns that fill them, and
//! their mapping to the domain types.

use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;

use crate::domain::{
    ActorType, IncidentAlertLink, IncidentAlertSourceRef, IncidentEvent, IncidentEventKind,
    IncidentGroupLink, IncidentGroupRef, IncidentNotification, IncidentOrigin, IncidentSeverity,
    IncidentState, IncidentUrgency, IncidentVisibility, NotificationReason, NotificationStatus,
    OpsIncident, UserId,
};

/// Columns selected for an [`OpsIncident`]. Kept in one place so every
/// `RETURNING` / `SELECT` stays in lockstep with [`OpsIncidentRow`].
pub(super) const OPS_COLS: &str = "id, target_id, target_ref, target_name, target_kind, closed_by_monitor_delete, title, state, severity, urgency, origin, visibility, \
     paging_enabled, counts_as_downtime, started_at, ended_at, acknowledged_at, \
     acknowledged_by, assigned_to, resolved_by, escalation_policy_id, escalation_level, \
     escalation_round, next_escalation_at, recovering_since, \
     check_count, error_sample, regions_down, regions_up, created_at, updated_at, \
     group_id, group_name, routed_group_id, group_incident_id, closed_by_group_delete, \
     group_waiting_since, alert_source_id, alert_source_name, dedup_key, closed_by_source_delete";

#[derive(sqlx::FromRow)]
pub(super) struct OpsIncidentRow {
    pub(super) id: Uuid,
    pub(super) target_id: Option<Uuid>,
    target_ref: Option<Uuid>,
    target_name: Option<String>,
    target_kind: Option<String>,
    closed_by_monitor_delete: bool,
    title: Option<String>,
    pub(super) state: String,
    pub(super) severity: String,
    pub(super) urgency: String,
    origin: String,
    pub(super) visibility: String,
    paging_enabled: bool,
    counts_as_downtime: bool,
    started_at: DateTime<Utc>,
    ended_at: Option<DateTime<Utc>>,
    acknowledged_at: Option<DateTime<Utc>>,
    acknowledged_by: Option<UserId>,
    assigned_to: Option<UserId>,
    resolved_by: Option<UserId>,
    escalation_policy_id: Option<Uuid>,
    escalation_level: i32,
    escalation_round: i32,
    next_escalation_at: Option<DateTime<Utc>>,
    recovering_since: Option<DateTime<Utc>>,
    check_count: i32,
    error_sample: Option<String>,
    regions_down: Option<Vec<String>>,
    regions_up: Option<Vec<String>>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    group_id: Option<Uuid>,
    group_name: Option<String>,
    routed_group_id: Option<Uuid>,
    group_incident_id: Option<Uuid>,
    closed_by_group_delete: bool,
    group_waiting_since: Option<DateTime<Utc>>,
    alert_source_id: Option<Uuid>,
    alert_source_name: Option<String>,
    dedup_key: Option<String>,
    closed_by_source_delete: bool,
}

pub(super) fn row_to_ops(r: OpsIncidentRow) -> OpsIncident {
    OpsIncident {
        id: r.id,
        target_id: r.target_id,
        target_ref: r.target_ref,
        target_name: r.target_name,
        target_kind: r.target_kind,
        closed_by_monitor_delete: r.closed_by_monitor_delete,
        title: r.title,
        state: IncidentState::from_db_str(&r.state),
        severity: IncidentSeverity::from_db_str(&r.severity),
        urgency: IncidentUrgency::from_db_str(&r.urgency),
        origin: IncidentOrigin::from_db_str(&r.origin),
        visibility: IncidentVisibility::from_db_str(&r.visibility),
        paging_enabled: r.paging_enabled,
        counts_as_downtime: r.counts_as_downtime,
        started_at: r.started_at,
        ended_at: r.ended_at,
        acknowledged_at: r.acknowledged_at,
        acknowledged_by: r.acknowledged_by,
        assigned_to: r.assigned_to,
        resolved_by: r.resolved_by,
        escalation_policy_id: r.escalation_policy_id,
        escalation_level: r.escalation_level,
        escalation_round: r.escalation_round,
        next_escalation_at: r.next_escalation_at,
        recovering_since: r.recovering_since,
        check_count: r.check_count.max(0) as u64,
        error_sample: r.error_sample,
        regions_down: r.regions_down.unwrap_or_default(),
        regions_up: r.regions_up.unwrap_or_default(),
        created_at: r.created_at,
        updated_at: r.updated_at,
        group: IncidentGroupLink {
            group: r.group_name.map(|name| IncidentGroupRef {
                id: r.group_id,
                name,
            }),
            routed_group_id: r.routed_group_id,
            group_incident_id: r.group_incident_id,
            closed_by_group_delete: r.closed_by_group_delete,
            group_waiting_since: r.group_waiting_since,
        },
        alert: IncidentAlertLink {
            alert_source: r.alert_source_name.map(|name| IncidentAlertSourceRef {
                id: r.alert_source_id,
                name,
            }),
            dedup_key: r.dedup_key,
            closed_by_source_delete: r.closed_by_source_delete,
        },
    }
}

#[derive(sqlx::FromRow)]
pub(super) struct EventRow {
    id: Uuid,
    incident_id: Uuid,
    occurred_at: DateTime<Utc>,
    kind: String,
    actor_type: String,
    actor_id: Option<UserId>,
    detail: Value,
    message: Option<String>,
}

pub(super) fn row_to_event(r: EventRow) -> IncidentEvent {
    IncidentEvent {
        id: r.id,
        incident_id: r.incident_id,
        occurred_at: r.occurred_at,
        kind: IncidentEventKind::from_db_str(&r.kind),
        actor_type: ActorType::from_db_str(&r.actor_type),
        actor_id: r.actor_id,
        detail: r.detail,
        message: r.message,
    }
}

pub(super) const NOTIF_COLS: &str = "id, incident_id, escalation_level, target_user_id, channel_id, \
     transport, reason, status, attempt, error, episode, created_at, sent_at, next_attempt_at, \
     provider_receipt, acked_at";

#[derive(sqlx::FromRow)]
pub(super) struct NotifRow {
    id: Uuid,
    incident_id: Uuid,
    escalation_level: Option<i32>,
    target_user_id: Option<UserId>,
    channel_id: Option<Uuid>,
    transport: String,
    reason: String,
    status: String,
    attempt: i32,
    error: Option<String>,
    episode: i64,
    created_at: DateTime<Utc>,
    sent_at: Option<DateTime<Utc>>,
    next_attempt_at: Option<DateTime<Utc>>,
    provider_receipt: Option<String>,
    acked_at: Option<DateTime<Utc>>,
}

/// `None` for a row whose reason this build cannot read.
pub(super) fn row_to_notif(r: NotifRow) -> Option<IncidentNotification> {
    Some(IncidentNotification {
        id: r.id,
        incident_id: r.incident_id,
        escalation_level: r.escalation_level,
        target_user_id: r.target_user_id,
        channel_id: r.channel_id,
        transport: r.transport,
        reason: NotificationReason::from_db_str(&r.reason)?,
        status: NotificationStatus::from_db_str(&r.status),
        attempt: r.attempt,
        error: r.error,
        episode: r.episode,
        created_at: r.created_at,
        sent_at: r.sent_at,
        next_attempt_at: r.next_attempt_at,
        provider_receipt: r.provider_receipt,
        acked_at: r.acked_at,
    })
}
