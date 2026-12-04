//! The group settings page, `/groups/{id}`. Saves run from the page against
//! the JSON API (`/api/v1/groups/{id}`), so this module only renders.

use std::collections::HashMap;

use askama::Template;
use askama_web::WebTemplate;
use axum::extract::{Path, Query, State};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use uuid::Uuid;

use crate::app::AppState;
use crate::domain::{
    DownRule, GroupRule, GroupStanding, MemberCounts, MonitorGroup, OrgId, RULE_OUTLIVES_SWITCH,
    RuleEffect, Target, UserId, WriteSource,
};
use crate::error::{AppError, codes};
use crate::request::{AuthedBrowser, CurrentOrg};
use crate::storage::group_incidents::CountGap;
use crate::storage::{GroupUsage, TargetFilter};
use crate::templates::filters;
use crate::web::error::WebResult;
use crate::web::views::escalation::{Choice, policy_binding};
use crate::web::views::incidents::members_map;
use crate::web::views::targets_form::{
    ChannelChoice, SecondsChoice, channel_choices, renotify_choices,
};

/// Members listed on the page; the list's own pages show the rest.
const MEMBERS_SHOWN: usize = 500;

pub struct MemberRow {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    /// Its own channels, kept and muted while the group alerts as one.
    pub channels: Vec<String>,
    /// Its own policy, muted the same way; `None` when it inherits.
    pub policy: Option<String>,
}

pub struct OpenIncident {
    pub id: String,
    pub since: DateTime<Utc>,
    pub acked: bool,
}

pub struct Stamp {
    pub at: DateTime<Utc>,
    pub by: Option<String>,
}

/// The card that says when the group is down, and what saving another rule
/// would do right now.
pub struct RuleCard {
    /// `any`, `n` or `all`.
    pub choice: &'static str,
    /// What the count field holds: the saved count, or 2 while that is 1.
    pub count: u32,
    pub max_count: u32,
    pub notice: bool,
    /// Members with an incident of their own open now, how many of those are
    /// down, and every member a rule is judged over.
    pub failing: u32,
    pub down: u32,
    pub watched: u32,
    /// Members no rule counts: paused, held or not probed, with no incident.
    pub not_watched: u32,
    /// The group by its saved rule; `None` while no member is watched.
    pub state: Option<&'static str>,
    /// As the judge counts them, which is what a saved rule is applied to.
    pub judged_failing: u32,
    pub judged_candidates: u32,
    /// Failures about to be counted, which keep an open incident open.
    pub judged_pending: u32,
    /// Said when the judge's count is not the one above.
    pub count_note: Option<String>,
    pub opens_warning: String,
    pub closes_warning: String,
    pub outlives_switch: &'static str,
    /// A page that shows the group has someone to mail and a member is
    /// failing, so a change between the default rule and another changes what
    /// they are told.
    pub tells_subscribers: bool,
}

impl RuleCard {
    fn new(
        group: &MonitorGroup,
        usage: GroupUsage,
        standing: GroupStanding,
        gap: CountGap,
        mails_subscribers: bool,
    ) -> Self {
        let rule = group.rule;
        let failing = usage.members.counts.failing;
        let watched = usage.members.counts.candidates();
        let judged = standing.counts.failing;
        let warning = |effect: RuleEffect| effect.warning().unwrap_or_default();
        Self {
            choice: match rule.rule {
                DownRule::All => "all",
                DownRule::Count if rule.is_default() => "any",
                DownRule::Count => "n",
            },
            count: rule.count.max(GroupRule::default().count + 1),
            max_count: crate::domain::MAX_DOWN_COUNT,
            notice: group.below_rule_notice,
            failing,
            down: usage.members.down,
            watched,
            not_watched: usage.member_count.saturating_sub(watched),
            state: usage.members.state(rule).map(|s| s.as_str()),
            judged_failing: judged,
            judged_candidates: standing.counts.candidates(),
            judged_pending: standing.counts.pending,
            count_note: count_note(standing.counts, gap),
            opens_warning: warning(RuleEffect::Opens { failing: judged }),
            closes_warning: warning(RuleEffect::Closes { failing: judged }),
            outlives_switch: RULE_OUTLIVES_SWITCH,
            tells_subscribers: mails_subscribers && failing > 0,
        }
    }
}

