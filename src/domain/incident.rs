use std::collections::HashMap;

use chrono::{DateTime, Datelike, Days, Duration as ChronoDuration, NaiveDate, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use utoipa::ToSchema;
use uuid::Uuid;

use super::actor::ActorType;
use super::org::OrgId;
use super::public::{
    Downtime, IncidentImpact, IncidentSeverity, IncidentStatusPhase, Paused, PublicIncidentUpdate,
    Recovered, outage_parts, stored_incident_impact,
};
use super::result::CheckStatus;
use super::user::UserId;

/// How often the incident writer scans check results: a failure confirmed just
/// after a scan opens its incident up to this much later. Fixed, because the
/// below-rule notice's grace is built from it.
pub const INCIDENT_SCAN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// A contiguous period during which a target was `down` or `error`. Two
/// consecutive bad checks separated by one `up` count as separate incidents.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct Incident {
    pub id: Uuid,
    /// `None` for an incident an operator declared without naming a monitor,
    /// and once the monitor has been deleted.
    #[schema(nullable = true)]
    pub target_id: Option<Uuid>,
    /// The monitor's name, kept after the monitor is deleted. `None` only for
    /// an incident declared without a monitor.
    #[serde(default)]
    #[schema(nullable = true)]
    pub target_name: Option<String>,
    pub started_at: DateTime<Utc>,
    /// `null` if the incident is ongoing.
    #[schema(nullable = true)]
    pub ended_at: Option<DateTime<Utc>>,
    pub status: CheckStatus,
    /// Duration in seconds. `null` while ongoing.
    #[schema(nullable = true)]
    pub duration_secs: Option<u64>,
    pub check_count: u64,
    #[schema(nullable = true)]
    pub error_sample: Option<String>,
    #[serde(default)]
    #[schema(default = "major")]
    pub severity: IncidentSeverity,
    #[serde(default = "default_true")]
    #[schema(default = true)]
    pub counts_as_downtime: bool,
    #[serde(default)]
    #[schema(nullable = true)]
    pub public_title: Option<String>,
    #[serde(default)]
    #[schema(nullable = true)]
    pub public_description: Option<String>,
    #[serde(default)]
    #[schema(nullable = true)]
    pub created_at: Option<DateTime<Utc>>,
    #[serde(default)]
    #[schema(nullable = true)]
    pub updated_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub updates: Vec<PublicIncidentUpdate>,
    /// Empty for a single-region monitor, or a coalesced-stream incident.
    #[serde(default)]
    pub regions_down: Vec<String>,
    #[serde(default)]
    pub regions_up: Vec<String>,
    /// Opened from a monitor's checks, or declared by an operator, whose
    /// severity then sets its impact.
    #[serde(default)]
    pub origin: IncidentOrigin,
    /// When the recovery it is waiting out began. While set the monitor is
    /// back up, paging pauses and downtime stops counting from then; the
    /// incident closes once the recovery holds.
    #[serde(default)]
    #[schema(nullable = true)]
    pub recovering_since: Option<DateTime<Utc>>,
    /// Stretches the monitor was back up in before the failure returned
    /// inside the recovery period. Part of the incident, not downtime.
    #[serde(default)]
    pub recovered: Vec<Recovered>,
    /// When its monitor was paused; not downtime. Kept off the wire.
    #[serde(skip)]
    pub paused: Paused,
}

impl Incident {
    /// How bad it was, read the way the status page reads it.
    pub fn impact(&self) -> IncidentImpact {
        stored_incident_impact(
            self.origin.as_db_str(),
            self.severity,
            self.status.as_str(),
            Some(&self.regions_up),
        )
    }

    /// The incident had a monitor that has since been deleted.
    pub fn monitor_deleted(&self) -> bool {
        self.target_id.is_none() && self.target_name.is_some()
    }

    /// Resolved duration of a CLOSED incident. Returns `None` for ongoing
    /// incidents. Prefers the stored `duration_secs` set by the coalescer;
    /// falls back to `(ended_at - started_at)` when missing. Saturating
    /// cast guards against `u64::MAX` overflowing `i64` (unreachable in
    /// practice; the duration would have to exceed ~292 billion years).
    pub fn closed_duration(&self) -> Option<ChronoDuration> {
        self.ended_at.map(|end| {
            if let Some(s) = self.duration_secs {
                return ChronoDuration::seconds(i64::try_from(s).unwrap_or(i64::MAX));
            }
            (end - self.started_at).max(ChronoDuration::zero())
        })
    }
}

/// Wall-clock duration of an incident at the given `now`. Open-ended
/// incidents clamp to `now`. Used by view layers that want a single
/// "how long has this been going on" number for both closed and
/// ongoing rows. Always non-negative.
pub fn elapsed_at(
    started_at: DateTime<Utc>,
    ended_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> ChronoDuration {
    let end = ended_at.unwrap_or(now);
    (end - started_at).max(ChronoDuration::zero())
}

/// Confirmed downtime in seconds over `[from, to]`, weighted by impact as
/// [`Downtime::weighted_secs`] weighs it, less the stretches each was back up
/// or paused in. An ongoing incident runs to `now`, one waiting out its
/// recovery to where the recovery began.
pub fn confirmed_downtime_secs(
    incidents: &[Incident],
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    now: DateTime<Utc>,
) -> i64 {
    let spans: Vec<_> = incidents
        .iter()
        .filter(|i| i.counts_as_downtime)
        .flat_map(|i| {
            let impact = i.impact();
            outage_parts(
                i.started_at,
                i.ended_at.or(i.recovering_since),
                &i.recovered,
                &i.paused,
            )
            .into_iter()
            .map(move |(from, until)| (from, until.unwrap_or(now), impact))
        })
        .collect();
    Downtime::between(&spans, from, to).weighted_secs()
}

/// Uptime over a window as `100 * (1 - downtime/window)`, clamped to [0, 100].
pub fn uptime_pct_from_downtime(downtime_secs: i64, window_secs: i64) -> f64 {
    if window_secs <= 0 {
        return 100.0;
    }
    let up = (window_secs - downtime_secs).max(0) as f64;
    (up / window_secs as f64 * 100.0).clamp(0.0, 100.0)
}

/// Amendment to an existing incident: the operator-facing fields (`title`,
/// `severity`, `urgency`) and the customer-facing narration.
///
/// `public_title` and `public_description` use a "double-Option" pattern so
/// callers can distinguish three cases:
///  * field omitted entirely → leave the stored value unchanged
///  * field present with JSON `null` → clear the stored value
///  * field present with a string → set the stored value to that string
///
/// utoipa renders both layers as nullable; the wire shape is identical to a
/// plain `Option<String>` to clients.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct IncidentNarrationUpdate {
    #[serde(default, deserialize_with = "double_option")]
    #[schema(nullable = true, value_type = Option<String>)]
    pub public_title: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    #[schema(nullable = true, value_type = Option<String>)]
    pub public_description: Option<Option<String>>,
    /// Internal title. Clearing it falls the label back to the monitor name;
    /// refused on a declared incident.
    #[serde(default, deserialize_with = "double_option")]
    #[schema(nullable = true, value_type = Option<String>)]
    pub title: Option<Option<String>>,
    #[serde(default)]
    pub severity: Option<IncidentSeverity>,
    #[serde(default)]
    pub urgency: Option<IncidentUrgency>,
    /// Declared incidents only; rejected on a monitor-opened one.
    #[serde(default)]
    pub counts_as_downtime: Option<bool>,
}

