//! The rendered view model: what the templates read, built from the
//! aggregator's public snapshot.

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use uuid::Uuid;

use crate::domain::elapsed_at;
use crate::domain::{
    DayState, Downtime, OverallState, PublicComponent, PublicComponentGroup, PublicComponentStatus,
    PublicGroupSummary, PublicIncident, PublicIncidentUpdate, PublicMaintenance, PublicStatusPage,
};
use crate::i18n::Tr;
use crate::pagination::HistoryCursor;
use crate::public_status::overall_status::{day_tone, overall_label_id};
use crate::public_status::urls::PagePaths;
use crate::public_status::{HistoryMarker, MarkerKind};

use super::incident_display::{impact_classes, phase_classes, preview};
use super::past::{HistoryTab, PastEvents, TabLink, build_past, mixed_within_caps, tab_links};

pub(super) const HISTORY_LEN: usize = 90;

pub struct StatusView {
    pub site_name: String,
    pub site_title: String,
    pub overall_label: String,
    pub overall_class: &'static str,
    pub overall_icon: &'static str,
    pub overall_aria: String,
    pub generated_at: DateTime<Utc>,
    pub groups: Vec<GroupView>,
    pub active_heading: String,
    pub active_incidents: Vec<IncidentSummary>,
    pub past: PastEvents,
    pub history_tabs: Vec<TabLink>,
    /// The archive, on the tab the reader picked.
    pub archive_url: String,
    /// The refresh poll's URL, which keeps the tab the reader picked.
    pub poll_url: String,
    pub active_maintenance: Vec<MaintenanceView>,
    pub upcoming_maintenance: Vec<MaintenanceView>,
    pub has_active_incident: bool,
    pub has_maintenance: bool,
    pub has_components: bool,
    /// Inlined at `#day-strip-data`; consumed by day_popover.js.
    pub day_strip_json: String,
}

pub struct GroupView {
    pub heading: String,
    pub components: Vec<ComponentView>,
    /// A monitor group's section: its combined state as (label, class).
    pub status: Option<(String, &'static str)>,
    /// The group as one row, which stands in for the heading and folds the
    /// member rows inside it.
    pub card: Option<ComponentView>,
}

pub struct ComponentView {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub status_label: String,
    pub status_class: &'static str,
    pub status_icon: &'static str,
    pub history: Vec<DayCell>,
    pub history_label: String,
    /// `"99.97%"`, or `"—"` until the component has been probed.
    pub uptime_label: String,
    pub history_summary: String,
    pub detail_url: Option<String>,
    pub detail_label: String,
    /// Beside the name of a group's card: how many components it stands for.
    pub note: Option<String>,
}

pub struct DayCell {
    pub class: &'static str,
    pub aria_label: String,
    /// Index into the day_strip_json blob for this component.
    pub day_index: usize,
}

#[derive(serde::Serialize)]
pub(super) struct DayStripComponent {
    name: String,
    days: Vec<DayPopoverEntry>,
}

#[derive(serde::Serialize)]
pub(super) struct DayPopoverEntry {
    date: String,
    /// Time in each state that day, worst first; empty on a day without any.
    spans: Vec<DaySpan>,
    related: Vec<DayRelated>,
}

#[derive(serde::Serialize)]
pub(super) struct DaySpan {
    state: String,
    state_class: &'static str,
    duration: String,
}

#[derive(serde::Serialize)]
pub(super) struct DayRelated {
    pub(super) title: String,
    pub(super) url: String,
}

/// Common header fields shared by the recent-incidents list and the detail page.
pub struct IncidentHeader {
    pub id: String,
    /// Empty with no component, or when the title already names it.
    pub component_name: String,
    pub title: String,
    pub impact_label: String,
    pub impact_class: &'static str,
    pub phase_label: String,
    pub phase_class: &'static str,
    pub started_at: DateTime<Utc>,
    pub ongoing: bool,
    /// Back up and waiting out its recovery period: its phase reads
    /// Monitoring, so it carries no red Ongoing badge.
    pub recovering: bool,
    /// Elapsed at page-build `now`, for closed and ongoing incidents alike.
    pub duration: String,
    /// `2h ago`, while the incident is still open.
    pub elapsed: Option<String>,
}

pub struct IncidentSummary {
    pub header: IncidentHeader,
    pub description: Option<String>,
    pub latest_message: Option<String>,
    pub permalink: String,
}

pub struct IncidentDetailView {
    pub header: IncidentHeader,
    pub description: Option<String>,
    pub ended_at: Option<DateTime<Utc>>,
    pub updates: Vec<IncidentUpdateView>,
    pub postmortem: Option<crate::domain::PublicPostmortem>,
}

pub struct IncidentUpdateView {
    pub posted_at: DateTime<Utc>,
    pub phase_label: String,
    pub phase_class: &'static str,
    pub message: String,
}

pub struct MaintenanceView {
    pub id: String,
    pub title: String,
    pub description: Option<String>,
    pub starts_at: DateTime<Utc>,
    pub ends_at: DateTime<Utc>,
    pub affects: String,
    /// `(in 2h)` for upcoming windows; `None` once started.
    pub starts_in: Option<String>,
    /// The newest update posted to the window.
    pub latest_update: Option<LatestUpdate>,
}

pub struct LatestUpdate {
    pub posted_at: DateTime<Utc>,
    pub message: String,
}
/// The archive on `tab`, from `cursor` on.
pub(super) fn archive_path(paths: &PagePaths, tab: HistoryTab, cursor: Option<&str>) -> String {
    let query: Vec<String> = tab
        .query()
        .map(|show| format!("show={show}"))
        .into_iter()
        .chain(cursor.map(|c| format!("cursor={c}")))
        .collect();
    let archive = paths.archive();
    if query.is_empty() {
        archive
    } else {
        format!("{archive}?{}", query.join("&"))
    }
}

/// Which history tab the reader picked, and where the page is served, which
/// the tab links point back to.
#[derive(Debug, Clone, Copy)]
pub struct HistoryRequest<'a> {
    pub tab: HistoryTab,
    pub paths: &'a PagePaths,
}

