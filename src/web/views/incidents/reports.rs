//! Incident metrics over a window: counts, downtime, how fast incidents are
//! answered and closed, and the monitors behind them.

use askama::Template;
use askama_web::WebTemplate;
use axum::extract::{Query, State};
use chrono::{DateTime, NaiveDate, Utc};
use serde::Deserialize;
use uuid::Uuid;

use crate::app::AppState;
use crate::domain::{
    IncidentMetrics, IncidentState, IncidentTrendBucket, MetricBucket, MonitorIncidentCount,
    OpsIncident, OrgId, TrendStep,
};
use crate::request::{AuthedBrowser, CurrentOrg};
use crate::storage::IncidentOpsFilter;
use crate::templates::filters;
use crate::templates::format::HumanDur;
use crate::web::error::WebResult;
use crate::web::views::dashboard::{KpiDelta, Polarity, count_delta, downtime_delta};

use super::{incident_label, subject};

pub(super) const WINDOW_DAYS: &[u32] = &[7, 30, 90];
pub(super) const DEFAULT_WINDOW: u32 = 30;

#[derive(Debug, Default, Deserialize)]
pub struct ReportParams {
    pub window_days: Option<u32>,
}

pub struct WindowOption {
    pub days: u32,
    pub active: bool,
}

pub struct ReportKpi {
    pub label: &'static str,
    pub value: String,
    pub quiet: bool,
    pub href: Option<String>,
    pub delta: Option<KpiDelta>,
    pub longest: Option<Longest>,
    pub hint: String,
}

/// The slowest incident behind a median.
pub struct Longest {
    pub span: String,
    pub href: String,
}

pub struct ReportBucket {
    pub label: String,
    pub count: u64,
    /// Part of every incident in the window, 0 to 1.
    pub share: f64,
    pub href: String,
}

pub struct ReportMonitorRow {
    /// `None` once the monitor has been deleted.
    pub id: Option<String>,
    pub name: String,
    pub count: u64,
    pub incidents_href: String,
    pub downtime: String,
}

pub struct TrendBar {
    pub day: NaiveDate,
    pub label: String,
    pub count: u64,
    /// Height as a share of the tallest bar, 0 to 1.
    pub share: f64,
    pub peak: bool,
    /// Dated on the axis.
    pub tick: bool,
}

pub struct Trend {
    pub step: TrendStep,
    /// Too many digits for a small screen to fit a count over each bar.
    pub dense: bool,
    pub bars: Vec<TrendBar>,
}

pub struct LastIncident {
    pub href: String,
    pub label: String,
    pub started_at: DateTime<Utc>,
    pub open: bool,
    pub lasted: Option<String>,
}

#[derive(Template, WebTemplate)]
#[template(path = "incidents/reports.html")]
pub struct IncidentsReportPage {
    pub active_tab: &'static str,
    pub window_days: u32,
    pub windows: Vec<WindowOption>,
    /// Nothing opened and nothing was down.
    pub quiet: bool,
    pub last_incident: Option<LastIncident>,
    pub kpis: Vec<ReportKpi>,
    pub trend: Option<Trend>,
    pub by_severity: Vec<ReportBucket>,
    pub by_state: Vec<ReportBucket>,
    pub by_cause: Vec<ReportBucket>,
    pub closed_by: Option<String>,
    pub worst_monitors: Vec<ReportMonitorRow>,
}

impl IncidentsReportPage {
    pub(super) fn new(window: u32, m: IncidentMetrics, last: Option<OpsIncident>) -> Self {
        let list = |filter: &str| format!("/incidents?report={window}{filter}");
        let buckets = |key: &str, buckets: &[MetricBucket]| {
            buckets
                .iter()
                .map(|b| ReportBucket {
                    href: list(&format!("&{key}={}", b.key)),
                    label: b.key.clone(),
                    count: b.count,
                    share: b.count as f64 / m.total.max(1) as f64,
                })
                .collect()
        };
        Self {
            active_tab: "incidents",
            window_days: window,
            windows: WINDOW_DAYS
                .iter()
                .map(|d| WindowOption {
                    days: *d,
                    active: *d == window,
                })
                .collect(),
            quiet: is_quiet(&m),
            last_incident: last.map(last_incident),
            kpis: kpis(&m, list("")),
            trend: (m.total > 0).then(|| trend(m.trend_step, &m.trend)),
            by_severity: buckets("severity", &m.by_severity),
            by_state: buckets("state", &m.by_state),
            by_cause: buckets("cause", &m.by_cause),
            closed_by: closed_by(&m),
            worst_monitors: m
                .top_monitors_by_downtime
                .into_iter()
                .map(|t: MonitorIncidentCount| ReportMonitorRow {
                    id: t.target_id.map(|id| id.to_string()),
                    incidents_href: list(&format!("&monitor={}", t.target_ref)),
                    downtime: span(t.downtime_secs),
                    name: t.name,
                    count: t.count,
                })
                .collect(),
        }
    }

    fn still_open(&self) -> bool {
        self.last_incident.as_ref().is_some_and(|i| i.open)
    }
}

fn is_quiet(m: &IncidentMetrics) -> bool {
    m.total == 0 && m.top_monitors_by_downtime.is_empty()
}

fn span(secs: u64) -> String {
    HumanDur(i64::try_from(secs).unwrap_or(i64::MAX)).to_string()
}

fn rounded_span(secs: f64) -> String {
    span(secs.round().max(0.0) as u64)
}

