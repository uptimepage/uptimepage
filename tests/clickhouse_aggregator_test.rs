//! ClickHouse-backed integration tests for the public-status aggregator.
//!
//! These exercise the real `clickhouse-rs` bind/deserialize path, which unit
//! tests with in-memory stores miss. Both bugs that produced
//! `STATUS_DATA_UNAVAILABLE` in dev (UUID array bind + DateTime→i64 deser)
//! would have been caught by `build_round_trips_seeded_data` below.
//!
//! Skipped by default: requires the dev compose stack.
//!
//!     docker compose -f compose.dev.yml up -d
//!     DATABASE_URL=postgres://monitor:monitor@127.0.0.1:5432/monitor \
//!     CLICKHOUSE_URL=http://127.0.0.1:8123 \
//!       cargo nextest run --test it --run-ignored only -E 'test(/^clickhouse_aggregator_test::/)'
//!
//! Each test purges its own prefix at the start (idempotent — recovers from
//! prior crashed runs) and deletes its seeded target at the end, even on
//! panic. ClickHouse rows are left to expire via the 90-day TTL since `ALTER
//! TABLE ... DELETE` is async + expensive and our fresh UUIDs per run
//! prevent cross-test interference.

use crate::common;

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use futures::FutureExt;
use sqlx::PgPool;
use uptimepage::domain::{
    CheckResult, CheckSpec, CheckStatus, DayState, ExpectedStatus, IncidentImpact,
    MONITOR_DELETED_MESSAGE, NewMonitorShare, NewStatusPage, NewStatusPageComponent, NewTarget,
    OrgId, OverallState, PublicComponentStatus, StatusPageComponentUpdate, StatusPageId,
    WriteSource,
};
use uptimepage::public_status::{AggregatorConfig, OrgAggregator};
use uptimepage::storage::{
    ClickhouseResultSink, CreateShareOutcome, MonitorShareStore, PgMonitorShareStore,
    PgStatusPageStore, PostgresTargetStore, ResultSink, StatusPageStore, TargetStore,
};
use url::Url;
use uuid::Uuid;

use crate::common::default_http_check;

/// Publish `target_id` on a fresh enabled page and return the page id, so the
/// page-keyed aggregator has a component set to filter on.
async fn seed_page_with_target(pool: &PgPool, org: OrgId, target_id: Uuid) -> StatusPageId {
    let store = PgStatusPageStore::new(pool.clone());
    let slug = format!("aggpage{}", Uuid::now_v7().simple());
    let slug = slug[..slug.len().min(30)].to_string();
    let page = store
        .create(
            org,
            NewStatusPage {
                access: None,
                slug,
                name: "Agg".into(),
                enabled: true,
            },
            WriteSource::Ui,
            i64::MAX,
            None,
        )
        .await
        .expect("create page")
        .expect("within page cap");
    store
        .add_component(
            org,
            page.id,
            NewStatusPageComponent {
                target_id,
                public_name: None,
                public_description: None,
                public_group: None,
                sort_order: 0,
                detail_link_enabled: false,
            },
            i64::MAX,
            None,
        )
        .await
        .expect("add component");
    page.id
}

async fn seed_org(pool: &sqlx::PgPool, prefix: &str) -> uptimepage::domain::OrgId {
    let slug = format!("{prefix}-{}", Uuid::now_v7().simple());
    let slug = &slug[..slug.len().min(30)];
    let (id,): (Uuid,) = sqlx::query_as(
        "WITH a AS (INSERT INTO accounts DEFAULT VALUES RETURNING id) \
         INSERT INTO organizations (slug, name, account_id) \
         SELECT $1, 'Agg Test', a.id FROM a RETURNING id",
    )
    .bind(slug)
    .fetch_one(pool)
    .await
    .expect("insert agg-test org");
    uptimepage::domain::OrgId(id)
}