pub(super) fn build_view(
    page: &PublicStatusPage,
    history_markers: &[HistoryMarker],
    silenced: &std::collections::HashSet<Uuid>,
    history: HistoryRequest<'_>,
    tr: Tr,
) -> StatusView {
    let paths = history.paths;
    let now = page.generated_at;
    let days = page
        .groups
        .iter()
        .flat_map(rows)
        .map(|row| row.history.len())
        .max()
        .unwrap_or(0);
    let text = DayText::new(tr, now, days);

    let groups = page
        .groups
        .iter()
        .map(|g| build_group(g, silenced, &text))
        .collect::<Vec<_>>();
    let has_components = groups
        .iter()
        .any(|g| g.card.is_some() || !g.components.is_empty());

    let day_strip_json = build_day_strip_json(page, history_markers, paths, now, &text);

    let active = page
        .active_incidents
        .iter()
        .map(|i| build_incident_summary(i, paths, now, tr))
        .collect::<Vec<_>>();
    let tab = history.tab;
    let (incidents, windows) = match tab {
        HistoryTab::All => mixed_within_caps(
            &page.recent_incidents,
            page.recent_incidents_has_more,
            &page.recent_maintenance,
            page.recent_maintenance_has_more,
        ),
        _ => (&page.recent_incidents[..], &page.recent_maintenance[..]),
    };
    let past = build_past(incidents, windows, tab, paths, now, tr);
    let show = tab.query().map(|q| format!("show={q}"));

    let active_m = page
        .active_maintenance
        .iter()
        .map(|m| build_maintenance(m, now, tr))
        .collect::<Vec<_>>();
    let upcoming_m = page
        .upcoming_maintenance
        .iter()
        .map(|m| build_maintenance(m, now, tr))
        .collect::<Vec<_>>();

    let (overall_class, overall_icon, overall_aria_id) = overall_classes(page.overall.state);
    let site_title = crate::public_status::status_title(&page.site_name, tr);

    StatusView {
        site_name: page.site_name.clone(),
        site_title,
        overall_label: tr.t(overall_label_id(page.overall.state)),
        overall_class,
        overall_icon,
        overall_aria: tr.t(overall_aria_id),
        generated_at: now,
        groups,
        has_active_incident: !active.is_empty(),
        active_heading: tr.t_args("active-incidents-heading", [("count", active.len().into())]),
        active_incidents: active,
        past,
        history_tabs: tab_links(paths.home(), "#history", tab, tr),
        archive_url: archive_path(paths, tab, None),
        poll_url: match &show {
            Some(show) => format!("?fragment=1&{show}"),
            None => "?fragment=1".to_owned(),
        },
        has_maintenance: !active_m.is_empty() || !upcoming_m.is_empty(),
        active_maintenance: active_m,
        upcoming_maintenance: upcoming_m,
        has_components,
        day_strip_json,
    }
}

