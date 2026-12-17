//! An MCP client's open `GET` stream must end when the server shuts down, or
//! it holds the graceful drain until the client hangs up. A call the client
//! made still gets its answer.
//!
//! `#[ignore]`d by default; runs under `--run-ignored all` with `DATABASE_URL`
//! set, because the stream needs an org-bound token.

use crate::common;

use axum::body::Body;
use axum::http::Request;
use common::{build_saas_router_with_pg_tweaked, make_user, saas_mcp_host, unique_slug};
use futures::StreamExt;
use std::time::Duration;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use uptimepage::auth::scope::ScopeSet;
use uptimepage::storage::create_org_with_owner;

const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"shutdown-probe","version":"0"}}}"#;

fn mcp_request(
    method: &str,
    token: &str,
    session: Option<&str>,
    body: &'static str,
) -> Request<Body> {
    let mut b = Request::builder()
        .method(method)
        .uri("/mcp")
        .header("host", saas_mcp_host())
        .header("accept", "application/json, text/event-stream")
        .header("authorization", format!("Bearer {token}"));
    if !body.is_empty() {
        b = b.header("content-type", "application/json");
    }
    if let Some(s) = session {
        b = b.header("mcp-session-id", s);
    }
    b.body(Body::from(body)).unwrap()
}

#[tokio::test]
#[ignore]
async fn an_open_stream_ends_on_shutdown() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let shutdown = CancellationToken::new();
    let app = build_saas_router_with_pg_tweaked(
        pool.clone(),
        |cfg| cfg.mcp.enabled = true,
        |state| state.with_shutdown(shutdown.clone()),
    )
    .await;
    let user = make_user(&pool, "mcpstop").await;
    let org = create_org_with_owner(&pool, user, &unique_slug("mcpstop"), "svc")
        .await
        .expect("create org")
        .expect("org created")
        .id;
    let token = uptimepage::auth::api_tokens::create(
        &pool,
        user,
        "shutdown-probe",
        &ScopeSet::from_strs(["full_access"]),
        Some(org),
        None,
        16,
        10,
    )
    .await
    .expect("mint token")
    .token;

    let init = app
        .clone()
        .oneshot(mcp_request("POST", &token, None, INITIALIZE))
        .await
        .unwrap();
    assert!(init.status().is_success(), "initialize: {}", init.status());
    let session = init.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_string();
    let initialized = app
        .clone()
        .oneshot(mcp_request(
            "POST",
            &token,
            Some(&session),
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        ))
        .await
        .unwrap();
    assert!(
        initialized.status().is_success(),
        "initialized: {}",
        initialized.status()
    );

    let get = app
        .clone()
        .oneshot(mcp_request("GET", &token, Some(&session), ""))
        .await
        .unwrap();
    assert!(get.status().is_success(), "GET /mcp: {}", get.status());
    let mut stream = get.into_body().into_data_stream();
    loop {
        match timeout(Duration::from_millis(300), stream.next()).await {
            Ok(Some(frame)) => {
                frame.expect("stream frame");
            }
            Ok(None) => panic!("the stream ended before shutdown"),
            Err(_) => break,
        }
    }

    shutdown.cancel();
    let ended = timeout(Duration::from_secs(5), async {
        while stream.next().await.is_some() {}
    })
    .await;
    assert!(ended.is_ok(), "the stream stayed open after shutdown");

    let call = app
        .oneshot(mcp_request(
            "POST",
            &token,
            Some(&session),
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        ))
        .await
        .unwrap();
    assert!(call.status().is_success(), "tools/list: {}", call.status());
    let body = timeout(
        Duration::from_secs(5),
        axum::body::to_bytes(call.into_body(), 1 << 20),
    )
    .await
    .expect("the call's stream ends")
    .unwrap();
    let text = String::from_utf8(body.to_vec()).unwrap();
    assert!(
        text.contains(r#""result""#),
        "a call in the drain lost its answer: {text:?}"
    );
}