fn public_target(name: &str) -> NewTarget {
    let url = Url::parse("https://example.com/").unwrap();
    NewTarget {
        name: name.into(),
        check: CheckSpec::Http(default_http_check(url, ExpectedStatus::Exact(200))),
        interval: Duration::from_secs(30),
        enabled: true,
        tags: vec![],
        alerts: Default::default(),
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

fn ok_result(target_id: Uuid, org_id: Uuid, ts: chrono::DateTime<Utc>) -> CheckResult {
    CheckResult {
        target_id,
        org_id,
        timestamp: ts,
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
    }
}

/// Best-effort cleanup of leftover rows from prior runs. Scoped to a prefix
/// so parallel tests with different prefixes don't fight. Cascades to
/// incidents and maintenance_window_components via FK.
async fn purge_prefix(pool: &PgPool, prefix: &str) {
    let _ = sqlx::query("DELETE FROM targets WHERE name LIKE $1")
        .bind(format!("{prefix}%"))
        .execute(pool)
        .await;
}

async fn delete_target(pool: &PgPool, id: Uuid) {
    let _ = sqlx::query("DELETE FROM targets WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await;
}

/// Runs `f` and always cleans up `target_id` from PG, even if `f` panics.
/// Re-raises the panic afterwards so the test still fails loudly.
async fn with_cleanup<F>(pool: &PgPool, target_id: Uuid, f: F)
where
    F: std::future::Future<Output = ()>,
{
    let result = AssertUnwindSafe(f).catch_unwind().await;
    delete_target(pool, target_id).await;
    if let Err(p) = result {
        std::panic::resume_unwind(p);
    }
}

#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL — run via `docker compose -f compose.dev.yml up -d` then `cargo test -- --ignored`"]
async fn rendered_groups_follow_the_stored_order() {
    let Some(pool) = common::pg_pool_from_env().await else {
        eprintln!("skipped: DATABASE_URL not set");
        return;
    };
    let Some(ch) = common::ch_client_from_env().await else {
        eprintln!("skipped: CLICKHOUSE_URL not set");
        return;
    };

    let org_id = seed_org(&pool, "agg-order").await;
    let store = Arc::new(PostgresTargetStore::from_pool(pool.clone(), None));
    let pages = PgStatusPageStore::new(pool.clone());
    let mut ids = Vec::new();
    for name in ["ns1", "site", "notes"] {
        let unique = format!("agg-test-{name}-{}", Uuid::now_v7());
        let target = store
            .create(
                org_id,
                public_target(&unique),
                WriteSource::Ui,
                None,
                uptimepage::domain::WriteCaps::UNLIMITED,
            )
            .await
            .expect("create public target");
        ids.push(target.id);
    }
    let (ns1, site, notes) = (ids[0], ids[1], ids[2]);

    let page_id = seed_page_with_target(&pool, org_id, ns1).await;
    for (target_id, group) in [(site, Some("NQUARE")), (notes, None)] {
        pages
            .add_component(
                org_id,
                page_id,
                NewStatusPageComponent {
                    target_id,
                    public_name: None,
                    public_description: None,
                    public_group: group.map(str::to_owned),
                    sort_order: 0,
                    detail_link_enabled: false,
                },
                i64::MAX,
                None,
            )
            .await
            .expect("add component");
    }
    pages
        .update_component(
            org_id,
            page_id,
            ns1,
            StatusPageComponentUpdate {
                public_group: Some(Some("DNS".into())),
                ..Default::default()
            },
        )
        .await
        .expect("group ns1");
    pages
        .reorder_components(org_id, page_id, &[notes, site, ns1])
        .await
        .expect("reorder");

    let agg = OrgAggregator::new(pool.clone(), ch, AggregatorConfig::default(), None);
    let (page, _markers, _names, _hidden) =
        agg.build(page_id, org_id).await.expect("aggregator build");

    let rendered: Vec<Option<String>> = page.groups.iter().map(|g| g.name.clone()).collect();
    assert_eq!(
        rendered,
        vec![None, Some("NQUARE".into()), Some("DNS".into())],
        "ungrouped first, then the groups in dragged order"
    );

    for target_id in ids {
        delete_target(&pool, target_id).await;
    }
}

/// A public incident outlives its monitor on the page that showed it: still
/// listed under the name the page gave the monitor, and closed by the update
/// that says monitoring was removed rather than that anything recovered.
#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL — run via `docker compose -f compose.dev.yml up -d` then `cargo test -- --ignored`"]
async fn a_deleted_monitors_incident_stays_on_its_page() {
    let Some(pool) = common::pg_pool_from_env().await else {
        eprintln!("skipped: DATABASE_URL not set");
        return;
    };
    let Some(ch) = common::ch_client_from_env().await else {
        eprintln!("skipped: CLICKHOUSE_URL not set");
        return;
    };
    purge_prefix(&pool, "agg-gone-").await;

    let org_id = seed_org(&pool, "agg-del").await;
    let store = PostgresTargetStore::from_pool(pool.clone(), None);
    let target = store
        .create(
            org_id,
            public_target(&format!("agg-gone-{}", Uuid::now_v7())),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .expect("create target");
    let page_id = seed_page_with_target(&pool, org_id, target.id).await;
    sqlx::query("UPDATE status_page_components SET public_name = 'API' WHERE status_page_id = $1")
        .bind(page_id.0)
        .execute(&pool)
        .await
        .unwrap();
    let incident: Uuid = sqlx::query_scalar(
        "INSERT INTO incidents (org_id, target_id, started_at, status_at_start, visibility) \
         VALUES ($1, $2, now() - interval '1 hour', 'down', 'public') RETURNING id",
    )
    .bind(org_id.0)
    .bind(target.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(store.delete(org_id, target.id, None).await.unwrap());

    let agg = OrgAggregator::new(pool.clone(), ch, AggregatorConfig::default(), None);
    let (page, _markers, _names, _hidden) = agg.build(page_id, org_id).await.expect("build");
    assert!(page.active_incidents.is_empty(), "closed with its monitor");
    let shown = page
        .recent_incidents
        .iter()
        .find(|i| i.id == incident)
        .expect("still on the page");
    assert_eq!(shown.component_name, "API");
    assert!(shown.title.contains("API"), "{}", shown.title);
    assert_eq!(
        shown.updates.last().map(|u| u.message.as_str()),
        Some(MONITOR_DELETED_MESSAGE)
    );
}

/// Exercises the history-strip `has(?, target_id)` query site and the
/// `DateTime → i64` deserialization in its `SELECT`. Either bug breaks this
/// test with a 503-equivalent error.
#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL — run via `docker compose -f compose.dev.yml up -d` then `cargo test -- --ignored`"]
async fn build_round_trips_seeded_data() {
    let Some(pool) = common::pg_pool_from_env().await else {
        eprintln!("skipped: DATABASE_URL not set");
        return;
    };
    let Some(ch) = common::ch_client_from_env().await else {
        eprintln!("skipped: CLICKHOUSE_URL not set");
        return;
    };

    purge_prefix(&pool, "agg-test-").await;

    let org_id = seed_org(&pool, "agg-a").await;
    let unique = format!("agg-test-{}", Uuid::now_v7());
    let store = Arc::new(PostgresTargetStore::from_pool(pool.clone(), None));
    let target = store
        .create(
            org_id,
            public_target(&unique),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .expect("create public target");
    let target_id = target.id;
    let pool_for_cleanup = pool.clone();

    with_cleanup(&pool_for_cleanup, target_id, async move {
        let sink = ClickhouseResultSink::new(
            ch.clone(),
            "default".into(),
            "default".into(),
            uptimepage::storage::OrgTtlDays::new(),
        );
        let now = Utc::now();
        let rows: Vec<CheckResult> = (0..5)
            .map(|i| ok_result(target_id, org_id.0, now - chrono::Duration::seconds(i * 30)))
            .collect();
        sink.write_batch(&rows).await.expect("ch insert");

        let page_id = seed_page_with_target(&pool, org_id, target_id).await;
        let agg = OrgAggregator::new(pool, ch, AggregatorConfig::default(), None);
        let (page, _markers, _names, _hidden) =
            agg.build(page_id, org_id).await.expect("aggregator build");

        let component = page
            .groups
            .iter()
            .flat_map(|g| &g.components)
            .find(|c| c.id == target_id)
            .expect("seeded public component present in page");

        // No open confirmed incident → operational.
        assert_eq!(component.current_status, PublicComponentStatus::Operational);
        assert_eq!(component.history.len(), 90);
    })
    .await;
}

/// Detail link needs both the opt-in and a live share.
#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL — run via `docker compose -f compose.dev.yml up -d` then `cargo test -- --ignored`"]
async fn detail_link_renders_only_for_a_live_share() {
    let Some(pool) = common::pg_pool_from_env().await else {
        eprintln!("skipped: DATABASE_URL not set");
        return;
    };
    let Some(ch) = common::ch_client_from_env().await else {
        eprintln!("skipped: CLICKHOUSE_URL not set");
        return;
    };
    let org_id = seed_org(&pool, "agg-dl").await;
    let targets = PostgresTargetStore::from_pool(pool.clone(), None);
    let target = targets
        .create(
            org_id,
            public_target("dl"),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .expect("create target");
    let target_id = target.id;
    let pool_for_cleanup = pool.clone();

    with_cleanup(&pool_for_cleanup, target_id, async move {
        let page_id = seed_page_with_target(&pool, org_id, target_id).await;
        let pages = PgStatusPageStore::new(pool.clone());
        let shares = PgMonitorShareStore::new(pool.clone(), None);
        let cfg = AggregatorConfig::default();
        let detail_url = |page: &uptimepage::domain::PublicStatusPage| {
            page.groups
                .iter()
                .flat_map(|g| &g.components)
                .find(|c| c.id == target_id)
                .expect("seeded component")
                .detail_url
                .clone()
        };

        let CreateShareOutcome::Created(created) = shares
            .create(
                org_id,
                target_id,
                NewMonitorShare {
                    label: None,
                    expires_at: None,
                },
                None,
                None,
                None,
            )
            .await
            .expect("mint share")
        else {
            panic!("share mint refused");
        };
        pages
            .attach_share(org_id, page_id, target_id, None, created.share.id)
            .await
            .expect("attach share");

        let agg = OrgAggregator::new(pool.clone(), ch.clone(), cfg.clone(), None);
        let (page, _, _, _) = agg.build(page_id, org_id).await.expect("build");
        assert_eq!(detail_url(&page), None, "flag off means no link");

        pages
            .update_component(
                org_id,
                page_id,
                target_id,
                StatusPageComponentUpdate {
                    detail_link_enabled: Some(true),
                    ..Default::default()
                },
            )
            .await
            .expect("enable detail link");
        let agg = OrgAggregator::new(pool.clone(), ch.clone(), cfg.clone(), None);
        let (page, _, _, _) = agg.build(page_id, org_id).await.expect("build");
        assert_eq!(
            detail_url(&page),
            Some(format!("/m/{}", created.token)),
            "opted-in component links at the share token"
        );

        shares
            .revoke(org_id, target_id, created.share.id, None)
            .await
            .expect("revoke share");
        let agg = OrgAggregator::new(pool.clone(), ch.clone(), cfg, None);
        let (page, _, _, _) = agg.build(page_id, org_id).await.expect("build");
        assert_eq!(
            detail_url(&page),
            None,
            "revoking the share unlinks without removing the component"
        );
    })
    .await;
}

/// The public face of the heartbeat pending state: an unwired job has not been
/// proven healthy, so the banner must not borrow confidence from it.
#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL — run via `docker compose -f compose.dev.yml up -d` then `cargo test -- --ignored`"]
async fn a_component_that_recorded_nothing_is_no_data_not_operational() {
    let Some(pool) = common::pg_pool_from_env().await else {
        eprintln!("skipped: DATABASE_URL not set");
        return;
    };
    let Some(ch) = common::ch_client_from_env().await else {
        eprintln!("skipped: CLICKHOUSE_URL not set");
        return;
    };

    purge_prefix(&pool, "agg-silent-").await;

    let org_id = seed_org(&pool, "agg-silent").await;
    let unique = format!("agg-silent-{}", Uuid::now_v7());
    let store = Arc::new(PostgresTargetStore::from_pool(pool.clone(), None));
    let target = store
        .create(
            org_id,
            public_target(&unique),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .expect("create public target");
    let target_id = target.id;
    let pool_for_cleanup = pool.clone();

    with_cleanup(&pool_for_cleanup, target_id, async move {
        // Deliberately no ClickHouse rows and no incident.
        let page_id = seed_page_with_target(&pool, org_id, target_id).await;
        let agg = OrgAggregator::new(pool, ch, AggregatorConfig::default(), None);
        let (page, _markers, _names, _hidden) =
            agg.build(page_id, org_id).await.expect("aggregator build");

        let component = page
            .groups
            .iter()
            .flat_map(|g| &g.components)
            .find(|c| c.id == target_id)
            .expect("seeded public component present in page");

        assert_eq!(component.current_status, PublicComponentStatus::NoData);
        assert!(
            component.history.iter().all(|d| *d == DayState::NoData),
            "the pill and the strip under it agree"
        );
        assert_eq!(
            page.overall.state,
            OverallState::Operational,
            "silence carries no evidence, so it neither raises nor holds the banner"
        );
    })
    .await;
}

/// A paused monitor's incident stays open, so its component keeps the outage
/// even though the pause is not downtime.
#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL — run via `docker compose -f compose.dev.yml up -d` then `cargo test -- --ignored`"]
async fn a_paused_monitors_open_incident_keeps_its_component_down() {
    let Some(pool) = common::pg_pool_from_env().await else {
        eprintln!("skipped: DATABASE_URL not set");
        return;
    };
    let Some(ch) = common::ch_client_from_env().await else {
        eprintln!("skipped: CLICKHOUSE_URL not set");
        return;
    };

    purge_prefix(&pool, "agg-paused-").await;

    let org_id = seed_org(&pool, "agg-paused").await;
    let unique = format!("agg-paused-{}", Uuid::now_v7());
    let store = Arc::new(PostgresTargetStore::from_pool(pool.clone(), None));
    let target = store
        .create(
            org_id,
            public_target(&unique),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .expect("create public target");
    let target_id = target.id;
    let pool_for_cleanup = pool.clone();

    with_cleanup(&pool_for_cleanup, target_id, async move {
        let page_id = seed_page_with_target(&pool, org_id, target_id).await;
        sqlx::query(
            "INSERT INTO incidents (org_id, target_id, started_at, status_at_start, visibility) \
             VALUES ($1, $2, now() - interval '1 hour', 'down', 'public')",
        )
        .bind(org_id.0)
        .bind(target_id)
        .execute(&pool)
        .await
        .expect("open incident");
        store
            .set_enabled(org_id, &[target_id], false, None)
            .await
            .expect("pause");
        let agg = OrgAggregator::new(pool, ch, AggregatorConfig::default(), None);
        let (page, _markers, _names, _hidden) =
            agg.build(page_id, org_id).await.expect("aggregator build");

        let component = page
            .groups
            .iter()
            .flat_map(|g| &g.components)
            .find(|c| c.id == target_id)
            .expect("seeded public component present in page");
        assert_eq!(component.current_status, PublicComponentStatus::MajorOutage);
    })
    .await;
}

/// `component_history` is a separate code path from `build()`. It hits the
/// same history-strip query directly — would have caught the DateTime→i64
/// bug independently of the page-build smoke test.
#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL — run via `docker compose -f compose.dev.yml up -d` then `cargo test -- --ignored`"]
async fn component_history_returns_strip_for_public_target() {
    let Some(pool) = common::pg_pool_from_env().await else {
        eprintln!("skipped: DATABASE_URL not set");
        return;
    };
    let Some(ch) = common::ch_client_from_env().await else {
        eprintln!("skipped: CLICKHOUSE_URL not set");
        return;
    };

    purge_prefix(&pool, "hist-test-").await;

    let org_id = seed_org(&pool, "agg-b").await;
    let unique = format!("hist-test-{}", Uuid::now_v7());
    let store = Arc::new(PostgresTargetStore::from_pool(pool.clone(), None));
    let target = store
        .create(
            org_id,
            public_target(&unique),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .expect("create public target");
    let target_id = target.id;
    let pool_for_cleanup = pool.clone();

    with_cleanup(&pool_for_cleanup, target_id, async move {
        let sink = ClickhouseResultSink::new(
            ch.clone(),
            "default".into(),
            "default".into(),
            uptimepage::storage::OrgTtlDays::new(),
        );
        let now = Utc::now();
        sink.write_batch(&[ok_result(target_id, org_id.0, now)])
            .await
            .expect("ch insert");

        let page_id = seed_page_with_target(&pool, org_id, target_id).await;
        let agg = OrgAggregator::new(pool, ch, AggregatorConfig::default(), None);
        let resp = agg
            .component_history(page_id, org_id, target_id, 7)
            .await
            .expect("component_history succeeds");
        assert_eq!(resp.component_id, target_id);
        assert_eq!(resp.days, 7);
        assert_eq!(resp.history.len(), 7);
    })
    .await;
}

/// The visibility gate: an `internal` incident on a public component must not
/// surface in the page's active list, recent list, or history markers — only
/// `public` incidents do. Guards the internal-vs-public separation end-to-end.
#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn build_excludes_internal_incidents() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let Some(ch) = common::ch_client_from_env().await else {
        return;
    };
    purge_prefix(&pool, "agg-vis-").await;

    let org_id = seed_org(&pool, "agg-vis").await;
    let store = Arc::new(PostgresTargetStore::from_pool(pool.clone(), None));
    let mk_target = |role: &str| public_target(&format!("agg-vis-{role}-{}", Uuid::now_v7()));
    // The unique open-incident index forbids two open incidents on one target,
    // so the public and internal incidents live on separate page components;
    // the aggregator must still drop the internal one by visibility alone.
    let pub_target = store
        .create(
            org_id,
            mk_target("pub"),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .expect("create public target");
    let int_target = store
        .create(
            org_id,
            mk_target("int"),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .expect("create internal target");
    let pub_target_id = pub_target.id;
    let int_target_id = int_target.id;
    let pool_for_cleanup = pool.clone();

    let body = async move {
        let now = Utc::now();
        let mk = |tid: Uuid, vis: &str| {
            sqlx::query_scalar::<_, Uuid>(
                "INSERT INTO incidents (org_id, target_id, started_at, status_at_start, visibility) \
                 VALUES ($1, $2, $3, 'down', $4) RETURNING id",
            )
            .bind(org_id.0)
            .bind(tid)
            .bind(now - chrono::Duration::minutes(5))
            .bind(vis.to_string())
        };
        let public_id = mk(pub_target_id, "public")
            .fetch_one(&pool)
            .await
            .expect("insert public incident");
        let _internal_id = mk(int_target_id, "internal")
            .fetch_one(&pool)
            .await
            .expect("insert internal incident");

        let page_id = seed_page_with_target(&pool, org_id, pub_target_id).await;
        PgStatusPageStore::new(pool.clone())
            .add_component(
                org_id,
                page_id,
                NewStatusPageComponent {
                    target_id: int_target_id,
                    public_name: None,
                    public_description: None,
                    public_group: None,
                    sort_order: 1,
                    detail_link_enabled: false,
                },
                i64::MAX,
                None,
            )
            .await
            .expect("add internal component");

        let agg = OrgAggregator::new(pool, ch, AggregatorConfig::default(), None);
        let (page, markers, _names, _hidden) =
            agg.build(page_id, org_id).await.expect("aggregator build");

        let active: Vec<Uuid> = page.active_incidents.iter().map(|i| i.id).collect();
        assert_eq!(
            active,
            vec![public_id],
            "only the public incident is active"
        );
        let recent: Vec<Uuid> = page.recent_incidents.iter().map(|i| i.id).collect();
        assert_eq!(
            recent,
            vec![public_id],
            "only the public incident is recent"
        );
        let marked: Vec<Uuid> = markers.iter().map(|m| m.id).collect();
        assert_eq!(
            marked,
            vec![public_id],
            "only the public incident is marked"
        );
    };

    let result = AssertUnwindSafe(body).catch_unwind().await;
    delete_target(&pool_for_cleanup, pub_target_id).await;
    delete_target(&pool_for_cleanup, int_target_id).await;
    if let Err(p) = result {
        std::panic::resume_unwind(p);
    }
}

/// Component state and the day strip derive from confirmed public incidents,
/// not raw samples: an open incident with surviving regions reads as a
/// partial outage, one with none as a major outage, and both paint today's
/// history cell. The banner takes the worst component.
#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn build_component_state_follows_confirmed_incidents() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let Some(ch) = common::ch_client_from_env().await else {
        return;
    };
    purge_prefix(&pool, "agg-conf-").await;

    let org_id = seed_org(&pool, "agg-conf").await;
    let store = Arc::new(PostgresTargetStore::from_pool(pool.clone(), None));
    let mk_target = |role: &str| public_target(&format!("agg-conf-{role}-{}", Uuid::now_v7()));
    let partial_target = store
        .create(
            org_id,
            mk_target("partial"),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .expect("create partial target");
    let major_target = store
        .create(
            org_id,
            mk_target("major"),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .expect("create major target");
    let partial_id = partial_target.id;
    let major_id = major_target.id;
    let pool_for_cleanup = pool.clone();

    let body = async move {
        let sink = ClickhouseResultSink::new(
            ch.clone(),
            "default".into(),
            "default".into(),
            uptimepage::storage::OrgTtlDays::new(),
        );
        let now = Utc::now();
        let two_days_ago = now - chrono::Duration::days(2);
        sink.write_batch(&[
            ok_result(partial_id, org_id.0, two_days_ago),
            ok_result(partial_id, org_id.0, now),
            ok_result(major_id, org_id.0, two_days_ago),
            ok_result(major_id, org_id.0, now),
        ])
        .await
        .expect("ch insert");

        // Open incident with a surviving region → partial; without → major.
        sqlx::query(
            "INSERT INTO incidents (org_id, target_id, started_at, status_at_start, regions_up, visibility) \
             VALUES ($1, $2, $3, 'error', $4, 'public')",
        )
        .bind(org_id.0)
        .bind(partial_id)
        .bind(now - chrono::Duration::minutes(5))
        .bind(vec!["eu-helsinki".to_string()])
        .execute(&pool)
        .await
        .expect("insert partial incident");
        sqlx::query(
            "INSERT INTO incidents (org_id, target_id, started_at, status_at_start, visibility) \
             VALUES ($1, $2, $3, 'down', 'public')",
        )
        .bind(org_id.0)
        .bind(major_id)
        .bind(now - chrono::Duration::minutes(5))
        .execute(&pool)
        .await
        .expect("insert major incident");

        let page_id = seed_page_with_target(&pool, org_id, partial_id).await;
        PgStatusPageStore::new(pool.clone())
            .add_component(
                org_id,
                page_id,
                NewStatusPageComponent {
                    target_id: major_id,
                    public_name: None,
                    public_description: None,
                    public_group: None,
                    sort_order: 1,
                    detail_link_enabled: false,
                },
                i64::MAX,
                None,
            )
            .await
            .expect("add major component");

        let agg = OrgAggregator::new(pool.clone(), ch, AggregatorConfig::default(), None);
        let (page, _markers, _names, _hidden) =
            agg.build(page_id, org_id).await.expect("aggregator build");

        let component = |id: Uuid| {
            page.groups
                .iter()
                .flat_map(|g| &g.components)
                .find(|c| c.id == id)
                .expect("component present")
        };
        let partial = component(partial_id);
        let major = component(major_id);
        assert_eq!(
            partial.current_status,
            PublicComponentStatus::PartialOutage,
            "surviving region → partial outage"
        );
        assert_eq!(
            major.current_status,
            PublicComponentStatus::MajorOutage,
            "no surviving region → major outage"
        );
        assert_eq!(
            partial.history.last().copied(),
            Some(DayState::PartialOutage),
            "open incident paints today's cell"
        );
        assert_eq!(
            major.history.last().copied(),
            Some(DayState::MajorOutage),
            "open incident paints today's cell"
        );
        assert_eq!(page.overall.state, OverallState::MajorOutage);

        // The incident card says the same thing the strip does.
        let impact = |id: Uuid| {
            page.active_incidents
                .iter()
                .find(|i| i.component_id == Some(id))
                .expect("active incident listed")
                .impact
        };
        assert_eq!(impact(partial_id), IncidentImpact::PartialOutage);
        assert_eq!(impact(major_id), IncidentImpact::MajorOutage);

        // Five minutes down over two probed days, not one bad day in three.
        for c in [partial, major] {
            let pct = c.uptime_pct.expect("probed component has an uptime");
            assert!((99.5..99.99).contains(&pct), "{} uptime {pct}", c.name);
        }

        // Waiting out its recovery, the major one is back up: the dot turns
        // green while the incident stays listed until the recovery holds.
        sqlx::query(
            "UPDATE incidents SET recovering_since = now() - interval '1 minute' \
             WHERE org_id = $1 AND target_id = $2",
        )
        .bind(org_id.0)
        .bind(major_id)
        .execute(&pool)
        .await
        .expect("mark recovering");
        let (page, _markers, _names, _hidden) = agg
            .build(page_id, org_id)
            .await
            .expect("aggregator rebuild");
        let major = page
            .groups
            .iter()
            .flat_map(|g| &g.components)
            .find(|c| c.id == major_id)
            .expect("component present");
        assert_eq!(major.current_status, PublicComponentStatus::Operational);
        let held = page
            .active_incidents
            .iter()
            .find(|i| i.component_id == Some(major_id))
            .expect("still open until the recovery holds");
        assert_eq!(
            held.status_phase,
            uptimepage::domain::IncidentStatusPhase::Monitoring
        );
        assert_eq!(
            page.overall.state,
            OverallState::PartialOutage,
            "the other component is still down"
        );

        sqlx::query(
            "UPDATE incidents SET recovering_since = now() - interval '1 minute' \
             WHERE org_id = $1 AND target_id = $2",
        )
        .bind(org_id.0)
        .bind(partial_id)
        .execute(&pool)
        .await
        .expect("mark the other recovering");
        let (page, _markers, _names, _hidden) = agg
            .build(page_id, org_id)
            .await
            .expect("aggregator rebuild");
        assert!(
            page.groups
                .iter()
                .flat_map(|g| &g.components)
                .all(|c| c.current_status == PublicComponentStatus::Operational)
        );
        assert_eq!(
            page.overall.state,
            OverallState::Recovering,
            "a page still listing active incidents does not call itself operational"
        );
    };

    let result = AssertUnwindSafe(body).catch_unwind().await;
    delete_target(&pool_for_cleanup, partial_id).await;
    delete_target(&pool_for_cleanup, major_id).await;
    if let Err(p) = result {
        std::panic::resume_unwind(p);
    }
}

/// An auto (monitor) incident is the writer's quorum-gated outage, so it paints
/// the strip and drives the component dot even while `internal`; the operator
/// can keep it out of the incident narrative but not off the uptime bar. An
/// `internal` manual incident stays hidden from both surfaces.
#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn internal_auto_incident_paints_strip_manual_stays_hidden() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let Some(ch) = common::ch_client_from_env().await else {
        return;
    };
    purge_prefix(&pool, "agg-auto-").await;

    let org_id = seed_org(&pool, "agg-auto").await;
    let store = Arc::new(PostgresTargetStore::from_pool(pool.clone(), None));
    let mk_target = |role: &str| public_target(&format!("agg-auto-{role}-{}", Uuid::now_v7()));
    let auto_target = store
        .create(
            org_id,
            mk_target("auto"),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .expect("create auto target");
    let manual_target = store
        .create(
            org_id,
            mk_target("manual"),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .expect("create manual target");
    let auto_id = auto_target.id;
    let manual_id = manual_target.id;
    let pool_for_cleanup = pool.clone();

    let body = async move {
        let now = Utc::now();
        let mk = |tid: Uuid, origin: &str| {
            sqlx::query(
                "INSERT INTO incidents (org_id, target_id, started_at, status_at_start, origin, visibility) \
                 VALUES ($1, $2, $3, 'down', $4, 'internal')",
            )
            .bind(org_id.0)
            .bind(tid)
            .bind(now - chrono::Duration::minutes(5))
            .bind(origin.to_string())
        };
        mk(auto_id, "monitor")
            .execute(&pool)
            .await
            .expect("insert internal auto incident");
        mk(manual_id, "manual")
            .execute(&pool)
            .await
            .expect("insert internal manual incident");

        let page_id = seed_page_with_target(&pool, org_id, auto_id).await;
        PgStatusPageStore::new(pool.clone())
            .add_component(
                org_id,
                page_id,
                NewStatusPageComponent {
                    target_id: manual_id,
                    public_name: None,
                    public_description: None,
                    public_group: None,
                    sort_order: 1,
                    detail_link_enabled: false,
                },
                i64::MAX,
                None,
            )
            .await
            .expect("add manual component");

        let agg = OrgAggregator::new(pool, ch, AggregatorConfig::default(), None);
        let (page, markers, _names, _hidden) =
            agg.build(page_id, org_id).await.expect("aggregator build");

        let component = |id: Uuid| {
            page.groups
                .iter()
                .flat_map(|g| &g.components)
                .find(|c| c.id == id)
                .expect("component present")
        };
        let auto = component(auto_id);
        let manual = component(manual_id);

        assert_eq!(
            auto.current_status,
            PublicComponentStatus::MajorOutage,
            "internal auto incident drives the component dot"
        );
        assert_eq!(
            auto.history.last().copied(),
            Some(DayState::MajorOutage),
            "internal auto incident paints the strip"
        );
        assert_eq!(page.overall.state, OverallState::MajorOutage);

        // Neither value is an outage, which is what this asserts; the strip
        // assertion below has always allowed the same pair.
        assert!(
            matches!(
                manual.current_status,
                PublicComponentStatus::Operational | PublicComponentStatus::NoData
            ),
            "internal manual incident does not touch the dot"
        );
        assert!(
            matches!(
                manual.history.last().copied(),
                Some(DayState::Operational | DayState::NoData)
            ),
            "internal manual incident does not paint the strip"
        );

        // Neither internal incident enters the curated narrative surfaces.
        assert!(
            page.active_incidents.is_empty(),
            "no internal incident is active"
        );
        assert!(markers.is_empty(), "no internal incident is marked");
    };

    let result = AssertUnwindSafe(body).catch_unwind().await;
    delete_target(&pool_for_cleanup, auto_id).await;
    delete_target(&pool_for_cleanup, manual_id).await;
    if let Err(p) = result {
        std::panic::resume_unwind(p);
    }
}

/// Publishing says something happened; counting says the service was down.
#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn a_published_declaration_paints_only_when_it_counts() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let Some(ch) = common::ch_client_from_env().await else {
        return;
    };
    purge_prefix(&pool, "agg-decl-").await;

    let org_id = seed_org(&pool, "agg-decl").await;
    let store = Arc::new(PostgresTargetStore::from_pool(pool.clone(), None));
    let mk_target = |role: &str| public_target(&format!("agg-decl-{role}-{}", Uuid::now_v7()));
    let notice_target = store
        .create(
            org_id,
            mk_target("notice"),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .expect("create notice target");
    let outage_target = store
        .create(
            org_id,
            mk_target("outage"),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .expect("create outage target");
    let notice_id = notice_target.id;
    let outage_id = outage_target.id;
    let pool_for_cleanup = pool.clone();

    let body = async move {
        let now = Utc::now();
        let mk = |tid: Uuid, counts: bool| {
            sqlx::query(
                "INSERT INTO incidents (org_id, target_id, started_at, status_at_start, origin,                                         visibility, severity, counts_as_downtime)                  VALUES ($1, $2, $3, 'down', 'manual', 'public', 'critical', $4)",
            )
            .bind(org_id.0)
            .bind(tid)
            .bind(now - chrono::Duration::minutes(5))
            .bind(counts)
        };
        mk(notice_id, false)
            .execute(&pool)
            .await
            .expect("insert published declaration that does not count");
        mk(outage_id, true)
            .execute(&pool)
            .await
            .expect("insert published declaration that counts");

        let page_id = seed_page_with_target(&pool, org_id, notice_id).await;
        PgStatusPageStore::new(pool.clone())
            .add_component(
                org_id,
                page_id,
                NewStatusPageComponent {
                    target_id: outage_id,
                    public_name: None,
                    public_description: None,
                    public_group: None,
                    sort_order: 1,
                    detail_link_enabled: false,
                },
                i64::MAX,
                None,
            )
            .await
            .expect("add outage component");

        let agg = OrgAggregator::new(pool.clone(), ch, AggregatorConfig::default(), None);
        let (page, _markers, _names, _hidden) =
            agg.build(page_id, org_id).await.expect("aggregator build");

        let component = |id: Uuid| {
            page.groups
                .iter()
                .flat_map(|g| &g.components)
                .find(|c| c.id == id)
                .expect("component present")
        };
        let notice = component(notice_id);
        let outage = component(outage_id);

        assert!(
            matches!(
                notice.current_status,
                PublicComponentStatus::Operational | PublicComponentStatus::NoData
            ),
            "a notice does not flip the dot"
        );
        assert!(
            matches!(
                notice.history.last().copied(),
                Some(DayState::Operational | DayState::NoData)
            ),
            "a notice paints no day"
        );
        assert_eq!(
            outage.current_status,
            PublicComponentStatus::MajorOutage,
            "counting means the service was down"
        );
        assert_eq!(
            outage.history.last().copied(),
            Some(DayState::MajorOutage),
            "counting paints the day"
        );
        assert_eq!(
            page.active_incidents.len(),
            2,
            "both are published, so both are still told to customers"
        );

        sqlx::query("UPDATE incidents SET ended_at = now() WHERE org_id = $1 AND target_id = $2")
            .bind(org_id.0)
            .bind(outage_id)
            .execute(&pool)
            .await
            .expect("end the counted outage");
        let (page, _markers, _names, _hidden) = agg
            .build(page_id, org_id)
            .await
            .expect("aggregator rebuild");
        assert_eq!(page.active_incidents.len(), 1);
        assert_eq!(
            page.overall.state,
            OverallState::MajorOutage,
            "an active notice raises the banner without flipping a dot"
        );
    };

    let result = AssertUnwindSafe(body).catch_unwind().await;
    delete_target(&pool_for_cleanup, notice_id).await;
    delete_target(&pool_for_cleanup, outage_id).await;
    if let Err(p) = result {
        std::panic::resume_unwind(p);
    }
}

/// End-to-end: a PUBLISHED postmortem surfaces on the public incident detail via
/// `OrgPublicSource::incident_by_id`; a DRAFT one (published_at NULL) does not.
/// Guards the publish → public-page wiring.
#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn published_postmortem_surfaces_on_public_incident() {
    use std::sync::Arc;
    use uptimepage::domain::PageRef;
    use uptimepage::public_status::{OrgPublicSource, PageCache, PublicSource};

    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let Some(ch) = common::ch_client_from_env().await else {
        return;
    };
    purge_prefix(&pool, "agg-pm-").await;

    let org_id = seed_org(&pool, "agg-pm").await;
    let unique = format!("agg-pm-{}", Uuid::now_v7());
    let store = Arc::new(PostgresTargetStore::from_pool(pool.clone(), None));
    let target = store
        .create(
            org_id,
            public_target(&unique),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .expect("create public target");
    let target_id = target.id;
    let pool_for_cleanup = pool.clone();

    with_cleanup(&pool_for_cleanup, target_id, async move {
        let incident_id: Uuid = sqlx::query_scalar(
            "INSERT INTO incidents (org_id, target_id, started_at, status_at_start, visibility) \
             VALUES ($1, $2, now() - interval '1 hour', 'down', 'public') RETURNING id",
        )
        .bind(org_id.0)
        .bind(target_id)
        .fetch_one(&pool)
        .await
        .unwrap();

        let page_id = seed_page_with_target(&pool, org_id, target_id).await;
        let cfg = uptimepage::config::PublicStatusConfig::default();
        let agg = Arc::new(OrgAggregator::new(pool.clone(), ch, AggregatorConfig::default(), None));
        let source = OrgPublicSource::new(agg, PageCache::new(&cfg), pool.clone());
        let page_ref = PageRef { page: page_id, org: org_id };

        // A draft postmortem (published_at NULL) must not surface.
        sqlx::query(
            "INSERT INTO incident_postmortems (org_id, incident_id, summary) VALUES ($1, $2, 'draft secret')",
        )
        .bind(org_id.0)
        .bind(incident_id)
        .execute(&pool)
        .await
        .unwrap();
        let inc = source.incident_by_id(page_ref, incident_id).await.expect("incident");
        assert!(inc.postmortem.is_none(), "a draft postmortem must stay private");

        // Publish it.
        sqlx::query("UPDATE incident_postmortems SET published_at = now() WHERE incident_id = $1")
            .bind(incident_id)
            .execute(&pool)
            .await
            .unwrap();
        let inc = source.incident_by_id(page_ref, incident_id).await.expect("incident");
        let pm = inc.postmortem.expect("published postmortem surfaces");
        assert_eq!(pm.summary.as_deref(), Some("draft secret"));
    })
    .await;
}

/// An incident with no monitor shows on the pages it was posted to, even one
/// with no components, sets their headline from its severity, and stays off
/// every other page of the org.
#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn a_page_incident_shows_only_on_the_pages_it_names() {
    use uptimepage::domain::{IncidentSeverity, NewManualIncident, PageRef};
    use uptimepage::error::public::PublicAppError;
    use uptimepage::public_status::{IncidentListQuery, OrgPublicSource, PageCache, PublicSource};
    use uptimepage::storage::{Actor, IncidentOpsStore, PgIncidentOpsStore};

    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let Some(ch) = common::ch_client_from_env().await else {
        return;
    };
    purge_prefix(&pool, "agg-pgi-").await;

    let org_id = seed_org(&pool, "agg-pgi").await;
    let store = Arc::new(PostgresTargetStore::from_pool(pool.clone(), None));
    let target = store
        .create(
            org_id,
            public_target(&format!("agg-pgi-{}", Uuid::now_v7())),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .expect("create target");
    let target_id = target.id;
    let pool_for_cleanup = pool.clone();

    with_cleanup(&pool_for_cleanup, target_id, async move {
        let posted = seed_page_with_target(&pool, org_id, target_id).await;
        let unposted = seed_page_with_target(&pool, org_id, target_id).await;
        let bare = PgStatusPageStore::new(pool.clone())
            .create(
                org_id,
                NewStatusPage {
                    access: None,
                    slug: format!("aggbare{}", &Uuid::now_v7().simple().to_string()[..20]),
                    name: "Bare".into(),
                    enabled: true,
                },
                WriteSource::Ui,
                i64::MAX,
                None,
            )
            .await
            .expect("create bare page")
            .expect("within page cap")
            .id;

        let ops = PgIncidentOpsStore::new(pool.clone());
        let incident = ops
            .declare(
                org_id,
                NewManualIncident {
                    title: "Network outage in Frankfurt".into(),
                    severity: IncidentSeverity::Critical,
                    status_page_ids: vec![posted.0, bare.0],
                    ..Default::default()
                },
                Actor::System,
            )
            .await
            .expect("declare");
        ops.publish(
            org_id,
            incident.id,
            Some("Network outage in Frankfurt".into()),
            Some(" Frankfurt is unreachable.\n".into()),
            None,
            Actor::System,
        )
        .await
        .expect("publish")
        .expect("incident exists");
        let described = Some("Frankfurt is unreachable.");

        let cfg = uptimepage::config::PublicStatusConfig::default();
        let agg = Arc::new(OrgAggregator::new(
            pool.clone(),
            ch,
            AggregatorConfig::default(),
            None,
        ));
        for page_id in [posted, bare] {
            let (page, _, _, _) = agg.build(page_id, org_id).await.expect("build");
            let shown = page
                .active_incidents
                .iter()
                .find(|i| i.id == incident.id)
                .expect("posted page shows the incident");
            assert_eq!(shown.component_id, None);
            assert_eq!(shown.title, "Network outage in Frankfurt");
            assert_eq!(shown.description.as_deref(), described);
            assert_eq!(
                shown.description_beside(&shown.updates),
                None,
                "publishing posted the description as the opening update"
            );
            assert_eq!(page.overall.state, OverallState::MajorOutage);
        }
        let (page, _, _, _) = agg.build(unposted, org_id).await.expect("build");
        assert!(page.active_incidents.iter().all(|i| i.id != incident.id));
        assert_eq!(page.overall.state, OverallState::Operational);

        let source = OrgPublicSource::new(agg, PageCache::new(&cfg), pool.clone());
        let on = PageRef {
            page: posted,
            org: org_id,
        };
        let off = PageRef {
            page: unposted,
            org: org_id,
        };
        let q = || IncidentListQuery {
            limit: 50,
            cursor: None,
            ongoing_only: false,
        };
        let listed = source.list_incidents(on, q()).await.expect("list");
        let item = listed.items.iter().find(|i| i.id == incident.id);
        assert_eq!(item.expect("listed").description.as_deref(), described);
        let listed = source.list_incidents(off, q()).await.expect("list");
        assert!(listed.items.iter().all(|i| i.id != incident.id));
        let one = source.incident_by_id(on, incident.id).await.expect("read");
        assert_eq!(one.description.as_deref(), described);
        assert!(matches!(
            source.incident_by_id(off, incident.id).await,
            Err(PublicAppError::NotFound)
        ));

        let _ = sqlx::query("DELETE FROM incidents WHERE id = $1")
            .bind(incident.id)
            .execute(&pool)
            .await;
    })
    .await;
}

/// The feed, badge and JSON carry the page's own name: its display name when
/// set, else the org's, never the operator's.
#[tokio::test]
#[ignore = "requires DATABASE_URL + CLICKHOUSE_URL"]
async fn a_page_is_named_by_its_display_name_else_its_org() {
    use uptimepage::domain::PageRef;
    use uptimepage::public_status::source::FeedLinks;
    use uptimepage::public_status::{OrgPublicSource, PageCache, PublicSource};

    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let Some(ch) = common::ch_client_from_env().await else {
        return;
    };
    purge_prefix(&pool, "agg-name-").await;

    let org_id = seed_org(&pool, "agg-name").await;
    let target = PostgresTargetStore::from_pool(pool.clone(), None)
        .create(
            org_id,
            public_target(&format!("agg-name-{}", Uuid::now_v7())),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .expect("create public target");

    with_cleanup(&pool.clone(), target.id, async move {
        let page_id = seed_page_with_target(&pool, org_id, target.id).await;
        let agg = Arc::new(OrgAggregator::new(
            pool.clone(),
            ch,
            AggregatorConfig::default(),
            None,
        ));
        let page_ref = PageRef {
            page: page_id,
            org: org_id,
        };
        let links = FeedLinks {
            page: "https://example.test",
            origin: "https://example.test",
            paths: uptimepage::public_status::urls::PagePaths::host(),
        };

        for (display_name, expected) in [
            (None, "Agg Test"),
            (Some("  "), "Agg Test"),
            (Some(" Meddle "), "Meddle"),
        ] {
            sqlx::query("UPDATE status_pages SET public_display_name = $2 WHERE id = $1")
                .bind(page_id.0)
                .bind(display_name)
                .execute(&pool)
                .await
                .unwrap();

            let (page, ..) = agg.build(page_id, org_id).await.expect("aggregator build");
            assert_eq!(page.site_name, expected, "display name {display_name:?}");

            let cfg = uptimepage::config::PublicStatusConfig::default();
            let source = OrgPublicSource::new(agg.clone(), PageCache::new(&cfg), pool.clone());
            let rss = source
                .incidents_rss(page_ref, links.clone())
                .await
                .expect("rss");
            assert!(
                rss.contains(&format!("<title>{expected} Status Incidents</title>")),
                "feed title for {display_name:?}: {rss}"
            );
        }
    })
    .await;
}