/// Day-strip words every component shares, resolved once per render: the
/// strip has a cell per component per day, on a page polled every 30 s.
pub(super) struct DayText {
    tr: Tr,
    /// By [`state_slot`].
    states: [String; DAY_STATES.len()],
    /// By days ago.
    ago: Vec<String>,
    /// By days ago.
    dates: Vec<String>,
}

impl DayText {
    pub(super) fn new(tr: Tr, now: DateTime<Utc>, days: usize) -> Self {
        let today = start_of_day(now);
        Self {
            tr,
            states: DAY_STATES.map(|s| tr.t(day_classes(s).1)),
            ago: (0..days)
                .map(|d| tr.t_args("day-ago", [("days", d.into())]))
                .collect(),
            dates: (0..days)
                .map(|d| tr.day(today - ChronoDuration::days(d as i64)))
                .collect(),
        }
    }

    fn state(&self, s: DayState) -> &str {
        &self.states[state_slot(s)]
    }

    /// Each state the day spent time in, worst first. A day an incident
    /// touched for no measurable time still names the state it reached, and
    /// so does a day nothing was checked.
    fn spans(&self, state: DayState, d: Downtime) -> Vec<DaySpan> {
        let span = |s: DayState, duration: String| DaySpan {
            state: self.state(s).to_owned(),
            state_class: day_classes(s).2,
            duration,
        };
        let spans: Vec<DaySpan> = [
            (DayState::MajorOutage, d.major_secs),
            (DayState::PartialOutage, d.partial_secs),
            (DayState::Degraded, d.degraded_secs),
        ]
        .into_iter()
        .filter(|(_, secs)| *secs > 0)
        .map(|(s, secs)| span(s, self.tr.duration(secs)))
        .collect();
        match state {
            DayState::MajorOutage
            | DayState::PartialOutage
            | DayState::Degraded
            | DayState::NoData
                if spans.is_empty() =>
            {
                vec![span(state, String::new())]
            }
            _ => spans,
        }
    }

    fn ago(&self, days_ago: usize) -> &str {
        self.ago.get(days_ago).map_or("", String::as_str)
    }

    fn date(&self, days_ago: usize) -> &str {
        self.dates.get(days_ago).map_or("", String::as_str)
    }
}

const DAY_STATES: [DayState; 6] = [
    DayState::Operational,
    DayState::Degraded,
    DayState::PartialOutage,
    DayState::MajorOutage,
    DayState::Maintenance,
    DayState::NoData,
];

/// Exhaustive, so a new state cannot go unlabelled.
pub(super) fn state_slot(s: DayState) -> usize {
    match s {
        DayState::Operational => 0,
        DayState::Degraded => 1,
        DayState::PartialOutage => 2,
        DayState::MajorOutage => 3,
        DayState::Maintenance => 4,
        DayState::NoData => 5,
    }
}

fn start_of_day(now: DateTime<Utc>) -> DateTime<Utc> {
    now.date_naive()
        .and_hms_opt(0, 0, 0)
        .map(|nd| DateTime::<Utc>::from_naive_utc_and_offset(nd, Utc))
        .unwrap_or(now)
}

