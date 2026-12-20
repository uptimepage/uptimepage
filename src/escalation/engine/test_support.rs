//! Fixtures the engine's tests share: channels, targets and incidents seeded
//! into in-memory stores, and engines built over them.

use super::*;
use std::time::Duration as StdDuration;

use crate::domain::{
    AlertBinding, ChannelConfig, EmailConfig, EscalationTargetType, IncidentOrigin,
    IncidentSeverity, IncidentState, IncidentUrgency, IncidentVisibility, NewEscalationPolicy,
    NewEscalationStep, NewEscalationTarget, NewNotificationChannel, OpsIncident, Target,
    TargetAlerts, WebhookConfig, WriteSource,
};
use crate::storage::{
    InMemoryContactStore, InMemoryEscalationPolicyStore, InMemoryIncidentOpsStore,
    InMemoryNotificationChannelStore, InMemoryOnCallStore, InMemoryTargetStore,
};

pub(super) fn org() -> OrgId {
    OrgId(Uuid::nil())
}

// A channel whose transport always fails fast (closed loopback port), so a
// delivery attempt records `failed` without needing a mock HTTP server.
pub(super) async fn failing_channel(store: &InMemoryNotificationChannelStore) -> Uuid {
    webhook_channel(store, "http://127.0.0.1:1/notify").await
}

pub(super) async fn webhook_channel(store: &InMemoryNotificationChannelStore, url: &str) -> Uuid {
    store
        .create(
            org(),
            NewNotificationChannel {
                name: format!("ops-{}", Uuid::now_v7()),
                config: ChannelConfig::Webhook(WebhookConfig {
                    url: url.into(),
                    headers: Default::default(),
                    secret: None,
                }),
                enabled: true,
                auto_bind_tags: Vec::new(),
                acknowledge_button: true,
                resolve_button: false,
            },
            WriteSource::Ui,
            100,
            None,
        )
        .await
        .unwrap()
        .id
}

pub(super) fn target_with_channel(channel_id: Uuid) -> Target {
    target_with_channel_recovery(channel_id, true)
}

pub(super) fn target_with_channel_recovery(channel_id: Uuid, notify_recovery: bool) -> Target {
    Target {
        alerts: TargetAlerts(vec![AlertBinding { channel_id }]),
        notify_recovery,
        ..Target::sample(StdDuration::from_secs(30))
    }
}

pub(super) fn bare_target() -> Target {
    Target::sample(StdDuration::from_secs(30))
}

pub(super) fn seed_incident(ops: &InMemoryIncidentOpsStore, target_id: Option<Uuid>) -> Uuid {
    let now = Utc::now();
    let id = Uuid::now_v7();
    ops.seed(OpsIncident {
        alert: Default::default(),
        id,
        target_id,
        target_ref: None,
        target_name: None,
        target_kind: None,
        closed_by_monitor_delete: false,
        group: Default::default(),
        title: None,
        state: IncidentState::Triggered,
        severity: IncidentSeverity::Major,
        urgency: IncidentUrgency::High,
        origin: IncidentOrigin::Monitor,
        visibility: IncidentVisibility::Internal,
        paging_enabled: true,
        counts_as_downtime: true,
        started_at: now,
        ended_at: None,
        acknowledged_at: None,
        acknowledged_by: None,
        assigned_to: None,
        resolved_by: None,
        escalation_policy_id: None,
        escalation_level: 0,
        escalation_round: 0,
        next_escalation_at: None,
        check_count: 2,
        error_sample: Some("boom".into()),
        regions_down: Vec::new(),
        regions_up: Vec::new(),
        created_at: now,
        updated_at: now,
        recovering_since: None,
    });
    id
}

pub(super) fn channel_step(level: i32, delay: i32, channel: Uuid) -> NewEscalationStep {
    NewEscalationStep {
        level,
        delay_secs: delay,
        targets: vec![NewEscalationTarget {
            target_type: EscalationTargetType::Channel,
            user_id: None,
            schedule_id: None,
            channel_id: Some(channel),
        }],
    }
}

