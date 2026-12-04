//! Live-PG coverage for a group's rule: when its incident opens and closes,
//! who waits below it, and what a sweep judges with no incident to tell it.

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

use uptimepage::domain::{DownRule, GroupRule, NotificationReason, RuleEffect};
use uptimepage::public_status::{IncidentStore, PgIncidentStore};
use uptimepage::storage::TargetStore;
use uptimepage::storage::group_incidents::{
    Attach, GroupChange, attach_member, due_group_judgements, judge_group, standing,
};

use crate::common;
use crate::monitor_groups_pg_test::Fixture;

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

#[derive(sqlx::FromRow, Debug)]
struct Row {
    started_at: DateTime<Utc>,
    ended_at: Option<DateTime<Utc>>,
    status_at_start: String,
    group_incident_id: Option<Uuid>,
    group_member_seq: Option<i32>,
    group_waiting_since: Option<DateTime<Utc>>,
    below_rule_owed_at: Option<DateTime<Utc>>,
    page_owed_at: Option<DateTime<Utc>>,
    closing_notice_at: Option<DateTime<Utc>>,
    closed_by_monitor_delete: bool,
    member_seq: i32,
}

impl Row {
    fn waits(&self) -> bool {
        self.ended_at.is_none()
            && self.group_incident_id.is_none()
            && self.group_waiting_since.is_some()
            && self.page_owed_at.is_none()
    }
}

async fn row(pool: &PgPool, id: Uuid) -> Row {
    sqlx::query_as(
        "SELECT started_at, ended_at, status_at_start, group_incident_id, group_member_seq, \
                group_waiting_since, below_rule_owed_at, page_owed_at, closing_notice_at, \
                closed_by_monitor_delete, member_seq \
         FROM incidents WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn open_incident_of(pool: &PgPool, group: Uuid) -> Option<Uuid> {
    sqlx::query_scalar(
        "SELECT id FROM incidents WHERE group_id = $1 AND origin = 'group' AND ended_at IS NULL",
    )
    .bind(group)
    .fetch_optional(pool)
    .await
    .unwrap()
}

async fn events(pool: &PgPool, incident: Uuid, kind: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT COALESCE(message, '') FROM incident_events \
         WHERE incident_id = $1 AND kind = $2 ORDER BY occurred_at, id",
    )
    .bind(incident)
    .bind(kind)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn is_due(pool: &PgPool, group: Uuid) -> bool {
    due_group_judgements(pool, None, 1000)
        .await
        .unwrap()
        .iter()
        .any(|(_, g)| *g == group)
}

async fn sql(pool: &PgPool, statement: &str, id: Uuid) {
    sqlx::query(statement).bind(id).execute(pool).await.unwrap();
}

/// A waiting mark and a place in a group incident never sit on one row.
async fn assert_marks_exclusive(pool: &PgPool) {
    let both: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM incidents \
         WHERE group_waiting_since IS NOT NULL AND group_incident_id IS NOT NULL",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(both, 0, "a member both waits and is attached");
}

struct Group<'a> {
    f: &'a Fixture,
    id: Uuid,
}

