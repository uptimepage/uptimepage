//! Server-rendered escalation-policy pages under `/settings/escalation`: a list
//! (with the org-default selector and row actions) and a policy builder form.
//!
//! Mutations are driven from the page against the JSON API
//! (`/api/v1/escalation-policies`), so this module only renders chrome, the
//! choices of what a level pages, and prefills the builder. The org is resolved
//! by [`CurrentOrg`] exactly as the API resolves it. Editing/creating a policy
//! is owner-only — the API enforces it; a non-owner sees the page but a
//! mutation returns 403, mirroring the other owner-config surfaces. The plan
//! lock behaves as on the on-call page.

use askama::Template;
use askama_web::WebTemplate;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Redirect, Response};
use chrono::Utc;
use uuid::Uuid;

use crate::app::AppState;
use crate::domain::{EscalationStep, EscalationTarget, OrgId, PolicyUse};
use crate::duration::exact_duration;
use crate::error::AppError;
use crate::request::{AuthedBrowser, CurrentOrg, CurrentUser};
use crate::templates::filters;
use crate::web::error::WebResult;
use crate::web::views::escalation_targets::{Pageable, Pageables};
use crate::web::views::resolve_org;
use crate::web::views::team_lock::{TeamLock, plan_locked, shows_teaser, team_lock};

const TAB_ESCALATION: &str = "escalation";

pub struct PolicyRow {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub levels: Vec<LevelLine>,
    pub repeat_count: i32,
    pub is_default: bool,
    /// What pages through it, as `3 monitors`.
    pub used_by: Vec<String>,
    /// What deleting it does, for the confirmation.
    pub on_delete: String,
}

/// One level as the list shows it.
pub struct LevelLine {
    pub level: i32,
    /// The wait since the level before; `None` for the first.
    pub after: Option<String>,
    pub targets: Vec<Pageable>,
}

impl LevelLine {
    pub fn reaches_someone(&self) -> bool {
        self.targets.iter().any(|t| t.reaches)
    }
}

fn level_lines(steps: &[EscalationStep], among: &Pageables) -> Vec<LevelLine> {
    let waits = steps
        .iter()
        .map(|s| Some(exact_duration(s.delay_secs.unsigned_abs().into())));
    std::iter::once(None)
        .chain(waits)
        .zip(steps)
        .map(|(after, s)| LevelLine {
            level: s.level,
            after,
            targets: among.of(s),
        })
        .collect()
}

fn used_by(used: PolicyUse) -> Vec<String> {
    [
        (used.monitors, "monitor"),
        (used.groups, "group"),
        (used.alert_sources, "alert source"),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, what)| format!("{n} {what}{}", if n == 1 { "" } else { "s" }))
    .collect()
}

/// `other_default` is the org default this policy is not.
fn on_delete(name: &str, used: PolicyUse, is_default: bool, other_default: Option<&str>) -> String {
    let users = used_by(used);
    let mut out = if users.is_empty() {
        format!("No monitor, group or alert source pages through {name} now.")
    } else {
        let then = match other_default {
            Some(default) => format!("page through the org default, {default}, instead"),
            None => "page only the channels bound to them, if any, without a ladder".to_owned(),
        };
        format!("{name} is used by {}. They will {then}.", users.join(", "))
    };
    if is_default {
        out.push_str(" It is the org default, and nothing takes its place.");
    }
    match used.idle {
        0 => {}
        1 => out.push_str(
            " It is also cleared from 1 monitor or group that does not page through it now.",
        ),
        n => out.push_str(&format!(
            " It is also cleared from {n} monitors or groups that do not page through it now."
        )),
    }
    out.push_str(" An open incident still escalating through it stops there.");
    out
}

/// One option in a `<select>` / checkbox set.
pub struct Choice {
    pub id: String,
    pub name: String,
    pub selected: bool,
}

#[derive(Template, WebTemplate)]
#[template(path = "settings/escalation.html")]
pub struct EscalationPage {
    pub active_tab: &'static str,
    pub lock: Option<TeamLock>,
}

impl EscalationPage {
    fn teaser(&self) -> bool {
        shows_teaser(&self.lock)
    }
}