/// Engine deps over in-memory stores, with the default config and no mail.
/// Each builder below overrides only what its tests control.
pub(super) fn deps(
    ops: Arc<dyn IncidentOpsStore>,
    policies: Arc<dyn EscalationPolicyStore>,
    targets: Arc<dyn TargetStore>,
    channels: Arc<dyn NotificationChannelStore>,
) -> EngineDeps {
    EngineDeps {
        ops,
        policies,
        on_call: Arc::new(InMemoryOnCallStore::new()),
        contacts: Arc::new(InMemoryContactStore::new()),
        linked_apps: Arc::new(crate::storage::InMemoryLinkedAppStore::new()),
        targets,
        groups: Arc::new(crate::storage::InMemoryMonitorGroupStore::new()),
        sources: Arc::new(crate::storage::alert_sources::InMemoryAlertSourceStore::new()),
        channels,
        maintenance: Arc::new(crate::storage::InMemoryMaintenanceStore::new()),
        orgs: Arc::new(crate::storage::orgs::InMemoryOrgDirectory::new()),
        http: crate::http_outbound::build_outbound_client(
            crate::security::SsrfGuard::relaxed_for_tests(),
        ),
        cfg: EscalationConfig::default(),
        base_url: String::new(),
        alert_channel_stop_secret: String::new(),
        incident_ack_secret: String::new(),
        app_link_secret: String::new(),
        central_bot: None,
        pressed_apps: Vec::new(),
        central_whatsapp: None,
        email: None,
    }
}

/// An engine over `deps`, its signal sender already dropped.
pub(super) fn engine_over(deps: EngineDeps) -> EscalationEngine {
    let (_tx, rx) = mpsc::channel(4);
    EscalationEngine::new(rx, deps)
}

pub(super) fn engine(
    ops: Arc<dyn IncidentOpsStore>,
    policies: Arc<dyn EscalationPolicyStore>,
    targets: Arc<dyn TargetStore>,
    channels: Arc<dyn NotificationChannelStore>,
) -> EscalationEngine {
    engine_over(deps(ops, policies, targets, channels))
}

/// Same as [`engine`], with the escalation config under test.
pub(super) fn engine_cfg(
    ops: Arc<dyn IncidentOpsStore>,
    policies: Arc<dyn EscalationPolicyStore>,
    targets: Arc<dyn TargetStore>,
    channels: Arc<dyn NotificationChannelStore>,
    cfg: EscalationConfig,
) -> EscalationEngine {
    engine_over(EngineDeps {
        cfg,
        ..deps(ops, policies, targets, channels)
    })
}

/// [`engine_cfg`] with a capturing mail sender and an org that has an owner.
pub(super) fn engine_mailing(
    ops: Arc<dyn IncidentOpsStore>,
    targets: Arc<dyn TargetStore>,
    channels: Arc<dyn NotificationChannelStore>,
    cfg: EscalationConfig,
) -> (EscalationEngine, crate::email::InMemoryEmailSender) {
    engine_mailing_owned(ops, targets, channels, cfg, true)
}

/// [`engine_mailing`], with `owner` controlling whether the org has anyone to
/// mail at all.
pub(super) fn engine_mailing_owned(
    ops: Arc<dyn IncidentOpsStore>,
    targets: Arc<dyn TargetStore>,
    channels: Arc<dyn NotificationChannelStore>,
    cfg: EscalationConfig,
    owner: bool,
) -> (EscalationEngine, crate::email::InMemoryEmailSender) {
    let sender = crate::email::InMemoryEmailSender::new();
    let orgs = Arc::new(crate::storage::orgs::InMemoryOrgDirectory::new());
    orgs.insert(org(), "Acme Inc");
    if owner {
        orgs.insert_owner_email(org(), "owner@example.test");
    }
    let engine = engine_over(EngineDeps {
        orgs,
        cfg,
        base_url: "https://app.test".into(),
        email: Some(crate::notifier::EmailDelivery {
            sender: Arc::new(sender.clone()),
            from_address: "alerts@example.test".into(),
            from_name: "Uptimepage".into(),
        }),
        ..deps(
            ops,
            Arc::new(InMemoryEscalationPolicyStore::new()),
            targets,
            channels,
        )
    });
    (engine, sender)
}

/// [`engine`] with a maintenance store the test controls.
pub(super) fn engine_maint(
    ops: Arc<dyn IncidentOpsStore>,
    targets: Arc<dyn TargetStore>,
    channels: Arc<dyn NotificationChannelStore>,
    maintenance: Arc<dyn crate::storage::MaintenanceStore>,
) -> EscalationEngine {
    engine_maint_policies(
        ops,
        Arc::new(InMemoryEscalationPolicyStore::new()),
        targets,
        channels,
        maintenance,
    )
}

/// [`engine_maint`] with an escalation policy store the test controls.
pub(super) fn engine_maint_policies(
    ops: Arc<dyn IncidentOpsStore>,
    policies: Arc<dyn EscalationPolicyStore>,
    targets: Arc<dyn TargetStore>,
    channels: Arc<dyn NotificationChannelStore>,
    maintenance: Arc<dyn crate::storage::MaintenanceStore>,
) -> EscalationEngine {
    engine_over(EngineDeps {
        maintenance,
        ..deps(ops, policies, targets, channels)
    })
}