pub(super) fn build_group(
    g: &PublicComponentGroup,
    silenced: &std::collections::HashSet<Uuid>,
    text: &DayText,
) -> GroupView {
    GroupView {
        heading: g.name.clone().unwrap_or_else(|| text.tr.t("group-other")),
        status: g.status.map(|state| {
            let as_component = match state {
                OverallState::Operational => PublicComponentStatus::Operational,
                OverallState::Maintenance => PublicComponentStatus::Maintenance,
                OverallState::Recovering | OverallState::MinorDisruption => {
                    PublicComponentStatus::Degraded
                }
                OverallState::PartialOutage => PublicComponentStatus::PartialOutage,
                OverallState::MajorOutage => PublicComponentStatus::MajorOutage,
            };
            let (_, class, _) = component_classes(as_component);
            (text.tr.t(overall_label_id(state)), class)
        }),
        components: g
            .components
            .iter()
            .map(|c| build_component(c, silenced, text))
            .collect(),
        card: g
            .summary
            .as_ref()
            .map(|card| build_card(g, card, silenced, text)),
    }
}

/// What one row of the components list is drawn from: a component, or a
/// group standing for its members.
#[derive(Clone, Copy)]
pub(super) struct Row<'a> {
    id: Uuid,
    name: &'a str,
    status: PublicComponentStatus,
    history: &'a [DayState],
    downtime: &'a [Downtime],
    checked: &'a [bool],
    uptime_pct: Option<f64>,
    /// The components whose incidents and planned work it links to.
    members: &'a [Uuid],
}

impl<'a> Row<'a> {
    fn of(c: &'a PublicComponent) -> Self {
        Self {
            id: c.id,
            name: &c.name,
            status: c.current_status,
            history: &c.history,
            downtime: &c.downtime,
            checked: &c.checked,
            uptime_pct: c.uptime_pct,
            members: std::slice::from_ref(&c.id),
        }
    }

    fn card(group: &'a PublicComponentGroup, card: &'a PublicGroupSummary) -> Self {
        Self {
            id: card.id,
            name: group.name.as_deref().unwrap_or_default(),
            status: card.current_status,
            history: &card.history,
            downtime: &card.downtime,
            checked: &card.checked,
            uptime_pct: card.uptime_pct,
            members: &card.members,
        }
    }

    fn downtime_at(&self, idx: usize) -> Downtime {
        self.downtime.get(idx).copied().unwrap_or_default()
    }
}

/// Every row a group puts on the page: its card, then its components.
fn rows(group: &PublicComponentGroup) -> impl Iterator<Item = Row<'_>> {
    let card = group.summary.as_ref().map(|card| Row::card(group, card));
    card.into_iter().chain(group.components.iter().map(Row::of))
}

pub(super) fn build_component(
    c: &PublicComponent,
    silenced: &std::collections::HashSet<Uuid>,
    text: &DayText,
) -> ComponentView {
    ComponentView {
        description: c.description.clone().filter(|s| !s.is_empty()),
        detail_url: c.detail_url.clone(),
        ..build_row(Row::of(c), silenced, text)
    }
}

fn build_card(
    group: &PublicComponentGroup,
    card: &PublicGroupSummary,
    silenced: &std::collections::HashSet<Uuid>,
    text: &DayText,
) -> ComponentView {
    ComponentView {
        note: Some(
            text.tr
                .t_args("card-components", [("count", card.members.len().into())]),
        ),
        ..build_row(Row::card(group, card), silenced, text)
    }
}

fn build_row(
    row: Row<'_>,
    silenced: &std::collections::HashSet<Uuid>,
    text: &DayText,
) -> ComponentView {
    let tr = text.tr;
    // No live probe overrides the rolled-up status with a grey "no data" badge,
    // consistent with the history strip's NoData days.
    let silent = !row.members.is_empty() && row.members.iter().all(|id| silenced.contains(id));
    let (status_id, status_class, status_icon) = if silent {
        component_classes(PublicComponentStatus::NoData)
    } else {
        component_classes(row.status)
    };
    let uptime_label = row
        .uptime_pct
        .map_or_else(|| tr.t("uptime-none"), |pct| tr.percent(pct));
    ComponentView {
        id: row.id.to_string(),
        name: row.name.to_owned(),
        description: None,
        status_label: tr.t(status_id),
        status_class,
        status_icon,
        history: build_history(row, text),
        history_label: tr.t_args("day-strip-label", [("name", row.name.into())]),
        uptime_label,
        history_summary: history_summary(row.history, row.checked, tr),
        detail_url: None,
        detail_label: tr.t_args("component-uptime-history-sr", [("name", row.name.into())]),
        note: None,
    }
}