/// Lifts the inner `Option<T>` into a `Some(Option<T>)` so missing fields stay
/// `None` (via `#[serde(default)]`) while explicit JSON `null` becomes
/// `Some(None)` (the "clear" intent). Without this, serde's default treats
/// both as `None`, making it impossible to distinguish "leave alone" from
/// "clear to null" on PATCH.
fn double_option<'de, T, D>(d: D) -> std::result::Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NewIncidentUpdate {
    pub phase: IncidentStatusPhase,
    /// Markdown, with every line break kept. Raw HTML shows as typed.
    #[schema(min_length = 1, max_length = 2000)]
    pub message: String,
}

/// Coalesces an ordered (ascending by timestamp) stream of check observations
/// into incidents. Each contiguous run of `down`/`error` statuses becomes one
/// `Incident`. Trailing ongoing runs are preserved with `ended_at: None`.
///
/// Callers MUST pass observations sorted by ascending timestamp.
pub fn coalesce_incidents<I>(target_id: Uuid, observations: I) -> Vec<Incident>
where
    I: IntoIterator<Item = (DateTime<Utc>, CheckStatus, Option<String>)>,
{
    let mut out = Vec::new();
    let mut current: Option<Incident> = None;
    for (ts, status, error) in observations {
        let bad = matches!(status, CheckStatus::Down | CheckStatus::Error);
        if bad {
            if let Some(inc) = current.as_mut() {
                extend_incident(inc, ts, status, error);
            } else {
                current = Some(new_incident(target_id, ts, status, error));
            }
        } else if let Some(inc) = current.take() {
            out.push(inc);
        }
    }
    if let Some(mut inc) = current {
        // Trailing bad run is still ongoing — clear the `ended_at`/`duration_secs`
        // we may have populated from earlier observations in the same run.
        inc.ended_at = None;
        inc.duration_secs = None;
        out.push(inc);
    }
    out
}

fn extend_incident(
    inc: &mut Incident,
    ts: DateTime<Utc>,
    status: CheckStatus,
    error: Option<String>,
) {
    inc.check_count += 1;
    if inc.error_sample.is_none() {
        inc.error_sample = error;
    }
    inc.ended_at = Some(ts);
    inc.duration_secs = Some((ts - inc.started_at).num_seconds().max(0) as u64);
    inc.status = status;
}

fn new_incident(
    target_id: Uuid,
    ts: DateTime<Utc>,
    status: CheckStatus,
    error: Option<String>,
) -> Incident {
    Incident {
        id: Uuid::now_v7(),
        target_id: Some(target_id),
        target_name: None,
        started_at: ts,
        ended_at: None,
        status,
        duration_secs: None,
        check_count: 1,
        error_sample: error,
        severity: IncidentSeverity::default(),
        counts_as_downtime: true,
        public_title: None,
        public_description: None,
        created_at: None,
        updated_at: None,
        updates: Vec::new(),
        regions_down: Vec::new(),
        regions_up: Vec::new(),
        origin: IncidentOrigin::Monitor,
        recovering_since: None,
        recovered: Vec::new(),
        paused: Paused::default(),
    }
}

// ───────────────────────── Operational incident model ─────────────────────
// The narration `Incident` above is the PUBLIC projection — it is serialised
// to the public API and MCP. The types below are the INTERNAL operational
// projection over the same `incidents` row: state machine, ownership,
// escalation bookkeeping. They are a deliberately separate read-model so
// internal fields (assignee, acknowledged_by, next_escalation_at) can never
// leak into a public response.

/// Internal operational state. Orthogonal to the public `IncidentStatusPhase`:
/// acknowledging halts paging, it does not post a customer-facing update.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum IncidentState {
    #[default]
    Triggered,
    Acknowledged,
    Resolved,
}

impl IncidentState {
    pub const ALL: &'static [Self] = &[Self::Triggered, Self::Acknowledged, Self::Resolved];

    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Triggered => "triggered",
            Self::Acknowledged => "acknowledged",
            Self::Resolved => "resolved",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            "acknowledged" => Self::Acknowledged,
            "resolved" => Self::Resolved,
            _ => Self::Triggered,
        }
    }

    /// `true` while the incident is still actionable (not yet resolved).
    pub fn is_open(self) -> bool {
        matches!(self, Self::Triggered | Self::Acknowledged)
    }
}

/// Paging behaviour. `high` pages on-call; `low` records the incident but does
/// not page (PagerDuty's urgency split, distinct from customer-facing severity).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum IncidentUrgency {
    #[default]
    High,
    Low,
}

impl IncidentUrgency {
    pub const ALL: &'static [Self] = &[Self::High, Self::Low];
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Low => "low",
        }
    }
    pub fn from_db_str(s: &str) -> Self {
        match s {
            "low" => Self::Low,
            _ => Self::High,
        }
    }
}

/// How the incident came to exist: auto-opened from a monitor's check stream,
/// or manually declared by an operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum IncidentOrigin {
    #[default]
    Monitor,
    Manual,
    /// Opened by the first failing member of a group that alerts as one.
    Group,
    /// Opened by an alert another tool sent in, with no monitor.
    Alert,
}

impl IncidentOrigin {
    pub const ALL: &'static [Self] = &[Self::Monitor, Self::Manual, Self::Group, Self::Alert];
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Monitor => "monitor",
            Self::Manual => "manual",
            Self::Group => "group",
            Self::Alert => "alert",
        }
    }
    pub fn from_db_str(s: &str) -> Self {
        match s {
            "manual" => Self::Manual,
            "group" => Self::Group,
            "alert" => Self::Alert,
            _ => Self::Monitor,
        }
    }
}

/// Whether the incident is published to a public status page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum IncidentVisibility {
    #[default]
    Internal,
    Public,
}

impl IncidentVisibility {
    pub const ALL: &'static [Self] = &[Self::Internal, Self::Public];
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Internal => "internal",
            Self::Public => "public",
        }
    }
    pub fn from_db_str(s: &str) -> Self {
        match s {
            "public" => Self::Public,
            _ => Self::Internal,
        }
    }
}

/// Kind of internal timeline entry. Mirrors the `incident_events.kind` CHECK.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum IncidentEventKind {
    Triggered,
    Acknowledged,
    Assigned,
    Unassigned,
    Escalated,
    Notified,
    Note,
    SeverityChanged,
    DowntimeChanged,
    StateChanged,
    Resolved,
    Reopened,
    Published,
    Unpublished,
    PostmortemPublished,
    PostmortemUnpublished,
    MonitorDeleted,
    MemberDown,
    MemberUp,
    GroupDeleted,
    /// A group delete handed this member back to its own channels: a new episode.
    Detached,
    /// On a member: it failed, or is still down, while its group's rule does
    /// not hold.
    GroupWaiting,
}

