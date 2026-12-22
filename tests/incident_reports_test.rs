//! `/incidents/reports` against Postgres: its numbers, and that each count
//! opens a list of exactly that many incidents.

use crate::common;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use regex::Regex;
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

use uptimepage::domain::{IncidentMetrics, OrgId, TrendStep, UserId};
use uptimepage::storage::{IncidentOpsStore, PgIncidentOpsStore, create_org_with_owner};

const MINUTE: i64 = 60;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

struct Fixture {
    pool: PgPool,
    org: OrgId,
    user: UserId,
}

/// An incident closed `lasted` seconds after it opened `ago` seconds ago.
#[derive(Default)]
struct Seed<'a> {
    target: Option<Uuid>,
    group: Option<Uuid>,
    member_of: Option<Uuid>,
    waited: bool,
    severity: Option<&'a str>,
    error: Option<&'a str>,
}

impl Fixture {
    async fn new() -> Option<Self> {
        let pool = common::pg_pool_from_env().await?;
        let user = common::make_user(&pool, "increport").await;
        let org = create_org_with_owner(&pool, user, &common::unique_slug("increport"), "O")
            .await
            .unwrap()
            .unwrap()
            .id;
        Some(Self { pool, org, user })
    }

    async fn aged(self, days: i64) -> Self {
        sqlx::query(
            "UPDATE organizations SET created_at = now() - $2 * interval '1 day' WHERE id = $1",
        )
        .bind(self.org.0)
        .bind(days as f64)
        .execute(&self.pool)
        .await
        .unwrap();
        self
    }

    async fn monitor(&self, name: &str) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO targets (org_id, name, check_spec, interval_secs) \
             VALUES ($1, $2, '{}'::jsonb, 30) RETURNING id",
        )
        .bind(self.org.0)
        .bind(name)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn incident(&self, ago: i64, lasted: i64, seed: Seed<'_>) -> Uuid {
        let origin = if seed.group.is_some() {
            "group"
        } else {
            "monitor"
        };
        sqlx::query_scalar(
            "INSERT INTO incidents \
                 (org_id, target_id, group_id, group_incident_id, group_member_seq, \
                  group_waiting_since, origin, severity, error_sample, status_at_start, state, \
                  started_at, ended_at) \
             VALUES ($1, $2, $3, $4, CASE WHEN $4::uuid IS NOT NULL THEN 1 END, \
                     CASE WHEN $5 THEN now() END, $6, $7, $8, 'down', 'resolved', \
                     now() - $9 * interval '1 second', \
                     now() - ($9 - $10) * interval '1 second') \
             RETURNING id",
        )
        .bind(self.org.0)
        .bind(seed.target)
        .bind(seed.group)
        .bind(seed.member_of)
        .bind(seed.waited)
        .bind(origin)
        .bind(seed.severity.unwrap_or("major"))
        .bind(seed.error)
        .bind(ago as f64)
        .bind(lasted as f64)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn metrics(&self, days: u32) -> IncidentMetrics {
        PgIncidentOpsStore::new(self.pool.clone())
            .metrics(self.org, days)
            .await
            .unwrap()
    }

    async fn app(&self) -> Router {
        common::with_session(
            common::build_saas_router_with_pg_cfg(self.pool.clone(), |_| {}).await,
            self.user,
            Some(self.org),
            Some("increport-session"),
        )
    }
}