/// One cell per day, coloured by how long the row was down rather than only
/// the worst state it touched; the label says both.
fn build_history(row: Row<'_>, text: &DayText) -> Vec<DayCell> {
    let states = row.history;
    let total = states.len().max(1);
    states
        .iter()
        .enumerate()
        .map(|(idx, s)| {
            let days_ago = total - 1 - idx;
            let downtime = row.downtime_at(idx);
            let spans = text.spans(*s, downtime);
            let said = if spans.is_empty() {
                text.state(*s).to_owned()
            } else {
                let said: Vec<String> = spans
                    .iter()
                    .map(|span| {
                        format!("{} {}", span.state, span.duration)
                            .trim_end()
                            .to_owned()
                    })
                    .collect();
                text.tr
                    .list(&said.iter().map(String::as_str).collect::<Vec<_>>())
            };
            DayCell {
                class: day_classes(day_tone(*s, downtime)).0,
                day_index: idx,
                aria_label: format!("{} ({}) — {said}", row.name, text.ago(days_ago)),
            }
        })
        .collect()
}

/// Build the inline popover blob. UTC day boundary matches the
/// aggregator's `toStartOfDay`, so cell colour and popover state align.
pub(super) fn build_day_strip_json(
    page: &PublicStatusPage,
    history_markers: &[HistoryMarker],
    paths: &PagePaths,
    now: DateTime<Utc>,
    text: &DayText,
) -> String {
    let today_start = start_of_day(now);
    // Bucket markers once so the day loop scans only the component's own
    // incidents instead of every org-wide marker × every day.
    let mut by_comp: std::collections::HashMap<Uuid, Vec<&HistoryMarker>> =
        std::collections::HashMap::new();
    for m in history_markers {
        by_comp.entry(m.component_id).or_default().push(m);
    }
    let mut blob: std::collections::BTreeMap<String, DayStripComponent> =
        std::collections::BTreeMap::new();
    for row in page.groups.iter().flat_map(rows) {
        let total = row.history.len().max(1);
        let markers: Vec<&HistoryMarker> = row
            .members
            .iter()
            .filter_map(|id| by_comp.get(id))
            .flatten()
            .copied()
            .collect();
        let days = (0..row.history.len())
            .map(|idx| {
                let days_ago = total - 1 - idx;
                let day_start = today_start - ChronoDuration::days(days_ago as i64);
                let day_end = day_start + ChronoDuration::days(1);
                DayPopoverEntry {
                    date: text.date(days_ago).to_owned(),
                    spans: text.spans(row.history[idx], row.downtime_at(idx)),
                    related: day_related(&markers, paths, day_start, day_end, now),
                }
            })
            .collect();
        blob.insert(
            row.id.to_string(),
            DayStripComponent {
                name: row.name.to_owned(),
                days,
            },
        );
    }
    // Escape every `<`, `>`, `&` to JSON `\uXXXX` so a malicious incident
    // title can't terminate the inline <script> with `</script>`, slip into
    // a comment via `<!--`, or close the JSON early via `&`/CDATA tricks.
    // Browsers parse `<` etc. back to the original char on JSON.parse.
    serde_json::to_string(&blob)
        .unwrap_or_else(|_| "{}".to_string())
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
}

