//! A monitor group shown on a status page as a live section, against Postgres:
//! rows follow the group, the cap leaves members off, leaving revokes detail
//! links, reorder keeps a section together, and the page groups by key.

use crate::common;

use std::time::Duration;

use sqlx::PgPool;
use url::Url;
use uuid::Uuid;

use uptimepage::domain::{
    CheckSpec, ExpectedStatus, MonitorShareId, NewMonitorGroup, NewMonitorShare, NewStatusPage,
    NewStatusPageComponent, NewTarget, OrgId, OverallState, StatusPageComponentUpdate,
    StatusPageId, TargetUpdate, WriteCaps, WriteSource,
};
use uptimepage::error::{AppError, codes};
use uptimepage::storage::page_sections::{self, NewSection};
use uptimepage::storage::{
    CreateShareOutcome, MonitorGroupStore, MonitorShareStore, PgMonitorGroupStore,
    PgMonitorShareStore, PgStatusPageStore, PostgresTargetStore, StatusPageStore, TargetStore,
    create_org_with_owner,
};

/// `group` as a section with its own name for a heading and every member shown.
pub(crate) fn plain(group: Uuid) -> NewSection {
    NewSection {
        group,
        ..Default::default()
    }
}

pub(crate) struct Fixture {
    pub(crate) pool: PgPool,
    pub(crate) org: OrgId,
    pub(crate) targets: PostgresTargetStore,
    pub(crate) groups: PgMonitorGroupStore,
    pub(crate) pages: PgStatusPageStore,
    pub(crate) page: StatusPageId,
}

impl Fixture {
    pub(crate) async fn new() -> Option<Self> {
        Some(Self::on(common::pg_pool_from_env().await?).await)
    }

    /// An org with one enabled page, in the database behind `pool`.
    pub(crate) async fn on(pool: PgPool) -> Self {
        let user = common::make_user(&pool, "sec").await;
        let org = create_org_with_owner(&pool, user, &common::unique_slug("sec"), "Co")
            .await
            .unwrap()
            .unwrap()
            .id;
        let pages = PgStatusPageStore::new(pool.clone());
        let page = pages
            .create(
                org,
                NewStatusPage {
                    access: None,
                    slug: common::unique_slug("secpage"),
                    name: "Status".into(),
                    enabled: true,
                },
                WriteSource::Ui,
                i64::MAX,
                None,
            )
            .await
            .unwrap()
            .unwrap()
            .id;
        Self {
            targets: PostgresTargetStore::from_pool(pool.clone(), None),
            groups: PgMonitorGroupStore::new(pool.clone()),
            pages,
            pool,
            org,
            page,
        }
    }

    pub(crate) async fn group(&self, name: &str) -> Uuid {
        self.groups
            .create(
                self.org,
                NewMonitorGroup::named(name),
                WriteSource::Ui,
                None,
                i64::MAX,
            )
            .await
            .unwrap()
            .id
    }

    pub(crate) async fn monitor(&self, name: &str, group: Option<Uuid>) -> Uuid {
        let new = NewTarget {
            name: name.into(),
            check: CheckSpec::Http(common::default_http_check(
                Url::parse("https://example.com/").unwrap(),
                ExpectedStatus::Exact(200),
            )),
            interval: Duration::from_secs(60),
            enabled: true,
            tags: vec![],
            alerts: Default::default(),
            region_policy: Default::default(),
            alert_confirmations: 1,
            notify_recovery: true,
            renotify_interval_secs: 3600,
            recovery_period_secs: None,
            group_name: None,
            group_id: group,
            owner_user_id: None,
            regions: None,
        };
        self.targets
            .create(self.org, new, WriteSource::Ui, None, WriteCaps::UNLIMITED)
            .await
            .unwrap()
            .id
    }