#[derive(Template, WebTemplate)]
#[template(path = "settings/escalation_partial.html")]
pub struct EscalationPartial {
    pub policies: Vec<PolicyRow>,
    /// Policy choices for the org-default selector (the current default marked).
    pub default_choices: Vec<Choice>,
    pub has_default: bool,
    /// No add button above to point an empty list at.
    pub locked: bool,
}

/// The waits offered as one click; any other is typed under custom.
const DELAY_PRESETS: [&str; 6] = ["1m", "5m", "10m", "15m", "30m", "1h"];

/// One channel, schedule or person offered on a level.
pub struct TargetChoice {
    pub target: Pageable,
    pub selected: bool,
}

/// One level row in the builder, with everything it can page offered as a
/// checkbox.
/// The rung number is rendered from the row's position (`loop.index`) — the JS
/// renumbers on add/remove — so the level value itself is not carried here.
pub struct LevelModel {
    /// Wait before the next level, as a duration such as `5m`.
    pub delay: String,
    pub channels: Vec<TargetChoice>,
    /// On-call schedules, each paging whoever it has on call at the time.
    pub schedules: Vec<TargetChoice>,
    /// Members, paged through the channels they picked for themselves.
    pub people: Vec<TargetChoice>,
}

impl LevelModel {
    /// Every choice in `among`, those in `targets` checked.
    fn new(delay: String, among: &Pageables, targets: &[EscalationTarget]) -> Self {
        let paged: Vec<&Pageable> = targets.iter().filter_map(|t| among.find(t)).collect();
        let choices = |of: &[Pageable]| -> Vec<TargetChoice> {
            of.iter()
                .map(|p| TargetChoice {
                    selected: paged.contains(&p),
                    target: p.clone(),
                })
                .collect()
        };
        Self {
            delay,
            channels: choices(&among.channels),
            schedules: choices(&among.schedules),
            people: choices(&among.people),
        }
    }

    /// Nothing checked and the default five-minute wait.
    fn blank(among: &Pageables) -> Self {
        Self::new("5m".into(), among, &[])
    }

    pub fn delay_presets(&self) -> &'static [&'static str] {
        &DELAY_PRESETS
    }

    pub fn delays_after(&self, preset: &str) -> bool {
        self.delay == preset
    }

    pub fn custom_delay(&self) -> bool {
        !DELAY_PRESETS.contains(&self.delay.as_str())
    }
}

pub struct PolicyFormModel {
    pub mode: &'static str,
    pub action: String,
    pub submit_method: &'static str,
    pub name: String,
    pub description: String,
    pub repeat_count: i32,
    pub levels: Vec<LevelModel>,
    /// What "add level" clones: every choice unchecked, the default wait.
    pub blank_level: LevelModel,
    /// True when the org has no channels yet (the builder warns + links out).
    pub no_channels: bool,
}

#[derive(Template, WebTemplate)]
#[template(path = "settings/escalation_form.html")]
pub struct PolicyFormPage {
    pub active_tab: &'static str,
    pub form: PolicyFormModel,
}

pub async fn index(
    _auth: AuthedBrowser,
    CurrentUser(user): CurrentUser,
    State(state): State<AppState>,
    org: Result<CurrentOrg, AppError>,
) -> WebResult<Response> {
    let org = match resolve_org(org, "/settings/escalation") {
        Ok(o) => o,
        Err(resp) => return Ok(*resp),
    };
    let lock = team_lock(&state, org, user, async {
        Ok(!state.escalation_policy_store.list(org).await?.is_empty())
    })
    .await?;
    Ok(EscalationPage {
        active_tab: TAB_ESCALATION,
        lock,
    }
    .into_response())
}