/// Links to the incidents and maintenance windows overlapping
/// `[day_start, day_end)`, one per incident or window. Caller pre-filters to
/// one component's markers.
/// Open-ended incidents clamp to `now`. A window has no page of its own, so it
/// links to its row in the archive, on the archive page that starts with it:
/// the archive reads rows below its cursor, and the id just above the
/// window's puts the window first.
pub(super) fn day_related(
    markers: &[&HistoryMarker],
    paths: &PagePaths,
    day_start: DateTime<Utc>,
    day_end: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Vec<DayRelated> {
    let mut linked = std::collections::HashSet::new();
    markers
        .iter()
        .filter(|m| m.started_at < day_end && m.ended_at.unwrap_or(now) > day_start)
        .filter(|m| linked.insert(m.id))
        .map(|m| DayRelated {
            title: m.title.clone(),
            url: match m.kind {
                MarkerKind::Incident => paths.incident(m.id),
                MarkerKind::Maintenance { starts_at } => {
                    let from = HistoryCursor {
                        started_at: starts_at,
                        id: Uuid::from_u128(m.id.as_u128().saturating_add(1)),
                    };
                    format!(
                        "{}#past-{}",
                        archive_path(paths, HistoryTab::Maintenance, Some(&from.encode())),
                        m.id
                    )
                }
            },
        })
        .collect()
}

/// Day tally under the strip: how many days had checks, and how many of those
/// were painted. The uptime figure beside it is time-based and comes from the
/// aggregator, not from these counts.
/// `checked` says whether a check ran each day: a maintenance day counts as a
/// day with data only then, since a window says nothing about health.
pub(super) fn history_summary(states: &[DayState], checked: &[bool], tr: Tr) -> String {
    let mut with_data = 0usize;
    let mut bad = 0usize;
    let mut degraded = 0usize;
    for (i, s) in states.iter().enumerate() {
        match s {
            DayState::NoData => {}
            DayState::Maintenance if checked.get(i) == Some(&true) => with_data += 1,
            DayState::Maintenance => {}
            DayState::MajorOutage | DayState::PartialOutage => {
                with_data += 1;
                bad += 1;
            }
            DayState::Degraded => {
                with_data += 1;
                degraded += 1;
            }
            DayState::Operational => with_data += 1,
        }
    }
    if with_data == 0 {
        tr.t_args("history-summary-no-data", [("days", HISTORY_LEN.into())])
    } else if bad == 0 && degraded == 0 {
        tr.t_args("history-summary-clean", [("days", with_data.into())])
    } else if bad == 0 {
        tr.t_args(
            "history-summary-degraded",
            [("days", with_data.into()), ("degraded", degraded.into())],
        )
    } else {
        tr.t_args(
            "history-summary-outages",
            [
                ("days", with_data.into()),
                ("outages", bad.into()),
                ("degraded", degraded.into()),
            ],
        )
    }
}

/// `name` stands in `text` as words of its own: "Web" is not in "Webhooks".
fn names_whole(text: &str, name: &str) -> bool {
    text.match_indices(name).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + name.len()..].chars().next();
        !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
    })
}

pub(super) fn build_incident_header(
    i: &PublicIncident,
    now: DateTime<Utc>,
    tr: Tr,
) -> IncidentHeader {
    let duration_secs = elapsed_at(i.started_at, i.ended_at, now).num_seconds();
    let (impact_id, impact_class) = impact_classes(i.impact);
    let (phase_id, phase_class) = phase_classes(i.status_phase);
    IncidentHeader {
        id: i.id.to_string(),
        component_name: if names_whole(&i.title, &i.component_name) {
            String::new()
        } else {
            i.component_name.clone()
        },
        title: i.title.clone(),
        impact_label: tr.t(impact_id),
        impact_class,
        phase_label: tr.t(phase_id),
        phase_class,
        started_at: i.started_at,
        ongoing: i.ended_at.is_none(),
        recovering: i.recovering,
        duration: tr.duration(duration_secs),
        elapsed: i.ended_at.is_none().then(|| tr.ago(duration_secs)),
    }
}

pub(super) fn build_incident_summary(
    i: &PublicIncident,
    paths: &PagePaths,
    now: DateTime<Utc>,
    tr: Tr,
) -> IncidentSummary {
    let header = build_incident_header(i, now, tr);
    let latest = i.updates.last();
    let latest_message = latest.and_then(|u: &PublicIncidentUpdate| preview(&u.message));
    let description = i
        .description_beside(latest.map(std::slice::from_ref).unwrap_or_default())
        .and_then(preview);
    IncidentSummary {
        permalink: paths.incident(&header.id),
        header,
        description,
        latest_message,
    }
}

impl IncidentDetailView {
    pub(super) fn from_incident(i: &PublicIncident, now: DateTime<Utc>, tr: Tr) -> Self {
        let header = build_incident_header(i, now, tr);
        let updates = i
            .updates
            .iter()
            .map(|u| {
                let (id, class) = phase_classes(u.phase);
                IncidentUpdateView {
                    posted_at: u.posted_at,
                    phase_label: tr.t(id),
                    phase_class: class,
                    message: u.message.clone(),
                }
            })
            .collect();
        Self {
            header,
            description: i.description_beside(&i.updates).map(str::to_owned),
            ended_at: i.ended_at,
            updates,
            postmortem: i.postmortem.clone(),
        }
    }
}