impl IncidentEventKind {
    pub const ALL: &'static [Self] = &[
        Self::Triggered,
        Self::Acknowledged,
        Self::Assigned,
        Self::Unassigned,
        Self::Escalated,
        Self::Notified,
        Self::Note,
        Self::SeverityChanged,
        Self::DowntimeChanged,
        Self::StateChanged,
        Self::Resolved,
        Self::Reopened,
        Self::Published,
        Self::Unpublished,
        Self::PostmortemPublished,
        Self::PostmortemUnpublished,
        Self::MonitorDeleted,
        Self::MemberDown,
        Self::MemberUp,
        Self::GroupDeleted,
        Self::Detached,
        Self::GroupWaiting,
    ];
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Triggered => "triggered",
            Self::Acknowledged => "acknowledged",
            Self::Assigned => "assigned",
            Self::Unassigned => "unassigned",
            Self::Escalated => "escalated",
            Self::Notified => "notified",
            Self::Note => "note",
            Self::SeverityChanged => "severity_changed",
            Self::DowntimeChanged => "downtime_changed",
            Self::StateChanged => "state_changed",
            Self::Resolved => "resolved",
            Self::Reopened => "reopened",
            Self::Published => "published",
            Self::Unpublished => "unpublished",
            Self::PostmortemPublished => "postmortem_published",
            Self::PostmortemUnpublished => "postmortem_unpublished",
            Self::MonitorDeleted => "monitor_deleted",
            Self::MemberDown => "member_down",
            Self::MemberUp => "member_up",
            Self::GroupDeleted => "group_deleted",
            Self::Detached => "detached",
            Self::GroupWaiting => "group_waiting",
        }
    }

    /// Starts a new episode of the incident it is logged on.
    pub fn starts_episode(self) -> bool {
        matches!(self, Self::Reopened | Self::Detached)
    }

    /// Unknown values fall back to `Note` so a forward-migrated row never
    /// panics a read path.
    pub fn from_db_str(s: &str) -> Self {
        match s {
            "triggered" => Self::Triggered,
            "acknowledged" => Self::Acknowledged,
            "assigned" => Self::Assigned,
            "unassigned" => Self::Unassigned,
            "escalated" => Self::Escalated,
            "notified" => Self::Notified,
            "severity_changed" => Self::SeverityChanged,
            "downtime_changed" => Self::DowntimeChanged,
            "state_changed" => Self::StateChanged,
            "resolved" => Self::Resolved,
            "reopened" => Self::Reopened,
            "published" => Self::Published,
            "unpublished" => Self::Unpublished,
            "postmortem_published" => Self::PostmortemPublished,
            "postmortem_unpublished" => Self::PostmortemUnpublished,
            "monitor_deleted" => Self::MonitorDeleted,
            "member_down" => Self::MemberDown,
            "member_up" => Self::MemberUp,
            "group_deleted" => Self::GroupDeleted,
            "detached" => Self::Detached,
            "group_waiting" => Self::GroupWaiting,
            _ => Self::Note,
        }
    }
}

/// Delivery status of a paging attempt (`incident_notifications.status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum NotificationStatus {
    Queued,
    Sent,
    Failed,
    Suppressed,
}

impl NotificationStatus {
    pub const ALL: &'static [Self] = &[Self::Queued, Self::Sent, Self::Failed, Self::Suppressed];
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Sent => "sent",
            Self::Failed => "failed",
            Self::Suppressed => "suppressed",
        }
    }
    pub fn from_db_str(s: &str) -> Self {
        match s {
            "sent" => Self::Sent,
            "failed" => Self::Failed,
            "suppressed" => Self::Suppressed,
            _ => Self::Queued,
        }
    }
}

/// Why a page was sent (`incident_notifications.reason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum NotificationReason {
    Opened,
    Escalated,
    Resolved,
    Reopened,
    /// Monitoring stopped: the probes covering this monitor all went silent
    /// (no incident — orthogonal to up/down). Distinct wording: "no data".
    NoData,
    /// Monitoring resumed after a `NoData` notice.
    DataResumed,
    /// Periodic nudge that an already-paged incident is still unacknowledged.
    Reminder,
    /// The monitor was deleted and its incident closed with it. Not a
    /// recovery: nothing says the service came back.
    MonitorDeleted,
    /// More members of a group already alerting went down.
    MemberDown,
    /// The group was deleted and its incident closed with it; not a recovery.
    GroupDeleted,
    /// A member failed while its group's rule does not hold. A notice, not a
    /// page: nobody is asked to act.
    #[serde(rename = "below_rule")]
    BelowRule,
}

/// What responders and status page readers are told when a monitor's deletion
/// closes its incident.
pub const MONITOR_DELETED_MESSAGE: &str = "Monitoring was removed; this incident was closed.";

/// What responders are told when deleting a group closes its incident.
pub const GROUP_DELETED_MESSAGE: &str = "The group was deleted; this incident was closed.";

impl NotificationReason {
    pub const ALL: &'static [Self] = &[
        Self::Opened,
        Self::Escalated,
        Self::Resolved,
        Self::Reopened,
        Self::NoData,
        Self::DataResumed,
        Self::Reminder,
        Self::MonitorDeleted,
        Self::MemberDown,
        Self::GroupDeleted,
        Self::BelowRule,
    ];
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Opened => "opened",
            Self::Escalated => "escalated",
            Self::Resolved => "resolved",
            Self::Reopened => "reopened",
            Self::NoData => "no_data",
            Self::DataResumed => "data_resumed",
            Self::Reminder => "reminder",
            Self::MonitorDeleted => "monitor_deleted",
            Self::MemberDown => "member_down",
            Self::GroupDeleted => "group_deleted",
            Self::BelowRule => "below_rule",
        }
    }
    /// An incident still running that nobody has been told to stop chasing,
    /// so a page about it can offer to take it. An all-clear or a monitoring
    /// gap has nothing to take.
    pub fn awaits_acknowledgement(self) -> bool {
        matches!(
            self,
            Self::Opened | Self::Escalated | Self::Reopened | Self::Reminder
        )
    }

    /// Tells responders the incident is over, so it goes to the channels that
    /// were paged and still goes out once the monitor is gone.
    pub fn closes_incident(self) -> bool {
        matches!(
            self,
            Self::Resolved | Self::MonitorDeleted | Self::GroupDeleted
        )
    }

    /// `None` for a reason this build does not know, which is what a row
    /// written by a newer build is after a rollback. Reading one as a page
    /// would send it.
    pub fn from_db_str(s: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|r| r.as_db_str() == s)
    }
}

/// A public update the platform words itself. Its stored English is what
/// names the line, so a page in another language can show its own words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeneratedUpdate {
    /// Opens a monitor's incident on a page, so subscribers hear the outage
    /// start and not only its end.
    Detected,
    Recovered,
    /// A publish with no words of its own.
    Investigating,
    /// A resolve that gave the page no words of its own.
    Resolved,
    MonitorDeleted,
}

impl GeneratedUpdate {
    pub const ALL: [Self; 5] = [
        Self::Detected,
        Self::Recovered,
        Self::Investigating,
        Self::Resolved,
        Self::MonitorDeleted,
    ];

    pub const fn text(self) -> &'static str {
        match self {
            Self::Detected => "Automatically detected — monitoring checks are failing.",
            Self::Recovered => "Automatically resolved — monitoring checks have recovered.",
            Self::Investigating => "We are investigating this incident.",
            Self::Resolved => "This incident has been resolved.",
            Self::MonitorDeleted => MONITOR_DELETED_MESSAGE,
        }
    }

    pub fn from_text(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|line| line.text() == text)
    }
}

