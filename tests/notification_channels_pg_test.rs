//! Live-Postgres contract for `notification_channels`: cross-tenant isolation
//! on every store method, the per-org quota cap, secrets sealed at rest by the
//! credentials KEK, the org scoping of the channel-id lookup that the
//! target→channel binding IDOR guard (`verify_alert_channels`) is built on,
//! and the binding rows against concurrent saves and deletes.
//! The in-memory suite (`notification_channels_test`) covers the
//! HTTP/redaction contract; this one exercises the real SQL.
//!
//! Live-PG ignored: needs `DATABASE_URL`. Migrations are auto-applied by
//! `pg_pool_from_env` on first connect — point it at a throwaway DB to also
//! validate the migrations themselves.

use crate::common;

use std::time::Duration;

use chrono::Utc;
use uptimepage::domain::{
    AlertAction, AlertBinding, ChannelConfig, ChannelKind, CheckSpec, DiscordAppConfig,
    EmailConfig, ExpectedStatus, NewIncidentNotification, NewNotificationChannel, NewTarget,
    NotificationChannelUpdate, NotificationReason, NotificationStatus, NtfyConfig, SlackAppConfig,
    SlackConfig, TargetAlerts, TargetUpdate, WriteSource,
};
use uptimepage::error::AppError;
use uptimepage::error::codes;
use uptimepage::storage::traits::ChannelEdit;
use uptimepage::storage::{
    Actor, IncidentOpsStore, NotificationChannelStore, PgIncidentOpsStore,
    PgNotificationChannelStore, PostgresTargetStore, TargetStore, create_org_with_owner,
};
use uuid::Uuid;

use common::{default_http_check, make_user, pg_pool_from_env, test_cipher, unique_slug};

fn slack(name: &str, secret: &str) -> NewNotificationChannel {
    NewNotificationChannel {
        name: name.into(),
        config: ChannelConfig::Slack(SlackConfig {
            webhook_url: format!("https://hooks.slack.com/services/{secret}"),
            mention: None,
        }),
        enabled: true,
        auto_bind_tags: Vec::new(),
        acknowledge_button: true,
        resolve_button: false,
    }
}

/// Two owner-orgs (one user each). Returns `(org_a, org_b, user_a, user_b)`.
async fn two_orgs(
    pool: &sqlx::PgPool,
    tag: &str,
) -> (
    uptimepage::domain::OrgId,
    uptimepage::domain::OrgId,
    uptimepage::domain::UserId,
    uptimepage::domain::UserId,
) {
    let user_a = make_user(pool, tag).await;
    let user_b = make_user(pool, tag).await;
    let org_a = create_org_with_owner(pool, user_a, &unique_slug(tag), "A")
        .await
        .unwrap()
        .expect("org a")
        .id;
    let org_b = create_org_with_owner(pool, user_b, &unique_slug(tag), "B")
        .await
        .unwrap()
        .expect("org b")
        .id;
    (org_a, org_b, user_a, user_b)
}

async fn cleanup(
    pool: &sqlx::PgPool,
    orgs: &[uptimepage::domain::OrgId],
    users: &[uptimepage::domain::UserId],
) {
    let _ = sqlx::query("DELETE FROM organizations WHERE id = ANY($1)")
        .bind(orgs.iter().map(|o| o.0).collect::<Vec<_>>())
        .execute(pool)
        .await;
    let _ = sqlx::query("DELETE FROM users WHERE id = ANY($1)")
        .bind(users.iter().map(|u| u.0).collect::<Vec<_>>())
        .execute(pool)
        .await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL — run via DATABASE_URL=... cargo test -- --ignored"]
async fn channels_isolated_across_orgs_live_pg() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let (org_a, org_b, user_a, user_b) = two_orgs(&pool, "nc-iso").await;
    let store = PgNotificationChannelStore::new(pool.clone(), None);

    let ch = store
        .create(
            org_a,
            slack("A Ops", "T/B/aaa"),
            WriteSource::Ui,
            i64::MAX,
            None,
        )
        .await
        .expect("A creates its channel");

    // B cannot see A's channel on any read path …
    assert!(store.get(org_b, ch.id).await.unwrap().is_none());
    assert!(store.list(org_b).await.unwrap().is_empty());
    assert!(
        store
            .existing_channel_ids(org_b, &[ch.id])
            .await
            .unwrap()
            .is_empty()
    );
    // … nor mutate it: update is a no-op miss, delete reports nothing removed.
    assert!(
        store
            .update(
                org_b,
                ch.id,
                NotificationChannelUpdate::default(),
                WriteSource::Ui,
                None,
            )
            .await
            .unwrap()
            .is_none()
    );
    assert!(!store.delete(org_b, ch.id, None).await.unwrap());

    // A still owns it after B's failed attempts.
    let a_view = store.get(org_a, ch.id).await.unwrap().expect("A sees it");
    assert_eq!(a_view.name, "A Ops");
    assert_eq!(store.list(org_a).await.unwrap().len(), 1);
    assert_eq!(
        store.existing_channel_ids(org_a, &[ch.id]).await.unwrap(),
        vec![ch.id]
    );
    assert!(store.delete(org_a, ch.id, None).await.unwrap());

    cleanup(&pool, &[org_a, org_b], &[user_a, user_b]).await;
}

/// The rule lookup reads the org's rule-carrying channels off the org index
/// and folds case in Rust; only live SQL proves the org scope and that the
/// text[] column round-trips.
#[tokio::test]
#[ignore = "requires DATABASE_URL — run via DATABASE_URL=... cargo test -- --ignored"]
async fn tag_rule_lookup_is_org_scoped_live_pg() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let (org_a, org_b, user_a, user_b) = two_orgs(&pool, "nc-rule").await;
    let store = PgNotificationChannelStore::new(pool.clone(), None);

    let mut rule = slack("A db team", "T/B/rule");
    rule.auto_bind_tags = vec!["db".into(), "cache".into()];
    let by_rule = store
        .create(org_a, rule, WriteSource::Ui, 10, Some(user_a))
        .await
        .unwrap();
    // Same rule, other tenant: an overlap query without the org filter would
    // page a stranger's channel.
    let mut theirs = slack("B db team", "T/B/theirs");
    theirs.auto_bind_tags = vec!["db".into()];
    store
        .create(org_b, theirs, WriteSource::Ui, 10, Some(user_b))
        .await
        .unwrap();
    // No rule at all: never matched, whatever the monitor carries.
    store
        .create(
            org_a,
            slack("A plain", "T/B/plain"),
            WriteSource::Ui,
            10,
            Some(user_a),
        )
        .await
        .unwrap();

    // One tag in common is enough, and only the caller's org answers.
    assert_eq!(
        store
            .auto_bound_ids(org_a, &["prod".to_string(), "cache".to_string()])
            .await
            .unwrap(),
        vec![by_rule.id]
    );
    assert!(
        store
            .auto_bound_ids(org_a, &["web".to_string()])
            .await
            .unwrap()
            .is_empty()
    );
    // An untagged monitor matches nothing rather than everything.
    assert!(store.auto_bound_ids(org_a, &[]).await.unwrap().is_empty());

    // Case must not decide who is paged: the rule and the monitor tag are
    // typed on different screens, and a near-miss is silent until an outage.
    assert_eq!(
        store
            .auto_bound_ids(org_a, &["CACHE".to_string()])
            .await
            .unwrap(),
        vec![by_rule.id]
    );
    let mut shouty = slack("A shouty rule", "T/B/shouty");
    shouty.auto_bind_tags = vec!["Prod".into()];
    let by_shouty = store
        .create(org_a, shouty, WriteSource::Ui, 10, Some(user_a))
        .await
        .unwrap();
    assert_eq!(
        store
            .auto_bound_ids(org_a, &["prod".to_string()])
            .await
            .unwrap(),
        vec![by_shouty.id]
    );

    // The rule survives a round-trip and a PATCH replaces it whole.
    assert_eq!(
        store
            .get(org_a, by_rule.id)
            .await
            .unwrap()
            .unwrap()
            .auto_bind_tags,
        vec!["db".to_string(), "cache".to_string()]
    );
    store
        .update(
            org_a,
            by_rule.id,
            NotificationChannelUpdate {
                auto_bind_tags: Some(vec!["web".into()]),
                ..Default::default()
            },
            WriteSource::Ui,
            Some(user_a),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        store
            .auto_bound_ids(org_a, &["web".to_string()])
            .await
            .unwrap(),
        vec![by_rule.id]
    );
    assert!(
        store
            .auto_bound_ids(org_a, &["db".to_string()])
            .await
            .unwrap()
            .is_empty()
    );

    cleanup(&pool, &[org_a, org_b], &[user_a, user_b]).await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL — run via DATABASE_URL=... cargo test -- --ignored"]
async fn quota_cap_is_per_org_live_pg() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let (org_a, org_b, user_a, user_b) = two_orgs(&pool, "nc-cap").await;
    let store = PgNotificationChannelStore::new(pool.clone(), None);
    let cap = 2;
    // Single-threaded: asserts the rejection contract + per-org scoping + live
    // counting. The advisory-lock concurrency that makes the count+INSERT
    // race-safe is covered by the storage-locks unit suite, not here.

    let a1 = store
        .create(org_a, slack("A1", "T/B/a1"), WriteSource::Ui, cap, None)
        .await
        .expect("A #1");
    store
        .create(org_a, slack("A2", "T/B/a2"), WriteSource::Ui, cap, None)
        .await
        .expect("A #2");
    // A is at its cap: the next create is rejected.
    match store
        .create(org_a, slack("A3", "T/B/a3"), WriteSource::Ui, cap, None)
        .await
    {
        Err(AppError::Unprocessable { code, .. }) => {
            assert_eq!(code, codes::CHANNEL_QUOTA_EXCEEDED)
        }
        other => panic!("expected {}, got {other:?}", codes::CHANNEL_QUOTA_EXCEEDED),
    }

    // The cap is per-org: B is unaffected by A's count.
    store
        .create(org_b, slack("B1", "T/B/b1"), WriteSource::Ui, cap, None)
        .await
        .expect("B #1 (A's count must not affect B)");
    store
        .create(org_b, slack("B2", "T/B/b2"), WriteSource::Ui, cap, None)
        .await
        .expect("B #2");

    // Cap tracks the live count: freeing a slot lets A create again.
    assert!(store.delete(org_a, a1.id, None).await.unwrap());
    store
        .create(org_a, slack("A4", "T/B/a4"), WriteSource::Ui, cap, None)
        .await
        .expect("A can create again after deleting one");

    cleanup(&pool, &[org_a, org_b], &[user_a, user_b]).await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL — run via DATABASE_URL=... cargo test -- --ignored"]