pub(super) fn build_maintenance(
    m: &PublicMaintenance,
    now: DateTime<Utc>,
    tr: Tr,
) -> MaintenanceView {
    let starts_in = (m.starts_at > now).then(|| {
        tr.t_args(
            "starts-in",
            [(
                "duration",
                tr.duration((m.starts_at - now).num_seconds()).into(),
            )],
        )
    });
    MaintenanceView {
        id: m.id.to_string(),
        title: m.title.clone(),
        description: m.description.clone().filter(|s| !s.is_empty()),
        starts_at: m.starts_at,
        ends_at: m.ends_at,
        affects: tr.list(
            &m.affected_component_names
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
        ),
        starts_in,
        latest_update: m.updates.last().map(|u| LatestUpdate {
            posted_at: u.posted_at,
            message: u.message.clone(),
        }),
    }
}

// --- Classifiers ---------------------------------------------------------

// Iconography follows the design system: solid filled circle (U+25CF) for
// go/no-go states (operational, major outage), gear (U+2699) for maintenance,
// clockwise arrow (U+21BB) for recovering, warning sign (U+26A0) for
// degraded / partial outage. No emoji — every glyph here is a non-emoji
// Unicode symbol that inherits text colour via currentColor.
/// (class, icon, screen-reader message id).
pub(super) fn overall_classes(s: OverallState) -> (&'static str, &'static str, &'static str) {
    match s {
        OverallState::Operational => ("public-overall--op", "\u{25CF}", "overall-aria-operational"),
        OverallState::Maintenance => (
            "public-overall--mnt",
            "\u{2699}\u{FE0E}",
            "overall-aria-maintenance",
        ),
        OverallState::Recovering => ("public-overall--rec", "\u{21BB}", "overall-aria-recovering"),
        OverallState::MinorDisruption => (
            "public-overall--minor",
            "\u{26A0}\u{FE0E}",
            "overall-aria-minor",
        ),
        OverallState::PartialOutage => (
            "public-overall--part",
            "\u{26A0}\u{FE0E}",
            "overall-aria-partial",
        ),
        OverallState::MajorOutage => ("public-overall--maj", "\u{25CF}", "overall-aria-major"),
    }
}

/// (label message id, class, icon).
pub(super) fn component_classes(
    s: PublicComponentStatus,
) -> (&'static str, &'static str, &'static str) {
    match s {
        PublicComponentStatus::Operational => ("state-operational", "public-cmp--op", "\u{25CF}"),
        PublicComponentStatus::Degraded => {
            ("state-degraded", "public-cmp--deg", "\u{26A0}\u{FE0E}")
        }
        PublicComponentStatus::PartialOutage => (
            "state-partial-outage",
            "public-cmp--part",
            "\u{26A0}\u{FE0E}",
        ),
        PublicComponentStatus::MajorOutage => ("state-major-outage", "public-cmp--maj", "\u{25CF}"),
        PublicComponentStatus::Maintenance => {
            ("state-maintenance", "public-cmp--mnt", "\u{2699}\u{FE0E}")
        }
        // Hollow, like the day strip's silent cells.
        PublicComponentStatus::NoData => ("state-no-data", "public-cmp--none", "\u{25CB}"),
    }
}

/// (bar fill class, label message id, popover badge tint class).
pub(super) fn day_classes(s: DayState) -> (&'static str, &'static str, &'static str) {
    match s {
        DayState::Operational => ("day-cell--op", "state-operational", "day-pop-status--op"),
        DayState::Degraded => ("day-cell--deg", "state-degraded", "day-pop-status--deg"),
        DayState::PartialOutage => (
            "day-cell--part",
            "state-partial-outage",
            "day-pop-status--part",
        ),
        DayState::MajorOutage => ("day-cell--maj", "state-major-outage", "day-pop-status--maj"),
        DayState::Maintenance => ("day-cell--mnt", "state-maintenance", "day-pop-status--mnt"),
        DayState::NoData => ("day-cell--none", "state-no-data", "day-pop-status--none"),
    }
}
