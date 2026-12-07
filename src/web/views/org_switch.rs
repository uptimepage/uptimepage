//! An operator page link that names its org, as an alert's or a mail's does,
//! opens in that org. The gate sits in front of every operator page load, so
//! no handler reads the parameter itself; fragments and writes pass through.
//! A link for another of the viewer's orgs offers to switch there; opening it
//! switches nothing, the click does. An org the viewer does not belong to
//! reads exactly like a page that does not exist.

use askama::Template;
use askama_web::WebTemplate;
use axum::extract::{FromRequestParts, Request, State};
use axum::http::Uri;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use uuid::Uuid;

use crate::app::AppState;
use crate::auth::url::ORG_PARAM;
use crate::domain::{OrgId, UserId};
use crate::request::Session;
use crate::request::auth::return_path;
use crate::request::nav_identity::is_app_page_load;
use crate::templates::filters;
use crate::web::error::{self, WebResult};

#[derive(Template, WebTemplate)]
#[template(path = "org_switch.html")]
pub struct OrgSwitchPage {
    pub org_id: String,
    pub org_name: String,
    /// The link that was opened, followed again once the switch is made.
    pub target: String,
}

pub async fn gate(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let Some(raw) = named_org(&state, &req) else {
        return next.run(req).await;
    };
    let (mut parts, body) = req.into_parts();
    let session = Session::from_request_parts(&mut parts, &state)
        .await
        .expect("Session extractor is infallible");
    let req = Request::from_parts(parts, body);
    // Signing in comes first: the page's own gate sends the visitor there and
    // back to this link.
    let Some(user) = session.user_id() else {
        return next.run(req).await;
    };
    let org = Uuid::parse_str(raw.trim()).ok().map(OrgId);
    if org.is_some() && org == session.active_org_id {
        return next.run(req).await;
    }
    match offer(&state, &session, user, org, req.uri()).await {
        Ok(Some(page)) => page.into_response(),
        Ok(None) => error::not_found().await,
        Err(e) => e.into_response(),
    }
}

/// The org a full operator page load names. A fragment or a write keeps its
/// handler's answer: a switch page has no place inside either.
fn named_org(state: &AppState, req: &Request) -> Option<String> {
    let raw = url::form_urlencoded::parse(req.uri().query()?.as_bytes())
        .find(|(k, _)| k == ORG_PARAM)?
        .1
        .into_owned();
    is_app_page_load(&state.request_state(), req).then_some(raw)
}

/// The switch page for an org the viewer belongs to, `None` for any other.
async fn offer(
    state: &AppState,
    session: &Session,
    user: UserId,
    org: Option<OrgId>,
    uri: &Uri,
) -> WebResult<Option<OrgSwitchPage>> {
    let Some(org) = org else {
        return Ok(None);
    };
    if !is_member(state, session, user, org).await? {
        return Ok(None);
    }
    let Some(pool) = state.db.as_ref() else {
        return Ok(None);
    };
    let Some(found) = crate::storage::orgs::get_org(pool, org).await? else {
        return Ok(None);
    };
    Ok(Some(OrgSwitchPage {
        org_id: org.0.to_string(),
        org_name: found.name,
        target: return_path(uri).to_owned(),
    }))
}

/// Whether the viewer belongs to `org`, which need not be the one they are
/// working in.
pub(crate) async fn is_member(
    state: &AppState,
    session: &Session,
    user: UserId,
    org: OrgId,
) -> WebResult<bool> {
    // In-memory stores carry no memberships; the injected session is the
    // test's word, as it is for `CurrentOrg`.
    let Some(pool) = state.db.as_ref() else {
        return Ok(session.active_org_id == Some(org));
    };
    Ok(crate::storage::orgs::is_active_member(pool, user, org).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page() -> String {
        OrgSwitchPage {
            org_id: "org-b".into(),
            org_name: "Acme Ops".into(),
            target: "/incidents/7?org=org-b".into(),
        }
        .render()
        .unwrap()
    }

    #[test]
    fn the_page_names_the_org_and_switches_only_on_the_click() {
        let html = page();
        assert!(html.contains("Acme Ops"), "{html}");
        assert!(html.contains(r#"data-switch-org="org-b""#), "{html}");
        assert!(html.contains(r#"href="/incidents/7?org=org-b""#), "{html}");
        assert!(html.contains("switch and open"), "{html}");
        assert!(html.contains("org_switch"), "script loaded");
        assert!(
            !html.contains('\u{2014}') && !html.contains('\u{2013}'),
            "{html}"
        );
    }
}
