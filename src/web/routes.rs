use std::sync::Arc;

use axum::Router;
use axum::extract::{Extension, Request, State};
use axum::middleware::Next;
use axum::response::{Redirect, Response};
use axum::routing::{get, post};
use tower_cookies::CookieManagerLayer;

use crate::app::AppState;
use crate::public_status::urls::PagePaths;
use crate::templates::assets;
use crate::templates::filters::{self, LegalLink, PageChrome};
use crate::web::{error, views};

/// RFC 9727 well-known path of the API catalog.
const API_CATALOG_PATH: &str = "/.well-known/api-catalog";

/// Builds the UI router with state applied. The public-status pages
/// (`/status`, `/status/incidents/{id}`) are mounted only when
/// [`TenancyConfig::public_routes_active`] is true; the org they render is resolved
/// per-request by the host-aware `StatusPageOrg` extractor (subdomain →
/// that tenant; self-host → the default org). `/` runs a host-aware
/// dispatcher ([`views::dashboard::root`]) so on the SaaS subdomain
/// surface each org's page lives at the apex of its host (industry
/// parity); the operator dashboard keeps `/` on its own host.
pub fn routes(state: AppState) -> Router {
    let cfg = &state.cfg;
    let chrome = Arc::new(PageChrome {
        support_ui: cfg.email.support_enabled(),
        billing_ui: state.billing.is_some(),
        legal_links: LegalLink::configured(&cfg.legal),
    });
    let mut r = Router::new()
        .route("/", get(views::dashboard::root))
        .route("/targets", get(views::targets_list::index))
        .route("/maintenance", get(views::maintenance::index))
        .route("/maintenance/new", get(views::maintenance::new_form))
        .route("/maintenance/{id}", get(views::maintenance::detail))
        .route("/maintenance/{id}/edit", get(views::maintenance::edit_form))
        .route("/targets/new", get(views::targets_form::new_form))
        .route("/targets/{id}", get(views::targets_detail::index))
        .route(
            "/targets/{id}/incidents",
            get(views::targets_detail::incidents),
        )
        .route("/targets/{id}/edit", get(views::targets_form::edit_form))
        .route(
            "/targets/{id}/duplicate",
            get(views::targets_duplicate::page),
        )
        .route("/groups/{id}", get(views::groups::settings))
        .route("/incidents", get(views::incidents::list))
        .route(
            "/web/partials/incidents",
            get(views::incidents::list_partial),
        )
        .route("/incidents/declare", get(views::incidents::declare_form))
        .route("/incidents/reports", get(views::incidents::reports))
        .route("/incidents/{id}", get(views::incidents::detail))
        .route("/incidents/{id}/edit", get(views::incidents::edit_form))
        .route(
            "/incidents/{id}/postmortem",
            get(views::incidents::postmortem_form),
        )
        .route("/web/targets/list", get(views::targets_list::list_partial))
        .route(
            "/web/partials/targets/domain-note",
            get(views::targets_form::domain_note_partial),
        )
        .route(
            "/web/partials/targets/{id}/live",
            get(views::targets_detail::live_partial),
        )
        .route(
            "/web/partials/targets/{id}/checks",
            get(views::targets_detail::check_rows),
        )
        .route(
            "/web/partials/targets/{id}/results",
            get(views::targets_detail::timeline_results),
        )
        // Public capability links: a token grants read-only access to one
        // monitor's detail view. Unauthenticated by design; the token resolves
        // to its org. Always mounted (not gated on public_routes_active): the
        // operator host serves every link, a status page's host only the
        // detail links that page shows.
        .route("/m/{token}", get(views::share::detail))
        .route("/m/{token}/incidents", get(views::share::incidents))
        .route("/m/{token}/live", get(views::share::live_partial))
        .route("/m/{token}/latency", get(views::share::latency))
        .route("/m/{token}/results", get(views::share::results))
        // Inbound heartbeat pings, token-authenticated like the share links.
        // GET for curl/cron one-liners, POST for HTTP clients that default to it.
        .route(
            "/ping/{token}",
            get(views::heartbeat::ping).post(views::heartbeat::ping),
        )
        // `/start`, `/fail`, and `curl $URL/$?` — the job's own account of a run,
        // beside the bare URL that only says "still alive".
        .route(
            "/ping/{token}/{signal}",
            get(views::heartbeat::ping_signal).post(views::heartbeat::ping_signal),
        )
        // Alerts other tools send in, token-authenticated like the pings: in
        // the path, or as a Bearer header where the tool can send one.
        .route("/hooks/alerts", post(views::alert_hook::receive_bearer))
        .route(
            "/hooks/alerts/{token}",
            post(views::alert_hook::receive_path),
        )
        // A member's on-call shifts as a calendar feed, token-authenticated
        // like the share links so a calendar app can fetch it.
        .route("/ical/{file}", get(views::on_call_shifts::feed))
        // Public email-channel verification: possession of the mailed token
        // is the proof; same always-mounted reasoning as the share links.
        .route("/verify-channel", get(views::verify_channel::verify))
        // GET confirms (so a link-scanner's prefetch can't disable a channel),
        // POST performs the stop and serves the RFC 8058 one-click.
        .route(
            "/alert-channel/stop",
            get(views::alert_channel_stop::confirm).post(views::alert_channel_stop::stop),
        )
        // Same GET-confirms/POST-acts shape: a prefetch must not silence a
        // live incident.
        .route(
            "/incident/ack",
            get(views::incident_ack::confirm).post(views::incident_ack::ack),
        )
        // Only the Pushover, Slack or Discord account the offer was sent to
        // holds it; signing in names who it belongs to. Linking itself is a
        // CSRF-guarded API call.
        .route("/link/{app}", get(views::link_app::confirm))
        // Public status-page subscriptions: confirm/unsubscribe carry their own
        // token/HMAC proof, so they're always mounted like the verify link.
        .route("/subscribe", post(views::subscribe::subscribe))
        .route("/subscribe/confirm", get(views::subscribe::confirm))
        // GET confirms (prefetch-safe); POST unsubscribes and serves the RFC
        // 8058 one-click from mail clients.
        .route(
            "/subscribe/unsubscribe",
            get(views::subscribe::unsubscribe_confirm).post(views::subscribe::unsubscribe),
        )
        // Public delegation connect page: a single-use code attaches one
        // notification channel to the inviting org; same always-mounted
        // reasoning as the share links.
        .route("/c/done", get(views::delegate_connect::done))
        .route("/c/{code}", get(views::delegate_connect::page))
        .route("/c/{code}/status", get(views::delegate_connect::status))
        .route("/c/{code}/create", post(views::delegate_connect::create))
        .route(
            "/c/{code}/slack/start",
            get(views::delegate_connect::slack_start),
        )
        .route(
            "/c/{code}/discord/start",
            get(views::delegate_connect::discord_start),
        )
        .route(
            "/web/partials/dashboard",
            get(views::dashboard::table_partial),
        )
        .route("/web/partials/nav", get(views::nav::context))
        .route("/login", get(views::auth::login))
        // Both reachable without an active account: the first with a session
        // whose user is soft-deleted, the second with no session at all.
        .route("/account/restore", get(views::auth::restore_page))
        .route("/account/deleted", get(views::auth::deleted_page))
        .route(
            "/invitations/accept",
            get(views::invitations::accept_landing),
        )
        .route(
            "/invitations/decline",
            get(views::invitations::decline_landing),
        )
        .route(
            "/settings/account",
            get(views::auth::settings::account_page),
        )
        .route(
            "/settings/sessions",
            get(views::auth::settings::sessions_page),
        )
        .route(
            "/settings/api-tokens",
            get(views::auth::settings::api_tokens_page),
        )
        .route("/settings/usage", get(views::auth::settings::usage_page))
        .route("/settings/team", get(views::team::page))
        .route("/web/partials/settings/team", get(views::team::partial))
        .route("/settings/organizations", get(views::organizations::page))
        .route(
            "/web/partials/settings/organizations",
            get(views::organizations::partial),
        )
        .route("/settings/pages", get(views::pages::pages_list))
        .route("/settings/pages/{id}", get(views::pages::page_editor))
        .route(
            "/web/partials/settings/pages",
            get(views::pages::pages_partial),
        )
        .route(
            "/settings/notifications",
            get(views::notification_channels::index),
        )
        .route(
            "/settings/notifications/new",
            get(views::notification_channels::new_form),
        )
        .route(
            "/settings/notifications/{id}/edit",
            get(views::notification_channels::edit_form),
        )
        .route(
            "/web/partials/settings/notifications",
            get(views::notification_channels::list_partial),
        )
        .route("/settings/alert-sources", get(views::alert_sources::index))
        .route(
            "/settings/alert-sources/new",
            get(views::alert_sources::new_form),
        )
        .route(
            "/settings/alert-sources/{id}",
            get(views::alert_sources::detail),
        )
        .route(
            "/settings/alert-sources/{id}/edit",
            get(views::alert_sources::edit_form),
        )
        .route(
            "/web/partials/settings/alert-sources",
            get(views::alert_sources::list_partial),
        )
        .route(
            "/web/partials/settings/alert-sources/{id}/events",
            get(views::alert_sources::events_partial),
        )
        .route("/settings/variables", get(views::variables::index))
        .route(
            "/web/partials/settings/variables",
            get(views::variables::list_partial),
        )
        .route(
            "/web/partials/settings/sessions",
            get(views::auth::settings::sessions_partial),
        )
        .route(
            "/web/partials/settings/api-tokens",
            get(views::auth::settings::api_tokens_partial),
        )
        .route("/licenses", get(views::legal::licenses))
        .route("/settings/escalation", get(views::escalation::index))
        .route("/settings/escalation/new", get(views::escalation::new_form))
        .route(
            "/settings/escalation/{id}/edit",
            get(views::escalation::edit_form),
        )
        .route(
            "/web/partials/settings/escalation",
            get(views::escalation::list_partial),
        )
        .route("/settings/on-call", get(views::on_call::index))
        .route("/settings/on-call/new", get(views::on_call::new_form))
        .route(
            "/settings/on-call/{id}/edit",
            get(views::on_call::edit_form),
        )
        .route(
            "/web/partials/settings/on-call",
            get(views::on_call::list_partial),
        )
        .route(
            "/web/partials/settings/on-call/{id}/calendar",
            get(views::on_call_calendar::partial),
        )
        .route(
            "/web/partials/settings/on-call/preview",
            post(views::on_call_calendar::preview),
        )
        .route(
            "/web/partials/settings/on-call/mine",
            get(views::on_call_shifts::shifts_partial),
        )
        .route(
            "/web/partials/settings/on-call/my-calendar",
            get(views::on_call_shifts::feed_partial),
        );
    r = crate::security::disclosure::mount(
        r,
        crate::security::disclosure::Disclosure::from_config(
            &cfg.security.disclosure,
            &cfg.legal.security_policy_url,
        )
        .as_ref(),
    );

    // Only where an operator staffs an inbox, so no page goes nowhere.
    if cfg.email.support_enabled() {
        r = r.route("/help", get(views::help::page));
    }

    // Central Telegram bot receiver. Mounted only when an operator bot token
    // is configured; otherwise the feature is absent. Lives on the app host
    // alongside the share links, authenticated by the per-update secret token.
    if cfg.telegram.enabled() {
        r = r.route(
            crate::telegram::WEBHOOK_PATH,
            post(views::telegram::webhook),
        );
    }

    // Resend bounce/complaint receiver. Mounted only when the endpoint's
    // Svix signing secret is configured; the signature is the only auth.
    if cfg.email.resend.webhook_enabled() {
        r = r.route("/hooks/resend", post(views::resend_hook::webhook));
    }

    // Payment-provider receiver, the pay page the provider's checkout opens
    // on, and the card-update hop. Absent without a provider.
    if state.billing.is_some() {
        r = r
            .route(
                "/hooks/billing/{provider}",
                post(views::billing_hook::webhook),
            )
            .route("/pay", get(views::billing::pay_page))
            .route("/settings/billing", get(views::billing::billing_page))
            .route(
                "/settings/billing/payment-method",
                get(views::billing::payment_method),
            );
    }

    // Operator WhatsApp number receiver: Meta's GET subscribe handshake +
    // signed message deliveries. Mounted only when the operator number is
    // configured AND the spend flag is on.
    if cfg.whatsapp_app.enabled() {
        r = r.route(
            crate::whatsapp::WEBHOOK_PATH,
            get(views::whatsapp::verify).post(views::whatsapp::webhook),
        );
    }

    // Our Slack app's Interactivity Request URL. Mounted only when its
    // signing secret is configured; the signature is the only auth.
    if cfg.slack_interactivity.enabled() {
        r = r.route(
            crate::slack::INTERACTIONS_PATH,
            post(views::slack::interactions),
        );
    }

    // Our Discord app's Interactions Endpoint URL. Mounted only when its
    // public key is configured; the signature is the only auth.
    if cfg.discord_interactions.enabled() {
        r = r.route(
            crate::discord::INTERACTIONS_PATH,
            post(views::discord::interactions),
        );
    }

    // "Add to Slack" / "Add to Discord" connect dances. Mounted only when
    // the operator app is configured; manual webhook paste works either way.
    if cfg.slack_oauth.enabled() {
        r = r
            .route("/auth/slack/start", get(views::slack_connect::start))
            .route("/auth/slack/callback", get(views::slack_connect::callback));
    }
    if cfg.discord_oauth.enabled() {
        r = r
            .route("/auth/discord/start", get(views::discord_connect::start))
            .route(
                "/auth/discord/callback",
                get(views::discord_connect::callback),
            );
    }

    if cfg.tenancy.public_routes_active() {
        r = page_surface(r, &PagePaths::primary())
            .route("/status", get(views::public_status::status_path));
    }
    if cfg.tenancy.page_paths_active() {
        let scoped = PagePaths::scoped_routes();
        r = page_surface(r, &scoped)
            .route(scoped.home(), get(views::public_status::index))
            .route(&scoped.subscribe(), post(views::subscribe::subscribe));
    }

    // OAuth 2.1 authorization-server + RFC 9728 resource metadata for the MCP
    // connector. Merged here so the endpoints inherit cookies (the consent flow
    // reads the session) + CSRF + the cross-cutting layers. Gated internally on
    // mcp config.
    r = r.merge(crate::oauth::routes(cfg));

    // This host serves the API the catalog describes, so an agent handed an
    // API URL looks for it here. The document itself lives on the site.
    if !cfg.site.origin.is_empty() {
        let catalog = format!("{}{API_CATALOG_PATH}", cfg.site.origin);
        r = r.route(
            API_CATALOG_PATH,
            get(move || {
                let catalog = catalog.clone();
                async move { Redirect::temporary(&catalog) }
            }),
        );
    }

    // The app once served these itself, and provider consent screens and old
    // mail still link them.
    const FORMER_POLICY_PATHS: [(&str, &str); 7] = [
        ("terms_url", "/terms"),
        ("privacy_url", "/privacy"),
        ("refund_url", "/refund-policy"),
        ("cookies_url", "/cookies"),
        ("impressum_url", "/impressum"),
        ("abuse_url", "/abuse-policy"),
        ("security_policy_url", "/security-policy"),
    ];
    for (key, _, url) in cfg.legal.policies() {
        let path = FORMER_POLICY_PATHS
            .iter()
            .find_map(|(k, path)| (*k == key).then_some(*path));
        if let Some(path) = path.filter(|_| !url.is_empty()) {
            let to = url.to_owned();
            r = r.route(path, get(move || async move { Redirect::permanent(&to) }));
        }
    }

    assets::mount_static(r)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            views::org_switch::gate,
        ))
        // An alert's Acknowledge and Resolve buttons: GET shows where the
        // incident stands, so a prefetch takes nothing; the page's own POST
        // acts. Outside the org gate: these pages read the alert's org
        // themselves.
        .route(
            "/incidents/{id}/acknowledge",
            get(views::incidents::acknowledge_page).post(views::incidents::acknowledge),
        )
        .route(
            "/incidents/{id}/resolve",
            get(views::incidents::resolve_page).post(views::incidents::resolve),
        )
        .fallback(error::not_found)
        // Inside nav_identity, which leaves the session in the extensions.
        .layer(axum::middleware::from_fn_with_state(
            state.request_state(),
            crate::request::display_prefs::middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.request_state(),
            crate::request::nav_identity::middleware,
        ))
        .layer(CookieManagerLayer::new())
        .layer(Extension(views::dashboard::dashboard_page_cache()))
        .layer(Extension(views::targets_detail::live_data_cache()))
        // Outermost, so the fallback and every layer above render inside it.
        .layer(axum::middleware::from_fn_with_state(chrome, page_chrome))
        .with_state(state)
}

