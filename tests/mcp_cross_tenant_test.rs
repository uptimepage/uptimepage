//! Cross-tenant and write-guard regressions for the MCP front door. Two orgs
//! share one router and one set of Postgres-backed stores; the connector holds
//! an org-bound token for A. Org B's monitor and incident ids must read as
//! `not_found` through every tool, and no write may act on them. Write guards
//! that run ahead of the confirmation gate are covered here too.
//!
//! The other cross-tenant suites drive `/api/v1` and the operator HTML. This
//! one drives JSON-RPC `tools/call`, because MCP resolves its org from the
//! token rather than from a session or a path.
//!
//! `#[ignore]`d by default; runs under `--run-ignored all` with `DATABASE_URL`
//! set. The harness auto-applies migrations on first connect.

use crate::common;
use crate::page_sections_pg_test::plain;

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use common::{
    build_saas_router_with_pg_cfg, default_http_check, make_user, saas_mcp_host, unique_slug,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::time::Duration;
use tower::ServiceExt;
use uptimepage::auth::scope::ScopeSet;
use uptimepage::domain::target::{MAX_TAG_LEN, MAX_TAGS_PER_TARGET};
use uptimepage::domain::{
    CheckSpec, ExpectedStatus, NewMaintenanceWindow, NewStatusPage, NewStatusPageComponent,
    NewTarget, OrgId, StatusPageId, UserId, WriteSource,
};
use uptimepage::storage::{
    MaintenanceStore, PgMaintenanceStore, PgStatusPageStore, PostgresTargetStore, StatusPageStore,
    TargetStore, create_org_with_owner,
};
use url::Url;
use uuid::Uuid;

/// No elicitation capability: a write on the org's own row goes ahead
/// unconfirmed, while a foreign id still fails as `not_found` first.
const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"tenancy-probe","version":"0"}}}"#;

struct Connector {
    app: Router,
    token: String,
    session: String,
}

impl Connector {
    async fn call(&self, tool: &str, arguments: Value) -> Value {
        let body = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments },
        }))
        .unwrap();
        let resp = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("content-type", "application/json")
                    .header("host", saas_mcp_host())
                    .header("accept", "application/json, text/event-stream")
                    .header("authorization", format!("Bearer {}", self.token))
                    .header("mcp-session-id", &self.session)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(resp.status().is_success(), "{tool}: {}", resp.status());
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        let frame = text
            .lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or_else(|| panic!("no data frame for {tool}: {text:?}"));
        serde_json::from_str(frame).expect("tool result json")
    }
}

