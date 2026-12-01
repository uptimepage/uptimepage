//! Postgres-backed validation of the operational incident lifecycle store
//! (`PgIncidentOpsStore`). The in-memory store unit tests cover the state
//! machine; these exercise the real SQL: the transition UPDATE ... RETURNING,
//! the `OpsIncident` row mapping, the per-incident advisory lock, the timeline
//! event insert (+ its org-match trigger), and cross-tenant scoping.
//!
//! `#[ignore]`d by default; runs under `--run-ignored all` once `DATABASE_URL`
//! is set. The harness auto-applies all migrations on first connect.

use crate::common;

use common::{make_user, unique_slug};
use sqlx::PgPool;
use uptimepage::domain::{
    ActorType, IncidentEventKind, IncidentState, LinkedApp, NewIncidentNotification,
    NewManualIncident, NotificationOutcome, NotificationReason, NotificationStatus, OrgId,
};
use uptimepage::storage::{
    Actor, AppPress, FanOut, FanOutKind, InMemoryIncidentOpsStore, IncidentOpsStore,
    LifecycleOutcome, PgIncidentOpsStore, QUEUED_TAKEOVER_SECS, auto_resolve_in_tx,
    create_org_with_owner,
};
use uuid::Uuid;

/// Seed an org (with owner) + a target + one open (`triggered`) incident.
/// Returns (org, owner user, incident id).
async fn seed(pool: &PgPool, prefix: &str) -> (OrgId, uptimepage::domain::UserId, Uuid) {
    let user = make_user(pool, prefix).await;
    let org = create_org_with_owner(pool, user, &unique_slug(prefix), "n")
        .await
        .expect("create org")
        .expect("org created");
    let target_id: Uuid = sqlx::query_scalar(
        "INSERT INTO targets (org_id, name, check_spec, interval_secs) \
         VALUES ($1, 'svc', '{}'::jsonb, 30) RETURNING id",
    )
    .bind(org.id.0)
    .fetch_one(pool)
    .await
    .expect("insert target");
    let incident_id: Uuid = sqlx::query_scalar(
        "INSERT INTO incidents (org_id, target_id, started_at, status_at_start) \
         VALUES ($1, $2, now() - interval '5 minutes', 'down') RETURNING id",
    )
    .bind(org.id.0)
    .bind(target_id)
    .fetch_one(pool)
    .await
    .expect("insert incident");
    (org.id, user, incident_id)
}

fn updated(o: LifecycleOutcome) -> uptimepage::domain::OpsIncident {
    match o {
        LifecycleOutcome::Updated(i) => *i,
        other => panic!("expected Updated, got {other:?}"),
    }
}

/// A declared incident may name no monitor at all, and every read and write
/// path over it decodes the same row. `target_id` is NULL there, so a column
/// typed non-null turns the whole edit surface into a 500.
#[tokio::test]
#[ignore]
async fn a_target_less_incident_survives_every_narration_path_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, user, _) = seed(&pool, "incnotgt").await;
    let ops = PgIncidentOpsStore::new(pool.clone());
    let narration = uptimepage::storage::PgIncidentNarrationStore::new(pool.clone());

    let declared = ops
        .declare(
            org,
            NewManualIncident {
                title: "partner outage".into(),
                ..Default::default()
            },
            Actor::User(user),
        )
        .await
        .expect("declare");
    assert_eq!(declared.target_id, None, "declared without a monitor");

    let read = uptimepage::storage::IncidentNarrationStore::get(&narration, org, declared.id)
        .await
        .expect("read narration")
        .expect("incident exists");
    assert_eq!(read.target_id, None);

    let patched = uptimepage::storage::IncidentNarrationStore::patch_narration(
        &narration,
        org,
        declared.id,
        uptimepage::domain::IncidentNarrationUpdate {
            public_title: Some(Some("Partner API down".into())),
            ..Default::default()
        },
    )
    .await
    .expect("amend")
    .expect("incident exists");
    assert_eq!(patched.target_id, None);
    assert_eq!(patched.public_title.as_deref(), Some("Partner API down"));

    // A brief names a monitor, so this incident has no place in that list and
    // must be skipped rather than break the query for the whole org.
    let briefs = uptimepage::storage::IncidentNarrationStore::list_briefs(
        &narration,
        org,
        uptimepage::storage::IncidentBriefFilter::default(),
    )
    .await
    .expect("list briefs");
    assert!(!briefs.iter().any(|b| b.id == declared.id), "{briefs:?}");
}

/// The title is internal, so the lookup names only incidents that have one and
/// never reaches across orgs.
#[tokio::test]
#[ignore]
async fn incident_titles_read_back_for_their_own_org_only_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, user, untitled) = seed(&pool, "inctitle").await;
    let (other_org, _, _) = seed(&pool, "inctitleb").await;
    let ops = PgIncidentOpsStore::new(pool.clone());
    let narration = uptimepage::storage::PgIncidentNarrationStore::new(pool.clone());

    let declared = ops
        .declare(
            org,
            NewManualIncident {
                title: "partner outage".into(),
                ..Default::default()
            },
            Actor::User(user),
        )
        .await
        .expect("declare");

    let ids = [untitled, declared.id];
    let own = uptimepage::storage::IncidentNarrationStore::titles(&narration, org, &ids)
        .await
        .expect("titles");
    assert_eq!(own.len(), 1, "{own:?}");
    assert_eq!(own[&declared.id], "partner outage");

    let foreign = uptimepage::storage::IncidentNarrationStore::titles(&narration, other_org, &ids)
        .await
        .expect("titles");
    assert!(foreign.is_empty(), "{foreign:?}");
}

/// Declaring is done with the least information, so every field it captures
/// has to be changeable after.
#[tokio::test]
#[ignore]
async fn an_incident_can_be_amended_after_it_is_declared_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, user, _) = seed(&pool, "incedit").await;
    let ops = PgIncidentOpsStore::new(pool.clone());
    let narration = uptimepage::storage::PgIncidentNarrationStore::new(pool.clone());

    let declared = ops
        .declare(
            org,
            NewManualIncident {
                title: "partner outage".into(),
                ..Default::default()
            },
            Actor::User(user),
        )
        .await
        .expect("declare");
    assert_eq!(declared.urgency, uptimepage::domain::IncidentUrgency::High);

    uptimepage::storage::IncidentNarrationStore::patch_narration(
        &narration,
        org,
        declared.id,
        uptimepage::domain::IncidentNarrationUpdate {
            title: Some(Some("partner API degraded".into())),
            severity: Some(uptimepage::domain::IncidentSeverity::Critical),
            urgency: Some(uptimepage::domain::IncidentUrgency::Low),
            public_title: Some(Some("Elevated errors".into())),
            public_description: Some(Some("Some checkouts fail.".into())),
            counts_as_downtime: Some(true),
        },
    )
    .await
    .expect("amend")
    .expect("incident exists");

    let after = ops.get(org, declared.id).await.unwrap().unwrap();
    assert_eq!(after.title.as_deref(), Some("partner API degraded"));
    assert_eq!(
        after.severity,
        uptimepage::domain::IncidentSeverity::Critical
    );
    assert_eq!(after.urgency, uptimepage::domain::IncidentUrgency::Low);

    // Clearing the internal title falls the label back to the monitor name.
    uptimepage::storage::IncidentNarrationStore::patch_narration(
        &narration,
        org,
        declared.id,
        uptimepage::domain::IncidentNarrationUpdate {
            title: Some(None),
            ..Default::default()
        },
    )
    .await
    .expect("clear title")
    .expect("incident exists");
    let cleared = ops.get(org, declared.id).await.unwrap().unwrap();
    assert_eq!(cleared.title, None);
    assert_eq!(
        cleared.severity,
        uptimepage::domain::IncidentSeverity::Critical,
        "an omitted field is left alone"
    );
}

/// Only an episode that may page owes one: a declare that asked for no alerts
/// stays quiet, and one with no monitor is refused, having nothing to page
/// through.
#[tokio::test]
#[ignore]
async fn only_a_declare_that_may_page_owes_a_page_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, user, monitor_incident) = seed(&pool, "incquiet").await;
    let store = PgIncidentOpsStore::new(pool.clone());
    let target: Uuid = sqlx::query_scalar("SELECT target_id FROM incidents WHERE id = $1")
        .bind(monitor_incident)
        .fetch_one(&pool)
        .await
        .unwrap();
    let declare = async |notify, target_id| {
        store
            .declare(
                org,
                NewManualIncident {
                    notify,
                    target_id,
                    ..Default::default()
                },
                Actor::User(user),
            )
            .await
            .expect("declare")
            .id
    };
    let quiet = declare(false, Some(target)).await;
    store
        .resolve(org, quiet, Actor::System, None)
        .await
        .unwrap();
    let loud = declare(true, Some(target)).await;
    let nowhere = store
        .declare(
            org,
            NewManualIncident {
                notify: true,
                ..Default::default()
            },
            Actor::User(user),
        )
        .await
        .unwrap_err();

    assert!(!owes_page(&pool, quiet).await, "asked for no alerts");
    assert!(
        owes_page(&pool, loud).await,
        "asked for alerts on a monitor"
    );
    assert!(
        matches!(nowhere, uptimepage::error::AppError::Unprocessable { code, .. }
            if code == uptimepage::error::codes::INCIDENT_NOTIFY_NEEDS_MONITOR),
        "no monitor to page through: {nowhere:?}"
    );
    store.resolve(org, loud, Actor::System, None).await.unwrap();
    store
        .reopen(org, quiet, Actor::User(user), None)
        .await
        .unwrap();
    assert!(
        !owes_page(&pool, quiet).await,
        "quiet stays quiet on reopen"
    );
}

async fn owes_page(pool: &PgPool, id: Uuid) -> bool {
    sqlx::query_scalar("SELECT page_owed_at IS NOT NULL FROM incidents WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The audit log is the org's one trail of who did what, so operator incident
/// actions land there too.
#[tokio::test]
#[ignore]
async fn operator_incident_actions_reach_the_org_audit_log_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, user, seeded) = seed(&pool, "incaudit").await;
    let store = PgIncidentOpsStore::new(pool.clone());

    let declared = store
        .declare(
            org,
            NewManualIncident {
                title: "partner outage".into(),
                ..Default::default()
            },
            Actor::User(user),
        )
        .await
        .expect("declare");
    store
        .resolve(org, declared.id, Actor::User(user), None)
        .await
        .expect("resolve");
    store.auto_resolve(org, seeded).await.expect("auto resolve");

    let actions: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM org_audit_log WHERE org_id = $1 AND action LIKE 'incident.%'          ORDER BY occurred_at",
    )
    .bind(org.0)
    .fetch_all(&pool)
    .await
    .expect("read audit log");
    assert_eq!(actions, vec!["incident.declared", "incident.resolved"]);

    let declared_meta: serde_json::Value = sqlx::query_scalar(
        "SELECT metadata FROM org_audit_log WHERE org_id = $1 AND action = 'incident.declared'",
    )
    .bind(org.0)
    .fetch_one(&pool)
    .await
    .expect("read declare metadata");
    assert_eq!(declared_meta["incident_id"], declared.id.to_string());
    assert_eq!(declared_meta["severity"], "major");
}

#[tokio::test]
#[ignore]
async fn acknowledge_then_manual_resolve_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, user, id) = seed(&pool, "incack").await;
    let store = PgIncidentOpsStore::new(pool.clone());

    let acked = updated(
        store
            .acknowledge(org, id, Actor::User(user), Some("on it".into()), None)
            .await
            .unwrap()
            .outcome,
    );
    assert_eq!(acked.state, IncidentState::Acknowledged);
    assert_eq!(acked.acknowledged_by, Some(user));
    assert!(acked.acknowledged_at.is_some());
    assert!(acked.next_escalation_at.is_none());

    let resolved = updated(
        store
            .resolve(org, id, Actor::User(user), None)
            .await
            .unwrap(),
    );
    assert_eq!(resolved.state, IncidentState::Resolved);
    assert_eq!(resolved.resolved_by, Some(user));
    assert!(resolved.ended_at.is_some());

    // Timeline recorded both lifecycle events, oldest first.
    let tl = store.timeline(org, id).await.unwrap();
    let kinds: Vec<_> = tl.iter().map(|e| e.kind).collect();
    assert_eq!(
        kinds,
        vec![
            uptimepage::domain::IncidentEventKind::Acknowledged,
            uptimepage::domain::IncidentEventKind::Resolved
        ]
    );
}

#[tokio::test]
#[ignore]
async fn auto_resolve_leaves_resolved_by_null_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, _user, id) = seed(&pool, "incauto").await;
    let store = PgIncidentOpsStore::new(pool.clone());
    let resolved = updated(store.auto_resolve(org, id).await.unwrap());
    assert_eq!(resolved.state, IncidentState::Resolved);
    assert_eq!(resolved.resolved_by, None);
}

