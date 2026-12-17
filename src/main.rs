use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::Request;
use axum::middleware::{self, Next};
use axum::response::Response;
use opentelemetry::trace::TraceContextExt;
use tokio::net::TcpListener;
use tokio::signal;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tower_http::trace::{DefaultOnResponse, TraceLayer};
use tracing_opentelemetry::OpenTelemetrySpanExt;
use uptimepage::{
    app::AppState,
    background::{Background, Tasks},
    config::AppConfig,
    error::{AppError, Result},
    http_client::client::build_clients,
    jobs, observability,
    pipeline::{BatcherConfig, ResultBatcher},
    public_status::{AggregatorConfig, OrgAggregator, OrgPublicSource, PageCache, PublicSource},
    quotas,
    request::is_health_path,
    scheduler::{self, Scheduler, TargetRegistry},
    storage::{
        self, ClickhouseFlowRunSink, ClickhouseHeartbeatPingSink, ClickhouseResultSink,
        ClickhouseResultsStore, IncidentNarrationStore, MaintenanceStore, NotificationChannelStore,
        PgIncidentNarrationStore, PgMaintenanceStore, PgNotificationChannelStore,
        PostgresTargetStore, ResultSink, ResultsStore, TargetStore,
    },
    worker::{ResultFanout, WorkerPool},
};

const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(10);
/// Longest wait for open connections after the signal, so a client that never
/// hangs up cannot keep the drain from running. With `SHUTDOWN_DEADLINE` it
/// fits the chart's 30 s termination grace period.
const CONNECTION_DRAIN: Duration = Duration::from_secs(15);
/// Inside `SHUTDOWN_DEADLINE`, leaving the last flush time to land.
const PROBE_SETTLE: Duration = Duration::from_secs(SHUTDOWN_DEADLINE.as_secs() - 2);

/// One INFO line per HTTP request for ops / Loki — method, path,
/// status, latency, trace_id. Emitted at INFO and NOT coupled to the
/// `http.request` span's level: it fires whenever the global filter
/// admits INFO, regardless of whether that DEBUG span exists. Layered
/// *inside* the span solely so the request's OTLP `trace_id` is in
/// scope — emitting it on this line makes it the Loki→Tempo join key
/// (a Loki derived field on `trace_id` pivots straight to the trace).
///
/// Caveat: `trace_id` is present only when the `http.request` span is
/// actually recorded — i.e. `uptimepage` at DEBUG in the active
/// filter. Under a bare `info` `RUST_LOG` the span is absent and
/// `trace_id` is simply omitted (never a fake id) — the access line
/// still logs, but the Loki→Tempo pivot silently goes dark. The deploy
/// `RUST_LOG` variable must keep `uptimepage=debug`.
async fn access_log(req: Request, next: Next) -> Response {
    // Decide skip from the BORROWED path; only own method+path when
    // we will actually log. Caddy active-health + the deploy gate poll
    // the health endpoints forever — never allocate a String for them.
    let p = req.uri().path();
    let logged = (!is_health_path(p)).then(|| {
        // Path only, never the query string: /auth/* carries
        // single-use magic-link tokens and the OAuth code/state,
        // which must not reach stdout logs. The /m/ share token lives in
        // the path itself, so scrub that segment too.
        (
            req.method().clone(),
            scrub_capability_token(req.uri().path()).into_owned(),
        )
    });
    let start = Instant::now();
    let resp = next.run(req).await;
    if let Some((method, path)) = logged {
        // The enclosing tower_http span carries the exported OTLP
        // context — valid only when that span was recorded (see the
        // caveat above); otherwise the field is omitted, never faked.
        let ctx = tracing::Span::current().context();
        let span = ctx.span();
        let span_ctx = span.span_context();
        let trace_id = span_ctx.is_valid().then(|| span_ctx.trace_id().to_string());
        tracing::info!(
            method = %method,
            path = %path,
            status = resp.status().as_u16(),
            latency_ms = start.elapsed().as_millis() as u64,
            trace_id = trace_id.as_deref(),
            "http access"
        );
    }
    resp
}

/// Paths whose first segment is a credential. `deployment/Caddyfile` redacts
/// the same list from the edge logs.
const CAPABILITY_PATH_PREFIXES: [&str; 5] = ["/m/", "/ping/", "/ical/", "/c/", "/hooks/alerts/"];