async fn channel_config_sealed_at_rest_live_pg() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let (org_a, _org_b, user_a, user_b) = two_orgs(&pool, "nc-seal").await;
    let store = PgNotificationChannelStore::new(pool.clone(), Some(test_cipher()));

    let secret = "T/B/zzSEKRETzz";
    let ch = store
        .create(
            org_a,
            slack("Sealed", secret),
            WriteSource::Ui,
            i64::MAX,
            None,
        )
        .await
        .expect("create sealed channel");

    // Raw column is the {"$enc":"v1:…"} envelope — never plaintext.
    let (raw,): (String,) =
        sqlx::query_as("SELECT config::text FROM notification_channels WHERE id = $1")
            .bind(ch.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(raw.contains("$enc"), "config must be sealed: {raw}");
    assert!(
        !raw.contains("zzSEKRETzz"),
        "plaintext secret leaked to disk: {raw}"
    );

    // Opened back through the store the caller sees plaintext again.
    let opened = store.get(org_a, ch.id).await.unwrap().unwrap();
    match opened.config {
        ChannelConfig::Slack(SlackConfig { webhook_url, .. }) => {
            assert!(webhook_url.ends_with(secret))
        }
        other => panic!("unexpected variant: {other:?}"),
    }

    cleanup(&pool, &[org_a], &[user_a, user_b]).await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL — run via DATABASE_URL=... cargo test -- --ignored"]
async fn target_alert_binding_channel_lookup_is_org_scoped_live_pg() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let (org_a, org_b, user_a, user_b) = two_orgs(&pool, "nc-bind").await;
    let channels = PgNotificationChannelStore::new(pool.clone(), None);
    let targets = PostgresTargetStore::from_pool(pool.clone(), None);

    let ch = channels
        .create(
            org_a,
            slack("Bound", "T/B/bind"),
            WriteSource::Ui,
            i64::MAX,
            None,
        )
        .await
        .expect("A's channel");

    let url = url::Url::parse("https://example.com/").unwrap();
    let new_target = NewTarget {
        name: "alerting".into(),
        check: CheckSpec::Http(default_http_check(url, ExpectedStatus::Exact(200))),
        interval: Duration::from_secs(30),
        enabled: true,
        tags: vec![],
        alerts: TargetAlerts(vec![AlertBinding { channel_id: ch.id }]),
        region_policy: Default::default(),
        alert_confirmations: 2,
        notify_recovery: true,
        renotify_interval_secs: 3600,
        recovery_period_secs: None,
        group_name: None,
        group_id: None,
        owner_user_id: None,
        regions: None,
    };
    let created = targets
        .create(
            org_a,
            new_target,
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .expect("A creates a target bound to its own channel");

    // Binding round-trips.
    let fetched = targets.get(org_a, created.id).await.unwrap().unwrap();
    let bound: Vec<_> = fetched.alerts.iter().map(|b| b.channel_id).collect();
    assert_eq!(bound, vec![ch.id]);

    // The IDOR guard: the channel id is "existing" only for its owning org,
    // so a foreign target can never resolve another tenant's channel.
    assert_eq!(
        channels
            .existing_channel_ids(org_a, &[ch.id])
            .await
            .unwrap(),
        vec![ch.id]
    );
    assert!(
        channels
            .existing_channel_ids(org_b, &[ch.id])
            .await
            .unwrap()
            .is_empty()
    );

    cleanup(&pool, &[org_a, org_b], &[user_a, user_b]).await;
}

fn bound_target(name: &str, channels: &[Uuid]) -> NewTarget {
    let url = url::Url::parse("https://example.com/").unwrap();
    NewTarget {
        name: name.into(),
        check: CheckSpec::Http(default_http_check(url, ExpectedStatus::Exact(200))),
        interval: Duration::from_secs(30),
        enabled: true,
        tags: vec![],
        alerts: TargetAlerts(
            channels
                .iter()
                .map(|&channel_id| AlertBinding { channel_id })
                .collect(),
        ),
        region_policy: Default::default(),
        alert_confirmations: 2,
        notify_recovery: true,
        renotify_interval_secs: 3600,
        recovery_period_secs: None,
        group_name: None,
        group_id: None,
        owner_user_id: None,
        regions: None,
    }
}

fn bound(target: &uptimepage::domain::Target) -> Vec<Uuid> {
    target.alerts.iter().map(|b| b.channel_id).collect()
}

/// The first backend `blocker` holds up, polled until one waits on it.
async fn wait_blocked_by(pool: &sqlx::PgPool, blocker: i32) -> i32 {
    for _ in 0..400 {
        let pid: Option<i32> = sqlx::query_scalar(
            "SELECT pid FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)) LIMIT 1",
        )
        .bind(blocker)
        .fetch_optional(pool)
        .await
        .unwrap();
        if let Some(pid) = pid {
            return pid;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("nothing waited on backend {blocker}");
}

/// Opens a transaction holding the row lock on `table`'s row `id`, so a write
/// that reaches that row parks there. Returns it with its backend pid.
async fn hold_row(
    pool: &sqlx::PgPool,
    table: &str,
    id: Uuid,
) -> (sqlx::Transaction<'static, sqlx::Postgres>, i32) {
    let mut hold = pool.begin().await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *hold)
        .await
        .unwrap();
    sqlx::query(&format!("SELECT 1 FROM {table} WHERE id = $1 FOR UPDATE"))
        .bind(id)
        .execute(&mut *hold)
        .await
        .unwrap();
    (hold, pid)
}

/// An open incident on `target` with one queued page to `channel`. Returns
/// `(incident, page)`.
async fn queued_page(
    pool: &sqlx::PgPool,
    org: uptimepage::domain::OrgId,
    target: Uuid,
    channel: Uuid,
) -> (Uuid, Uuid) {
    let incident: Uuid = sqlx::query_scalar(
        "INSERT INTO incidents \
            (org_id, target_id, started_at, status_at_start, state, severity, urgency, origin, visibility) \
         VALUES ($1, $2, now(), 'down', 'triggered', 'major', 'high', 'monitor', 'internal') \
         RETURNING id",
    )
    .bind(org.0)
    .bind(target)
    .fetch_one(pool)
    .await
    .unwrap();
    let page = page_to(pool, org, incident, channel).await;
    (incident, page)
}

/// One more queued page of `incident` to `channel`.
async fn page_to(
    pool: &sqlx::PgPool,
    org: uptimepage::domain::OrgId,
    incident: Uuid,
    channel: Uuid,
) -> Uuid {
    PgIncidentOpsStore::new(pool.clone())
        .record_notification(NewIncidentNotification {
            org,
            incident_id: incident,
            escalation_level: Some(0),
            target_user_id: None,
            channel_id: Some(channel),
            transport: "slack".into(),
            reason: NotificationReason::Opened,
            status: NotificationStatus::Queued,
            attempt: 1,
            error: None,
            sent_at: None,
            episode: 0,
        })
        .await
        .unwrap()
}

/// Opens a transaction holding the binding of `target` to `channel`, so a
/// write that reaches that row parks there. Returns it with its backend pid.
async fn hold_binding(
    pool: &sqlx::PgPool,
    target: Uuid,
    channel: Uuid,
) -> (sqlx::Transaction<'static, sqlx::Postgres>, i32) {
    let mut hold = pool.begin().await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *hold)
        .await
        .unwrap();
    sqlx::query(
        "SELECT 1 FROM target_channels WHERE target_id = $1 AND channel_id = $2 FOR UPDATE",
    )
    .bind(target)
    .bind(channel)
    .execute(&mut *hold)
    .await
    .unwrap();
    (hold, pid)
}

/// Whether another transaction could lock the rows `sql` selects right now.
async fn lockable(pool: &sqlx::PgPool, sql: &str, ids: &[Uuid]) -> bool {
    let mut probe = pool.begin().await.unwrap();
    let mut query = sqlx::query(sql);
    for id in ids {
        query = query.bind(*id);
    }
    let locked = match query.execute(&mut *probe).await {
        Ok(_) => true,
        Err(e) if e.as_database_error().and_then(|d| d.code()).as_deref() == Some("55P03") => false,
        Err(e) => panic!("probe failed: {e}"),
    };
    probe.rollback().await.unwrap();
    locked
}

fn set_alerts(channels: &[Uuid]) -> TargetUpdate {
    TargetUpdate {
        alerts: Some(TargetAlerts(
            channels
                .iter()
                .map(|&channel_id| AlertBinding { channel_id })
                .collect(),
        )),
        ..Default::default()
    }
}

#[tokio::test]
#[ignore = "requires DATABASE_URL — run via DATABASE_URL=... cargo test -- --ignored"]
async fn a_channel_delete_removes_only_its_own_bindings_live_pg() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let (org_a, org_b, user_a, user_b) = two_orgs(&pool, "nc-unbind").await;
    let channels = PgNotificationChannelStore::new(pool.clone(), None);
    let targets = PostgresTargetStore::from_pool(pool.clone(), None);
    let new_channel = |org, name: &'static str| {
        channels.create(
            org,
            slack(name, &format!("T/B/u{name}")),
            WriteSource::Ui,
            i64::MAX,
            None,
        )
    };
    let ch_a = new_channel(org_a, "a").await.unwrap();
    let ch_b = new_channel(org_a, "b").await.unwrap();
    let theirs = new_channel(org_b, "theirs").await.unwrap();
    let create = |org, new| {
        targets.create(
            org,
            new,
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
    };
    let both = create(org_a, bound_target("both", &[ch_a.id, ch_b.id]))
        .await
        .unwrap();
    let only_a = create(org_a, bound_target("only-a", &[ch_a.id]))
        .await
        .unwrap();
    let foreign = create(org_b, bound_target("foreign", &[theirs.id]))
        .await
        .unwrap();

    assert!(channels.delete(org_a, ch_a.id, None).await.unwrap());

    let both = targets.get(org_a, both.id).await.unwrap().unwrap();
    assert_eq!(bound(&both), vec![ch_b.id], "sibling binding must survive");
    let only_a = targets.get(org_a, only_a.id).await.unwrap().unwrap();
    assert!(only_a.alerts.is_empty(), "binding must go with the channel");
    let foreign = targets.get(org_b, foreign.id).await.unwrap().unwrap();
    assert_eq!(bound(&foreign), vec![theirs.id]);

    cleanup(&pool, &[org_a, org_b], &[user_a, user_b]).await;
}