#[tokio::test]
#[ignore]
async fn reopen_after_resolve_clears_state_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, user, id) = seed(&pool, "increopen").await;
    let store = PgIncidentOpsStore::new(pool.clone());
    store
        .acknowledge(org, id, Actor::User(user), None, None)
        .await
        .unwrap();
    store
        .resolve(org, id, Actor::User(user), None)
        .await
        .unwrap();
    let reopened = updated(
        store
            .reopen(org, id, Actor::User(user), None)
            .await
            .unwrap(),
    );
    assert_eq!(reopened.state, IncidentState::Triggered);
    assert!(reopened.ended_at.is_none());
    assert!(reopened.acknowledged_by.is_none());
    assert!(reopened.resolved_by.is_none());
}

#[tokio::test]
#[ignore]
async fn illegal_transition_is_reported_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, user, id) = seed(&pool, "incillegal").await;
    let store = PgIncidentOpsStore::new(pool.clone());
    store
        .resolve(org, id, Actor::User(user), None)
        .await
        .unwrap();
    // Acknowledging a resolved incident is illegal (reopen first).
    let out = store
        .acknowledge(org, id, Actor::User(user), None, None)
        .await
        .unwrap()
        .outcome;
    assert!(matches!(out, LifecycleOutcome::IllegalTransition(_)));
}

#[tokio::test]
#[ignore]
async fn writer_opens_internal_incident_for_private_monitor_pg() {
    use uptimepage::domain::CheckStatus;
    use uptimepage::public_status::incident_writer::{
        IncidentStore, NewOpenIncident, PgIncidentStore,
    };

    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let user = make_user(&pool, "incvis").await;
    let org = create_org_with_owner(&pool, user, &unique_slug("incvis"), "n")
        .await
        .unwrap()
        .unwrap();
    // A monitor on no status page at all.
    let target_id: Uuid = sqlx::query_scalar(
        "INSERT INTO targets (org_id, name, check_spec, interval_secs) \
         VALUES ($1, 'private-svc', '{}'::jsonb, 30) RETURNING id",
    )
    .bind(org.id.0)
    .fetch_one(&pool)
    .await
    .unwrap();

    let store = PgIncidentStore::new(pool.clone());
    let id = store
        .insert_open(
            org.id,
            NewOpenIncident {
                target_id,
                started_at: chrono::Utc::now(),
                status_at_start: CheckStatus::Down,
                check_count: 2,
                error_sample: None,
                region: None,
                regions_down: Vec::new(),
                regions_up: Vec::new(),
            },
        )
        .await
        .unwrap();

    let visibility: String = sqlx::query_scalar("SELECT visibility FROM incidents WHERE id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        visibility, "internal",
        "a private monitor's incident must never be publicly visible"
    );
}

#[tokio::test]
#[ignore]
async fn cross_org_cannot_touch_incident_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (_org_a, _user_a, id) = seed(&pool, "incown").await;
    // A second, unrelated org must not see or mutate org A's incident.
    let other_user = make_user(&pool, "incother").await;
    let other_org = create_org_with_owner(&pool, other_user, &unique_slug("incother"), "n")
        .await
        .unwrap()
        .unwrap();
    let store = PgIncidentOpsStore::new(pool.clone());

    assert!(store.get(other_org.id, id).await.unwrap().is_none());
    let out = store
        .acknowledge(other_org.id, id, Actor::User(other_user), None, None)
        .await
        .unwrap()
        .outcome;
    assert!(matches!(out, LifecycleOutcome::NotFound));
    // The legitimate owner's add_note works; the other org's is a no-op.
    assert!(
        store
            .add_note(other_org.id, id, Actor::User(other_user), "x".into())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
#[ignore]
async fn notification_log_record_retry_and_scope_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, _user, id) = seed(&pool, "incnotif").await;
    let store = PgIncidentOpsStore::new(pool.clone());

    // A failed paging row (channel_id NULL avoids needing a real channel; the
    // org-match trigger still validates incident_id ↔ org_id).
    store
        .record_notification(NewIncidentNotification {
            org,
            incident_id: id,
            escalation_level: Some(0),
            target_user_id: None,
            channel_id: None,
            transport: "slack".into(),
            reason: NotificationReason::Opened,
            status: NotificationStatus::Failed,
            attempt: 1,
            error: Some("connect refused".into()),
            sent_at: None,
            episode: 0,
        })
        .await
        .expect("record");

    let rows = store.notifications_for(org, id).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].reason, NotificationReason::Opened);
    assert_eq!(rows[0].status, NotificationStatus::Failed);
    let notif_id = rows[0].id;

    // The retry scan picks it up (attempt 1 < cap, no backoff scheduled) with
    // the owning org.
    let now = chrono::Utc::now();
    let pending = store.pending_notifications(now, 1000, 5).await.unwrap();
    let mine = pending.iter().find(|p| p.id == notif_id).expect("pending");
    assert_eq!(mine.org, org);
    assert_eq!(mine.reason, NotificationReason::Opened);

    // Schedule a backoff into the future: the scan must skip it until due.
    store
        .mark_notification(
            org,
            notif_id,
            NotificationOutcome {
                status: NotificationStatus::Failed,
                attempt: 2,
                error: Some("still down".into()),
                sent_at: None,
                next_attempt_at: Some(now + chrono::Duration::hours(1)),
                provider_receipt: None,
            },
        )
        .await
        .unwrap();
    assert!(
        store
            .pending_notifications(now, 1000, 5)
            .await
            .unwrap()
            .iter()
            .all(|p| p.id != notif_id),
        "a backed-off row is not retried before next_attempt_at"
    );
    assert!(
        store
            .pending_notifications(now + chrono::Duration::hours(2), 1000, 5)
            .await
            .unwrap()
            .iter()
            .any(|p| p.id == notif_id),
        "once the backoff elapses the row is due again"
    );

    // Mark it sent; it must drop out of the retry scan.
    store
        .mark_notification(
            org,
            notif_id,
            NotificationOutcome {
                status: NotificationStatus::Sent,
                attempt: 3,
                error: None,
                sent_at: Some(chrono::Utc::now()),
                next_attempt_at: None,
                provider_receipt: None,
            },
        )
        .await
        .unwrap();
    let rows = store.notifications_for(org, id).await.unwrap();
    assert_eq!(rows[0].status, NotificationStatus::Sent);
    assert_eq!(rows[0].attempt, 3);
    assert!(rows[0].sent_at.is_some());
    assert!(
        store
            .pending_notifications(chrono::Utc::now(), 1000, 5)
            .await
            .unwrap()
            .iter()
            .all(|p| p.id != notif_id),
        "a sent row must not be retried"
    );

    // A queued row is a first attempt still running: the scan leaves it alone
    // until the takeover window passes.
    let queued_id = store
        .record_notification(NewIncidentNotification {
            org,
            incident_id: id,
            escalation_level: Some(0),
            target_user_id: None,
            channel_id: None,
            transport: "email".into(),
            reason: NotificationReason::Opened,
            status: NotificationStatus::Queued,
            attempt: 1,
            error: None,
            sent_at: None,
            episode: 0,
        })
        .await
        .expect("record queued");
    let now = chrono::Utc::now();
    assert!(
        store
            .pending_notifications(now, 1000, 5)
            .await
            .unwrap()
            .iter()
            .all(|p| p.id != queued_id)
    );
    assert!(
        store
            .pending_notifications(
                now + chrono::Duration::seconds(QUEUED_TAKEOVER_SECS + 1),
                50,
                5
            )
            .await
            .unwrap()
            .iter()
            .any(|p| p.id == queued_id)
    );
    store
        .mark_notification(
            org,
            queued_id,
            NotificationOutcome {
                status: NotificationStatus::Sent,
                attempt: 1,
                error: None,
                sent_at: Some(chrono::Utc::now()),
                next_attempt_at: None,
                provider_receipt: None,
            },
        )
        .await
        .unwrap();

    // append_event lands on the timeline; cross-org reads see nothing.
    store
        .append_event(
            org,
            id,
            IncidentEventKind::Notified,
            Actor::System,
            Some("paged".into()),
        )
        .await
        .unwrap();
    let tl = store.timeline(org, id).await.unwrap();
    assert!(tl.iter().any(|e| e.kind == IncidentEventKind::Notified));

    let other_user = make_user(&pool, "incnotifx").await;
    let other = create_org_with_owner(&pool, other_user, &unique_slug("incnotifx"), "n")
        .await
        .unwrap()
        .unwrap();
    assert!(
        store
            .notifications_for(other.id, id)
            .await
            .unwrap()
            .is_empty(),
        "another org must not see this incident's paging log"
    );
}

#[tokio::test]
#[ignore]
async fn publish_sets_visibility_and_narration_then_unpublish_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, user, id) = seed(&pool, "incpub").await;
    let store = PgIncidentOpsStore::new(pool.clone());

    // Publish seeds the public title; visibility flips to public.
    let pubd = store
        .publish(
            org,
            id,
            Some("EU API outage".into()),
            None,
            None,
            Actor::User(user),
        )
        .await
        .unwrap()
        .expect("incident exists");
    assert_eq!(
        pubd.visibility,
        uptimepage::domain::IncidentVisibility::Public
    );

    let (vis, title): (String, Option<String>) =
        sqlx::query_as("SELECT visibility, public_title FROM incidents WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(vis, "public");
    assert_eq!(title.as_deref(), Some("EU API outage"));

    // A second publish without a title must not clobber the stored copy.
    store
        .publish(org, id, None, None, None, Actor::User(user))
        .await
        .unwrap()
        .unwrap();
    let kept: Option<String> =
        sqlx::query_scalar("SELECT public_title FROM incidents WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(kept.as_deref(), Some("EU API outage"));

    let unpubd = store
        .unpublish(org, id, Actor::User(user))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        unpubd.visibility,
        uptimepage::domain::IncidentVisibility::Internal
    );

    let tl = store.timeline(org, id).await.unwrap();
    assert!(tl.iter().any(|e| e.kind == IncidentEventKind::Published));
    assert!(tl.iter().any(|e| e.kind == IncidentEventKind::Unpublished));

    // Cross-tenant publish is a no-op (returns None, leaves the row internal).
    let other_user = make_user(&pool, "incpubx").await;
    let other = create_org_with_owner(&pool, other_user, &unique_slug("incpubx"), "n")
        .await
        .unwrap()
        .unwrap();
    assert!(
        store
            .publish(other.id, id, None, None, None, Actor::User(other_user))
            .await
            .unwrap()
            .is_none(),
        "another org cannot publish this incident"
    );
}

#[tokio::test]
#[ignore]
async fn metrics_rolls_up_mtta_mttr_and_counts_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, user, a) = seed(&pool, "incmetrics").await;
    let store = PgIncidentOpsStore::new(pool.clone());

    // A: human-acknowledged then human-resolved (contributes MTTA + MTTR).
    store
        .acknowledge(org, a, Actor::User(user), None, None)
        .await
        .unwrap();
    store
        .resolve(org, a, Actor::User(user), None)
        .await
        .unwrap();

    // B: manual incident auto-resolved by the system (no resolver).
    let b = store
        .declare(org, NewManualIncident::default(), Actor::User(user))
        .await
        .unwrap();
    store.auto_resolve(org, b.id).await.unwrap();

    // C: manual incident left triggered.
    store
        .declare(org, NewManualIncident::default(), Actor::User(user))
        .await
        .unwrap();

    let m = store.metrics(org, 30).await.unwrap();
    assert_eq!(m.window_days, 30);
    assert_eq!(m.total, 3);
    assert!(m.mtta_secs.is_some(), "A was acknowledged");
    assert!(m.mttr_secs.is_some(), "A and B were resolved");
    assert_eq!(m.auto_resolved, 1, "B auto-resolved");
    assert_eq!(m.human_resolved, 1, "A human-resolved");
    let resolved = m
        .by_state
        .iter()
        .find(|b| b.key == "resolved")
        .map(|b| b.count);
    assert_eq!(resolved, Some(2));
    // A carries a target; the noisy-monitor list surfaces it.
    assert!(m.top_monitors.iter().any(|t| t.count >= 1));

    // A short window that predates every incident yields zeroes, not an error.
    // (All incidents are seconds old, so window_days=1 still includes them; the
    // store clamps and never divides by zero on an empty set.)
    let other = store.metrics(org, 1).await.unwrap();
    assert_eq!(other.total, 3);

    // Cross-tenant isolation: a fresh org sees none of these.
    let other_user = make_user(&pool, "incmetricsx").await;
    let other_org = create_org_with_owner(&pool, other_user, &unique_slug("incmetricsx"), "n")
        .await
        .unwrap()
        .unwrap();
    let isolated = store.metrics(other_org.id, 30).await.unwrap();
    assert_eq!(isolated.total, 0);
    assert!(isolated.mtta_secs.is_none());
    assert!(isolated.mttr_secs.is_none());
}