async fn html(app: &Router, path: &str) -> String {
    let resp = app
        .clone()
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{path}");
    common::body_text(resp).await
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn medians_hold_still_when_one_outage_runs_long() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let f = f.aged(100).await;
    let (site, nightly) = (f.monitor("site").await, f.monitor("nightly").await);
    let on = |target| Seed {
        target: Some(target),
        ..Default::default()
    };
    for (days_ago, lasted) in [
        (20, 2 * MINUTE),
        (19, 2 * MINUTE),
        (18, 14 * MINUTE),
        (17, 14 * MINUTE),
    ] {
        f.incident(days_ago * DAY, lasted, on(site)).await;
    }
    let longest = f.incident(5 * DAY, 22 * HOUR, on(nightly)).await;
    f.incident(40 * DAY, HOUR, on(site)).await;

    let m = f.metrics(30).await;
    assert_eq!(m.total, 5);
    let secs = |v: Option<f64>| v.unwrap().round() as i64;
    assert_eq!(secs(m.mttr_median_secs), 14 * MINUTE);
    assert_eq!(secs(m.mttr_max_secs), 22 * HOUR);
    assert_eq!(secs(m.mttr_secs), (22 * HOUR + 32 * MINUTE) / 5);
    assert_eq!(m.mttr_max_incident_id, Some(longest));
    assert_eq!((m.acknowledged, m.mtta_median_secs), (0, None));
    assert_eq!(m.mtta_max_incident_id, None);

    assert_eq!(m.downtime_secs as i64, 22 * HOUR + 32 * MINUTE);
    let previous = m.previous.expect("the org is older than both windows");
    assert_eq!(
        (previous.total, previous.downtime_secs as i64),
        (1, HOUR),
        "only the window before this one"
    );

    let by_downtime: Vec<_> = m
        .top_monitors_by_downtime
        .iter()
        .map(|t| (t.name.as_str(), t.count))
        .collect();
    assert_eq!(by_downtime, [("nightly", 1), ("site", 4)]);
    assert_eq!(m.top_monitors[0].name, "site");

    assert_eq!(m.trend_step, TrendStep::Day);
    assert_eq!(m.trend.iter().map(|b| b.count).sum::<u64>(), 5);
    let quarter = f.metrics(90).await;
    assert_eq!(quarter.trend_step, TrendStep::Week);
    assert_eq!(quarter.trend.iter().map(|b| b.count).sum::<u64>(), 6);
    assert_eq!(quarter.previous, None, "the org did not exist that long");
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn downtime_counts_only_the_part_inside_the_window() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let f = f.aged(100).await;
    let monitor = f.monitor("carried-over").await;
    f.incident(
        8 * DAY,
        2 * DAY,
        Seed {
            target: Some(monitor),
            ..Default::default()
        },
    )
    .await;

    let m = f.metrics(7).await;
    assert_eq!(m.total, 0);
    let close = |got: u64, want: i64| (got as i64 - want).abs() <= 5;
    assert!(close(m.downtime_secs, DAY), "{}", m.downtime_secs);
    let previous = m.previous.unwrap();
    assert_eq!(previous.total, 1);
    assert!(close(previous.downtime_secs, DAY), "{previous:?}");
    let [only] = &m.top_monitors_by_downtime[..] else {
        panic!("{:?}", m.top_monitors_by_downtime);
    };
    assert_eq!((only.name.as_str(), only.count), ("carried-over", 0));
    assert!(m.top_monitors.is_empty());
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn every_count_on_the_report_opens_that_many_incidents() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let (api, gone) = (f.monitor("api").await, f.monitor("gone").await);
    let group: Uuid = sqlx::query_scalar(
        "INSERT INTO monitor_groups (org_id, name, alert_as_one) VALUES ($1, 'edge', true) \
         RETURNING id",
    )
    .bind(f.org.0)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let on = |target, severity, error| Seed {
        target: Some(target),
        severity: Some(severity),
        error: Some(error),
        ..Default::default()
    };
    f.incident(3 * DAY, HOUR, on(api, "major", "connect timeout"))
        .await;
    f.incident(4 * DAY, HOUR, on(api, "minor", "unexpected status 503"))
        .await;
    f.incident(5 * DAY, HOUR, on(gone, "critical", "no response"))
        .await;
    f.incident(50 * DAY, HOUR, on(api, "major", "connect timeout"))
        .await;
    let together = f
        .incident(
            6 * DAY,
            HOUR,
            Seed {
                group: Some(group),
                ..Default::default()
            },
        )
        .await;
    f.incident(
        6 * DAY,
        HOUR,
        Seed {
            member_of: Some(together),
            ..on(api, "major", "connect timeout")
        },
    )
    .await;
    f.incident(
        7 * DAY,
        HOUR,
        Seed {
            waited: true,
            ..on(api, "major", "connect timeout")
        },
    )
    .await;
    sqlx::query("DELETE FROM targets WHERE id = $1")
        .bind(gone)
        .execute(&f.pool)
        .await
        .unwrap();

    let app = f.app().await;
    let report = html(&app, "/incidents/reports?window_days=30").await;
    let link = Regex::new(
        r#"(?s)<a href="(/incidents\?report=30[^"]*)"[^>]*>(?:\s*<span class="[^"]*">[^<]*</span>\s*<span class="report-row__count">)?(\d+)<"#,
    )
    .unwrap();
    let shown = Regex::new(r#"monitors-subhead__mono">(\d+)<"#).unwrap();
    let mut followed = Vec::new();
    for c in link.captures_iter(&report) {
        let path = c[1].replace("&amp;", "&").replace("&#38;", "&");
        let list = html(&app, &path).await;
        assert_eq!(&shown.captures(&list).unwrap()[1], &c[2], "{path}");
        followed.push(path);
    }
    for filter in [
        "report=30",
        "severity=critical",
        "state=resolved",
        "cause=timeout",
        "cause=http_5xx",
        &format!("monitor={api}"),
        &format!("monitor={gone}"),
    ] {
        assert!(
            followed.iter().any(|p| p.ends_with(filter)),
            "{filter} is not on the report: {followed:?}"
        );
    }

    let list = html(&app, &format!("/incidents?report=30&monitor={gone}")).await;
    assert!(list.contains("monitor:gone"), "names a deleted monitor");
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_quiet_window_names_the_last_incident_instead_of_empty_panels() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let app = f.app().await;
    let never = html(&app, "/incidents/reports").await;
    assert!(never.contains("none before that either"), "{never}");

    let monitor = f.monitor("nightly dump").await;
    let id = f
        .incident(
            37 * DAY,
            22 * HOUR,
            Seed {
                target: Some(monitor),
                ..Default::default()
            },
        )
        .await;
    let page = html(&f.app().await, "/incidents/reports?window_days=30").await;
    assert!(page.contains("no incidents in the last 30 days"), "{page}");
    assert!(page.contains(&format!("/incidents/{id}")), "{page}");
    assert!(page.contains("lasted 22h"), "{page}");
    assert!(!page.contains("dashboard-kpi-card"), "{page}");
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_quiet_window_names_an_older_incident_still_open() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let on = |target| Seed {
        target: Some(target),
        ..Default::default()
    };
    let open = f
        .incident(40 * DAY, HOUR, on(f.monitor("slow").await))
        .await;
    f.incident(35 * DAY, HOUR, on(f.monitor("later").await))
        .await;
    sqlx::query(
        "UPDATE incidents SET state = 'acknowledged', ended_at = NULL, acknowledged_at = now(), \
             severity = 'minor', status_at_start = 'degraded' WHERE id = $1",
    )
    .bind(open)
    .execute(&f.pool)
    .await
    .unwrap();

    let app = f.app().await;
    let page = html(&app, "/incidents/reports?window_days=30").await;
    assert!(page.contains("no new incidents"), "{page}");
    assert!(page.contains(&format!("/incidents/{open}")), "{page}");

    f.incident(HOUR, MINUTE, on(f.monitor("fresh").await)).await;
    let page = html(&app, "/incidents/reports?window_days=30").await;
    assert!(page.contains("dashboard-kpi-card"), "{page}");
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn acknowledged_counts_what_the_median_covers() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let monitor = f.monitor("api").await;
    let mut ids = Vec::new();
    for days_ago in [3, 2] {
        let seed = Seed {
            target: Some(monitor),
            ..Default::default()
        };
        ids.push(f.incident(days_ago * DAY, HOUR, seed).await);
    }
    sqlx::query(
        "UPDATE incidents SET acknowledged_at = started_at + interval '5 minutes', \
             detached_at = CASE WHEN id = $2 THEN started_at END WHERE id = ANY($1)",
    )
    .bind(&ids)
    .bind(ids[1])
    .execute(&f.pool)
    .await
    .unwrap();

    let m = f.metrics(30).await;
    assert_eq!((m.total, m.acknowledged), (2, 1));
    assert_eq!(m.mtta_median_secs.map(f64::round), Some(300.0));
    assert_eq!(m.mtta_max_incident_id, Some(ids[0]));
}