impl<'a> Group<'a> {
    async fn new(f: &'a Fixture, name: &str, rule: GroupRule) -> Group<'a> {
        let id = f.alerting_group(name).await;
        assert!(
            common::set_rule(&f.pool, f.org, id, rule, true)
                .await
                .unwrap()
        );
        Group { f, id }
    }

    async fn rule(&self, rule: GroupRule) {
        assert!(
            common::set_rule(&self.f.pool, self.f.org, self.id, rule, true)
                .await
                .unwrap()
        );
    }

    async fn members<const N: usize>(&self, name: &str, names: [&str; N]) -> [Uuid; N] {
        let mut ids = [Uuid::nil(); N];
        for (id, member) in ids.iter_mut().zip(names) {
            *id = self.f.monitor(member, Some(name)).await.id;
        }
        ids
    }

    /// The member's incident as the writer opens it, not yet through its
    /// route step.
    async fn fails(&self, monitor: Uuid, ago_mins: i32) -> Uuid {
        self.f.routed_incident(monitor, self.id, ago_mins).await
    }

    async fn route(&self, incident: Uuid) -> Attach {
        attach_member(&self.f.pool, self.f.org, incident)
            .await
            .unwrap()
    }

    async fn down(&self, monitor: Uuid, ago_mins: i32) -> (Uuid, Attach) {
        let incident = self.fails(monitor, ago_mins).await;
        (incident, self.route(incident).await)
    }

    async fn recovers(&self, incident: Uuid) -> Option<Uuid> {
        PgIncidentStore::new(self.f.pool.clone())
            .close(self.f.org, incident, Utc::now())
            .await
            .unwrap()
            .expect("the member was open")
            .group_incident
    }

    async fn sweep(&self) -> GroupChange {
        judge_group(&self.f.pool, self.f.org, self.id)
            .await
            .unwrap()
            .expect("the group exists")
    }

    async fn open_incident(&self) -> Option<Uuid> {
        open_incident_of(&self.f.pool, self.id).await
    }
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn all_waits_for_every_member_and_one_incident_names_them_all() {
    let Some(f) = Fixture::new("rule_all").await else {
        return;
    };
    let g = Group::new(&f, "DNS", EVERY).await;
    let [ns1, ns2, ns3, ns4] = g.members("DNS", ["ns1", "ns2", "ns3", "ns4"]).await;

    let (d1, first) = g.down(ns1, 30).await;
    let (d2, _) = g.down(ns2, 20).await;
    let (d3, third) = g.down(ns3, 10).await;
    assert_eq!((first, third), (Attach::Waiting, Attach::Waiting));
    assert_eq!(g.open_incident().await, None);
    let waiting = row(&f.pool, d1).await;
    assert!(waiting.waits(), "{waiting:?}");
    assert!(waiting.below_rule_owed_at.is_some());
    assert_eq!(
        events(&f.pool, d1, "group_waiting").await,
        ["1 of 4 failing, alerts at 4. Nobody was alerted."]
    );
    assert_eq!(
        events(&f.pool, d3, "group_waiting").await,
        ["3 of 4 failing, alerts at 4. Nobody was alerted."]
    );
    assert_eq!(g.route(d1).await, Attach::Settled);

    let (d4, fourth) = g.down(ns4, 0).await;
    let Attach::Joined {
        group_incident,
        seq: 4,
        opened: true,
    } = fourth
    else {
        panic!("the fourth member takes the group down: {fourth:?}");
    };
    let incident = row(&f.pool, group_incident).await;
    assert_eq!(incident.member_seq, 4);
    assert_eq!(incident.status_at_start, "down");
    assert!(incident.page_owed_at.is_some());
    assert_eq!(incident.started_at, row(&f.pool, d4).await.started_at);
    for (member, seq) in [(d1, 1), (d2, 2), (d3, 3), (d4, 4)] {
        let m = row(&f.pool, member).await;
        assert_eq!(m.group_incident_id, Some(group_incident));
        assert_eq!(m.group_member_seq, Some(seq));
        assert_eq!(
            (m.group_waiting_since, m.below_rule_owed_at, m.page_owed_at),
            (None, None, None)
        );
    }

    assert_eq!(g.recovers(d2).await, Some(group_incident));
    let closed = row(&f.pool, group_incident).await;
    assert!(closed.ended_at.is_some() && closed.closing_notice_at.is_some());
    assert!(!closed.closed_by_monitor_delete);
    for member in [d1, d3, d4] {
        let m = row(&f.pool, member).await;
        assert!(m.waits(), "{m:?}");
        assert_eq!((m.group_member_seq, m.below_rule_owed_at), (None, None));
    }
    assert_eq!(
        row(&f.pool, d2).await.group_incident_id,
        Some(group_incident)
    );
    assert_eq!(
        events(&f.pool, group_incident, "resolved").await,
        ["Closed below the group's rule. Still down: ns1, ns3 and ns4"]
    );
    assert_eq!(
        events(&f.pool, d1, "group_waiting").await.last().unwrap(),
        "The group is below its rule again: 3 of 4 failing, alerts at 4. \
         Still down, nobody is alerted."
    );

    let (again, second) = g.down(ns2, 0).await;
    let Attach::Joined {
        group_incident: second_incident,
        opened: true,
        ..
    } = second
    else {
        panic!("failing again takes the group down again: {second:?}");
    };
    assert_ne!(second_incident, group_incident);
    assert_eq!(row(&f.pool, second_incident).await.member_seq, 4);
    assert_eq!(
        row(&f.pool, again).await.group_incident_id,
        Some(second_incident)
    );
    assert_marks_exclusive(&f.pool).await;
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_count_pages_at_that_many_and_recovers_below_it() {
    let Some(f) = Fixture::new("rule_count").await else {
        return;
    };
    let g = Group::new(&f, "MX", at_least(2)).await;
    let [a, b, c, _d] = g.members("MX", ["a", "b", "c", "d"]).await;

    let (da, first) = g.down(a, 30).await;
    assert_eq!(first, Attach::Waiting);
    let (db, second) = g.down(b, 20).await;
    let Attach::Joined {
        group_incident,
        seq: 2,
        opened: true,
    } = second
    else {
        panic!("the second failure takes the group down: {second:?}");
    };
    assert_eq!(row(&f.pool, da).await.group_member_seq, Some(1));
    let (dc, third) = g.down(c, 10).await;
    assert_eq!(
        third,
        Attach::Joined {
            group_incident,
            seq: 3,
            opened: false
        }
    );

    assert_eq!(g.recovers(dc).await, None);
    assert_eq!(g.open_incident().await, Some(group_incident));
    assert_eq!(g.recovers(db).await, Some(group_incident));
    assert_eq!(g.open_incident().await, None);
    assert!(row(&f.pool, da).await.waits());
    assert_marks_exclusive(&f.pool).await;
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_count_above_the_group_pages_once_every_member_fails() {
    let Some(f) = Fixture::new("rule_cap").await else {
        return;
    };
    let g = Group::new(&f, "NS", at_least(5)).await;
    let [a, b] = g.members("NS", ["a", "b"]).await;

    assert_eq!(g.down(a, 5).await.1, Attach::Waiting);
    assert!(matches!(
        g.down(b, 0).await.1,
        Attach::Joined { opened: true, .. }
    ));
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn the_sweep_judges_what_no_incident_records() {
    let Some(f) = Fixture::new("rule_sweep").await else {
        return;
    };
    let g = Group::new(&f, "DNS", EVERY).await;
    let [ns1, ns2, ns3, ns4] = g.members("DNS", ["ns1", "ns2", "ns3", "ns4"]).await;
    assert!(!is_due(&f.pool, g.id).await);
    let mut down = Vec::new();
    for (monitor, ago) in [(ns1, 30), (ns2, 20), (ns3, 10)] {
        down.push(g.down(monitor, ago).await.0);
    }
    assert!(is_due(&f.pool, g.id).await);
    assert_eq!(g.sweep().await, GroupChange::None);

    sql(
        &f.pool,
        "UPDATE targets SET enabled = false WHERE id = $1",
        ns4,
    )
    .await;
    let GroupChange::Opened(first) = g.sweep().await else {
        panic!("pausing the last healthy member takes the group down");
    };
    let opened = row(&f.pool, first).await;
    assert_eq!(opened.member_seq, 3);
    assert!(opened.started_at > row(&f.pool, down[2]).await.started_at);
    assert!(opened.page_owed_at.is_some());
    assert!(is_due(&f.pool, g.id).await);

    sql(
        &f.pool,
        "UPDATE targets SET enabled = true WHERE id = $1",
        ns4,
    )
    .await;
    assert_eq!(g.sweep().await, GroupChange::Closed(first));
    let closed = row(&f.pool, first).await;
    assert!(closed.ended_at.is_some_and(|at| at >= closed.started_at));
    assert!(closed.closing_notice_at.is_some());
    for member in &down {
        assert!(row(&f.pool, *member).await.waits());
    }

    g.rule(GroupRule::default()).await;
    assert!(is_due(&f.pool, g.id).await);
    let GroupChange::Opened(second) = g.sweep().await else {
        panic!("a rule lowered while members wait takes the group down");
    };
    assert!(is_due(&f.pool, g.id).await, "its incident is open");
    assert_eq!(g.sweep().await, GroupChange::None);

    g.rule(at_least(4)).await;
    assert!(is_due(&f.pool, g.id).await);
    assert_eq!(g.sweep().await, GroupChange::Closed(second));
    assert_eq!(g.sweep().await, GroupChange::None);
    assert_marks_exclusive(&f.pool).await;
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_member_that_cannot_fail_neither_blocks_the_rule_nor_counts() {
    let Some(f) = Fixture::new("rule_held").await else {
        return;
    };
    let g = Group::new(&f, "DNS", EVERY).await;
    let [ns1, ns2, ns3] = g.members("DNS", ["ns1", "ns2", "ns3"]).await;
    g.down(ns1, 20).await;
    g.down(ns2, 10).await;
    assert_eq!(g.sweep().await, GroupChange::None);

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
    .bind(ns3)
    .execute(&f.pool)
    .await
    .unwrap();
    let GroupChange::Opened(in_window) = g.sweep().await else {
        panic!("a member in a window that holds alerts is not waited for");
    };
    sql(
        &f.pool,
        "DELETE FROM maintenance_windows WHERE id = $1",
        window,
    )
    .await;
    assert_eq!(g.sweep().await, GroupChange::Closed(in_window));

    sqlx::query(
        "INSERT INTO monitor_silence_state (target_id, org_id, silent_since) VALUES ($1, $2, now())",
    )
    .bind(ns3)
    .bind(f.org.0)
    .execute(&f.pool)
    .await
    .unwrap();
    let GroupChange::Opened(silent) = g.sweep().await else {
        panic!("a member nobody probes is not waited for");
    };
    sql(
        &f.pool,
        "UPDATE monitor_silence_state SET resolved_at = now() WHERE target_id = $1",
        ns3,
    )
    .await;
    assert_eq!(g.sweep().await, GroupChange::Closed(silent));

    sql(
        &f.pool,
        "UPDATE targets SET plan_hold_at = now() WHERE id = $1",
        ns3,
    )
    .await;
    assert!(matches!(g.sweep().await, GroupChange::Opened(_)));
    assert_marks_exclusive(&f.pool).await;
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn members_failing_together_are_judged_together() {
    let Some(f) = Fixture::new("rule_pending").await else {
        return;
    };
    let g = Group::new(&f, "DNS", EVERY).await;
    let [ns1, ns2] = g.members("DNS", ["ns1", "ns2"]).await;
    let d1 = g.fails(ns1, 1).await;
    let d2 = g.fails(ns2, 0).await;

    assert_eq!(g.route(d1).await, Attach::Waiting);
    let second = g.route(d2).await;
    let Attach::Joined {
        group_incident,
        seq: 2,
        opened: true,
    } = second
    else {
        panic!("the second route step finds both failing: {second:?}");
    };
    assert_eq!(row(&f.pool, d1).await.group_member_seq, Some(1));
    assert_eq!(row(&f.pool, group_incident).await.member_seq, 2);
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn two_members_crossing_the_rule_at_once_open_one_incident() {
    let Some(f) = Fixture::new("rule_race").await else {
        return;
    };
    let g = Group::new(&f, "DNS", EVERY).await;
    let [ns1, ns2] = g.members("DNS", ["ns1", "ns2"]).await;
    for round in 0..5 {
        let d1 = g.fails(ns1, 1).await;
        let d2 = g.fails(ns2, 0).await;
        let (first, second) = tokio::join!(g.route(d1), g.route(d2));
        let opened = [first, second]
            .iter()
            .filter(|a| matches!(a, Attach::Joined { opened: true, .. }))
            .count();
        assert_eq!(opened, 1, "round {round}: {first:?} {second:?}");
        assert!(
            [first, second].contains(&Attach::Waiting),
            "round {round}: {first:?} {second:?}"
        );
        let open = g.open_incident().await.expect("both failed");
        assert_eq!(row(&f.pool, open).await.member_seq, 2);
        for member in [d1, d2] {
            assert_eq!(row(&f.pool, member).await.group_incident_id, Some(open));
        }
        g.recovers(d1).await;
        g.recovers(d2).await;
        assert_eq!(g.open_incident().await, None);
    }
    assert_marks_exclusive(&f.pool).await;
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_paused_member_with_a_page_owed_is_not_waited_for() {
    let Some(f) = Fixture::new("rule_paused").await else {
        return;
    };
    let g = Group::new(&f, "DNS", EVERY).await;
    let [ns1, ns2] = g.members("DNS", ["ns1", "ns2"]).await;
    let d1 = g.fails(ns1, 1).await;
    let d2 = g.fails(ns2, 0).await;
    sql(
        &f.pool,
        "UPDATE targets SET enabled = false WHERE id = $1",
        ns2,
    )
    .await;

    let first = g.route(d1).await;
    let Attach::Joined {
        group_incident,
        opened: true,
        ..
    } = first
    else {
        panic!("a paused member's owed page holds nobody back: {first:?}");
    };
    assert_eq!(
        g.route(d2).await,
        Attach::Joined {
            group_incident,
            seq: 2,
            opened: false
        }
    );
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_group_incident_is_down_once_enough_members_are() {
    let Some(f) = Fixture::new("rule_severity").await else {
        return;
    };
    let g = Group::new(&f, "API", at_least(2)).await;
    let [a, b, c] = g.members("API", ["a", "b", "c"]).await;
    const DEGRADED: &str = "UPDATE incidents SET status_at_start = 'degraded' WHERE id = $1";
    let raised = "raised to down: a member is confirmed down".to_string();

    let da = g.fails(a, 20).await;
    let db = g.fails(b, 10).await;
    sql(&f.pool, DEGRADED, da).await;
    sql(&f.pool, DEGRADED, db).await;
    g.route(da).await;
    let Attach::Joined { group_incident, .. } = g.route(db).await else {
        panic!("two degraded members take the group down");
    };
    assert_eq!(
        row(&f.pool, group_incident).await.status_at_start,
        "degraded"
    );

    g.down(c, 0).await;
    assert_eq!(
        row(&f.pool, group_incident).await.status_at_start,
        "degraded",
        "one member down is below a rule of two"
    );
    assert!(
        !events(&f.pool, group_incident, "note")
            .await
            .contains(&raised)
    );

    sql(
        &f.pool,
        "UPDATE incidents SET status_at_start = 'down' WHERE id = $1",
        da,
    )
    .await;
    assert_eq!(g.sweep().await, GroupChange::None);
    assert_eq!(row(&f.pool, group_incident).await.status_at_start, "down");
    assert_eq!(events(&f.pool, group_incident, "note").await, [raised]);
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_group_with_its_notice_off_owes_nothing_below_the_rule() {
    let Some(f) = Fixture::new("rule_quiet").await else {
        return;
    };
    let g = Group::new(&f, "DNS", EVERY).await;
    assert!(
        common::set_rule(&f.pool, f.org, g.id, EVERY, false)
            .await
            .unwrap()
    );
    let [ns1, _ns2] = g.members("DNS", ["ns1", "ns2"]).await;

    let (d1, attach) = g.down(ns1, 0).await;
    assert_eq!(attach, Attach::Waiting);
    let waiting = row(&f.pool, d1).await;
    assert!(waiting.waits());
    assert_eq!(waiting.below_rule_owed_at, None);
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_notice_that_never_got_out_is_retired_when_the_group_pages() {
    let Some(f) = Fixture::new("rule_retire").await else {
        return;
    };
    let g = Group::new(&f, "DNS", EVERY).await;
    let [ns1, ns2] = g.members("DNS", ["ns1", "ns2"]).await;
    let (d1, _) = g.down(ns1, 5).await;
    let notice = |status: &'static str| {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO incident_notifications \
                 (org_id, incident_id, transport, reason, status, attempt, episode, next_attempt_at) \
             VALUES ($1, $2, 'slack', $3, $4, 1, 0, now()) RETURNING id",
        )
        .bind(f.org.0)
        .bind(d1)
        .bind(NotificationReason::BelowRule.as_db_str())
        .bind(status)
        .fetch_one(&f.pool)
    };
    let failed = notice("failed").await.unwrap();
    let queued = notice("queued").await.unwrap();
    let sent = notice("sent").await.unwrap();

    assert!(matches!(
        g.down(ns2, 0).await.1,
        Attach::Joined { opened: true, .. }
    ));
    let status = |id: Uuid| {
        sqlx::query_as::<_, (String, Option<DateTime<Utc>>)>(
            "SELECT status, next_attempt_at FROM incident_notifications WHERE id = $1",
        )
        .bind(id)
        .fetch_one(&f.pool)
    };
    assert_eq!(status(failed).await.unwrap(), ("suppressed".into(), None));
    assert_eq!(status(queued).await.unwrap(), ("suppressed".into(), None));
    assert_eq!(status(sent).await.unwrap().0, "sent");
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_deleted_monitor_neither_fails_nor_holds_the_group_up() {
    let Some(f) = Fixture::new("rule_delete").await else {
        return;
    };
    let all = Group::new(&f, "DNS", EVERY).await;
    let [ns1, ns2] = all.members("DNS", ["ns1", "ns2"]).await;
    all.down(ns1, 5).await;
    let (d2, _) = all.down(ns2, 0).await;
    let open = all.open_incident().await.expect("both failed");
    assert!(f.targets.delete(f.org, ns1, None).await.unwrap());
    assert_eq!(
        all.open_incident().await,
        Some(open),
        "the member left is every member there is"
    );
    assert_eq!(row(&f.pool, d2).await.group_incident_id, Some(open));
    assert_eq!(events(&f.pool, open, "monitor_deleted").await, ["ns1"]);

    let two = Group::new(&f, "MX", at_least(2)).await;
    let [a, b, _c] = two.members("MX", ["a", "b", "c"]).await;
    two.down(a, 5).await;
    let (db, _) = two.down(b, 0).await;
    let open = two.open_incident().await.expect("two failed");
    assert!(f.targets.delete(f.org, a, None).await.unwrap());
    let closed = row(&f.pool, open).await;
    assert!(closed.ended_at.is_some() && closed.closing_notice_at.is_some());
    assert!(closed.closed_by_monitor_delete);
    assert!(row(&f.pool, db).await.waits());

    let waits = Group::new(&f, "API", EVERY).await;
    let [x, y, z] = waits.members("API", ["x", "y", "z"]).await;
    waits.down(x, 5).await;
    let (dy, _) = waits.down(y, 0).await;
    assert!(f.targets.delete(f.org, x, None).await.unwrap());
    assert_eq!(waits.open_incident().await, None);
    assert!(row(&f.pool, dy).await.waits());
    assert!(f.targets.delete(f.org, z, None).await.unwrap());
    assert!(is_due(&f.pool, waits.id).await);
    assert!(matches!(waits.sweep().await, GroupChange::Opened(_)));
    assert_marks_exclusive(&f.pool).await;
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_group_on_the_default_rule_is_swept_only_while_its_incident_is_open() {
    let Some(f) = Fixture::new("rule_default").await else {
        return;
    };
    let g = Group::new(&f, "DNS", GroupRule::default()).await;
    let [ns1, ns2] = g.members("DNS", ["ns1", "ns2"]).await;
    let (d1, first) = g.down(ns1, 5).await;
    let Attach::Joined {
        group_incident,
        seq: 1,
        opened: true,
    } = first
    else {
        panic!("any member takes a group on the default rule down: {first:?}");
    };
    let member = row(&f.pool, d1).await;
    assert_eq!(
        (member.group_waiting_since, member.below_rule_owed_at),
        (None, None)
    );
    assert!(events(&f.pool, d1, "group_waiting").await.is_empty());
    let (d2, _) = g.down(ns2, 0).await;
    assert!(
        is_due(&f.pool, g.id).await,
        "a pause or a window can take a member out of its count"
    );
    assert_eq!(g.sweep().await, GroupChange::None);

    assert_eq!(g.recovers(d1).await, None);
    assert_eq!(g.recovers(d2).await, Some(group_incident));
    assert!(events(&f.pool, group_incident, "resolved").await.is_empty());
    assert!(!is_due(&f.pool, g.id).await);
    f.done().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn only_a_return_to_the_default_rule_moves_its_date() {
    let Some(f) = Fixture::new("rule_since").await else {
        return;
    };
    let g = Group::new(&f, "DNS", GroupRule::default()).await;
    let since = || {
        sqlx::query_scalar::<_, Option<DateTime<Utc>>>(
            "SELECT default_rule_since FROM monitor_groups WHERE id = $1",
        )
        .bind(g.id)
        .fetch_one(&f.pool)
    };
    assert_eq!(since().await.unwrap(), None, "an unchanged save");
    g.rule(EVERY).await;
    assert_eq!(since().await.unwrap(), None);
    g.rule(GroupRule::default()).await;
    let returned = since().await.unwrap().expect("back on the default rule");
    g.rule(GroupRule::default()).await;
    assert!(
        common::set_rule(&f.pool, f.org, g.id, GroupRule::default(), false)
            .await
            .unwrap()
    );
    assert_eq!(since().await.unwrap(), Some(returned));
    assert!(
        !common::set_rule(&f.pool, f.org, Uuid::now_v7(), EVERY, true)
            .await
            .unwrap()
    );
    f.done().await;
}

async fn effect(f: &Fixture, group: Uuid, rule: GroupRule) -> RuleEffect {
    standing(&f.pool, f.org, group).await.unwrap().effect(rule)
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_rule_about_to_be_saved_says_what_it_does_to_the_incident() {
    let Some(f) = Fixture::new("rule_effect").await else {
        return;
    };
    let two = GroupRule {
        rule: DownRule::Count,
        count: 2,
    };
    let g = Group::new(&f, "DNS", two).await;
    let [ns1, ns2, _ns3] = g.members("DNS", ["ns1", "ns2", "ns3"]).await;
    assert_eq!(
        effect(&f, g.id, GroupRule::default()).await,
        RuleEffect::None
    );

    let (_, attach) = g.down(ns1, 0).await;
    assert_eq!(attach, Attach::Waiting);
    assert_eq!(effect(&f, g.id, two).await, RuleEffect::None);
    assert_eq!(effect(&f, g.id, EVERY).await, RuleEffect::None);
    assert_eq!(
        effect(&f, g.id, GroupRule::default()).await,
        RuleEffect::Opens { failing: 1 }
    );

    g.down(ns2, 0).await;
    assert_eq!(effect(&f, g.id, two).await, RuleEffect::None);
    assert_eq!(
        effect(&f, g.id, GroupRule::default()).await,
        RuleEffect::None
    );
    assert_eq!(
        effect(&f, g.id, EVERY).await,
        RuleEffect::Closes { failing: 2 }
    );
    f.done().await;
}
