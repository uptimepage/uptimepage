//! A link sent out of the app names its org with `?org=`. Every operator page
//! load honors it before its handler: the org in use opens the page, another
//! org the viewer belongs to offers a switch that only the click makes, and
//! any other org reads like a page that does not exist. Fragments and writes
//! pass through to their handlers.

use crate::common;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use serde_json::json;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use uptimepage::domain::{AlertAction, OrgId, Role, UserId};
use uptimepage::notifier::ack_page::AlertLink;
use uuid::Uuid;

const TITLE: &str = "db unreachable";

/// A browser page load: GET or `method`, asking for HTML.
fn load(method: &str, path: &str, cookie: Option<&str>) -> axum::http::request::Builder {
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header(header::ACCEPT, "text/html")
        .header("x-requested-with", "uptimepage");
    match cookie {
        Some(cookie) => req.header(header::COOKIE, cookie),
        None => req,
    }
}

async fn answer(
    app: &Router,
    req: axum::http::request::Builder,
) -> (StatusCode, Option<String>, String) {
    let resp = app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let location = resp
        .headers()
        .get(header::LOCATION)
        .map(|v| v.to_str().unwrap().to_owned());
    (status, location, common::body_text(resp).await)
}

async fn send(
    app: &Router,
    method: &str,
    path: &str,
    cookie: Option<&str>,
) -> (StatusCode, Option<String>, String) {
    answer(app, load(method, path, cookie)).await
}

/// One org on the in-memory app, its member signed in and working in it.
async fn in_memory() -> (Router, Router, OrgId, Uuid) {
    let state = common::build_test_app_state(|_| {});
    let org = common::test_org_id();
    let id = common::declare_incident(state.incident_ops_store.as_ref(), org, TITLE).await;
    let signed_out = uptimepage::build_app_router(state, CancellationToken::new());
    let signed_in =
        common::with_session(signed_out.clone(), UserId(Uuid::now_v7()), Some(org), None);
    (signed_in, signed_out, org, id)
}