pub async fn list_partial(
    State(state): State<AppState>,
    org: Result<CurrentOrg, AppError>,
) -> WebResult<Response> {
    let org = match resolve_org(org, "/settings/escalation") {
        Ok(o) => o,
        Err(resp) => return Ok(*resp),
    };
    let store = &state.escalation_policy_store;
    let (policies, default_id, mut usage, among) = tokio::try_join!(
        async { Ok(store.list_full(org).await?) },
        async { Ok(store.org_default(org).await?) },
        async { Ok(store.usage(org).await?) },
        Pageables::load(&state, org, Utc::now()),
    )?;
    let default_name = policies
        .iter()
        .find(|p| Some(p.id) == default_id)
        .map(|p| p.name.clone());
    let default_choices = policies
        .iter()
        .map(|p| Choice {
            id: p.id.to_string(),
            name: p.name.clone(),
            selected: Some(p.id) == default_id,
        })
        .collect();
    let rows: Vec<PolicyRow> = policies
        .into_iter()
        .map(|p| {
            let is_default = Some(p.id) == default_id;
            let used = usage.remove(&p.id).unwrap_or_default();
            let other_default = default_name.as_deref().filter(|_| !is_default);
            PolicyRow {
                id: p.id.to_string(),
                on_delete: on_delete(&p.name, used, is_default, other_default),
                levels: level_lines(&p.steps, &among),
                name: p.name,
                description: p.description,
                repeat_count: p.repeat_count,
                is_default,
                used_by: used_by(used),
            }
        })
        .collect();
    let locked = rows.is_empty() && plan_locked(&state, org).await?;
    Ok(EscalationPartial {
        policies: rows,
        default_choices,
        has_default: default_id.is_some(),
        locked,
    }
    .into_response())
}

pub async fn new_form(
    State(state): State<AppState>,
    org: Result<CurrentOrg, AppError>,
) -> WebResult<Response> {
    let org = match resolve_org(org, "/settings/escalation/new") {
        Ok(o) => o,
        Err(resp) => return Ok(*resp),
    };
    if plan_locked(&state, org).await? {
        return Ok(Redirect::to("/settings/escalation").into_response());
    }
    let among = Pageables::load(&state, org, Utc::now()).await?;
    let form = PolicyFormModel {
        mode: "create",
        action: "/api/v1/escalation-policies".into(),
        submit_method: "POST",
        name: String::new(),
        description: String::new(),
        repeat_count: 0,
        levels: vec![LevelModel::blank(&among)],
        blank_level: LevelModel::blank(&among),
        no_channels: among.channels.is_empty(),
    };
    Ok(PolicyFormPage {
        active_tab: TAB_ESCALATION,
        form,
    }
    .into_response())
}

pub async fn edit_form(
    State(state): State<AppState>,
    org: Result<CurrentOrg, AppError>,
    Path(id): Path<Uuid>,
) -> WebResult<Response> {
    let org = match resolve_org(org, &format!("/settings/escalation/{id}/edit")) {
        Ok(o) => o,
        Err(resp) => return Ok(*resp),
    };
    let policy = state
        .escalation_policy_store
        .get(org, id)
        .await?
        .ok_or_else(|| {
            AppError::not_found("ESCALATION_POLICY_NOT_FOUND", "escalation policy not found")
        })?;
    let among = Pageables::load(&state, org, Utc::now()).await?;
    let mut levels: Vec<LevelModel> = policy
        .steps
        .iter()
        .map(|step| {
            let delay = exact_duration(step.delay_secs.unsigned_abs().into());
            LevelModel::new(delay, &among, &step.targets)
        })
        .collect();
    if levels.is_empty() {
        levels.push(LevelModel::blank(&among));
    }
    let form = PolicyFormModel {
        mode: "edit",
        action: format!("/api/v1/escalation-policies/{}", policy.id),
        submit_method: "PATCH",
        name: policy.name,
        description: policy.description.unwrap_or_default(),
        repeat_count: policy.repeat_count,
        levels,
        blank_level: LevelModel::blank(&among),
        no_channels: among.channels.is_empty(),
    };
    Ok(PolicyFormPage {
        active_tab: TAB_ESCALATION,
        form,
    }
    .into_response())
}

/// A monitor's escalation as its form shows it.
pub struct MonitorBinding {
    /// Every org policy, the monitor's own binding marked selected.
    pub choices: Vec<Choice>,
    /// What an unbound monitor escalates through; empty when bound.
    pub hint: String,
    /// Paged through a policy, its own or the org default.
    pub escalating: bool,
}

