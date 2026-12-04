//! What a page's subscribers hear of a section whose group goes by a rule of
//! its own: one outage when the page reads the section in outage by that
//! rule, one recovery when it stops, and nothing about its members below it.
//!
//! The planner reads every page in its database and plans one instance at a
//! time, so each test runs in a database of its own.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use sqlx::PgPool;
use uuid::Uuid;

use uptimepage::config::PublicStatusConfig;
use uptimepage::domain::{
    CheckStatus, DayState, DownRule, GroupRule, MemberDisplay, NewSubscriber, OverallState,
    PublicComponentStatus, SubscriberChannel,
};
use uptimepage::email::{EmailTemplate, InMemoryEmailSender};
use uptimepage::public_status::subscriber_dispatch::SubscriberDispatcher;
use uptimepage::public_status::{
    AggregatorConfig, IncidentStore, OrgAggregator, OrgPublicSource, PageCache, PublicSource,
};
use uptimepage::storage::monitor_groups::set_rule;
use uptimepage::storage::subscriber_outages::{SectionWrite, write_section};
use uptimepage::storage::{MonitorGroupStore, page_sections, subscribers};

use crate::common;
use crate::page_sections_pg_test::Fixture;
use crate::section_rule_page_test::{EVERY, Page};
use crate::subscribers_pg_test::{config, confirmed_subscriber, done, isolated, mails_to};

const READER: &str = "reader@example.com";
const NAMESERVERS: [&str; 4] = ["ns1", "ns2", "ns3", "ns4"];
const DOWN: CheckStatus = CheckStatus::Down;

/// One outage row: whether it is a section's, told, recovered, resolved.
type OutageRow = (bool, bool, bool, bool);
const OPEN: OutageRow = (true, false, false, false);
const TOLD: OutageRow = (true, true, false, false);

struct Told {
    p: Page,
    db: String,
    source: Arc<OrgPublicSource>,
    mem: Arc<InMemoryEmailSender>,
    disp: SubscriberDispatcher,
}

impl Told {
    /// A page with one confirmed reader and a planner that reads it as its
    /// visitors do.
    async fn new(tag: &str) -> Option<Self> {
        let (pool, db) = isolated(tag).await?;
        let p = Page::on(Fixture::on(pool.clone()).await).await?;
        confirmed_subscriber(&pool, p.f.org.0, p.f.page.0, READER).await;
        let ch = common::ch_client_from_env().await?;
        let agg = OrgAggregator::new(pool.clone(), ch, AggregatorConfig::default(), None);
        let cache = PageCache::new(&PublicStatusConfig::default());
        let source = Arc::new(OrgPublicSource::new(Arc::new(agg), cache, pool.clone()));
        let mem = Arc::new(InMemoryEmailSender::new());
        let disp = Self::planner(&pool, &source, &mem);
        Some(Self {
            p,
            db,
            source,
            mem,
            disp,
        })
    }

    fn planner(
        pool: &PgPool,
        source: &Arc<OrgPublicSource>,
        mem: &Arc<InMemoryEmailSender>,
    ) -> SubscriberDispatcher {
        let (http, _) = common::build_test_outbound_and_email();
        SubscriberDispatcher::new(pool.clone(), mem.clone(), http, source.clone(), config())
    }

    fn pool(&self) -> &PgPool {
        &self.p.f.pool
    }

    /// One pass over the page as it reads now, and everything due sent.
    async fn pass(&self) {
        self.read_anew().await;
        self.disp.run_once().await.unwrap();
    }

    /// The same, with what is due queued and not sent.
    async fn plan(&self) {
        self.read_anew().await;
        self.disp.plan_once().await.unwrap();
    }

    async fn read_anew(&self) {
        self.source.invalidate(self.p.f.page).await;
    }

    /// The planner after a restart: it remembers no pass before.
    fn restarted(&mut self) {
        self.disp = Self::planner(self.pool(), &self.source, &self.mem);
    }

    /// Lets `secs` go by for every outage the planner holds.
    async fn later(&self, secs: f64) {
        for sql in [
            "UPDATE status_page_outages SET opened_at = opened_at - make_interval(secs => $1), \
                 started_at = started_at - make_interval(secs => $1), \
                 recovered_at = recovered_at - make_interval(secs => $1)",
            "UPDATE status_page_outage_members SET \
                 ended_at = ended_at - make_interval(secs => $1), \
                 closed_at = closed_at - make_interval(secs => $1)",
        ] {
            sqlx::query(sql)
                .bind(secs)
                .execute(self.pool())
                .await
                .unwrap();
        }
    }