#[tokio::test]
#[ignore]
async fn metrics_count_monitor_incidents_by_cause_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, _user, without_error) = seed(&pool, "inccause").await;
    let target: Uuid = sqlx::query_scalar("SELECT target_id FROM incidents WHERE id = $1")
        .bind(without_error)
        .fetch_one(&pool)
        .await
        .unwrap();
    for error in [
        "connect timeout",
        "no response",
        "unexpected status 503",
        "unexpected status 503",
    ] {
        sqlx::query(
            "INSERT INTO incidents \
                 (org_id, target_id, started_at, ended_at, state, status_at_start, error_sample) \
             VALUES ($1, $2, now() - interval '10 minutes', now(), 'resolved', 'down', $3)",
        )
        .bind(org.0)
        .bind(target)
        .bind(error)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO incidents (org_id, started_at, status_at_start, origin, title, error_sample) \
         VALUES ($1, now(), 'down', 'manual', 'declared', 'connect timeout')",
    )
    .bind(org.0)
    .execute(&pool)
    .await
    .unwrap();

    let group: Uuid = sqlx::query_scalar(
        "INSERT INTO monitor_groups (org_id, name, alert_as_one) VALUES ($1, 'edge', true) \
         RETURNING id",
    )
    .bind(org.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    for members in [
        &[
            ("degraded", Some("rate-limited 429 (Retry-After: 30)")),
            ("down", None),
            ("down", Some("connection refused")),
        ][..],
        &[
            ("degraded", Some("unexpected status 503")),
            ("degraded", Some("connect timeout")),
        ],
    ] {
        let any_down = members.iter().any(|(status, _)| *status == "down");
        let worst = if any_down { "down" } else { "degraded" };
        let group_incident: Uuid = sqlx::query_scalar(
            "INSERT INTO incidents \
                 (org_id, group_id, origin, started_at, ended_at, state, status_at_start) \
             VALUES ($1, $2, 'group', now() - interval '10 minutes', now(), 'resolved', $3) \
             RETURNING id",
        )
        .bind(org.0)
        .bind(group)
        .bind(worst)
        .fetch_one(&pool)
        .await
        .unwrap();
        for (seq, (status, error)) in members.iter().enumerate() {
            sqlx::query(
                "INSERT INTO incidents \
                     (org_id, target_id, started_at, ended_at, state, status_at_start, \
                      error_sample, group_incident_id, group_member_seq) \
                 VALUES ($1, $2, now() - interval '10 minutes' + $3 * interval '1 minute', \
                         now(), 'resolved', $4, $5, $6, $3 + 1)",
            )
            .bind(org.0)
            .bind(target)
            .bind(seq as i32)
            .bind(status)
            .bind(error)
            .bind(group_incident)
            .execute(&pool)
            .await
            .unwrap();
        }
    }

    let m = PgIncidentOpsStore::new(pool.clone())
        .metrics(org, 30)
        .await
        .unwrap();
    assert_eq!(m.total, 8, "the members count through their group");
    let by_cause: Vec<(&str, u64)> = m
        .by_cause
        .iter()
        .map(|b| (b.key.as_str(), b.count))
        .collect();
    assert_eq!(
        by_cause,
        [("http_5xx", 3), ("timeout", 2), ("connection_refused", 1)],
        "a group counts once, as its first member that reached down with an error, else its first"
    );
}

#[tokio::test]
#[ignore]
async fn postmortem_publish_events_persist_with_actor_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, user, id) = seed(&pool, "incpmev").await;
    let store = PgIncidentOpsStore::new(pool.clone());

    // These kinds are part of the incident_events CHECK; append_event must
    // accept them and record the acting user.
    store
        .append_event(
            org,
            id,
            IncidentEventKind::PostmortemPublished,
            Actor::User(user),
            None,
        )
        .await
        .unwrap();
    store
        .append_event(
            org,
            id,
            IncidentEventKind::PostmortemUnpublished,
            Actor::User(user),
            None,
        )
        .await
        .unwrap();

    let tl = store.timeline(org, id).await.unwrap();
    assert!(
        tl.iter()
            .any(|e| e.kind == IncidentEventKind::PostmortemPublished && e.actor_id == Some(user)),
        "postmortem publish is attributed on the timeline"
    );
    assert!(
        tl.iter()
            .any(|e| e.kind == IncidentEventKind::PostmortemUnpublished),
        "postmortem unpublish lands on the timeline"
    );
}

/// The scan has no age limit, waits a grace for the signal, and skips what
/// cannot page now: a paused or held monitor, paging off, an ended incident.
#[tokio::test]
#[ignore]
async fn the_owed_page_scan_lists_every_open_watched_incident_still_owed_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let store = PgIncidentOpsStore::new(pool.clone());
    let (_, _, owed) = seed(&pool, "incowed").await;
    let set = async |sql: &str, id: Uuid| {
        sqlx::query(sql).bind(id).execute(&pool).await.unwrap();
    };
    let due = async |cutoff: chrono::DateTime<chrono::Utc>| -> Vec<Uuid> {
        store
            .due_for_owed_page(cutoff, 1000)
            .await
            .unwrap()
            .iter()
            .map(|o| o.id)
            .collect()
    };
    let now = chrono::Utc::now();
    let tick_ago = now - chrono::Duration::seconds(15);

    set(
        "UPDATE incidents SET page_owed_at = now() - interval '30 days' WHERE id = $1",
        owed,
    )
    .await;
    assert!(due(tick_ago).await.contains(&owed), "no age limit");
    set(
        "UPDATE incidents SET page_owed_at = now() WHERE id = $1",
        owed,
    )
    .await;
    assert!(
        !due(tick_ago).await.contains(&owed),
        "the signal gets a tick first"
    );
    set(
        "UPDATE incidents SET page_owed_at = now() - interval '1 hour' WHERE id = $1",
        owed,
    )
    .await;

    for (pause, resume) in [
        (
            "UPDATE targets SET enabled = false WHERE id = (SELECT target_id FROM incidents WHERE id = $1)",
            "UPDATE targets SET enabled = true WHERE id = (SELECT target_id FROM incidents WHERE id = $1)",
        ),
        (
            "UPDATE targets SET plan_hold_at = now() WHERE id = (SELECT target_id FROM incidents WHERE id = $1)",
            "UPDATE targets SET plan_hold_at = NULL WHERE id = (SELECT target_id FROM incidents WHERE id = $1)",
        ),
        (
            "UPDATE incidents SET paging_enabled = false WHERE id = $1",
            "UPDATE incidents SET paging_enabled = true WHERE id = $1",
        ),
    ] {
        set(pause, owed).await;
        assert!(!due(tick_ago).await.contains(&owed), "{pause}");
        set(resume, owed).await;
        assert!(due(tick_ago).await.contains(&owed), "{resume}");
    }
    set(
        "UPDATE incidents SET state = 'acknowledged' WHERE id = $1",
        owed,
    )
    .await;
    assert!(due(tick_ago).await.contains(&owed), "taken, but still owed");

    // Longest owed first.
    let (_, _, older) = seed(&pool, "incowed2").await;
    set(
        "UPDATE incidents SET page_owed_at = now() - interval '2 hours' WHERE id = $1",
        older,
    )
    .await;
    let order: Vec<Uuid> = due(tick_ago)
        .await
        .into_iter()
        .filter(|id| *id == owed || *id == older)
        .collect();
    assert_eq!(order, vec![older, owed]);

    // A try moves it behind the rest, unless what is owed changed meanwhile.
    let seen = store
        .due_for_owed_page(tick_ago, 1000)
        .await
        .unwrap()
        .into_iter()
        .find(|o| o.id == owed)
        .unwrap();
    let org: OrgId = OrgId(
        sqlx::query_scalar("SELECT org_id FROM incidents WHERE id = $1")
            .bind(owed)
            .fetch_one(&pool)
            .await
            .unwrap(),
    );
    store
        .requeue_owed_page(org, owed, seen.owed_at - chrono::Duration::seconds(1))
        .await
        .unwrap();
    assert!(
        due(tick_ago).await.contains(&owed),
        "a stale read moves nothing"
    );
    store
        .requeue_owed_page(org, owed, seen.owed_at)
        .await
        .unwrap();
    assert!(
        !due(tick_ago).await.contains(&owed),
        "requeued behind the rest"
    );

    set("UPDATE incidents SET page_owed_at = now() - interval '1 hour', ended_at = now(), state = 'resolved' WHERE id = $1", owed).await;
    assert!(!due(tick_ago).await.contains(&owed), "ended");
}

/// Every statement that starts an episode that may page records that it owes
/// one, and only recording that page settles it.
#[tokio::test]
#[ignore]
async fn an_episode_owes_its_first_page_until_the_page_records_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, user, seeded) = seed(&pool, "incowe").await;
    let store = PgIncidentOpsStore::new(pool.clone());
    let writer = uptimepage::public_status::incident_writer::PgIncidentStore::new(pool.clone());
    let target: Uuid = sqlx::query_scalar("SELECT target_id FROM incidents WHERE id = $1")
        .bind(seeded)
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM incidents WHERE id = $1")
        .bind(seeded)
        .execute(&pool)
        .await
        .unwrap();
    use uptimepage::public_status::incident_writer::IncidentStore;
    let id = writer
        .insert_open(
            org,
            uptimepage::public_status::incident_writer::NewOpenIncident {
                target_id: target,
                started_at: chrono::Utc::now(),
                status_at_start: uptimepage::domain::CheckStatus::Down,
                check_count: 2,
                error_sample: None,
                region: None,
                regions_down: Vec::new(),
                regions_up: Vec::new(),
            },
        )
        .await
        .unwrap()
        .expect("opened");
    assert!(owes_page(&pool, id).await, "an open owes its first page");

    let channel = webhook_channel_pg(&pool, org).await;
    let opening = |episode, rows| FanOut {
        org,
        incident_id: id,
        episode,
        rows,
        events: Vec::new(),
        kind: FanOutKind::Opening(None),
    };
    let reminder = FanOut {
        kind: FanOutKind::Reminder,
        ..opening(0, Vec::new())
    };
    assert_eq!(
        store.record_fan_out(reminder.clone()).await.unwrap(),
        None,
        "no reminder before the first page"
    );
    store
        .record_fan_out(opening(0, vec![queued_pg(org, id, channel, 0)]))
        .await
        .unwrap()
        .expect("the first page");
    assert!(
        !owes_page(&pool, id).await,
        "recording it settled what was owed"
    );
    assert_eq!(
        store
            .record_fan_out(opening(0, vec![queued_pg(org, id, channel, 0)]))
            .await
            .unwrap(),
        None,
        "it records once"
    );
    assert!(store.record_fan_out(reminder).await.unwrap().is_some());

    store.resolve(org, id, Actor::System, None).await.unwrap();
    store
        .reopen(org, id, Actor::User(user), None)
        .await
        .unwrap();
    assert!(owes_page(&pool, id).await, "a reopen owes a page anew");
    // A row of the episode already there: the page went out without settling
    // what was owed, so the next try settles it and records nothing.
    store
        .record_notification(queued_pg(org, id, channel, 1))
        .await
        .unwrap();
    let before = store.notifications_for(org, id).await.unwrap().len();
    assert_eq!(
        store
            .record_fan_out(opening(1, vec![queued_pg(org, id, channel, 1)]))
            .await
            .unwrap(),
        None
    );
    assert!(!owes_page(&pool, id).await);
    assert_eq!(
        store.notifications_for(org, id).await.unwrap().len(),
        before
    );

    // A release owes nothing.
    assert!(
        store
            .record_fan_out(FanOut {
                kind: FanOutKind::Release(None),
                ..opening(1, Vec::new())
            })
            .await
            .unwrap()
            .is_some()
    );
}

/// Resolving by hand while the recovery is held ends the incident where the
/// recovery began, as the writer would have: the wait is not downtime.
#[tokio::test]
#[ignore]
async fn resolving_a_recovering_incident_ends_it_where_it_recovered_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, user, id) = seed(&pool, "increcres").await;
    let recovered: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
        "UPDATE incidents SET recovering_since = date_trunc('second', now()) - interval '2 minutes' \
         WHERE id = $1 RETURNING recovering_since",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .expect("mark recovering");
    let store = PgIncidentOpsStore::new(pool.clone());
    let resolved = updated(
        store
            .resolve(org, id, Actor::User(user), None)
            .await
            .expect("resolve"),
    );
    assert_eq!(resolved.ended_at, Some(recovered));
    assert_eq!(resolved.recovering_since, None);
    let duration: i32 = sqlx::query_scalar("SELECT duration_secs FROM incidents WHERE id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(
        (175..=185).contains(&duration),
        "about three minutes: {duration}"
    );
}

