//! The escalation engine paging a group by its rule, against Postgres: nobody
//! paged below the rule, the notice a waiting member sends and its recovery,
//! the group's page once the rule holds, and what the sweep does when no
//! incident says the rule changed.

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::http::StatusCode;
use axum::routing::post;
use chrono::Utc;
use parking_lot::Mutex;
use serde_json::Value;
use uuid::Uuid;

use uptimepage::domain::{
    AlertBinding, ChannelConfig, CheckStatus, DownRule, GroupRule, MonitorGroupUpdate,
    NewMonitorGroup, NewNotificationChannel, NotificationOutcome, NotificationReason,
    NotificationStatus, PagerDutyConfig, TargetAlerts, WebhookConfig, WriteSource,
};
use uptimepage::public_status::IncidentStore;
use uptimepage::storage::group_incidents::{Attach, CountGap, attach_member, count_gap};
use uptimepage::storage::{
    Actor, IncidentOpsStore, LifecycleOutcome, MonitorGroupStore, NotificationChannelStore,
    PgNotificationChannelStore, TargetStore,
};

use crate::common;
use crate::group_paging_pg_test::Fixture;

const EVERY: GroupRule = GroupRule {
    rule: DownRule::All,
    count: 1,
};

fn at_least(count: u32) -> GroupRule {
    GroupRule {
        rule: DownRule::Count,
        count,
    }
}

/// What a webhook channel that answers received, oldest first.
#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<Value>>>);

impl Sink {
    fn last(&self) -> Value {
        self.0
            .lock()
            .last()
            .cloned()
            .expect("nothing was delivered")
    }

    fn reasons(&self) -> Vec<String> {
        self.0
            .lock()
            .iter()
            .map(|b| b["reason"].as_str().unwrap_or_default().to_owned())
            .collect()
    }
}

/// A webhook channel whose deliveries succeed, bound by `tags` as well.
async fn delivering(f: &Fixture, name: &str, tags: &[&str]) -> (Uuid, Sink) {
    let sink = Sink::default();
    let received = sink.clone();
    let router = Router::new().route(
        "/hook",
        post(move |Json(body): Json<Value>| {
            received.0.lock().push(body);
            async { StatusCode::OK }
        }),
    );
    let addr = common::spawn_router(router).await;
    let config = ChannelConfig::Webhook(WebhookConfig {
        url: format!("http://{addr}/hook"),
        headers: Default::default(),
        secret: None,
    });
    (channel(f, name, config, tags).await, sink)
}

async fn channel(f: &Fixture, name: &str, config: ChannelConfig, tags: &[&str]) -> Uuid {
    PgNotificationChannelStore::new(f.pool.clone(), None)
        .create(
            f.org,
            NewNotificationChannel {
                name: name.into(),
                config,
                enabled: true,
                auto_bind_tags: tags.iter().map(|t| t.to_string()).collect(),
                acknowledge_button: false,
                resolve_button: false,
            },
            WriteSource::Ui,
            i64::MAX,
            None,
        )
        .await
        .unwrap()
        .id
}

struct Ruled<'a> {
    name: &'a str,
    channels: &'a [Uuid],
    tags: &'a [&'a str],
    rule: GroupRule,
    notice: bool,
}

impl<'a> Ruled<'a> {
    fn new(name: &'a str, channels: &'a [Uuid], rule: GroupRule) -> Self {
        Self {
            name,
            channels,
            tags: &[],
            rule,
            notice: true,
        }
    }

    async fn create(self, f: &Fixture) -> Uuid {
        let mut new = NewMonitorGroup::named(self.name);
        new.alert_as_one = true;
        new.alerts = TargetAlerts(
            self.channels
                .iter()
                .map(|channel_id| AlertBinding {
                    channel_id: *channel_id,
                })
                .collect(),
        );
        new.tags = self.tags.iter().map(|t| t.to_string()).collect();
        let id = f
            .groups
            .create(f.org, new, WriteSource::Ui, None, i64::MAX)
            .await
            .unwrap()
            .id;
        assert!(
            common::set_rule(&f.pool, f.org, id, self.rule, self.notice)
                .await
                .unwrap()
        );
        id
    }
}

async fn fails(f: &Fixture, monitor: Uuid) -> Uuid {
    let incident = f.down(monitor).await;
    f.signal(incident, NotificationReason::Opened).await;
    incident
}

/// The member recovers as the writer closes it, with every signal it sends.
async fn recovers(f: &Fixture, incident: Uuid) -> Option<Uuid> {
    let closed = f
        .writer
        .close(f.org, incident, Utc::now())
        .await
        .unwrap()
        .expect("the member was open");
    f.signal(incident, NotificationReason::Resolved).await;
    if let Some(group_incident) = closed.group_incident {
        f.signal(group_incident, NotificationReason::Resolved).await;
    }
    closed.group_incident
}

/// `(reason, channel, status)` of each row with a channel, those recorded
/// together by channel name.
async fn rows(f: &Fixture, incident: Uuid) -> Vec<(String, Uuid, String)> {
    sqlx::query_as(
        "SELECT n.reason, n.channel_id, n.status FROM incident_notifications n \
         JOIN notification_channels c ON c.id = n.channel_id \
         WHERE n.incident_id = $1 ORDER BY n.created_at, c.name",
    )
    .bind(incident)
    .fetch_all(&f.pool)
    .await
    .unwrap()
}

fn sent(reason: &str, channel: Uuid) -> (String, Uuid, String) {
    (reason.into(), channel, "sent".into())
}

async fn waits(f: &Fixture, incident: Uuid) -> bool {
    f.column::<bool>(
        incident,
        "ended_at IS NULL AND group_incident_id IS NULL \
         AND group_waiting_since IS NOT NULL AND page_owed_at IS NULL",
    )
    .await
}

/// As the hold on every notice below the rule running out: each one held now
/// comes due, and the sweep sends it.
async fn hold_passes(f: &Fixture) {
    sqlx::query(
        "UPDATE incidents SET below_rule_owed_at = below_rule_owed_at - interval '1 hour' \
         WHERE org_id = $1 AND below_rule_owed_at IS NOT NULL",
    )
    .bind(f.org.0)
    .execute(&f.pool)
    .await
    .unwrap();
    f.engine.sweep_once().await;
}

/// The notices sent for `incident` once its notice has been owed for `secs`
/// and a sweep has run.
async fn owed_for(f: &Fixture, incident: Uuid, secs: f64) -> Vec<(String, Uuid, String)> {
    sqlx::query(
        "UPDATE incidents SET below_rule_owed_at = now() - make_interval(secs => $2) WHERE id = $1",
    )
    .bind(incident)
    .bind(secs)
    .execute(&f.pool)
    .await
    .unwrap();
    f.engine.sweep_once().await;
    rows(f, incident).await
}