#[tokio::test]
async fn a_link_without_an_org_opens_as_before() {
    let (app, _, _, id) = in_memory().await;
    let (status, _, body) = send(&app, "GET", &format!("/incidents/{id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(TITLE), "{body}");
}

#[tokio::test]
async fn a_link_for_the_org_in_use_opens_the_page() {
    let (app, _, org, id) = in_memory().await;
    let path = format!("/incidents/{id}?org={}", org.0);
    let (status, _, body) = send(&app, "GET", &path, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(TITLE), "{body}");
    assert!(!body.contains("switch and open"), "{body}");
}

/// No hint the org or the incident exists: the answer is the one an unknown
/// incident gets.
#[tokio::test]
async fn an_org_the_viewer_is_not_in_or_no_org_at_all_reads_as_not_found() {
    let (app, _, _, id) = in_memory().await;
    let (_, _, unknown) = send(&app, "GET", &format!("/incidents/{}", Uuid::now_v7()), None).await;
    for org in [Uuid::now_v7().to_string(), "acme".into(), String::new()] {
        let path = format!("/incidents/{id}?org={org}");
        let (status, _, body) = send(&app, "GET", &path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(body, unknown, "{path}");
    }
}

/// A fragment or a write is the handler's to answer, whatever org it names.
#[tokio::test]
async fn a_fragment_or_a_write_reaches_its_handler() {
    let (app, _, _, id) = in_memory().await;
    let path = format!("/incidents/{id}?org={}", Uuid::now_v7());
    let (status, _, body) =
        answer(&app, load("GET", &path, None).header("hx-request", "true")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains(TITLE), "{body}");
    let (status, _, _) = send(&app, "POST", &path, None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
}

/// Signing in brings the visitor back to the link, org and all.
#[tokio::test]
async fn a_signed_out_visitor_signs_in_back_to_the_same_link() {
    let (_, app, org, id) = in_memory().await;
    for path in [
        format!("/incidents/{id}?org={}", org.0),
        format!(
            "/settings/notifications/{}/edit?org={}",
            Uuid::now_v7(),
            org.0
        ),
    ] {
        let (status, location, _) = send(&app, "GET", &path, None).await;
        assert!(status.is_redirection(), "{path}: {status}");
        let back = uptimepage::auth::url::url_encode(&path);
        assert_eq!(
            location.as_deref(),
            Some(format!("/login?redirect_after={back}").as_str()),
            "{path}"
        );
    }
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn a_member_of_another_org_switches_on_the_click_not_on_the_link() {
    let Some(pool) = common::pg_pool_from_env().await else {
        return;
    };
    let (app, org_a, state) = common::build_test_app_with_pg_state(pool.clone(), |_| {}).await;
    let org_b = common::insert_org(&pool, "Acme Payments").await;
    let org_c = common::insert_org(&pool, "Someone Else").await;
    let user = common::make_user(&pool, "orglink").await;
    common::insert_membership(&pool, user, org_a, Role::Member).await;
    common::insert_membership(&pool, user, org_b, Role::Member).await;
    let cfg = common::test_config(|_| {});
    let created =
        uptimepage::auth::session::create(&pool, &cfg.auth.session, user, Some(org_a), None, None)
            .await
            .expect("session");
    let cookie_header = format!("{}={}", cfg.auth.session.cookie_name, created.cookie_token);
    let cookie = Some(cookie_header.as_str());
    let incidents = state.incident_ops_store.as_ref();
    let mine = common::declare_incident(incidents, org_a, TITLE).await;
    let id = common::declare_incident(incidents, org_b, TITLE).await;
    let channel =
        common::slack_alert_channel(state.notification_channel_store.as_ref(), org_b, false).await;
    let link = format!("/incidents/{id}?org={}", org_b.0);

    for page in [
        link.clone(),
        format!("/settings/notifications/{channel}/edit?org={}", org_b.0),
    ] {
        let (status, _, body) = send(&app, "GET", &page, cookie).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert!(body.contains("Acme Payments"), "{page}: {body}");
        assert!(body.contains("switch and open"), "{page}: {body}");
        assert!(
            body.contains(&format!(r#"data-switch-org="{}""#, org_b.0)),
            "{page}: {body}"
        );
    }
    let (_, _, body) = send(&app, "GET", &link, cookie).await;
    assert!(
        !body.contains(TITLE),
        "the incident waits for the switch: {body}"
    );
    assert_eq!(
        common::session_active_org(&pool, &created.row.id).await,
        Some(org_a.0),
        "a GET moves nobody"
    );

    // A fragment naming org B is the handler's, which works in org A.
    let (status, _, body) = answer(
        &app,
        load("GET", &format!("/incidents/{mine}?org={}", org_b.0), cookie)
            .header("hx-request", "true"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.contains("switch and open"), "{body}");
    let (status, _, body) = send(&app, "POST", &link, cookie).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{body}");

    // Not a member: the same answer as an unknown incident in the org in use.
    let (_, _, unknown) = send(
        &app,
        "GET",
        &format!("/incidents/{}", Uuid::now_v7()),
        cookie,
    )
    .await;
    let (status, _, body) = send(
        &app,
        "GET",
        &format!("/incidents/{id}?org={}", org_c.0),
        cookie,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "not a member of that org");
    assert_eq!(body, unknown);

    // The alert's own pages still read the org themselves, and their "view
    // incident" names it, so a new tab lands on the switch page.
    let ack = AlertLink {
        org: org_b,
        channel,
        episode: 0,
    }
    .path(AlertAction::Acknowledge, id);
    let (status, _, body) = send(&app, "GET", &ack, cookie).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("data-alert-action"), "{body}");
    assert!(!body.contains("switch and open"), "{body}");
    assert!(body.contains(&format!(r#"href="{link}""#)), "{body}");
    assert_eq!(
        common::session_active_org(&pool, &created.row.id).await,
        Some(org_a.0)
    );

    // The click: switch, then the same link opens the incident.
    let resp = app
        .clone()
        .oneshot(
            Request::post("/api/v1/me/active-org")
                .header(header::COOKIE, cookie_header.as_str())
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-requested-with", "uptimepage")
                .body(Body::from(json!({ "org_id": org_b.0 }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let (status, _, body) = send(&app, "GET", &link, cookie).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(TITLE), "{body}");
    assert!(!body.contains("switch and open"), "{body}");
}