async fn page_chrome(State(chrome): State<Arc<PageChrome>>, req: Request, next: Next) -> Response {
    filters::with_page_chrome(chrome, next.run(req)).await
}

/// What a status page answers below its home, wherever `paths` puts it: the
/// sign-in to a private page, its archive, incidents and logo.
fn page_surface(r: Router<AppState>, paths: &PagePaths) -> Router<AppState> {
    r.route(
        &paths.access("request"),
        post(views::page_access::request_code),
    )
    .route(&paths.access("code"), post(views::page_access::submit_code))
    .route(
        &paths.access("password"),
        post(views::page_access::submit_password),
    )
    .route(
        &paths.access("verify"),
        get(views::page_access::verify_landing).post(views::page_access::verify_confirm),
    )
    .route(
        &paths.access("sign-out"),
        post(views::page_access::sign_out),
    )
    .route(
        &paths.access("passkey"),
        get(views::page_access::passkey_offer),
    )
    .route(
        &paths.access("passkey/register/start"),
        post(views::page_access::register_start),
    )
    .route(
        &paths.access("passkey/register/finish"),
        post(views::page_access::register_finish),
    )
    .route(
        &paths.access("passkey/login/start"),
        post(views::page_access::login_start),
    )
    .route(
        &paths.access("passkey/login/finish"),
        post(views::page_access::login_finish),
    )
    .route(&paths.archive(), get(views::public_status::archive))
    .route(&paths.incident("{id}"), get(views::public_status::incident))
    .route(&paths.logo(), get(views::public_status::logo))
}