    pub(crate) async fn by_hand(&self, target: Uuid, public_name: Option<&str>) {
        self.pages
            .add_component(
                self.org,
                self.page,
                NewStatusPageComponent {
                    target_id: target,
                    public_name: public_name.map(str::to_owned),
                    public_description: None,
                    public_group: None,
                    sort_order: 0,
                    detail_link_enabled: false,
                },
                i64::MAX,
                None,
            )
            .await
            .unwrap();
    }

    async fn rows(&self) -> Vec<(Uuid, Option<Uuid>, Option<String>)> {
        self.pages
            .list_components(self.org, self.page)
            .await
            .unwrap()
            .into_iter()
            .map(|c| (c.target_id, c.section_id, c.public_name))
            .collect()
    }

    pub(crate) async fn move_to(&self, target: Uuid, group: Option<Uuid>) {
        self.targets
            .update(
                self.org,
                target,
                TargetUpdate {
                    group_id: Some(group),
                    ..Default::default()
                },
                Some(WriteSource::Ui),
                None,
                WriteCaps::UNLIMITED,
            )
            .await
            .unwrap()
            .expect("monitor");
    }
}

fn on_page(rows: &[(Uuid, Option<Uuid>, Option<String>)], target: Uuid) -> bool {
    rows.iter().any(|(t, _, _)| *t == target)
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_section_mirrors_its_group_on_the_page() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let dns = f.group("example.com DNS").await;
    let ns = f.monitor("NS", Some(dns)).await;
    let a = f.monitor("A", Some(dns)).await;
    let mx = f.monitor("MX", Some(dns)).await;
    let web = f.monitor("web", None).await;
    f.by_hand(mx, Some("Mail")).await;
    f.by_hand(web, None).await;

    let (section, change) = page_sections::add(
        &f.pool,
        f.org,
        f.page.0,
        NewSection {
            heading: Some("DNS".into()),
            ..plain(dns)
        },
        i64::MAX,
        None,
    )
    .await
    .unwrap();
    assert!(change.pages.contains(&f.page.0));
    let rows = f.rows().await;
    for member in [ns, a, mx] {
        let row = rows.iter().find(|r| r.0 == member).expect("member on page");
        assert_eq!(row.1, Some(section));
    }
    let mx_row = rows.iter().find(|r| r.0 == mx).unwrap();
    assert_eq!(
        mx_row.2.as_deref(),
        Some("Mail"),
        "a hand-added row keeps its settings"
    );
    assert_eq!(rows.iter().find(|r| r.0 == web).unwrap().1, None);

    let txt = f.monitor("TXT", Some(dns)).await;
    assert!(on_page(&f.rows().await, txt), "a new member joins the page");

    f.move_to(a, None).await;
    assert!(
        !on_page(&f.rows().await, a),
        "a member that leaves drops off"
    );

    f.targets
        .set_group(
            f.org,
            &[web],
            Some("example.com DNS"),
            None,
            WriteCaps::UNLIMITED,
        )
        .await
        .unwrap();
    let rows = f.rows().await;
    assert_eq!(
        rows.iter().find(|r| r.0 == web).unwrap().1,
        Some(section),
        "a monitor on the page by hand moves into the section"
    );

    let refused = f
        .pages
        .remove_component(f.org, f.page, ns, None)
        .await
        .unwrap_err();
    assert!(
        matches!(
            refused,
            AppError::Conflict {
                code: codes::SECTION_MEMBER,
                ..
            }
        ),
        "{refused:?}"
    );

    let listed = page_sections::list(&f.pool, f.org, f.page.0).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].members.len(), 4);
    assert_eq!(listed[0].heading.as_deref(), Some("DNS"));

    let edit = |edit| page_sections::update(&f.pool, f.org, f.page.0, section, edit, None);
    edit(page_sections::SectionEdit::default()).await.unwrap();
    edit(page_sections::SectionEdit {
        heading: Some(listed[0].heading.clone()),
        member_display: Some(listed[0].member_display),
    })
    .await
    .unwrap();
    assert!(
        page_sections::update(
            &f.pool,
            f.org,
            f.page.0,
            Uuid::now_v7(),
            page_sections::SectionEdit::default(),
            None
        )
        .await
        .is_err_and(|e| matches!(e, AppError::NotFound { .. })),
        "an edit that names nothing still needs its section"
    );
    edit(page_sections::SectionEdit {
        heading: Some(listed[0].heading.clone()),
        member_display: Some(uptimepage::domain::MemberDisplay::Collapsed),
    })
    .await
    .unwrap();
    let changes: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT metadata FROM org_audit_log \
         WHERE org_id = $1 AND action = 'status_page.section_updated'",
    )
    .bind(f.org.0)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(changes.len(), 1, "only an edit that changes something");
    assert_eq!(changes[0]["member_display"], "collapsed");
    assert!(
        changes[0].get("heading").is_none(),
        "a field left as it was is no change: {}",
        changes[0]
    );

    page_sections::remove(&f.pool, f.org, f.page.0, section, None)
        .await
        .unwrap();
    let rows = f.rows().await;
    assert!(
        rows.is_empty(),
        "every member leaves with the section: {rows:?}"
    );
    let audits: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM org_audit_log WHERE org_id = $1 AND action LIKE 'status_page.section%' \
         ORDER BY occurred_at, id",
    )
    .bind(f.org.0)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        audits,
        [
            "status_page.section_added",
            "status_page.section_updated",
            "status_page.section_removed"
        ]
    );
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn deleting_the_group_takes_its_rows_off_every_page() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let dns = f.group("DNS").await;
    let ns = f.monitor("NS", Some(dns)).await;
    let other = f.monitor("other", None).await;
    f.by_hand(other, None).await;
    page_sections::add(&f.pool, f.org, f.page.0, plain(dns), i64::MAX, None)
        .await
        .unwrap();
    assert!(on_page(&f.rows().await, ns));

    let deleted = f.groups.delete(f.org, dns, None).await.unwrap().unwrap();
    assert_eq!(deleted.pages, vec![f.page]);
    let rows = f.rows().await;
    assert!(!on_page(&rows, ns));
    assert!(on_page(&rows, other), "rows outside the section stay");
    assert!(
        page_sections::list(&f.pool, f.org, f.page.0)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn only_the_pages_showing_a_group_are_found_for_it() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let dns = f.group("DNS").await;
    let web = f.group("Web").await;
    page_sections::add(&f.pool, f.org, f.page.0, plain(dns), i64::MAX, None)
        .await
        .unwrap();

    assert_eq!(
        f.pages.pages_for_group(f.org, dns).await.unwrap(),
        vec![f.page]
    );
    assert!(
        f.pages
            .pages_for_group(f.org, web)
            .await
            .unwrap()
            .is_empty()
    );
    let stranger = OrgId(Uuid::now_v7());
    assert!(
        f.pages
            .pages_for_group(stranger, dns)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_group_mails_only_through_a_served_page_with_a_confirmed_email_subscriber() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let dns = f.group("DNS").await;
    let web = f.group("Web").await;
    page_sections::add(&f.pool, f.org, f.page.0, plain(dns), i64::MAX, None)
        .await
        .unwrap();
    let mails = async |org, group| {
        page_sections::mails_subscribers(&f.pool, org, group)
            .await
            .unwrap()
    };
    assert!(!mails(f.org, dns).await, "nobody has subscribed");

    sqlx::query(
        "INSERT INTO status_page_subscribers (status_page_id, org_id, channel, target, verified_at) \
         VALUES ($1, $2, 'email', 'reader@example.com', now())",
    )
    .bind(f.page.0)
    .bind(f.org.0)
    .execute(&f.pool)
    .await
    .unwrap();
    assert!(mails(f.org, dns).await);
    assert!(!mails(f.org, web).await, "no page shows this group");
    assert!(!mails(OrgId(Uuid::now_v7()), dns).await);

    sqlx::query("UPDATE status_pages SET plan_hold_at = now() WHERE id = $1")
        .bind(f.page.0)
        .execute(&f.pool)
        .await
        .unwrap();
    assert!(!mails(f.org, dns).await, "a held page mails nothing");
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn members_past_the_public_component_cap_stay_off() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let dns = f.group("DNS").await;
    for name in ["A", "B", "C"] {
        f.monitor(name, Some(dns)).await;
    }
    let (_, change) = page_sections::add(&f.pool, f.org, f.page.0, plain(dns), 2, None)
        .await
        .unwrap();
    assert_eq!(change.left_off, 1);
    let listed = page_sections::list(&f.pool, f.org, f.page.0).await.unwrap();
    assert_eq!(listed[0].members.len(), 2);
    assert_eq!(listed[0].left_off, 1);

    let later = f.monitor("D", None).await;
    f.targets
        .update(
            f.org,
            later,
            TargetUpdate {
                group_id: Some(Some(dns)),
                ..Default::default()
            },
            Some(WriteSource::Ui),
            None,
            WriteCaps {
                public_components: 2,
                ..WriteCaps::UNLIMITED
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert!(
        !on_page(&f.rows().await, later),
        "a joining member past the cap stays off, the move itself goes through"
    );
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn leaving_the_group_revokes_the_detail_link() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let dns = f.group("DNS").await;
    let ns = f.monitor("NS", Some(dns)).await;
    page_sections::add(&f.pool, f.org, f.page.0, plain(dns), i64::MAX, None)
        .await
        .unwrap();
    let shares = PgMonitorShareStore::new(f.pool.clone(), Some(common::test_cipher()));
    let CreateShareOutcome::Created(created) = shares
        .create(
            f.org,
            ns,
            NewMonitorShare {
                label: None,
                expires_at: None,
            },
            None,
            None,
            None,
        )
        .await
        .unwrap()
    else {
        panic!("share");
    };
    let share: MonitorShareId = created.share.id;
    assert!(
        f.pages
            .attach_share(f.org, f.page, ns, None, share)
            .await
            .unwrap()
    );
    f.pages
        .update_component(
            f.org,
            f.page,
            ns,
            StatusPageComponentUpdate {
                detail_link_enabled: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    f.move_to(ns, None).await;
    let revoked: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT revoked_at FROM monitor_shares WHERE id = $1")
            .bind(share.0)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert!(
        revoked.is_some(),
        "the departed member's link stops working"
    );
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn reorder_keeps_a_section_together() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let dns = f.group("DNS").await;
    let ns = f.monitor("NS", Some(dns)).await;
    let a = f.monitor("A", Some(dns)).await;
    let web = f.monitor("web", None).await;
    f.by_hand(web, None).await;
    page_sections::add(&f.pool, f.org, f.page.0, plain(dns), i64::MAX, None)
        .await
        .unwrap();
    f.pages
        .reorder_components(f.org, f.page, &[ns, web, a])
        .await
        .unwrap();
    let order: Vec<Uuid> = f.rows().await.into_iter().map(|r| r.0).collect();
    assert_eq!(order, [ns, a, web], "the section's members stay adjacent");
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn the_page_groups_rows_by_section_not_by_heading_text() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let Some(ch) = common::ch_client_from_env().await else {
        return;
    };
    let one = f.group("one").await;
    let two = f.group("two").await;
    let a = f.monitor("a", Some(one)).await;
    let b = f.monitor("b", Some(two)).await;
    let c = f.monitor("c", None).await;
    for g in [one, two] {
        page_sections::add(
            &f.pool,
            f.org,
            f.page.0,
            NewSection {
                heading: Some("Production".into()),
                ..plain(g)
            },
            i64::MAX,
            None,
        )
        .await
        .unwrap();
    }
    f.by_hand(c, None).await;
    f.pages
        .update_component(
            f.org,
            f.page,
            c,
            StatusPageComponentUpdate {
                public_group: Some(Some("Production".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    f.pages
        .reorder_components(f.org, f.page, &[a, b, c])
        .await
        .unwrap();

    let agg = uptimepage::public_status::OrgAggregator::new(
        f.pool.clone(),
        ch,
        uptimepage::public_status::AggregatorConfig::default(),
        None,
    );
    let (page, ..) = agg.build(f.page, f.org).await.unwrap();
    let groups: Vec<(Option<String>, usize, bool)> = page
        .groups
        .iter()
        .map(|g| (g.name.clone(), g.components.len(), g.status.is_some()))
        .collect();
    assert_eq!(
        groups,
        [
            (Some("Production".into()), 1, true),
            (Some("Production".into()), 1, true),
            (Some("Production".into()), 1, false),
        ]
    );
    let json = serde_json::to_value(&page.groups).unwrap();
    assert!(json[0].get("status").is_some());
    assert!(
        json[2].get("status").is_none(),
        "a hand-made heading carries no status"
    );

    sqlx::query(
        "INSERT INTO incidents \
             (org_id, target_id, started_at, status_at_start, visibility, recovering_since) \
         VALUES ($1, $2, now() - interval '5 minutes', 'down', 'public', now())",
    )
    .bind(f.org.0)
    .bind(a)
    .execute(&f.pool)
    .await
    .unwrap();
    let (page, ..) = agg.build(f.page, f.org).await.unwrap();
    let statuses: Vec<Option<OverallState>> = page.groups.iter().map(|g| g.status).collect();
    assert_eq!(
        statuses,
        [
            Some(OverallState::Recovering),
            Some(OverallState::Operational),
            None
        ],
        "a section follows the incidents on its own members"
    );
    assert_eq!(page.overall.state, OverallState::Recovering);
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn racing_moves_creates_and_section_changes_settle_consistently() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let one = f.group("one").await;
    let two = f.group("two").await;
    let mut monitors = Vec::new();
    for i in 0..6 {
        let g = if i % 2 == 0 { Some(one) } else { Some(two) };
        monitors.push(f.monitor(&format!("m{i}"), g).await);
    }
    page_sections::add(&f.pool, f.org, f.page.0, plain(one), i64::MAX, None)
        .await
        .unwrap();
    let (two_section, _) = page_sections::add(&f.pool, f.org, f.page.0, plain(two), i64::MAX, None)
        .await
        .unwrap();

    let groups = [Some(one), Some(two), None];
    let moves = monitors.iter().enumerate().map(|(i, m)| {
        let f = &f;
        async move {
            for round in 0..4 {
                f.move_to(*m, groups[(i + round) % 3]).await;
            }
        }
    });
    let creates = async {
        for i in 0..3 {
            f.monitor(&format!("new{i}"), Some(two)).await;
        }
    };
    let sections = async {
        page_sections::remove(&f.pool, f.org, f.page.0, two_section, None)
            .await
            .unwrap();
        page_sections::add(&f.pool, f.org, f.page.0, plain(two), i64::MAX, None)
            .await
            .unwrap();
    };
    let bulk = async {
        f.targets
            .set_group(
                f.org,
                &monitors[..2],
                Some("one"),
                None,
                WriteCaps::UNLIMITED,
            )
            .await
            .unwrap();
    };
    tokio::join!(futures::future::join_all(moves), creates, sections, bulk);

    let on_page: std::collections::BTreeSet<Uuid> =
        f.rows().await.into_iter().map(|r| r.0).collect();
    let shown: std::collections::BTreeSet<Uuid> = sqlx::query_scalar(
        "SELECT t.id FROM targets t JOIN status_page_sections s \
           ON s.group_id = t.group_id AND s.org_id = t.org_id \
         WHERE t.org_id = $1 AND s.status_page_id = $2",
    )
    .bind(f.org.0)
    .bind(f.page.0)
    .fetch_all(&f.pool)
    .await
    .unwrap()
    .into_iter()
    .collect();
    assert_eq!(
        on_page, shown,
        "rows are exactly the members of shown groups"
    );
}