/// Why the judge counts other members than those with an incident open.
fn count_note(judged: MemberCounts, gap: CountGap) -> Option<String> {
    let left_out = match gap.left_out {
        0 => None,
        1 => Some(
            "1 failing member is left out, because its failure began before it alerted \
             through this group or its alert is held while it flaps"
                .to_owned(),
        ),
        n => Some(format!(
            "{n} failing members are left out, because their failures began before they \
             alerted through this group or their alerts are held while they flap"
        )),
    };
    let former = match gap.former {
        0 => None,
        1 => Some(
            "1 monitor that left the group while failing stays counted until it recovers"
                .to_owned(),
        ),
        n => Some(format!(
            "{n} monitors that left the group while failing stay counted until they recover"
        )),
    };
    let reasons: Vec<String> = left_out.into_iter().chain(former).collect();
    (!reasons.is_empty()).then(|| {
        format!(
            "# for alerts the rule counts {} of {}: {}",
            judged.failing,
            judged.candidates(),
            reasons.join("; ")
        )
    })
}

#[derive(Deserialize)]
pub struct SettingsQuery {
    /// The page that linked here, as `incident:<id>` or `monitor:<id>`.
    from: Option<String>,
}

/// Where back, cancel, save and delete return to.
#[derive(Debug, PartialEq)]
pub struct Back {
    pub href: String,
    pub label: &'static str,
    tab: &'static str,
}

impl Back {
    fn from_query(from: Option<&str>) -> Self {
        let linked = from
            .and_then(|f| f.split_once(':'))
            .and_then(|(kind, id)| Some((kind, id.parse::<Uuid>().ok()?)));
        match linked {
            Some(("incident", id)) => Back {
                href: format!("/incidents/{id}"),
                label: "incident",
                tab: "incidents",
            },
            Some(("monitor", id)) => Back {
                href: format!("/targets/{id}/edit"),
                label: "monitor",
                tab: "targets",
            },
            _ => Back {
                href: "/targets".into(),
                label: "monitors",
                tab: "targets",
            },
        }
    }
}

#[derive(Template, WebTemplate)]
#[template(path = "groups/settings.html")]
pub struct GroupSettingsPage {
    pub active_tab: &'static str,
    pub back: Back,
    pub id: String,
    pub name: String,
    pub alert_as_one: bool,
    pub rule: RuleCard,
    pub alert_again: bool,
    pub tags: Vec<String>,
    pub tag_options: Vec<String>,
    pub channels: Vec<ChannelChoice>,
    pub renotify: Vec<SecondsChoice>,
    /// `None` off a plan with on-call.
    pub policies: Option<Vec<Choice>>,
    pub policy_hint: String,
    /// Pages through a policy, its own or the org default, instead of its
    /// channels.
    pub escalating: bool,
    pub members: Vec<MemberRow>,
    pub member_count: usize,
    pub open_incident: Option<OpenIncident>,
    pub created: Stamp,
    pub changed: Stamp,
    /// `app`, `API` or `Terraform`: where it was last changed.
    pub changed_in: &'static str,
    pub managed_by: Option<&'static str>,
}

impl GroupSettingsPage {
    pub fn max_tag_len(&self) -> usize {
        crate::domain::target::MAX_TAG_LEN
    }

    pub fn max_tags(&self) -> usize {
        crate::domain::target::MAX_TAGS_PER_TARGET
    }
}

pub async fn settings(
    _auth: AuthedBrowser,
    CurrentOrg(org): CurrentOrg,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Query(q): Query<SettingsQuery>,
) -> WebResult<GroupSettingsPage> {
    let group = state
        .monitor_group_store
        .get(org, id)
        .await?
        .ok_or_else(|| AppError::not_found(codes::GROUP_NOT_FOUND, "group not found"))?;
    let ids = [id];
    let (channels, usage, tags, plan, members) = tokio::try_join!(
        channel_choices(&state, org, &group.alerts),
        state.monitor_group_store.usage(org, &ids),
        state.target_store.list_tags(org, None, 200),
        state.quotas.limit_for_org(org),
        group_members(&state, org, &group.name),
    )?;
    let (people, binding) = tokio::try_join!(
        members_map(&state, org),
        policy_binding(&state, org, group.escalation_policy_id, "group"),
    )?;
    let (standing, gap, mails_subscribers) = match state.db.as_ref() {
        Some(pool) => tokio::try_join!(
            crate::storage::group_incidents::standing(pool, org, id),
            crate::storage::group_incidents::count_gap(pool, org, id),
            crate::storage::page_sections::mails_subscribers(pool, org, id),
        )?,
        None => (GroupStanding::default(), CountGap::default(), false),
    };
    let usage = usage.get(&id).copied().unwrap_or_default();
    let open_incident = usage.open_incident.map(|inc| OpenIncident {
        id: inc.id.to_string(),
        since: inc.started_at,
        acked: inc.acknowledged,
    });
    let mut tag_options: Vec<String> = tags.into_iter().map(|t| t.name).collect();
    for t in &group.tags {
        if !tag_options.contains(t) {
            tag_options.push(t.clone());
        }
    }
    let channel_names: HashMap<String, String> = channels
        .iter()
        .map(|c| (c.id.clone(), format!("{}:{}", c.kind, c.name)))
        .collect();
    let policy_names: HashMap<String, String> = binding
        .choices
        .iter()
        .map(|c| (c.id.clone(), c.name.clone()))
        .collect();
    let member_rows = member_rows(&state, org, &members, &channel_names, &policy_names).await?;
    let stamp = |at, by: Option<UserId>| Stamp {
        at,
        by: by.and_then(|u| people.get(&u).cloned()),
    };
    let back = Back::from_query(q.from.as_deref());
    Ok(GroupSettingsPage {
        active_tab: back.tab,
        back,
        id: id.to_string(),
        alert_as_one: group.alert_as_one,
        rule: RuleCard::new(&group, usage, standing, gap, mails_subscribers),
        alert_again: group.alert_again,
        tags: group.tags.clone(),
        tag_options,
        channels,
        renotify: renotify_choices(group.renotify_interval_secs),
        policies: state
            .cfg
            .on_call_available(&plan)
            .then_some(binding.choices),
        policy_hint: binding.hint,
        escalating: binding.escalating,
        member_count: usage.member_count as usize,
        members: member_rows,
        open_incident,
        created: stamp(group.created_at, group.created_by),
        changed: stamp(group.updated_at, group.updated_by),
        changed_in: match group.write_source {
            WriteSource::Ui => "the app",
            WriteSource::Api => "the API",
            WriteSource::Terraform => "Terraform",
        },
        managed_by: group.write_source.managed_label(),
        name: group.name,
    })
}

