use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use super::WriteSource;
use super::alert::TargetAlerts;
use super::target::{Target, default_renotify_interval_secs, default_true};
use super::user::UserId;

pub const MAX_GROUP_NAME_LEN: usize = 50;
/// The most members a rule can ask to fail (`monitor_groups.down_count`).
pub const MAX_DOWN_COUNT: u32 = 1000;

/// Members named in a sentence: "NS", "NS and A", "NS, A and MX", or the
/// first two and a count past three.
pub fn member_list(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [only] => only.clone(),
        [a, b] => format!("{a} and {b}"),
        [a, b, c] => format!("{a}, {b} and {c}"),
        [a, b, rest @ ..] => format!("{a}, {b} and {} more", rest.len()),
    }
}

/// The line a group page adds naming its members still down. A member-down
/// notice names the ones who joined; any other names all that are down.
pub fn members_note(reason: super::NotificationReason, names: &[String]) -> Option<String> {
    if names.is_empty() {
        return None;
    }
    let lead = match reason {
        super::NotificationReason::MemberDown => "Also down",
        _ => "Down",
    };
    Some(format!("{lead}: {}", member_list(names)))
}

/// Closing note of a group incident whose group was deleted, naming the
/// members it hands back to their own channels.
pub fn group_deleted_message(still_down: &[String]) -> String {
    match still_down {
        [] => super::incident::GROUP_DELETED_MESSAGE.into(),
        [one] => format!("Group deleted while {one} is still down; it now alerts on its own."),
        many => format!(
            "Group deleted while {} are still down; they now alert on their own.",
            member_list(many)
        ),
    }
}

/// How a group's rule counts its members (`monitor_groups.down_rule`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DownRule {
    /// At least `count` members failing.
    #[default]
    Count,
    /// Every member that could fail.
    All,
}

impl DownRule {
    pub const ALL: &'static [Self] = &[Self::Count, Self::All];

    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Count => "count",
            Self::All => "all",
        }
    }

    pub fn from_db_str(s: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|r| r.as_db_str() == s)
    }
}

/// When a group is down. `count` is kept under [`DownRule::All`], so going
/// back to a count restores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupRule {
    pub rule: DownRule,
    pub count: u32,
}

impl Default for GroupRule {
    /// Down when any member is.
    fn default() -> Self {
        Self {
            rule: DownRule::Count,
            count: 1,
        }
    }
}

/// The members a rule is judged over, as the judge counted them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemberCounts {
    /// Members with an open incident the group has counted.
    pub failing: u32,
    /// Members that could fail and have not.
    pub holding: u32,
    /// Members that failed and are still on their way to being counted.
    pub pending: u32,
}

impl MemberCounts {
    /// Every member the rule is judged over.
    pub fn candidates(self) -> u32 {
        self.failing + self.holding + self.pending
    }

    /// As they will stand once every route step still owed has run.
    pub fn once_routed(self) -> Self {
        Self {
            failing: self.failing + self.pending,
            holding: self.holding,
            pending: 0,
        }
    }
}

/// A group by its rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupState {
    Up,
    /// A member is failing and the group is not down.
    Degraded,
    Down,
}

impl GroupState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Up => "up",
            Self::Degraded => "degraded",
            Self::Down => "down",
        }
    }
}

/// The members a rule is judged over, and how many of the failing are down.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GroupTally {
    pub counts: MemberCounts,
    pub down: u32,
}

impl GroupTally {
    pub fn need(self, rule: GroupRule) -> u32 {
        rule.need(self.counts.candidates())
    }

    /// The group is down, not degraded, once as many members are down as the
    /// rule asks to fail.
    pub fn is_down(self, rule: GroupRule) -> bool {
        self.down >= 1 && self.down >= self.need(rule)
    }