/// Replace a path-segment capability token (`/m/{token}` share links,
/// `/ping/{token}` heartbeat pings, `/ical/{token}.ics` on-call feeds,
/// `/c/{code}` delegated connect links, `/hooks/alerts/{token}` alert
/// ingest) with a placeholder so the secret never
/// reaches stdout logs or the exported span.
/// It's a path segment, not a query param, so the access path's
/// query-stripping would miss it.
fn scrub_capability_token(path: &str) -> std::borrow::Cow<'_, str> {
    for prefix in CAPABILITY_PATH_PREFIXES {
        if let Some(rest) = path.strip_prefix(prefix) {
            let tail = rest
                .split_once('/')
                .map(|(_, t)| format!("/{t}"))
                .unwrap_or_default();
            return std::borrow::Cow::Owned(format!("{prefix}{{token}}{tail}"));
        }
    }
    std::borrow::Cow::Borrowed(path)
}

#[tokio::main]
async fn main() -> Result<()> {
    let cfg = AppConfig::load()?;
    // Inconsistent trace-export config (missing endpoint/credentials,
    // out-of-range sample ratio) is a clean startup error — validated
    // BEFORE tracing::init builds the exporter, so a bad value never
    // reaches the sampler/transport.
    cfg.validate_observability()?;
    let tracing_guard = observability::tracing::init(&cfg.observability);

    // Operator subcommands run against Postgres only, then exit — before any
    // server-only validation or the brain/agent split.
    if std::env::args().nth(1).as_deref() == Some("bootstrap-owner") {
        // Seeds an owner and a full-access token in PG, so it needs the same guards.
        cfg.validate_storage()?;
        cfg.validate_api_tokens()?;
        let args = uptimepage::bootstrap::parse_args(std::env::args().skip(2))?;
        let result = uptimepage::bootstrap::run_owner(&cfg, &args).await;
        drop(tracing_guard);
        return result;
    }

    cfg.assert_per_org_status();
    cfg.assert_mcp_oauth();
    // A bad quota/rate/interval number is a clean startup config error,
    // never a `.expect()` crash-loop in router/layer construction (I6).
    cfg.validate_quotas_and_limits()?;
    // Same contract for the abuse rules: a malformed URL-pattern regex or
    // deny-list YAML fails fast here, not as a runtime panic.
    uptimepage::security::AbuseGuard::validate(&cfg.abuse)?;
    // Same for the email-admission knobs: an unrecognised signup_policy
    // would otherwise degrade to "let everything through" in silence.
    cfg.validate_email_policy()?;
    cfg.validate_site()?;
    cfg.validate_legal()?;
    cfg.validate_disclosure()?;
    cfg.validate_http_client()?;
    cfg.validate_api_tokens()?;
    cfg.validate_custom_domain_ask()?;
    // Central Telegram bot: a set bot_token without a username / strong
    // webhook secret / https base is a clean startup error, not a half-up bot.
    cfg.validate_telegram()?;
    cfg.validate_billing()?;
    // Transactional mail: provider = "resend" without key/sender fails here,
    // not on the first verification mail.
    cfg.validate_email()?;
    cfg.validate_microsoft_oauth()?;
    cfg.validate_gitlab_oauth()?;
    // Operator WhatsApp number: a flipped flag with missing creds fails
    // here, not as a dead webhook or a broken first send.
    cfg.validate_whatsapp_app()?;

    let metrics_handle = if cfg.observability.metrics_enabled {
        Some(observability::metrics::init(&cfg.server.metrics_bind)?)
    } else {
        None
    };

    cfg.validate_dns()?;
    cfg.validate_runtime()?;

    // Regional-agent mode: a stateless probe, no web/PG/CH/alerting. Branches
    // before any of that is constructed.
    if cfg.agent.enabled {
        return uptimepage::agent::run(cfg).await;
    }

    // Agents open no PG/CH, so the guard runs after the agent branch.
    cfg.validate_storage()?;
    cfg.validate_clickhouse_coalescing()?;

    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        api_bind = %cfg.server.api_bind,
        metrics_bind = %cfg.server.metrics_bind,
        "starting uptimepage"
    );

    let api_bind = cfg.server.api_bind.clone();
    let cipher = uptimepage::security::Cipher::from_config(&cfg.security)?;
    if cipher.is_none() {
        tracing::warn!(
            "credentials_kek_base64 unset — basic_auth/bearer_token will be stored in plaintext"
        );
    }
    let pg_pool = PostgresTargetStore::connect_pool(&cfg.storage.postgres).await?;
    uptimepage::bootstrap::seed_first_owner(&pg_pool, &cfg).await?;
    storage::admin::AdminRepo::new(pg_pool.clone(), cipher.clone(), "region_reconcile")
        .reconcile_regions(
            &cfg.scheduler.region,
            cfg.scheduler.effective_default_region(),
        )
        .await?;
    let target_store: Arc<dyn TargetStore> = Arc::new(
        PostgresTargetStore::from_pool(pg_pool.clone(), cipher.clone())
            .with_default_region(cfg.scheduler.effective_default_region()),
    );

    tracing::info!(
        // SAFE: operator infra endpoint (no credentials — password is a
        // separate SecretString field), not user data
        url = %cfg.storage.clickhouse.url,
        database = %cfg.storage.clickhouse.database,
        "connecting to clickhouse"
    );
    let clickhouse_client = storage::build_client(&cfg.storage.clickhouse);
    storage::migrate(&clickhouse_client).await?;
    // The control plane's in-process scheduler stamps its own region but a
    // distinct agent id, so the `agent_id` dimension cleanly separates
    // control-plane self-checks from real per-region agents (which carry their
    // agents-row id).
    // Snapshot warms via the refresh task's immediate first tick (spawned
    // below), so boot doesn't block on a PG round-trip; early rows default
    // until it lands.
    let org_ttl = storage::OrgTtlDays::new();
    let root = CancellationToken::new();
    let mut result_sink = ClickhouseResultSink::new(
        clickhouse_client.clone(),
        cfg.scheduler.region.clone(),
        "control-plane".to_string(),
        org_ttl.clone(),
    );
    if cfg.storage.clickhouse.async_insert {
        result_sink = result_sink.with_async_coalescing(
            Duration::from_millis(cfg.storage.clickhouse.coalesce_window_ms),
            root.clone(),
        );
    }
    let result_sink: Arc<dyn ResultSink> = Arc::new(result_sink);
    let result_sink_for_state = result_sink.clone();
    // Flow runs bypass the result batcher: at the 300s interval floor they
    // arrive far too rarely to be worth buffering. Wrapped so no path can store
    // a page snapshot that still holds one of the org's secrets.
    let flow_run_sink: Arc<dyn uptimepage::storage::traits::FlowRunSink> =
        Arc::new(uptimepage::storage::ScrubbedFlowRunSink::new(
            Arc::new(ClickhouseFlowRunSink::new(
                clickhouse_client.clone(),
                cfg.scheduler.region.clone(),
                org_ttl.clone(),
            )),
            Arc::new(uptimepage::storage::PgVariableStore::new(
                pg_pool.clone(),
                cipher.clone(),
            )),
        ));
    let flow_run_sink_for_state = flow_run_sink.clone();
    let heartbeat_ping_sink: Arc<dyn uptimepage::storage::traits::HeartbeatPingSink> = Arc::new(
        ClickhouseHeartbeatPingSink::new(clickhouse_client.clone(), org_ttl.clone()),
    );
    let alert_events = Arc::new(uptimepage::storage::ClickhouseAlertEventSink::new(
        clickhouse_client.clone(),
        org_ttl.clone(),
    ));
    let results_store: Arc<dyn ResultsStore> = Arc::new(
        ClickhouseResultsStore::from_client(clickhouse_client.clone())
            .with_retention(org_ttl.clone()),
    );

    let http_clients = Arc::new(build_clients(
        &cfg.http_client,
        &cfg.checker,
        &cfg.dns,
        &cfg.security,
    )?);

    let (result_tx, result_rx) = mpsc::channel(cfg.storage.clickhouse.buffer_size.max(1024));
    // Notification channels are per-org and edited at runtime, so the alert
    // path is always wired (no global enable gate). The engine resolves a
    // target's bound channels from this store per result.
    let notification_channel_store: Arc<dyn NotificationChannelStore> = Arc::new(
        PgNotificationChannelStore::new(pg_pool.clone(), cipher.clone()),
    );
    let fanout = ResultFanout::new(result_tx.clone());
    // Incident-driven paging is the single notification path: the writer opens
    // region-aware incidents and the engine delivers them — to a monitor's bound
    // channels (simple mode) or up an escalation policy when one is bound.
    let (incident_signal_tx, incident_signal_rx) =
        mpsc::channel::<uptimepage::escalation::IncidentSignal>(1024);
    let host_throttle = Arc::new(uptimepage::worker::host_throttle::HostThrottle::new(
        cfg.checker.per_host_max_inflight,
        cfg.checker.rdap_max_inflight,
    ));
    let rdap_client = Arc::new(uptimepage::worker::rdap::RdapClient::new(
        uptimepage::http_outbound::build_outbound_client(uptimepage::security::SsrfGuard::strict()),
    ));
    let domain_expiry_state: Arc<dyn uptimepage::storage::DomainExpiryStateStore> = Arc::new(
        uptimepage::storage::PgDomainExpiryStateStore::new(pg_pool.clone()),
    );
    let domain_expiry_runtime =
        Arc::new(uptimepage::worker::domain_expiry::DomainExpiryRuntime::new(
            Arc::new(uptimepage::worker::registration::RegistrationClient::new(
                rdap_client,
            )),
            Arc::new(uptimepage::worker::rdap_singleflight::RdapSingleflight::with_default_ttl()),
            domain_expiry_state,
            host_throttle.clone(),
            uptimepage::worker::domain_expiry::DEFAULT_MAX_STALENESS,
        ));
    let flow_engine = cfg
        .flow
        .enabled
        .then(|| uptimepage::worker::flow::engine::CdpEngine::new((&cfg.flow).into()).map(Arc::new))
        .transpose()?;
    let pool = Arc::new(
        WorkerPool::new(
            cfg.checker.max_concurrent_checks,
            (*http_clients).clone(),
            cfg.circuit_breaker,
            fanout,
            host_throttle.clone(),
            domain_expiry_runtime,
        )
        .with_flow_engine(flow_engine)
        .with_flow_runs(Some(flow_run_sink)),
    );
    // Shared with AppState: a second instance would hold its own plan cache.
    let quotas = Arc::new(quotas::QuotaService::new(&cfg, Some(pg_pool.clone())));

    // With in-process probing disabled the scheduler still runs, fed only the
    // passive set (agents can't evaluate that state). Both sources reconcile
    // the passive caches on every refresh before dispatching.
    let scheduler_source: Arc<dyn storage::admin::EnabledTargetSource> = if cfg.scheduler.enabled {
        Arc::new(scheduler::sources::RegionTargetSource::new(
            storage::admin::AdminRepo::new(pg_pool.clone(), cipher.clone(), "scheduler_refresh"),
            cfg.scheduler.region.clone(),
            pool.passive_runtimes(),
            Arc::clone(&quotas),
            cfg.flow.enabled,
        ))
    } else {
        Arc::new(scheduler::sources::PassiveTargetSource::new(
            storage::admin::AdminRepo::new(pg_pool.clone(), cipher.clone(), "passive_refresh"),
            pool.passive_runtimes(),
        ))
    };
    let registry = Arc::new(TargetRegistry::new(scheduler_source));

    let batcher_cfg = BatcherConfig {
        batch_size: cfg.storage.clickhouse.batch_size.max(1),
        batch_timeout: Duration::from_millis(cfg.storage.clickhouse.batch_timeout_ms),
    };
    let batcher = ResultBatcher::new(result_rx, result_sink, batcher_cfg);

    let flush = CancellationToken::new();
    // Always spawned: with probing off the source above narrows the schedule
    // to passive evaluation only.
    if !cfg.scheduler.enabled {
        tracing::info!("in-process probing disabled; scheduler evaluates passive monitors only");
    }
    let scheduler_handle: JoinHandle<()> = {
        let scheduler = Arc::new(Scheduler::new(
            registry.clone(),
            pool.clone(),
            cfg.scheduler.clone(),
        ));
        let token = root.clone();
        tokio::spawn(async move {
            if let Err(err) = scheduler.run(token).await {
                tracing::error!(?err, "scheduler exited with error");
            }
        })
    };
    let batcher_handle: JoinHandle<()> = {
        let token = flush.clone();
        tokio::spawn(async move { batcher.run(token).await })
    };
    let mut tasks = Tasks::default();
    tasks.track(storage::org_ttl::spawn_refresh(
        org_ttl,
        pg_pool.clone(),
        root.clone(),
    ));
    // Floor at 100ms to keep a misconfigured 0 / sub-tick value from spinning.
    let sample_interval =
        Duration::from_millis(cfg.observability.gauge_sample_interval_ms.max(100));
    tasks.track(uptimepage::scheduler::sampler::spawn(
        pool.clone(),
        registry.clone(),
        Some(pg_pool.clone()),
        &result_tx,
        sample_interval,
        root.clone(),
    ));
    drop(result_tx);

    let aggregator = Arc::new(OrgAggregator::new(
        pg_pool.clone(),
        clickhouse_client.clone(),
        AggregatorConfig::default(),
        cipher.clone(),
    ));
    let public_cache = PageCache::new(&cfg.public_status);
    let page_source = Arc::new(OrgPublicSource::new(
        aggregator,
        public_cache,
        pg_pool.clone(),
    ));
    let public_source: Arc<dyn PublicSource> = page_source.clone();

    let ssrf_guard = uptimepage::security::SsrfGuard::from_security_config(&cfg.security);
    let outbound_http = uptimepage::http_outbound::build_outbound_client(ssrf_guard);
    let email_sender =
        uptimepage::email::build_email_sender(&cfg.email, ssrf_guard, &cfg.storage.postgres.url)
            .map_err(|e| AppError::Other(e.context("email sender")))?;
    let alert_channel_stop_secret = uptimepage::storage::app_secrets::ensure_secret(
        &pg_pool,
        cipher.as_deref(),
        "alert_channel_stop",
    )
    .await
    .map_err(|e| AppError::Other(anyhow::anyhow!("alert-channel stop secret: {e}")))?;
    let incident_ack_secret = uptimepage::storage::app_secrets::ensure_secret(
        &pg_pool,
        cipher.as_deref(),
        "incident_ack",
    )
    .await
    .map_err(|e| AppError::Other(anyhow::anyhow!("incident ack secret: {e}")))?;
    let app_link_secret =
        uptimepage::storage::app_secrets::ensure_secret(&pg_pool, cipher.as_deref(), "app_link")
            .await
            .map_err(|e| AppError::Other(anyhow::anyhow!("app link secret: {e}")))?;
    let page_feed_secret =
        uptimepage::storage::app_secrets::ensure_secret(&pg_pool, cipher.as_deref(), "page_feed")
            .await
            .map_err(|e| AppError::Other(anyhow::anyhow!("page feed secret: {e}")))?;
    let maintenance_store: Arc<dyn MaintenanceStore> =
        Arc::new(PgMaintenanceStore::new(pg_pool.clone()));
    let status_page_store: Arc<dyn uptimepage::storage::StatusPageStore> =
        Arc::new(uptimepage::storage::PgStatusPageStore::new(pg_pool.clone()));
    let incident_narration_store: Arc<dyn IncidentNarrationStore> =
        Arc::new(PgIncidentNarrationStore::new(pg_pool.clone()));

    let accept_salt_rotation =
        std::env::var(uptimepage::auth::fingerprint::ROTATION_OVERRIDE_ENV).is_ok();
    uptimepage::auth::ensure_fingerprint_salt(
        &pg_pool,
        &cfg.auth.fingerprint_salt,
        accept_salt_rotation,
    )
    .await
    .map_err(|e| AppError::Other(anyhow::anyhow!("auth salt guard: {e}")))?;

    // Moving the app retires every passkey at once and nothing can migrate
    // them, so the least we owe is not letting it happen quietly.
    if uptimepage::auth::passkey::login_enabled(&cfg.auth)
        && let Ok(rp_id) = uptimepage::auth::passkey::relying_party_id(&cfg.auth.public_base_url)
        && let Ok(orphaned) =
            uptimepage::storage::passkeys::orphaned_by_rp_id(&pg_pool, &rp_id).await
        && orphaned > 0
    {
        tracing::warn!(
            rp_id = %rp_id,
            orphaned,
            "auth.public_base_url does not match the host these passkeys were created for; \
             they can no longer sign anyone in and their owners must add new ones"
        );
    }

    let unsubscribe_secret = uptimepage::storage::app_secrets::ensure_secret(
        &pg_pool,
        cipher.as_deref(),
        "subscription_unsubscribe",
    )
    .await
    .map_err(|e| AppError::Other(anyhow::anyhow!("unsubscribe secret: {e}")))?;
    let billing_checkout_secret = uptimepage::storage::app_secrets::ensure_secret(
        &pg_pool,
        cipher.as_deref(),
        "billing_checkout",
    )
    .await
    .map_err(|e| AppError::Other(anyhow::anyhow!("billing checkout secret: {e}")))?;

    let state = AppState::new(
        cfg,
        Some(pg_pool.clone()),
        target_store,
        results_store,
        result_sink_for_state,
        http_clients.clone(),
        pool.clone(),
        public_source,
        maintenance_store,
        notification_channel_store,
        status_page_store,
        incident_narration_store,
        outbound_http,
        email_sender,
        cipher,
        quotas,
    );
    let state = state
        .with_flow_run_sink(flow_run_sink_for_state)
        .with_heartbeat_ping_sink(heartbeat_ping_sink)
        .with_alert_event_sink(alert_events.clone())
        .with_alert_event_log(alert_events)
        .with_incident_signals(incident_signal_tx.clone())
        .with_subscription_unsubscribe_secret(unsubscribe_secret)
        .with_alert_channel_stop_secret(alert_channel_stop_secret)
        .with_incident_ack_secret(incident_ack_secret)
        .with_page_feed_secret(page_feed_secret)
        .with_app_link_secret(app_link_secret)
        .with_billing_checkout_secret(billing_checkout_secret)
        .with_shutdown(root.clone());
    let billing_for_drain = state.billing.clone();
    Background {
        state: &state,
        pool: pg_pool,
        clickhouse: clickhouse_client,
        pages: page_source,
        signals_tx: incident_signal_tx,
        signals_rx: incident_signal_rx,
        shutdown: root.clone(),
    }
    .spawn(&mut tasks);
    // Hot-reload the abuse deny-lists on SIGHUP when enabled (validate then
    // atomic swap; a bad edit is rejected and the running rules stay).
    tasks.track(uptimepage::security::abuse_reload::spawn(
        state.abuse.clone(),
        state.cfg.clone(),
        root.clone(),
    ));

    // Fill the disposable-email corpus before the listener binds, so the first
    // signup after a restart is judged by the same set as the last one before
    // it. The refresh job then keeps it current on its own cadence.
    if let Some(pool) = state.db.as_ref() {
        uptimepage::jobs::disposable_refresh::load_persisted(pool, &state.email_policy).await;
    }

    // Same, and load-bearing rather than merely fresh: an instance that binds
    // without the snapshot serves no custom domain, and Caddy health checks the
    // bound port, so binding is what holds a color out of rotation until it can
    // enforce the policy. A deployment without the subdomain surface sells no
    // custom domains, so it never loads or refreshes one.
    if let Some(pool) = state.db.as_ref()
        && state.cfg.tenancy.subdomain_public_routes
    {
        uptimepage::jobs::custom_domains::load_before_serving(pool, &state.custom_domains).await?;
        tasks.track(uptimepage::jobs::custom_domains::spawn(
            pool.clone(),
            state.custom_domains.clone(),
            root.clone(),
        ));
    }
    if let Some(pool) = state.db.as_ref() {
        tasks.track(uptimepage::jobs::disposable_refresh::spawn(
            pool.clone(),
            state.outbound_http.clone(),
            Arc::new(state.cfg.email_policy.clone()),
            state.email_policy.clone(),
            root.clone(),
        ));
    }

    tasks.track(jobs::snitch::spawn(
        &state.cfg.observability.heartbeat,
        state.outbound_http.clone(),
        state.target_store.clone(),
        state.results_store.clone(),
        root.clone(),
    ));

    // All-in-one mode: when this process probes its own region in-process
    // (scheduler enabled), also serve interactive test/check-now locally so a
    // self-hosted single process needs no separate agent. A pure control plane
    // (scheduler disabled) leaves this to its regional agents.
    if state.cfg.scheduler.enabled {
        tasks.spawn(uptimepage::ad_hoc_dispatch::run_local_executor(
            state.ad_hoc.clone(),
            state.cfg.scheduler.region.clone(),
            state.worker_pool.clone(),
            state.http_clients.clone(),
            state.result_sink.clone(),
            root.clone(),
        ));
    }

    // Register the central-bot webhook in the background so a Telegram outage
    // never stalls the boot; the next boot re-asserts it idempotently.
    if state.cfg.telegram.enabled() {
        let cfg = state.cfg.clone();
        let http = state.outbound_http.clone();
        tokio::spawn(async move { uptimepage::telegram::ensure_webhook(&cfg, http).await });
    }

    // One span per HTTP request — the unit the OTLP layer exports; with
    // no instrumented span there is nothing to trace. DEBUG level so the
    // span is recorded only when the filter is at least debug.
    //
    // Layer order is load-bearing: with chained `Router::layer`, the
    // LAST `.layer` is OUTERMOST. TraceLayer added last → it wraps and
    // enters the `http.request` span before `access_log` runs, so
    // `access_log` can read the request's OTLP trace_id (see its doc).
    // Default-deny on tenant subdomain hosts: only the public-tenant
    // allow-list (`/`, `/status*`, `/api/public/v1/*`, `/static/*`,
    // security.txt) reaches a handler; everything else 404s before the
    // operator UI, auth flows, and private API can leak surface on
    // `{slug}.{base}`. No-op when SaaS subdomain mode is off.
    let app_router = uptimepage::build_app_router(state.clone(), root.clone());

    let router = app_router.layer(middleware::from_fn(access_log)).layer(
        TraceLayer::new_for_http()
            .make_span_with(|req: &axum::extract::Request| {
                let path = req.uri().path();
                // Caddy active-health and the deploy gate poll these
                // on a tight loop forever; a span per probe at full
                // sampling is pure noise with no diagnostic value.
                if is_health_path(path) {
                    return tracing::Span::none();
                }
                // Path only, never the query string: /auth/* carries
                // single-use magic-link tokens and the OAuth
                // code/state, which must not reach stdout logs or the
                // exported span. The /m/ share token is a path segment,
                // scrubbed here so it never lands in an exported span.
                let path = scrub_capability_token(path);
                tracing::debug_span!(
                    "http.request",
                    method = %req.method(),
                    path = %path,
                    org_id = tracing::field::Empty,
                )
            })
            .on_response(DefaultOnResponse::new().level(tracing::Level::DEBUG)),
    );

    // Before the api listener: a bind failure here must stop the boot rather
    // than leave a color serving custom domains whose certificates it cannot
    // authorise.
    tasks.track(
        uptimepage::public_status::custom_domain_ask::spawn(
            &state.cfg.server.custom_domain_ask_bind,
            state.custom_domains.clone(),
            root.clone(),
        )
        .await
        .map_err(AppError::Io)?,
    );

    let listener = TcpListener::bind(&api_bind).await.map_err(AppError::Io)?;
    tracing::info!(
        // SAFE: operator API bind address, not a peer/user IP
        addr = %api_bind,
        "api listening"
    );

    let signal_token = root.clone();
    let ad_hoc = state.ad_hoc.clone();
    let serve = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        wait_for_signal().await;
        signal_token.cancel();
        ad_hoc.close();
    });

    match serve_until_drained(serve, &root, CONNECTION_DRAIN).await {
        Some(Ok(())) => {}
        Some(Err(err)) => {
            tracing::error!(?err, "api server error");
            root.cancel();
        }
        None => tracing::warn!(
            limit_secs = CONNECTION_DRAIN.as_secs(),
            "connections still open at shutdown, draining without them"
        ),
    }

    tracing::info!("draining background tasks");
    let drain = async {
        tokio::join!(
            scheduler::stop_probing(
                &root,
                scheduler_handle,
                &pool,
                PROBE_SETTLE,
                flush,
                batcher_handle,
            ),
            tasks.finished(),
        );
        if let Some(billing) = billing_for_drain {
            billing.drain().await;
        }
    };
    if timeout(SHUTDOWN_DEADLINE, drain).await.is_err() {
        tracing::warn!(
            deadline_secs = SHUTDOWN_DEADLINE.as_secs(),
            "shutdown deadline exceeded, dropping in-flight work"
        );
    }

    let _ = metrics_handle;
    // Flush and stop the OTLP batch exporter last, after the subscriber
    // has captured the final shutdown spans/logs.
    tracing_guard.shutdown();
    tracing::info!("shutdown complete");
    Ok(())
}