/// While a recovery is held the monitor is back up, so nothing pages for it:
/// not the next rung, not a reminder. Losing the recovery picks both up again.
#[tokio::test]
#[ignore]
async fn a_recovering_incident_pages_nobody_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, _user, id) = seed(&pool, "increc").await;
    let store = PgIncidentOpsStore::new(pool.clone());
    let channel: Uuid = sqlx::query_scalar(
        "INSERT INTO notification_channels (org_id, name, kind, config) \
         VALUES ($1, 'ops', 'webhook', '{}'::jsonb) RETURNING id",
    )
    .bind(org.0)
    .fetch_one(&pool)
    .await
    .expect("insert channel");
    store
        .record_notification(NewIncidentNotification {
            org,
            incident_id: id,
            escalation_level: Some(0),
            target_user_id: None,
            channel_id: Some(channel),
            transport: "webhook".into(),
            reason: NotificationReason::Opened,
            status: NotificationStatus::Sent,
            attempt: 1,
            error: None,
            sent_at: Some(chrono::Utc::now()),
            episode: 0,
        })
        .await
        .expect("record");
    sqlx::query(
        "UPDATE incident_notifications SET created_at = now() - interval '2 hours' \
         WHERE incident_id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    let set = |sql: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query(sql).bind(id).execute(&pool).await.unwrap();
        }
    };
    let reminded = || async {
        store
            .due_for_renotify(chrono::Utc::now(), 1000)
            .await
            .unwrap()
            .iter()
            .any(|d| d.id == id)
    };
    let escalated = || async {
        store
            .due_for_escalation(chrono::Utc::now(), 1000, 30)
            .await
            .unwrap()
            .iter()
            .any(|c| c.due.id == id)
    };

    set("UPDATE incidents SET recovering_since = now() - interval '1 minute' WHERE id = $1").await;
    assert!(!reminded().await, "no reminder while it is back up");
    set("UPDATE incidents SET next_escalation_at = now() - interval '1 minute' WHERE id = $1")
        .await;
    assert!(!escalated().await, "no next rung while it is back up");

    set("UPDATE incidents SET recovering_since = NULL WHERE id = $1").await;
    assert!(escalated().await, "down again, the rung is due");
    set("UPDATE incidents SET next_escalation_at = NULL WHERE id = $1").await;
    assert!(reminded().await, "and so is the reminder");
}

#[tokio::test]
#[ignore]
async fn renotify_backoff_widens_with_each_reminder_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, user, id) = seed(&pool, "increno").await;
    let store = PgIncidentOpsStore::new(pool.clone());

    let channel: Uuid = sqlx::query_scalar(
        "INSERT INTO notification_channels (org_id, name, kind, config) \
         VALUES ($1, 'ops', 'webhook', '{}'::jsonb) RETURNING id",
    )
    .bind(org.0)
    .fetch_one(&pool)
    .await
    .expect("insert channel");
    store
        .record_notification(NewIncidentNotification {
            org,
            incident_id: id,
            escalation_level: Some(0),
            target_user_id: None,
            channel_id: Some(channel),
            transport: "webhook".into(),
            reason: NotificationReason::Opened,
            status: NotificationStatus::Sent,
            attempt: 1,
            error: None,
            sent_at: Some(chrono::Utc::now()),
            episode: 0,
        })
        .await
        .expect("record");

    async fn paged_ago(pool: &PgPool, id: Uuid, secs: i64) {
        sqlx::query(
            "UPDATE incident_notifications \
             SET created_at = now() - make_interval(secs => $2) WHERE incident_id = $1",
        )
        .bind(id)
        .bind(secs as f64)
        .execute(pool)
        .await
        .unwrap();
    }
    // Cross-org scan ordered oldest-page-first, so take the store's whole cap
    // rather than letting leftover incidents crowd this one out.
    async fn is_due(store: &PgIncidentOpsStore, id: Uuid) -> bool {
        store
            .due_for_renotify(chrono::Utc::now(), 1000)
            .await
            .unwrap()
            .iter()
            .any(|d| d.id == id)
    }

    // The monitor keeps the schema default of one hour.
    paged_ago(&pool, id, 3_700).await;
    assert!(
        is_due(&store, id).await,
        "first reminder is due at the monitor's interval"
    );

    // Past reminder 5 the doubling hits the day cap and stays there.
    for reminders in 1..=6u32 {
        store
            .record_fan_out(FanOut {
                org,
                incident_id: id,
                episode: 0,
                rows: Vec::new(),
                events: Vec::new(),
                kind: FanOutKind::Reminder,
            })
            .await
            .unwrap()
            .expect("a triggered incident takes a reminder");
        let gap = (3600 * 2_i64.pow(reminders)).min(86_400);
        paged_ago(&pool, id, gap - 600).await;
        assert!(
            !is_due(&store, id).await,
            "after {reminders} reminder(s) the gap has widened to {gap}s"
        );
        paged_ago(&pool, id, gap + 600).await;
        assert!(
            is_due(&store, id).await,
            "and it comes due once that gap elapses"
        );
    }

    store.resolve(org, id, Actor::System, None).await.unwrap();
    store
        .reopen(org, id, Actor::User(user), None)
        .await
        .unwrap();
    paged_ago(&pool, id, 3_700).await;
    assert!(
        !is_due(&store, id).await,
        "a reopen owes its own first page before any reminder"
    );
    store
        .record_fan_out(FanOut {
            org,
            incident_id: id,
            episode: 1,
            rows: Vec::new(),
            events: Vec::new(),
            kind: FanOutKind::Opening(None),
        })
        .await
        .unwrap()
        .expect("the reopen's first page");
    assert!(
        is_due(&store, id).await,
        "then it is reminded at the base interval again"
    );

    // A window that silences paging takes the incident out of the scan entirely,
    // so a long window costs no per-tick work.
    let mw: Uuid = sqlx::query_scalar(
        "INSERT INTO maintenance_windows (org_id, title, starts_at, ends_at, suppress_alerts) \
         VALUES ($1, 'w', now() - interval '5 minutes', now() + interval '1 hour', true) \
         RETURNING id",
    )
    .bind(org.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    let target_id: Uuid = sqlx::query_scalar("SELECT target_id FROM incidents WHERE id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO maintenance_window_components (org_id, maintenance_id, target_id) \
         VALUES ($1, $2, $3)",
    )
    .bind(org.0)
    .bind(mw)
    .bind(target_id)
    .execute(&pool)
    .await
    .unwrap();
    assert!(
        !is_due(&store, id).await,
        "a silenced window holds the reminder"
    );
    sqlx::query("UPDATE maintenance_windows SET suppress_alerts = false WHERE id = $1")
        .bind(mw)
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        is_due(&store, id).await,
        "an announcement-only window leaves reminders alone"
    );
    sqlx::query("DELETE FROM maintenance_windows WHERE id = $1")
        .bind(mw)
        .execute(&pool)
        .await
        .unwrap();

    // The day cap raises a short interval; it must never lower a long one.
    sqlx::query("UPDATE targets SET renotify_interval_secs = 604800 WHERE id = (SELECT target_id FROM incidents WHERE id = $1)")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    paged_ago(&pool, id, 90_000).await;
    assert!(
        !is_due(&store, id).await,
        "a weekly reminder interval is not pulled forward to daily"
    );
}

#[tokio::test]
#[ignore]
async fn a_maintenance_hold_releases_only_once_the_window_lets_go_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, _user, id) = seed(&pool, "incmaint").await;
    let store = PgIncidentOpsStore::new(pool.clone());
    let target_id: Uuid = sqlx::query_scalar("SELECT target_id FROM incidents WHERE id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();

    store
        .record_notification(NewIncidentNotification {
            org,
            incident_id: id,
            escalation_level: None,
            target_user_id: None,
            channel_id: None,
            transport: "maintenance".into(),
            reason: NotificationReason::Opened,
            status: NotificationStatus::Suppressed,
            attempt: 0,
            error: None,
            sent_at: None,
            episode: 0,
        })
        .await
        .expect("hold marker");

    async fn is_due(store: &PgIncidentOpsStore, id: Uuid) -> bool {
        store
            .due_for_maintenance_release(1000)
            .await
            .unwrap()
            .iter()
            .any(|d| d.id == id)
    }

    assert!(
        is_due(&store, id).await,
        "a hold with no window over it is ready to release"
    );

    // An active silencing window keeps it held.
    let mw: Uuid = sqlx::query_scalar(
        "INSERT INTO maintenance_windows (org_id, title, starts_at, ends_at, suppress_alerts) \
         VALUES ($1, 'w', now() - interval '5 minutes', now() + interval '1 hour', true) \
         RETURNING id",
    )
    .bind(org.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO maintenance_window_components (org_id, maintenance_id, target_id) \
         VALUES ($1, $2, $3)",
    )
    .bind(org.0)
    .bind(mw)
    .bind(target_id)
    .execute(&pool)
    .await
    .unwrap();
    assert!(!is_due(&store, id).await, "the window still covers it");

    // A window that only announces never held it in the first place.
    sqlx::query("UPDATE maintenance_windows SET suppress_alerts = false WHERE id = $1")
        .bind(mw)
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        is_due(&store, id).await,
        "an announcement-only window releases"
    );

    sqlx::query("UPDATE maintenance_windows SET suppress_alerts = true, ends_at = now() - interval '1 minute' WHERE id = $1")
        .bind(mw)
        .execute(&pool)
        .await
        .unwrap();
    assert!(is_due(&store, id).await, "a finished window releases");

    // Once a real page lands the marker is spent.
    let channel: Uuid = sqlx::query_scalar(
        "INSERT INTO notification_channels (org_id, name, kind, config) \
         VALUES ($1, 'ops', 'webhook', '{}'::jsonb) RETURNING id",
    )
    .bind(org.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    store
        .record_notification(NewIncidentNotification {
            org,
            incident_id: id,
            escalation_level: Some(0),
            target_user_id: None,
            channel_id: Some(channel),
            transport: "webhook".into(),
            reason: NotificationReason::Opened,
            status: NotificationStatus::Sent,
            attempt: 1,
            error: None,
            sent_at: Some(chrono::Utc::now()),
            episode: 0,
        })
        .await
        .expect("release page");
    assert!(
        !is_due(&store, id).await,
        "a released hold does not page twice"
    );
}

#[tokio::test]
#[ignore]
async fn assign_rejects_non_member_assignee_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, owner, id) = seed(&pool, "incassign").await;
    let store = PgIncidentOpsStore::new(pool.clone());

    // A user who belongs to a different org must not be assignable.
    let outsider = make_user(&pool, "incassignx").await;
    create_org_with_owner(&pool, outsider, &unique_slug("incassignx"), "n")
        .await
        .unwrap()
        .unwrap();
    let err = store
        .assign(org, id, Some(outsider), Actor::User(owner))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, uptimepage::error::AppError::Unprocessable { code, .. }
            if *code == uptimepage::error::codes::ASSIGNEE_NOT_MEMBER),
        "cross-org assignee must be rejected, got {err:?}"
    );

    // The org's own member assigns fine, and can be cleared.
    let inc = store
        .assign(org, id, Some(owner), Actor::User(owner))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(inc.assigned_to, Some(owner));
    let inc = store
        .assign(org, id, None, Actor::User(owner))
        .await
        .unwrap()
        .unwrap();
    assert!(inc.assigned_to.is_none());
}

#[tokio::test]
#[ignore]
async fn declare_conflicts_when_target_already_has_open_incident_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let user = make_user(&pool, "incdup").await;
    let org = create_org_with_owner(&pool, user, &unique_slug("incdup"), "svc")
        .await
        .unwrap()
        .unwrap();
    let target_id: Uuid = sqlx::query_scalar(
        "INSERT INTO targets (org_id, name, check_spec, interval_secs) \
         VALUES ($1, 'svc', '{}'::jsonb, 30) RETURNING id",
    )
    .bind(org.id.0)
    .fetch_one(&pool)
    .await
    .expect("insert target");
    let store = PgIncidentOpsStore::new(pool.clone());
    let bound = |t| NewManualIncident {
        target_id: Some(t),
        ..Default::default()
    };

    store
        .declare(org.id, bound(target_id), Actor::User(user))
        .await
        .expect("first declare opens");

    let err = store
        .declare(org.id, bound(target_id), Actor::User(user))
        .await
        .expect_err("second declare for the same target must conflict");
    match err {
        uptimepage::error::AppError::Conflict { code, .. } => {
            assert_eq!(code, uptimepage::error::codes::INCIDENT_ALREADY_OPEN)
        }
        other => panic!("expected Conflict, got {other:?}"),
    }

    // Stand-alone (NULL target) declares never collide.
    store
        .declare(org.id, NewManualIncident::default(), Actor::User(user))
        .await
        .expect("null-target declare ok");
    store
        .declare(org.id, NewManualIncident::default(), Actor::User(user))
        .await
        .expect("second null-target declare ok");
}

#[tokio::test]
#[ignore]
async fn reopen_conflicts_when_target_has_a_newer_open_incident_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let user = make_user(&pool, "increopen").await;
    let org = create_org_with_owner(&pool, user, &unique_slug("increopen"), "svc")
        .await
        .unwrap()
        .unwrap();
    let target_id: Uuid = sqlx::query_scalar(
        "INSERT INTO targets (org_id, name, check_spec, interval_secs) \
         VALUES ($1, 'svc', '{}'::jsonb, 30) RETURNING id",
    )
    .bind(org.id.0)
    .fetch_one(&pool)
    .await
    .expect("insert target");
    let store = PgIncidentOpsStore::new(pool.clone());
    let bound = || NewManualIncident {
        target_id: Some(target_id),
        ..Default::default()
    };

    let old = store
        .declare(org.id, bound(), Actor::User(user))
        .await
        .unwrap();
    store
        .resolve(org.id, old.id, Actor::User(user), None)
        .await
        .unwrap();
    // The target goes down again: a newer incident now holds the open slot.
    store
        .declare(org.id, bound(), Actor::User(user))
        .await
        .unwrap();

    let err = store
        .reopen(org.id, old.id, Actor::User(user), None)
        .await
        .expect_err("reopening the old incident must conflict with the newer open one");
    match err {
        uptimepage::error::AppError::Conflict { code, .. } => {
            assert_eq!(code, uptimepage::error::codes::INCIDENT_ALREADY_OPEN)
        }
        other => panic!("expected Conflict, got {other:?}"),
    }
}