/// How the closed incidents closed, or `None` when none did.
fn closed_by(m: &IncidentMetrics) -> Option<String> {
    let itself = if m.auto_resolved == 1 {
        "itself"
    } else {
        "themselves"
    };
    let parts: Vec<String> = [
        (m.auto_resolved, format!("closed {itself} on recovery")),
        (m.human_resolved, "resolved by hand".into()),
        (
            m.closed_with_monitor,
            "closed by deleting a monitor or group".into(),
        ),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, how)| format!("{n} {how}"))
    .collect();
    (!parts.is_empty()).then(|| parts.join(", "))
}

fn kpis(m: &IncidentMetrics, incidents_href: String) -> Vec<ReportKpi> {
    let time = |label, median: Option<f64>, longest: Option<(f64, Uuid)>, hint: String| {
        let value = median.map(rounded_span);
        let longest = longest
            .map(|(secs, id)| Longest {
                span: rounded_span(secs),
                href: format!("/incidents/{id}"),
            })
            .filter(|l| value.as_ref() != Some(&l.span));
        ReportKpi {
            label,
            quiet: value.is_none(),
            hint: if value.is_some() && longest.is_none() {
                format!("median{hint}")
            } else {
                hint
            },
            value: value.unwrap_or_else(|| "no data".into()),
            href: None,
            delta: None,
            longest,
        }
    };
    vec![
        ReportKpi {
            label: "Incidents",
            value: m.total.to_string(),
            quiet: m.total == 0,
            href: (m.total > 0).then_some(incidents_href),
            delta: m
                .previous
                .as_ref()
                .map(|p| count_delta(m.total, p.total, Polarity::LowerIsBetter)),
            longest: None,
            hint: "opened in this window".into(),
        },
        ReportKpi {
            label: "Downtime",
            value: span(m.downtime_secs),
            quiet: m.downtime_secs == 0,
            href: None,
            delta: m
                .previous
                .as_ref()
                .map(|p| downtime_delta(m.downtime_secs, p.downtime_secs)),
            longest: None,
            hint: "summed across monitors".into(),
        },
        time(
            "Time to acknowledge",
            m.mtta_median_secs,
            m.mtta_max_secs.zip(m.mtta_max_incident_id),
            if m.acknowledged > 0 {
                format!(" · {} of {} acknowledged", m.acknowledged, m.total)
            } else {
                "no acknowledgement to time".into()
            },
        ),
        time(
            "Time to resolve",
            m.mttr_median_secs,
            m.mttr_max_secs.zip(m.mttr_max_incident_id),
            if m.mttr_median_secs.is_some() {
                String::new()
            } else {
                "no resolution to time".into()
            },
        ),
    ]
}

fn trend(step: TrendStep, buckets: &[IncidentTrendBucket]) -> Trend {
    let most = buckets.iter().map(|b| b.count).max().unwrap_or(0).max(1);
    let peak = buckets.iter().position(|b| b.count == most);
    let last = buckets.len().saturating_sub(1);
    let every = (buckets.len() / 3).max(1);
    let digits = most.to_string().len();
    Trend {
        step,
        dense: buckets.len() * digits > 28,
        bars: buckets
            .iter()
            .enumerate()
            .map(|(i, b)| TrendBar {
                day: b.start,
                label: b.start.format("%b %-d").to_string(),
                count: b.count,
                share: b.count as f64 / most as f64,
                peak: peak == Some(i),
                tick: i == last || (i % every == 0 && last - i >= every),
            })
            .collect(),
    }
}

fn last_incident(i: OpsIncident) -> LastIncident {
    LastIncident {
        href: format!("/incidents/{}", i.id),
        open: i.state.is_open(),
        lasted: i
            .ended_at
            .map(|ended| HumanDur((ended - i.started_at).num_seconds()).to_string()),
        started_at: i.started_at,
        label: incident_label(i.title.clone(), subject(&i)),
    }
}

/// The latest incident still open, else the latest of all.
async fn latest(state: &AppState, org: OrgId) -> WebResult<Option<OpsIncident>> {
    for only in [
        Some(IncidentState::Triggered),
        Some(IncidentState::Acknowledged),
        None,
    ] {
        let filter = IncidentOpsFilter {
            state: only,
            own_outages: true,
            limit: Some(1),
            ..Default::default()
        };
        let found = state.incident_ops_store.list(org, filter).await?;
        if let Some(incident) = found.into_iter().next() {
            return Ok(Some(incident));
        }
    }
    Ok(None)
}

pub async fn reports(
    _auth: AuthedBrowser,
    CurrentOrg(org): CurrentOrg,
    State(state): State<AppState>,
    Query(params): Query<ReportParams>,
) -> WebResult<IncidentsReportPage> {
    let window = params
        .window_days
        .filter(|d| WINDOW_DAYS.contains(d))
        .unwrap_or(DEFAULT_WINDOW);
    // 30s cache: a report view tolerates slight staleness and the aggregate
    // scans need not re-run on every load / window flip. A quiet one is read
    // afresh, or it would deny an outage that just began.
    let cached = state
        .incident_metrics_cache
        .get(&(org, window))
        .filter(|m| !is_quiet(m));
    let m = match cached {
        Some(m) => m,
        None => {
            let m = state.incident_ops_store.metrics(org, window).await?;
            state
                .incident_metrics_cache
                .insert((org, window), m.clone());
            m
        }
    };
    let last = if is_quiet(&m) {
        latest(&state, org).await?
    } else {
        None
    };
    Ok(IncidentsReportPage::new(window, m, last))
}