    /// A pass, a wait and another pass: what was seen is now due.
    async fn pass_and_wait(&self, secs: f64) {
        self.pass().await;
        self.later(secs).await;
        self.pass().await;
    }

    /// Each outage mail the reader got: whether it says resolved, and the
    /// components it names.
    fn mails(&self) -> Vec<(bool, Vec<String>)> {
        mails_to(&self.mem, READER)
            .iter()
            .map(|mail| match &mail.template {
                EmailTemplate::SubscriberOutage(o) => (
                    o.resolved,
                    o.components.iter().map(|c| c.name.clone()).collect(),
                ),
                other => panic!("an outage mail, got {other:?}"),
            })
            .collect()
    }

    async fn outages(&self) -> Vec<OutageRow> {
        sqlx::query_as(
            "SELECT section_heading IS NOT NULL, started_told, recovered_at IS NOT NULL, \
                    resolved_at IS NOT NULL \
             FROM status_page_outages ORDER BY created_at, id",
        )
        .fetch_all(self.pool())
        .await
        .unwrap()
    }

    async fn all_fail(&self, members: &[Uuid]) -> Vec<Uuid> {
        let mut incidents = Vec::new();
        for member in members {
            incidents.push(self.p.fails(*member, DOWN).await);
        }
        incidents
    }

    /// A monitor that recovered a moment ago fails anew: the writer opens
    /// nothing that starts before the last incident ended.
    async fn fails_again(&self, target: Uuid) -> Uuid {
        self.p.fails_at(target, DOWN, Utc::now()).await
    }

    async fn recovers(&self, incident: Uuid) {
        let closed = self
            .p
            .writer
            .close(self.p.f.org, incident, Utc::now())
            .await;
        closed.unwrap().expect("it was open");
    }

    async fn rule(&self, group: Uuid, rule: GroupRule) {
        assert!(
            set_rule(self.pool(), self.p.f.org, group, rule, true)
                .await
                .unwrap()
        );
    }

    async fn section_of(&self, group: Uuid) -> Uuid {
        sqlx::query_scalar(
            "SELECT id FROM status_page_sections WHERE status_page_id = $1 AND group_id = $2",
        )
        .bind(self.p.f.page.0)
        .bind(group)
        .fetch_one(self.pool())
        .await
        .unwrap()
    }

    async fn remove_section(&self, group: Uuid) {
        let section = self.section_of(group).await;
        page_sections::remove(self.pool(), self.p.f.org, self.p.f.page.0, section, None)
            .await
            .unwrap();
    }

    async fn finish(self) {
        let Self { p, db, disp, .. } = self;
        drop(disp);
        done(p.f.pool, &db).await;
    }
}

/// Whether the newest open outage starts at `what`, SQL for a time, and
/// whether that is before the pass that opened it.
async fn starts_at(pool: &PgPool, what: &str) -> (bool, bool) {
    let sql = format!(
        "SELECT o.started_at = ({what}), o.started_at < o.opened_at \
         FROM status_page_outages o WHERE o.resolved_at IS NULL \
         ORDER BY o.created_at DESC LIMIT 1"
    );
    sqlx::query_as(&sql).fetch_one(pool).await.unwrap()
}

fn started(names: &[&str]) -> (bool, Vec<String>) {
    (false, names.iter().map(|n| (*n).to_owned()).collect())
}