/// Internal operational projection of an `incidents` row. Returned by the
/// `IncidentOpsStore`; never serialised to a public/anonymous surface.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct OpsIncident {
    pub id: Uuid,
    /// The monitor while it exists. Cleared when the monitor is deleted; the
    /// incident keeps its history and `target_name` still names it.
    #[schema(nullable = true)]
    pub target_id: Option<Uuid>,
    /// The monitor's id, kept after the monitor is deleted, so two deleted
    /// monitors that shared a name stay apart. `None` only for an incident
    /// declared without a monitor.
    #[serde(default)]
    #[schema(nullable = true)]
    pub target_ref: Option<Uuid>,
    /// Name and kind of the incident's monitor, current while it exists and
    /// as it last was once deleted. `None` only for an incident declared
    /// without a monitor.
    #[serde(default)]
    #[schema(nullable = true)]
    pub target_name: Option<String>,
    #[serde(default)]
    #[schema(nullable = true)]
    pub target_kind: Option<String>,
    /// Set when deleting the monitor closed the incident. Nothing was resolved,
    /// so it counts toward neither MTTR nor who resolved what.
    #[serde(default)]
    pub closed_by_monitor_delete: bool,
    #[schema(nullable = true)]
    pub title: Option<String>,
    pub state: IncidentState,
    pub severity: IncidentSeverity,
    pub urgency: IncidentUrgency,
    pub origin: IncidentOrigin,
    pub visibility: IncidentVisibility,
    /// Whether this incident may page at all. Honoured by every open-side
    /// path, not just the first signal: the sweep that sends a first page a
    /// lost signal left owed included.
    #[serde(default = "default_true")]
    pub paging_enabled: bool,
    #[serde(default = "default_true")]
    pub counts_as_downtime: bool,
    pub started_at: DateTime<Utc>,
    #[schema(nullable = true)]
    pub ended_at: Option<DateTime<Utc>>,
    #[schema(nullable = true)]
    pub acknowledged_at: Option<DateTime<Utc>>,
    #[schema(nullable = true)]
    pub acknowledged_by: Option<UserId>,
    #[schema(nullable = true)]
    pub assigned_to: Option<UserId>,
    #[schema(nullable = true)]
    pub resolved_by: Option<UserId>,
    #[schema(nullable = true)]
    pub escalation_policy_id: Option<Uuid>,
    pub escalation_level: i32,
    pub escalation_round: i32,
    #[schema(nullable = true)]
    pub next_escalation_at: Option<DateTime<Utc>>,
    /// When the recovery it is waiting out began. While set the monitor is
    /// back up and paging pauses; the incident closes once the recovery holds.
    #[serde(default)]
    #[schema(nullable = true)]
    pub recovering_since: Option<DateTime<Utc>>,
    pub check_count: u64,
    #[schema(nullable = true)]
    pub error_sample: Option<String>,
    /// Regions that have confirmed the failure at any point in this incident,
    /// and those that have not (empty = single-region).
    #[serde(default)]
    pub regions_down: Vec<String>,
    #[serde(default)]
    pub regions_up: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(flatten)]
    pub group: IncidentGroupLink,
    #[serde(flatten)]
    pub alert: IncidentAlertLink,
}

/// What an alert incident came from. Set only on `origin: "alert"`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct IncidentAlertLink {
    /// The source that sent it, as it last was once deleted.
    #[serde(default)]
    #[schema(nullable = true)]
    pub alert_source: Option<IncidentAlertSourceRef>,
    /// The key the source's events for this incident share.
    #[serde(default)]
    #[schema(nullable = true)]
    pub dedup_key: Option<String>,
    /// Set when deleting the source closed the incident. Nothing was
    /// resolved, so it counts toward neither MTTR nor who resolved what.
    #[serde(default)]
    pub closed_by_source_delete: bool,
}

/// What the tool last said about an alert incident.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct IncidentAlertState {
    /// Alerts firing in it at the last event.
    pub firing_count: u32,
    /// Repeats recorded. One that changes nothing is recorded at most once a
    /// minute.
    pub repeat_count: u32,
    pub last_event_at: DateTime<Utc>,
    /// The latest firing time the tool sent, on its own clock.
    #[schema(nullable = true)]
    pub fired_at: Option<DateTime<Utc>>,
    pub labels: std::collections::BTreeMap<String, String>,
    pub annotations: std::collections::BTreeMap<String, String>,
    pub links: Vec<AlertSourceLink>,
    /// The worst severity the tool has reported for it. A person's change
    /// sticks until the tool reports worse.
    pub reported_severity: IncidentSeverity,
}

/// A link an alert's sender attached. Only `http` and `https` are kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AlertSourceLink {
    pub href: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct IncidentAlertSourceRef {
    /// Null once the source is deleted.
    #[schema(nullable = true)]
    pub id: Option<Uuid>,
    pub name: String,
}

impl IncidentAlertLink {
    pub fn source_id(&self) -> Option<Uuid> {
        self.alert_source.as_ref().and_then(|s| s.id)
    }

    pub fn source_name(&self) -> Option<String> {
        self.alert_source.as_ref().map(|s| s.name.clone())
    }
}

/// An incident's place in a group that alerts as one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct IncidentGroupLink {
    /// A group incident's group. Set only on `origin: "group"`.
    #[serde(default)]
    #[schema(nullable = true)]
    pub group: Option<IncidentGroupRef>,
    /// The group a member incident opened routed to; cleared by a group delete.
    #[serde(skip)]
    pub routed_group_id: Option<Uuid>,
    /// The group incident a member incident is part of. Acknowledge and
    /// resolve that one instead.
    #[serde(default)]
    #[schema(nullable = true)]
    pub group_incident_id: Option<Uuid>,
    /// Set when deleting the group closed the incident. Nothing was resolved,
    /// so it counts toward neither MTTR nor who resolved what.
    #[serde(default)]
    pub closed_by_group_delete: bool,
    /// When a member incident last started waiting for its group's rule. It
    /// waits while it is open and part of no group incident; the time stays
    /// once it closes.
    #[serde(default)]
    #[schema(nullable = true)]
    pub group_waiting_since: Option<DateTime<Utc>>,
}

/// The group a group incident is about, as it last was once deleted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct IncidentGroupRef {
    /// Null once the group is deleted.
    #[schema(nullable = true)]
    pub id: Option<Uuid>,
    pub name: String,
}

impl IncidentGroupLink {
    pub fn group_id(&self) -> Option<Uuid> {
        self.group.as_ref().and_then(|g| g.id)
    }

    pub fn group_name(&self) -> Option<String> {
        self.group.as_ref().map(|g| g.name.clone())
    }

    /// A member incident, while open, waits below its group's rule.
    pub fn waits(&self) -> bool {
        self.group_waiting_since.is_some() && self.group_incident_id.is_none()
    }
}

#[cfg(test)]
impl OpsIncident {
    /// A monitor's incident in `state`, every other field at its plainest.
    pub(crate) fn sample(state: IncidentState) -> Self {
        Self {
            alert: Default::default(),
            id: Uuid::now_v7(),
            target_id: Some(Uuid::now_v7()),
            target_ref: None,
            target_name: None,
            target_kind: None,
            closed_by_monitor_delete: false,
            group: Default::default(),
            title: None,
            state,
            severity: crate::domain::IncidentSeverity::Major,
            urgency: crate::domain::IncidentUrgency::High,
            origin: crate::domain::IncidentOrigin::Monitor,
            visibility: crate::domain::IncidentVisibility::Internal,
            paging_enabled: true,
            counts_as_downtime: true,
            started_at: Utc::now(),
            ended_at: None,
            acknowledged_at: None,
            acknowledged_by: None,
            assigned_to: None,
            resolved_by: None,
            escalation_policy_id: None,
            escalation_level: 0,
            escalation_round: 0,
            next_escalation_at: None,
            check_count: 2,
            error_sample: None,
            regions_down: Vec::new(),
            regions_up: Vec::new(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            recovering_since: None,
        }
    }
}

impl OpsIncident {
    /// The incident had a monitor that has since been deleted.
    pub fn monitor_deleted(&self) -> bool {
        self.target_id.is_none() && self.target_name.is_some()
    }