/// The two kinds of incident hold separate slots: an operator can record what
/// they are chasing without muting the monitor underneath it.
#[tokio::test]
#[ignore]
async fn a_declaration_and_a_monitor_incident_can_be_open_at_once_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, user, monitor_incident) = seed(&pool, "incboth").await;
    let target_id: Uuid = sqlx::query_scalar("SELECT target_id FROM incidents WHERE id = $1")
        .bind(monitor_incident)
        .fetch_one(&pool)
        .await
        .expect("target of the seeded monitor incident");

    let store = PgIncidentOpsStore::new(pool.clone());
    let declared = store
        .declare(
            org,
            NewManualIncident {
                target_id: Some(target_id),
                ..Default::default()
            },
            Actor::User(user),
        )
        .await
        .expect("declaring alongside an open monitor incident");
    assert!(!declared.counts_as_downtime);

    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM incidents WHERE target_id = $1 AND ended_at IS NULL",
    )
    .bind(target_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(open, 2);
}

/// The one field in the amend surface that moves a published number is the one
/// that most needs to say who moved it.
#[tokio::test]
#[ignore]
async fn changing_downtime_accounting_lands_on_the_timeline_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, user, _) = seed(&pool, "incdown").await;
    let store = PgIncidentOpsStore::new(pool.clone());
    let narration = uptimepage::storage::PgIncidentNarrationStore::new(pool.clone());
    let declared = store
        .declare(org, NewManualIncident::default(), Actor::User(user))
        .await
        .expect("declare");

    let patched = uptimepage::storage::IncidentNarrationStore::patch_narration(
        &narration,
        org,
        declared.id,
        uptimepage::domain::IncidentNarrationUpdate {
            counts_as_downtime: Some(true),
            ..Default::default()
        },
    )
    .await
    .expect("patch")
    .expect("incident exists");
    assert!(patched.counts_as_downtime);

    store
        .append_event(
            org,
            declared.id,
            IncidentEventKind::DowntimeChanged,
            Actor::User(user),
            Some("now counts toward uptime".into()),
        )
        .await
        .expect("append event");
    let kinds: Vec<IncidentEventKind> = store
        .timeline(org, declared.id)
        .await
        .expect("timeline")
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert!(
        kinds.contains(&IncidentEventKind::DowntimeChanged),
        "{kinds:?}"
    );
}

#[tokio::test]
async fn retry_scan_skips_a_first_attempt_still_in_flight_in_memory() {
    let store = InMemoryIncidentOpsStore::new();
    let org = OrgId(Uuid::from_u128(1));
    let queued_id = store
        .record_notification(NewIncidentNotification {
            org,
            incident_id: Uuid::from_u128(2),
            escalation_level: Some(0),
            target_user_id: None,
            channel_id: Some(Uuid::from_u128(3)),
            transport: "email".into(),
            reason: NotificationReason::Opened,
            status: NotificationStatus::Queued,
            attempt: 1,
            error: None,
            sent_at: None,
            episode: 0,
        })
        .await
        .unwrap();
    let now = chrono::Utc::now();
    assert!(
        store
            .pending_notifications(now, 50, 5)
            .await
            .unwrap()
            .is_empty()
    );
    let pending = store
        .pending_notifications(
            now + chrono::Duration::seconds(QUEUED_TAKEOVER_SECS + 1),
            50,
            5,
        )
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, queued_id);
}

// Emergency-receipt lifecycle on the in-memory store (no DB): a sent page with
// a receipt is pollable until acknowledged or its receipt is cleared.
#[tokio::test]
async fn emergency_ack_lifecycle_in_memory() {
    let store = InMemoryIncidentOpsStore::new();
    let org = OrgId(Uuid::from_u128(1));
    let incident = Uuid::from_u128(2);
    let channel = Uuid::from_u128(3);

    let record = || async {
        let id = store
            .record_notification(NewIncidentNotification {
                org,
                incident_id: incident,
                escalation_level: Some(0),
                target_user_id: None,
                channel_id: Some(channel),
                transport: "pushover".into(),
                reason: NotificationReason::Opened,
                status: NotificationStatus::Queued,
                attempt: 1,
                error: None,
                sent_at: None,
                episode: 0,
            })
            .await
            .unwrap();
        store
            .mark_notification(
                org,
                id,
                NotificationOutcome {
                    status: NotificationStatus::Sent,
                    attempt: 1,
                    error: None,
                    sent_at: Some(chrono::Utc::now()),
                    next_attempt_at: None,
                    provider_receipt: Some("rcpt-abc".into()),
                },
            )
            .await
            .unwrap();
        id
    };

    let acked_id = record().await;
    let due = store.due_emergency_acks(10).await.unwrap();
    assert!(
        due.iter()
            .any(|a| a.id == acked_id && a.receipt == "rcpt-abc" && a.channel_id == channel)
    );
    assert!(
        store
            .emergency_acks_for_incident(org, incident)
            .await
            .unwrap()
            .iter()
            .any(|a| a.id == acked_id)
    );

    // Acknowledged rows drop out of the poll set.
    store
        .mark_acked(org, acked_id, chrono::Utc::now())
        .await
        .unwrap();
    assert!(
        store
            .due_emergency_acks(10)
            .await
            .unwrap()
            .iter()
            .all(|a| a.id != acked_id)
    );

    // A cleared receipt (cancelled/expired) also leaves the set.
    let cleared_id = record().await;
    store.clear_receipt(org, cleared_id).await.unwrap();
    assert!(
        store
            .due_emergency_acks(10)
            .await
            .unwrap()
            .iter()
            .all(|a| a.id != cleared_id)
    );
}

#[tokio::test]
#[ignore]
async fn publish_posts_opening_update_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, user, id) = seed(&pool, "incopen").await;
    let store = PgIncidentOpsStore::new(pool.clone());

    // First publish of an internal incident posts one opening update.
    store
        .publish(
            org,
            id,
            Some("API errors".into()),
            Some("Looking into it".into()),
            None,
            Actor::User(user),
        )
        .await
        .unwrap()
        .expect("published");
    let (phase, message): (String, String) =
        sqlx::query_as("SELECT phase, message FROM incident_updates WHERE incident_id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(phase, "investigating");
    assert_eq!(message, "Looking into it");

    // Re-publishing does not post a second opening update.
    store
        .publish(org, id, None, None, None, Actor::User(user))
        .await
        .unwrap();
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM incident_updates WHERE incident_id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(count, 1, "re-publish posts no new update");

    // An incident already narrated before publish gets no synthesized opener.
    let (org2, user2, id2) = seed(&pool, "incnarr").await;
    sqlx::query(
        "INSERT INTO incident_updates (org_id, incident_id, phase, message, author) \
         VALUES ($1, $2, 'identified', 'root cause found', 'op')",
    )
    .bind(org2.0)
    .bind(id2)
    .execute(&pool)
    .await
    .unwrap();
    store
        .publish(org2, id2, None, None, None, Actor::User(user2))
        .await
        .unwrap();
    let count2: i64 =
        sqlx::query_scalar("SELECT count(*) FROM incident_updates WHERE incident_id = $1")
            .bind(id2)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(count2, 1, "pre-narrated incident gets no opener");

    // A retro-published, already-resolved incident gets no "investigating" opener.
    let (org3, user3, id3) = seed(&pool, "incresolved").await;
    sqlx::query("UPDATE incidents SET state = 'resolved', ended_at = now() WHERE id = $1")
        .bind(id3)
        .execute(&pool)
        .await
        .unwrap();
    store
        .publish(org3, id3, None, None, None, Actor::User(user3))
        .await
        .unwrap();
    let count3: i64 =
        sqlx::query_scalar("SELECT count(*) FROM incident_updates WHERE incident_id = $1")
            .bind(id3)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(count3, 0, "resolved incident gets no opener");
}

#[tokio::test]
#[ignore]
async fn resolve_after_unpublish_still_writes_closing_update_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let store = PgIncidentOpsStore::new(pool.clone());

    // Published then unpublished before resolve: subscribers were told it
    // opened, so the closing update must still be written despite the row
    // being internal at resolve time.
    let (org, user, id) = seed(&pool, "increunpub").await;
    store
        .publish(
            org,
            id,
            Some("Outage".into()),
            None,
            None,
            Actor::User(user),
        )
        .await
        .unwrap()
        .unwrap();
    store
        .unpublish(org, id, Actor::User(user))
        .await
        .unwrap()
        .unwrap();
    store
        .resolve(org, id, Actor::User(user), None)
        .await
        .unwrap();
    let resolved: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM incident_updates WHERE incident_id = $1 AND phase = 'resolved'",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(resolved, 1, "ever-published incident gets a closing update");

    // Never published: resolving writes no public update at all.
    let (org2, user2, id2) = seed(&pool, "increnever").await;
    store
        .resolve(org2, id2, Actor::User(user2), None)
        .await
        .unwrap();
    let none: i64 =
        sqlx::query_scalar("SELECT count(*) FROM incident_updates WHERE incident_id = $1")
            .bind(id2)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(none, 0, "internal-only incident stays silent");
}

/// An acknowledgement that arrives through a notification names nobody, and
/// that unknown identity is as much "the first responder" as a named one: a
/// later ack must not backfill itself over it. It is still recorded, though —
/// an engineer taking a page a notification already acknowledged is a real
/// action, and reporting success while writing nothing would hide it.
#[tokio::test]
#[ignore]
async fn an_unattributed_ack_keeps_its_credit_but_still_logs_the_next_one_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, user, id) = seed(&pool, "inclinkack").await;
    let store = PgIncidentOpsStore::new(pool.clone());

    let first = updated(
        store
            .acknowledge(
                org,
                id,
                Actor::Link,
                Some("Acknowledged from a notification link".into()),
                None,
            )
            .await
            .unwrap()
            .outcome,
    );
    assert_eq!(first.state, IncidentState::Acknowledged);
    assert_eq!(first.acknowledged_by, None);
    let acked_at = first.acknowledged_at.expect("stamped");

    // A named user acking afterwards takes no credit for it.
    let again = updated(
        store
            .acknowledge(org, id, Actor::User(user), Some("me too".into()), None)
            .await
            .unwrap()
            .outcome,
    );
    assert_eq!(again.acknowledged_by, None, "credit stays with the first");
    assert_eq!(again.acknowledged_at, Some(acked_at));

    // Both actions are on the timeline.
    let events: Vec<(String, Option<Uuid>, Option<String>)> = sqlx::query_as(
        "SELECT actor_type, actor_id, message FROM incident_events \
         WHERE incident_id = $1 AND kind = 'acknowledged' ORDER BY occurred_at",
    )
    .bind(id)
    .fetch_all(&pool)
    .await
    .expect("read events");
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].0, "link");
    assert_eq!(events[0].1, None);
    assert_eq!(
        events[0].2.as_deref(),
        Some("Acknowledged from a notification link")
    );
    assert_eq!(events[1].0, "user");
    assert_eq!(events[1].1, Some(user.0));

    // The trail records the anonymous one too, even with no user to point at.
    let audit: Vec<(Option<Uuid>, serde_json::Value)> = sqlx::query_as(
        "SELECT actor_id, metadata FROM org_audit_log \
         WHERE org_id = $1 AND action = 'incident.acknowledged' ORDER BY occurred_at",
    )
    .bind(org.0)
    .fetch_all(&pool)
    .await
    .expect("read audit log");
    assert_eq!(audit.len(), 2);
    assert_eq!(audit[0].0, None);
    assert_eq!(audit[0].1["actor_type"], "link");
    assert_eq!(audit[0].1["incident_id"], id.to_string());
    assert_eq!(audit[1].0, Some(user.0));
}

async fn ack_trail(pool: &PgPool, org: OrgId, id: Uuid) -> (i64, i64) {
    let events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM incident_events WHERE incident_id = $1 AND kind = 'acknowledged'",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .expect("count events");
    let audit: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM org_audit_log \
         WHERE org_id = $1 AND action = 'incident.acknowledged'",
    )
    .bind(org.0)
    .fetch_one(pool)
    .await
    .expect("count audit rows");
    (events, audit)
}

