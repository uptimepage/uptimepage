use chrono::{DateTime, Utc};
use serde::Deserialize;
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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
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
    /// As they will stand once every route step still owed has run.
    pub fn once_routed(self) -> Self {
        Self {
            failing: self.failing + self.pending,
            holding: self.holding,
            pending: 0,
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
        let candidates = members.failing + members.holding + members.pending;
        members.failing >= 1 && members.failing >= self.need(candidates)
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