    /// A monitor's own incident whose monitor was deleted: it ended with the
    /// monitor and lives on as history, on the pages that showed the monitor.
    /// A declared one stays a person's to run.
    pub fn ended_with_monitor(&self) -> bool {
        self.origin == IncidentOrigin::Monitor && self.monitor_deleted()
    }

    /// An alert incident whose source has since been deleted.
    pub fn source_deleted(&self) -> bool {
        self.origin == IncidentOrigin::Alert && self.alert.source_id().is_none()
    }

    /// Reopened, an incident that ended with its monitor or its alert source
    /// would have nothing to watch or close it, and a group incident or one of
    /// its members would leave the group's members out of step.
    pub fn reopenable(&self) -> bool {
        !self.ended_with_monitor()
            && !self.source_deleted()
            && self.origin != IncidentOrigin::Group
            && self.group.group_incident_id.is_none()
    }

    /// What an ended incident tells the responders it paged: a delete that
    /// closed it says so rather than claiming a recovery.
    pub fn closing_reason(&self) -> NotificationReason {
        if self.closed_by_monitor_delete {
            NotificationReason::MonitorDeleted
        } else if self.group.closed_by_group_delete {
            NotificationReason::GroupDeleted
        } else {
            NotificationReason::Resolved
        }
    }

    /// May page at all: paging is on and it has a monitor, or it is a group
    /// incident whose group still exists, or an alert incident whose source
    /// still exists. `may_page_predicate!` in SQL.
    pub fn may_page(&self) -> bool {
        self.paging_enabled
            && (self.target_id.is_some()
                || (self.origin == IncidentOrigin::Group && self.group.group_id().is_some())
                || (self.origin == IncidentOrigin::Alert && self.alert.source_id().is_some()))
    }
}

fn default_true() -> bool {
    true
}

/// Operator-declared incident not driven by a monitor's check stream.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NewManualIncident {
    #[schema(max_length = 200)]
    pub title: String,
    #[serde(default)]
    pub severity: IncidentSeverity,
    #[serde(default)]
    pub urgency: IncidentUrgency,
    /// Optional monitor to associate; manual incidents may stand alone.
    #[serde(default)]
    #[schema(nullable = true)]
    pub target_id: Option<Uuid>,
    /// Pages a monitor-less incident appears on once published. Refused
    /// alongside `target_id`, whose pages are the ones carrying that monitor.
    #[serde(default)]
    pub status_page_ids: Vec<Uuid>,
    /// Publish to the incident's status pages as it opens.
    #[serde(default)]
    pub visibility: IncidentVisibility,
    /// Page through the monitor's escalation policy and channels, so it needs
    /// `target_id`. Off by default: an unasked-for page reads as the product
    /// misfiring.
    #[serde(default)]
    pub notify: bool,
    /// Off by default: a declaration has no failing check behind it.
    #[serde(default)]
    pub counts_as_downtime: bool,
}

/// One internal timeline entry.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct IncidentEvent {
    pub id: Uuid,
    pub incident_id: Uuid,
    pub occurred_at: DateTime<Utc>,
    pub kind: IncidentEventKind,
    pub actor_type: ActorType,
    #[schema(nullable = true)]
    pub actor_id: Option<UserId>,
    pub detail: Value,
    #[schema(nullable = true)]
    pub message: Option<String>,
}

/// One responder acknowledging an incident's current episode. The earliest
/// holds the credit mirrored on the incident's `acknowledged_by`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncidentAcknowledgement {
    pub incident_id: Uuid,
    pub actor_type: ActorType,
    /// `None` when it named nobody, or for a member whose account is gone.
    pub actor_id: Option<UserId>,
    /// Named nobody when it landed, as opposed to a member since deleted.
    pub anonymous: bool,
    pub at: DateTime<Utc>,
}

/// One paging delivery-log entry.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct IncidentNotification {
    pub id: Uuid,
    pub incident_id: Uuid,
    #[schema(nullable = true)]
    pub escalation_level: Option<i32>,
    #[schema(nullable = true)]
    pub target_user_id: Option<UserId>,
    #[schema(nullable = true)]
    pub channel_id: Option<Uuid>,
    pub transport: String,
    pub reason: NotificationReason,
    pub status: NotificationStatus,
    pub attempt: i32,
    #[schema(nullable = true)]
    pub error: Option<String>,
    /// The episode (how many times the incident had reopened) this page was
    /// sent for.
    pub episode: i64,
    pub created_at: DateTime<Utc>,
    #[schema(nullable = true)]
    pub sent_at: Option<DateTime<Utc>>,
    /// When the retry sweep will next re-attempt a failed delivery; `None` once
    /// it has been sent, suppressed, or dead-lettered (attempts exhausted).
    #[schema(nullable = true)]
    pub next_attempt_at: Option<DateTime<Utc>>,
    /// Pushover emergency receipt id, polled for acknowledgement and cancelled
    /// when the incident resolves. `None` for ordinary deliveries.
    #[schema(nullable = true)]
    pub provider_receipt: Option<String>,
    /// When the recipient acknowledged an emergency page (Pushover). `None`
    /// until acknowledged, or for non-emergency deliveries.
    #[schema(nullable = true)]
    pub acked_at: Option<DateTime<Utc>>,
}

/// A paging delivery-log row to persist. The store stamps `id`/`created_at`.
#[derive(Debug, Clone)]
pub struct NewIncidentNotification {
    pub org: OrgId,
    pub incident_id: Uuid,
    pub escalation_level: Option<i32>,
    pub target_user_id: Option<UserId>,
    pub channel_id: Option<Uuid>,
    pub transport: String,
    pub reason: NotificationReason,
    pub status: NotificationStatus,
    pub attempt: i32,
    pub error: Option<String>,
    pub sent_at: Option<DateTime<Utc>>,
    /// The episode the page was decided for, read before it went out: a reopen
    /// while it is still sending does not make it the new episode's.
    pub episode: i64,
}

/// Result of one paging attempt, applied to its `incident_notifications` row by
/// `IncidentOpsStore::mark_notification`.
#[derive(Debug, Clone)]
pub struct NotificationOutcome {
    pub status: NotificationStatus,
    pub attempt: i32,
    pub error: Option<String>,
    pub sent_at: Option<DateTime<Utc>>,
    /// Schedules the next retry (backoff), or clears it once the row is sent,
    /// suppressed, or dead-lettered (attempts exhausted).
    pub next_attempt_at: Option<DateTime<Utc>>,
    /// Pushover emergency receipt id captured on a successful send; persisted so
    /// the poll/cancel steps can find it. `None` for ordinary deliveries.
    pub provider_receipt: Option<String>,
}

// ───────────────────────── Lifecycle state machine ────────────────────────

/// A requested operational transition. `Resolve` is a human action;
/// `AutoResolve` is the writer detecting recovery — they reach the same state
/// but the store records a different `resolved_by` (a user vs `NULL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncidentTransition {
    Acknowledge,
    Resolve,
    /// A press on an alert's Resolve button: like `Resolve`, but refused once
    /// the incident is closed, so a second press, or one after the monitor
    /// recovered, is not recorded as someone closing it.
    ResolveOpen,
    AutoResolve,
    Reopen,
}

/// An illegal transition for the incident's current state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransitionError {
    pub from: IncidentState,
    pub transition: IncidentTransition,
}