/// Pressing acknowledge again is not news: a responder who already took the
/// episode, through the web or MCP, adds no acknowledgement the second time,
/// only the note they brought. A notification has no login, so a second one
/// looks the same as the first. A reopen starts a new episode, whose first
/// acknowledgement is recorded again.
#[tokio::test]
#[ignore]
async fn a_repeat_ack_by_the_same_responder_writes_nothing_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, user, id) = seed(&pool, "increack").await;
    let store = PgIncidentOpsStore::new(pool.clone());

    for actor in [Actor::User(user), Actor::User(user), Actor::Mcp(user)] {
        let inc = updated(
            store
                .acknowledge(org, id, actor, Some("on it".into()), None)
                .await
                .unwrap()
                .outcome,
        );
        assert_eq!(inc.acknowledged_by, Some(user));
    }
    assert_eq!(ack_trail(&pool, org, id).await, (1, 1));
    let notes: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT message FROM incident_events WHERE incident_id = $1 AND kind = 'note' \
         ORDER BY occurred_at",
    )
    .bind(id)
    .fetch_all(&pool)
    .await
    .expect("read notes");
    assert_eq!(
        notes,
        vec![Some("on it".to_string()), Some("on it".to_string())],
        "a note brought by a repeat is kept as a note"
    );

    for _ in 0..2 {
        updated(
            store
                .acknowledge(
                    org,
                    id,
                    Actor::Link,
                    Some("Acknowledged from a notification link".into()),
                    None,
                )
                .await
                .unwrap()
                .outcome,
        );
    }
    assert_eq!(ack_trail(&pool, org, id).await, (2, 2));
    let notes_now: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM incident_events WHERE incident_id = $1 AND kind = 'note'",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .expect("count notes");
    assert_eq!(notes_now, 2, "a notification's fixed label is not a note");

    store
        .resolve(org, id, Actor::User(user), None)
        .await
        .expect("resolve");
    store
        .reopen(org, id, Actor::User(user), None)
        .await
        .expect("reopen");
    updated(
        store
            .acknowledge(org, id, Actor::User(user), None, None)
            .await
            .unwrap()
            .outcome,
    );
    assert_eq!(ack_trail(&pool, org, id).await, (3, 3));
    let list = store
        .acknowledgements(org, &[id])
        .await
        .expect("list")
        .remove(&id)
        .expect("acknowledged");
    assert_eq!(list.len(), 1, "the reopened episode starts its own list");
    assert_eq!(list[0].actor_id, Some(user));
}

/// Everyone in the org can acknowledge, and each is listed once in the order
/// they did it; the first keeps the credit on the incident. A member whose
/// account is deleted stays on the list without a name.
#[tokio::test]
#[ignore]
async fn every_member_who_acknowledges_is_listed_once_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, dev, id) = seed(&pool, "incacklist").await;
    let manager = make_user(&pool, "incacklistmgr").await;
    sqlx::query("INSERT INTO memberships (user_id, org_id, role) VALUES ($1, $2, 'member')")
        .bind(manager.0)
        .bind(org.0)
        .execute(&pool)
        .await
        .expect("add the manager to the org");
    let store = PgIncidentOpsStore::new(pool.clone());

    for actor in [
        Actor::User(dev),
        Actor::Link,
        Actor::User(manager),
        Actor::Mcp(dev),
        Actor::User(manager),
    ] {
        updated(
            store
                .acknowledge(org, id, actor, None, None)
                .await
                .unwrap()
                .outcome,
        );
    }
    let credited = store.get(org, id).await.unwrap().expect("incident");
    assert_eq!(credited.acknowledged_by, Some(dev));

    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(manager.0)
        .execute(&pool)
        .await
        .expect("delete account");
    let list = store
        .acknowledgements(org, &[id])
        .await
        .expect("list")
        .remove(&id)
        .expect("acknowledged");
    let who: Vec<(ActorType, Option<uptimepage::domain::UserId>)> =
        list.iter().map(|a| (a.actor_type, a.actor_id)).collect();
    assert_eq!(
        who,
        [
            (ActorType::User, Some(dev)),
            (ActorType::Link, None),
            (ActorType::User, None),
        ]
    );
    assert!(list[0].at <= list[1].at && list[1].at <= list[2].at);
}

/// An app names a member only through an account they linked. A press nobody
/// linked counts once per person the app reports, and a named member's row
/// outlives their account without colliding with those anonymous ones.
#[tokio::test]
#[ignore]
async fn an_app_acknowledgement_names_only_a_linked_member_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, _, id) = seed(&pool, "incackapp").await;
    let olena = make_user(&pool, "incackappmember").await;
    sqlx::query("INSERT INTO memberships (user_id, org_id, role) VALUES ($1, $2, 'member')")
        .bind(olena.0)
        .bind(org.0)
        .execute(&pool)
        .await
        .expect("add olena to the org");
    let store = PgIncidentOpsStore::new(pool.clone());
    let listed = |actor| {
        let store = &store;
        async move {
            store
                .acknowledge(org, id, actor, None, None)
                .await
                .expect("acknowledge")
                .listed
        }
    };

    let press = |app, who: &str, member| {
        Actor::App(AppPress {
            app,
            sender: uptimepage::security::app_link::external_id("s3cret", who),
            member,
        })
    };
    assert!(listed(press(LinkedApp::Telegram, "taras", None)).await);
    assert!(
        !listed(press(LinkedApp::Telegram, "taras", None)).await,
        "the same unlinked person pressing again"
    );
    assert!(
        listed(press(LinkedApp::Telegram, "mykola", None)).await,
        "someone else nobody linked"
    );
    assert!(listed(press(LinkedApp::Pushover, "taras", None)).await);
    assert!(listed(press(LinkedApp::Discord, "taras", None)).await);
    assert!(listed(press(LinkedApp::Telegram, "olena", Some(olena))).await);
    assert!(
        !listed(Actor::User(olena)).await,
        "olena on the web is the olena who pressed in Telegram"
    );

    let kinds: Vec<String> = sqlx::query_scalar(
        "SELECT actor_type FROM incident_events \
         WHERE incident_id = $1 AND kind = 'acknowledged' ORDER BY occurred_at, id",
    )
    .bind(id)
    .fetch_all(&pool)
    .await
    .expect("acknowledged events");
    assert_eq!(
        kinds,
        ["telegram", "telegram", "pushover", "discord", "telegram"]
    );
    let named_senders: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM incident_acknowledgements \
         WHERE incident_id = $1 AND NOT anonymous AND sender IS NOT NULL",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .expect("count named senders");
    assert_eq!(named_senders, 0, "a named acknowledgement keeps no sender");

    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(olena.0)
        .execute(&pool)
        .await
        .expect("delete olena's account beside an anonymous Telegram row");
    let who: Vec<(ActorType, Option<uptimepage::domain::UserId>, bool)> = store
        .acknowledgements(org, &[id])
        .await
        .expect("list")
        .remove(&id)
        .expect("acknowledged")
        .iter()
        .map(|a| (a.actor_type, a.actor_id, a.anonymous))
        .collect();
    assert_eq!(
        who,
        [
            (ActorType::Telegram, None, true),
            (ActorType::Telegram, None, true),
            (ActorType::Pushover, None, true),
            (ActorType::Discord, None, true),
            (ActorType::Telegram, None, false),
        ]
    );
}

/// A resolve that lands twice writes the second to the internal timeline, but
/// the customer-facing page does not get told the same thing twice.
#[tokio::test]
#[ignore]
async fn a_repeated_resolve_posts_one_public_update_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, user, id) = seed(&pool, "increresolve").await;
    let store = PgIncidentOpsStore::new(pool.clone());

    store
        .publish(
            org,
            id,
            Some("outage".into()),
            None,
            None,
            Actor::User(user),
        )
        .await
        .expect("publish");
    store
        .resolve(org, id, Actor::User(user), Some("fixed".into()))
        .await
        .expect("resolve");
    store
        .resolve(org, id, Actor::User(user), Some("still fixed".into()))
        .await
        .expect("resolve again");

    let events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM incident_events WHERE incident_id = $1 AND kind = 'resolved'",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .expect("count events");
    assert_eq!(events, 2, "both actions are on the internal timeline");

    let updates: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM incident_updates WHERE incident_id = $1 AND phase = 'resolved'",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .expect("count updates");
    assert_eq!(updates, 1);
}

/// The episode guard, on the real SQL: a page from before a resolve/reopen must
/// not silence the outage that followed it. Counted off the append-only
/// timeline and checked under the same lock as the transition.
#[tokio::test]
#[ignore]
async fn an_ack_pinned_to_a_finished_episode_is_refused_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, user, id) = seed(&pool, "incepisode").await;
    let store = PgIncidentOpsStore::new(pool.clone());

    assert_eq!(store.generation(org, id).await.unwrap(), Some(0));
    store
        .resolve(org, id, Actor::User(user), None)
        .await
        .expect("resolve");
    store
        .reopen(org, id, Actor::User(user), None)
        .await
        .expect("reopen");
    assert_eq!(store.generation(org, id).await.unwrap(), Some(1));

    let outcome = store
        .acknowledge(
            org,
            id,
            Actor::Link,
            Some("from the old page".into()),
            Some(0),
        )
        .await
        .expect("acknowledge")
        .outcome;
    assert!(
        matches!(outcome, LifecycleOutcome::Stale),
        "expected Stale, got {outcome:?}"
    );
    let after = store.get(org, id).await.unwrap().expect("incident");
    assert_eq!(after.state, IncidentState::Triggered);
    assert_eq!(after.acknowledged_at, None);

    // A refusal leaves no trace on the timeline: nothing happened.
    let acks: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM incident_events WHERE incident_id = $1 AND kind = 'acknowledged'",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .expect("count acks");
    assert_eq!(acks, 0);

    // The page for the outage that is actually running does work.
    let outcome = store
        .acknowledge(
            org,
            id,
            Actor::Link,
            Some("from the new page".into()),
            Some(1),
        )
        .await
        .expect("acknowledge")
        .outcome;
    assert_eq!(
        updated(outcome).state,
        IncidentState::Acknowledged,
        "the current episode's page still acknowledges"
    );

    // A console ack pins no episode and is unaffected by any of this.
    assert_eq!(store.generation(org, Uuid::now_v7()).await.unwrap(), None);
}

/// The same guard for Resolve, on the real SQL, plus the rule that a press on
/// a closed incident is refused instead of recorded as a second resolve.
#[tokio::test]
#[ignore]
async fn a_resolve_pinned_to_a_finished_episode_or_a_closed_incident_is_refused_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, user, id) = seed(&pool, "incresolveepisode").await;
    let store = PgIncidentOpsStore::new(pool.clone());
    let resolved_events = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM incident_events WHERE incident_id = $1 AND kind = 'resolved'",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .expect("count resolved events")
    };

    let outcome = store
        .resolve_episode(org, id, Actor::User(user), 5)
        .await
        .expect("resolve");
    assert!(matches!(outcome, LifecycleOutcome::Stale), "{outcome:?}");
    assert_eq!(resolved_events().await, 0);

    let outcome = store
        .resolve_episode(org, id, Actor::User(user), 0)
        .await
        .expect("resolve");
    let closed = updated(outcome);
    assert_eq!(closed.state, IncidentState::Resolved);
    assert_eq!(closed.resolved_by, Some(user));
    assert_eq!(resolved_events().await, 1);

    let outcome = store
        .resolve_episode(org, id, Actor::User(user), 0)
        .await
        .expect("resolve again");
    assert!(
        matches!(outcome, LifecycleOutcome::IllegalTransition(_)),
        "{outcome:?}"
    );
    assert_eq!(resolved_events().await, 1, "nothing recorded twice");

    store
        .reopen(org, id, Actor::User(user), None)
        .await
        .expect("reopen");
    let outcome = store
        .resolve_episode(org, id, Actor::User(user), 0)
        .await
        .expect("resolve");
    assert!(matches!(outcome, LifecycleOutcome::Stale), "{outcome:?}");
    let outcome = store
        .resolve_episode(org, id, Actor::User(user), 1)
        .await
        .expect("resolve");
    assert_eq!(updated(outcome).state, IncidentState::Resolved);
}