    /// "1 of 4 failing, alerts at 4".
    pub fn standing(self, rule: GroupRule) -> String {
        match self.counts.candidates() {
            0 => "no member is counted now".to_owned(),
            candidates => format!(
                "{} of {candidates} failing, alerts at {}",
                self.counts.failing,
                self.need(rule)
            ),
        }
    }

    /// `None` while no member is failing or could.
    pub fn state(self, rule: GroupRule) -> Option<GroupState> {
        if self.counts.candidates() == 0 {
            return None;
        }
        Some(if rule.holds(self.counts) && self.is_down(rule) {
            GroupState::Down
        } else if self.counts.failing > 0 {
            GroupState::Degraded
        } else {
            GroupState::Up
        })
    }
}

/// What saving a rule does to the group's incident the next time it is judged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleEffect {
    None,
    /// The members failing now already meet it.
    Opens {
        failing: u32,
    },
    /// They no longer meet it, with `failing` of them still down.
    Closes {
        failing: u32,
    },
}

impl RuleEffect {
    /// What to tell whoever is about to save.
    pub fn warning(self) -> Option<String> {
        match self {
            Self::None => None,
            Self::Opens { failing: 1 } => {
                Some("1 member is failing now: saving opens a group incident and alerts.".into())
            }
            Self::Opens { failing } => Some(format!(
                "{failing} members are failing now: saving opens a group incident and alerts."
            )),
            Self::Closes { failing: 0 } => {
                Some("The group incident open now closes on save.".into())
            }
            Self::Closes { failing } => Some(format!(
                "The group incident open now closes on save, with a recovery naming the \
                 {failing} still down."
            )),
        }
    }

    /// [`Self::warning`], for a group that alerts as one both before and
    /// after the save or does not. Where it does not, the warning reads
    /// against the switch, so it says where the effect comes from.
    pub fn warning_for(self, alerting: bool) -> Option<String> {
        let warning = self.warning()?;
        Some(if alerting {
            warning
        } else {
            format!("{warning} {RULE_OUTLIVES_SWITCH}")
        })
    }
}

/// Why a rule opens or closes a group incident on a group that does not alert
/// as one, or stops in the same save.
pub const RULE_OUTLIVES_SWITCH: &str = "That comes from the rule, not the switch: the rule still \
     judges the failures that began while the group alerted as one.";

/// A group as the judge finds it now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GroupStanding {
    pub counts: MemberCounts,
    /// Its incident is open.
    pub open: bool,
}

impl GroupStanding {
    pub fn effect(self, rule: GroupRule) -> RuleEffect {
        let failing = self.counts.failing;
        match (self.open, rule.holds(self.counts)) {
            (false, true) => RuleEffect::Opens { failing },
            (true, false) if !rule.keeps_open(self.counts) => RuleEffect::Closes { failing },
            _ => RuleEffect::None,
        }
    }
}

impl GroupRule {
    pub fn is_default(self) -> bool {
        self == Self::default()
    }

    /// How many of `candidates` members must fail. Never more than there are,
    /// so a count above the group's size cannot keep it from going down.
    pub fn need(self, candidates: u32) -> u32 {
        match self.rule {
            DownRule::Count => self.count.min(candidates),
            DownRule::All => candidates,
        }
    }

    /// Whether the group is down. A member that is paused, in maintenance or
    /// silent holds nothing up and is not waited for, so it cannot block the
    /// rule. One that was failing when it was paused or held leaves the count;
    /// one that went silent while failing stays in it.
    pub fn holds(self, members: MemberCounts) -> bool {
        members.failing >= 1 && members.failing >= self.need(members.candidates())
    }

    /// Whether an open group incident stays open. A member whose route step
    /// is still owed is failing and about to join, so the incident is not
    /// closed on its account.
    pub fn keeps_open(self, members: MemberCounts) -> bool {
        self.holds(members.once_routed())
    }
}

/// The line a group's recovery adds when its rule stopped holding with
/// members still down.
pub fn still_down_note(still_down: &[String]) -> Option<String> {
    (!still_down.is_empty()).then(|| format!("Still down: {}", member_list(still_down)))
}