impl std::fmt::Display for TransitionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "illegal incident transition {:?} from state {}",
            self.transition,
            self.from.as_db_str()
        )
    }
}

impl std::error::Error for TransitionError {}

/// Pure state-machine step. Returns the resulting state or rejects an illegal
/// transition. Acknowledge and resolve are
/// idempotent within an open/resolved state; reopen is only valid from
/// `resolved`; a resolved incident cannot be acknowledged (reopen first).
pub fn next_state(
    current: IncidentState,
    transition: IncidentTransition,
) -> Result<IncidentState, TransitionError> {
    use IncidentState::*;
    use IncidentTransition::*;
    let err = || TransitionError {
        from: current,
        transition,
    };
    match (current, transition) {
        // Acknowledge: only an open incident; idempotent while acknowledged.
        (Triggered | Acknowledged, Acknowledge) => Ok(Acknowledged),
        (Resolved, Acknowledge) => Err(err()),
        // Resolve (manual or auto): from any open state; idempotent if resolved.
        (Triggered | Acknowledged | Resolved, Resolve | AutoResolve) => Ok(Resolved),
        (Triggered | Acknowledged, ResolveOpen) => Ok(Resolved),
        (Resolved, ResolveOpen) => Err(err()),
        // Reopen: only a resolved incident returns to triggered.
        (Resolved, Reopen) => Ok(Triggered),
        (Triggered | Acknowledged, Reopen) => Err(err()),
    }
}

/// One follow-up task captured in a postmortem.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ActionItem {
    pub text: String,
    #[serde(default)]
    #[schema(nullable = true)]
    pub owner_user_id: Option<UserId>,
    #[serde(default)]
    pub done: bool,
}

/// Request-side shape. The stored `ActionItem` stays lenient so a key added
/// later never breaks a read of what is already in the row.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ActionItemInput {
    text: String,
    #[serde(default)]
    #[schema(nullable = true)]
    owner_user_id: Option<UserId>,
    #[serde(default)]
    done: bool,
}

impl ActionItem {
    pub(crate) fn deserialize_strict_list<'de, D: serde::Deserializer<'de>>(
        d: D,
    ) -> Result<Vec<Self>, D::Error> {
        Vec::<ActionItemInput>::deserialize(d).map(|items| {
            items
                .into_iter()
                .map(|i| Self {
                    text: i.text,
                    owner_user_id: i.owner_user_id,
                    done: i.done,
                })
                .collect()
        })
    }
}

/// Retrospective document attached to a single incident.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct IncidentPostmortem {
    pub incident_id: Uuid,
    #[schema(nullable = true)]
    pub summary: Option<String>,
    #[schema(nullable = true)]
    pub root_cause: Option<String>,
    #[schema(nullable = true)]
    pub impact: Option<String>,
    pub action_items: Vec<ActionItem>,
    #[schema(nullable = true)]
    pub author_id: Option<UserId>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// `null` until the operator publishes the postmortem.
    #[schema(nullable = true)]
    pub published_at: Option<DateTime<Utc>>,
}

/// Operator-supplied postmortem content. Each field replaces the stored value;
/// `action_items` is the full list every save. `summary`, `root_cause` and
/// `impact` are Markdown, with every line break kept. Raw HTML shows as typed.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PostmortemUpsert {
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub root_cause: Option<String>,
    #[serde(default)]
    pub impact: Option<String>,
    #[serde(default, deserialize_with = "ActionItem::deserialize_strict_list")]
    #[schema(value_type = Vec<ActionItemInput>)]
    pub action_items: Vec<ActionItem>,
}

/// One severity/state/cause bucket in the incident metrics rollup.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MetricBucket {
    pub key: String,
    pub count: u64,
}

impl MetricBucket {
    /// One bucket per key, the counts of a repeated key summed, most first, ties by key.
    pub fn ranked(counts: impl IntoIterator<Item = (String, u64)>) -> Vec<Self> {
        let mut totals: HashMap<String, u64> = Default::default();
        for (key, n) in counts {
            *totals.entry(key).or_default() += n;
        }
        let mut buckets: Vec<Self> = totals
            .into_iter()
            .map(|(key, count)| Self { key, count })
            .collect();
        buckets.sort_by(|a, b| b.count.cmp(&a.count).then(a.key.cmp(&b.key)));
        buckets
    }
}

/// A monitor's share of the window: incidents opened and downtime.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MonitorIncidentCount {
    /// `None` once the monitor has been deleted.
    #[schema(nullable = true)]
    pub target_id: Option<Uuid>,
    /// The monitor's id, kept after the monitor is deleted.
    pub target_ref: Uuid,
    /// The monitor's name; for a deleted monitor, the name it last had.
    pub name: String,
    pub count: u64,
    /// Downtime inside the window, weighed as uptime weighs it.
    pub downtime_secs: u64,
}

impl MonitorIncidentCount {
    const RANKED: usize = 10;

    pub fn noisiest(monitors: &[Self]) -> Vec<Self> {
        Self::top(monitors, |m| m.count > 0, |m| (m.count, m.downtime_secs))
    }

    pub fn longest_down(monitors: &[Self]) -> Vec<Self> {
        Self::top(
            monitors,
            |m| m.count > 0 || m.downtime_secs > 0,
            |m| (m.downtime_secs, m.count),
        )
    }

    fn top(
        monitors: &[Self],
        keep: impl Fn(&Self) -> bool,
        rank: impl Fn(&Self) -> (u64, u64),
    ) -> Vec<Self> {
        let mut top: Vec<&Self> = monitors.iter().filter(|m| keep(m)).collect();
        top.sort_by(|a, b| {
            rank(b)
                .cmp(&rank(a))
                .then_with(|| a.name.cmp(&b.name))
                .then(a.target_ref.cmp(&b.target_ref))
        });
        top.into_iter().take(Self::RANKED).cloned().collect()
    }

    /// A counted incident always had a monitor, so a missing id means it was
    /// deleted.
    pub fn monitor_deleted(&self) -> bool {
        self.target_id.is_none()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum TrendStep {
    Day,
    Week,
}

impl TrendStep {
    pub const fn for_window(days: u32) -> Self {
        if days <= 31 { Self::Day } else { Self::Week }
    }

    /// The wire name, and the unit `date_trunc` takes.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Week => "week",
        }
    }

    /// First day of the bucket `at` falls in: a UTC day, or a week from Monday.
    pub fn bucket(self, at: DateTime<Utc>) -> NaiveDate {
        let day = at.date_naive();
        match self {
            Self::Day => day,
            Self::Week => day - Days::new(day.weekday().num_days_from_monday().into()),
        }
    }

    const fn days(self) -> u64 {
        match self {
            Self::Day => 1,
            Self::Week => 7,
        }
    }
}

/// Incidents opened in one UTC day, or in one week starting on a Monday.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct IncidentTrendBucket {
    pub start: NaiveDate,
    pub count: u64,
}

impl IncidentTrendBucket {
    /// Every bucket from `since` to `now`, oldest first, quiet ones at zero.
    pub fn series(
        step: TrendStep,
        since: DateTime<Utc>,
        now: DateTime<Utc>,
        counts: &HashMap<NaiveDate, u64>,
    ) -> Vec<Self> {
        let last = step.bucket(now);
        std::iter::successors(Some(step.bucket(since)), |start| {
            start.checked_add_days(Days::new(step.days()))
        })
        .take_while(|start| *start <= last)
        .map(|start| Self {
            start,
            count: counts.get(&start).copied().unwrap_or(0),
        })
        .collect()
    }
}