/// The store checks the org before it writes; the database refuses the row
/// anyway, whichever org the row claims.
#[tokio::test]
#[ignore = "requires DATABASE_URL — run via DATABASE_URL=... cargo test -- --ignored"]
async fn a_binding_across_orgs_is_refused_live_pg() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let (org_a, org_b, user_a, user_b) = two_orgs(&pool, "nc-cross").await;
    let channels = PgNotificationChannelStore::new(pool.clone(), None);
    let targets = PostgresTargetStore::from_pool(pool.clone(), None);
    let ch_a = channels
        .create(org_a, slack("A", "T/B/xa"), WriteSource::Ui, i64::MAX, None)
        .await
        .unwrap();
    let theirs = targets
        .create(
            org_b,
            bound_target("b", &[]),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .unwrap();

    match targets
        .update(
            org_b,
            theirs.id,
            set_alerts(&[ch_a.id]),
            None,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
    {
        Err(AppError::BadRequest { code, .. }) => assert_eq!(code, codes::INVALID_ALERT_CONFIG),
        other => panic!("expected {}, got {other:?}", codes::INVALID_ALERT_CONFIG),
    }
    for claimed in [org_a, org_b] {
        let err = sqlx::query(
            "INSERT INTO target_channels (target_id, channel_id, org_id, position) \
             VALUES ($1, $2, $3, 0)",
        )
        .bind(theirs.id)
        .bind(ch_a.id)
        .bind(claimed.0)
        .execute(&pool)
        .await
        .unwrap_err();
        assert!(err.to_string().contains("org_id mismatch"), "{err}");
    }

    cleanup(&pool, &[org_a, org_b], &[user_a, user_b]).await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL — run via DATABASE_URL=... cargo test -- --ignored"]
async fn a_save_keeps_the_order_it_names_live_pg() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let (org, other, user, other_user) = two_orgs(&pool, "nc-order").await;
    let channels = PgNotificationChannelStore::new(pool.clone(), None);
    let targets = PostgresTargetStore::from_pool(pool.clone(), None);
    let mut ids = Vec::new();
    for name in ["c", "d", "e"] {
        let ch = channels
            .create(
                org,
                slack(name, &format!("T/B/o{name}")),
                WriteSource::Ui,
                i64::MAX,
                None,
            )
            .await
            .unwrap();
        ids.push(ch.id);
    }
    let [c, d, e] = [ids[0], ids[1], ids[2]];
    let created = targets
        .create(
            org,
            bound_target("t", &[c, d, e]),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .unwrap();
    assert_eq!(bound(&created), vec![c, d, e]);

    for order in [vec![e, c], vec![c, e, d], vec![]] {
        let saved = targets
            .update(
                org,
                created.id,
                set_alerts(&order),
                None,
                None,
                uptimepage::domain::WriteCaps::UNLIMITED,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bound(&saved), order, "returned in the order saved");
        let read = targets.get(org, created.id).await.unwrap().unwrap();
        assert_eq!(bound(&read), order, "read back in the order saved");
    }

    cleanup(&pool, &[org, other], &[user, other_user]).await;
}

/// A save that has locked its channels before the delete commits first, and
/// the delete then removes the binding it wrote.
#[tokio::test]
#[ignore = "requires DATABASE_URL — run via DATABASE_URL=... cargo test -- --ignored"]
async fn delete_waits_for_a_binding_write_in_flight_then_removes_it_live_pg() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let workers = pg_pool_from_env().await.unwrap();
    let (org, other, user, other_user) = two_orgs(&pool, "nc-race-save").await;
    let channels = PgNotificationChannelStore::new(pool.clone(), None);
    let targets = PostgresTargetStore::from_pool(pool.clone(), None);
    let ch = channels
        .create(org, slack("A", "T/B/rs"), WriteSource::Ui, i64::MAX, None)
        .await
        .unwrap();
    let target = targets
        .create(
            org,
            bound_target("t", &[]),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .unwrap();

    let (hold, holder) = hold_row(&pool, "targets", target.id).await;
    let save = tokio::spawn({
        let store = PostgresTargetStore::from_pool(workers.clone(), None);
        async move {
            store
                .update(
                    org,
                    target.id,
                    set_alerts(&[ch.id]),
                    None,
                    None,
                    uptimepage::domain::WriteCaps::UNLIMITED,
                )
                .await
        }
    });
    let saver = wait_blocked_by(&pool, holder).await;
    let delete = tokio::spawn({
        let store = PgNotificationChannelStore::new(workers.clone(), None);
        async move { store.delete(org, ch.id, None).await }
    });
    wait_blocked_by(&pool, saver).await;
    hold.rollback().await.unwrap();

    let saved = save.await.unwrap().unwrap().unwrap();
    assert_eq!(bound(&saved), vec![ch.id]);
    assert!(delete.await.unwrap().unwrap());
    let after = targets.get(org, target.id).await.unwrap().unwrap();
    assert!(
        after.alerts.is_empty(),
        "the delete removes the committed binding"
    );

    cleanup(&pool, &[org, other], &[user, other_user]).await;
}

/// A save that reaches the channel after the delete took it waits, then is
/// refused, instead of binding a channel that no longer exists.
#[tokio::test]
#[ignore = "requires DATABASE_URL — run via DATABASE_URL=... cargo test -- --ignored"]
async fn a_binding_write_behind_the_delete_is_refused_live_pg() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let workers = pg_pool_from_env().await.unwrap();
    let (org, other, user, other_user) = two_orgs(&pool, "nc-race-del").await;
    let channels = PgNotificationChannelStore::new(pool.clone(), None);
    let targets = PostgresTargetStore::from_pool(pool.clone(), None);
    let ch = channels
        .create(org, slack("A", "T/B/rd"), WriteSource::Ui, i64::MAX, None)
        .await
        .unwrap();
    let create = |name, chs: &[Uuid]| {
        targets.create(
            org,
            bound_target(name, chs),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
    };
    let bound_one = create("bound", &[ch.id]).await.unwrap();
    let late = create("late", &[]).await.unwrap();
    let (_, page) = queued_page(&pool, org, bound_one.id, ch.id).await;

    // The delete takes the channel row, then parks on its page, still holding
    // the channel.
    let (hold, holder) = hold_row(&pool, "incident_notifications", page).await;
    let delete = tokio::spawn({
        let store = PgNotificationChannelStore::new(workers.clone(), None);
        async move { store.delete(org, ch.id, None).await }
    });
    let deleter = wait_blocked_by(&pool, holder).await;
    let save = tokio::spawn({
        let store = PostgresTargetStore::from_pool(workers.clone(), None);
        async move {
            store
                .update(
                    org,
                    late.id,
                    set_alerts(&[ch.id]),
                    None,
                    None,
                    uptimepage::domain::WriteCaps::UNLIMITED,
                )
                .await
        }
    });
    wait_blocked_by(&pool, deleter).await;
    hold.rollback().await.unwrap();

    assert!(delete.await.unwrap().unwrap());
    match save.await.unwrap() {
        Err(AppError::BadRequest { code, .. }) => assert_eq!(code, codes::INVALID_ALERT_CONFIG),
        other => panic!("expected {}, got {other:?}", codes::INVALID_ALERT_CONFIG),
    }
    for id in [bound_one.id, late.id] {
        let t = targets.get(org, id).await.unwrap().unwrap();
        assert!(t.alerts.is_empty(), "{} keeps no deleted channel", t.name);
    }

    cleanup(&pool, &[org, other], &[user, other_user]).await;
}

/// A save that drops C and reorders D holds its own binding rows; the delete
/// of C waits for it on the row the save already removed, and never the
/// other way round.
#[tokio::test]
#[ignore = "requires DATABASE_URL — run via DATABASE_URL=... cargo test -- --ignored"]
async fn a_save_dropping_the_channel_being_deleted_does_not_deadlock_live_pg() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let workers = pg_pool_from_env().await.unwrap();
    let (org, other, user, other_user) = two_orgs(&pool, "nc-race-drop").await;
    let channels = PgNotificationChannelStore::new(pool.clone(), None);
    let targets = PostgresTargetStore::from_pool(pool.clone(), None);
    let c = channels
        .create(org, slack("C", "T/B/dc"), WriteSource::Ui, i64::MAX, None)
        .await
        .unwrap();
    let d = channels
        .create(org, slack("D", "T/B/dd"), WriteSource::Ui, i64::MAX, None)
        .await
        .unwrap();
    let target = targets
        .create(
            org,
            bound_target("t", &[c.id, d.id]),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .unwrap();

    // The save drops (T,C), then parks moving D to the front.
    let (hold, holder) = hold_binding(&pool, target.id, d.id).await;
    let save = tokio::spawn({
        let store = PostgresTargetStore::from_pool(workers.clone(), None);
        async move {
            store
                .update(
                    org,
                    target.id,
                    set_alerts(&[d.id]),
                    None,
                    None,
                    uptimepage::domain::WriteCaps::UNLIMITED,
                )
                .await
        }
    });
    let saver = wait_blocked_by(&pool, holder).await;
    let delete = tokio::spawn({
        let store = PgNotificationChannelStore::new(workers.clone(), None);
        async move { store.delete(org, c.id, None).await }
    });
    wait_blocked_by(&pool, saver).await;
    hold.rollback().await.unwrap();

    let saved = save.await.unwrap().unwrap().unwrap();
    assert_eq!(bound(&saved), vec![d.id]);
    assert!(delete.await.unwrap().unwrap());
    let after = targets.get(org, target.id).await.unwrap().unwrap();
    assert_eq!(bound(&after), vec![d.id]);

    cleanup(&pool, &[org, other], &[user, other_user]).await;
}

/// Two saves of one monitor run one after the other on the monitor's row, so
/// the second diffs against what the first wrote.
#[tokio::test]
#[ignore = "requires DATABASE_URL — run via DATABASE_URL=... cargo test -- --ignored"]
async fn two_saves_of_one_monitor_take_turns_live_pg() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let workers = pg_pool_from_env().await.unwrap();
    let (org, other, user, other_user) = two_orgs(&pool, "nc-two-saves").await;
    let channels = PgNotificationChannelStore::new(pool.clone(), None);
    let targets = PostgresTargetStore::from_pool(pool.clone(), None);
    let c = channels
        .create(org, slack("C", "T/B/tc"), WriteSource::Ui, i64::MAX, None)
        .await
        .unwrap();
    let d = channels
        .create(org, slack("D", "T/B/td"), WriteSource::Ui, i64::MAX, None)
        .await
        .unwrap();
    let target = targets
        .create(
            org,
            bound_target("t", &[]),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .unwrap();

    let (hold, holder) = hold_row(&pool, "targets", target.id).await;
    let save = |order: Vec<Uuid>| {
        let store = PostgresTargetStore::from_pool(workers.clone(), None);
        tokio::spawn(async move {
            store
                .update(
                    org,
                    target.id,
                    set_alerts(&order),
                    None,
                    None,
                    uptimepage::domain::WriteCaps::UNLIMITED,
                )
                .await
        })
    };
    let first = save(vec![c.id]);
    let first_saver = wait_blocked_by(&pool, holder).await;
    let second = save(vec![d.id, c.id]);
    for _ in 0..400 {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity \
             WHERE pid <> $2 AND ($1 = ANY(pg_blocking_pids(pid)) OR $2 = ANY(pg_blocking_pids(pid)))",
        )
        .bind(holder)
        .bind(first_saver)
        .fetch_one(&pool)
        .await
        .unwrap();
        if waiting > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    hold.rollback().await.unwrap();

    first.await.unwrap().unwrap().unwrap();
    second.await.unwrap().unwrap().unwrap();
    let after = bound(&targets.get(org, target.id).await.unwrap().unwrap());
    assert!(
        after == vec![c.id] || after == vec![d.id, c.id],
        "one save's list, whole: {after:?}"
    );

    cleanup(&pool, &[org, other], &[user, other_user]).await;
}

/// A bulk edit takes its channels before any monitor or binding row: held up
/// on a channel a delete has, it holds nothing that delete could need.
#[tokio::test]
#[ignore = "requires DATABASE_URL — run via DATABASE_URL=... cargo test -- --ignored"]
async fn a_bulk_edit_takes_its_channels_before_any_monitor_live_pg() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let workers = pg_pool_from_env().await.unwrap();
    let (org, other, user, other_user) = two_orgs(&pool, "nc-bulk").await;
    let channels = PgNotificationChannelStore::new(pool.clone(), None);
    let targets = PostgresTargetStore::from_pool(pool.clone(), None);
    let c = channels
        .create(org, slack("C", "T/B/bc"), WriteSource::Ui, i64::MAX, None)
        .await
        .unwrap();
    let d = channels
        .create(org, slack("D", "T/B/bd"), WriteSource::Ui, i64::MAX, None)
        .await
        .unwrap();
    let create = |name, chs: &[Uuid]| {
        targets.create(
            org,
            bound_target(name, chs),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
    };
    let t1 = create("t1", &[c.id]).await.unwrap();
    let t3 = create("t3", &[c.id, d.id]).await.unwrap();

    let (hold, holder) = hold_row(&pool, "notification_channels", d.id).await;
    let bulk = tokio::spawn({
        let store = PostgresTargetStore::from_pool(workers.clone(), None);
        let ids = vec![t1.id, t3.id];
        let only_d = vec![d.id];
        async move {
            store
                .edit_channels(org, &ids, ChannelEdit::Replace(&only_d), None)
                .await
        }
    });
    wait_blocked_by(&pool, holder).await;
    for t in [t1.id, t3.id] {
        assert!(
            lockable(
                &pool,
                "SELECT 1 FROM targets WHERE id = $1 FOR UPDATE NOWAIT",
                &[t]
            )
            .await,
            "monitor locked before its channels"
        );
    }
    assert!(
        lockable(
            &pool,
            "SELECT 1 FROM target_channels WHERE target_id = $1 AND channel_id = $2 FOR UPDATE NOWAIT",
            &[t3.id, d.id]
        )
        .await,
        "binding locked before its channels"
    );
    hold.rollback().await.unwrap();

    let edited = bulk.await.unwrap().unwrap();
    assert_eq!(edited.len(), 2);
    for t in [t1.id, t3.id] {
        let after = targets.get(org, t).await.unwrap().unwrap();
        assert_eq!(bound(&after), vec![d.id]);
    }

    cleanup(&pool, &[org, other], &[user, other_user]).await;
}

/// A monitor delete mutes its pages, then its binding rows go last with the
/// monitor. A channel delete of a muted page's channel must take pages before
/// bindings too, or each holds what the other waits on.
#[tokio::test]
#[ignore = "requires DATABASE_URL — run via DATABASE_URL=... cargo test -- --ignored"]
async fn deleting_a_monitor_and_its_channel_together_does_not_deadlock_live_pg() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let workers = pg_pool_from_env().await.unwrap();
    let (org, other, user, other_user) = two_orgs(&pool, "nc-race-both").await;
    let channels = PgNotificationChannelStore::new(pool.clone(), None);
    let targets = PostgresTargetStore::from_pool(pool.clone(), None);
    let c = channels
        .create(org, slack("C", "T/B/rb"), WriteSource::Ui, i64::MAX, None)
        .await
        .unwrap();
    let d = channels
        .create(org, slack("D", "T/B/rbd"), WriteSource::Ui, i64::MAX, None)
        .await
        .unwrap();
    // `kept` sorts and was bound first, so the monitor delete's removal of
    // its bindings reaches it, and parks there, before it touches `gone`'s.
    let (kept, gone) = (c.id.min(d.id), c.id.max(d.id));
    let target = targets
        .create(
            org,
            bound_target("t", &[kept, gone]),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .unwrap();
    queued_page(&pool, org, target.id, gone).await;

    // The monitor delete mutes the page, then parks removing its bindings.
    let (hold, holder) = hold_binding(&pool, target.id, kept).await;
    let delete_monitor = tokio::spawn({
        let store = PostgresTargetStore::from_pool(workers.clone(), None);
        async move { store.delete(org, target.id, None).await }
    });
    let monitor_deleter = wait_blocked_by(&pool, holder).await;
    let delete_channel = tokio::spawn({
        let store = PgNotificationChannelStore::new(workers.clone(), None);
        async move { store.delete(org, gone, None).await }
    });
    wait_blocked_by(&pool, monitor_deleter).await;
    hold.rollback().await.unwrap();

    assert!(delete_monitor.await.unwrap().unwrap());
    assert!(delete_channel.await.unwrap().unwrap());

    cleanup(&pool, &[org, other], &[user, other_user]).await;
}

/// A closing notice locks its incident, then records a page whose foreign key
/// needs the channel row. A monitor delete holds the monitor and waits on that
/// incident. The channel delete waits on neither, so the three never wait on
/// each other in a ring.
#[tokio::test]
#[ignore = "requires DATABASE_URL — run via DATABASE_URL=... cargo test -- --ignored"]
async fn a_closing_notice_and_both_deletes_do_not_deadlock_live_pg() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let workers = pg_pool_from_env().await.unwrap();
    let (org, other, user, other_user) = two_orgs(&pool, "nc-race-ring").await;
    let channels = PgNotificationChannelStore::new(pool.clone(), None);
    let targets = PostgresTargetStore::from_pool(pool.clone(), None);
    let ch = channels
        .create(org, slack("A", "T/B/rr"), WriteSource::Ui, i64::MAX, None)
        .await
        .unwrap();
    let target = targets
        .create(
            org,
            bound_target("t", &[ch.id]),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .unwrap();
    let (incident, _) = queued_page(&pool, org, target.id, ch.id).await;

    // The notice's first step, as `record_closing_notification` takes it.
    let mut notice = pool.begin().await.unwrap();
    let noticer: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *notice)
        .await
        .unwrap();
    sqlx::query("UPDATE incidents SET updated_at = now() WHERE id = $1")
        .bind(incident)
        .execute(&mut *notice)
        .await
        .unwrap();
    let delete_monitor = tokio::spawn({
        let store = PostgresTargetStore::from_pool(workers.clone(), None);
        async move { store.delete(org, target.id, None).await }
    });
    wait_blocked_by(&pool, noticer).await;
    let delete_channel = {
        let store = PgNotificationChannelStore::new(workers.clone(), None);
        tokio::time::timeout(Duration::from_secs(10), store.delete(org, ch.id, None))
            .await
            .expect("the channel delete waited on the monitor or the incident")
            .unwrap()
    };
    assert!(delete_channel);

    // Its second step: the page to the channel, which is gone by now.
    let err = sqlx::query(
        "INSERT INTO incident_notifications \
            (org_id, incident_id, escalation_level, target_user_id, channel_id, \
             transport, reason, status, attempt, error, sent_at, episode) \
         VALUES ($1, $2, 0, NULL, $3, 'slack', 'resolved', 'queued', 1, NULL, NULL, 0)",
    )
    .bind(org.0)
    .bind(incident)
    .bind(ch.id)
    .execute(&mut *notice)
    .await
    .unwrap_err();
    assert_eq!(
        err.as_database_error().and_then(|d| d.code()).as_deref(),
        Some("23503"),
        "the channel is already gone, nothing waits on it: {err}"
    );
    notice.rollback().await.unwrap();

    assert!(delete_monitor.await.unwrap().unwrap());

    cleanup(&pool, &[org, other], &[user, other_user]).await;
}

/// Both deletes update the pages they share. Each locks them in id order
/// first, so neither can hold one the other needs while waiting on another.
#[tokio::test]
#[ignore = "requires DATABASE_URL — run via DATABASE_URL=... cargo test -- --ignored"]
async fn two_pages_shared_by_both_deletes_are_taken_in_one_order_live_pg() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let workers = pg_pool_from_env().await.unwrap();
    let (org, other, user, other_user) = two_orgs(&pool, "nc-two-pages").await;
    let channels = PgNotificationChannelStore::new(pool.clone(), None);
    let targets = PostgresTargetStore::from_pool(pool.clone(), None);
    let ch = channels
        .create(org, slack("A", "T/B/tp"), WriteSource::Ui, i64::MAX, None)
        .await
        .unwrap();
    let target = targets
        .create(
            org,
            bound_target("t", &[ch.id]),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .unwrap();
    let (incident, first) = queued_page(&pool, org, target.id, ch.id).await;
    let second = page_to(&pool, org, incident, ch.id).await;
    let higher = first.max(second);

    // The channel delete takes the lower page, then parks on the higher one.
    let (hold, holder) = hold_row(&pool, "incident_notifications", higher).await;
    let delete_channel = tokio::spawn({
        let store = PgNotificationChannelStore::new(workers.clone(), None);
        async move { store.delete(org, ch.id, None).await }
    });
    let channel_deleter = wait_blocked_by(&pool, holder).await;
    let delete_monitor = tokio::spawn({
        let store = PostgresTargetStore::from_pool(workers.clone(), None);
        async move { store.delete(org, target.id, None).await }
    });
    wait_blocked_by(&pool, channel_deleter).await;
    hold.rollback().await.unwrap();

    assert!(delete_channel.await.unwrap().unwrap());
    assert!(delete_monitor.await.unwrap().unwrap());

    cleanup(&pool, &[org, other], &[user, other_user]).await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL — run via DATABASE_URL=... cargo test -- --ignored"]
async fn due_for_renotify_selects_overdue_open_unacked_live_pg() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let user = make_user(&pool, "renotify").await;
    let org = create_org_with_owner(&pool, user, &unique_slug("renotify"), "R")
        .await
        .unwrap()
        .expect("org")
        .id;
    let targets = PostgresTargetStore::from_pool(pool.clone(), None);
    let ops = PgIncidentOpsStore::new(pool.clone());
    let channels = PgNotificationChannelStore::new(pool.clone(), None);
    let channel = channels
        .create(
            org,
            slack("Renotify", "T/B/renotify"),
            WriteSource::Ui,
            i64::MAX,
            None,
        )
        .await
        .expect("create renotify channel");

    let mk_target = |name: &str, renotify: u32| {
        let url = url::Url::parse("https://example.com/").unwrap();
        NewTarget {
            name: name.into(),
            check: CheckSpec::Http(default_http_check(url, ExpectedStatus::Exact(200))),
            interval: Duration::from_secs(30),
            enabled: true,
            tags: vec![],
            alerts: TargetAlerts::default(),
            region_policy: Default::default(),
            alert_confirmations: 2,
            notify_recovery: true,
            renotify_interval_secs: renotify,
            recovery_period_secs: None,
            group_name: None,
            group_id: None,
            owner_user_id: None,
            regions: None,
        }
    };

    // Open a triggered incident for `target_id` and record one successful page
    // `page_age` ago. Returns the incident id.
    async fn open_paged_incident(
        pool: &sqlx::PgPool,
        ops: &PgIncidentOpsStore,
        org: uptimepage::domain::OrgId,
        target_id: uuid::Uuid,
        channel_id: uuid::Uuid,
        page_age: chrono::Duration,
    ) -> uuid::Uuid {
        let (inc,): (uuid::Uuid,) = sqlx::query_as(
            "INSERT INTO incidents \
                (org_id, target_id, started_at, status_at_start, state, severity, urgency, origin, visibility) \
             VALUES ($1, $2, now() - interval '3 hours', 'down', 'triggered', 'major', 'high', 'monitor', 'internal') \
             RETURNING id",
        )
        .bind(org.0)
        .bind(target_id)
        .fetch_one(pool)
        .await
        .unwrap();
        let notif = ops
            .record_notification(NewIncidentNotification {
                org,
                incident_id: inc,
                escalation_level: Some(0),
                target_user_id: None,
                channel_id: Some(channel_id),
                transport: "slack".into(),
                reason: NotificationReason::Opened,
                status: NotificationStatus::Sent,
                attempt: 1,
                error: None,
                sent_at: Some(Utc::now() - page_age),
                episode: 0,
            })
            .await
            .unwrap();
        // record_notification stamps created_at = now(); backdate it so the
        // reminder cadence (which keys off the last attempt's created_at) sees
        // this page as `page_age` old.
        sqlx::query("UPDATE incident_notifications SET created_at = $2 WHERE id = $1")
            .bind(notif)
            .bind(Utc::now() - page_age)
            .execute(pool)
            .await
            .unwrap();
        inc
    }

    let overdue_t = targets
        .create(
            org,
            mk_target("overdue", 3600),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .unwrap();
    let recent_t = targets
        .create(
            org,
            mk_target("recent", 3600),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .unwrap();
    let off_t = targets
        .create(
            org,
            mk_target("off", 0),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .unwrap();

    let overdue = open_paged_incident(
        &pool,
        &ops,
        org,
        overdue_t.id,
        channel.id,
        chrono::Duration::hours(2),
    )
    .await;
    let recent = open_paged_incident(
        &pool,
        &ops,
        org,
        recent_t.id,
        channel.id,
        chrono::Duration::minutes(1),
    )
    .await;
    let off = open_paged_incident(
        &pool,
        &ops,
        org,
        off_t.id,
        channel.id,
        chrono::Duration::hours(2),
    )
    .await;

    let due: Vec<uuid::Uuid> = ops
        .due_for_renotify(Utc::now(), 100)
        .await
        .unwrap()
        .into_iter()
        .map(|d| d.id)
        .collect();
    assert!(due.contains(&overdue), "an overdue open incident is due");
    assert!(
        !due.contains(&recent),
        "a recently-paged incident is below its interval"
    );
    assert!(
        !due.contains(&off),
        "renotify_interval_secs = 0 disables reminders"
    );

    // Acknowledging the overdue one silences it.
    ops.acknowledge(org, overdue, Actor::System, None, None)
        .await
        .unwrap();
    let due: Vec<uuid::Uuid> = ops
        .due_for_renotify(Utc::now(), 100)
        .await
        .unwrap()
        .into_iter()
        .map(|d| d.id)
        .collect();
    assert!(
        !due.contains(&overdue),
        "an acknowledged incident is not reminded"
    );

    cleanup(&pool, &[org], &[user]).await;
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn telegram_lifecycle_disable_by_external_ref() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let (org_a, org_b, user_a, user_b) = two_orgs(&pool, "tg-life").await;
    let store = PgNotificationChannelStore::new(pool.clone(), None);

    let chat = format!("-100{}", uuid::Uuid::now_v7().simple());
    let linked = |name: &str, chat: &str| uptimepage::domain::NewNotificationChannel {
        name: name.into(),
        config: uptimepage::domain::ChannelConfig::TelegramApp(
            uptimepage::domain::TelegramAppConfig {
                chat_id: chat.into(),
                chat_title: Some("Ops".into()),
            },
        ),
        enabled: true,
        auto_bind_tags: Vec::new(),
        acknowledge_button: true,
        resolve_button: false,
    };
    // Two orgs share the kicked chat; org A has a second, unrelated link.
    let a = store
        .create(org_a, linked("prod", &chat), WriteSource::Ui, 10, None)
        .await
        .unwrap();
    store
        .create(org_b, linked("ops", &chat), WriteSource::Ui, 10, None)
        .await
        .unwrap();
    let other_chat = format!("-200{}", uuid::Uuid::now_v7().simple());
    store
        .create(
            org_a,
            linked("other", &other_chat),
            WriteSource::Ui,
            10,
            None,
        )
        .await
        .unwrap();

    let kind = uptimepage::domain::ChannelKind::TelegramApp;
    assert_eq!(store.count_by_external_ref(kind, &chat).await.unwrap(), 2);
    assert_eq!(
        store
            .disable_by_external_ref(kind, &chat, "unlinked from the Telegram side")
            .await
            .unwrap(),
        2
    );
    // Idempotent on already-disabled rows.
    assert_eq!(
        store
            .disable_by_external_ref(kind, &chat, "unlinked from the Telegram side")
            .await
            .unwrap(),
        0
    );
    let got = store.get(org_a, a.id).await.unwrap().unwrap();
    assert!(!got.enabled);
    assert_eq!(
        got.disabled_reason.as_deref(),
        Some("unlinked from the Telegram side")
    );
    // The unrelated chat is untouched and still counted by its own ref.
    assert_eq!(
        store
            .count_by_external_ref(kind, &other_chat)
            .await
            .unwrap(),
        1
    );

    // A name-only PATCH while disabled keeps the note…
    let renamed = store
        .update(
            org_a,
            a.id,
            NotificationChannelUpdate {
                name: Some("prod-tg".into()),
                ..Default::default()
            },
            WriteSource::Ui,
            None,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!renamed.enabled);
    assert!(renamed.disabled_reason.is_some());

    // …and re-enabling clears it.
    let re = store
        .update(
            org_a,
            a.id,
            NotificationChannelUpdate {
                enabled: Some(true),
                ..Default::default()
            },
            WriteSource::Ui,
            None,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(re.enabled && re.disabled_reason.is_none());

    cleanup(&pool, &[org_a, org_b], &[user_a, user_b]).await;
}

#[tokio::test]
#[ignore = "needs live Postgres (DATABASE_URL)"]
async fn telegram_chat_migration_moves_sealed_config_ref_and_audit_live_pg() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let (org_a, org_b, user_a, user_b) = two_orgs(&pool, "tg-move").await;
    let store = PgNotificationChannelStore::new(pool.clone(), Some(test_cipher()));

    let tail = uuid::Uuid::now_v7().simple().to_string();
    let old = format!("-4{tail}");
    let new = format!("-100{tail}");
    let linked = |name: &str| NewNotificationChannel {
        name: name.into(),
        config: ChannelConfig::TelegramApp(uptimepage::domain::TelegramAppConfig {
            chat_id: old.clone(),
            chat_title: Some("Ops".into()),
        }),
        enabled: true,
        auto_bind_tags: Vec::new(),
        acknowledge_button: true,
        resolve_button: false,
    };
    let a = store
        .create(org_a, linked("prod"), WriteSource::Ui, 10, None)
        .await
        .unwrap();
    let b = store
        .create(org_b, linked("ops"), WriteSource::Ui, 10, None)
        .await
        .unwrap();
    let own = store
        .create(
            org_a,
            NewNotificationChannel {
                name: "own-bot".into(),
                config: ChannelConfig::Telegram(uptimepage::domain::TelegramConfig {
                    bot_token: "123:abc".into(),
                    chat_id: old.clone(),
                }),
                enabled: true,
                auto_bind_tags: Vec::new(),
                acknowledge_button: true,
                resolve_button: false,
            },
            WriteSource::Api,
            10,
            None,
        )
        .await
        .unwrap();
    let kind = uptimepage::domain::ChannelKind::TelegramApp;

    // The webhook path moves every org linked to the chat, and the ref the
    // next kick resolves by moves with it.
    assert_eq!(
        store
            .follow_linked_chat_migration(&old, &new)
            .await
            .unwrap(),
        2
    );
    assert_eq!(store.count_by_external_ref(kind, &old).await.unwrap(), 0);
    assert_eq!(store.count_by_external_ref(kind, &new).await.unwrap(), 2);
    for (org, id) in [(org_a, a.id), (org_b, b.id)] {
        let got = store.get(org, id).await.unwrap().unwrap();
        assert_eq!(got.config.lifecycle_ref(), Some(new.as_str()));
        assert_eq!(got.write_source, WriteSource::Ui, "no operator write");
    }
    assert_eq!(
        store
            .follow_linked_chat_migration(&old, &new)
            .await
            .unwrap(),
        0,
        "the twin service message finds nothing left"
    );

    // The send path: the BYO bot's sealed config is opened, moved, resealed,
    // and only the org that owns the row can move it.
    assert!(
        !store
            .follow_chat_migration(org_b, own.id, &old, &new)
            .await
            .unwrap()
    );
    assert!(
        store
            .follow_chat_migration(org_a, own.id, &old, &new)
            .await
            .unwrap()
    );
    assert!(
        !store
            .follow_chat_migration(org_a, own.id, &old, &new)
            .await
            .unwrap(),
        "compare-and-swap on the id the send used"
    );
    let got = store.get(org_a, own.id).await.unwrap().unwrap();
    assert_eq!(
        got.config,
        ChannelConfig::Telegram(uptimepage::domain::TelegramConfig {
            bot_token: "123:abc".into(),
            chat_id: new.clone(),
        })
    );
    let (raw,): (serde_json::Value,) =
        sqlx::query_as("SELECT config FROM notification_channels WHERE id = $1")
            .bind(own.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        raw.get("$enc").is_some(),
        "moved config is sealed at rest: {raw}"
    );

    let (audited,): (i64,) = sqlx::query_as(
        "SELECT count(*) FROM org_audit_log \
         WHERE org_id = $1 AND action = 'channel.chat_migrated' \
           AND metadata->>'from' = $2 AND metadata->>'to' = $3",
    )
    .bind(org_a.0)
    .bind(&old)
    .bind(&new)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(audited, 2, "one linked, one BYO channel moved in org A");

    cleanup(&pool, &[org_a, org_b], &[user_a, user_b]).await;
}

#[tokio::test]
#[ignore = "needs live Postgres (DATABASE_URL)"]
async fn email_lifecycle_ref_is_derived_and_follows_the_address() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let (org_a, org_b, user_a, user_b) = two_orgs(&pool, "em-life").await;
    // Sealed config + plaintext lifecycle ref must coexist: the bounce path
    // matches the address without opening the sealed blob.
    let store = PgNotificationChannelStore::new(pool.clone(), Some(test_cipher()));
    let kind = uptimepage::domain::ChannelKind::Email;

    let addr_a = format!("{}@example.com", unique_slug("em-life"));
    let addr_b = format!("{}@example.com", unique_slug("em-life"));
    let email = |name: &str, to: &str| NewNotificationChannel {
        name: name.into(),
        config: ChannelConfig::Email(uptimepage::domain::EmailConfig { to: to.into() }),
        enabled: true,
        auto_bind_tags: Vec::new(),
        acknowledge_button: true,
        resolve_button: false,
    };
    let ch = store
        .create(org_a, email("mail", &addr_a), WriteSource::Ui, 10, None)
        .await
        .unwrap();

    // The derived ref finds the channel; the bounce disable lands and the
    // dead address must re-prove itself before it can page again.
    let upd = store.get(org_a, ch.id).await.unwrap().unwrap().updated_at;
    assert!(store.set_verified(org_a, ch.id, upd).await.unwrap());
    assert_eq!(store.count_by_external_ref(kind, &addr_a).await.unwrap(), 1);
    assert_eq!(
        store
            .disable_by_external_ref(kind, &addr_a, "the email address hard-bounced")
            .await
            .unwrap(),
        1
    );
    let got = store.get(org_a, ch.id).await.unwrap().unwrap();
    assert!(!got.enabled);
    assert_eq!(
        got.disabled_reason.as_deref(),
        Some("the email address hard-bounced")
    );
    assert!(got.verified_at.is_none(), "bounce re-arms verification");

    // Replacing the address re-points the ref: the old address no longer
    // matches, the new one does.
    store
        .update(
            org_a,
            ch.id,
            NotificationChannelUpdate {
                config: Some(ChannelConfig::Email(uptimepage::domain::EmailConfig {
                    to: addr_b.clone(),
                })),
                enabled: Some(true),
                ..Default::default()
            },
            WriteSource::Ui,
            None,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(store.count_by_external_ref(kind, &addr_a).await.unwrap(), 0);
    assert_eq!(
        store
            .disable_by_external_ref(kind, &addr_a, "stale ref must not match")
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        store
            .disable_by_external_ref(kind, &addr_b, "the email address hard-bounced")
            .await
            .unwrap(),
        1
    );
    cleanup(&pool, &[org_a, org_b], &[user_a, user_b]).await;
}

#[tokio::test]
#[ignore = "needs live Postgres (DATABASE_URL)"]
async fn seeded_owner_email_is_verified_idempotent_and_capped() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let (org_a, org_b, user_a, user_b) = two_orgs(&pool, "seed-own").await;
    let store = PgNotificationChannelStore::new(pool.clone(), Some(test_cipher()));
    let addr = format!("{}@Example.com", unique_slug("Seed-Own"));
    let lowered = addr.to_ascii_lowercase();

    let ch = store
        .seed_owner_email(org_a, &addr, user_a, 10)
        .await
        .unwrap()
        .expect("first seed lands");
    // Unverified, an email channel is recorded as a failed notification and
    // delivers nothing, which would defeat the seeding.
    assert!(ch.verified_at.is_some());
    assert!(ch.enabled);
    assert_eq!(ch.kind, uptimepage::domain::ChannelKind::Email);
    assert_eq!(ch.name, lowered);
    assert_eq!(
        store
            .count_by_external_ref(uptimepage::domain::ChannelKind::Email, &lowered)
            .await
            .unwrap(),
        1
    );

    // Re-running the signup path must not stack duplicates or error.
    assert!(
        store
            .seed_owner_email(org_a, &addr, user_a, 10)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(store.list(org_a).await.unwrap().len(), 1);

    // At the cap it declines rather than failing: a signup must still succeed.
    assert!(
        store
            .seed_owner_email(org_b, &format!("other-{lowered}"), user_b, 0)
            .await
            .unwrap()
            .is_none()
    );
    assert!(store.list(org_b).await.unwrap().is_empty());

    cleanup(&pool, &[org_a, org_b], &[user_a, user_b]).await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL — run via DATABASE_URL=... cargo test -- --ignored"]
async fn delivery_health_is_org_scoped_and_alerts_once_per_run_live_pg() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let (org_a, org_b, user_a, user_b) = two_orgs(&pool, "nc-health").await;
    let store = PgNotificationChannelStore::new(pool.clone(), None);

    let ch = store
        .create(
            org_a,
            slack("A Ops", "T/B/health"),
            WriteSource::Ui,
            i64::MAX,
            None,
        )
        .await
        .expect("A creates its channel");
    let stamped_at = ch.updated_at;

    // Another org can neither move A's run nor claim A's alert.
    assert_eq!(
        store
            .record_delivery_outcome(org_b, ch.id, false)
            .await
            .unwrap()
            .consecutive_failures,
        0
    );
    assert!(
        store
            .claim_failure_alert(org_b, ch.id)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store
            .get(org_a, ch.id)
            .await
            .unwrap()
            .unwrap()
            .consecutive_failures,
        0
    );

    let first = store
        .record_delivery_outcome(org_a, ch.id, false)
        .await
        .unwrap();
    assert_eq!(first.consecutive_failures, 1);
    let started = first.failing_since.expect("run has a start");

    let second = store
        .record_delivery_outcome(org_a, ch.id, false)
        .await
        .unwrap();
    assert_eq!(second.consecutive_failures, 2);
    assert_eq!(
        second.failing_since,
        Some(started),
        "a longer run keeps its original start"
    );

    // Counting is not an edit: `set_verified` reads this stamp to spot a
    // config swap racing a verify click.
    let live = store.get(org_a, ch.id).await.unwrap().unwrap();
    assert!(live.enabled);
    assert_eq!(live.updated_at, stamped_at);
    assert!(live.is_failing(2));

    let claimed = store
        .claim_failure_alert(org_a, ch.id)
        .await
        .unwrap()
        .expect("a fresh run is claimable");
    assert!(
        store
            .claim_failure_alert(org_a, ch.id)
            .await
            .unwrap()
            .is_none()
    );

    // An unsent claim comes back. A release naming some other run's stamp does
    // not free it, so a late release cannot hand back a claim it no longer owns.
    store
        .release_failure_alert(org_a, ch.id, claimed - chrono::Duration::seconds(1))
        .await
        .unwrap();
    assert!(
        store
            .claim_failure_alert(org_a, ch.id)
            .await
            .unwrap()
            .is_none()
    );
    store
        .release_failure_alert(org_a, ch.id, claimed)
        .await
        .unwrap();
    let reclaimed = store
        .claim_failure_alert(org_a, ch.id)
        .await
        .unwrap()
        .expect("a released claim is owed again");
    assert!(reclaimed >= claimed);

    let recovered = store
        .record_delivery_outcome(org_a, ch.id, true)
        .await
        .unwrap();
    assert_eq!(recovered.consecutive_failures, 0);
    assert_eq!(recovered.failing_since, None);
    assert!(
        store
            .claim_failure_alert(org_a, ch.id)
            .await
            .unwrap()
            .is_none()
    );

    // Recovering and dying again inside the cooldown is a flapping endpoint,
    // not news: one report per channel per cooldown, whatever the runs do.
    store
        .record_delivery_outcome(org_a, ch.id, false)
        .await
        .unwrap();
    assert!(
        store
            .claim_failure_alert(org_a, ch.id)
            .await
            .unwrap()
            .is_none(),
        "a flapping endpoint does not mail on every cycle"
    );

    // The stamp says when the channel last worked, so a later failure leaves it
    // where the recovery above put it.
    let landed = store.get(org_a, ch.id).await.unwrap().unwrap();
    let stamped = landed
        .last_delivered_at
        .expect("the delivery that landed above stamps");
    store
        .record_delivery_outcome(org_a, ch.id, false)
        .await
        .unwrap();
    let failed = store.get(org_a, ch.id).await.unwrap().unwrap();
    assert_eq!(failed.last_delivered_at, Some(stamped));

    // Every ordinary save carries `enabled: true`.
    let save = |enabled| NotificationChannelUpdate {
        enabled: Some(enabled),
        ..Default::default()
    };
    store
        .update(
            org_a,
            ch.id,
            NotificationChannelUpdate {
                name: Some("ops renamed".into()),
                ..save(true)
            },
            WriteSource::Ui,
            None,
        )
        .await
        .unwrap()
        .unwrap();
    let saved = store.get(org_a, ch.id).await.unwrap().unwrap();
    assert!(saved.consecutive_failures > 0);
    assert!(saved.failing_since.is_some());

    // Off and back on is the operator saying it is dealt with.
    store
        .update(org_a, ch.id, save(false), WriteSource::Ui, None)
        .await
        .unwrap()
        .unwrap();
    store
        .update(org_a, ch.id, save(true), WriteSource::Ui, None)
        .await
        .unwrap()
        .unwrap();
    let reset = store.get(org_a, ch.id).await.unwrap().unwrap();
    assert_eq!(reset.consecutive_failures, 0);
    assert_eq!(reset.failing_since, None);

    cleanup(&pool, &[org_a, org_b], &[user_a, user_b]).await;
}

async fn failing_now(pool: &sqlx::PgPool, limit: u32, transport: &str) -> i64 {
    uptimepage::observability::channel_health::failing_by_transport(pool, limit)
        .await
        .expect("gauge query runs")
        .into_iter()
        .find(|(kind, _)| kind == transport)
        .map_or(0, |(_, n)| n)
}

/// The gauge SQL and `NotificationChannel::is_failing` have to agree. Asserts
/// deltas, not absolutes: the query is operator-wide and the DB is shared.
#[tokio::test]
#[ignore = "requires DATABASE_URL — run via DATABASE_URL=... cargo test -- --ignored"]
async fn the_failing_channel_gauge_agrees_with_the_domain_predicate_live_pg() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    const LIMIT: u32 = 3;
    let (org_a, org_b, user_a, user_b) = two_orgs(&pool, "nc-gauge").await;
    let store = PgNotificationChannelStore::new(pool.clone(), None);

    let slack_before = failing_now(&pool, LIMIT, "slack").await;
    let email_before = failing_now(&pool, LIMIT, "email").await;

    let dead = store
        .create(
            org_a,
            slack("Gauge Dead", "T/G/dead"),
            WriteSource::Ui,
            i64::MAX,
            None,
        )
        .await
        .expect("dead channel created");
    let flaky = store
        .create(
            org_a,
            slack("Gauge Flaky", "T/G/flaky"),
            WriteSource::Ui,
            i64::MAX,
            None,
        )
        .await
        .expect("flaky channel created");
    // Seeding would land it pre-verified; the unverified one is the case here.
    let unverified = store
        .create(
            org_a,
            NewNotificationChannel {
                name: "Gauge Unverified".into(),
                config: ChannelConfig::Email(EmailConfig {
                    to: format!("gauge-{}@example.com", org_a.0),
                }),
                enabled: true,
                auto_bind_tags: Vec::new(),
                acknowledge_button: true,
                resolve_button: false,
            },
            WriteSource::Ui,
            i64::MAX,
            None,
        )
        .await
        .expect("unverified address created");
    assert_eq!(unverified.verified_at, None);

    for _ in 0..LIMIT {
        store
            .record_delivery_outcome(org_a, dead.id, false)
            .await
            .unwrap();
        store
            .record_delivery_outcome(org_a, unverified.id, false)
            .await
            .unwrap();
    }
    store
        .record_delivery_outcome(org_a, flaky.id, false)
        .await
        .unwrap();

    assert_eq!(
        failing_now(&pool, LIMIT, "slack").await - slack_before,
        1,
        "only the channel past the threshold counts"
    );
    assert_eq!(
        failing_now(&pool, LIMIT, "email").await - email_before,
        0,
        "an unverified address fails by design and is not a dead endpoint"
    );

    let dead_row = store.get(org_a, dead.id).await.unwrap().unwrap();
    let flaky_row = store.get(org_a, flaky.id).await.unwrap().unwrap();
    let unverified_row = store.get(org_a, unverified.id).await.unwrap().unwrap();
    assert!(dead_row.is_failing(LIMIT));
    assert!(!flaky_row.is_failing(LIMIT));
    assert!(!unverified_row.is_failing(LIMIT));

    assert!(
        uptimepage::observability::channel_health::failing_by_transport(&pool, 0)
            .await
            .unwrap()
            .is_empty()
    );

    // Deleting the org pauses monitoring, freezing the run where it stands —
    // counting it would alert on something no operator can clear.
    sqlx::query("UPDATE organizations SET deleted_at = now() WHERE id = $1")
        .bind(org_a.0)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        failing_now(&pool, LIMIT, "slack").await - slack_before,
        0,
        "a deleted org's channels drop out of the count"
    );
    sqlx::query("UPDATE organizations SET deleted_at = NULL WHERE id = $1")
        .bind(org_a.0)
        .execute(&pool)
        .await
        .unwrap();

    store
        .record_delivery_outcome(org_a, dead.id, true)
        .await
        .unwrap();
    assert_eq!(
        failing_now(&pool, LIMIT, "slack").await - slack_before,
        0,
        "a recovered channel stops being counted"
    );

    cleanup(&pool, &[org_a, org_b], &[user_a, user_b]).await;
}

/// The switch is stored as sent, kept by a save that leaves it out, and read
/// back by both the single get the paging path uses and the list.
#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn the_acknowledge_button_switch_round_trips_pg() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let (org_a, org_b, user_a, user_b) = two_orgs(&pool, "nc-ack").await;
    let store = PgNotificationChannelStore::new(pool.clone(), None);
    let mut room = slack("A customer room", "T/B/ackoff");
    room.acknowledge_button = false;
    let ch = store
        .create(org_a, room, WriteSource::Ui, 10, Some(user_a))
        .await
        .unwrap();
    assert!(!ch.acknowledge_button);

    let save = |on| NotificationChannelUpdate {
        acknowledge_button: on,
        ..Default::default()
    };
    let kept = store
        .update(org_a, ch.id, save(None), WriteSource::Ui, Some(user_a))
        .await
        .unwrap()
        .unwrap();
    assert!(!kept.acknowledge_button);
    assert!(
        !store
            .takes(org_a, ch.id, AlertAction::Acknowledge)
            .await
            .unwrap()
    );
    store
        .update(
            org_a,
            ch.id,
            save(Some(true)),
            WriteSource::Ui,
            Some(user_a),
        )
        .await
        .unwrap()
        .unwrap();
    let got = store.get(org_a, ch.id).await.unwrap().unwrap();
    assert!(got.acknowledge_button);
    assert!(
        store
            .takes(org_a, ch.id, AlertAction::Acknowledge)
            .await
            .unwrap()
    );
    // Scoped to the org, and a channel that is gone takes nothing.
    assert!(
        !store
            .takes(org_b, ch.id, AlertAction::Acknowledge)
            .await
            .unwrap()
    );
    assert!(
        !store
            .takes(org_a, uuid::Uuid::now_v7(), AlertAction::Acknowledge)
            .await
            .unwrap()
    );
    let listed = store.list(org_a).await.unwrap();
    assert!(
        listed
            .iter()
            .find(|c| c.id == ch.id)
            .unwrap()
            .acknowledge_button
    );

    cleanup(&pool, &[org_a, org_b], &[user_a, user_b]).await;
}

/// Resolve is off until switched on, switched apart from Acknowledge, and a
/// kind whose press cannot name the presser never takes it.
#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn the_resolve_button_switch_round_trips_and_stands_apart_from_acknowledge_pg() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let (org_a, org_b, user_a, user_b) = two_orgs(&pool, "nc-resolve").await;
    let store = PgNotificationChannelStore::new(pool.clone(), None);
    let ch = store
        .create(
            org_a,
            slack("Ops", "T/B/resolve"),
            WriteSource::Ui,
            10,
            Some(user_a),
        )
        .await
        .unwrap();
    assert!(!ch.resolve_button, "off until someone turns it on");
    let takes = |action| store.takes(org_a, ch.id, action);
    assert!(takes(AlertAction::Acknowledge).await.unwrap());
    assert!(!takes(AlertAction::Resolve).await.unwrap());

    let save = |acknowledge, resolve| NotificationChannelUpdate {
        acknowledge_button: acknowledge,
        resolve_button: resolve,
        ..Default::default()
    };
    let on = store
        .update(
            org_a,
            ch.id,
            save(None, Some(true)),
            WriteSource::Ui,
            Some(user_a),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(on.resolve_button && on.acknowledge_button);
    assert!(takes(AlertAction::Resolve).await.unwrap());

    // A save that leaves it out keeps it, and the other switch is its own.
    let kept = store
        .update(
            org_a,
            ch.id,
            save(Some(false), None),
            WriteSource::Ui,
            Some(user_a),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(kept.resolve_button && !kept.acknowledge_button);
    assert!(!takes(AlertAction::Acknowledge).await.unwrap());
    assert!(takes(AlertAction::Resolve).await.unwrap());
    assert!(
        store
            .get(org_a, ch.id)
            .await
            .unwrap()
            .unwrap()
            .resolve_button
    );
    assert!(
        store
            .list(org_a)
            .await
            .unwrap()
            .iter()
            .find(|c| c.id == ch.id)
            .unwrap()
            .resolve_button
    );
    // Scoped to the org, and a channel that is gone takes nothing.
    assert!(
        !store
            .takes(org_b, ch.id, AlertAction::Resolve)
            .await
            .unwrap()
    );
    assert!(
        !store
            .takes(org_a, uuid::Uuid::now_v7(), AlertAction::Resolve)
            .await
            .unwrap()
    );

    // An ntfy link is possession alone, so it takes Acknowledge and never
    // Resolve, however the switch is set.
    let ntfy = store
        .create(
            org_a,
            NewNotificationChannel {
                name: "Phone".into(),
                config: ChannelConfig::Ntfy(NtfyConfig {
                    server_url: "https://ntfy.sh".into(),
                    topic: "ops-alerts".into(),
                    access_token: None,
                }),
                enabled: true,
                auto_bind_tags: Vec::new(),
                acknowledge_button: true,
                resolve_button: true,
            },
            WriteSource::Ui,
            10,
            Some(user_a),
        )
        .await
        .unwrap();
    assert!(
        store
            .takes(org_a, ntfy.id, AlertAction::Acknowledge)
            .await
            .unwrap()
    );
    assert!(
        !store
            .takes(org_a, ntfy.id, AlertAction::Resolve)
            .await
            .unwrap()
    );

    cleanup(&pool, &[org_a, org_b], &[user_a, user_b]).await;
}

/// A Resolve press finds its channel through the Resolve switch alone.
#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_resolve_press_finds_only_channels_with_resolve_switched_on_pg() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let (org_a, org_b, user_a, user_b) = two_orgs(&pool, "nc-resolvepress").await;
    let store = PgNotificationChannelStore::new(pool.clone(), None);
    let slack_channel = format!(
        "C{}",
        &uuid::Uuid::new_v4().simple().to_string()[..10].to_uppercase()
    );
    let ch = store
        .create(
            org_a,
            NewNotificationChannel {
                name: "Ops".into(),
                config: ChannelConfig::SlackApp(SlackAppConfig {
                    webhook_url: "https://hooks.slack.com/services/T/B/resolvepress".into(),
                    channel: "#ops".into(),
                    channel_id: slack_channel.clone(),
                    team_id: Some("T0AB12CD3".into()),
                    mention: None,
                }),
                enabled: true,
                auto_bind_tags: Vec::new(),
                acknowledge_button: true,
                resolve_button: false,
            },
            WriteSource::Ui,
            10,
            Some(user_a),
        )
        .await
        .unwrap();
    let finding =
        |action| store.taking_by_external_ref(ChannelKind::SlackApp, &slack_channel, action);
    assert_eq!(
        finding(AlertAction::Acknowledge).await.unwrap(),
        [(org_a, ch.id)]
    );
    assert!(finding(AlertAction::Resolve).await.unwrap().is_empty());

    store
        .update(
            org_a,
            ch.id,
            NotificationChannelUpdate {
                resolve_button: Some(true),
                acknowledge_button: Some(false),
                ..Default::default()
            },
            WriteSource::Ui,
            Some(user_a),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        finding(AlertAction::Resolve).await.unwrap(),
        [(org_a, ch.id)]
    );
    assert!(finding(AlertAction::Acknowledge).await.unwrap().is_empty());

    cleanup(&pool, &[org_a, org_b], &[user_a, user_b]).await;
}

/// A press finds its channel by the Slack channel it came from, across orgs,
/// and only while that channel still takes acknowledgements: the switch, the
/// enabled flag and the kind each withdraw it.
#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_press_finds_only_channels_that_still_take_acknowledgements_pg() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let (org_a, org_b, user_a, user_b) = two_orgs(&pool, "nc-press").await;
    let store = PgNotificationChannelStore::new(pool.clone(), None);
    let slack_channel = format!(
        "C{}",
        &uuid::Uuid::new_v4().simple().to_string()[..10].to_uppercase()
    );
    let connected = |name: &str| NewNotificationChannel {
        name: name.into(),
        config: ChannelConfig::SlackApp(SlackAppConfig {
            webhook_url: "https://hooks.slack.com/services/T/B/press".into(),
            channel: "#ops".into(),
            channel_id: slack_channel.clone(),
            team_id: Some("T0AB12CD3".into()),
            mention: None,
        }),
        enabled: true,
        auto_bind_tags: Vec::new(),
        acknowledge_button: true,
        resolve_button: false,
    };
    let a = store
        .create(org_a, connected("Ops"), WriteSource::Ui, 10, Some(user_a))
        .await
        .unwrap();
    let b = store
        .create(org_b, connected("Ops"), WriteSource::Ui, 10, Some(user_b))
        .await
        .unwrap();
    let found = || {
        store.taking_by_external_ref(
            ChannelKind::SlackApp,
            &slack_channel,
            AlertAction::Acknowledge,
        )
    };
    let both = found().await.unwrap();
    assert_eq!(both.len(), 2, "{both:?}");
    assert!(both.contains(&(org_a, a.id)) && both.contains(&(org_b, b.id)));
    assert!(
        store
            .taking_by_external_ref(
                ChannelKind::TelegramApp,
                &slack_channel,
                AlertAction::Acknowledge
            )
            .await
            .unwrap()
            .is_empty()
    );

    store
        .update(
            org_a,
            a.id,
            NotificationChannelUpdate {
                acknowledge_button: Some(false),
                ..Default::default()
            },
            WriteSource::Ui,
            Some(user_a),
        )
        .await
        .unwrap()
        .unwrap();
    store
        .update(
            org_b,
            b.id,
            NotificationChannelUpdate {
                enabled: Some(false),
                ..Default::default()
            },
            WriteSource::Ui,
            Some(user_b),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(found().await.unwrap().is_empty());

    // A destination its provider reports dead is dead whatever the button says.
    store
        .update(
            org_b,
            b.id,
            NotificationChannelUpdate {
                enabled: Some(true),
                ..Default::default()
            },
            WriteSource::Ui,
            Some(user_b),
        )
        .await
        .unwrap()
        .unwrap();
    let disabled = store
        .disable_by_external_ref(ChannelKind::SlackApp, &slack_channel, "gone")
        .await
        .unwrap();
    assert_eq!(disabled, 2, "the switched-off channel is disabled too");

    cleanup(&pool, &[org_a, org_b], &[user_a, user_b]).await;
}

/// A press on a Discord alert finds its channel by the webhook that posted
/// it, the key a `discord_app` channel is stored under.
#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_discord_press_finds_its_channel_by_webhook_pg() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let (org_a, org_b, user_a, user_b) = two_orgs(&pool, "nc-discord").await;
    let store = PgNotificationChannelStore::new(pool.clone(), None);
    let webhook = format!("1{:018}", uuid::Uuid::now_v7().as_u128() % 10u128.pow(18));
    let channel = store
        .create(
            org_a,
            NewNotificationChannel {
                name: "Ops".into(),
                config: ChannelConfig::DiscordApp(DiscordAppConfig {
                    webhook_url: format!("https://discord.com/api/webhooks/{webhook}/tok"),
                    webhook_id: webhook.clone(),
                    mention: Some("&123456789012345678".into()),
                }),
                enabled: true,
                auto_bind_tags: Vec::new(),
                acknowledge_button: true,
                resolve_button: false,
            },
            WriteSource::Ui,
            10,
            Some(user_a),
        )
        .await
        .unwrap();
    assert_eq!(channel.kind, ChannelKind::DiscordApp);
    assert_eq!(
        store
            .taking_by_external_ref(ChannelKind::DiscordApp, &webhook, AlertAction::Acknowledge)
            .await
            .unwrap(),
        [(org_a, channel.id)]
    );
    assert!(
        store
            .taking_by_external_ref(ChannelKind::SlackApp, &webhook, AlertAction::Acknowledge)
            .await
            .unwrap()
            .is_empty()
    );

    cleanup(&pool, &[org_a, org_b], &[user_a, user_b]).await;
}