/// A Pushover page carries the episode it belonged to, so an acknowledgement
/// that arrives in the provider's app long after a reopen cannot land on the
/// outage that followed. The engine must not have to rely on the reopen having
/// cancelled the receipt: the reopen signal can be dropped under load, and the
/// cancel itself can fail.
#[tokio::test]
#[ignore]
async fn an_emergency_receipt_remembers_the_outage_it_paged_for_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, user, id) = seed(&pool, "increceiptgen").await;
    let store = PgIncidentOpsStore::new(pool.clone());
    let channel_id: Uuid = sqlx::query_scalar(
        "INSERT INTO notification_channels (org_id, name, kind, config) \
         VALUES ($1, 'pager', 'pushover', '{}'::jsonb) RETURNING id",
    )
    .bind(org.0)
    .fetch_one(&pool)
    .await
    .expect("insert channel");

    let record = |receipt: &str| {
        let receipt = receipt.to_string();
        async {
            store
                .record_notification(NewIncidentNotification {
                    org,
                    incident_id: id,
                    escalation_level: None,
                    target_user_id: None,
                    channel_id: Some(channel_id),
                    transport: "pushover".to_string(),
                    reason: NotificationReason::Opened,
                    status: NotificationStatus::Sent,
                    attempt: 1,
                    error: None,
                    sent_at: Some(chrono::Utc::now()),
                    episode: 0,
                })
                .await
                .expect("record notification");
            let row: Uuid = sqlx::query_scalar(
                "UPDATE incident_notifications SET provider_receipt = $2 \
                 WHERE id = (SELECT id FROM incident_notifications \
                             WHERE incident_id = $1 ORDER BY created_at DESC LIMIT 1) \
                 RETURNING id",
            )
            .bind(id)
            .bind(receipt)
            .fetch_one(&pool)
            .await
            .expect("attach receipt");
            row
        }
    };

    let first = record("rcpt-first").await;
    store
        .resolve(org, id, Actor::User(user), None)
        .await
        .expect("resolve");
    store
        .reopen(org, id, Actor::User(user), None)
        .await
        .expect("reopen");
    let second = record("rcpt-second").await;

    let acks = store
        .emergency_acks_for_incident(org, id)
        .await
        .expect("emergency acks");
    let gen_of = |row: Uuid| {
        acks.iter()
            .find(|a| a.id == row)
            .map(|a| a.generation)
            .expect("receipt listed")
    };
    assert_eq!(gen_of(first), 0, "paged before the reopen");
    assert_eq!(gen_of(second), 1, "paged after it");

    // The old page cannot take the new outage; the new one can.
    assert!(matches!(
        store
            .acknowledge(org, id, Actor::Link, None, Some(gen_of(first)))
            .await
            .expect("acknowledge")
            .outcome,
        LifecycleOutcome::Stale
    ));
    assert_eq!(
        store.get(org, id).await.unwrap().unwrap().state,
        IncidentState::Triggered
    );
    assert_eq!(
        updated(
            store
                .acknowledge(org, id, Actor::Link, None, Some(gen_of(second)))
                .await
                .expect("acknowledge")
                .outcome
        )
        .state,
        IncidentState::Acknowledged
    );
}

async fn seed_status_page(pool: &PgPool, org: OrgId) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO status_pages (org_id, slug, name, enabled) VALUES ($1, $2, 'p', true) \
         RETURNING id",
    )
    .bind(org.0)
    .bind(unique_slug("incpage"))
    .fetch_one(pool)
    .await
    .expect("insert status page")
}

fn refused_with(err: uptimepage::error::AppError, want: &str) {
    match err {
        uptimepage::error::AppError::BadRequest { code, .. } => assert_eq!(code, want),
        other => panic!("expected {want}, got {other:?}"),
    }
}

/// With no monitor there is no component to route by, so the pages it shows
/// on are exactly the ones named, and publishing to none is refused rather
/// than reported as a success nobody can see.
#[tokio::test]
#[ignore]
async fn an_incident_without_a_monitor_is_published_to_the_pages_it_names_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, user, _) = seed(&pool, "incpages").await;
    let store = PgIncidentOpsStore::new(pool.clone());
    let first = seed_status_page(&pool, org).await;
    let second = seed_status_page(&pool, org).await;
    let codes = uptimepage::error::codes::INCIDENT_STATUS_PAGE_REQUIRED;

    let bare = store
        .declare(
            org,
            NewManualIncident {
                title: "network outage".into(),
                ..Default::default()
            },
            Actor::User(user),
        )
        .await
        .expect("declare");
    refused_with(
        store
            .publish(org, bare.id, None, None, None, Actor::User(user))
            .await
            .expect_err("no page to show it on"),
        codes,
    );
    let still: String = sqlx::query_scalar("SELECT visibility FROM incidents WHERE id = $1")
        .bind(bare.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(still, "internal", "a refused publish leaves it internal");

    store
        .publish(
            org,
            bare.id,
            None,
            None,
            Some(vec![first, second, first]),
            Actor::User(user),
        )
        .await
        .expect("publish to two pages")
        .expect("incident exists");
    let mut want = vec![first, second];
    want.sort();
    assert_eq!(store.status_pages(org, bare.id).await.unwrap(), want);

    store
        .publish(
            org,
            bare.id,
            None,
            None,
            Some(vec![second]),
            Actor::User(user),
        )
        .await
        .expect("narrow to one page");
    assert_eq!(
        store.status_pages(org, bare.id).await.unwrap(),
        vec![second]
    );
    let published: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT metadata->'status_page_ids' FROM org_audit_log \
         WHERE org_id = $1 AND action = 'incident.published' ORDER BY occurred_at",
    )
    .bind(org.0)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        published,
        vec![serde_json::json!(want), serde_json::json!([second])],
        "each publish records the pages it left the incident on"
    );

    let paged = store
        .declare(
            org,
            NewManualIncident {
                title: "dns outage".into(),
                status_page_ids: vec![first],
                ..Default::default()
            },
            Actor::User(user),
        )
        .await
        .expect("declare with a page");
    let declared: Vec<Option<serde_json::Value>> = sqlx::query_scalar(
        "SELECT metadata->'status_page_ids' FROM org_audit_log \
         WHERE org_id = $1 AND action = 'incident.declared' \
           AND metadata->>'incident_id' IN ($2::text, $3::text) ORDER BY occurred_at",
    )
    .bind(org.0)
    .bind(bare.id)
    .bind(paged.id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(declared, vec![None, Some(serde_json::json!([first]))]);

    refused_with(
        store
            .publish(org, bare.id, None, None, Some(vec![]), Actor::User(user))
            .await
            .expect_err("clearing every page"),
        codes,
    );
    assert_eq!(
        store.status_pages(org, bare.id).await.unwrap(),
        vec![second],
        "a refused publish keeps the pages it had"
    );
}

/// A page id from another org reads as unknown, and nothing is linked.
#[tokio::test]
#[ignore]
async fn an_incident_cannot_be_posted_to_another_orgs_page_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, user, _) = seed(&pool, "incpagex").await;
    let (other_org, _, _) = seed(&pool, "incpagey").await;
    let store = PgIncidentOpsStore::new(pool.clone());
    let mine = seed_status_page(&pool, org).await;
    let theirs = seed_status_page(&pool, other_org).await;

    refused_with(
        store
            .declare(
                org,
                NewManualIncident {
                    title: "x".into(),
                    status_page_ids: vec![mine, theirs],
                    ..Default::default()
                },
                Actor::User(user),
            )
            .await
            .expect_err("foreign page"),
        uptimepage::error::codes::INVALID_STATUS_PAGE_ID,
    );
    let linked: i64 =
        sqlx::query_scalar("SELECT count(*) FROM incident_status_pages WHERE status_page_id = $1")
            .bind(theirs)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(linked, 0);
    let declared: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM incidents WHERE org_id = $1 AND origin = 'manual'",
    )
    .bind(org.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(declared, 0, "the declaration rolled back with its pages");
}

/// A monitor's incident shows wherever the monitor does, so naming pages for
/// it is refused rather than silently ignored.
#[tokio::test]
#[ignore]
async fn pages_are_refused_for_an_incident_with_a_monitor_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, user, id) = seed(&pool, "incpagemon").await;
    let store = PgIncidentOpsStore::new(pool.clone());
    let page = seed_status_page(&pool, org).await;
    let codes = uptimepage::error::codes::INCIDENT_STATUS_PAGES_WITH_MONITOR;
    let target: Uuid = sqlx::query_scalar("SELECT target_id FROM incidents WHERE id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();

    refused_with(
        store
            .publish(org, id, None, None, Some(vec![page]), Actor::User(user))
            .await
            .expect_err("pages on a monitor's incident"),
        codes,
    );
    refused_with(
        store
            .declare(
                org,
                NewManualIncident {
                    target_id: Some(target),
                    status_page_ids: vec![page],
                    ..Default::default()
                },
                Actor::User(user),
            )
            .await
            .expect_err("pages on a monitor's declaration"),
        codes,
    );
}

/// Lines the platform words itself are marked so a listing can leave them
/// out, even when posted under the person who acted; their own words are not.
#[tokio::test]
#[ignore]
async fn default_public_lines_are_marked_generated_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let store = PgIncidentOpsStore::new(pool.clone());
    let lines = |id: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_as::<_, (String, String, bool)>(
                "SELECT phase, message, generated FROM incident_updates \
                 WHERE incident_id = $1 ORDER BY posted_at, id",
            )
            .bind(id)
            .fetch_all(&pool)
            .await
            .unwrap()
        }
    };

    let (org, user, id) = seed(&pool, "incgendefault").await;
    store
        .publish(org, id, None, None, None, Actor::User(user))
        .await
        .unwrap()
        .expect("published");
    store
        .resolve(org, id, Actor::User(user), None)
        .await
        .expect("resolve");
    assert_eq!(
        lines(id).await,
        [
            (
                "investigating".to_string(),
                "We are investigating this incident.".to_string(),
                true
            ),
            (
                "resolved".to_string(),
                "This incident has been resolved.".to_string(),
                true
            ),
        ]
    );

    let (org, user, id) = seed(&pool, "incgenwritten").await;
    store
        .publish(
            org,
            id,
            None,
            Some("Payments are failing".into()),
            None,
            Actor::User(user),
        )
        .await
        .unwrap()
        .expect("published");
    store
        .resolve(org, id, Actor::User(user), Some("Rolled back".into()))
        .await
        .expect("resolve");
    assert!(
        lines(id).await.iter().all(|(_, _, generated)| !generated),
        "the operator's own words"
    );
}