/// The window of the same length just before the reported one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PreviousIncidentWindow {
    pub total: u64,
    pub downtime_secs: u64,
}

/// Aggregate incident reporting over a trailing window. `mtta`/`mttr` are means
/// in seconds, `null` when no incident in the window qualifies (none acked, or
/// none resolved).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct IncidentMetrics {
    pub window_days: u32,
    pub total: u64,
    #[schema(nullable = true)]
    pub mtta_secs: Option<f64>,
    /// Median time to acknowledge, which one slow answer does not move.
    #[schema(nullable = true)]
    pub mtta_median_secs: Option<f64>,
    #[schema(nullable = true)]
    pub mtta_max_secs: Option<f64>,
    /// The incident `mtta_max_secs` was measured on.
    #[schema(nullable = true)]
    pub mtta_max_incident_id: Option<Uuid>,
    /// How many of `total` the `mtta` figures cover: those acknowledged, less
    /// any split off when their group was deleted.
    pub acknowledged: u64,
    #[schema(nullable = true)]
    pub mttr_secs: Option<f64>,
    /// Median time to resolve, which one long outage does not move.
    #[schema(nullable = true)]
    pub mttr_median_secs: Option<f64>,
    #[schema(nullable = true)]
    pub mttr_max_secs: Option<f64>,
    /// The incident `mttr_max_secs` was measured on.
    #[schema(nullable = true)]
    pub mttr_max_incident_id: Option<Uuid>,
    /// Downtime inside the window summed across monitors, weighed as uptime
    /// weighs it. Counts incidents that opened before the window too.
    pub downtime_secs: u64,
    /// `null` when the organization is younger than that window.
    #[schema(nullable = true)]
    pub previous: Option<PreviousIncidentWindow>,
    /// Bucket length of `trend`: `day` up to a 31-day window, else `week`.
    pub trend_step: TrendStep,
    /// Incidents opened over time, oldest first. The first and last buckets can
    /// reach past the window and count only what is inside it.
    pub trend: Vec<IncidentTrendBucket>,
    pub by_severity: Vec<MetricBucket>,
    pub by_state: Vec<MetricBucket>,
    /// Monitor incidents by what their checks failed with: `dns`, `tls`,
    /// `timeout`, `connection_refused`, `http_5xx`, `http_4xx`,
    /// `content_mismatch` or `other`. An incident counts by the error recorded
    /// when it opened, or when it worsened to the `down` check status if it
    /// later did; `error` is not `down`. A group incident counts once, by the
    /// first-started of its members that reached `down`, or of all its members
    /// when none did, passing over a member with no recorded error. Declared
    /// and alert incidents, and monitor incidents with no recorded error, are
    /// left out, so the counts can sum below `total`.
    pub by_cause: Vec<MetricBucket>,
    pub auto_resolved: u64,
    pub human_resolved: u64,
    /// Closed because their monitor or their group was deleted: in `total`
    /// and the resolved state, outside MTTR and the two counts above.
    #[serde(default)]
    pub closed_with_monitor: u64,
    /// Most incidents first.
    pub top_monitors: Vec<MonitorIncidentCount>,
    /// Longest downtime first.
    pub top_monitors_by_downtime: Vec<MonitorIncidentCount>,
}

#[cfg(test)]
mod report_tests {
    use super::*;
    use chrono::TimeZone;

    fn day(m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, m, d).unwrap()
    }

    fn at(m: u32, d: u32, h: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, m, d, h, 0, 0).unwrap()
    }

    #[test]
    fn a_daily_trend_covers_every_day_the_window_touches() {
        let counts = HashMap::from([(day(12, 20), 2)]);
        let got =
            IncidentTrendBucket::series(TrendStep::Day, at(12, 19, 8), at(12, 22, 8), &counts);
        let got: Vec<_> = got.iter().map(|b| (b.start, b.count)).collect();
        assert_eq!(
            got,
            [
                (day(12, 19), 0),
                (day(12, 20), 2),
                (day(12, 21), 0),
                (day(12, 22), 0),
            ]
        );
    }

    #[test]
    fn a_weekly_trend_starts_on_mondays() {
        let counts = HashMap::from([(day(12, 14), 3)]);
        let got =
            IncidentTrendBucket::series(TrendStep::Week, at(12, 9, 8), at(12, 21, 0), &counts);
        let got: Vec<_> = got.iter().map(|b| (b.start, b.count)).collect();
        assert_eq!(got, [(day(12, 7), 0), (day(12, 14), 3), (day(12, 21), 0)]);
    }

    fn monitor(name: &str, count: u64, downtime_secs: u64) -> MonitorIncidentCount {
        let id = Uuid::now_v7();
        MonitorIncidentCount {
            target_id: Some(id),
            target_ref: id,
            name: name.into(),
            count,
            downtime_secs,
        }
    }

    #[test]
    fn one_long_outage_outranks_many_blips_by_downtime_only() {
        let monitors = [
            monitor("flappy", 9, 60),
            monitor("nightly", 1, 79_200),
            monitor("carried-over", 0, 3_600),
            monitor("untouched", 0, 0),
        ];
        let names = |v: Vec<MonitorIncidentCount>| -> Vec<String> {
            v.into_iter().map(|m| m.name).collect()
        };
        assert_eq!(
            names(MonitorIncidentCount::noisiest(&monitors)),
            ["flappy", "nightly"]
        );
        assert_eq!(
            names(MonitorIncidentCount::longest_down(&monitors)),
            ["nightly", "carried-over", "flappy"]
        );
    }
}

#[cfg(test)]
mod transition_tests {
    use super::*;

    #[test]
    fn acknowledge_opens_then_idempotent() {
        assert_eq!(
            next_state(IncidentState::Triggered, IncidentTransition::Acknowledge),
            Ok(IncidentState::Acknowledged)
        );
        assert_eq!(
            next_state(IncidentState::Acknowledged, IncidentTransition::Acknowledge),
            Ok(IncidentState::Acknowledged)
        );
    }

    #[test]
    fn cannot_acknowledge_resolved() {
        assert!(next_state(IncidentState::Resolved, IncidentTransition::Acknowledge).is_err());
    }

    #[test]
    fn resolve_from_any_open_state_and_idempotent() {
        for from in [
            IncidentState::Triggered,
            IncidentState::Acknowledged,
            IncidentState::Resolved,
        ] {
            assert_eq!(
                next_state(from, IncidentTransition::Resolve),
                Ok(IncidentState::Resolved)
            );
            assert_eq!(
                next_state(from, IncidentTransition::AutoResolve),
                Ok(IncidentState::Resolved)
            );
        }
    }

    #[test]
    fn resolving_from_an_alert_needs_an_open_incident() {
        for from in [IncidentState::Triggered, IncidentState::Acknowledged] {
            assert_eq!(
                next_state(from, IncidentTransition::ResolveOpen),
                Ok(IncidentState::Resolved)
            );
        }
        assert!(next_state(IncidentState::Resolved, IncidentTransition::ResolveOpen).is_err());
    }

    #[test]
    fn reopen_only_from_resolved() {
        assert_eq!(
            next_state(IncidentState::Resolved, IncidentTransition::Reopen),
            Ok(IncidentState::Triggered)
        );
        assert!(next_state(IncidentState::Triggered, IncidentTransition::Reopen).is_err());
        assert!(next_state(IncidentState::Acknowledged, IncidentTransition::Reopen).is_err());
    }