/// Closing note of a group incident that ended by its rule with members
/// still down.
pub fn below_rule_closed_message(still_down: &[String]) -> String {
    let closed = "Closed below the group's rule.";
    match still_down_note(still_down) {
        Some(note) => format!("{closed} {note}"),
        None => closed.to_owned(),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MonitorGroup {
    pub id: Uuid,
    pub name: String,
    pub alert_as_one: bool,
    pub rule: GroupRule,
    /// Tell the group's channels when a member fails below the rule.
    pub below_rule_notice: bool,
    pub alerts: TargetAlerts,
    pub renotify_interval_secs: u32,
    pub alert_again: bool,
    pub tags: Vec<String>,
    pub escalation_policy_id: Option<Uuid>,
    pub write_source: WriteSource,
    pub created_at: DateTime<Utc>,
    pub created_by: Option<UserId>,
    pub updated_at: DateTime<Utc>,
    pub updated_by: Option<UserId>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NewMonitorGroup {
    #[schema(max_length = 50)]
    pub name: String,
    #[serde(default)]
    pub alert_as_one: bool,
    #[serde(default, deserialize_with = "TargetAlerts::deserialize_strict")]
    #[schema(value_type = Vec<crate::domain::alert::AlertBindingInput>)]
    pub alerts: TargetAlerts,
    #[serde(default = "default_renotify_interval_secs")]
    pub renotify_interval_secs: u32,
    #[serde(default = "default_true")]
    pub alert_again: bool,
    #[serde(default)]
    #[schema(max_items = 50)]
    pub tags: Vec<String>,
    /// When the group is down: `count` with at least `down_count` members
    /// failing, or `all` of them.
    #[serde(default)]
    pub down_rule: DownRule,
    /// How many members must fail under `count`. Kept under `all`, and never
    /// more than the group has when it is judged.
    #[serde(default = "default_down_count")]
    #[schema(minimum = 1, maximum = 1000)]
    pub down_count: u32,
    /// Tell the group's channels when a member fails below the rule.
    #[serde(default = "default_true")]
    pub below_rule_notice: bool,
}

fn default_down_count() -> u32 {
    GroupRule::default().count
}

impl NewMonitorGroup {
    /// A label group, as a monitor's `group_name` creates one.
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            alert_as_one: false,
            alerts: TargetAlerts::default(),
            renotify_interval_secs: default_renotify_interval_secs(),
            alert_again: true,
            tags: Vec::new(),
            down_rule: DownRule::default(),
            down_count: default_down_count(),
            below_rule_notice: true,
        }
    }

    pub fn rule(&self) -> GroupRule {
        GroupRule {
            rule: self.down_rule,
            count: self.down_count,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MonitorGroupUpdate {
    #[schema(max_length = 50)]
    pub name: Option<String>,
    pub alert_as_one: Option<bool>,
    #[serde(default, deserialize_with = "TargetAlerts::deserialize_strict_opt")]
    #[schema(value_type = Option<Vec<crate::domain::alert::AlertBindingInput>>)]
    pub alerts: Option<TargetAlerts>,
    pub renotify_interval_secs: Option<u32>,
    pub alert_again: Option<bool>,
    #[schema(max_items = 50)]
    pub tags: Option<Vec<String>>,
    /// Takes effect at once: a rule that members failing now already meet
    /// opens the group incident and alerts, and one they no longer meet
    /// closes it with a recovery.
    pub down_rule: Option<DownRule>,
    #[schema(minimum = 1, maximum = 1000)]
    pub down_count: Option<u32>,
    pub below_rule_notice: Option<bool>,
}

impl MonitorGroupUpdate {
    /// The rule `group` goes by once this is saved, when it is another one.
    pub fn new_rule(&self, group: &MonitorGroup) -> Option<GroupRule> {
        let rule = GroupRule {
            rule: self.down_rule.unwrap_or(group.rule.rule),
            count: self.down_count.unwrap_or(group.rule.count),
        };
        (rule != group.rule).then_some(rule)
    }

    /// Whether `group` alerts as one both before and after this update.
    pub fn keeps_alerting_as_one(&self, group: &MonitorGroup) -> bool {
        group.alert_as_one && self.alert_as_one.unwrap_or(true)
    }
}

/// What a page is about: one monitor, a group that alerts as one, or the
/// alert source another tool sent it through.
#[derive(Debug, Clone)]
pub enum Subject {
    Monitor(Box<Target>),
    Group(MonitorGroup),
    Source(Box<super::AlertSource>),
}

impl Subject {
    pub fn name(&self) -> &str {
        match self {
            Self::Monitor(t) => &t.name,
            Self::Group(g) => &g.name,
            Self::Source(s) => &s.name,
        }
    }

    /// The name a page leads with. An alert leads with its own title and
    /// names its source beside it, so it has none here.
    pub fn page_name(&self) -> Option<String> {
        match self {
            Self::Source(_) => None,
            _ => Some(self.name().to_string()),
        }
    }

    pub fn alerts(&self) -> &TargetAlerts {
        match self {
            Self::Monitor(t) => &t.alerts,
            Self::Group(g) => &g.alerts,
            Self::Source(s) => &s.alerts,
        }
    }

    /// A source has no tags, so no tag rule reaches it.
    pub fn tags(&self) -> &[String] {
        match self {
            Self::Monitor(t) => &t.tags,
            Self::Group(g) => &g.tags,
            Self::Source(_) => &[],
        }
    }

    pub fn renotify_interval_secs(&self) -> u32 {
        match self {
            Self::Monitor(t) => t.renotify_interval_secs,
            Self::Group(g) => g.renotify_interval_secs,
            Self::Source(s) => s.renotify_interval_secs,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts(failing: u32, holding: u32, pending: u32) -> MemberCounts {
        MemberCounts {
            failing,
            holding,
            pending,
        }
    }

    fn at_least(count: u32) -> GroupRule {
        GroupRule {
            rule: DownRule::Count,
            count,
        }
    }

    const EVERY: GroupRule = GroupRule {
        rule: DownRule::All,
        count: 1,
    };

    #[test]
    fn saving_a_rule_opens_or_closes_only_when_the_answer_changes() {
        let standing = |open, failing, holding| GroupStanding {
            counts: counts(failing, holding, 0),
            open,
        };
        let waiting = standing(false, 2, 2);
        assert_eq!(waiting.effect(EVERY), RuleEffect::None);
        assert_eq!(waiting.effect(at_least(3)), RuleEffect::None);
        assert_eq!(
            waiting.effect(at_least(2)),
            RuleEffect::Opens { failing: 2 }
        );
        let open = standing(true, 2, 2);
        assert_eq!(open.effect(at_least(2)), RuleEffect::None);
        assert_eq!(open.effect(EVERY), RuleEffect::Closes { failing: 2 });
        assert_eq!(standing(false, 0, 4).effect(at_least(1)), RuleEffect::None);

        assert_eq!(RuleEffect::None.warning(), None);
        let said = |effect: RuleEffect| effect.warning().unwrap();
        assert!(said(RuleEffect::Opens { failing: 1 }).starts_with("1 member is failing now"));
        assert!(said(RuleEffect::Opens { failing: 2 }).starts_with("2 members are failing now"));
        assert!(said(RuleEffect::Closes { failing: 3 }).ends_with("naming the 3 still down."));
        assert!(said(RuleEffect::Closes { failing: 0 }).ends_with("closes on save."));

        let opens = RuleEffect::Opens { failing: 1 };
        assert_eq!(opens.warning_for(true), opens.warning());
        assert_eq!(
            opens.warning_for(false),
            Some(format!("{} {RULE_OUTLIVES_SWITCH}", said(opens)))
        );
        assert_eq!(RuleEffect::None.warning_for(false), None);
    }

    #[test]
    fn the_default_rule_is_down_with_any_member() {
        let rule = GroupRule::default();
        assert!(rule.is_default());
        assert!(!rule.holds(counts(0, 4, 0)));
        assert!(!rule.holds(counts(0, 0, 0)));
        assert!(!rule.holds(counts(0, 0, 2)));
        for failing in 1..=4 {
            for holding in 0..=4 {
                for pending in 0..=2 {
                    assert!(rule.holds(counts(failing, holding, pending)));
                }
            }
        }
    }

    #[test]
    fn a_count_waits_for_that_many_members() {
        let rule = at_least(2);
        assert!(!rule.is_default());
        assert!(!rule.holds(counts(1, 3, 0)));
        assert!(rule.holds(counts(2, 2, 0)));
        assert!(rule.holds(counts(3, 1, 0)));
        assert!(!rule.holds(counts(1, 0, 1)));
    }

    #[test]
    fn a_count_above_the_group_is_capped_at_its_members() {
        let rule = at_least(5);
        assert!(!rule.holds(counts(2, 1, 0)));
        assert!(rule.holds(counts(3, 0, 0)));
        assert!(rule.holds(counts(1, 0, 0)));
    }

    #[test]
    fn all_waits_for_every_member_that_could_fail() {
        assert!(!EVERY.holds(counts(3, 1, 0)));
        assert!(!EVERY.holds(counts(3, 0, 1)));
        assert!(EVERY.holds(counts(4, 0, 0)));
        assert!(EVERY.holds(counts(1, 0, 0)));
        assert!(!EVERY.holds(counts(0, 0, 0)));
        assert!(!EVERY.is_default());
    }

    #[test]
    fn a_route_step_still_owed_counts_as_failing_once_it_has_run() {
        let owed = counts(1, 0, 1);
        assert!(!EVERY.holds(owed));
        assert_eq!(owed.once_routed(), counts(2, 0, 0));
        assert!(EVERY.holds(owed.once_routed()));
        assert!(!EVERY.holds(counts(1, 1, 1).once_routed()));
        assert!(!at_least(2).holds(counts(0, 2, 1).once_routed()));

        let open = |counts| GroupStanding { counts, open: true };
        assert_eq!(open(owed).effect(EVERY), RuleEffect::None);
        assert_eq!(
            open(counts(1, 1, 0)).effect(EVERY),
            RuleEffect::Closes { failing: 1 }
        );
    }

    #[test]
    fn a_group_with_nobody_failing_is_never_down() {
        for rule in [GroupRule::default(), at_least(3), EVERY] {
            assert!(!rule.holds(counts(0, 0, 0)));
            assert!(!rule.holds(counts(0, 2, 1)));
        }
    }

    #[test]
    fn down_rules_round_trip() {
        for r in DownRule::ALL {
            assert_eq!(DownRule::from_db_str(r.as_db_str()), Some(*r));
        }
        assert_eq!(DownRule::from_db_str("most"), None);
    }

    #[test]
    fn members_read_as_a_sentence() {
        let names = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(member_list(&names(&["NS"])), "NS");
        assert_eq!(member_list(&names(&["NS", "A"])), "NS and A");
        assert_eq!(member_list(&names(&["NS", "A", "MX"])), "NS, A and MX");
        assert_eq!(
            member_list(&names(&["NS", "A", "MX", "TXT"])),
            "NS, A and 2 more"
        );
        assert_eq!(
            group_deleted_message(&names(&["NS", "A"])),
            "Group deleted while NS and A are still down; they now alert on their own."
        );
        assert_eq!(
            group_deleted_message(&names(&["NS"])),
            "Group deleted while NS is still down; it now alerts on its own."
        );
    }
}
