//! A status page section read by its group's rule, against Postgres and
//! ClickHouse: the section's state and the banner, with incidents opened by
//! the real writer.

use std::sync::Arc;

use chrono::Utc;
use uuid::Uuid;

use uptimepage::domain::{
    CheckResult, CheckStatus, DownRule, Downtime, GroupRule, IncidentImpact, IncidentSeverity,
    MemberDisplay, NewManualIncident, NewMonitorShare, OverallState, PageRef,
    PublicComponentStatus, PublicGroupSummary, PublicIncident, PublicStatusPage, WriteCaps,
};
use uptimepage::public_status::{
    AggregatorConfig, IncidentStore, NewOpenIncident, OrgAggregator, OrgPublicSource, PageCache,
    PgIncidentStore, PublicSource,
};
use uptimepage::storage::monitor_groups::set_rule;
use uptimepage::storage::{
    Actor, ClickhouseResultSink, CreateShareOutcome, IncidentOpsStore, MonitorShareStore,
    OrgTtlDays, PgIncidentOpsStore, PgMonitorShareStore, ResultSink, StatusPageStore, TargetStore,
    page_sections,
};

use crate::common;
use crate::page_sections_pg_test::Fixture;

pub(crate) const EVERY: GroupRule = GroupRule {
    rule: DownRule::All,
    count: 1,
};

pub(crate) struct Page {
    pub(crate) f: Fixture,
    pub(crate) agg: OrgAggregator,
    pub(crate) writer: PgIncidentStore,
    sink: ClickhouseResultSink,
}

impl Page {
    async fn new() -> Option<Self> {
        Self::on(Fixture::new().await?).await
    }

    pub(crate) async fn on(f: Fixture) -> Option<Self> {
        let ch = common::ch_client_from_env().await?;
        Some(Self {
            sink: ClickhouseResultSink::new(
                ch.clone(),
                "default".into(),
                "default".into(),
                OrgTtlDays::new(),
            ),
            agg: OrgAggregator::new(f.pool.clone(), ch, AggregatorConfig::default(), None),
            writer: PgIncidentStore::new(f.pool.clone()),
            f,
        })
    }

    /// The monitors have been checked, so each has a state to count.
    pub(crate) async fn checked(&self, targets: &[Uuid], at: chrono::DateTime<Utc>) {
        let rows: Vec<CheckResult> = targets
            .iter()
            .map(|target| CheckResult {
                target_id: *target,
                org_id: self.f.org.0,
                timestamp: at,
                status: CheckStatus::Up,
                duration_ms: 42,
                dns_ms: None,
                connect_ms: None,
                tls_ms: None,
                ttfb_ms: None,
                response_code: Some(200),
                response_size: None,
                network: None,
                diagnostic: None,
                error: None,
                details: None,
            })
            .collect();
        self.sink.write_batch(&rows).await.unwrap();
    }

    /// A group under `rule` with `names` as members, each checked an hour
    /// ago, shown as a section.
    pub(crate) async fn section(&self, name: &str, rule: GroupRule, names: &[&str]) -> Vec<Uuid> {
        self.section_as(name, rule, names, MemberDisplay::Shown)
            .await
            .1
    }

    /// The same, with its group and the way it shows its members.
    pub(crate) async fn section_as(
        &self,
        name: &str,
        rule: GroupRule,
        names: &[&str],
        display: MemberDisplay,
    ) -> (Uuid, Vec<Uuid>) {
        let (group, members) = self.section_unchecked(name, rule, names, display).await;
        self.checked(&members, Utc::now() - chrono::Duration::hours(1))
            .await;
        (group, members)
    }