    #[test]
    fn is_open_matches_non_resolved() {
        assert!(IncidentState::Triggered.is_open());
        assert!(IncidentState::Acknowledged.is_open());
        assert!(!IncidentState::Resolved.is_open());
    }

    #[test]
    fn db_str_roundtrips() {
        for s in IncidentState::ALL {
            assert_eq!(IncidentState::from_db_str(s.as_db_str()), *s);
        }
        for u in IncidentUrgency::ALL {
            assert_eq!(IncidentUrgency::from_db_str(u.as_db_str()), *u);
        }
        for o in IncidentOrigin::ALL {
            assert_eq!(IncidentOrigin::from_db_str(o.as_db_str()), *o);
        }
        for v in IncidentVisibility::ALL {
            assert_eq!(IncidentVisibility::from_db_str(v.as_db_str()), *v);
        }
        for k in IncidentEventKind::ALL {
            assert_eq!(IncidentEventKind::from_db_str(k.as_db_str()), *k);
        }
        for s in NotificationStatus::ALL {
            assert_eq!(NotificationStatus::from_db_str(s.as_db_str()), *s);
        }
        for r in NotificationReason::ALL {
            assert_eq!(NotificationReason::from_db_str(r.as_db_str()), Some(*r));
        }
    }

    #[test]
    fn a_reason_from_a_newer_build_is_not_read_as_a_page() {
        assert_eq!(NotificationReason::from_db_str("from_a_newer_build"), None);
        assert_eq!(NotificationReason::from_db_str(""), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn ts(seconds_from_epoch: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(seconds_from_epoch, 0).single().unwrap()
    }

    #[test]
    fn confirmed_downtime_clamps_to_window_and_now() {
        let (from, to, now) = (ts(1000), ts(2000), ts(2000));
        let mk = |start: i64, end: Option<i64>| {
            let mut i = new_incident(Uuid::nil(), ts(start), CheckStatus::Down, None);
            i.ended_at = end.map(ts);
            i
        };
        let incidents = vec![
            mk(1200, Some(1300)), // inside: 100s
            mk(900, Some(1100)),  // straddles start -> 100s
            mk(1800, None),       // ongoing -> clamp to now: 200s
            mk(100, Some(200)),   // before window: 0
        ];
        assert_eq!(confirmed_downtime_secs(&incidents, from, to, now), 400);
        assert!((uptime_pct_from_downtime(400, 1000) - 60.0).abs() < 1e-9);
    }

    /// An excluded row is listed but must not reach the sum.
    #[test]
    fn an_excluded_incident_contributes_no_downtime() {
        let (from, to, now) = (ts(1000), ts(2000), ts(2000));
        let mut counted = new_incident(Uuid::nil(), ts(1200), CheckStatus::Down, None);
        counted.ended_at = Some(ts(1300));
        let mut excluded = new_incident(Uuid::nil(), ts(1400), CheckStatus::Down, None);
        excluded.ended_at = Some(ts(1900));
        excluded.counts_as_downtime = false;
        let incidents = vec![counted, excluded];
        assert_eq!(confirmed_downtime_secs(&incidents, from, to, now), 100);
    }

    #[test]
    fn downtime_is_weighted_by_impact_the_way_the_status_page_weighs_it() {
        let (from, to, now) = (ts(0), ts(10_000), ts(10_000));
        let mk = |start: i64, status| {
            let mut i = new_incident(Uuid::nil(), ts(start), status, None);
            i.ended_at = Some(ts(start + 1_000));
            i
        };
        let major = mk(0, CheckStatus::Down);
        let mut partial = mk(2_000, CheckStatus::Down);
        partial.regions_up = vec!["eu-helsinki".into()];
        let slow = mk(4_000, CheckStatus::Degraded);
        let mut declared_minor = mk(6_000, CheckStatus::Down);
        declared_minor.origin = IncidentOrigin::Manual;
        declared_minor.severity = IncidentSeverity::Minor;
        let mut declared_critical = mk(8_000, CheckStatus::Down);
        declared_critical.origin = IncidentOrigin::Manual;
        declared_critical.severity = IncidentSeverity::Critical;
        let one = |i: &Incident| confirmed_downtime_secs(std::slice::from_ref(i), from, to, now);
        assert_eq!(one(&major), 1_000);
        assert_eq!(one(&partial), 300, "a partial outage counts for 30%");
        assert_eq!(one(&slow), 0, "degraded performance is not downtime");
        assert_eq!(
            one(&declared_minor),
            0,
            "a minor declaration reads as degraded"
        );
        assert_eq!(one(&declared_critical), 1_000);
    }

    #[test]
    fn a_stretch_it_was_back_up_in_is_not_downtime() {
        // Down a minute, up two, down a minute again inside the hold: one
        // incident, two minutes of downtime.
        let (from, to, now) = (ts(0), ts(10_000), ts(10_000));
        let mut inc = new_incident(Uuid::nil(), ts(1_000), CheckStatus::Down, None);
        inc.ended_at = Some(ts(1_240));
        inc.recovered = vec![Recovered {
            from: ts(1_060),
            until: ts(1_180),
        }];
        assert_eq!(confirmed_downtime_secs(&[inc], from, to, now), 120);
    }

    #[test]
    fn overlapping_incidents_on_one_monitor_count_once() {
        let (from, to, now) = (ts(0), ts(10_000), ts(10_000));
        let mut measured = new_incident(Uuid::nil(), ts(1_000), CheckStatus::Down, None);
        measured.ended_at = Some(ts(2_000));
        let mut declared = new_incident(Uuid::nil(), ts(1_500), CheckStatus::Down, None);
        declared.ended_at = Some(ts(2_500));
        declared.origin = IncidentOrigin::Manual;
        declared.severity = IncidentSeverity::Critical;
        let incidents = vec![measured, declared];
        assert_eq!(confirmed_downtime_secs(&incidents, from, to, now), 1_500);
    }

    /// A client that omits these cannot page an org by accident.
    #[test]
    fn a_declare_body_that_says_nothing_pages_nobody_and_stays_internal() {
        let new: NewManualIncident = serde_json::from_str(r#"{"title":"db failover"}"#).unwrap();
        assert!(!new.notify);
        assert_eq!(new.visibility, IncidentVisibility::Internal);
        assert!(!new.counts_as_downtime);
    }

    /// Rows predating the column are measured downtime, so the default is on.
    #[test]
    fn an_incident_json_without_the_flag_still_counts() {
        let inc: Incident = serde_json::from_str(
            r#"{"id":"00000000-0000-0000-0000-000000000000","target_id":null,
                "started_at":"2026-09-01T13:24:22Z","ended_at":null,"status":"down",
                "duration_secs":null,"check_count":2,"error_sample":null}"#,
        )
        .unwrap();
        assert!(inc.counts_as_downtime);
    }

    #[test]
    fn a_declare_body_can_ask_for_both() {
        let new: NewManualIncident =
            serde_json::from_str(r#"{"title":"x","notify":true,"visibility":"public"}"#).unwrap();
        assert!(new.notify);
        assert_eq!(new.visibility, IncidentVisibility::Public);
    }

    #[test]
    fn uptime_pct_edge_cases() {
        assert_eq!(uptime_pct_from_downtime(0, 1000), 100.0);
        assert_eq!(uptime_pct_from_downtime(1000, 1000), 0.0);
        assert_eq!(uptime_pct_from_downtime(5000, 1000), 0.0); // over-window clamps
        assert_eq!(uptime_pct_from_downtime(0, 0), 100.0); // no window
    }
}
