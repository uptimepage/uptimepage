//! Model Context Protocol server at `/mcp`: read tools plus scope-gated,
//! confirmed, audited write tools.
//!
//! A customer's LLM (the claude.ai connector over the OAuth 2.1 server in
//! `crate::oauth`, Claude Desktop, an IDE via `mcp-remote`, or a pasted token)
//! answers operational questions about **their own org** and takes a few
//! guarded actions on it. This is another authorized front door to the same
//! stores the web app and `/api/v1` use, not a bypass: tenant isolation,
//! scopes, rate limits, and audit all apply. Every write asks the person for
//! confirmation through MCP elicitation (`confirm`), out of band of the tool
//! arguments, and lands an audit row (`audit`) whatever the outcome.
//!
//! Transport: Streamable HTTP via the official `rmcp` crate's
//! [`StreamableHttpService`], mounted as a `tower::Service` on the existing
//! axum router. Auth is an axum middleware in front of the service: it resolves
//! a scoped `sm_live_` token, requires an org binding + live membership, and
//! injects [`AuthContext`] into request extensions; tools read it back from the
//! `RequestContext`. The org is always the token's — never a tool argument.

mod audit;
mod auth;
mod card;
mod confirm;
mod cursor;
mod error;
mod schema;
mod server;

/// The tools this server serves, sorted by name: those that only read, then
/// the rest.
#[cfg(test)]
pub(crate) fn tool_names() -> (Vec<String>, Vec<String>) {
    let (read, write): (Vec<_>, Vec<_>) = server::McpServer::tool_router()
        .list_all()
        .into_iter()
        .partition(server::is_read_only);
    let names = |tools: Vec<rmcp::model::Tool>| {
        let mut names: Vec<String> = tools
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect();
        names.sort();
        names
    };
    (names(read), names(write))
}

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::Method;
use axum::middleware::{Next, from_fn_with_state};
use axum::response::Response;
use futures::StreamExt;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::tower::{
    StreamableHttpServerConfig, StreamableHttpService,
};
use tokio_util::sync::CancellationToken;

use crate::app::AppState;
use server::McpServer;

use crate::request::{MCP_PATH, MCP_SERVER_CARD_PATH};

/// Mount the MCP server at `/mcp` when `cfg.mcp.enabled`. No-op otherwise,
/// so a deployment without the dedicated host + Caddy route never exposes it.
///
/// Layer order (outermost first): auth runs first and injects [`AuthContext`],
/// then the shared per-plan rate limiter keys on the resolved org/user, then
/// a `GET` stream is tied to shutdown, then the rmcp transport service handles
/// the JSON-RPC.
pub fn mount(router: Router, state: AppState) -> Router {
    if !state.cfg.mcp.enabled {
        return router;
    }
    let svc = build_service(state.clone());
    let mut mcp = Router::new().nest_service(MCP_PATH, svc);
    if let Some(shutdown) = state.shutdown.clone() {
        mcp = mcp.layer(from_fn_with_state(shutdown, end_streams_on_shutdown));
    }
    let mcp = mcp
        // Added inner→outer: rate-limit first (inner) so auth runs before it
        // and the limiter sees the resolved org/user, never the TCP peer.
        .layer(from_fn_with_state(
            state.request_state(),
            crate::request::rate_limit::rate_limit_middleware,
        ))
        .layer(from_fn_with_state(state.clone(), auth::middleware));
    // Public discovery, outside the auth + rate-limit layers. Mounted even
    // with no endpoint to advertise, so `/mcp/server-card` 404s instead of
    // falling into the authenticated transport.
    let discovery = Router::new()
        .route(MCP_SERVER_CARD_PATH, axum::routing::get(card::server_card))
        .route(card::WELL_KNOWN_PATH, axum::routing::get(card::server_card))
        .with_state(state);
    router.merge(mcp).merge(discovery)
}

/// Ends `GET` streams at shutdown: they stay open until the client hangs up,
/// which would hold the server's drain, and the client reconnects to the next
/// instance. A `POST` still running keeps its answer and finishes in the drain.
async fn end_streams_on_shutdown(
    State(shutdown): State<CancellationToken>,
    req: Request,
    next: Next,
) -> Response {
    let stream = req.method() == Method::GET;
    let resp = next.run(req).await;
    if !stream {
        return resp;
    }
    resp.map(|body| {
        Body::from_stream(
            body.into_data_stream()
                .take_until(shutdown.cancelled_owned()),
        )
    })
}

/// Build the rmcp Streamable-HTTP service. `allowed_origins` feeds the
/// transport's RFC 6454 Origin check (DNS-rebinding defense); an empty list
/// disables it and a missing `Origin` header always passes (non-browser
/// clients like `mcp-remote` send none). The `MCP-Protocol-Version` 400 and
/// the 202-for-notifications behaviour are handled by the transport itself.
fn build_service(state: AppState) -> StreamableHttpService<McpServer, LocalSessionManager> {
    let mut config = StreamableHttpServerConfig::default()
        .with_allowed_origins(state.cfg.mcp.allowed_origins.clone());
    // rmcp's `allowed_hosts` defaults to localhost-only (DNS-rebinding defense),
    // which 403s the real MCP host (`mcp.{domain}` in prod, `app.lvh.me` in
    // dev). Pin it to the configured resource host — the only Host that should
    // reach `/mcp`. With no resource configured (static-token dev), disable the
    // Host check and rely on Bearer auth + the Origin check + the reverse
    // proxy's own host routing.
    config = match resource_host(&state.cfg.mcp.resource_uri) {
        Some(host) => config.with_allowed_hosts([host]),
        None => config.disable_allowed_hosts(),
    };
    StreamableHttpService::new(
        move || Ok(McpServer::new(state.clone())),
        Arc::new(LocalSessionManager::default()),
        config,
    )
}

/// Authority (`host` or `host:port`) of the configured MCP resource URI, for
/// the transport's Host allow-list. `None` when unset/unparseable.
fn resource_host(resource_uri: &str) -> Option<String> {
    if resource_uri.trim().is_empty() {
        return None;
    }
    let u = url::Url::parse(resource_uri).ok()?;
    let host = u.host_str()?;
    Some(match u.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_string(),
    })
}