    /// The same, with no check of any member on record yet.
    pub(crate) async fn section_unchecked(
        &self,
        name: &str,
        rule: GroupRule,
        names: &[&str],
        display: MemberDisplay,
    ) -> (Uuid, Vec<Uuid>) {
        let group = self.f.group(name).await;
        assert!(
            set_rule(&self.f.pool, self.f.org, group, rule, true)
                .await
                .unwrap()
        );
        let mut members = Vec::new();
        for member in names {
            members.push(self.f.monitor(member, Some(group)).await);
        }
        let (section, _) = page_sections::add(
            &self.f.pool,
            self.f.org,
            self.f.page.0,
            group,
            None,
            i64::MAX,
            None,
        )
        .await
        .unwrap();
        assert!(
            page_sections::set_member_display(
                &self.f.pool,
                self.f.org,
                self.f.page.0,
                section,
                display,
                None,
            )
            .await
            .unwrap()
        );
        (group, members)
    }

    /// A finished outage of the monitor's own, `from` to `until` hours ago.
    pub(crate) async fn was_down(&self, target: Uuid, from: f64, until: f64) {
        sqlx::query(
            "INSERT INTO incidents (org_id, target_id, started_at, ended_at, status_at_start, \
                                    visibility, state) \
             VALUES ($1, $2, now() - make_interval(secs => $3 * 3600), \
                     now() - make_interval(secs => $4 * 3600), 'down', 'public', 'resolved')",
        )
        .bind(self.f.org.0)
        .bind(target)
        .bind(from)
        .bind(until)
        .execute(&self.f.pool)
        .await
        .unwrap();
    }

    /// Shows the section of `group` in another way.
    async fn display(&self, group: Uuid, display: MemberDisplay) {
        let section: Uuid = sqlx::query_scalar(
            "SELECT id FROM status_page_sections WHERE status_page_id = $1 AND group_id = $2",
        )
        .bind(self.f.page.0)
        .bind(group)
        .fetch_one(&self.f.pool)
        .await
        .unwrap();
        let (pool, org, page) = (&self.f.pool, self.f.org, self.f.page.0);
        assert!(
            page_sections::set_member_display(pool, org, page, section, display, None)
                .await
                .unwrap()
        );
    }

    /// The same page as visitors read it, through its cache.
    async fn source(&self) -> (OrgPublicSource, PageRef) {
        let ch = common::ch_client_from_env().await.expect("ClickHouse");
        let pool = self.f.pool.clone();
        let agg = OrgAggregator::new(pool.clone(), ch, AggregatorConfig::default(), None);
        let cache = PageCache::new(&uptimepage::config::PublicStatusConfig::default());
        let page = PageRef {
            page: self.f.page,
            org: self.f.org,
        };
        (OrgPublicSource::new(Arc::new(agg), cache, pool), page)
    }

    /// The first section's card.
    pub(crate) async fn card(&self) -> PublicGroupSummary {
        self.build().await.groups[0]
            .summary
            .clone()
            .expect("the section shows as a card")
    }

    /// The monitor fails as the writer records it.
    pub(crate) async fn fails(&self, target: Uuid, status: CheckStatus) -> Uuid {
        let started = Utc::now() - chrono::Duration::minutes(2);
        self.fails_at(target, status, started).await
    }

    /// The same, down since `started_at`.
    pub(crate) async fn fails_at(
        &self,
        target: Uuid,
        status: CheckStatus,
        started_at: chrono::DateTime<Utc>,
    ) -> Uuid {
        self.writer
            .insert_open(
                self.f.org,
                NewOpenIncident {
                    target_id: target,
                    started_at,
                    status_at_start: status,
                    check_count: 2,
                    error_sample: None,
                    region: None,
                    regions_down: Vec::new(),
                    regions_up: Vec::new(),
                },
            )
            .await
            .unwrap()
            .expect("opened")
    }

    pub(crate) async fn build(&self) -> PublicStatusPage {
        self.agg.build(self.f.page, self.f.org).await.unwrap().0
    }