/// Two monitors bound to one channel, `(low, high)` by id, and the delete the
/// tests below race against it parked on `high`'s binding after it took
/// `low`'s.
async fn two_monitors_on_one_channel(
    pool: &sqlx::PgPool,
    tag: &str,
) -> (
    uptimepage::domain::OrgId,
    uptimepage::domain::OrgId,
    uptimepage::domain::UserId,
    uptimepage::domain::UserId,
    Uuid,
    Uuid,
    Uuid,
) {
    let (org, other, user, other_user) = two_orgs(pool, tag).await;
    let channels = PgNotificationChannelStore::new(pool.clone(), None);
    let targets = PostgresTargetStore::from_pool(pool.clone(), None);
    let ch = channels
        .create(
            org,
            slack("A", &format!("T/B/{tag}")),
            WriteSource::Ui,
            i64::MAX,
            None,
        )
        .await
        .unwrap()
        .id;
    let mut ids = Vec::new();
    for name in ["a", "b"] {
        let t = targets
            .create(
                org,
                bound_target(name, &[ch]),
                WriteSource::Ui,
                None,
                uptimepage::domain::WriteCaps::UNLIMITED,
            )
            .await
            .unwrap();
        ids.push(t.id);
    }
    (
        org,
        other,
        user,
        other_user,
        ch,
        ids[0].min(ids[1]),
        ids[0].max(ids[1]),
    )
}

