//! Org-wide operator incidents console: a management surface for the
//! operational lifecycle (acknowledge / resolve / reopen / declare / note),
//! distinct from the per-monitor incident history under `/targets/{id}`.

mod actors;
mod alert_action;
mod console;
mod detail;
mod forms;
mod ladder;
mod reports;
#[cfg(test)]
mod tests;

use std::collections::HashMap;

use uuid::Uuid;

use crate::app::AppState;
use crate::domain::{IncidentState, OrgId, UserId};
use crate::storage::orgs::list_members;
use crate::web::error::WebResult;

pub(crate) use actors::ack_list;
pub use alert_action::{acknowledge, acknowledge_page, resolve, resolve_page};
pub use console::{list, list_partial};
pub use detail::detail;
pub use forms::{declare_form, edit_form, postmortem_form};
pub use reports::reports;

pub struct OwnerOption {
    pub value: String,
    pub label: String,
    pub selected: bool,
}

/// An incident owner rendered as a deterministic initials avatar.
#[derive(Clone)]
pub struct OwnerAvatar {
    pub initials: String,
    pub color: String,
    pub label: String,
}

fn member_avatar(u: UserId, members: &HashMap<UserId, String>) -> Option<OwnerAvatar> {
    members.get(&u).map(|email| OwnerAvatar {
        initials: crate::web::avatar::initials_from(email),
        color: crate::web::avatar::avatar_color(u.0),
        label: email.clone(),
    })
}

/// A member incident that is open below its group's rule, so nobody was
/// alerted for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BelowRule {
    pub group_id: String,
    pub group_name: String,
    /// How many members the group asks to fail, and how many are failing.
    pub need: u32,
    pub failing: u32,
    pub watched: u32,
}

/// The incidents among `incidents` that wait below their group's rule, by id.
async fn below_rule(
    state: &AppState,
    org: OrgId,
    incidents: &[crate::domain::OpsIncident],
) -> WebResult<HashMap<Uuid, BelowRule>> {
    let waiting: Vec<(Uuid, Uuid)> = incidents
        .iter()
        .filter(|i| i.ended_at.is_none() && i.group.waits())
        .filter_map(|i| Some((i.id, i.group.routed_group_id?)))
        .collect();
    if waiting.is_empty() {
        return Ok(HashMap::new());
    }
    let Some(pool) = state.db.as_ref() else {
        return Ok(HashMap::new());
    };
    let groups = state.monitor_group_store.list(org).await?;
    // As the judge counts them, so a failure routed here before its monitor
    // left the group still counts.
    let mut judged = HashMap::new();
    for (_, group) in &waiting {
        if !judged.contains_key(group) {
            let standing = crate::storage::group_incidents::standing(pool, org, *group).await?;
            judged.insert(*group, standing.counts);
        }
    }
    Ok(waiting
        .into_iter()
        .filter_map(|(incident, group)| {
            let g = groups.iter().find(|g| g.id == group)?;
            let counts = judged.get(&group).copied().unwrap_or_default();
            Some((
                incident,
                BelowRule {
                    group_id: group.to_string(),
                    group_name: g.name.clone(),
                    need: g.rule.need(counts.candidates()),
                    failing: counts.failing,
                    watched: counts.candidates(),
                },
            ))
        })
        .collect())
}

/// A group incident's name: its group's, marked once the group is deleted.
fn group_label(inc: &crate::domain::OpsIncident) -> Option<String> {
    let g = inc.group.group.as_ref()?;
    Some(match g.id {
        Some(_) => g.name.clone(),
        None => format!("{} (deleted)", g.name),
    })
}

/// The monitor, group or alert source it is about, as last named before a
/// delete.
fn subject(inc: &crate::domain::OpsIncident) -> Option<String> {
    inc.target_name
        .clone()
        .or_else(|| group_label(inc))
        .or_else(|| inc.alert.source_name())
}

/// Title, else the monitor it is about.
fn incident_label(title: Option<String>, monitor_name: Option<String>) -> String {
    title
        .or(monitor_name)
        .unwrap_or_else(|| "Untitled incident".to_string())
}

fn state_label(s: IncidentState) -> &'static str {
    match s {
        IncidentState::Triggered => "triggered",
        IncidentState::Acknowledged => "acknowledged",
        IncidentState::Resolved => "resolved",
    }
}

/// User id → email label for the org, for rendering "acknowledged by …".
pub(crate) async fn members_map(
    state: &AppState,
    org: OrgId,
) -> WebResult<HashMap<UserId, String>> {
    let Some(pool) = &state.db else {
        return Ok(HashMap::new());
    };
    let members = list_members(pool, org).await?;
    Ok(members
        .into_iter()
        .map(|m| (m.membership.user_id, m.email))
        .collect())
}

/// A status page an incident with no monitor can be posted to.
pub struct PageChoice {
    pub id: String,
    pub name: String,
    pub selected: bool,
}

async fn page_choices(
    state: &AppState,
    org: OrgId,
    selected: &[Uuid],
) -> WebResult<Vec<PageChoice>> {
    Ok(state
        .status_page_store
        .list(org)
        .await?
        .into_iter()
        .map(|p| PageChoice {
            selected: selected.contains(&p.id.0),
            id: p.id.0.to_string(),
            name: p.name,
        })
        .collect())
}

/// Humanise a mean duration in seconds to a compact `1h 3m` / `5m 12s` / `8s`.
fn fmt_secs(secs: Option<f64>) -> Option<String> {
    let s = secs?.round().max(0.0) as u64;
    Some(if s >= 3600 {
        format!("{}h {}m", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{}m {}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    })
}