pub(super) fn engine_with(
    ops: Arc<dyn IncidentOpsStore>,
    policies: Arc<dyn EscalationPolicyStore>,
    on_call: Arc<dyn OnCallStore>,
    contacts: Arc<dyn ContactStore>,
    targets: Arc<dyn TargetStore>,
    channels: Arc<dyn NotificationChannelStore>,
) -> EscalationEngine {
    engine_over(EngineDeps {
        on_call,
        contacts,
        ..deps(ops, policies, targets, channels)
    })
}

/// An open incident whose policy pages `first`, then `second` with no wait
/// between them, its first step already paged and the next one due.
pub(super) struct Ladder {
    pub(super) ops: Arc<InMemoryIncidentOpsStore>,
    pub(super) eng: EscalationEngine,
    pub(super) id: Uuid,
    pub(super) first: Uuid,
}

pub(super) async fn two_step_ladder() -> Ladder {
    two_step_ladder_with(Arc::new(crate::storage::InMemoryMaintenanceStore::new())).await
}

/// [`two_step_ladder`] with a maintenance store the test controls.
pub(super) async fn two_step_ladder_with(
    maintenance: Arc<dyn crate::storage::MaintenanceStore>,
) -> Ladder {
    let channels = Arc::new(InMemoryNotificationChannelStore::new());
    let first = failing_channel(&channels).await;
    let second = failing_channel(&channels).await;
    let target = bare_target();
    let tid = target.id;
    let ops = Arc::new(InMemoryIncidentOpsStore::new());
    let id = seed_incident(&ops, Some(tid));
    let targets = Arc::new(InMemoryTargetStore::from_vec(vec![target]));
    let policies = Arc::new(InMemoryEscalationPolicyStore::new());
    let p = policies
        .create(
            org(),
            NewEscalationPolicy {
                name: "p".into(),
                description: None,
                repeat_count: 0,
                steps: vec![channel_step(1, 0, first), channel_step(2, 0, second)],
            },
            10,
        )
        .await
        .unwrap();
    policies
        .set_target_policy(org(), tid, Some(p.id), None)
        .await
        .unwrap();

    let eng = engine_maint_policies(ops.clone(), policies, targets, channels, maintenance);
    eng.page(org(), id, NotificationReason::Opened)
        .await
        .unwrap();
    Ladder {
        ops,
        eng,
        id,
        first,
    }
}

pub(super) async fn window_over(
    target_id: uuid::Uuid,
    suppress_alerts: bool,
) -> Arc<crate::storage::InMemoryMaintenanceStore> {
    use crate::domain::{NewMaintenanceWindow, WriteSource};
    use crate::storage::MaintenanceStore;
    let store = Arc::new(crate::storage::InMemoryMaintenanceStore::new());
    store
        .create(
            org(),
            NewMaintenanceWindow {
                title: "Upgrade".into(),
                description: None,
                starts_at: chrono::Utc::now() - chrono::Duration::minutes(5),
                ends_at: chrono::Utc::now() + chrono::Duration::hours(1),
                component_ids: vec![target_id],
                suppress_alerts,
            },
            WriteSource::Ui,
            None,
        )
        .await
        .unwrap();
    store
}

/// What a monitor delete leaves behind: the incident closed, the link gone,
/// the name kept.
pub(super) fn close_with_deleted_monitor(ops: &InMemoryIncidentOpsStore, id: Uuid, monitor: Uuid) {
    ops.edit(id, |i| {
        i.state = IncidentState::Resolved;
        i.ended_at = Some(Utc::now());
        i.next_escalation_at = None;
        i.target_id = None;
        i.target_ref = Some(monitor);
        i.target_name = Some("api".into());
        i.closed_by_monitor_delete = true;
    });
    ops.owe_closing_notice(id);
}

pub(super) async fn verified_mail_channel(
    channels: &InMemoryNotificationChannelStore,
    acknowledge_button: bool,
) -> Uuid {
    let cid = channels
        .create(
            org(),
            NewNotificationChannel {
                name: "oncall-mail".into(),
                config: ChannelConfig::Email(EmailConfig {
                    to: "oncall@example.test".into(),
                }),
                enabled: true,
                auto_bind_tags: Vec::new(),
                acknowledge_button,
                resolve_button: false,
            },
            WriteSource::Ui,
            100,
            None,
        )
        .await
        .unwrap()
        .id;
    let upd = channels.get(org(), cid).await.unwrap().unwrap().updated_at;
    assert!(channels.set_verified(org(), cid, upd).await.unwrap());
    cid
}