/// A channel delete and a bulk remove of that channel both drop the bindings
/// of several monitors. Both lock them in monitor order first, so neither can
/// hold one binding while waiting on the other's.
#[tokio::test]
#[ignore = "requires DATABASE_URL — run via DATABASE_URL=... cargo test -- --ignored"]
async fn a_bulk_remove_and_a_channel_delete_take_shared_bindings_in_one_order_live_pg() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let workers = pg_pool_from_env().await.unwrap();
    let (org, other, user, other_user, ch, low, high) =
        two_monitors_on_one_channel(&pool, "nc-bulk-rm").await;

    let (hold, holder) = hold_binding(&pool, high, ch).await;
    let delete_channel = tokio::spawn({
        let store = PgNotificationChannelStore::new(workers.clone(), None);
        async move { store.delete(org, ch, None).await }
    });
    let channel_deleter = wait_blocked_by(&pool, holder).await;
    let remove = tokio::spawn({
        let store = PostgresTargetStore::from_pool(workers.clone(), None);
        async move {
            store
                .edit_channels(org, &[low, high], ChannelEdit::Remove(&[ch]), None)
                .await
        }
    });
    wait_blocked_by(&pool, channel_deleter).await;
    hold.rollback().await.unwrap();

    assert!(delete_channel.await.unwrap().unwrap());
    assert_eq!(remove.await.unwrap().unwrap().len(), 2);

    cleanup(&pool, &[org, other], &[user, other_user]).await;
}