async fn sql(f: &Fixture, statement: &str, id: Uuid) {
    sqlx::query(statement)
        .bind(id)
        .execute(&f.pool)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn all_pages_once_every_member_fails_and_recovers_with_the_first_back() {
    let Some(f) = Fixture::new("grp_all").await else {
        return;
    };
    let (ops, sink) = delivering(&f, "ops", &[]).await;
    let group = Ruled::new("DNS", &[ops], EVERY).create(&f).await;
    let mut ns = Vec::new();
    for name in ["ns1", "ns2", "ns3", "ns4"] {
        ns.push(f.monitor(name, "DNS", None).await);
    }

    let d1 = fails(&f, ns[0]).await;
    hold_passes(&f).await;
    let d2 = fails(&f, ns[1]).await;
    hold_passes(&f).await;
    let d3 = fails(&f, ns[2]).await;
    hold_passes(&f).await;
    assert_eq!(f.open_group_incident(group).await, None);
    for member in [d1, d2, d3] {
        assert!(waits(&f, member).await);
        assert_eq!(rows(&f, member).await, [sent("below_rule", ops)]);
    }
    let first = sink.0.lock()[0].clone();
    assert_eq!(first["reason"], "below_rule");
    assert_eq!(first["monitor_name"], "ns1");
    assert_eq!(first["urgency"], "low");
    assert_eq!(first["note"], "DNS holds: 1 of 4 failing, alerts at 4.");
    assert_eq!(
        sink.last()["note"],
        "DNS holds: 3 of 4 failing, alerts at 4."
    );

    let d4 = fails(&f, ns[3]).await;
    let incident = f.open_group_incident(group).await.expect("all four failed");
    assert_eq!(rows(&f, incident).await, [sent("opened", ops)]);
    assert!(rows(&f, d4).await.is_empty());
    let page = sink.last();
    assert_eq!(page["reason"], "opened");
    assert_eq!(page["monitor_name"], "DNS");
    assert_eq!(page["urgency"], "high");
    assert_eq!(page["note"], "Down: ns1, ns2 and 2 more");

    assert_eq!(recovers(&f, d2).await, Some(incident));
    assert_eq!(
        rows(&f, incident).await,
        [sent("opened", ops), sent("resolved", ops)]
    );
    assert_eq!(sink.last()["note"], "Still down: ns1, ns3 and ns4");
    assert_eq!(
        rows(&f, d2).await,
        [sent("below_rule", ops)],
        "the group's recovery spoke for a member attached when it closed"
    );
    for member in [d1, d3, d4] {
        assert!(waits(&f, member).await);
    }
    assert_eq!(rows(&f, d1).await, [sent("below_rule", ops)]);
    assert!(
        rows(&f, d4).await.is_empty(),
        "back below the rule is not news"
    );

    assert_eq!(recovers(&f, d1).await, None);
    assert_eq!(
        rows(&f, d1).await,
        [sent("below_rule", ops), sent("resolved", ops)]
    );
    assert_eq!(recovers(&f, d4).await, None);
    assert!(
        rows(&f, d4).await.is_empty(),
        "a member nobody was told about recovers in silence"
    );

    // A monitor opens nothing that starts before its last incident ended.
    sqlx::query(
        "UPDATE incidents SET started_at = started_at - interval '1 hour', \
         ended_at = ended_at - interval '1 hour' WHERE org_id = $1 AND ended_at IS NOT NULL",
    )
    .bind(f.org.0)
    .execute(&f.pool)
    .await
    .unwrap();
    let again = fails(&f, ns[1]).await;
    assert!(waits(&f, again).await);
    fails(&f, ns[0]).await;
    assert_eq!(f.open_group_incident(group).await, None);
    fails(&f, ns[3]).await;
    let second = f.open_group_incident(group).await.expect("down again");
    assert_ne!(second, incident);
    assert_eq!(rows(&f, second).await, [sent("opened", ops)]);
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_notice_never_reaches_a_channel_that_pages_a_person() {
    let Some(f) = Fixture::new("grp_transport").await else {
        return;
    };
    let (chat, _) = delivering(&f, "chat", &[]).await;
    let (tagged, _) = delivering(&f, "tagged", &["dns"]).await;
    let pager = channel(
        &f,
        "pager",
        ChannelConfig::PagerDuty(PagerDutyConfig {
            routing_key: "a".repeat(32),
        }),
        &["dns"],
    )
    .await;

    Ruled {
        tags: &["dns"],
        ..Ruled::new("DNS", &[pager, chat], EVERY)
    }
    .create(&f)
    .await;
    let ns1 = f.monitor("ns1", "DNS", None).await;
    f.monitor("ns2", "DNS", None).await;
    let d1 = fails(&f, ns1).await;
    hold_passes(&f).await;
    assert_eq!(
        rows(&f, d1).await,
        [sent("below_rule", chat), sent("below_rule", tagged)]
    );
    recovers(&f, d1).await;
    let mut recovery = rows(&f, d1).await.split_off(2);
    recovery.sort();
    let mut expected = [sent("resolved", chat), sent("resolved", tagged)];
    expected.sort();
    assert_eq!(recovery, expected);

    Ruled::new("MX", &[pager], EVERY).create(&f).await;
    let mx1 = f.monitor("mx1", "MX", None).await;
    f.monitor("mx2", "MX", None).await;
    let quiet = fails(&f, mx1).await;
    hold_passes(&f).await;
    assert!(waits(&f, quiet).await);
    assert!(rows(&f, quiet).await.is_empty());
    assert!(
        f.column::<bool>(quiet, "below_rule_owed_at IS NULL").await,
        "nobody to tell settles what was owed"
    );

    Ruled {
        notice: false,
        ..Ruled::new("API", &[chat], EVERY)
    }
    .create(&f)
    .await;
    let api1 = f.monitor("api1", "API", None).await;
    f.monitor("api2", "API", None).await;
    let silent = fails(&f, api1).await;
    hold_passes(&f).await;
    assert!(waits(&f, silent).await);
    assert!(rows(&f, silent).await.is_empty());
    recovers(&f, silent).await;
    assert!(rows(&f, silent).await.is_empty());
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_recovery_goes_only_where_the_notice_arrived() {
    let Some(f) = Fixture::new("grp_recover").await else {
        return;
    };
    let (chat, sink) = delivering(&f, "chat", &[]).await;
    let dead = f.channel("dead").await;
    Ruled::new("DNS", &[chat, dead], EVERY).create(&f).await;
    let ns1 = f.monitor("ns1", "DNS", None).await;
    let ns2 = f.monitor("ns2", "DNS", None).await;

    let d1 = fails(&f, ns1).await;
    hold_passes(&f).await;
    assert_eq!(
        rows(&f, d1).await,
        [
            sent("below_rule", chat),
            ("below_rule".into(), dead, "failed".into())
        ]
    );
    recovers(&f, d1).await;
    assert_eq!(rows(&f, d1).await[2..], [sent("resolved", chat)]);
    assert_eq!(sink.reasons(), ["below_rule", "resolved"]);

    sql(
        &f,
        "UPDATE targets SET notify_recovery = false WHERE id = $1",
        ns2,
    )
    .await;
    let d2 = fails(&f, ns2).await;
    hold_passes(&f).await;
    recovers(&f, d2).await;
    assert_eq!(rows(&f, d2).await.len(), 2, "its monitor opted out");
    assert_eq!(sink.reasons(), ["below_rule", "resolved", "below_rule"]);
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_notice_waits_out_its_hold_and_the_sweep_pages_what_was_left_owed() {
    let Some(f) = Fixture::new("grp_owed").await else {
        return;
    };
    let (ops, _) = delivering(&f, "ops", &[]).await;
    let group = Ruled::new("DNS", &[ops], EVERY).create(&f).await;
    let ns1 = f.monitor("ns1", "DNS", None).await;
    let ns2 = f.monitor("ns2", "DNS", None).await;

    let d1 = f.down(ns1).await;
    assert_eq!(
        attach_member(&f.pool, f.org, d1).await.unwrap(),
        Attach::Waiting
    );
    assert!(rows(&f, d1).await.is_empty());
    assert!(
        owed_for(&f, d1, 70.0).await.is_empty(),
        "ns2 is checked every 30 s, plus a writer scan and an engine tick"
    );
    assert_eq!(owed_for(&f, d1, 80.0).await, [sent("below_rule", ops)]);

    let d2 = f.down(ns2).await;
    assert!(matches!(
        attach_member(&f.pool, f.org, d2).await.unwrap(),
        Attach::Joined { opened: true, .. }
    ));
    let incident = f.open_group_incident(group).await.expect("both failed");
    assert!(rows(&f, incident).await.is_empty());
    f.lose_signal(incident).await;
    f.engine.sweep_once().await;
    f.engine.sweep_once().await;
    assert_eq!(rows(&f, incident).await, [sent("opened", ops)]);

    f.writer.close(f.org, d2, Utc::now()).await.unwrap();
    sql(
        &f,
        "UPDATE incidents SET closing_notice_at = now() - interval '1 hour' WHERE id = $1",
        incident,
    )
    .await;
    f.engine.sweep_once().await;
    f.engine.sweep_once().await;
    assert_eq!(
        rows(&f, incident).await,
        [sent("opened", ops), sent("resolved", ops)]
    );
    assert!(waits(&f, d1).await);
    assert_eq!(rows(&f, d1).await, [sent("below_rule", ops)]);

    Ruled::new("Certs", &[ops], EVERY).create(&f).await;
    let c1 = f.monitor("c1", "Certs", None).await;
    let c2 = f.monitor("c2", "Certs", None).await;
    sql(
        &f,
        "UPDATE targets SET interval_secs = 3600 WHERE id = $1",
        c2,
    )
    .await;
    let dc = fails(&f, c1).await;
    assert!(
        owed_for(&f, dc, 340.0).await.is_empty(),
        "an hourly member holds a notice five minutes, a scan and a tick"
    );
    assert_eq!(owed_for(&f, dc, 350.0).await, [sent("below_rule", ops)]);
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn an_edit_of_the_rule_pages_or_recovers_within_a_tick() {
    let Some(f) = Fixture::new("grp_edit").await else {
        return;
    };
    let (ops, _) = delivering(&f, "ops", &[]).await;
    let group = Ruled::new("DNS", &[ops], EVERY).create(&f).await;
    let ns1 = f.monitor("ns1", "DNS", None).await;
    let ns2 = f.monitor("ns2", "DNS", None).await;
    let d1 = fails(&f, ns1).await;
    f.engine.sweep_once().await;
    assert_eq!(f.open_group_incident(group).await, None);

    let rule = |rule| common::set_rule(&f.pool, f.org, group, rule, true);
    assert!(rule(GroupRule::default()).await.unwrap());
    f.engine.sweep_once().await;
    let incident = f.open_group_incident(group).await.expect("any member now");
    assert_eq!(rows(&f, incident).await, [sent("opened", ops)]);

    assert!(rule(at_least(2)).await.unwrap());
    f.engine.sweep_once().await;
    assert_eq!(f.open_group_incident(group).await, None);
    assert_eq!(
        rows(&f, incident).await,
        [sent("opened", ops), sent("resolved", ops)]
    );
    assert!(waits(&f, d1).await);

    sql(&f, "UPDATE targets SET enabled = false WHERE id = $1", ns2).await;
    f.engine.sweep_once().await;
    let paused = f
        .open_group_incident(group)
        .await
        .expect("nobody left to hold the group up");
    assert_eq!(rows(&f, paused).await, [sent("opened", ops)]);
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_notice_that_never_got_out_stays_unsent_once_the_group_pages() {
    let Some(f) = Fixture::new("grp_stale").await else {
        return;
    };
    let dead = f.channel("dead").await;
    Ruled::new("DNS", &[dead], EVERY).create(&f).await;
    let a = f.monitor("a", "DNS", None).await;
    let b = f.monitor("b", "DNS", None).await;
    let da = fails(&f, a).await;
    hold_passes(&f).await;
    let notice = f.first_page(da).await;
    let status = || async {
        sqlx::query_as::<_, (String, i32, bool)>(
            "SELECT status, attempt, next_attempt_at IS NULL FROM incident_notifications \
             WHERE id = $1",
        )
        .bind(notice)
        .fetch_one(&f.pool)
        .await
        .unwrap()
    };
    assert_eq!(status().await, ("failed".into(), 1, false));
    let due = "UPDATE incident_notifications SET next_attempt_at = now() - interval '1 minute' \
               WHERE id = $1";
    sql(&f, due, notice).await;
    f.engine.sweep_once().await;
    assert_eq!(
        status().await,
        ("failed".into(), 2, false),
        "tried again while its member waits"
    );

    let db = fails(&f, b).await;
    assert_eq!(status().await, ("suppressed".into(), 2, true));
    recovers(&f, db).await;
    assert!(waits(&f, da).await);
    f.engine.sweep_once().await;
    assert_eq!(status().await, ("suppressed".into(), 2, true));

    let outcome = |status| NotificationOutcome {
        status,
        attempt: 1,
        error: None,
        sent_at: None,
        next_attempt_at: Some(Utc::now()),
        provider_receipt: None,
    };
    f.ops
        .mark_notification(f.org, notice, outcome(NotificationStatus::Failed))
        .await
        .unwrap();
    assert_eq!(
        status().await,
        ("suppressed".into(), 2, true),
        "an attempt in flight when the group paged cannot bring it back"
    );
    f.ops
        .mark_notification(f.org, notice, outcome(NotificationStatus::Sent))
        .await
        .unwrap();
    assert_eq!(
        status().await.0,
        "sent",
        "a delivery that happened is recorded"
    );

    Ruled::new("MX", &[dead], EVERY).create(&f).await;
    let c = f.monitor("c", "MX", None).await;
    f.monitor("d", "MX", None).await;
    let dc = fails(&f, c).await;
    hold_passes(&f).await;
    f.writer.close(f.org, dc, Utc::now()).await.unwrap();
    let closed = f.first_page(dc).await;
    sql(&f, due, closed).await;
    f.engine.sweep_once().await;
    let retried: String =
        sqlx::query_scalar("SELECT status FROM incident_notifications WHERE id = $1")
            .bind(closed)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(retried, "suppressed");
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_deleted_group_hands_its_waiting_members_to_their_monitors() {
    let Some(f) = Fixture::new("grp_handover").await else {
        return;
    };
    let (ops, _) = delivering(&f, "ops", &[]).await;
    let (own, _) = delivering(&f, "own", &[]).await;
    let group = Ruled::new("DNS", &[ops], EVERY).create(&f).await;
    let ns1 = f.monitor("ns1", "DNS", Some(own)).await;
    f.monitor("ns2", "DNS", Some(own)).await;
    let d1 = fails(&f, ns1).await;
    hold_passes(&f).await;
    assert_eq!(rows(&f, d1).await, [sent("below_rule", ops)]);

    let deleted = f.groups.delete(f.org, group, None).await.unwrap().unwrap();
    assert_eq!(deleted.closed_incident, None);
    assert_eq!(deleted.detached, [d1]);
    assert!(
        f.column::<bool>(
            d1,
            "routed_group_id IS NULL AND group_waiting_since IS NULL \
             AND detached_at IS NOT NULL AND page_owed_at IS NOT NULL",
        )
        .await
    );
    f.lose_signal(d1).await;
    f.engine.sweep_once().await;
    assert_eq!(
        rows(&f, d1).await,
        [sent("below_rule", ops), sent("reopened", own)]
    );

    sql(
        &f,
        "UPDATE incident_notifications SET created_at = created_at - interval '2 hours' \
         WHERE incident_id = $1",
        d1,
    )
    .await;
    f.engine.sweep_once().await;
    assert_eq!(
        rows(&f, d1).await[2..],
        [sent("reminder", own)],
        "a reminder is the monitor's own"
    );

    recovers(&f, d1).await;
    assert_eq!(
        rows(&f, d1).await[3..],
        [sent("resolved", own), sent("resolved", ops)]
    );
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_member_released_from_a_hold_into_waiting_is_told_once() {
    let Some(f) = Fixture::new("grp_release").await else {
        return;
    };
    let (ops, _) = delivering(&f, "ops", &[]).await;
    let group = Ruled::new("DNS", &[ops], EVERY).create(&f).await;
    let ns1 = f.monitor("ns1", "DNS", None).await;
    f.monitor("ns2", "DNS", None).await;
    let window: Uuid = sqlx::query_scalar(
        "INSERT INTO maintenance_windows (org_id, title, starts_at, ends_at, suppress_alerts) \
         VALUES ($1, 'patching', now() - interval '1 minute', now() + interval '1 hour', true) \
         RETURNING id",
    )
    .bind(f.org.0)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO maintenance_window_components (org_id, maintenance_id, target_id) \
         VALUES ($1, $2, $3)",
    )
    .bind(f.org.0)
    .bind(window)
    .bind(ns1)
    .execute(&f.pool)
    .await
    .unwrap();

    let d1 = fails(&f, ns1).await;
    assert!(!waits(&f, d1).await, "held by the window, not judged yet");
    assert!(rows(&f, d1).await.is_empty());
    f.engine.sweep_once().await;
    assert!(rows(&f, d1).await.is_empty());

    sql(&f, "DELETE FROM maintenance_windows WHERE id = $1", window).await;
    f.engine.sweep_once().await;
    assert!(waits(&f, d1).await);
    assert!(
        rows(&f, d1).await.is_empty(),
        "its notice waits out the hold"
    );
    hold_passes(&f).await;
    assert_eq!(rows(&f, d1).await, [sent("below_rule", ops)]);
    f.engine.sweep_once().await;
    assert_eq!(rows(&f, d1).await, [sent("below_rule", ops)]);
    assert_eq!(f.open_group_incident(group).await, None);
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_member_whose_page_was_held_stops_being_waited_for() {
    let Some(f) = Fixture::new("grp_pending").await else {
        return;
    };
    let (ops, _) = delivering(&f, "ops", &[]).await;
    let group = Ruled::new("DNS", &[ops], EVERY).create(&f).await;
    let ns1 = f.monitor("ns1", "DNS", None).await;
    let ns2 = f.monitor("ns2", "DNS", None).await;
    let d1 = f.down(ns1).await;
    let d2 = f.down(ns2).await;

    f.signal(d1, NotificationReason::Opened).await;
    assert!(
        waits(&f, d1).await,
        "the other member is about to be judged"
    );
    f.engine.sweep_once().await;
    assert_eq!(f.open_group_incident(group).await, None);

    // As a hold's marker leaves it: open, its page settled, never judged.
    sql(
        &f,
        "UPDATE incidents SET page_owed_at = NULL WHERE id = $1",
        d2,
    )
    .await;
    f.engine.sweep_once().await;
    let incident = f
        .open_group_incident(group)
        .await
        .expect("nobody to wait for");
    assert_eq!(rows(&f, incident).await, [sent("opened", ops)]);
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_member_turning_down_raises_the_group_by_its_rule() {
    let Some(f) = Fixture::new("grp_raise").await else {
        return;
    };
    let (ops, _) = delivering(&f, "ops", &[]).await;
    let two = Ruled::new("API", &[ops], at_least(2)).create(&f).await;
    let a = f.monitor("a", "API", None).await;
    let b = f.monitor("b", "API", None).await;
    let da = f.open(a, CheckStatus::Degraded).await;
    f.signal(da, NotificationReason::Opened).await;
    let db = f.open(b, CheckStatus::Degraded).await;
    f.signal(db, NotificationReason::Opened).await;
    let incident = f.open_group_incident(two).await.expect("two failing");
    let state = |incident| f.column::<String>(incident, "status_at_start");
    assert_eq!(state(incident).await, "degraded");

    f.writer.escalate(f.org, da, None).await.unwrap();
    f.engine.sweep_once().await;
    assert_eq!(
        state(incident).await,
        "degraded",
        "one member down is below a rule of two"
    );
    f.writer.escalate(f.org, db, None).await.unwrap();
    assert_eq!(state(incident).await, "degraded");
    f.engine.sweep_once().await;
    assert_eq!(state(incident).await, "down");

    let any = Ruled::new("WEB", &[ops], GroupRule::default())
        .create(&f)
        .await;
    let w = f.monitor("w", "WEB", None).await;
    let dw = f.open(w, CheckStatus::Degraded).await;
    f.signal(dw, NotificationReason::Opened).await;
    let incident = f.open_group_incident(any).await.expect("any member");
    assert_eq!(state(incident).await, "degraded");
    f.writer.escalate(f.org, dw, None).await.unwrap();
    assert_eq!(state(incident).await, "down", "at once, as before");
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_waiting_member_is_acted_on_like_a_quiet_incident() {
    let Some(f) = Fixture::new("grp_actions").await else {
        return;
    };
    let (ops, _) = delivering(&f, "ops", &[]).await;
    let group = Ruled::new("DNS", &[ops], EVERY).create(&f).await;
    let ns1 = f.monitor("ns1", "DNS", None).await;
    f.monitor("ns2", "DNS", None).await;
    let d1 = fails(&f, ns1).await;
    hold_passes(&f).await;
    let updated = |outcome| matches!(outcome, LifecycleOutcome::Updated(_));

    let acked = f
        .ops
        .acknowledge(f.org, d1, Actor::System, None, None)
        .await
        .unwrap();
    assert!(updated(acked.outcome));
    assert!(waits(&f, d1).await);

    let members = [ns1];
    for on in [false, true] {
        f.targets
            .set_enabled(f.org, &members, on, None)
            .await
            .unwrap();
    }
    assert!(f.column::<bool>(d1, "unconfirmed_since IS NOT NULL").await);
    assert!(updated(
        f.ops.resolve(f.org, d1, Actor::System, None).await.unwrap()
    ));
    f.signal(d1, NotificationReason::Resolved).await;
    assert_eq!(
        rows(&f, d1).await,
        [sent("below_rule", ops), sent("resolved", ops)]
    );
    assert_eq!(f.open_group_incident(group).await, None);

    assert!(updated(
        f.ops.reopen(f.org, d1, Actor::System, None).await.unwrap()
    ));
    assert!(
        f.column::<bool>(
            d1,
            "group_waiting_since IS NULL AND page_owed_at IS NOT NULL \
             AND unconfirmed_since IS NULL"
        )
        .await,
        "judged again by its route step, as a failure someone vouched for"
    );
    f.signal(d1, NotificationReason::Opened).await;
    assert!(waits(&f, d1).await);
    hold_passes(&f).await;
    assert_eq!(rows(&f, d1).await[2..], [sent("below_rule", ops)]);
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_member_that_waited_is_the_groups_outage_in_the_metrics() {
    let Some(f) = Fixture::new("grp_metrics").await else {
        return;
    };
    let (ops, _) = delivering(&f, "ops", &[]).await;
    let group = Ruled::new("DNS", &[ops], EVERY).create(&f).await;
    let ns1 = f.monitor("ns1", "DNS", None).await;
    let ns2 = f.monitor("ns2", "DNS", None).await;
    let total = || async { f.ops.metrics(f.org, 7).await.unwrap().total };

    let d1 = fails(&f, ns1).await;
    assert_eq!(total().await, 0, "below the rule nothing is down");
    let d2 = fails(&f, ns2).await;
    assert!(f.open_group_incident(group).await.is_some());
    assert_eq!(total().await, 1);
    recovers(&f, d2).await;
    assert!(waits(&f, d1).await);
    recovers(&f, d1).await;
    assert_eq!(total().await, 1);
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_count_pages_at_that_many_and_tells_of_the_next_in_a_digest() {
    let Some(f) = Fixture::new("grp_count").await else {
        return;
    };
    let (ops, sink) = delivering(&f, "ops", &[]).await;
    let group = Ruled::new("API", &[ops], at_least(2)).create(&f).await;
    let mut api = Vec::new();
    for name in ["a", "b", "c", "d"] {
        api.push(f.monitor(name, "API", None).await);
    }

    let da = fails(&f, api[0]).await;
    assert!(waits(&f, da).await);
    hold_passes(&f).await;
    assert_eq!(
        sink.last()["note"],
        "API holds: 1 of 4 failing, alerts at 2."
    );
    let db = fails(&f, api[1]).await;
    let incident = f.open_group_incident(group).await.expect("two failing");
    assert_eq!(sink.last()["note"], "Down: a and b");
    assert!(rows(&f, db).await.is_empty());

    let dc = fails(&f, api[2]).await;
    assert!(rows(&f, dc).await.is_empty());
    f.wait_out_the_minute(incident).await;
    f.engine.sweep_once().await;
    let digests = f.digests(incident).await;
    assert_eq!(digests.len(), 1);
    assert_eq!(
        f.ops.notice_members(f.org, digests[0].0).await.unwrap(),
        ["c"]
    );

    assert_eq!(recovers(&f, dc).await, None);
    assert_eq!(recovers(&f, db).await, Some(incident));
    assert_eq!(sink.last()["reason"], "resolved");
    assert_eq!(sink.last()["note"], "Still down: a");
    assert!(waits(&f, da).await);
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn members_failing_before_either_is_routed_page_once_for_both() {
    let Some(f) = Fixture::new("grp_together").await else {
        return;
    };
    let (ops, sink) = delivering(&f, "ops", &[]).await;
    let group = Ruled::new("DNS", &[ops], EVERY).create(&f).await;
    let ns1 = f.monitor("ns1", "DNS", None).await;
    let ns2 = f.monitor("ns2", "DNS", None).await;
    let d1 = f.down(ns1).await;
    let d2 = f.down(ns2).await;
    f.signal(d1, NotificationReason::Opened).await;
    f.signal(d2, NotificationReason::Opened).await;

    let incident = f.open_group_incident(group).await.expect("both failed");
    assert_eq!(rows(&f, incident).await, [sent("opened", ops)]);
    assert_eq!(sink.last()["note"], "Down: ns1 and ns2");
    assert!(
        rows(&f, d1).await.is_empty(),
        "between them they meet the rule: the page, and no notice before it"
    );
    assert!(
        f.column::<bool>(d1, "below_rule_owed_at IS NULL").await,
        "nor one owed for later"
    );
    assert!(rows(&f, d2).await.is_empty());
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn members_failing_a_check_apart_page_once_with_no_notice_before() {
    let Some(f) = Fixture::new("grp_apart").await else {
        return;
    };
    let (ops, sink) = delivering(&f, "ops", &[]).await;
    let group = Ruled::new("DNS", &[ops], EVERY).create(&f).await;
    let ns1 = f.monitor("ns1", "DNS", None).await;
    let ns2 = f.monitor("ns2", "DNS", None).await;
    let d1 = fails(&f, ns1).await;
    assert!(waits(&f, d1).await);
    assert!(owed_for(&f, d1, 20.0).await.is_empty());

    fails(&f, ns2).await;
    let incident = f.open_group_incident(group).await.expect("both failed");
    assert_eq!(rows(&f, incident).await, [sent("opened", ops)]);
    assert_eq!(sink.reasons(), ["opened"]);
    hold_passes(&f).await;
    assert!(
        rows(&f, d1).await.is_empty(),
        "the group alerted inside the hold, so the notice is dropped"
    );
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_member_back_inside_the_hold_tells_nobody() {
    let Some(f) = Fixture::new("grp_blip").await else {
        return;
    };
    let (ops, sink) = delivering(&f, "ops", &[]).await;
    Ruled::new("DNS", &[ops], EVERY).create(&f).await;
    let ns1 = f.monitor("ns1", "DNS", None).await;
    let ns2 = f.monitor("ns2", "DNS", None).await;
    f.monitor("ns3", "DNS", None).await;
    let recovering = "UPDATE incidents SET recovering_since = now() WHERE id = $1";
    let d1 = fails(&f, ns1).await;
    sql(&f, recovering, d1).await;
    hold_passes(&f).await;
    assert!(
        rows(&f, d1).await.is_empty(),
        "up again, holding its recovery period"
    );
    assert_eq!(recovers(&f, d1).await, None);
    hold_passes(&f).await;
    assert!(rows(&f, d1).await.is_empty());
    assert!(sink.reasons().is_empty(), "no notice, so no all-clear");

    let d2 = fails(&f, ns2).await;
    sql(&f, recovering, d2).await;
    hold_passes(&f).await;
    assert!(rows(&f, d2).await.is_empty());
    sql(
        &f,
        "UPDATE incidents SET recovering_since = NULL WHERE id = $1",
        d2,
    )
    .await;
    hold_passes(&f).await;
    assert_eq!(
        rows(&f, d2).await,
        [sent("below_rule", ops)],
        "down again before its recovery held"
    );
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_notice_waits_while_its_member_is_paused_and_until_a_check_fails_again() {
    let Some(f) = Fixture::new("grp_pausednotice").await else {
        return;
    };
    let (ops, _) = delivering(&f, "ops", &[]).await;
    Ruled::new("DNS", &[ops], EVERY).create(&f).await;
    let ns1 = f.monitor("ns1", "DNS", None).await;
    f.monitor("ns2", "DNS", None).await;
    let d1 = fails(&f, ns1).await;
    let members = [ns1];
    f.targets
        .set_enabled(f.org, &members, false, None)
        .await
        .unwrap();
    hold_passes(&f).await;
    assert!(rows(&f, d1).await.is_empty(), "paused, so in no count");

    f.targets
        .set_enabled(f.org, &members, true, None)
        .await
        .unwrap();
    hold_passes(&f).await;
    assert!(
        rows(&f, d1).await.is_empty(),
        "back, and no check has failed since"
    );

    f.fails_again(d1).await;
    sql(
        &f,
        "UPDATE incidents SET below_rule_owed_at = below_rule_owed_at - interval '50 seconds' \
         WHERE id = $1",
        d1,
    )
    .await;
    f.engine.sweep_once().await;
    assert!(waits(&f, d1).await);
    assert_eq!(
        rows(&f, d1).await,
        [sent("below_rule", ops)],
        "one held back is tried again a scan and a tick later, not a whole hold"
    );
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_notice_waits_only_its_hold_when_the_failures_owed_cannot_meet_the_rule() {
    let Some(f) = Fixture::new("grp_noticenow").await else {
        return;
    };
    let (ops, _) = delivering(&f, "ops", &[]).await;
    Ruled::new("DNS", &[ops], EVERY).create(&f).await;
    let ns1 = f.monitor("ns1", "DNS", None).await;
    let ns2 = f.monitor("ns2", "DNS", None).await;
    f.monitor("ns3", "DNS", None).await;
    let d1 = f.down(ns1).await;
    f.down(ns2).await;
    f.signal(d1, NotificationReason::Opened).await;
    assert!(rows(&f, d1).await.is_empty());
    hold_passes(&f).await;
    assert_eq!(
        rows(&f, d1).await,
        [sent("below_rule", ops)],
        "ns3 still holds the group up"
    );
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_notice_held_for_a_failure_about_to_meet_the_rule_goes_out_if_it_does_not() {
    let Some(f) = Fixture::new("grp_heldnotice").await else {
        return;
    };
    let (ops, _) = delivering(&f, "ops", &[]).await;
    let group = Ruled::new("DNS", &[ops], EVERY).create(&f).await;
    let ns1 = f.monitor("ns1", "DNS", None).await;
    let ns2 = f.monitor("ns2", "DNS", None).await;
    let d1 = f.down(ns1).await;
    let d2 = f.down(ns2).await;
    f.signal(d1, NotificationReason::Opened).await;
    assert!(waits(&f, d1).await);
    hold_passes(&f).await;
    assert!(
        rows(&f, d1).await.is_empty(),
        "the other is about to be judged"
    );

    assert_eq!(recovers(&f, d2).await, None);
    let overdue = "UPDATE incidents SET below_rule_owed_at = now() - interval '1 hour' \
                   WHERE id = $1 AND below_rule_owed_at IS NOT NULL";
    sql(&f, overdue, d1).await;
    f.engine.sweep_once().await;
    assert_eq!(rows(&f, d1).await, [sent("below_rule", ops)]);
    assert_eq!(f.open_group_incident(group).await, None);
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_member_moved_out_counts_for_its_old_group_until_it_recovers() {
    let Some(f) = Fixture::new("grp_moved").await else {
        return;
    };
    let (ops, _) = delivering(&f, "ops", &[]).await;
    let group = Ruled::new("DNS", &[ops], at_least(2)).create(&f).await;
    let ns1 = f.monitor("ns1", "DNS", None).await;
    let ns2 = f.monitor("ns2", "DNS", None).await;
    f.monitor("ns3", "DNS", None).await;
    let d1 = fails(&f, ns1).await;
    sql(&f, "UPDATE targets SET group_id = NULL WHERE id = $1", ns1).await;
    f.engine.sweep_once().await;
    assert!(waits(&f, d1).await);

    let d2 = fails(&f, ns2).await;
    let incident = f.open_group_incident(group).await.expect("two failing");
    for member in [d1, d2] {
        assert_eq!(
            f.column::<Option<Uuid>>(member, "group_incident_id").await,
            Some(incident)
        );
    }
    assert_eq!(recovers(&f, d1).await, Some(incident));
    assert!(waits(&f, d2).await);
    f.done().await;
}

async fn hold_alerts(f: &Fixture, monitor: Uuid) -> Uuid {
    let window: Uuid = sqlx::query_scalar(
        "INSERT INTO maintenance_windows (org_id, title, starts_at, ends_at, suppress_alerts) \
         VALUES ($1, 'patching', now() - interval '1 minute', now() + interval '1 hour', true) \
         RETURNING id",
    )
    .bind(f.org.0)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO maintenance_window_components (org_id, maintenance_id, target_id) \
         VALUES ($1, $2, $3)",
    )
    .bind(f.org.0)
    .bind(window)
    .bind(monitor)
    .execute(&f.pool)
    .await
    .unwrap();
    window
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_member_paused_or_held_after_it_failed_leaves_the_count_until_a_check_fails_again() {
    let Some(f) = Fixture::new("grp_heldout").await else {
        return;
    };
    let (ops, _) = delivering(&f, "ops", &[]).await;
    let group = Ruled::new("DNS", &[ops], GroupRule::default())
        .create(&f)
        .await;
    let ns1 = f.monitor("ns1", "DNS", None).await;
    let ns2 = f.monitor("ns2", "DNS", None).await;
    let failing = || async {
        let usage = f.groups.usage(f.org, &[group]).await.unwrap();
        usage[&group].members.counts.failing
    };

    let d1 = fails(&f, ns1).await;
    let first = f.open_group_incident(group).await.expect("any member");
    assert_eq!(rows(&f, first).await, [sent("opened", ops)]);
    assert_eq!(failing().await, 1);

    let members = [ns1];
    let enabled = |on: bool| f.targets.set_enabled(f.org, &members, on, None);
    enabled(false).await.unwrap();
    assert_eq!(failing().await, 0, "the lists follow the judge");
    f.engine.sweep_once().await;
    assert_eq!(f.open_group_incident(group).await, None);
    assert_eq!(
        rows(&f, first).await,
        [sent("opened", ops), sent("resolved", ops)]
    );
    assert!(waits(&f, d1).await, "its own incident stays open");
    f.engine.sweep_once().await;
    assert_eq!(f.open_group_incident(group).await, None);

    enabled(true).await.unwrap();
    f.engine.sweep_once().await;
    assert_eq!(
        (f.open_group_incident(group).await, failing().await),
        (None, 0),
        "back, with no check yet to say it is still failing"
    );
    f.fails_again(d1).await;
    assert_eq!(failing().await, 1);
    f.engine.sweep_once().await;
    let second = f
        .open_group_incident(group)
        .await
        .expect("a check showed it still down");
    assert_ne!(second, first);
    assert_eq!(rows(&f, second).await, [sent("opened", ops)]);

    let d2 = fails(&f, ns2).await;
    let window = hold_alerts(&f, ns1).await;
    f.engine.sweep_once().await;
    assert_eq!(
        f.open_group_incident(group).await,
        Some(second),
        "the other member still counts"
    );
    assert_eq!(failing().await, 1);
    assert_eq!(recovers(&f, d2).await, Some(second));
    assert_eq!(
        f.open_group_incident(group).await,
        None,
        "the member in the window does not keep it open"
    );
    assert!(waits(&f, d1).await);

    sql(&f, "DELETE FROM maintenance_windows WHERE id = $1", window).await;
    f.engine.sweep_once().await;
    let third = f
        .open_group_incident(group)
        .await
        .expect("the window ended on a member still down");
    assert_eq!(rows(&f, third).await, [sent("opened", ops)]);
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_member_fixed_while_it_was_paused_pages_nobody_when_it_comes_back() {
    let Some(f) = Fixture::new("grp_fixed").await else {
        return;
    };
    let (ops, _) = delivering(&f, "ops", &[]).await;
    let group = Ruled::new("DNS", &[ops], GroupRule::default())
        .create(&f)
        .await;
    let ns1 = f.monitor("ns1", "DNS", None).await;
    f.monitor("ns2", "DNS", None).await;
    let d1 = fails(&f, ns1).await;
    let first = f.open_group_incident(group).await.expect("any member");

    let members = [ns1];
    let enabled = |on: bool| f.targets.set_enabled(f.org, &members, on, None);
    enabled(false).await.unwrap();
    f.engine.sweep_once().await;
    enabled(true).await.unwrap();
    f.writer
        .confirm(f.org, d1, Utc::now() - chrono::Duration::hours(1))
        .await
        .unwrap();
    for _ in 0..2 {
        f.engine.sweep_once().await;
        assert_eq!(
            f.open_group_incident(group).await,
            None,
            "a confirmation decided on an earlier return changes nothing"
        );
    }
    assert_eq!(recovers(&f, d1).await, None);
    f.engine.sweep_once().await;
    assert_eq!(f.open_group_incident(group).await, None);
    assert_eq!(
        rows(&f, first).await,
        [sent("opened", ops), sent("resolved", ops)],
        "one page and one closing notice in all"
    );
    let groups: i64 =
        sqlx::query_scalar("SELECT count(*) FROM incidents WHERE org_id = $1 AND origin = 'group'")
            .bind(f.org.0)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(groups, 1);
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_route_step_owed_across_a_pause_waits_for_a_check() {
    let Some(f) = Fixture::new("grp_owedback").await else {
        return;
    };
    let (ops, _) = delivering(&f, "ops", &[]).await;
    let group = Ruled::new("DNS", &[ops], EVERY).create(&f).await;
    let ns1 = f.monitor("ns1", "DNS", None).await;
    let ns2 = f.monitor("ns2", "DNS", None).await;
    let d2 = fails(&f, ns2).await;
    assert!(waits(&f, d2).await);

    let d1 = f.down(ns1).await;
    let members = [ns1];
    for on in [false, true] {
        f.targets
            .set_enabled(f.org, &members, on, None)
            .await
            .unwrap();
    }
    let still_owed = "page_owed_at < now() - interval '30 minutes' \
                      AND group_waiting_since IS NULL AND group_incident_id IS NULL";
    f.lose_signal(d1).await;
    f.signal(d1, NotificationReason::Opened).await;
    assert!(
        f.column::<bool>(d1, still_owed).await,
        "not judged on a failure nothing has shown since it came back"
    );
    f.engine.sweep_once().await;
    assert!(
        f.column::<bool>(d1, still_owed).await,
        "and the sweep leaves it where it is"
    );
    assert!(rows(&f, d1).await.is_empty());
    let incident = f
        .open_group_incident(group)
        .await
        .expect("every member that counts is down, and it is not waited for");
    assert_eq!(rows(&f, incident).await, [sent("opened", ops)]);

    f.fails_again(d1).await;
    f.lose_signal(d1).await;
    f.engine.sweep_once().await;
    assert_eq!(
        f.column::<Option<Uuid>>(d1, "group_incident_id").await,
        Some(incident),
        "shown failing again, it joins"
    );
    assert_eq!(rows(&f, incident).await[..1], [sent("opened", ops)]);
    f.done().await;
}

/// Whether the incident's hold is due to be let go: a window's, then the
/// damper's, which is the same marker under another name.
async fn let_go(f: &Fixture, incident: Uuid) -> [bool; 2] {
    let held_as = |transport: &'static str| async move {
        sqlx::query(
            "UPDATE incident_notifications SET transport = $2 \
             WHERE incident_id = $1 AND channel_id IS NULL",
        )
        .bind(incident)
        .bind(transport)
        .execute(&f.pool)
        .await
        .unwrap();
    };
    let window = f.ops.due_for_maintenance_release(10).await.unwrap();
    held_as("damped").await;
    let later = Utc::now() + chrono::Duration::minutes(1);
    let damper = f
        .ops
        .due_for_flap_release(later, chrono::Duration::zero(), 10)
        .await
        .unwrap();
    held_as("maintenance").await;
    [window, damper].map(|due| due.iter().any(|d| d.id == incident))
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_hold_ending_on_a_member_just_back_waits_for_a_check() {
    let Some(f) = Fixture::new("grp_heldback").await else {
        return;
    };
    let (ops, _) = delivering(&f, "ops", &[]).await;
    let group = Ruled::new("DNS", &[ops], EVERY).create(&f).await;
    let ns1 = f.monitor("ns1", "DNS", None).await;
    f.monitor("ns2", "DNS", None).await;
    let window = hold_alerts(&f, ns1).await;
    let d1 = fails(&f, ns1).await;
    let members = [ns1];
    for on in [false, true] {
        f.targets
            .set_enabled(f.org, &members, on, None)
            .await
            .unwrap();
    }
    sql(&f, "DELETE FROM maintenance_windows WHERE id = $1", window).await;

    assert_eq!(
        let_go(&f, d1).await,
        [false, false],
        "nothing has shown it failing since it came back"
    );
    f.engine.sweep_once().await;
    assert!(!waits(&f, d1).await);
    assert!(rows(&f, d1).await.is_empty());

    f.fails_again(d1).await;
    assert_eq!(let_go(&f, d1).await, [true, true]);
    f.engine.sweep_once().await;
    assert!(waits(&f, d1).await);
    hold_passes(&f).await;
    assert_eq!(rows(&f, d1).await, [sent("below_rule", ops)]);
    assert_eq!(f.open_group_incident(group).await, None);
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_failure_about_to_be_counted_keeps_the_incident_open() {
    let cases = [
        (
            "grp_owedmoved",
            "UPDATE targets SET group_id = NULL WHERE id = $1",
        ),
        (
            "grp_owedsilent",
            "INSERT INTO monitor_silence_state (org_id, target_id, silent_since) \
             SELECT org_id, id, now() - interval '10 minutes' FROM targets WHERE id = $1",
        ),
    ];
    for (prefix, lost_to_the_group) in cases {
        let Some(f) = Fixture::new(prefix).await else {
            return;
        };
        let (ops, _) = delivering(&f, "ops", &[]).await;
        let group = Ruled::new("DNS", &[ops], at_least(2)).create(&f).await;
        let ns1 = f.monitor("ns1", "DNS", None).await;
        let ns2 = f.monitor("ns2", "DNS", None).await;
        let ns3 = f.monitor("ns3", "DNS", None).await;
        fails(&f, ns1).await;
        let d2 = fails(&f, ns2).await;
        let incident = f.open_group_incident(group).await.expect("two failing");

        let d3 = f.down(ns3).await;
        sql(&f, lost_to_the_group, ns3).await;
        assert_eq!(
            recovers(&f, d2).await,
            None,
            "{prefix}: the third is failing and about to join"
        );
        f.engine.sweep_once().await;
        assert_eq!(f.open_group_incident(group).await, Some(incident));
        f.signal(d3, NotificationReason::Opened).await;
        assert_eq!(
            f.column::<Option<Uuid>>(d3, "group_incident_id").await,
            Some(incident),
            "{prefix}"
        );
        assert_eq!(opened_pages(&f, incident).await, 1, "{prefix}");
        f.done().await;
    }
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_group_whose_only_member_just_came_back_holds_its_pages() {
    let Some(f) = Fixture::new("grp_justback").await else {
        return;
    };
    let (ops, _) = delivering(&f, "ops", &[]).await;
    let group = Ruled::new("DNS", &[ops], GroupRule::default())
        .create(&f)
        .await;
    let ns1 = f.monitor("ns1", "DNS", None).await;
    let d1 = fails(&f, ns1).await;
    let incident = f.open_group_incident(group).await.expect("any member");
    let watched = || async { f.ops.group_watched(f.org, incident).await.unwrap() };
    assert!(watched().await);

    let members = [ns1];
    for on in [false, true] {
        f.targets
            .set_enabled(f.org, &members, on, None)
            .await
            .unwrap();
    }
    assert!(
        !watched().await,
        "nothing has shown it failing since it came back"
    );
    f.fails_again(d1).await;
    assert!(watched().await);
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_member_whose_monitoring_stopped_while_failing_still_counts() {
    let Some(f) = Fixture::new("grp_silent").await else {
        return;
    };
    let (ops, _) = delivering(&f, "ops", &[]).await;
    let group = Ruled::new("DNS", &[ops], GroupRule::default())
        .create(&f)
        .await;
    let ns1 = f.monitor("ns1", "DNS", None).await;
    let ns2 = f.monitor("ns2", "DNS", None).await;
    for monitor in [ns1, ns2] {
        sqlx::query(
            "INSERT INTO monitor_silence_state (org_id, target_id, silent_since) \
             VALUES ($1, $2, now() - interval '10 minutes')",
        )
        .bind(f.org.0)
        .bind(monitor)
        .execute(&f.pool)
        .await
        .unwrap();
    }
    fails(&f, ns1).await;
    let incident = f
        .open_group_incident(group)
        .await
        .expect("losing sight of a monitor is no hold");
    assert_eq!(rows(&f, incident).await, [sent("opened", ops)]);
    f.engine.sweep_once().await;
    assert_eq!(f.open_group_incident(group).await, Some(incident));
    let usage = f.groups.usage(f.org, &[group]).await.unwrap();
    assert_eq!(usage[&group].members.counts.failing, 1);
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn the_count_gap_names_who_the_judge_leaves_out_and_who_it_keeps() {
    let Some(f) = Fixture::new("grp_gap").await else {
        return;
    };
    let (ops, _) = delivering(&f, "ops", &[]).await;
    let group = Ruled::new("DNS", &[ops], at_least(3)).create(&f).await;
    let ns1 = f.monitor("ns1", "DNS", None).await;
    let ns2 = f.monitor("ns2", "DNS", None).await;
    let late = f.monitor("late", "Web", None).await;
    let gap = || async { count_gap(&f.pool, f.org, group).await.unwrap() };
    assert_eq!(gap().await, CountGap::default());

    let d1 = fails(&f, ns1).await;
    assert!(waits(&f, d1).await);
    assert_eq!(
        gap().await,
        CountGap::default(),
        "a waiting member is counted"
    );

    f.down(ns2).await;
    assert_eq!(
        gap().await,
        CountGap::default(),
        "a failure owed its route step is about to be counted"
    );
    sql(&f, "UPDATE targets SET enabled = false WHERE id = $1", ns2).await;
    assert_eq!(
        gap().await,
        CountGap::default(),
        "paused, it is in neither count"
    );
    sql(&f, "UPDATE targets SET enabled = true WHERE id = $1", ns2).await;

    sql(&f, "UPDATE targets SET group_id = NULL WHERE id = $1", ns1).await;
    assert_eq!(
        gap().await,
        CountGap {
            left_out: 0,
            former: 1
        }
    );
    sql(&f, "UPDATE targets SET enabled = false WHERE id = $1", ns1).await;
    assert_eq!(
        gap().await,
        CountGap::default(),
        "paused, a former member is counted no longer"
    );
    sql(&f, "UPDATE targets SET enabled = true WHERE id = $1", ns1).await;

    fails(&f, late).await;
    sqlx::query("UPDATE targets SET group_id = $2 WHERE id = $1")
        .bind(late)
        .bind(group)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        gap().await,
        CountGap {
            left_out: 1,
            former: 1
        },
        "one failing either way, and not the same monitor"
    );
    sql(&f, "UPDATE targets SET enabled = false WHERE id = $1", late).await;
    assert_eq!(
        gap().await,
        CountGap {
            left_out: 0,
            former: 1
        },
        "paused, it is failing for neither count"
    );
    sql(&f, "UPDATE targets SET enabled = true WHERE id = $1", late).await;
    let unconfirmed = "UPDATE incidents SET unconfirmed_since = $2 WHERE target_id = $1";
    for (since, left_out) in [(Some(Utc::now()), 0), (None, 1)] {
        sqlx::query(unconfirmed)
            .bind(late)
            .bind(since)
            .execute(&f.pool)
            .await
            .unwrap();
        assert_eq!(
            gap().await,
            CountGap {
                left_out,
                former: 1
            },
            "back with no check since, it fails for neither count: {since:?}"
        );
    }

    recovers(&f, d1).await;
    assert_eq!(
        gap().await,
        CountGap {
            left_out: 1,
            former: 0
        }
    );

    let api = Ruled::new("API", &[ops], GroupRule::default())
        .create(&f)
        .await;
    let a1 = f.monitor("a1", "API", None).await;
    fails(&f, a1).await;
    assert!(f.open_group_incident(api).await.is_some());
    assert_eq!(
        count_gap(&f.pool, f.org, api).await.unwrap(),
        CountGap::default(),
        "a member attached to the group's incident is counted"
    );
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_group_switched_off_still_judges_the_members_it_took() {
    let Some(f) = Fixture::new("grp_off").await else {
        return;
    };
    let (ops, _) = delivering(&f, "ops", &[]).await;
    let (own, _) = delivering(&f, "own", &[]).await;
    let group = Ruled::new("DNS", &[ops], EVERY).create(&f).await;
    let ns1 = f.monitor("ns1", "DNS", Some(own)).await;
    let ns2 = f.monitor("ns2", "DNS", Some(own)).await;
    let ns3 = f.monitor("ns3", "DNS", Some(own)).await;
    let d1 = fails(&f, ns1).await;
    let d2 = fails(&f, ns2).await;
    let off = MonitorGroupUpdate {
        alert_as_one: Some(false),
        ..Default::default()
    };
    f.groups
        .update(f.org, group, off, WriteSource::Ui, None)
        .await
        .unwrap();
    f.engine.sweep_once().await;
    assert!(waits(&f, d1).await);
    assert!(waits(&f, d2).await);

    let d3 = fails(&f, ns3).await;
    assert_eq!(rows(&f, d3).await, [sent("opened", own)]);
    assert_eq!(f.column::<Option<Uuid>>(d3, "routed_group_id").await, None);
    f.engine.sweep_once().await;
    let incident = f
        .open_group_incident(group)
        .await
        .expect("no member is left to hold the group up");
    assert_eq!(rows(&f, incident).await, [sent("opened", ops)]);
    assert_eq!(
        f.ops
            .notice_members(f.org, f.first_page(incident).await)
            .await
            .unwrap(),
        ["ns1", "ns2"]
    );
    f.done().await;
}

async fn opened_pages(f: &Fixture, incident: Uuid) -> usize {
    rows(f, incident)
        .await
        .iter()
        .filter(|(reason, ..)| reason == "opened")
        .count()
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_route_step_racing_the_sweep_pages_once() {
    let Some(f) = Fixture::new("grp_race_sweep").await else {
        return;
    };
    let (ops, _) = delivering(&f, "ops", &[]).await;
    let group = Ruled::new("DNS", &[ops], EVERY).create(&f).await;
    let ns1 = f.monitor("ns1", "DNS", None).await;
    let ns2 = f.monitor("ns2", "DNS", None).await;
    let d1 = fails(&f, ns1).await;
    let d2 = f.down(ns2).await;
    tokio::join!(
        f.signal(d2, NotificationReason::Opened),
        f.engine.sweep_once()
    );
    let incident = f.open_group_incident(group).await.expect("both failed");
    assert_eq!(opened_pages(&f, incident).await, 1);
    for member in [d1, d2] {
        assert_eq!(
            f.column::<Option<Uuid>>(member, "group_incident_id").await,
            Some(incident)
        );
    }
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_recovery_racing_the_member_that_would_cross_the_rule_leaves_no_incident_open() {
    let Some(f) = Fixture::new("grp_race_close").await else {
        return;
    };
    let (ops, _) = delivering(&f, "ops", &[]).await;
    let group = Ruled::new("DNS", &[ops], EVERY).create(&f).await;
    let ns1 = f.monitor("ns1", "DNS", None).await;
    let ns2 = f.monitor("ns2", "DNS", None).await;
    let d1 = fails(&f, ns1).await;
    let d2 = f.down(ns2).await;
    let (closed, ()) = tokio::join!(
        f.writer.close(f.org, d1, Utc::now()),
        f.signal(d2, NotificationReason::Opened)
    );
    let closed = closed.unwrap().expect("it was open");
    f.signal(d1, NotificationReason::Resolved).await;
    if let Some(incident) = closed.group_incident {
        f.signal(incident, NotificationReason::Resolved).await;
        let told = rows(&f, incident).await;
        assert!(
            told.is_empty() || told == [sent("opened", ops), sent("resolved", ops)],
            "one that closed before its page is never spoken of: {told:?}"
        );
    }
    assert_eq!(f.open_group_incident(group).await, None);
    assert!(waits(&f, d2).await);
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_monitor_deleted_as_another_member_fails_leaves_one_page() {
    let Some(f) = Fixture::new("grp_race_delete").await else {
        return;
    };
    let (ops, _) = delivering(&f, "ops", &[]).await;
    let group = Ruled::new("DNS", &[ops], EVERY).create(&f).await;
    let ns1 = f.monitor("ns1", "DNS", None).await;
    let ns2 = f.monitor("ns2", "DNS", None).await;
    fails(&f, ns1).await;
    let d2 = f.down(ns2).await;
    let (deleted, ()) = tokio::join!(
        f.targets.delete(f.org, ns1, None),
        f.signal(d2, NotificationReason::Opened)
    );
    deleted.unwrap();
    f.engine.sweep_once().await;
    let incident = f
        .open_group_incident(group)
        .await
        .expect("its only member is down");
    assert_eq!(opened_pages(&f, incident).await, 1);
    assert_eq!(
        f.column::<Option<Uuid>>(d2, "group_incident_id").await,
        Some(incident)
    );
    f.done().await;
}