/// When it was closed by the database clock, and when its last `resolved`
/// update was posted.
async fn close_marks(
    pool: &PgPool,
    id: Uuid,
) -> (
    Option<chrono::DateTime<chrono::Utc>>,
    Option<chrono::DateTime<chrono::Utc>>,
) {
    sqlx::query_as(
        "SELECT i.resolved_at,
                (SELECT max(u.posted_at) FROM incident_updates u
                 WHERE u.incident_id = i.id AND u.phase = 'resolved')
         FROM incidents i WHERE i.id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn make_public(pool: &PgPool, id: Uuid) {
    sqlx::query("UPDATE incidents SET visibility = 'public' WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
}

/// A page that kept an incident after its monitor left reads `resolved_at` to
/// tell the closing update from what was said before it, so every close must
/// stamp it with its own update's time, and a reopen must clear it.
#[tokio::test]
#[ignore]
async fn every_close_stamps_resolved_at_at_its_closing_update_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let ops = PgIncidentOpsStore::new(pool.clone());

    let (org, user, by_hand) = seed(&pool, "incstamp").await;
    make_public(&pool, by_hand).await;
    ops.resolve(org, by_hand, Actor::User(user), None)
        .await
        .unwrap();
    let (at, closing) = close_marks(&pool, by_hand).await;
    assert!(at.is_some(), "resolve");
    assert_eq!(at, closing, "resolve stamps its closing update's time");

    let (org, _, auto) = seed(&pool, "incstamp").await;
    make_public(&pool, auto).await;
    ops.auto_resolve(org, auto).await.unwrap();
    let (at, closing) = close_marks(&pool, auto).await;
    assert!(at.is_some(), "auto resolve");
    assert_eq!(at, closing);

    let (org, _, recovered) = seed(&pool, "incstamp").await;
    make_public(&pool, recovered).await;
    use uptimepage::public_status::incident_writer::{IncidentStore, PgIncidentStore};
    assert!(
        PgIncidentStore::new(pool.clone())
            .close(
                org,
                recovered,
                chrono::Utc::now() - chrono::Duration::minutes(3)
            )
            .await
            .unwrap()
            .is_some()
    );
    let (at, closing) = close_marks(&pool, recovered).await;
    assert!(at.is_some(), "the monitor recovering");
    assert_eq!(at, closing, "the check's own time is ended_at, not this");

    let (org, _, _) = seed(&pool, "incstamp").await;
    let target: Uuid = sqlx::query_scalar(
        r#"INSERT INTO targets (org_id, name, check_spec, interval_secs)
           VALUES ($1, 'deleted', '{"type":"http","url":"https://example.com/"}'::jsonb, 30)
           RETURNING id"#,
    )
    .bind(org.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    let orphaned: Uuid = sqlx::query_scalar(
        "INSERT INTO incidents (org_id, target_id, started_at, status_at_start) \
         VALUES ($1, $2, now() - interval '5 minutes', 'down') RETURNING id",
    )
    .bind(org.0)
    .bind(target)
    .fetch_one(&pool)
    .await
    .unwrap();
    uptimepage::storage::TargetStore::delete(
        &uptimepage::storage::PostgresTargetStore::from_pool(pool.clone(), None),
        org,
        target,
        None,
    )
    .await
    .unwrap();
    assert!(
        close_marks(&pool, orphaned).await.0.is_some(),
        "monitor delete"
    );

    let (org, user, reopened) = seed(&pool, "incstamp").await;
    ops.resolve(org, reopened, Actor::User(user), None)
        .await
        .unwrap();
    ops.reopen(org, reopened, Actor::User(user), None)
        .await
        .unwrap();
    assert!(
        close_marks(&pool, reopened).await.0.is_none(),
        "an incident running again is not closed"
    );
}

async fn webhook_channel_pg(pool: &PgPool, org: OrgId) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO notification_channels (org_id, name, kind, config) \
         VALUES ($1, $2, 'webhook', '{}'::jsonb) RETURNING id",
    )
    .bind(org.0)
    .bind(format!("ops-{}", Uuid::now_v7()))
    .fetch_one(pool)
    .await
    .expect("insert channel")
}

fn queued_pg(
    org: OrgId,
    incident_id: Uuid,
    channel: Uuid,
    episode: i64,
) -> NewIncidentNotification {
    NewIncidentNotification {
        org,
        incident_id,
        escalation_level: Some(1),
        target_user_id: None,
        channel_id: Some(channel),
        transport: "webhook".into(),
        reason: NotificationReason::Opened,
        status: NotificationStatus::Queued,
        attempt: 1,
        error: None,
        sent_at: None,
        episode,
    }
}

/// One page, one transaction: its rows, its timeline line and its bookkeeping
/// commit together, and nothing is written once the page no longer applies.
#[tokio::test]
#[ignore]
async fn a_fan_out_records_whole_or_not_at_all_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, user, id) = seed(&pool, "incfan").await;
    let store = PgIncidentOpsStore::new(pool.clone());
    let (a, b) = (
        webhook_channel_pg(&pool, org).await,
        webhook_channel_pg(&pool, org).await,
    );
    let policy: Uuid = sqlx::query_scalar(
        "INSERT INTO escalation_policies (org_id, name) VALUES ($1, 'p') RETURNING id",
    )
    .bind(org.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    let fan = |episode, kind| FanOut {
        org,
        incident_id: id,
        episode,
        rows: vec![
            queued_pg(org, id, a, episode),
            queued_pg(org, id, b, episode),
        ],
        events: vec![(IncidentEventKind::Notified, "paged two".into())],
        kind,
    };

    let next_at = chrono::Utc::now() + chrono::Duration::minutes(5);
    let arm = uptimepage::storage::Arming {
        policy_id: policy,
        level: 1,
        next_at: Some(next_at),
    };
    sqlx::query("UPDATE incidents SET page_owed_at = now() WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let ids = store
        .record_fan_out(fan(0, FanOutKind::Opening(Some(arm))))
        .await
        .unwrap()
        .expect("recorded");
    let rows = store.notifications_for(org, id).await.unwrap();
    let mut recorded: Vec<Uuid> = rows.iter().map(|n| n.id).collect();
    recorded.sort();
    let mut returned = ids.clone();
    returned.sort();
    assert_eq!(recorded, returned);
    assert_eq!(
        rows.iter().find(|n| n.id == ids[0]).unwrap().channel_id,
        Some(a),
        "ids come back in the order given"
    );
    let inc = store.get(org, id).await.unwrap().unwrap();
    assert_eq!(inc.escalation_policy_id, Some(policy));
    assert_eq!(inc.escalation_level, 1);
    let claim = inc.next_escalation_at.expect("armed");
    assert!(
        store
            .timeline(org, id)
            .await
            .unwrap()
            .iter()
            .any(|e| e.message.as_deref() == Some("paged two"))
    );

    // A rung records only under the claim the timer holds.
    let rung = |claim| FanOutKind::Rung {
        claim,
        level: 2,
        round: 0,
        next_at: None,
    };
    let wrong = store
        .record_fan_out(fan(0, rung(claim + chrono::Duration::seconds(1))))
        .await
        .unwrap();
    assert_eq!(wrong, None);
    sqlx::query("UPDATE incidents SET recovering_since = now() WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let back_up = store.record_fan_out(fan(0, rung(claim))).await.unwrap();
    assert_eq!(back_up, None, "no rung while the monitor is back up");
    sqlx::query("UPDATE incidents SET recovering_since = NULL WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(store.notifications_for(org, id).await.unwrap().len(), 2);
    store
        .record_fan_out(fan(0, rung(claim)))
        .await
        .unwrap()
        .expect("held claim");
    let inc = store.get(org, id).await.unwrap().unwrap();
    assert_eq!(inc.escalation_level, 2);
    assert_eq!(inc.next_escalation_at, None);

    // A reminder records only while the monitor is still down.
    sqlx::query("UPDATE incidents SET recovering_since = now() WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let recovering = store
        .record_fan_out(fan(0, FanOutKind::Reminder))
        .await
        .unwrap();
    assert_eq!(recovering, None);
    sqlx::query("UPDATE incidents SET recovering_since = NULL WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    store
        .record_fan_out(fan(0, FanOutKind::Reminder))
        .await
        .unwrap()
        .expect("reminded");
    let count: i32 = sqlx::query_scalar("SELECT renotify_count FROM incidents WHERE id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);

    // A page decided before a reopen records nothing.
    store.resolve(org, id, Actor::System, None).await.unwrap();
    store
        .reopen(org, id, Actor::User(user), None)
        .await
        .unwrap();
    let before = store.notifications_for(org, id).await.unwrap().len();
    let stale = store
        .record_fan_out(fan(0, FanOutKind::Opening(None)))
        .await
        .unwrap();
    assert_eq!(stale, None);
    assert_eq!(
        store.notifications_for(org, id).await.unwrap().len(),
        before
    );
    store
        .record_fan_out(fan(1, FanOutKind::Opening(None)))
        .await
        .unwrap()
        .expect("the current episode's page");

    // Once resolved, no page records: the outage it would announce is over.
    store.resolve(org, id, Actor::System, None).await.unwrap();
    let over = store
        .record_fan_out(fan(1, FanOutKind::Opening(None)))
        .await
        .unwrap();
    assert_eq!(over, None);
    store
        .reopen(org, id, Actor::User(user), None)
        .await
        .unwrap();

    // A channel deleted meanwhile fails the page whole (episode 2 since the
    // second reopen).
    sqlx::query("DELETE FROM notification_channels WHERE id = $1")
        .bind(b)
        .execute(&pool)
        .await
        .unwrap();
    let before = store.notifications_for(org, id).await.unwrap().len();
    assert!(
        store
            .record_fan_out(fan(2, FanOutKind::Opening(None)))
            .await
            .is_err()
    );
    assert_eq!(
        store.notifications_for(org, id).await.unwrap().len(),
        before,
        "the row for the surviving channel rolled back with it"
    );
}

#[tokio::test]
#[ignore]
async fn a_late_outcome_never_overwrites_a_later_attempts_and_a_delivery_is_final_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, _user, id) = seed(&pool, "inclate").await;
    let store = PgIncidentOpsStore::new(pool.clone());
    let channel = webhook_channel_pg(&pool, org).await;
    let row = store
        .record_notification(queued_pg(org, id, channel, 0))
        .await
        .unwrap();
    let outcome = |status, attempt| NotificationOutcome {
        status,
        attempt,
        error: None,
        sent_at: None,
        next_attempt_at: None,
        provider_receipt: None,
    };
    let mark = async |status, attempt| {
        store
            .mark_notification(org, row, outcome(status, attempt))
            .await
            .unwrap();
        let rows = store.notifications_for(org, id).await.unwrap();
        (rows[0].status, rows[0].attempt)
    };
    use NotificationStatus::{Failed, Sent};
    assert_eq!(mark(Failed, 2).await, (Failed, 2), "the takeover failed");
    assert_eq!(
        mark(Failed, 1).await,
        (Failed, 2),
        "an older failure is dropped"
    );
    assert_eq!(
        mark(Sent, 1).await,
        (Sent, 2),
        "a late delivery settles the row"
    );
    assert_eq!(mark(Failed, 3).await, (Sent, 2), "and stays settled");
}

/// The attempt cap counts attempts that ended; a queued row's never did.
#[tokio::test]
#[ignore]
async fn a_queued_row_is_taken_over_whatever_the_attempt_cap_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, _user, id) = seed(&pool, "inccap").await;
    let store = PgIncidentOpsStore::new(pool.clone());
    let channel = webhook_channel_pg(&pool, org).await;
    let queued = store
        .record_notification(queued_pg(org, id, channel, 0))
        .await
        .unwrap();
    let failed = store
        .record_notification(NewIncidentNotification {
            status: NotificationStatus::Failed,
            ..queued_pg(org, id, channel, 0)
        })
        .await
        .unwrap();
    let later = chrono::Utc::now() + chrono::Duration::seconds(QUEUED_TAKEOVER_SECS + 1);
    let pending: Vec<Uuid> = store
        .pending_notifications(later, 1000, 1)
        .await
        .unwrap()
        .iter()
        .map(|p| p.id)
        .collect();
    assert!(pending.contains(&queued));
    assert!(
        !pending.contains(&failed),
        "a failed attempt at the cap is done"
    );
}

#[tokio::test]
async fn a_queued_row_is_taken_over_whatever_the_attempt_cap_in_memory() {
    let store = InMemoryIncidentOpsStore::new();
    let org = OrgId(Uuid::from_u128(1));
    let row = |status| NewIncidentNotification {
        status,
        ..queued_pg(org, Uuid::from_u128(2), Uuid::from_u128(3), 0)
    };
    let queued = store
        .record_notification(row(NotificationStatus::Queued))
        .await
        .unwrap();
    store
        .record_notification(row(NotificationStatus::Failed))
        .await
        .unwrap();
    let later = chrono::Utc::now() + chrono::Duration::seconds(QUEUED_TAKEOVER_SECS + 1);
    let pending = store.pending_notifications(later, 50, 1).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, queued);
}

/// A hold on a paused or plan-held monitor waits for it to come back, rather
/// than being let go into a page that cannot go out.
#[tokio::test]
#[ignore]
async fn the_release_scans_wait_for_a_paused_or_held_monitor_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let store = PgIncidentOpsStore::new(pool.clone());
    for transport in ["damped", "maintenance"] {
        let (org, _user, id) = seed(&pool, "increl").await;
        store
            .record_notification(NewIncidentNotification {
                org,
                incident_id: id,
                escalation_level: None,
                target_user_id: None,
                channel_id: None,
                transport: transport.into(),
                reason: NotificationReason::Opened,
                status: NotificationStatus::Suppressed,
                attempt: 0,
                error: None,
                sent_at: None,
                episode: 0,
            })
            .await
            .unwrap();
        sqlx::query(
            "UPDATE incident_notifications SET created_at = now() - interval '1 hour' \
             WHERE incident_id = $1",
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
        let due = async || {
            let scan = match transport {
                "damped" => {
                    store
                        .due_for_flap_release(
                            chrono::Utc::now(),
                            chrono::Duration::minutes(10),
                            1000,
                        )
                        .await
                }
                _ => store.due_for_maintenance_release(1000).await,
            };
            scan.unwrap().iter().any(|d| d.id == id)
        };
        let set = async |sql: &str| {
            sqlx::query(sql).bind(id).execute(&pool).await.unwrap();
        };
        assert!(due().await, "{transport}: due while watched");
        set("UPDATE targets SET enabled = false WHERE id = (SELECT target_id FROM incidents WHERE id = $1)").await;
        assert!(!due().await, "{transport}: waits while paused");
        set("UPDATE targets SET enabled = true, plan_hold_at = now() WHERE id = (SELECT target_id FROM incidents WHERE id = $1)").await;
        assert!(!due().await, "{transport}: waits while held");
        set("UPDATE targets SET plan_hold_at = NULL WHERE id = (SELECT target_id FROM incidents WHERE id = $1)").await;
        assert!(due().await, "{transport}: due again once back");
    }
}

/// A resolve run inside a caller's transaction writes nothing that outlives a
/// rollback: not the row, the timeline, the audit trail or the public update.
/// The committed run after it proves each count can move.
#[tokio::test]
#[ignore]
async fn a_resolve_rolled_back_with_its_caller_leaves_no_trace_pg() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (org, _user, incident) = seed(&pool, "incrollback").await;
    sqlx::query("UPDATE incidents SET visibility = 'public' WHERE id = $1")
        .bind(incident)
        .execute(&pool)
        .await
        .unwrap();
    let trace = async || -> (String, i64, i64, i64) {
        sqlx::query_as(
            "SELECT i.state, \
                    (SELECT count(*) FROM incident_events e WHERE e.incident_id = i.id), \
                    (SELECT count(*) FROM incident_updates u WHERE u.incident_id = i.id), \
                    (SELECT count(*) FROM org_audit_log a WHERE a.org_id = i.org_id) \
             FROM incidents i WHERE i.id = $1",
        )
        .bind(incident)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let before = trace().await;

    let mut tx = pool.begin().await.unwrap();
    let outcome = auto_resolve_in_tx(&mut tx, org, incident).await.unwrap();
    assert!(
        matches!(outcome, LifecycleOutcome::Updated(_)),
        "{outcome:?}"
    );
    tx.rollback().await.unwrap();
    assert_eq!(trace().await, before, "a rollback keeps nothing");

    let mut tx = pool.begin().await.unwrap();
    auto_resolve_in_tx(&mut tx, org, incident).await.unwrap();
    tx.commit().await.unwrap();
    let (state, events, updates, audit) = trace().await;
    assert_eq!(state, "resolved");
    assert_eq!(events, before.1 + 1, "the resolve is on the timeline");
    assert_eq!(updates, before.2 + 1, "the public resolution is posted");
    assert_eq!(audit, before.3, "a system resolve writes no audit row");
}