async fn latest_audit_detail(pool: &PgPool, org: OrgId, tool: &str) -> Option<String> {
    sqlx::query_scalar(
        "SELECT detail FROM mcp_audit WHERE org_id = $1 AND tool = $2 \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(org.0)
    .bind(tool)
    .fetch_one(pool)
    .await
    .expect("audit row")
}

const UNCONFIRMED: &str = "unconfirmed:no_elicitation";

/// The `{code, message, retryable}` a tool-execution error carries, or `None`
/// when the call succeeded.
fn error_code(result: &Value) -> Option<String> {
    tool_error(result)?["code"].as_str().map(str::to_string)
}

/// The message a tool-execution error carries; empty when the call succeeded.
fn error_message(result: &Value) -> &str {
    tool_error(result)
        .and_then(|e| e["message"].as_str())
        .unwrap_or_default()
}

fn tool_error(result: &Value) -> Option<&Value> {
    let payload = &result["result"];
    (payload["isError"] == Value::Bool(true)).then(|| &payload["structuredContent"]["error"])
}

fn secret_monitor() -> NewTarget {
    let url = Url::parse("https://example.com/").unwrap();
    NewTarget {
        name: "secret-monitor".into(),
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

async fn seed_org(pool: &PgPool, prefix: &str) -> (OrgId, UserId) {
    let user = make_user(pool, prefix).await;
    let org = create_org_with_owner(pool, user, &unique_slug(prefix), "svc")
        .await
        .expect("create org")
        .expect("org created")
        .id;
    (org, user)
}

async fn seed_monitor_with_incident(pool: &PgPool, org: OrgId) -> (Uuid, Uuid) {
    // Through the store, so the row carries a `check_spec` the read path can
    // actually decode.
    let target_id = PostgresTargetStore::from_pool(pool.clone(), None)
        .create(
            org,
            secret_monitor(),
            WriteSource::Api,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .expect("insert target")
        .id;
    let incident_id: Uuid = sqlx::query_scalar(
        "INSERT INTO incidents (org_id, target_id, started_at, status_at_start, check_count, \
                                state, visibility, origin) \
         VALUES ($1, $2, now() - interval '10 minute', 'down', 1, 'triggered', 'internal', \
                 'monitor') RETURNING id",
    )
    .bind(org.0)
    .bind(target_id)
    .fetch_one(pool)
    .await
    .expect("insert incident");
    (target_id, incident_id)
}

async fn seed_tagged_monitor(pool: &PgPool, org: OrgId, tag: &str) {
    let mut target = secret_monitor();
    target.name = format!("tagged-{tag}");
    target.tags = vec![tag.to_string()];
    PostgresTargetStore::from_pool(pool.clone(), None)
        .create(
            org,
            target,
            WriteSource::Api,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .expect("insert tagged target");
}

async fn seed_channel(pool: &PgPool, org: OrgId, name: &str) -> Uuid {
    use uptimepage::domain::notification_channel::{
        ChannelConfig, NewNotificationChannel, SlackConfig,
    };
    use uptimepage::storage::NotificationChannelStore;
    uptimepage::storage::PgNotificationChannelStore::new(pool.clone(), None)
        .create(
            org,
            NewNotificationChannel {
                name: name.to_string(),
                config: ChannelConfig::Slack(SlackConfig {
                    webhook_url: "https://hooks.slack.example/T/B/x".into(),
                    mention: None,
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
        .expect("insert channel")
        .id
}

/// Router with `/mcp` mounted, two orgs, and a connector bound to the first.
async fn connect(pool: &PgPool) -> (Connector, OrgId, OrgId) {
    let app = mcp_app(pool).await;
    let (org_a, user_a) = seed_org(pool, "mcpa").await;
    let (org_b, _) = seed_org(pool, "mcpb").await;
    let mcp = connector(app, pool, user_a, org_a, &["full_access"]).await;
    (mcp, org_a, org_b)
}

async fn mcp_app(pool: &PgPool) -> Router {
    build_saas_router_with_pg_cfg(pool.clone(), |cfg| {
        cfg.mcp.enabled = true;
    })
    .await
}

/// A session for `user`'s token bound to `org` with `scopes`.
async fn connector(
    app: Router,
    pool: &PgPool,
    user: UserId,
    org: OrgId,
    scopes: &[&str],
) -> Connector {
    let scope_set = ScopeSet::from_strs(scopes.iter().copied());
    assert_eq!(
        scope_set.to_strings().len(),
        scopes.len(),
        "unknown scope in {scopes:?}"
    );
    let created = uptimepage::auth::api_tokens::create(
        pool,
        user,
        "tenancy-probe",
        &scope_set,
        Some(org),
        None,
        16,
        10,
    )
    .await
    .expect("mint token");

    let init = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .header("host", saas_mcp_host())
                .header("accept", "application/json, text/event-stream")
                .header("authorization", format!("Bearer {}", created.token))
                .body(Body::from(INITIALIZE))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(init.status().is_success(), "initialize: {}", init.status());
    let session = init
        .headers()
        .get("mcp-session-id")
        .expect("session id")
        .to_str()
        .unwrap()
        .to_string();

    Connector {
        app,
        token: created.token,
        session,
    }
}

#[tokio::test]
#[ignore]
async fn reads_cannot_reach_another_orgs_monitor_or_incident() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (mcp, org_a, org_b) = connect(&pool).await;
    let (a_target, a_incident) = seed_monitor_with_incident(&pool, org_a).await;
    let (b_target, b_incident) = seed_monitor_with_incident(&pool, org_b).await;

    // The connector's own rows are readable, so a `not_found` below is tenancy
    // and not a broken fixture.
    assert_eq!(
        error_code(&mcp.call("get_monitor", json!({ "id": a_target })).await),
        None
    );
    assert_eq!(
        error_code(&mcp.call("get_incident", json!({ "id": a_incident })).await),
        None
    );

    for (tool, args) in [
        ("get_monitor", json!({ "id": b_target })),
        (
            "get_monitor_history",
            json!({ "id": b_target, "window": "24h" }),
        ),
        ("get_flow_runs", json!({ "id": b_target, "window": "24h" })),
        ("get_incident", json!({ "id": b_incident })),
    ] {
        assert_eq!(
            error_code(&mcp.call(tool, args).await).as_deref(),
            Some("not_found"),
            "{tool} must not confirm another org's row exists"
        );
    }
}

#[tokio::test]
#[ignore]
async fn listings_carry_only_the_tokens_own_org() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (mcp, org_a, org_b) = connect(&pool).await;
    let (a_target, a_incident) = seed_monitor_with_incident(&pool, org_a).await;
    let (b_target, b_incident) = seed_monitor_with_incident(&pool, org_b).await;

    let monitors = mcp.call("list_monitors", json!({})).await;
    let ids: Vec<&str> = monitors["result"]["structuredContent"]["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&a_target.to_string().as_str()));
    assert!(!ids.contains(&b_target.to_string().as_str()));

    // `state: all` widens the window, which is the read that reaches furthest
    // back; it must not reach sideways.
    let incidents = mcp.call("list_incidents", json!({ "state": "all" })).await;
    let ids: Vec<&str> = incidents["result"]["structuredContent"]["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&a_incident.to_string().as_str()));
    assert!(!ids.contains(&b_incident.to_string().as_str()));

    let health = mcp.call("get_org_health", json!({})).await;
    let worst = &health["result"]["structuredContent"]["worst"];
    assert!(
        !worst.to_string().contains(&b_target.to_string()),
        "org health leaked a foreign monitor: {worst}"
    );

    // The tag inventory aggregates across the whole org and takes no id to
    // scope it, so it is a tenancy surface of its own.
    seed_tagged_monitor(&pool, org_a, "mcp-tenancy-a").await;
    seed_tagged_monitor(&pool, org_b, "mcp-tenancy-b").await;
    let tags = mcp.call("list_tags", json!({})).await;
    let names: Vec<&str> = tags["result"]["structuredContent"]["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"mcp-tenancy-a"), "{names:?}");
    assert!(!names.contains(&"mcp-tenancy-b"), "{names:?}");
}

#[tokio::test]
#[ignore]
async fn a_write_finds_nothing_to_publish_in_another_org() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (mcp, org_a, org_b) = connect(&pool).await;
    let (_, a_incident) = seed_monitor_with_incident(&pool, org_a).await;
    let (b_target, b_incident) = seed_monitor_with_incident(&pool, org_b).await;

    let published = mcp
        .call("publish_incident", json!({ "id": a_incident }))
        .await;
    assert_eq!(error_code(&published), None, "{published}");
    assert_eq!(
        latest_audit_detail(&pool, org_a, "publish_incident")
            .await
            .as_deref(),
        Some(UNCONFIRMED)
    );
    for (tool, args) in [
        ("publish_incident", json!({ "id": b_incident })),
        ("unpublish_incident", json!({ "id": b_incident })),
        ("pause_monitor", json!({ "id": b_target })),
        ("resume_monitor", json!({ "id": b_target })),
        (
            "set_monitor_state",
            json!({ "id": b_target, "state": "down" }),
        ),
    ] {
        assert_eq!(
            error_code(&mcp.call(tool, args).await).as_deref(),
            Some("not_found"),
            "{tool} must not act on another org's row"
        );
    }

    // Nothing above may have changed B's row on its way to failing.
    let (visibility, enabled): (String, bool) = sqlx::query_as(
        "SELECT i.visibility::text, t.enabled FROM incidents i \
         JOIN targets t ON t.id = i.target_id WHERE i.id = $1",
    )
    .bind(b_incident)
    .fetch_one(&pool)
    .await
    .expect("read back org B");
    assert_eq!(visibility, "internal");
    assert!(enabled);
}

#[tokio::test]
#[ignore]
async fn no_write_touches_a_terraform_managed_monitor() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (mcp, org_a, _) = connect(&pool).await;
    let store = PostgresTargetStore::from_pool(pool.clone(), None);
    let declared = store
        .create(
            org_a,
            secret_monitor(),
            WriteSource::Terraform,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .expect("insert terraform-managed target")
        .id;

    for (tool, args) in [
        (
            "update_monitor",
            json!({ "id": declared, "interval_secs": 300 }),
        ),
        ("pause_monitor", json!({ "id": declared })),
        ("resume_monitor", json!({ "id": declared })),
    ] {
        assert_eq!(
            error_code(&mcp.call(tool, args).await).as_deref(),
            Some("managed_externally"),
            "{tool} must refuse a Terraform-managed monitor"
        );
    }

    let editable = store
        .create(
            org_a,
            secret_monitor(),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .expect("insert ui target")
        .id;
    let retuned = mcp
        .call(
            "update_monitor",
            json!({ "id": editable, "interval_secs": 300 }),
        )
        .await;
    assert_eq!(error_code(&retuned), None, "{retuned}");
    assert_eq!(
        store.get(org_a, editable).await.unwrap().unwrap().interval,
        Duration::from_secs(300)
    );
    assert_eq!(
        latest_audit_detail(&pool, org_a, "update_monitor")
            .await
            .as_deref(),
        Some(UNCONFIRMED)
    );

    // Nothing above may have changed the declared row on its way to failing.
    let after = store
        .get(org_a, declared)
        .await
        .unwrap()
        .expect("still there");
    assert_eq!(after.interval, Duration::from_secs(30));
    assert!(after.enabled);
    assert_eq!(after.write_source, WriteSource::Terraform);
}

/// A field outside the allowlist must fail loudly, not be dropped by serde.
#[tokio::test]
#[ignore]
async fn an_uneditable_field_is_refused_rather_than_ignored() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (mcp, org_a, _) = connect(&pool).await;
    let id = PostgresTargetStore::from_pool(pool.clone(), None)
        .create(
            org_a,
            secret_monitor(),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .expect("insert target")
        .id;

    let refused = mcp
        .call(
            "update_monitor",
            json!({ "id": id, "name": "renamed", "interval_secs": 300 }),
        )
        .await;
    assert!(
        refused["result"]["isError"] == Value::Bool(true) || refused["error"] != Value::Null,
        "an unknown field must not be dropped: {refused}"
    );
    let unchanged = PostgresTargetStore::from_pool(pool.clone(), None)
        .get(org_a, id)
        .await
        .unwrap()
        .expect("still there");
    assert_eq!(unchanged.name, "secret-monitor");
    assert_eq!(unchanged.interval, Duration::from_secs(30));
}

/// Creation is vetted and then tried before it can persist, so both gates run
/// ahead of the confirmation and none of them leaves a monitor behind.
#[tokio::test]
#[ignore]
async fn a_monitor_is_not_created_when_the_check_is_refused_or_cannot_be_tried() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (mcp, org_a, _) = connect(&pool).await;
    let store = PostgresTargetStore::from_pool(pool.clone(), None);
    let before = store.list(org_a, Default::default()).await.unwrap().len();

    for (case, args) in [
        (
            "a url that does not parse",
            json!({ "name": "bad url", "check": { "type": "http", "url": "not-a-url" } }),
        ),
        (
            "credentials in the url",
            json!({ "name": "creds", "check": { "type": "http", "url": "https://u:p@example.com/" } }),
        ),
        (
            "a second count too wide for the column",
            json!({ "name": "wide", "check": { "type": "http", "url": "https://example.com/" }, "interval_secs": 4_294_967_356u64 }),
        ),
        (
            "a region the fleet does not serve",
            json!({ "name": "nowhere", "check": { "type": "http", "url": "https://example.com/" }, "regions": ["atlantis"] }),
        ),
        (
            "an empty region set",
            json!({ "name": "empty regions", "check": { "type": "http", "url": "https://example.com/" }, "regions": [] }),
        ),
        (
            "regions on a monitor that is pinged rather than probed",
            json!({ "name": "nightly", "check": { "type": "heartbeat", "period_secs": 86_400, "grace_secs": 3_600 }, "regions": ["eu-helsinki"] }),
        ),
    ] {
        let refused = mcp.call("create_monitor", args).await;
        assert_eq!(
            error_code(&refused).as_deref(),
            Some("invalid_argument"),
            "{case}: {refused}"
        );
    }

    assert_eq!(
        store.list(org_a, Default::default()).await.unwrap().len(),
        before,
        "no refusal may leave a monitor behind"
    );

    // A heartbeat needs no probe, so no dependence on a live agent.
    let created = mcp
        .call(
            "create_monitor",
            json!({ "name": "nightly", "check": { "type": "heartbeat", "period_secs": 86_400, "grace_secs": 3_600 } }),
        )
        .await;
    assert_eq!(error_code(&created), None, "{created}");
    assert_eq!(
        store.list(org_a, Default::default()).await.unwrap().len(),
        before + 1
    );
    assert_eq!(
        latest_audit_detail(&pool, org_a, "create_monitor")
            .await
            .as_deref(),
        Some(UNCONFIRMED)
    );
}

/// A channel id is only bindable by the org that owns it, and a missing one is
/// refused rather than silently dropped from the binding set.
#[tokio::test]
#[ignore]
async fn a_channel_from_another_org_cannot_be_bound() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (mcp, org_a, org_b) = connect(&pool).await;
    let store = PostgresTargetStore::from_pool(pool.clone(), None);
    let id = store
        .create(
            org_a,
            secret_monitor(),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .expect("insert target")
        .id;
    let b_channel = seed_channel(&pool, org_b, "b-slack").await;

    let a_channel = seed_channel(&pool, org_a, "a-slack").await;

    for (case, ids) in [
        ("another org's channel", vec![b_channel]),
        ("a channel that does not exist", vec![Uuid::now_v7()]),
        ("the same channel twice", vec![a_channel, a_channel]),
    ] {
        let refused = mcp
            .call("update_monitor", json!({ "id": id, "channel_ids": ids }))
            .await;
        assert_eq!(
            error_code(&refused).as_deref(),
            Some("invalid_argument"),
            "{case}: {refused}"
        );
    }

    // Without a binding that lands, every refusal above could be a broken diff.
    let bound = mcp
        .call(
            "update_monitor",
            json!({ "id": id, "channel_ids": [a_channel] }),
        )
        .await;
    assert_eq!(error_code(&bound), None, "{bound}");
    let after = store.get(org_a, id).await.unwrap().expect("still there");
    assert_eq!(
        after
            .alerts
            .iter()
            .map(|a| a.channel_id)
            .collect::<Vec<_>>(),
        vec![a_channel]
    );
}

/// The tag bounds hold at the MCP door, ahead of the confirmation gate.
#[tokio::test]
#[ignore]
async fn a_tag_the_shared_validator_rejects_never_reaches_the_prompt() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (mcp, org_a, _) = connect(&pool).await;
    let store = PostgresTargetStore::from_pool(pool.clone(), None);
    let id = store
        .create(
            org_a,
            secret_monitor(),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .expect("insert target")
        .id;

    let over_cap: Vec<String> = (0..=MAX_TAGS_PER_TARGET).map(|i| format!("t{i}")).collect();
    for tags in [
        json!(over_cap),
        json!(["x".repeat(MAX_TAG_LEN + 1)]),
        json!(["   "]),
        json!(["prod\u{202e}ignore"]),
    ] {
        let refused = mcp
            .call("update_monitor", json!({ "id": id, "tags": tags }))
            .await;
        assert_eq!(
            error_code(&refused).as_deref(),
            Some("invalid_argument"),
            "{refused}"
        );
    }

    let unchanged = store.get(org_a, id).await.unwrap().expect("still there");
    assert!(unchanged.tags.is_empty(), "{:?}", unchanged.tags);
}

async fn seed_monitor(pool: &PgPool, org: OrgId) -> Uuid {
    PostgresTargetStore::from_pool(pool.clone(), None)
        .create(
            org,
            secret_monitor(),
            WriteSource::Ui,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .expect("insert target")
        .id
}

async fn seed_window(pool: &PgPool, org: OrgId, target: Uuid) -> Uuid {
    let now = chrono::Utc::now();
    PgMaintenanceStore::new(pool.clone())
        .create(
            org,
            NewMaintenanceWindow {
                title: "secret-window".into(),
                description: None,
                starts_at: now + chrono::Duration::hours(1),
                ends_at: now + chrono::Duration::hours(2),
                component_ids: vec![target],
                suppress_alerts: true,
            },
            WriteSource::Ui,
            None,
        )
        .await
        .expect("insert window")
        .id
}

fn window_body(title: &str, from_mins: i64, to_mins: i64, target: Uuid) -> Value {
    let now = chrono::Utc::now();
    json!({
        "title": title,
        "starts_at": (now + chrono::Duration::minutes(from_mins)).to_rfc3339(),
        "ends_at": (now + chrono::Duration::minutes(to_mins)).to_rfc3339(),
        "monitor_ids": [target],
    })
}

#[tokio::test]
#[ignore]
async fn maintenance_tools_cannot_reach_another_orgs_window_or_monitor() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (mcp, org_a, org_b) = connect(&pool).await;
    let a_target = seed_monitor(&pool, org_a).await;
    let b_target = seed_monitor(&pool, org_b).await;
    let a_window = seed_window(&pool, org_a, a_target).await;
    let b_window = seed_window(&pool, org_b, b_target).await;

    assert_eq!(
        error_code(&mcp.call("get_maintenance", json!({ "id": a_window })).await),
        None
    );
    for (tool, args) in [
        ("get_maintenance", json!({ "id": b_window })),
        (
            "update_maintenance",
            json!({ "id": b_window, "title": "taken" }),
        ),
        ("cancel_maintenance", json!({ "id": b_window })),
    ] {
        assert_eq!(
            error_code(&mcp.call(tool, args).await).as_deref(),
            Some("not_found"),
            "{tool} must not confirm another org's window exists"
        );
    }
    let refused = mcp
        .call("create_maintenance", window_body("x", 60, 120, b_target))
        .await;
    assert_eq!(
        error_code(&refused).as_deref(),
        Some("invalid_argument"),
        "{refused}"
    );

    let listed = mcp.call("list_maintenance", json!({})).await;
    let ids: Vec<&str> = listed["result"]["structuredContent"]["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|w| w["id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&a_window.to_string().as_str()));
    assert!(!ids.contains(&b_window.to_string().as_str()));

    let b = PgMaintenanceStore::new(pool.clone())
        .get(org_b, b_window)
        .await
        .unwrap()
        .expect("still there");
    assert_eq!(b.title, "secret-window");
    assert!(b.deleted_at.is_none());
}

#[tokio::test]
#[ignore]
async fn a_window_is_scheduled_edited_ended_and_cancelled() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (mcp, org_a, _) = connect(&pool).await;
    let target = seed_monitor(&pool, org_a).await;

    let created = mcp
        .call(
            "create_maintenance",
            window_body("DB upgrade", -5, 60, target),
        )
        .await;
    assert_eq!(error_code(&created), None, "{created}");
    let window = &created["result"]["structuredContent"];
    assert_eq!(window["phase"], "active");
    assert_eq!(window["suppress_alerts"], true);
    assert_eq!(window["monitors"][0]["id"], target.to_string());
    let id = window["id"].as_str().expect("id").to_string();
    assert_eq!(
        latest_audit_detail(&pool, org_a, "create_maintenance")
            .await
            .as_deref(),
        Some(UNCONFIRMED)
    );

    let retitled = mcp
        .call(
            "update_maintenance",
            json!({ "id": id, "title": "DB upgrade, part 2" }),
        )
        .await;
    assert_eq!(error_code(&retitled), None, "{retitled}");
    assert_eq!(
        retitled["result"]["structuredContent"]["changes"][0]["field"],
        "title"
    );

    let ended = mcp
        .call("update_maintenance", json!({ "id": id, "end_now": true }))
        .await;
    assert_eq!(error_code(&ended), None, "{ended}");
    assert_eq!(
        ended["result"]["structuredContent"]["window"]["phase"],
        "completed"
    );
    for (tool, args) in [
        (
            "update_maintenance",
            json!({ "id": id, "title": "too late" }),
        ),
        ("cancel_maintenance", json!({ "id": id })),
    ] {
        assert_eq!(
            error_code(&mcp.call(tool, args).await).as_deref(),
            Some("invalid_argument"),
            "{tool} must refuse a completed window"
        );
    }

    let upcoming = mcp
        .call(
            "create_maintenance",
            window_body("Cache flush", 60, 120, target),
        )
        .await;
    let upcoming_id = upcoming["result"]["structuredContent"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("not created: {upcoming}"))
        .to_string();
    let early = mcp
        .call(
            "update_maintenance",
            json!({ "id": upcoming_id, "end_now": true }),
        )
        .await;
    assert_eq!(error_code(&early).as_deref(), Some("invalid_argument"));

    let cancelled = mcp
        .call("cancel_maintenance", json!({ "id": upcoming_id }))
        .await;
    assert_eq!(error_code(&cancelled), None, "{cancelled}");
    assert_eq!(
        cancelled["result"]["structuredContent"]["phase"],
        "cancelled"
    );
    let row = PgMaintenanceStore::new(pool.clone())
        .get(org_a, upcoming_id.parse().unwrap())
        .await
        .unwrap()
        .expect("kept as history");
    assert!(row.deleted_at.is_some());
    assert_eq!(
        latest_audit_detail(&pool, org_a, "cancel_maintenance")
            .await
            .as_deref(),
        Some(UNCONFIRMED)
    );
}

const SEEDED_PAGE: &str = "Secret Status";

async fn seed_page(pool: &PgPool, org: OrgId, slug: &str) -> StatusPageId {
    PgStatusPageStore::new(pool.clone())
        .create(
            org,
            NewStatusPage {
                access: None,
                slug: slug.into(),
                name: SEEDED_PAGE.into(),
                enabled: true,
            },
            WriteSource::Ui,
            i64::MAX,
            None,
        )
        .await
        .expect("insert page")
        .expect("page created")
        .id
}

/// `(name, enabled)` of the page at `slug`, whichever org holds it.
async fn page_row(pool: &PgPool, slug: &str) -> Option<(String, bool)> {
    sqlx::query_as("SELECT name, enabled FROM status_pages WHERE slug = $1")
        .bind(slug)
        .fetch_optional(pool)
        .await
        .unwrap()
}

/// `(monitor, public_name)` of every component on the page at `slug`, in
/// display order.
async fn components(pool: &PgPool, slug: &str) -> Vec<(Uuid, Option<String>)> {
    sqlx::query_as(
        "SELECT c.target_id, c.public_name FROM status_page_components c \
         JOIN status_pages p ON p.id = c.status_page_id \
         WHERE p.slug = $1 ORDER BY c.sort_order",
    )
    .bind(slug)
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore]
async fn status_page_tools_cannot_reach_another_orgs_page_or_monitor() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (mcp, org_a, org_b) = connect(&pool).await;
    let a_target = seed_monitor(&pool, org_a).await;
    let b_target = seed_monitor(&pool, org_b).await;
    let b_slug = unique_slug("mcpbpage");
    let b_page = seed_page(&pool, org_b, &b_slug).await;
    PgStatusPageStore::new(pool.clone())
        .add_component(
            org_b,
            b_page,
            NewStatusPageComponent {
                target_id: b_target,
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
        .expect("component on B's page");

    let taken = mcp
        .call(
            "create_status_page",
            json!({ "slug": b_slug, "name": "Taken" }),
        )
        .await;
    assert_eq!(
        error_code(&taken).as_deref(),
        Some("invalid_argument"),
        "{taken}"
    );
    assert!(error_message(&taken).contains("already taken"), "{taken}");

    for (tool, args) in [
        (
            "update_status_page",
            json!({ "slug": b_slug, "name": "Taken", "enabled": false }),
        ),
        (
            "add_status_page_components",
            json!({ "slug": b_slug, "components": [{ "monitor_id": a_target }] }),
        ),
        (
            "update_status_page_component",
            json!({ "slug": b_slug, "monitor_id": b_target, "public_name": "Taken" }),
        ),
    ] {
        let refused = mcp.call(tool, args).await;
        assert_eq!(
            error_code(&refused).as_deref(),
            Some("not_found"),
            "{tool}: {refused}"
        );
        assert_eq!(
            error_message(&refused),
            "status page not found",
            "{tool} must not resolve another org's page"
        );
    }

    let a_slug = unique_slug("mcpapage");
    let created = mcp
        .call(
            "create_status_page",
            json!({ "slug": a_slug, "name": "Acme" }),
        )
        .await;
    assert_eq!(error_code(&created), None, "{created}");
    let moved = mcp
        .call(
            "update_status_page",
            json!({ "slug": a_slug, "new_slug": b_slug }),
        )
        .await;
    assert_eq!(
        error_code(&moved).as_deref(),
        Some("invalid_argument"),
        "{moved}"
    );
    assert!(error_message(&moved).contains("already taken"), "{moved}");
    assert_eq!(page_row(&pool, &a_slug).await, Some(("Acme".into(), false)));

    let zoned = mcp
        .call(
            "update_status_page",
            json!({ "slug": a_slug, "timezone": "Europe/Berlin" }),
        )
        .await;
    assert_eq!(error_code(&zoned), None, "{zoned}");
    assert_eq!(
        zoned["result"]["structuredContent"]["timezone"],
        "Europe/Berlin"
    );
    let read = mcp.call("get_status_page", json!({ "slug": a_slug })).await;
    assert_eq!(
        read["result"]["structuredContent"]["timezone"],
        "Europe/Berlin"
    );
    let unknown = mcp
        .call(
            "update_status_page",
            json!({ "slug": a_slug, "timezone": "Mars/Olympus" }),
        )
        .await;
    assert_eq!(
        error_code(&unknown).as_deref(),
        Some("invalid_argument"),
        "{unknown}"
    );

    let borrowed = mcp
        .call(
            "add_status_page_components",
            json!({ "slug": a_slug, "components": [
                { "monitor_id": b_target },
                { "monitor_id": Uuid::now_v7() },
            ] }),
        )
        .await;
    assert_eq!(error_code(&borrowed), None, "{borrowed}");
    let outcome = &borrowed["result"]["structuredContent"];
    assert_eq!(outcome["added"], 0);
    let results = &outcome["results"];
    assert_eq!(results[0]["outcome"], "failed");
    assert!(results[0]["error"].is_string(), "{borrowed}");
    assert_eq!(
        results[0]["error"], results[1]["error"],
        "another org's monitor must read exactly like one that does not exist"
    );
    assert!(
        components(&pool, &a_slug).await.is_empty(),
        "another org's monitor must never be published on this page"
    );
    let [foreign, missing] = [b_target, Uuid::now_v7()]
        .map(|id| json!({ "slug": a_slug, "monitor_id": id, "public_name": "Taken" }));
    let foreign = mcp.call("update_status_page_component", foreign).await;
    let missing = mcp.call("update_status_page_component", missing).await;
    assert_eq!(
        error_code(&foreign).as_deref(),
        Some("not_found"),
        "{foreign}"
    );
    assert_eq!(
        (error_code(&foreign), error_message(&foreign)),
        (error_code(&missing), error_message(&missing)),
        "another org's monitor must read exactly like one that does not exist"
    );

    assert_eq!(
        page_row(&pool, &b_slug).await,
        Some((SEEDED_PAGE.into(), true))
    );
    assert_eq!(components(&pool, &b_slug).await, vec![(b_target, None)]);
}

#[tokio::test]
#[ignore]
async fn status_pages_are_written_only_by_an_owner_with_the_scope() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let app = mcp_app(&pool).await;
    let (org_a, owner) = seed_org(&pool, "mcpa").await;
    let target = seed_monitor(&pool, org_a).await;
    let slug = unique_slug("mcpown");
    seed_page(&pool, org_a, &slug).await;

    let member = make_user(&pool, "mcpmember").await;
    sqlx::query("INSERT INTO memberships (user_id, org_id, role) VALUES ($1, $2, 'member')")
        .bind(member.0)
        .bind(org_a.0)
        .execute(&pool)
        .await
        .expect("seed member");
    let as_member = connector(app.clone(), &pool, member, org_a, &["full_access"]).await;
    let read_only = connector(app, &pool, owner, org_a, &["status_page:read"]).await;

    let new_slug = unique_slug("mcpnew");
    for (mcp, refusal) in [
        (&as_member, "owner-managed"),
        (&read_only, "`status_page:write`"),
    ] {
        for (tool, args) in [
            (
                "create_status_page",
                json!({ "slug": new_slug, "name": "Shadow" }),
            ),
            (
                "update_status_page",
                json!({ "slug": slug, "new_slug": new_slug }),
            ),
            (
                "add_status_page_components",
                json!({ "slug": slug, "components": [{ "monitor_id": target }] }),
            ),
            (
                "update_status_page_component",
                json!({ "slug": slug, "monitor_id": target, "public_name": "Shadow" }),
            ),
        ] {
            let refused = mcp.call(tool, args).await;
            assert_eq!(
                error_code(&refused).as_deref(),
                Some("insufficient_scope"),
                "{tool}"
            );
            assert!(
                error_message(&refused).contains(refusal),
                "{tool}: {refused}"
            );
        }
    }

    assert!(page_row(&pool, &new_slug).await.is_none());
    assert_eq!(
        page_row(&pool, &slug).await,
        Some((SEEDED_PAGE.into(), true))
    );
    assert!(components(&pool, &slug).await.is_empty());
}

#[tokio::test]
#[ignore]
async fn a_page_is_created_curated_and_published() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (mcp, org_a, _) = connect(&pool).await;
    let [api, web, worker] = [
        seed_monitor(&pool, org_a).await,
        seed_monitor(&pool, org_a).await,
        seed_monitor(&pool, org_a).await,
    ];
    let slug = unique_slug("mcppage");

    for (tool, args) in [
        (
            "create_status_page",
            json!({ "slug": "Not A Slug!", "name": "Acme" }),
        ),
        ("create_status_page", json!({ "slug": slug, "name": "   " })),
    ] {
        let refused = mcp.call(tool, args).await;
        assert_eq!(
            error_code(&refused).as_deref(),
            Some("invalid_argument"),
            "{refused}"
        );
    }

    let created = mcp
        .call(
            "create_status_page",
            json!({ "slug": slug.to_uppercase(), "name": "Acme" }),
        )
        .await;
    assert_eq!(error_code(&created), None, "{created}");
    let page = &created["result"]["structuredContent"];
    assert_eq!(page["slug"], slug.as_str(), "slugs are stored lowercase");
    assert_eq!(page["enabled"], false, "a new page starts unpublished");
    assert!(
        page["public_url"]
            .as_str()
            .unwrap()
            .contains(&format!("{slug}.{}", common::SAAS_BASE_DOMAIN)),
        "{page}"
    );
    assert_eq!(
        latest_audit_detail(&pool, org_a, "create_status_page")
            .await
            .as_deref(),
        Some(UNCONFIRMED)
    );

    for args in [
        json!({ "slug": slug, "components": [] }),
        json!({ "slug": slug, "components": [{ "monitor_id": "not-a-uuid" }] }),
        json!({ "slug": slug, "components": [
            { "monitor_id": api },
            { "monitor_id": web, "public_name": "x".repeat(81) },
        ] }),
    ] {
        let refused = mcp.call("add_status_page_components", args).await;
        assert_eq!(
            error_code(&refused).as_deref(),
            Some("invalid_argument"),
            "{refused}"
        );
    }
    assert!(
        components(&pool, &slug).await.is_empty(),
        "a bad entry anywhere in the batch applies none of it"
    );

    let added = mcp
        .call(
            "add_status_page_components",
            json!({ "slug": slug, "components": [
                { "monitor_id": api, "public_name": "API" },
                { "monitor_id": web },
            ] }),
        )
        .await;
    assert_eq!(error_code(&added), None, "{added}");
    assert_eq!(added["result"]["structuredContent"]["added"], 2);
    let again = mcp
        .call(
            "add_status_page_components",
            json!({ "slug": slug, "components": [
                { "monitor_id": api },
                { "monitor_id": worker },
            ] }),
        )
        .await;
    assert_eq!(error_code(&again), None, "{again}");
    let results = &again["result"]["structuredContent"]["results"];
    assert_eq!(results[0]["outcome"], "already_on_page");
    assert_eq!(results[1]["outcome"], "added");
    assert_eq!(
        components(&pool, &slug).await,
        vec![(api, Some("API".into())), (web, None), (worker, None)],
        "a later batch lands after the components already shown"
    );

    let renamed = mcp
        .call(
            "update_status_page_component",
            json!({ "slug": slug, "monitor_id": web, "public_name": "Website" }),
        )
        .await;
    assert_eq!(error_code(&renamed), None, "{renamed}");
    assert_eq!(
        components(&pool, &slug).await[1].1.as_deref(),
        Some("Website")
    );
    let stranger = seed_monitor(&pool, org_a).await;
    for args in [
        json!({ "slug": slug, "monitor_id": stranger, "public_name": "Nope" }),
        json!({ "slug": unique_slug("nopage"), "monitor_id": web, "public_name": "Nope" }),
    ] {
        let refused = mcp.call("update_status_page_component", args).await;
        assert_eq!(
            error_code(&refused).as_deref(),
            Some("not_found"),
            "{refused}"
        );
    }
    for args in [
        json!({ "slug": slug, "monitor_id": web }),
        json!({ "slug": slug, "monitor_id": web, "public_name": "Site", "member_display": "hidden" }),
        json!({ "slug": slug, "section_id": Uuid::now_v7(), "heading": "DNS", "public_name": "Site" }),
    ] {
        let refused = mcp.call("update_status_page_component", args).await;
        assert_eq!(
            error_code(&refused).as_deref(),
            Some("invalid_argument"),
            "{refused}"
        );
    }
    assert_eq!(
        components(&pool, &slug).await[1].1.as_deref(),
        Some("Website"),
        "a call that mixes a row's fields with a section's changes neither"
    );

    assert_eq!(
        error_code(
            &mcp.call("update_status_page", json!({ "slug": slug }))
                .await
        )
        .as_deref(),
        Some("invalid_argument"),
        "an update that changes nothing is refused"
    );
    let moved = unique_slug("mcpmoved");
    let published = mcp
        .call(
            "update_status_page",
            json!({ "slug": slug, "name": "Acme Status", "new_slug": moved, "enabled": true }),
        )
        .await;
    assert_eq!(error_code(&published), None, "{published}");
    let page = &published["result"]["structuredContent"];
    assert_eq!(page["slug"], moved.as_str());
    assert_eq!(page["enabled"], true);
    assert_eq!(
        page_row(&pool, &moved).await,
        Some(("Acme Status".into(), true))
    );
    assert!(
        page_row(&pool, &slug).await.is_none(),
        "the old slug is gone"
    );
    assert_eq!(
        error_code(
            &mcp.call(
                "update_status_page",
                json!({ "slug": slug, "enabled": false })
            )
            .await
        )
        .as_deref(),
        Some("not_found")
    );
    assert_eq!(components(&pool, &moved).await.len(), 3);
}

#[tokio::test]
#[ignore]
async fn a_connector_cannot_create_past_the_plans_page_cap() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (mcp, org_a, _) = connect(&pool).await;
    let max = common::plan_for(&pool, org_a).await.max_status_pages;
    for _ in 0..max {
        seed_page(&pool, org_a, &unique_slug("mcpcap")).await;
    }

    let over = unique_slug("mcpover");
    let refused = mcp
        .call(
            "create_status_page",
            json!({ "slug": over, "name": "One more" }),
        )
        .await;

    assert_eq!(
        error_code(&refused).as_deref(),
        Some("invalid_argument"),
        "{refused}"
    );
    assert!(
        error_message(&refused).contains("limit reached"),
        "{refused}"
    );
    assert!(page_row(&pool, &over).await.is_none());
    let (count,): (i64,) = sqlx::query_as("SELECT count(*) FROM status_pages WHERE org_id = $1")
        .bind(org_a.0)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, i64::from(max));
}

/// A page held because its plan lost private pages stays editable when its
/// access comes back unchanged, and no other page can be made private.
#[tokio::test]
#[ignore]
async fn a_held_private_page_stays_editable() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    // SaaS, so the plan decides, and set before anything resolves it.
    let app = build_saas_router_with_pg_cfg(pool.clone(), |cfg| {
        cfg.mcp.enabled = true;
        cfg.quotas.enforce_plan_features = true;
    })
    .await;
    let (org, user) = seed_org(&pool, "mcpheld").await;
    sqlx::query(
        "UPDATE accounts SET plan_id = 'pro' \
         WHERE id = (SELECT account_id FROM organizations WHERE id = $1)",
    )
    .bind(org.0)
    .execute(&pool)
    .await
    .unwrap();
    let mcp = connector(app, &pool, user, org, &["full_access"]).await;
    let (held, open) = (unique_slug("mcpheld"), unique_slug("mcpopen"));
    seed_page(&pool, org, &open).await;
    let held_id = seed_page(&pool, org, &held).await;
    // Made private while the plan still had private pages, then held.
    sqlx::query(
        "WITH h AS (UPDATE status_pages SET plan_hold_at = now() WHERE id = $1), \
              a AS (INSERT INTO status_page_access (status_page_id, org_id, protected) \
                    VALUES ($1, $2, true)) \
         INSERT INTO status_page_access_rules (status_page_id, org_id, kind, value) \
         VALUES ($1, $2, 'domain', 'dealer.example')",
    )
    .bind(held_id.0)
    .bind(org.0)
    .execute(&pool)
    .await
    .unwrap();
    let access =
        json!({ "protected": true, "rules": [{ "kind": "domain", "value": "dealer.example" }] });

    let renamed = mcp
        .call(
            "update_status_page",
            json!({ "slug": held, "name": "Weber Partner", "access": access }),
        )
        .await;
    assert_eq!(error_code(&renamed), None, "{renamed}");
    assert_eq!(
        renamed["result"]["structuredContent"]["access"]["protected"],
        true
    );

    let refused = mcp
        .call(
            "update_status_page",
            json!({ "slug": open, "access": access }),
        )
        .await;
    assert_eq!(
        error_code(&refused).as_deref(),
        Some("invalid_argument"),
        "{refused}"
    );
    let (private,): (i64,) = sqlx::query_as(
        "SELECT count(*) FROM status_page_access a JOIN status_pages p ON p.id = a.status_page_id \
         WHERE p.slug = $1 AND a.protected",
    )
    .bind(&open)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(private, 0);
}

#[tokio::test]
#[ignore]
async fn a_page_is_made_private_and_its_viewers_listed() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (mcp, org_a, org_b) = connect(&pool).await;
    let slug = unique_slug("mcppriv");

    let refused = mcp
        .call(
            "create_status_page",
            json!({ "slug": slug, "name": "Weber", "access": {
                "protected": true, "rules": [{ "kind": "team", "value": "dealer.example" }] } }),
        )
        .await;
    assert_eq!(
        error_code(&refused).as_deref(),
        Some("invalid_argument"),
        "{refused}"
    );
    let empty = mcp
        .call(
            "create_status_page",
            json!({ "slug": slug, "name": "Weber", "access": { "protected": true } }),
        )
        .await;
    assert_eq!(
        error_code(&empty).as_deref(),
        Some("invalid_argument"),
        "{empty}"
    );
    assert!(page_row(&pool, &slug).await.is_none());

    let created = mcp
        .call(
            "create_status_page",
            json!({ "slug": slug, "name": "Weber", "access": {
                "protected": true, "rules": [{ "kind": "domain", "value": "Dealer.example" }] } }),
        )
        .await;
    assert_eq!(error_code(&created), None, "{created}");
    let access = &created["result"]["structuredContent"]["access"];
    assert_eq!(access["protected"], true);
    assert_eq!(access["rules"][0]["value"], "dealer.example");

    let (page,): (Uuid,) = sqlx::query_as("SELECT id FROM status_pages WHERE slug = $1")
        .bind(&slug)
        .fetch_one(&pool)
        .await
        .unwrap();
    uptimepage::storage::page_access::viewers::record_verified(
        &pool,
        uptimepage::domain::PageRef {
            page: StatusPageId(page),
            org: org_a,
        },
        "anna@dealer.example",
    )
    .await
    .unwrap();
    let listed = mcp
        .call("list_status_page_viewers", json!({ "slug": slug }))
        .await;
    assert_eq!(error_code(&listed), None, "{listed}");
    let viewers = &listed["result"]["structuredContent"]["viewers"];
    assert_eq!(viewers[0]["email"], "anna@dealer.example");
    assert_eq!(viewers[0]["status"], "active");

    let opened = mcp
        .call(
            "update_status_page",
            json!({ "slug": slug, "access": { "protected": false,
                    "rules": [{ "kind": "domain", "value": "dealer.example" }] } }),
        )
        .await;
    assert_eq!(error_code(&opened), None, "{opened}");
    assert_eq!(
        opened["result"]["structuredContent"]["access"]["protected"],
        false
    );

    // Another org's page is not there to list.
    let other_slug = unique_slug("mcpprivb");
    seed_page(&pool, org_b, &other_slug).await;
    let foreign = mcp
        .call("list_status_page_viewers", json!({ "slug": other_slug }))
        .await;
    assert_eq!(
        error_code(&foreign).as_deref(),
        Some("not_found"),
        "{foreign}"
    );
}

/// The page password is a credential, so it never passes through a tool
/// argument: the tools read it as on or off and switch a stored one.
#[tokio::test]
#[ignore]
async fn the_page_password_is_switched_here_but_never_passed() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (mcp, org, _) = connect(&pool).await;
    let slug = unique_slug("mcppw");
    let page = seed_page(&pool, org, &slug).await;
    let password_only = |value: Option<&str>| {
        let mut access = json!({ "protected": true, "email": { "enabled": false },
                                 "password": { "enabled": true } });
        if let Some(v) = value {
            access["password"]["value"] = json!(v);
        }
        json!({ "slug": slug, "access": access })
    };

    let passed = mcp
        .call("update_status_page", password_only(Some("hunter2")))
        .await;
    assert_eq!(
        error_code(&passed).as_deref(),
        Some("invalid_argument"),
        "{passed}"
    );
    assert!(error_message(&passed).contains("Terraform"), "{passed}");
    let none_stored = mcp.call("update_status_page", password_only(None)).await;
    assert_eq!(
        error_code(&none_stored).as_deref(),
        Some("invalid_argument"),
        "{none_stored}"
    );
    assert!(
        error_message(&none_stored).contains("set the password in the app"),
        "{none_stored}"
    );

    // Stored elsewhere, then switched on here.
    sqlx::query(
        "INSERT INTO status_page_access \
             (status_page_id, org_id, protected, password_hash, password_set_at) \
         VALUES ($1, $2, false, '$argon2id$stored', now())",
    )
    .bind(page.0)
    .bind(org.0)
    .execute(&pool)
    .await
    .unwrap();
    let on = mcp.call("update_status_page", password_only(None)).await;
    assert_eq!(error_code(&on), None, "{on}");
    let access = &on["result"]["structuredContent"]["access"];
    assert_eq!(access["password"], json!({ "enabled": true }));
    let (hash,): (String,) =
        sqlx::query_as("SELECT password_hash FROM status_page_access WHERE status_page_id = $1")
            .bind(page.0)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(hash, "$argon2id$stored");

    let listed = mcp
        .call("list_status_page_viewers", json!({ "slug": slug }))
        .await;
    assert_eq!(error_code(&listed), None, "{listed}");
    let line = &listed["result"]["structuredContent"]["password"];
    assert_eq!(line["enabled"], true);
    assert_eq!(line["sessions"], 0);
    assert_eq!(line["wrong_tries_24h"], 0);
}

#[tokio::test]
#[ignore]
async fn groups_are_listed_retuned_and_shown_on_monitors_and_incidents() {
    use uptimepage::domain::NewMonitorGroup;
    use uptimepage::public_status::{IncidentStore, NewOpenIncident, PgIncidentStore};
    use uptimepage::storage::{IncidentOpsStore, MonitorGroupStore, PgIncidentOpsStore};

    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (mcp, org_a, org_b) = connect(&pool).await;
    let groups = uptimepage::storage::PgMonitorGroupStore::new(pool.clone());
    let dns = groups
        .create(
            org_a,
            NewMonitorGroup::named("DNS"),
            WriteSource::Ui,
            None,
            i64::MAX,
        )
        .await
        .unwrap()
        .id;
    let declared = groups
        .create(
            org_a,
            NewMonitorGroup::named("TF"),
            WriteSource::Terraform,
            None,
            i64::MAX,
        )
        .await
        .unwrap()
        .id;
    let foreign = groups
        .create(
            org_b,
            NewMonitorGroup::named("DNS"),
            WriteSource::Ui,
            None,
            i64::MAX,
        )
        .await
        .unwrap()
        .id;
    let mut member = secret_monitor();
    member.group_id = Some(dns);
    let member = PostgresTargetStore::from_pool(pool.clone(), None)
        .create(
            org_a,
            member,
            WriteSource::Api,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .unwrap()
        .id;

    let listed = mcp.call("list_monitor_groups", json!({})).await;
    let items = listed["result"]["structuredContent"]["items"]
        .as_array()
        .expect("items")
        .clone();
    let names: Vec<(&str, u64)> = items
        .iter()
        .map(|g| {
            (
                g["name"].as_str().unwrap(),
                g["member_count"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(names, [("DNS", 1), ("TF", 0)], "only org A's groups");
    assert_eq!(items[0]["down_rule"], "count");
    assert_eq!(items[0]["down_count"], 1);
    assert_eq!(items[0]["below_rule_notice"], true);
    assert_eq!(items[0]["failing_count"], 0);

    let ruled = mcp
        .call(
            "update_monitor_group",
            json!({ "id": dns, "down_rule": "all", "down_count": 1, "below_rule_notice": false }),
        )
        .await;
    assert_eq!(error_code(&ruled), None, "{ruled}");
    let moved: Vec<&str> = ruled["result"]["structuredContent"]["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["field"].as_str().unwrap())
        .collect();
    assert_eq!(moved, ["down_rule", "below_rule_notice"]);
    let none = mcp
        .call(
            "update_monitor_group",
            json!({ "id": dns, "down_count": 0 }),
        )
        .await;
    assert!(error_code(&none).is_some(), "{none}");
    let back = mcp
        .call(
            "update_monitor_group",
            json!({ "id": dns, "down_rule": "count", "below_rule_notice": true }),
        )
        .await;
    assert_eq!(error_code(&back), None, "{back}");

    let updated = mcp
        .call(
            "update_monitor_group",
            json!({ "id": dns, "alert_as_one": true, "alert_again": true }),
        )
        .await;
    assert_eq!(error_code(&updated), None, "{updated}");
    let changes = &updated["result"]["structuredContent"]["changes"];
    assert_eq!(changes.as_array().unwrap().len(), 1, "{changes}");
    assert_eq!(changes[0]["field"], "alert_as_one");
    assert_eq!(
        error_code(
            &mcp.call(
                "update_monitor_group",
                json!({ "id": declared, "alert_as_one": true })
            )
            .await
        )
        .as_deref(),
        Some("managed_externally")
    );
    assert_eq!(
        error_code(
            &mcp.call(
                "update_monitor_group",
                json!({ "id": foreign, "alert_as_one": true })
            )
            .await
        )
        .as_deref(),
        Some("not_found")
    );

    let monitors = mcp.call("list_monitors", json!({})).await;
    let row = monitors["result"]["structuredContent"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == member.to_string())
        .expect("member listed")
        .clone();
    assert_eq!(row["group_id"], dns.to_string());
    assert_eq!(row["group_alerts_as_one"], true);
    let detail = mcp.call("get_monitor", json!({ "id": member })).await;
    assert_eq!(
        detail["result"]["structuredContent"]["group_alerts_as_one"],
        true
    );

    let opened = PgIncidentStore::new(pool.clone())
        .insert_open(
            org_a,
            NewOpenIncident {
                target_id: member,
                started_at: chrono::Utc::now() - chrono::Duration::minutes(2),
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
    PgIncidentOpsStore::new(pool.clone())
        .attach_member(org_a, opened)
        .await
        .unwrap();

    let incidents = mcp.call("list_incidents", json!({})).await;
    let items = incidents["result"]["structuredContent"]["items"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(items.len(), 1, "the member sits under its group: {items:?}");
    let group_incident = items[0]["id"].as_str().unwrap().to_string();
    assert_eq!(items[0]["group"]["name"], "DNS");
    assert_eq!(items[0]["monitor_deleted"], false);
    assert_eq!(items[0]["members"][0]["id"], opened.to_string());

    let narrowed = mcp
        .call("list_incidents", json!({ "monitor_id": member }))
        .await;
    let only = &narrowed["result"]["structuredContent"]["items"][0];
    assert_eq!(only["id"], opened.to_string());
    assert_eq!(only["group_incident_id"], group_incident);

    let read = mcp
        .call("get_incident", json!({ "id": group_incident }))
        .await;
    let read = &read["result"]["structuredContent"];
    assert_eq!(read["group"]["id"], dns.to_string());
    assert_eq!(read["members"].as_array().unwrap().len(), 1);
    let read = mcp.call("get_incident", json!({ "id": opened })).await;
    assert_eq!(
        read["result"]["structuredContent"]["group_incident_id"],
        group_incident
    );
}

#[tokio::test]
#[ignore]
async fn a_group_edit_clears_the_pages_showing_it() {
    use uptimepage::domain::NewMonitorGroup;
    use uptimepage::storage::{MonitorGroupStore, page_sections};

    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let source = std::sync::Arc::new(common::Invalidations::default());
    let seen = source.clone();
    let app = common::build_saas_router_with_pg_tweaked(
        pool.clone(),
        |cfg| cfg.mcp.enabled = true,
        move |mut state| {
            state.public_source = source;
            state
        },
    )
    .await;
    let (org, user) = seed_org(&pool, "mcpclear").await;
    let mcp = connector(app, &pool, user, org, &["full_access"]).await;
    let page = seed_page(&pool, org, &unique_slug("mcpclear")).await;
    let group = uptimepage::storage::PgMonitorGroupStore::new(pool.clone())
        .create(
            org,
            NewMonitorGroup::named("DNS"),
            WriteSource::Ui,
            None,
            i64::MAX,
        )
        .await
        .unwrap()
        .id;
    page_sections::add(&pool, org, page.0, plain(group), i64::MAX, None)
        .await
        .unwrap();

    let updated = mcp
        .call(
            "update_monitor_group",
            json!({ "id": group, "name": "Name servers" }),
        )
        .await;
    assert_eq!(error_code(&updated), None, "{updated}");
    assert_eq!(*seen.0.lock(), vec![page]);
}

#[tokio::test]
#[ignore]
async fn a_group_is_added_to_a_page_as_a_section() {
    use uptimepage::domain::NewMonitorGroup;
    use uptimepage::storage::MonitorGroupStore;

    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (mcp, org_a, _) = connect(&pool).await;
    let slug = unique_slug("mcpsec");
    seed_page(&pool, org_a, &slug).await;
    let group = uptimepage::storage::PgMonitorGroupStore::new(pool.clone())
        .create(
            org_a,
            NewMonitorGroup::named("DNS"),
            WriteSource::Ui,
            None,
            i64::MAX,
        )
        .await
        .unwrap()
        .id;
    let mut member = secret_monitor();
    member.group_id = Some(group);
    let member = PostgresTargetStore::from_pool(pool.clone(), None)
        .create(
            org_a,
            member,
            WriteSource::Api,
            None,
            uptimepage::domain::WriteCaps::UNLIMITED,
        )
        .await
        .unwrap()
        .id;

    let added = mcp
        .call(
            "add_status_page_components",
            json!({ "slug": slug, "groups": [{ "group_id": group, "heading": "Name servers" }] }),
        )
        .await;
    assert_eq!(error_code(&added), None, "{added}");
    let outcome = &added["result"]["structuredContent"]["sections"][0];
    assert_eq!(outcome["outcome"], "added");
    let section = outcome["section_id"].as_str().unwrap().to_string();

    let page = mcp.call("get_status_page", json!({ "slug": slug })).await;
    let content = &page["result"]["structuredContent"];
    assert_eq!(content["sections"][0]["heading"], "Name servers");
    assert_eq!(
        content["sections"][0]["members"],
        json!([member.to_string()])
    );
    assert_eq!(content["components"][0]["section_id"], section.as_str());

    let renamed = mcp
        .call(
            "update_status_page_component",
            json!({ "slug": slug, "section_id": section, "heading": "DNS" }),
        )
        .await;
    assert_eq!(error_code(&renamed), None, "{renamed}");
    let page = mcp.call("get_status_page", json!({ "slug": slug })).await;
    let shown = &page["result"]["structuredContent"]["sections"][0];
    assert_eq!(shown["heading"], "DNS");
    assert_eq!(shown["member_display"], "shown");

    let hidden = mcp
        .call(
            "update_status_page_component",
            json!({ "slug": slug, "section_id": section, "member_display": "hidden" }),
        )
        .await;
    assert_eq!(error_code(&hidden), None, "{hidden}");
    let page = mcp.call("get_status_page", json!({ "slug": slug })).await;
    let now = &page["result"]["structuredContent"]["sections"][0];
    assert_eq!(now["member_display"], "hidden");
    assert_eq!(now["heading"], "DNS", "a heading left out is kept");
    let nothing = mcp
        .call(
            "update_status_page_component",
            json!({ "slug": slug, "section_id": section }),
        )
        .await;
    assert!(error_code(&nothing).is_some(), "{nothing}");

    let again = mcp
        .call(
            "add_status_page_components",
            json!({ "slug": slug, "groups": [{ "group_id": group }] }),
        )
        .await;
    assert_eq!(
        again["result"]["structuredContent"]["sections"][0]["outcome"],
        "already_on_page"
    );
}

/// An alert source in `org` with one open incident its alert opened, and what
/// the tool sent for it. Returns the source id, its token and the incident id.
async fn seed_alert_incident(pool: &PgPool, org: OrgId, tag: &str) -> (Uuid, String, Uuid) {
    use uptimepage::domain::{
        AlertBinding, AlertGrouping, AlertSourceKind, NewAlertSource, TargetAlerts,
    };
    use uptimepage::storage::alert_sources::{AlertSourceStore, PgAlertSourceStore};
    let channel = seed_channel(pool, org, "ops").await;
    let source = PgAlertSourceStore::new(pool.clone(), None)
        .create(
            org,
            NewAlertSource {
                name: format!("prom {tag}"),
                kind: AlertSourceKind::Alertmanager,
                grouping: AlertGrouping::Group,
                escalation_policy_id: None,
                alerts: TargetAlerts(vec![AlertBinding {
                    channel_id: channel,
                }]),
                notify_recovery: true,
                renotify_interval_secs: 3600,
                signing_secret: None,
            },
            WriteSource::Ui,
            None,
            25,
        )
        .await
        .expect("alert source");
    let incident: Uuid = sqlx::query_scalar(
        "INSERT INTO incidents \
             (org_id, started_at, status_at_start, origin, title, alert_source_id, dedup_key) \
         VALUES ($1, now(), 'down', 'alert', 'Pod is crash looping', $2, $3) RETURNING id",
    )
    .bind(org.0)
    .bind(source.id)
    .bind(format!("pod-{tag}"))
    .fetch_one(pool)
    .await
    .expect("alert incident");
    sqlx::query(
        "INSERT INTO incident_alert_state (incident_id, org_id, last_event_at, labels) \
         VALUES ($1, $2, now(), '{\"namespace\": \"prod\"}')",
    )
    .bind(incident)
    .bind(org.0)
    .execute(pool)
    .await
    .expect("alert state");
    (source.id, source.token.expect("token"), incident)
}

#[tokio::test]
#[ignore]
async fn alert_sources_and_their_incidents_stay_in_their_org() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (mcp, org_a, org_b) = connect(&pool).await;
    let (a_source, a_token, a_incident) = seed_alert_incident(&pool, org_a, "a").await;
    let (_, _, b_incident) = seed_alert_incident(&pool, org_b, "b").await;

    let sources = mcp.call("list_alert_sources", json!({})).await;
    let listed = sources["result"]["structuredContent"]["items"]
        .as_array()
        .expect("items");
    assert_eq!(listed.len(), 1, "only the token's own org: {sources}");
    assert_eq!(listed[0]["id"], a_source.to_string());
    assert_eq!(listed[0]["kind"], "alertmanager");
    let text = sources.to_string();
    assert!(
        !text.contains(&a_token),
        "the token stays out of the transcript"
    );
    assert!(!text.contains("/hooks/alerts"), "and so does the URL");

    let incidents = mcp.call("list_incidents", json!({})).await;
    let items = incidents["result"]["structuredContent"]["items"]
        .as_array()
        .expect("items");
    let mine = items
        .iter()
        .find(|i| i["id"] == a_incident.to_string())
        .expect("an alert incident is listed");
    assert_eq!(mine["origin"], "alert");
    assert_eq!(mine["title"], "Pod is crash looping");
    assert_eq!(mine["alert_source"]["name"], "prom a");
    assert_eq!(mine["monitor_deleted"], false, "it never had a monitor");
    assert!(!incidents.to_string().contains(&b_incident.to_string()));

    let detail = mcp.call("get_incident", json!({ "id": a_incident })).await;
    let d = &detail["result"]["structuredContent"];
    assert_eq!(d["origin"], "alert", "{detail}");
    assert_eq!(d["alert"]["dedup_key"], "pod-a");
    assert_eq!(d["alert"]["labels"]["namespace"], "prod");
    assert_eq!(
        error_code(&mcp.call("get_incident", json!({ "id": b_incident })).await).as_deref(),
        Some("not_found")
    );

    let usage = mcp.call("get_org_usage", json!({})).await;
    assert_eq!(
        usage["result"]["structuredContent"]["alert_sources"]["used"], 1,
        "{usage}"
    );
}