/// A bulk monitor delete cascades the bindings of several monitors; it locks
/// them in monitor order first, as the channel delete does.
#[tokio::test]
#[ignore = "requires DATABASE_URL — run via DATABASE_URL=... cargo test -- --ignored"]
async fn a_bulk_monitor_delete_and_a_channel_delete_take_shared_bindings_in_one_order_live_pg() {
    let Some(pool) = pg_pool_from_env().await else {
        return;
    };
    let workers = pg_pool_from_env().await.unwrap();
    let (org, other, user, other_user, ch, low, high) =
        two_monitors_on_one_channel(&pool, "nc-bulk-del").await;

    let (hold, holder) = hold_binding(&pool, high, ch).await;
    let delete_channel = tokio::spawn({
        let store = PgNotificationChannelStore::new(workers.clone(), None);
        async move { store.delete(org, ch, None).await }
    });
    let channel_deleter = wait_blocked_by(&pool, holder).await;
    let delete_monitors = tokio::spawn({
        let store = PostgresTargetStore::from_pool(workers.clone(), None);
        async move { store.delete_bulk(org, &[low, high], None).await }
    });
    wait_blocked_by(&pool, channel_deleter).await;
    hold.rollback().await.unwrap();

    assert!(delete_channel.await.unwrap().unwrap());
    assert_eq!(delete_monitors.await.unwrap().unwrap().len(), 2);

    cleanup(&pool, &[org, other], &[user, other_user]).await;
}