/// Per-monitor escalation selector choices + an "inheriting …" hint, shared by
/// the monitor form's Alerts section.
pub async fn monitor_binding(
    state: &AppState,
    org: OrgId,
    target_id: Uuid,
) -> WebResult<MonitorBinding> {
    let own = state
        .escalation_policy_store
        .target_policy(org, target_id)
        .await?;
    policy_binding(state, org, own, "monitor").await
}

/// [`monitor_binding`] for whatever is bound to `own`: a monitor or a group.
pub async fn policy_binding(
    state: &AppState,
    org: OrgId,
    own: Option<Uuid>,
    subject: &str,
) -> WebResult<MonitorBinding> {
    let simple_mode =
        format!("No escalation policy: pages this {subject}'s channels, without a ladder.");
    let policies = state.escalation_policy_store.list(org).await?;
    if policies.is_empty() {
        return Ok(MonitorBinding {
            choices: Vec::new(),
            hint: simple_mode,
            escalating: false,
        });
    }
    let choices = policies
        .iter()
        .map(|p| Choice {
            id: p.id.to_string(),
            name: p.name.clone(),
            selected: Some(p.id) == own,
        })
        .collect();
    if own.is_some() {
        return Ok(MonitorBinding {
            choices,
            hint: String::new(),
            escalating: true,
        });
    }
    let inherited = state
        .escalation_policy_store
        .org_default(org)
        .await?
        .and_then(|d| policies.iter().find(|p| p.id == d));
    Ok(MonitorBinding {
        choices,
        hint: inherited.map_or_else(
            || simple_mode,
            |p| format!("Inheriting the org default: {}", p.name),
        ),
        escalating: inherited.is_some(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::EscalationTargetType;

    fn pageable(n: u128, name: &str, note: Option<&str>, reaches: bool) -> Pageable {
        Pageable {
            id: Uuid::from_u128(n),
            name: name.into(),
            note: note.map(str::to_owned),
            reaches,
        }
    }

    fn among() -> Pageables {
        Pageables {
            channels: vec![
                pageable(1, "Ops", None, true),
                pageable(2, "Old pager", Some("off"), false),
            ],
            schedules: vec![pageable(3, "Primary", Some("olena"), true)],
            people: vec![pageable(4, "taras@example.com", None, true)],
        }
    }

    fn target(target_type: EscalationTargetType, n: u128) -> EscalationTarget {
        let id = |of| (target_type == of).then(|| Uuid::from_u128(n));
        EscalationTarget {
            id: Uuid::nil(),
            target_type,
            user_id: id(EscalationTargetType::User),
            schedule_id: id(EscalationTargetType::Schedule),
            channel_id: id(EscalationTargetType::Channel),
        }
    }

    fn form(mode: &'static str, levels: Vec<LevelModel>) -> String {
        PolicyFormPage {
            active_tab: TAB_ESCALATION,
            form: PolicyFormModel {
                mode,
                action: "/api/v1/escalation-policies".into(),
                submit_method: "POST",
                name: String::new(),
                description: String::new(),
                repeat_count: 0,
                levels,
                blank_level: LevelModel::blank(&among()),
                no_channels: false,
            },
        }
        .render()
        .unwrap()
    }

    /// The label around the checkbox for `n`, on the first level.
    fn token(html: &str, n: u128) -> &str {
        let at = html
            .find(&format!(r#"value="{}""#, Uuid::from_u128(n)))
            .unwrap();
        &html[at..at + html[at..].find("</label>").unwrap()]
    }

    fn step(level: i32, delay_secs: i32, targets: Vec<EscalationTarget>) -> EscalationStep {
        EscalationStep {
            id: Uuid::nil(),
            level,
            delay_secs,
            targets,
        }
    }

    fn row(steps: &[EscalationStep], used: PolicyUse, default: Option<&str>) -> PolicyRow {
        PolicyRow {
            id: "abc".into(),
            name: "Production".into(),
            description: Some("on-call ladder".into()),
            levels: level_lines(steps, &among()),
            repeat_count: 1,
            is_default: default.is_none(),
            on_delete: on_delete("Production", used, default.is_none(), default),
            used_by: used_by(used),
        }
    }

    fn list(row: PolicyRow) -> String {
        let html = EscalationPartial {
            default_choices: vec![Choice {
                id: "abc".into(),
                name: "Production".into(),
                selected: row.is_default,
            }],
            has_default: row.is_default,
            policies: vec![row],
            locked: false,
        }
        .render()
        .unwrap();
        html.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn the_list_says_who_each_level_pages_and_how_long_it_waits_first() {
        let html = list(row(
            &[
                step(1, 300, vec![target(EscalationTargetType::Schedule, 3)]),
                step(
                    2,
                    600,
                    vec![
                        target(EscalationTargetType::Channel, 1),
                        target(EscalationTargetType::User, 4),
                    ],
                ),
            ],
            PolicyUse::default(),
            None,
        ));
        let (first, second) = html.split_once("after 5m").unwrap();
        assert!(first.contains("Primary"), "{first}");
        assert!(first.contains("· olena"), "{first}");
        assert!(second.contains("Ops"), "{second}");
        assert!(second.contains("taras@example.com"), "{second}");
        assert!(!html.contains("after 10m"), "{html}");
        assert!(!html.contains("reaches no one"), "{html}");
        assert!(html.contains("2×"), "{html}");
    }

    #[test]
    fn the_list_warns_of_a_level_that_reaches_no_one() {
        let off = target(EscalationTargetType::Channel, 2);
        let deleted = target(EscalationTargetType::Channel, 99);
        for targets in [vec![off], vec![deleted], vec![]] {
            let html = list(row(&[step(1, 0, targets)], PolicyUse::default(), None));
            assert!(html.contains("reaches no one"), "{html}");
        }
    }

    #[test]
    fn the_list_warns_of_a_policy_with_no_levels() {
        let html = list(row(&[], PolicyUse::default(), None));
        assert!(html.contains("no levels, reaches no one"), "{html}");
    }

    #[test]
    fn the_list_counts_what_pages_through_a_policy() {
        let used = PolicyUse {
            monitors: 1,
            groups: 0,
            alert_sources: 2,
            idle: 0,
        };
        let html = list(row(&[], used, Some("Fallback")));
        assert!(html.contains(">1 monitor<"), "{html}");
        assert!(html.contains(">2 alert sources<"), "{html}");
        assert!(!html.contains("group"), "{html}");
        assert!(!html.contains(">default<"), "{html}");
        assert!(
            html.contains(
                "Production is used by 1 monitor, 2 alert sources. \
                 They will page through the org default, Fallback, instead."
            ),
            "{html}"
        );

        let html = list(row(&[], used, None));
        assert!(html.contains(">default<"), "{html}");
        assert!(
            html.contains(
                "They will page only the channels bound to them, if any, without a ladder. \
                 It is the org default, and nothing takes its place."
            ),
            "{html}"
        );
        assert!(list(row(&[], PolicyUse::default(), None)).contains("nothing yet"));
    }

    #[test]
    fn deleting_an_unused_policy_says_what_it_still_clears() {
        let idle = |idle| PolicyUse {
            idle,
            ..PolicyUse::default()
        };
        assert_eq!(
            on_delete("Nights", idle(0), false, Some("Production")),
            "No monitor, group or alert source pages through Nights now. \
             An open incident still escalating through it stops there."
        );
        assert_eq!(
            on_delete("Nights", idle(0), true, None),
            "No monitor, group or alert source pages through Nights now. \
             It is the org default, and nothing takes its place. \
             An open incident still escalating through it stops there."
        );
        assert_eq!(
            on_delete("Nights", idle(2), false, None),
            "No monitor, group or alert source pages through Nights now. \
             It is also cleared from 2 monitors or groups that do not page through it now. \
             An open incident still escalating through it stops there."
        );
    }

    #[test]
    fn list_renders_default_selector_and_rows() {
        let html = list(row(&[], PolicyUse::default(), None));
        assert!(html.contains("data-default-select"));
        assert!(html.contains("selected"));
        assert!(html.contains("on-call ladder"));
        assert!(html.contains(r#"hx-delete="/api/v1/escalation-policies/abc""#));
        assert!(html.contains("escalation:refresh"));
    }

    #[test]
    fn empty_list_renders_onboarding() {
        let html = EscalationPartial {
            policies: vec![],
            default_choices: vec![],
            has_default: false,
            locked: false,
        }
        .render()
        .unwrap();
        assert!(html.contains("# no escalation policies yet"));
        assert!(html.contains("add one above"));
    }

    #[test]
    fn empty_locked_list_points_at_the_plan_not_a_missing_button() {
        let html = EscalationPartial {
            policies: vec![],
            default_choices: vec![],
            has_default: false,
            locked: true,
        }
        .render()
        .unwrap();
        assert!(!html.contains("add one above"));
        assert!(html.contains("Team plan"));
    }

    fn page(lock: Option<TeamLock>) -> String {
        EscalationPage {
            active_tab: TAB_ESCALATION,
            lock,
        }
        .render()
        .unwrap()
    }

    fn locked(teaser: bool) -> Option<TeamLock> {
        Some(TeamLock {
            payer: false,
            teaser,
        })
    }

    #[test]
    fn page_offers_add_policy_when_the_plan_allows() {
        let html = page(None);
        assert!(html.contains(r#"href="/settings/escalation/new""#));
        assert!(!html.contains("Team plan"));
    }

    #[test]
    fn locked_org_with_nothing_built_sees_the_pitch_not_the_page() {
        let html = page(locked(true));
        assert!(html.contains("Team plan"));
        assert!(html.contains("Ask the account owner"));
        assert!(!html.contains(r#"href="/settings/escalation/new""#));
        assert!(!html.contains("hx-get=\"/web/partials/settings/escalation\""));
    }

    #[test]
    fn downgraded_org_keeps_its_policies_under_a_notice() {
        let html = page(locked(false));
        assert!(html.contains("keep paging"));
        assert!(html.contains("hx-get=\"/web/partials/settings/escalation\""));
        assert!(!html.contains(r#"href="/settings/escalation/new""#));
    }

    #[test]
    fn new_form_offers_everything_a_level_can_page_unchecked() {
        let html = form("create", vec![LevelModel::blank(&among())]);
        assert!(html.starts_with("<!doctype html>"));
        assert!(html.contains(r#"data-action="/api/v1/escalation-policies""#));
        assert!(html.contains(r#"data-method="POST""#));
        for (n, name) in [(1, "Ops"), (3, "Primary · olena"), (4, "taras@example.com")] {
            let token = token(&html, n);
            assert!(token.contains(name), "{token}");
            assert!(!token.contains("checked"), "{token}");
        }
    }

    #[test]
    fn a_target_that_cannot_carry_a_page_says_why_and_is_not_marked_reachable() {
        let html = form("create", vec![LevelModel::blank(&among())]);
        let off = token(&html, 2);
        assert!(off.contains("Old pager · off"), "{off}");
        assert!(!off.contains("data-reaches"), "{off}");
        assert!(token(&html, 1).contains("data-reaches"));
    }

    #[test]
    fn a_wait_off_the_presets_is_typed_under_custom() {
        let at = |delay: &str| LevelModel::new(delay.into(), &among(), &[]);
        assert!(at("5m").delays_after("5m"));
        assert!(!at("5m").custom_delay());
        assert!(at("45m").custom_delay());
        assert!(at("0s").custom_delay());
    }

    #[test]
    fn a_saved_level_checks_exactly_what_it_pages() {
        let level = LevelModel::new(
            "0s".into(),
            &among(),
            &[
                target(EscalationTargetType::User, 4),
                target(EscalationTargetType::Schedule, 3),
                // Deleted since the level was saved.
                target(EscalationTargetType::Channel, 9),
            ],
        );
        let html = form("edit", vec![level]);
        assert!(token(&html, 4).contains("checked"));
        assert!(token(&html, 3).contains("checked"));
        assert!(!token(&html, 1).contains("checked"));
        assert!(html.contains(r#"value="0s""#));
    }
}