async fn group_members(
    state: &AppState,
    org: OrgId,
    name: &str,
) -> crate::error::Result<Vec<Target>> {
    let filter = TargetFilter {
        group: Some(name.to_owned()),
        limit: Some(MEMBERS_SHOWN),
        sort: crate::storage::TargetSort::Name,
        ..Default::default()
    };
    state.target_store.list(org, filter).await
}

async fn member_rows(
    state: &AppState,
    org: OrgId,
    members: &[Target],
    channel_names: &HashMap<String, String>,
    policy_names: &HashMap<String, String>,
) -> WebResult<Vec<MemberRow>> {
    let ids: Vec<Uuid> = members.iter().map(|t| t.id).collect();
    let policies = state
        .escalation_policy_store
        .target_policies(org, &ids)
        .await?;
    Ok(members
        .iter()
        .map(|t| MemberRow {
            id: t.id.to_string(),
            name: t.name.clone(),
            enabled: t.enabled,
            channels: t
                .alerts
                .iter()
                .filter_map(|b| channel_names.get(&b.channel_id.to_string()).cloned())
                .collect(),
            policy: policies
                .get(&t.id)
                .and_then(|p| policy_names.get(&p.to_string()).cloned()),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0192f3a4-5b6c-7d8e-9f01-23456789abcd";

    #[test]
    fn back_returns_to_the_page_that_linked_here() {
        assert_eq!(
            Back::from_query(Some(&format!("incident:{ID}"))),
            Back {
                href: format!("/incidents/{ID}"),
                label: "incident",
                tab: "incidents",
            }
        );
        assert_eq!(
            Back::from_query(Some(&format!("monitor:{ID}"))),
            Back {
                href: format!("/targets/{ID}/edit"),
                label: "monitor",
                tab: "targets",
            }
        );
    }

    #[test]
    fn the_judges_count_is_explained_only_when_it_differs() {
        let judged = |failing, holding, pending| MemberCounts {
            failing,
            holding,
            pending,
        };
        let gap = |left_out, former| CountGap { left_out, former };
        assert_eq!(count_note(judged(1, 3, 0), gap(0, 0)), None);
        let fewer = count_note(judged(1, 2, 0), gap(1, 0)).unwrap();
        assert!(
            fewer.starts_with(
                "# for alerts the rule counts 1 of 3: 1 failing member is left out, because"
            ) && !fewer.contains(';'),
            "{fewer}"
        );
        let more = count_note(judged(2, 3, 0), gap(0, 2)).unwrap();
        assert!(
            more.starts_with("# for alerts the rule counts 2 of 5: 2 monitors that left the group"),
            "{more}"
        );
        let both = count_note(judged(1, 2, 0), gap(2, 1)).unwrap();
        assert!(
            both.contains("2 failing members are left out, because")
                && both.contains("flap; 1 monitor that left the group while failing stays"),
            "same totals, other members: {both}"
        );
    }

    #[test]
    fn back_falls_back_to_the_list() {
        for from in [
            None,
            Some("incident:nope"),
            Some(&*format!("page:{ID}")),
            Some("//evil.example"),
        ] {
            assert_eq!(Back::from_query(from).href, "/targets", "{from:?}");
        }
    }
}