fn resolved(names: &[&str]) -> (bool, Vec<String>) {
    (true, names.iter().map(|n| (*n).to_owned()).collect())
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn a_section_is_told_when_its_rule_is_met_and_when_it_no_longer_is() {
    let Some(t) = Told::new("sectold").await else {
        return;
    };
    let ns = t.p.section("DNS", EVERY, &NAMESERVERS).await;

    let mut open = t.all_fail(&ns[..3]).await;
    t.pass_and_wait(120.0).await;
    assert!(t.mails().is_empty(), "three of four down is below the rule");
    assert_eq!(t.outages().await, [], "and no member is told on its own");

    open.push(t.p.fails(ns[3], DOWN).await);
    t.pass().await;
    assert_eq!(t.outages().await, [OPEN]);
    assert!(t.mails().is_empty(), "its first minute is not told yet");
    t.later(120.0).await;
    t.pass().await;
    assert_eq!(t.mails(), [started(&["DNS"])]);
    assert_eq!(t.outages().await, [TOLD]);
    let mail = &mails_to(&t.mem, READER)[0];
    let EmailTemplate::SubscriberOutage(outage) = &mail.template else {
        unreachable!();
    };
    assert_eq!(outage.components[0].title, "DNS down");
    assert_eq!(
        outage.components[0].incident_url, outage.page_url,
        "a section has no incident of its own to link"
    );

    t.pass().await;
    assert_eq!(t.mails().len(), 1, "a second pass over the same state");

    t.recovers(open[0]).await;
    t.pass().await;
    assert_eq!(t.mails().len(), 1, "it waits out the settle");
    t.later(360.0).await;
    t.pass().await;
    assert_eq!(t.mails(), [started(&["DNS"]), resolved(&["DNS"])]);

    for incident in &open[1..] {
        t.recovers(*incident).await;
        t.pass_and_wait(360.0).await;
    }
    assert_eq!(t.mails().len(), 2, "the other recoveries are not news");
    assert_eq!(t.outages().await, [(true, true, true, true)]);
    t.finish().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn a_section_that_crosses_again_inside_the_settle_is_one_outage() {
    let Some(t) = Told::new("secflap").await else {
        return;
    };
    let ns = t.p.section("DNS", EVERY, &NAMESERVERS).await;
    let open = t.all_fail(&ns).await;
    t.pass_and_wait(120.0).await;
    assert_eq!(t.mails(), [started(&["DNS"])]);

    t.recovers(open[0]).await;
    t.pass().await;
    t.later(240.0).await;
    let again = t.fails_again(ns[0]).await;
    t.pass_and_wait(120.0).await;
    assert_eq!(t.outages().await, [TOLD], "four minutes later it goes on");
    assert_eq!(t.mails().len(), 1);

    t.recovers(again).await;
    t.pass_and_wait(360.0).await;
    assert_eq!(t.mails(), [started(&["DNS"]), resolved(&["DNS"])]);

    let later = t.fails_again(ns[0]).await;
    t.pass_and_wait(120.0).await;
    assert_eq!(t.mails().len(), 3, "past the settle it is another outage");
    t.recovers(later).await;
    t.pass_and_wait(360.0).await;
    assert_eq!(
        t.mails()[2..],
        [started(&["DNS"]), resolved(&["DNS"])],
        "with a pair of mails of its own"
    );
    t.finish().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn a_crossing_shorter_than_a_minute_sends_one_summary() {
    let Some(t) = Told::new("secblip").await else {
        return;
    };
    let ns = t.p.section("DNS", EVERY, &NAMESERVERS).await;
    let open = t.all_fail(&ns).await;
    t.pass().await;
    t.later(40.0).await;
    t.recovers(open[0]).await;
    t.pass_and_wait(60.0).await;
    assert!(t.mails().is_empty(), "over before it was told");
    t.later(300.0).await;
    t.pass().await;
    assert_eq!(t.mails(), [resolved(&["DNS"])]);
    t.finish().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn sections_and_monitors_that_fail_together_get_mail_of_their_own() {
    let Some(t) = Told::new("secapart").await else {
        return;
    };
    let ns = t.p.section("DNS", EVERY, &["ns1", "ns2"]).await;
    let mx = t.p.section("Mail", EVERY, &["mx1", "mx2"]).await;
    let www = t.p.f.monitor("www", None).await;
    t.p.f.by_hand(www, Some("Website")).await;
    t.p.checked(&[www], Utc::now() - chrono::Duration::hours(1))
        .await;

    t.all_fail(&[ns[0], ns[1], mx[0], mx[1], www]).await;
    t.pass_and_wait(120.0).await;
    let mut mails = t.mails();
    mails.sort();
    assert_eq!(
        mails,
        [started(&["DNS"]), started(&["Mail"]), started(&["Website"])]
    );
    t.finish().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn every_member_degraded_is_not_an_outage() {
    let Some(t) = Told::new("secdegr").await else {
        return;
    };
    let ns = t.p.section("DNS", EVERY, &NAMESERVERS).await;
    for member in &ns {
        t.p.fails(*member, CheckStatus::Degraded).await;
    }
    t.pass_and_wait(120.0).await;
    assert!(t.mails().is_empty());
    assert_eq!(t.outages().await, []);
    t.finish().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn an_edit_of_the_rule_is_told_from_the_pass_that_saw_it() {
    let Some(mut t) = Told::new("secedit").await else {
        return;
    };
    let (dns, ns) =
        t.p.section_as("DNS", EVERY, &NAMESERVERS, MemberDisplay::Shown)
            .await;
    let since = Utc::now() - chrono::Duration::hours(3);
    for member in &ns[..2] {
        t.p.fails_at(*member, DOWN, since).await;
    }
    t.pass().await;
    assert_eq!(t.outages().await, []);

    let two = GroupRule {
        rule: DownRule::Count,
        count: 2,
    };
    t.rule(dns, two).await;
    t.pass().await;
    let recent: bool = sqlx::query_scalar(
        "SELECT started_at = opened_at AND started_at > now() - interval '1 minute' \
         FROM status_page_outages",
    )
    .fetch_one(t.pool())
    .await
    .unwrap();
    assert!(recent, "never the three hours the old rule did not count");
    t.later(120.0).await;
    t.pass().await;
    assert_eq!(t.mails(), [started(&["DNS"])]);

    let (mail, mx) =
        t.p.section_as("Mail", EVERY, &["mx1", "mx2"], MemberDisplay::Shown)
            .await;
    t.p.was_down(mx[0], 0.1, 0.05).await;
    t.pass().await;
    t.rule(mail, GroupRule::default()).await;
    t.restarted();
    t.pass_and_wait(360.0).await;
    assert_eq!(
        t.mails().len(),
        1,
        "what failed and recovered below the old rule is not told under the new one"
    );
    t.finish().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn only_what_the_planner_saw_is_told() {
    let Some(t) = Told::new("secseen").await else {
        return;
    };
    let ns = t.p.section("DNS", EVERY, &NAMESERVERS).await;
    for member in &ns {
        t.p.was_down(*member, 2.0, 1.0).await;
    }
    t.pass_and_wait(360.0).await;
    assert!(t.mails().is_empty(), "it began and ended unseen");
    assert_eq!(t.outages().await, []);

    let open = t.all_fail(&ns).await;
    t.pass_and_wait(120.0).await;
    t.recovers(open[0]).await;
    let again = t.fails_again(ns[0]).await;
    t.pass_and_wait(120.0).await;
    assert_eq!(
        (t.mails(), t.outages().await),
        (vec![started(&["DNS"])], vec![TOLD]),
        "in outage before the gap and after it is one outage"
    );
    t.recovers(again).await;
    t.pass_and_wait(360.0).await;
    assert_eq!(t.mails(), [started(&["DNS"]), resolved(&["DNS"])]);
    t.finish().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn an_outage_starts_at_the_recorded_event_that_met_the_rule() {
    let Some(mut t) = Told::new("secstart").await else {
        return;
    };
    let ns = t.p.section("DNS", EVERY, &NAMESERVERS).await;
    t.all_fail(&ns[..3]).await;
    t.pass().await;
    let last = t.p.fails_at(ns[3], DOWN, Utc::now()).await;
    t.pass().await;
    let incident = format!("SELECT started_at FROM incidents WHERE id = '{last}'");
    assert_eq!(
        starts_at(t.pool(), &incident).await,
        (true, true),
        "the fourth member's failure, seen clear the pass before"
    );

    let pair = t.p.section("Mail", EVERY, &["mx1", "mx2"]).await;
    t.p.fails_at(pair[0], DOWN, Utc::now()).await;
    t.pass().await;
    let window: Uuid = sqlx::query_scalar(
        "INSERT INTO maintenance_windows (org_id, title, starts_at, ends_at) \
         VALUES ($1, 'Relay upgrade', now(), now() + interval '1 hour') RETURNING id",
    )
    .bind(t.p.f.org.0)
    .fetch_one(t.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO maintenance_window_components (org_id, maintenance_id, target_id) \
         VALUES ($1, $2, $3)",
    )
    .bind(t.p.f.org.0)
    .bind(window)
    .bind(pair[1])
    .execute(t.pool())
    .await
    .unwrap();
    t.pass().await;
    let planned = format!("SELECT starts_at FROM maintenance_windows WHERE id = '{window}'");
    assert_eq!(
        starts_at(t.pool(), &planned).await,
        (true, true),
        "the window that took the other member out of the count, not the failure before it"
    );

    let lone = t.p.section("Web", EVERY, &["www"]).await;
    t.pass().await;
    t.p.fails_at(lone[0], DOWN, Utc::now()).await;
    t.restarted();
    t.pass().await;
    assert_eq!(
        starts_at(t.pool(), "o.opened_at").await,
        (true, false),
        "after a restart nothing shows when it began: the pass that found it"
    );
    t.finish().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn a_section_on_the_default_rule_is_told_as_its_monitors_are() {
    let Some(t) = Told::new("secdeflt").await else {
        return;
    };
    let (web, members) =
        t.p.section_as("Web", GroupRule::default(), &["a"], MemberDisplay::Shown)
            .await;
    t.p.was_down(members[0], 0.1, 0.05).await;
    t.rule(web, GroupRule::default()).await;
    let joined = t.p.f.monitor("b", Some(web)).await;
    let cutoff = "SELECT default_rule_since IS NOT NULL FROM monitor_groups WHERE id = $1";
    let moved: bool = sqlx::query_scalar(cutoff)
        .bind(web)
        .fetch_one(t.pool())
        .await
        .unwrap();
    assert!(
        !moved,
        "a save that changes no rule and a member joining leave the cutoff alone"
    );
    t.pass_and_wait(360.0).await;
    assert_eq!(
        t.mails(),
        [resolved(&["a"])],
        "the blip between two passes is still summed up"
    );

    t.p.fails(joined, DOWN).await;
    t.pass_and_wait(120.0).await;
    assert_eq!(
        t.mails()[1],
        started(&["b"]),
        "one member is the page's news"
    );

    t.rule(web, EVERY).await;
    t.rule(web, GroupRule::default()).await;
    let moved: bool = sqlx::query_scalar(cutoff)
        .bind(web)
        .fetch_one(t.pool())
        .await
        .unwrap();
    assert!(moved, "back from a rule of its own, the cutoff is set");
    t.finish().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn an_edit_of_the_rule_during_an_outage_ends_one_subject_and_starts_the_other() {
    let Some(t) = Told::new("secswap").await else {
        return;
    };
    let (web, members) =
        t.p.section_as(
            "Web",
            GroupRule::default(),
            &["a", "b"],
            MemberDisplay::Shown,
        )
        .await;
    t.p.fails(members[0], DOWN).await;
    t.pass_and_wait(120.0).await;
    assert_eq!(t.mails(), [started(&["a"])]);

    t.rule(web, EVERY).await;
    t.pass_and_wait(360.0).await;
    assert_eq!(
        t.mails(),
        [started(&["a"]), resolved(&["a"])],
        "the member's outage is told over when its section takes over"
    );
    t.pass_and_wait(360.0).await;
    assert_eq!(t.mails().len(), 2, "and nothing more below the rule");

    let (dns, ns) =
        t.p.section_as("DNS", EVERY, &["ns1", "ns2"], MemberDisplay::Shown)
            .await;
    t.all_fail(&ns).await;
    t.pass_and_wait(120.0).await;
    assert_eq!(t.mails()[2], started(&["DNS"]));

    t.rule(dns, GroupRule::default()).await;
    t.pass().await;
    assert_eq!(
        t.mails()[3],
        resolved(&["DNS"]),
        "back on the default rule the section's outage is over"
    );
    t.later(120.0).await;
    t.pass().await;
    assert_eq!(
        t.mails()[4],
        started(&["ns1", "ns2"]),
        "and the members still down are told as monitors"
    );
    assert_eq!(t.mails().len(), 5);
    t.finish().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn an_outage_a_rule_edit_ends_in_its_first_minute_is_never_told() {
    let Some(t) = Told::new("secearly").await else {
        return;
    };
    let (dns, ns) =
        t.p.section_as("DNS", EVERY, &["ns1", "ns2"], MemberDisplay::Shown)
            .await;
    t.all_fail(&ns).await;
    t.pass().await;
    t.later(20.0).await;

    t.rule(dns, GroupRule::default()).await;
    t.pass().await;
    assert!(
        t.mails().is_empty(),
        "nobody heard the section's outage began"
    );
    t.later(120.0).await;
    t.pass().await;
    assert_eq!(
        t.mails(),
        [started(&["ns1", "ns2"])],
        "the members still down are told as monitors"
    );
    t.finish().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn a_deleted_sections_outage_stays_ended_and_its_start_unsent() {
    let Some(t) = Told::new("secgone").await else {
        return;
    };
    let stale = |id: Uuid, section: Uuid, new: bool| SectionWrite {
        id,
        org_id: t.p.f.org.0,
        page_id: t.p.f.page.0,
        section_id: section,
        heading: "DNS".into(),
        opened_at: Utc::now(),
        started_at: Utc::now(),
        recovered_at: None,
        resolved_at: None,
        started_told: true,
        new,
    };
    let open_rows = || async {
        let open: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM status_page_outages WHERE resolved_at IS NULL",
        )
        .fetch_one(t.pool())
        .await
        .unwrap();
        open
    };

    for (name, by_group) in [("DNS", false), ("Resolvers", true)] {
        let (group, ns) =
            t.p.section_as(name, EVERY, &["ns1", "ns2"], MemberDisplay::Shown)
                .await;
        let section = t.section_of(group).await;
        t.all_fail(&ns).await;
        t.plan().await;
        t.later(120.0).await;
        t.plan().await;
        let outage: Uuid = sqlx::query_scalar(
            "SELECT id FROM status_page_outages WHERE resolved_at IS NULL AND started_told",
        )
        .fetch_one(t.pool())
        .await
        .unwrap();

        if by_group {
            let deleted = t.p.f.groups.delete(t.p.f.org, group, None).await;
            deleted.unwrap().expect("the group");
        } else {
            t.remove_section(group).await;
        }
        assert_eq!(open_rows().await, 0, "the delete ends it");

        let mut conn = t.pool().acquire().await.unwrap();
        for write in [
            stale(outage, section, false),
            stale(Uuid::now_v7(), section, true),
        ] {
            assert!(
                !write_section(&mut conn, &write).await.unwrap(),
                "a pass that read before the delete writes nothing after it"
            );
        }
        drop(conn);
        assert_eq!(open_rows().await, 0, "nothing is opened again");
        t.pass_and_wait(360.0).await;
        assert!(t.mails().is_empty(), "the queued start is never sent");
    }

    let (group, ns) =
        t.p.section_as("Mail", EVERY, &["mx1", "mx2"], MemberDisplay::Shown)
            .await;
    t.all_fail(&ns).await;
    t.pass_and_wait(120.0).await;
    assert_eq!(t.mails(), [started(&["Mail"])]);

    let section = t.section_of(group).await;
    let ended: Uuid = sqlx::query_scalar(
        "UPDATE status_page_outages SET recovered_at = now(), resolved_at = now() \
         WHERE section_id = $1 RETURNING id",
    )
    .bind(section)
    .fetch_one(t.pool())
    .await
    .unwrap();
    let mut conn = t.pool().acquire().await.unwrap();
    assert!(
        !write_section(&mut conn, &stale(ended, section, false))
            .await
            .unwrap(),
        "an outage that ended is not written over, with its section still there"
    );
    drop(conn);
    assert_eq!(open_rows().await, 0);
    t.pass_and_wait(120.0).await;
    assert_eq!(
        t.mails()[1],
        started(&["Mail"]),
        "still in outage, it is found again as a new one"
    );
    t.remove_section(group).await;
    t.pass_and_wait(360.0).await;
    assert_eq!(t.mails().len(), 2, "told, then gone: no recovery to send");
    assert_eq!(open_rows().await, 0);
    t.finish().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn a_delete_waits_for_the_write_that_holds_its_section() {
    let Some(t) = Told::new("sechold").await else {
        return;
    };
    let (group, ns) =
        t.p.section_as("DNS", EVERY, &["ns1", "ns2"], MemberDisplay::Shown)
            .await;
    let section = t.section_of(group).await;
    t.all_fail(&ns).await;
    t.plan().await;
    let (outage, opened_at): (Uuid, chrono::DateTime<Utc>) =
        sqlx::query_as("SELECT id, opened_at FROM status_page_outages")
            .fetch_one(t.pool())
            .await
            .unwrap();

    let mut tx = t.pool().begin().await.unwrap();
    let write = SectionWrite {
        id: outage,
        org_id: t.p.f.org.0,
        page_id: t.p.f.page.0,
        section_id: section,
        heading: "DNS".into(),
        opened_at,
        started_at: opened_at,
        recovered_at: None,
        resolved_at: None,
        started_told: true,
        new: false,
    };
    assert!(write_section(&mut tx, &write).await.unwrap());

    let (pool, org, page) = (t.pool().clone(), t.p.f.org, t.p.f.page.0);
    let mut delete = tokio::spawn(async move {
        page_sections::remove(&pool, org, page, section, None)
            .await
            .unwrap();
    });
    let waiting = tokio::time::timeout(Duration::from_millis(400), &mut delete).await;
    assert!(
        waiting.is_err(),
        "the delete waits behind the planner's write"
    );
    tx.commit().await.unwrap();
    delete.await.unwrap();

    let (told, resolved, kept): (bool, bool, bool) = sqlx::query_as(
        "SELECT started_told, resolved_at IS NOT NULL, section_id IS NULL \
         FROM status_page_outages WHERE id = $1",
    )
    .bind(outage)
    .fetch_one(t.pool())
    .await
    .unwrap();
    assert_eq!(
        (told, resolved, kept),
        (true, true, true),
        "the write landed first, and the delete then ended what it wrote"
    );
    t.finish().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn the_mail_and_the_page_agree_on_a_member_not_checked_yet_today() {
    let Some(t) = Told::new("secagree").await else {
        return;
    };
    let (_, pair) =
        t.p.section_unchecked("DNS", EVERY, &["ns1", "ns2"], MemberDisplay::Collapsed)
            .await;
    t.p.checked(&pair, Utc::now() - chrono::Duration::hours(26))
        .await;
    t.p.fails(pair[0], DOWN).await;

    let page = t.p.build().await;
    assert_eq!(page.groups[0].status, Some(OverallState::MinorDisruption));
    let card = t.p.card().await;
    assert_eq!(card.current_status, PublicComponentStatus::Degraded);
    assert_eq!(card.history.last(), Some(&DayState::Degraded));

    t.pass_and_wait(120.0).await;
    assert!(t.mails().is_empty());
    assert_eq!(t.outages().await, []);
    t.finish().await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn a_program_hears_every_hidden_members_incident_under_the_heading() {
    let Some(t) = Told::new("sechook").await else {
        return;
    };
    let hook = subscribers::subscribe(
        t.pool(),
        &NewSubscriber {
            status_page_id: t.p.f.page.0,
            org_id: t.p.f.org.0,
            channel: SubscriberChannel::Webhook,
            target: "https://hook.example.com/x".into(),
            config: serde_json::json!({}),
        },
    )
    .await
    .unwrap();
    subscribers::mark_verified(t.pool(), hook.id).await.unwrap();
    let (_, ns) =
        t.p.section_as("DNS", EVERY, &NAMESERVERS, MemberDisplay::Hidden)
            .await;

    let alone = t.p.fails(ns[0], DOWN).await;
    t.plan().await;
    t.recovers(alone).await;
    t.plan().await;
    let mut together = vec![t.fails_again(ns[0]).await];
    together.extend(t.all_fail(&ns[1..]).await);
    t.plan().await;
    for incident in &together {
        t.recovers(*incident).await;
    }
    t.plan().await;

    let heard: Vec<(Uuid, String, String)> = sqlx::query_as(
        "SELECT (n.payload->>'incident_id')::uuid, n.payload->>'incident_title', \
                n.payload->>'phase' \
         FROM status_page_subscriber_deliveries d \
         JOIN status_page_notices n ON n.id = d.notice_id \
         WHERE d.subscriber_id = $1 AND n.kind = 'incident_update' \
         ORDER BY n.created_at, n.id",
    )
    .bind(hook.id)
    .fetch_all(t.pool())
    .await
    .unwrap();
    for incident in std::iter::once(&alone).chain(&together) {
        let phases: Vec<&str> = heard
            .iter()
            .filter(|(id, _, _)| id == incident)
            .map(|(_, _, phase)| phase.as_str())
            .collect();
        assert_eq!(
            phases,
            ["investigating", "resolved"],
            "below the rule and at it, from opening to recovery"
        );
    }
    assert_eq!(heard.len(), 10);
    for (_, title, _) in &heard {
        assert!(title.starts_with("DNS "), "{title}");
    }
    t.finish().await;
}