    /// The first section's state and the banner.
    async fn read(&self) -> (Option<OverallState>, OverallState) {
        let page = self.build().await;
        (page.groups[0].status, page.overall.state)
    }
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn a_section_reads_by_its_rule_and_a_declared_incident_at_its_own_impact() {
    let Some(p) = Page::new().await else {
        return;
    };
    let ns = p.section("DNS", EVERY, &["ns1", "ns2", "ns3", "ns4"]).await;

    let first = p.fails(ns[0], CheckStatus::Down).await;
    let visibility: String = sqlx::query_scalar("SELECT visibility FROM incidents WHERE id = $1")
        .bind(first)
        .fetch_one(&p.f.pool)
        .await
        .unwrap();
    assert_eq!(visibility, "public", "published with no action from anyone");
    let page = p.build().await;
    assert_eq!(page.active_incidents.len(), 1);
    assert_eq!(
        (page.groups[0].status, page.overall.state),
        (
            Some(OverallState::MinorDisruption),
            OverallState::MinorDisruption
        ),
        "one of four down is below the rule"
    );

    let ops = PgIncidentOpsStore::new(p.f.pool.clone());
    let declared = ops
        .declare(
            p.f.org,
            NewManualIncident {
                title: "Resolver errors".into(),
                severity: IncidentSeverity::Critical,
                target_id: Some(ns[0]),
                ..Default::default()
            },
            Actor::System,
        )
        .await
        .unwrap();
    ops.publish(p.f.org, declared.id, None, None, None, Actor::System)
        .await
        .unwrap()
        .expect("published");
    assert_eq!(
        p.read().await,
        (Some(OverallState::MajorOutage), OverallState::MajorOutage),
        "declaring it is the operator saying it matters"
    );
    ops.resolve(p.f.org, declared.id, Actor::System, None)
        .await
        .unwrap();
    assert_eq!(
        p.read().await,
        (
            Some(OverallState::MinorDisruption),
            OverallState::MinorDisruption
        )
    );

    p.fails(ns[1], CheckStatus::Down).await;
    p.fails(ns[2], CheckStatus::Degraded).await;
    assert_eq!(
        p.read().await.0,
        Some(OverallState::MinorDisruption),
        "a degraded member is not in outage"
    );
    p.fails(ns[3], CheckStatus::Down).await;
    assert_eq!(
        p.read().await.0,
        Some(OverallState::MinorDisruption),
        "three of four in outage"
    );
    sqlx::query("UPDATE incidents SET status_at_start = 'down' WHERE target_id = $1")
        .bind(ns[2])
        .execute(&p.f.pool)
        .await
        .unwrap();
    assert_eq!(
        p.read().await,
        (Some(OverallState::MajorOutage), OverallState::MajorOutage)
    );
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn a_section_on_the_default_rule_is_in_outage_with_its_first_member() {
    let Some(p) = Page::new().await else {
        return;
    };
    let web = p
        .section("Web", GroupRule::default(), &["www", "api"])
        .await;
    p.fails(web[0], CheckStatus::Down).await;
    assert_eq!(
        p.read().await,
        (Some(OverallState::MajorOutage), OverallState::MajorOutage)
    );
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn a_member_paused_while_it_is_down_cannot_put_its_section_in_outage() {
    let Some(p) = Page::new().await else {
        return;
    };
    let web = p
        .section("Web", GroupRule::default(), &["www", "api"])
        .await;
    p.fails(web[0], CheckStatus::Down).await;
    let enabled = |on: bool| {
        sqlx::query("UPDATE targets SET enabled = $2 WHERE id = $1")
            .bind(web[0])
            .bind(on)
            .execute(&p.f.pool)
    };
    enabled(false).await.unwrap();
    assert_eq!(
        p.read().await,
        (
            Some(OverallState::MinorDisruption),
            OverallState::MinorDisruption
        ),
        "left out of the rule, with its incident still listed"
    );
    enabled(true).await.unwrap();
    let unconfirmed = |since: Option<chrono::DateTime<Utc>>| {
        sqlx::query("UPDATE incidents SET unconfirmed_since = $2 WHERE target_id = $1")
            .bind(web[0])
            .bind(since)
            .execute(&p.f.pool)
    };
    unconfirmed(Some(Utc::now())).await.unwrap();
    assert_eq!(
        p.read().await,
        (
            Some(OverallState::MinorDisruption),
            OverallState::MinorDisruption
        ),
        "back, with no check yet to say it is still failing"
    );
    unconfirmed(None).await.unwrap();
    assert_eq!(
        p.read().await,
        (Some(OverallState::MajorOutage), OverallState::MajorOutage)
    );
}

fn total(card: &PublicGroupSummary) -> Downtime {
    card.downtime
        .iter()
        .fold(Downtime::default(), |sum, day| Downtime {
            major_secs: sum.major_secs + day.major_secs,
            partial_secs: sum.partial_secs + day.partial_secs,
            degraded_secs: sum.degraded_secs + day.degraded_secs,
        })
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn a_card_draws_its_groups_history_by_the_rule() {
    let Some(p) = Page::new().await else {
        return;
    };
    let names = ["ns1", "ns2", "ns3", "ns4"];
    let (group, ns) = p
        .section_as("DNS", EVERY, &names, MemberDisplay::Collapsed)
        .await;
    p.checked(&ns, Utc::now() - chrono::Duration::days(3)).await;
    let five_minutes = 5.0 / 60.0;
    p.was_down(ns[0], 50.0, 26.0 - five_minutes).await;
    for member in &ns[1..] {
        p.was_down(*member, 26.0, 26.0 - five_minutes).await;
    }

    let page = p.build().await;
    let card = page.groups[0].summary.clone().expect("a card");
    assert_eq!(card.current_status, PublicComponentStatus::Operational);
    assert_eq!(card.members, ns);
    let down = total(&card);
    assert!(
        (298..=300).contains(&down.major_secs)
            && down.partial_secs == 0
            && (24 * 3600 - 2..=24 * 3600).contains(&down.degraded_secs),
        "a day with one of four down, then five minutes with all of them: {down:?}"
    );
    let outage = uptimepage::domain::uptime_pct_from_downtime(300, 3 * 24 * 3600);
    let uptime = card.uptime_pct.expect("its members were checked");
    assert!(
        uptime < 100.0 && uptime >= outage,
        "{uptime} against {outage}"
    );
    assert_eq!(page.groups[0].components.len(), 4);

    let json = serde_json::to_value(&page.groups[0]).unwrap();
    assert_eq!(json["member_display"], "collapsed");
    let summary = json["summary"].as_object().unwrap();
    let mut keys: Vec<&str> = summary.keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(keys, ["current_status", "history", "uptime_pct"]);

    let late = p.f.monitor("ns5", Some(group)).await;
    p.checked(&[late], Utc::now() - chrono::Duration::hours(1))
        .await;
    let card = p.card().await;
    assert_eq!(card.members.len(), 5);
    assert_eq!(
        total(&card).major_secs,
        down.major_secs,
        "a monitor added since does not rewrite the outage before it"
    );
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn a_section_left_as_it_was_reads_as_it_did() {
    let Some(p) = Page::new().await else {
        return;
    };
    p.section("DNS", GroupRule::default(), &["ns1", "ns2"])
        .await;
    let (page, _, roster, _) = p.agg.build(p.f.page, p.f.org).await.unwrap();
    let json = serde_json::to_value(&page.groups[0]).unwrap();
    let mut keys: Vec<&str> = json
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort();
    assert_eq!(keys, ["components", "name", "status"]);
    assert!(
        roster.rule_states().is_empty(),
        "the default rule leaves nothing to tell of the section as a whole"
    );
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn a_card_for_one_member_reads_as_that_member_does() {
    let Some(p) = Page::new().await else {
        return;
    };
    let (_, web) = p
        .section_as("Web", EVERY, &["www"], MemberDisplay::Collapsed)
        .await;
    p.checked(&web, Utc::now() - chrono::Duration::days(2))
        .await;
    p.was_down(web[0], 30.0, 29.0).await;
    p.fails(web[0], CheckStatus::Degraded).await;

    let page = p.build().await;
    let member = &page.groups[0].components[0];
    let card = page.groups[0].summary.clone().expect("a card");
    assert_eq!(card.current_status, member.current_status);
    assert_eq!(card.history, member.history);
    assert_eq!(card.downtime, member.downtime);
    assert_eq!(card.checked, member.checked);
    assert_eq!(card.uptime_pct, member.uptime_pct);
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn a_declared_outage_shows_on_the_card_live_and_in_its_history() {
    let Some(p) = Page::new().await else {
        return;
    };
    let names = ["ns1", "ns2", "ns3", "ns4"];
    let (_, ns) = p
        .section_as("DNS", EVERY, &names, MemberDisplay::Hidden)
        .await;
    let ops = PgIncidentOpsStore::new(p.f.pool.clone());
    let declared = ops
        .declare(
            p.f.org,
            NewManualIncident {
                title: "Resolver errors".into(),
                severity: IncidentSeverity::Critical,
                target_id: Some(ns[0]),
                counts_as_downtime: true,
                ..Default::default()
            },
            Actor::System,
        )
        .await
        .unwrap();
    ops.publish(p.f.org, declared.id, None, None, None, Actor::System)
        .await
        .unwrap()
        .expect("published");
    sqlx::query("UPDATE incidents SET started_at = now() - interval '10 minutes' WHERE id = $1")
        .bind(declared.id)
        .execute(&p.f.pool)
        .await
        .unwrap();
    assert_eq!(
        p.card().await.current_status,
        PublicComponentStatus::MajorOutage
    );

    ops.resolve(p.f.org, declared.id, Actor::System, None)
        .await
        .unwrap();
    let card = p.card().await;
    assert_eq!(card.current_status, PublicComponentStatus::Operational);
    let down = total(&card).major_secs;
    assert!((595..=660).contains(&down), "{down}");
    assert!(card.uptime_pct.expect("checked") < 100.0);
}

const NAMESERVERS: [&str; 4] = ["ns1", "ns2", "ns3", "ns4"];

fn reads(incident: &PublicIncident) -> (&str, &str, IncidentImpact) {
    (
        incident.component_name.as_str(),
        incident.title.as_str(),
        incident.impact,
    )
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn a_hidden_section_is_its_card_and_never_names_a_member() {
    let Some(p) = Page::new().await else {
        return;
    };
    let (_, ns) = p
        .section_as("DNS", EVERY, &NAMESERVERS, MemberDisplay::Hidden)
        .await;
    p.checked(&ns, Utc::now() - chrono::Duration::days(3)).await;
    p.was_down(ns[0], 50.0, 49.0).await;
    for member in &ns {
        p.was_down(*member, 30.0, 29.0).await;
    }
    p.fails(ns[1], CheckStatus::Down).await;

    let (page, markers, roster, _) = p.agg.build(p.f.page, p.f.org).await.unwrap();
    let section = &page.groups[0];
    assert!(section.components.is_empty());
    assert_eq!(section.status, Some(OverallState::MinorDisruption));
    let card = section.summary.as_ref().expect("a card");
    assert_eq!(card.members, ns);
    assert_eq!(card.current_status, PublicComponentStatus::Degraded);
    assert_eq!(
        serde_json::to_value(section).unwrap()["member_display"],
        "hidden"
    );

    let json = serde_json::to_string(&page).unwrap();
    for name in NAMESERVERS {
        assert!(!json.contains(name), "{name} is in the page's JSON");
        assert!(markers.iter().all(|m| !m.title.contains(name)));
    }
    for member in &ns {
        assert!(
            !json.contains(&member.to_string()),
            "a hidden member's id is in the page's JSON"
        );
    }
    assert_eq!(roster.name(ns[0]), Some("DNS"));
    assert_eq!(
        reads(&page.active_incidents[0]),
        ("DNS", "DNS degraded", IncidentImpact::Degraded),
        "one of four down is below the rule"
    );
    let past: Vec<_> = page.recent_incidents.iter().map(reads).collect();
    let outage = ("DNS", "DNS down", IncidentImpact::MajorOutage);
    let below = ("DNS", "DNS degraded", IncidentImpact::Degraded);
    assert_eq!(
        past,
        [below, outage, outage, outage, outage, below],
        "the open one, the four that were down together, the one that was down alone"
    );
    assert!(
        p.agg
            .component_history(p.f.page, p.f.org, ns[0], 30)
            .await
            .is_err(),
        "a hidden member has no history of its own on the page"
    );

    for member in [ns[0], ns[2], ns[3]] {
        p.fails(member, CheckStatus::Down).await;
    }
    let page = p.build().await;
    assert_eq!(page.groups[0].status, Some(OverallState::MajorOutage));
    assert_eq!(page.active_incidents.len(), 4);
    assert!(page.active_incidents.iter().all(|i| reads(i) == outage));
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn planned_work_on_hidden_members_names_their_heading_once() {
    let Some(p) = Page::new().await else {
        return;
    };
    let (_, ns) = p
        .section_as("DNS", EVERY, &NAMESERVERS, MemberDisplay::Hidden)
        .await;
    let www = p.f.monitor("www", None).await;
    p.f.by_hand(www, Some("Website")).await;
    for (title, from, until) in [("Resolver upgrade", -1, 1), ("Last week", -30, -28)] {
        let window: Uuid = sqlx::query_scalar(
            "INSERT INTO maintenance_windows (org_id, title, starts_at, ends_at) \
             VALUES ($1, $2, now() + make_interval(hours => $3), \
                     now() + make_interval(hours => $4)) RETURNING id",
        )
        .bind(p.f.org.0)
        .bind(title)
        .bind(from)
        .bind(until)
        .fetch_one(&p.f.pool)
        .await
        .unwrap();
        for target in [ns[0], ns[1], www] {
            sqlx::query(
                "INSERT INTO maintenance_window_components (org_id, maintenance_id, target_id) \
                 VALUES ($1, $2, $3)",
            )
            .bind(p.f.org.0)
            .bind(window)
            .bind(target)
            .execute(&p.f.pool)
            .await
            .unwrap();
        }
    }

    let page = p.build().await;
    assert_eq!(
        page.active_maintenance[0].affected_component_names,
        ["DNS", "Website"]
    );
    assert_eq!(
        page.recent_maintenance[0].affected_component_names,
        ["DNS", "Website"]
    );

    let (source, at) = p.source().await;
    let listed = source
        .list_maintenance(
            at,
            uptimepage::public_status::MaintenanceListQuery {
                limit: 10,
                cursor: None,
                ended_only: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(listed.items[0].affected_component_names, ["DNS", "Website"]);
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn a_hidden_members_detail_link_is_off_the_page() {
    let Some(p) = Page::new().await else {
        return;
    };
    let (group, ns) = p
        .section_as("DNS", EVERY, &NAMESERVERS, MemberDisplay::Collapsed)
        .await;
    let shares = PgMonitorShareStore::new(p.f.pool.clone(), None);
    let new = NewMonitorShare {
        label: None,
        expires_at: None,
    };
    let created = shares
        .create(p.f.org, ns[0], new, None, Some(i64::MAX), Some(i64::MAX))
        .await
        .unwrap();
    let CreateShareOutcome::Created(link) = created else {
        panic!("a share: {created:?}");
    };
    sqlx::query(
        "UPDATE status_page_components SET detail_link_enabled = true, share_id = $3 \
         WHERE status_page_id = $1 AND target_id = $2",
    )
    .bind(p.f.page.0)
    .bind(ns[0])
    .bind(link.share.id.0)
    .execute(&p.f.pool)
    .await
    .unwrap();
    let on_page = || async {
        let found = p.f.pages.page_for_share(p.f.org, link.share.id).await;
        found.unwrap().map(|page| page.id)
    };

    assert_eq!(on_page().await, Some(p.f.page));
    assert!(p.build().await.groups[0].components[0].detail_url.is_some());

    p.display(group, MemberDisplay::Hidden).await;
    assert_eq!(on_page().await, None);

    p.display(group, MemberDisplay::Shown).await;
    assert_eq!(
        on_page().await,
        Some(p.f.page),
        "the link comes back with the row"
    );
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn an_incident_older_than_the_strip_reads_by_the_rule_too() {
    let Some(p) = Page::new().await else {
        return;
    };
    let (group, ns) = p
        .section_as("DNS", EVERY, &NAMESERVERS, MemberDisplay::Hidden)
        .await;
    sqlx::query("UPDATE targets SET created_at = now() - interval '200 days' WHERE id = ANY($1)")
        .bind(&ns)
        .execute(&p.f.pool)
        .await
        .unwrap();
    let days = 24.0;
    p.was_down(ns[0], 100.0 * days, 100.0 * days - 1.0).await;
    for member in &ns {
        p.was_down(*member, 120.0 * days, 120.0 * days - 1.0).await;
    }
    let ids: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM incidents WHERE org_id = $1 ORDER BY started_at DESC")
            .bind(p.f.org.0)
            .fetch_all(&p.f.pool)
            .await
            .unwrap();

    let (source, at) = p.source().await;
    let alone = source.incident_by_id(at, ids[0]).await.unwrap();
    assert_eq!(
        reads(&alone),
        ("DNS", "DNS degraded", IncidentImpact::Degraded)
    );
    let together = source.incident_by_id(at, ids[1]).await.unwrap();
    assert_eq!(
        reads(&together),
        ("DNS", "DNS down", IncidentImpact::MajorOutage)
    );

    let late = p.f.monitor("ns5", Some(group)).await;
    p.checked(&[late], Utc::now() - chrono::Duration::hours(1))
        .await;
    let (source, at) = p.source().await;
    let together = source.incident_by_id(at, ids[1]).await.unwrap();
    assert_eq!(
        together.impact,
        IncidentImpact::MajorOutage,
        "a monitor created since was not there to hold the group up"
    );
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn a_hidden_member_leaves_the_page_under_its_heading() {
    let Some(p) = Page::new().await else {
        return;
    };
    let (group, ns) = p
        .section_as("DNS", EVERY, &NAMESERVERS, MemberDisplay::Hidden)
        .await;
    p.was_down(ns[0], 30.0, 29.0).await;
    p.was_down(ns[1], 20.0, 19.0).await;
    let section: Uuid = sqlx::query_scalar(
        "SELECT id FROM status_page_sections WHERE status_page_id = $1 AND group_id = $2",
    )
    .bind(p.f.page.0)
    .bind(group)
    .fetch_one(&p.f.pool)
    .await
    .unwrap();
    page_sections::remove(&p.f.pool, p.f.org, p.f.page.0, section, None)
        .await
        .unwrap();

    let kept: Vec<String> = sqlx::query_scalar(
        "SELECT component_name FROM incident_status_pages WHERE status_page_id = $1",
    )
    .bind(p.f.page.0)
    .fetch_all(&p.f.pool)
    .await
    .unwrap();
    assert_eq!(kept, ["DNS", "DNS"]);
    let page = p.build().await;
    let past: Vec<_> = page.recent_incidents.iter().map(reads).collect();
    let own = ("DNS", "DNS down", IncidentImpact::MajorOutage);
    assert_eq!(past, [own, own], "history keeps the name the page gave it");
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn a_hidden_member_that_leaves_its_group_stays_under_the_heading() {
    let Some(p) = Page::new().await else {
        return;
    };
    let (_, ns) = p
        .section_as("DNS", EVERY, &NAMESERVERS, MemberDisplay::Hidden)
        .await;
    p.was_down(ns[0], 30.0, 29.0).await;
    p.was_down(ns[1], 20.0, 19.0).await;
    p.f.move_to(ns[0], None).await;
    p.f.targets
        .set_group(p.f.org, &[ns[1]], None, None, WriteCaps::UNLIMITED)
        .await
        .unwrap();

    let kept: Vec<String> = sqlx::query_scalar(
        "SELECT component_name FROM incident_status_pages WHERE status_page_id = $1",
    )
    .bind(p.f.page.0)
    .fetch_all(&p.f.pool)
    .await
    .unwrap();
    assert_eq!(kept, ["DNS", "DNS"], "by either way out of the group");
}