/// Runs the server to its end, waiting at most `limit` once `stopping` fires.
/// `None` when connections were still open at the limit.
async fn serve_until_drained<F: IntoFuture>(
    serve: F,
    stopping: &CancellationToken,
    limit: Duration,
) -> Option<F::Output> {
    let serve = serve.into_future();
    tokio::pin!(serve);
    tokio::select! {
        out = &mut serve => Some(out),
        () = stopping.cancelled() => timeout(limit, serve).await.ok(),
    }
}

async fn wait_for_signal() {
    let ctrl_c = async {
        signal::ctrl_c()
            .await
            .expect("failed to install ctrl-c handler");
    };

    #[cfg(unix)]
    let terminate = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => tracing::info!("received SIGINT"),
        _ = terminate => tracing::info!("received SIGTERM"),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::body::{Body, Bytes};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::time::timeout;
    use tokio_util::sync::CancellationToken;

    use super::{CAPABILITY_PATH_PREFIXES, scrub_capability_token, serve_until_drained};

    #[tokio::test]
    async fn an_open_response_stream_does_not_hold_the_drain() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(|| async {
                Body::from_stream(futures::stream::pending::<Result<Bytes, std::io::Error>>())
            }),
        );
        let stop = CancellationToken::new();
        let serve =
            axum::serve(listener, app).with_graceful_shutdown(stop.clone().cancelled_owned());
        let stopping = stop.clone();
        let server = tokio::spawn(async move {
            serve_until_drained(serve, &stopping, Duration::from_millis(100))
                .await
                .is_some()
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nhost: t\r\n\r\n")
            .await
            .unwrap();
        let mut status = [0u8; 12];
        client.read_exact(&mut status).await.unwrap();
        assert_eq!(&status, b"HTTP/1.1 200");

        stop.cancel();
        let finished = timeout(Duration::from_secs(5), server)
            .await
            .expect("the wait for connections is bounded")
            .unwrap();
        assert!(
            !finished,
            "the server cannot finish while the stream is open"
        );
    }

    #[tokio::test]
    async fn a_server_with_no_open_connection_finishes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stop = CancellationToken::new();
        let serve = axum::serve(listener, axum::Router::new())
            .with_graceful_shutdown(stop.clone().cancelled_owned());
        stop.cancel();
        let out = serve_until_drained(serve, &stop, Duration::from_secs(5)).await;
        assert!(matches!(out, Some(Ok(()))));
    }

    #[test]
    fn the_edge_redacts_the_prefixes_the_app_scrubs() {
        let caddy =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/deployment/Caddyfile"))
                .expect("read Caddyfile");
        let mut want: Vec<&str> = CAPABILITY_PATH_PREFIXES
            .iter()
            .map(|p| p.trim_matches('/'))
            .collect();
        want.sort_unstable();
        let rules: Vec<&str> = caddy.lines().filter(|l| l.contains("/{token}`")).collect();
        assert!(!rules.is_empty(), "no token redaction in the Caddyfile");
        for rule in rules {
            let alternation = rule
                .split_once(")/(")
                .and_then(|(_, rest)| rest.split_once(')'))
                .map(|(alt, _)| alt)
                .expect("a prefix alternation");
            let mut got: Vec<&str> = alternation.split('|').collect();
            got.sort_unstable();
            assert_eq!(got, want, "{rule}");
        }
    }

    #[test]
    fn scrub_capability_token_masks_the_capability_segment() {
        // The token is a path-segment secret; the placeholder must not echo it.
        assert_eq!(scrub_capability_token("/m/abc123secret"), "/m/{token}");
        assert_eq!(
            scrub_capability_token("/m/abc123secret/live"),
            "/m/{token}/live"
        );
        assert_eq!(
            scrub_capability_token("/m/abc123secret/incidents"),
            "/m/{token}/incidents"
        );
        assert_eq!(
            scrub_capability_token("/m/abc/latency"),
            "/m/{token}/latency"
        );
        assert_eq!(
            scrub_capability_token("/ical/abc123secret.ics"),
            "/ical/{token}"
        );
        assert_eq!(
            scrub_capability_token("/c/abc123secret/slack/start"),
            "/c/{token}/slack/start"
        );
        assert_eq!(
            scrub_capability_token("/hooks/alerts/abc123secret"),
            "/hooks/alerts/{token}"
        );
    }

    #[test]
    fn scrub_capability_token_leaves_other_paths_untouched() {
        assert_eq!(scrub_capability_token("/targets/123"), "/targets/123");
        assert_eq!(scrub_capability_token("/"), "/");
        // A path that merely starts with /m but isn't the share surface.
        assert_eq!(scrub_capability_token("/metrics"), "/metrics");
        assert_eq!(scrub_capability_token("/channels"), "/channels");
        assert_eq!(scrub_capability_token("/hooks/alerts"), "/hooks/alerts");
    }
}
