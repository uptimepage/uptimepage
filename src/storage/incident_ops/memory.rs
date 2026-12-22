//! Single-tenant in-memory [`IncidentOpsStore`] double for tests: matches on id
//! alone and keeps the same state machine as the Postgres store.

use std::collections::HashMap;

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, Utc};
use parking_lot::Mutex;
use serde_json::Value;
use uuid::Uuid;

use crate::domain::{
    CauseTally, ExternalId, IncidentAcknowledgement, IncidentCause, IncidentEvent,
    IncidentEventKind, IncidentGroupLink, IncidentGroupRef, IncidentMetrics, IncidentNotification,
    IncidentOrigin, IncidentSeverity, IncidentState, IncidentTransition, IncidentTrendBucket,
    IncidentVisibility, MetricBucket, MonitorIncidentCount, NewIncidentNotification,
    NewManualIncident, NotificationOutcome, NotificationStatus, OpsIncident, OrgId,
    PreviousIncidentWindow, StatusPageId, TrendStep, UserId, next_state,
};
use crate::error::Result;
use crate::storage::incidents::IncidentSpan;

use super::{
    Acknowledged, Actor, Attach, BelowRule, ClaimedEscalation, ClosingNotice, DueClosingNotices,
    DueIncident, EmergencyAck, FanOut, FanOutKind, GroupChange, INCIDENT_DETAIL_ROW_CAP,
    IncidentOpsFilter, IncidentOpsStore, IncidentSort, IncidentStateCounts, LifecycleOutcome,
    MonitorDowntime, OwedPage, PendingNotification, QUEUED_TAKEOVER_SECS, notify_needs_monitor,
    pages_with_monitor, report_windows, status_page_required,
};

#[derive(Default)]
pub struct InMemoryIncidentOpsStore {
    inner: Mutex<MemState>,
    /// Names a declared incident's monitor, as the Postgres trigger does.
    targets: Option<std::sync::Arc<dyn crate::storage::TargetStore>>,
}

#[derive(Default)]
struct MemState {
    incidents: Vec<OpsIncident>,
    events: Vec<IncidentEvent>,
    /// Each with the episode it was made in.
    acknowledgements: Vec<(i64, IncidentAcknowledgement, Option<ExternalId>)>,
    notifications: Vec<(OrgId, IncidentNotification)>,
    renotify_counts: std::collections::HashMap<Uuid, u32>,
    status_pages: std::collections::HashMap<Uuid, Vec<Uuid>>,
    /// Owed closing notices by incident, as `incidents.closing_notice_at`.
    closing_notices: HashMap<Uuid, DateTime<Utc>>,
    /// Owed first pages by incident, as `incidents.page_owed_at`.
    owed_pages: HashMap<Uuid, DateTime<Utc>>,
    /// Members a group page's row names, by row, as
    /// `incident_notifications.member_incident_ids`.
    covered: HashMap<Uuid, Vec<Uuid>>,
    /// Incidents that reached `down`, as `incidents.status_at_start = 'down'`.
    reached_down: std::collections::HashSet<Uuid>,
}

fn open_member_ids(state: &MemState, group_incident: Uuid) -> Vec<Uuid> {
    state
        .incidents
        .iter()
        .filter(|i| i.group.group_incident_id == Some(group_incident) && i.ended_at.is_none())
        .map(|i| i.id)
        .collect()
}

/// Whether a new episode of `incident` owes its first page: it may page.
fn may_page(incident: &OpsIncident) -> bool {
    incident.may_page()
}

/// Episode number off the timeline, matching the Postgres store.
fn reopen_count(state: &MemState, incident_id: Uuid) -> i64 {
    reopens_before(state, incident_id, Utc::now())
}

/// The same count as it stood at `at`.
fn reopens_before(state: &MemState, incident_id: Uuid, at: DateTime<Utc>) -> i64 {
    state
        .events
        .iter()
        .filter(|e| e.incident_id == incident_id && e.kind.starts_episode() && e.occurred_at <= at)
        .count() as i64
}

/// Append a paging-log row, stamped as the Postgres defaults would.
fn push_notification(state: &mut MemState, n: NewIncidentNotification) -> Uuid {
    let id = Uuid::now_v7();
    state.notifications.push((
        n.org,
        IncidentNotification {
            id,
            incident_id: n.incident_id,
            escalation_level: n.escalation_level,
            target_user_id: n.target_user_id,
            channel_id: n.channel_id,
            transport: n.transport,
            reason: n.reason,
            status: n.status,
            attempt: n.attempt,
            error: n.error,
            episode: n.episode,
            created_at: Utc::now(),
            sent_at: n.sent_at,
            next_attempt_at: None,
            provider_receipt: None,
            acked_at: None,
        },
    ));
    id
}

/// Add `actor` to the people who acknowledged `episode`; false when they
/// already are. Mirrors the Postgres unique indexes.
fn record_acknowledgement(state: &mut MemState, id: Uuid, actor: Actor, episode: i64) -> bool {
    let sender = super::unnamed_sender(actor);
    let same = |a: &IncidentAcknowledgement, s: &Option<ExternalId>| match actor.user_id() {
        Some(u) => a.actor_id == Some(u),
        None => a.anonymous && a.actor_type == actor.actor_type() && *s == sender,
    };
    if state
        .acknowledgements
        .iter()
        .any(|(e, a, s)| *e == episode && a.incident_id == id && same(a, s))
    {
        return false;
    }
    state.acknowledgements.push((
        episode,
        IncidentAcknowledgement {
            incident_id: id,
            actor_type: actor.actor_type(),
            actor_id: actor.user_id(),
            anonymous: actor.user_id().is_none(),
            at: Utc::now(),
        },
        sender,
    ));
    true
}

impl InMemoryIncidentOpsStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_targets(targets: std::sync::Arc<dyn crate::storage::TargetStore>) -> Self {
        Self {
            targets: Some(targets),
            ..Self::default()
        }
    }

    /// An open incident that may page is seeded owing its first page, as one
    /// the writer has just opened.
    pub fn seed(&self, incident: OpsIncident) {
        let mut g = self.inner.lock();
        if incident.ended_at.is_none() && may_page(&incident) {
            g.owed_pages.insert(incident.id, incident.started_at);
        }
        g.incidents.push(incident);
    }

    /// Test helper: the incident as stored.
    #[cfg(test)]
    pub fn snapshot(&self, id: Uuid) -> OpsIncident {
        let g = self.inner.lock();
        g.incidents
            .iter()
            .find(|i| i.id == id)
            .cloned()
            .expect("seeded incident")
    }

    /// Test helper: whether the incident's episode still owes its first page.
    #[cfg(test)]
    pub fn owes_page(&self, id: Uuid) -> bool {
        self.inner.lock().owed_pages.contains_key(&id)
    }

    /// Test helper: backdate every owed first page, simulating time passing.
    #[cfg(test)]
    pub fn age_owed_pages(&self, by: chrono::Duration) {
        for at in self.inner.lock().owed_pages.values_mut() {
            *at -= by;
        }
    }

    /// Test helper: backdate one owed first page.
    #[cfg(test)]
    pub fn age_owed_page(&self, id: Uuid, by: chrono::Duration) {
        if let Some(at) = self.inner.lock().owed_pages.get_mut(&id) {
            *at -= by;
        }
    }

    /// Test helper: settle the owed first page, as one an earlier build
    /// recorded without doing so would leave it.
    #[cfg(test)]
    pub fn settle_owed_page(&self, id: Uuid) {
        self.inner.lock().owed_pages.remove(&id);
    }

    /// Test helper: edit a seeded incident in place, for fields no lifecycle
    /// call sets.
    #[cfg(test)]
    pub fn edit(&self, id: Uuid, f: impl FnOnce(&mut OpsIncident)) {
        if let Some(i) = self.inner.lock().incidents.iter_mut().find(|i| i.id == id) {
            f(i);
        }
    }

    /// Test helper: record that the incident reached `down`.
    #[cfg(test)]
    pub fn mark_down(&self, id: Uuid) {
        self.inner.lock().reached_down.insert(id);
    }

    /// Test helper: reminders counted against an incident. The backoff itself
    /// is SQL, so only the counting is observable here.
    pub fn renotify_count(&self, id: Uuid) -> u32 {
        self.inner
            .lock()
            .renotify_counts
            .get(&id)
            .copied()
            .unwrap_or(0)
    }

    /// Test helper: backdate every held row, simulating the flap hold elapsing.
    #[cfg(test)]
    pub fn age_held_rows(&self, by: chrono::Duration) {
        for (_, n) in self.inner.lock().notifications.iter_mut() {
            if n.channel_id.is_none() {
                n.created_at -= by;
            }
        }
    }

    /// Test helper: backdate every notification, simulating time passing
    /// since each was recorded.
    #[cfg(test)]
    pub fn age_notifications(&self, by: chrono::Duration) {
        for (_, n) in self.inner.lock().notifications.iter_mut() {
            n.created_at -= by;
        }
    }

    /// Test helper: clear every notification's retry backoff so the next
    /// `retry_pending` treats them as due (simulates the backoff elapsing).
    #[cfg(test)]
    pub fn clear_retry_backoff(&self) {
        for (_, n) in self.inner.lock().notifications.iter_mut() {
            n.next_attempt_at = None;
        }
    }

    /// Test helper: record that a close made through [`Self::edit`] owes its
    /// notice, as the statement that closed it would have.
    #[cfg(test)]
    pub fn owe_closing_notice(&self, id: Uuid) {
        self.inner.lock().closing_notices.insert(id, Utc::now());
    }

    /// Test helper: whether a closing notice is still owed or leased.
    #[cfg(test)]
    pub fn closing_notice_pending(&self, id: Uuid) -> bool {
        self.inner.lock().closing_notices.contains_key(&id)
    }

    /// Test helper: backdate every closing notice and the incident's end,
    /// simulating time passing since the close.
    #[cfg(test)]
    pub fn age_closing_notices(&self, by: chrono::Duration) {
        let mut g = self.inner.lock();
        let ids: Vec<Uuid> = g.closing_notices.keys().copied().collect();
        for at in g.closing_notices.values_mut() {
            *at -= by;
        }
        for i in g.incidents.iter_mut().filter(|i| ids.contains(&i.id)) {
            if let Some(ended) = i.ended_at.as_mut() {
                *ended -= by;
            }
        }
    }

    fn push_event(
        state: &mut MemState,
        incident_id: Uuid,
        kind: IncidentEventKind,
        actor: Actor,
        message: Option<String>,
    ) {
        state.events.push(IncidentEvent {
            id: Uuid::now_v7(),
            incident_id,
            occurred_at: Utc::now(),
            kind,
            actor_type: actor.actor_type(),
            actor_id: actor.user_id(),
            detail: Value::Object(Default::default()),
            message,
        });
    }

    fn generation_of(&self, id: Uuid) -> Option<i64> {
        let g = self.inner.lock();
        g.incidents
            .iter()
            .any(|i| i.id == id)
            .then(|| reopen_count(&g, id))
    }

    #[allow(clippy::too_many_arguments)]
    fn apply(
        &self,
        id: Uuid,
        transition: IncidentTransition,
        kind: IncidentEventKind,
        actor: Actor,
        note: Option<String>,
        expect_generation: Option<i64>,
        mutate: impl FnOnce(&mut OpsIncident),
    ) -> Acknowledged {
        let unlisted = |outcome| Acknowledged {
            outcome,
            listed: false,
        };
        let mut g = self.inner.lock();
        let Some(idx) = g.incidents.iter().position(|i| i.id == id) else {
            return unlisted(LifecycleOutcome::NotFound);
        };
        let episode = reopen_count(&g, id);
        if expect_generation.is_some_and(|expected| expected != episode) {
            return unlisted(LifecycleOutcome::Stale);
        }
        let from = g.incidents[idx].state;
        let to = match next_state(from, transition) {
            Ok(to) => to,
            Err(err) => return unlisted(LifecycleOutcome::IllegalTransition(err)),
        };
        // Mirrors the Postgres store: a transition that moves nothing leaves
        // the row alone but still records that somebody acted, unless they
        // acknowledge an episode they already acknowledged.
        if from != to {
            mutate(&mut g.incidents[idx]);
            g.incidents[idx].updated_at = Utc::now();
            // As the Postgres updates do: a close owes the closing notice, a
            // reopen withdraws it.
            if to == IncidentState::Resolved {
                g.closing_notices.insert(id, Utc::now());
            } else if from == IncidentState::Resolved {
                g.closing_notices.remove(&id);
            }
        }
        let updated = g.incidents[idx].clone();
        let acknowledging = transition == IncidentTransition::Acknowledge;
        let newly_listed = acknowledging && record_acknowledgement(&mut g, id, actor, episode);
        if acknowledging && from == to && !newly_listed {
            if actor.writes_notes() && note.is_some() {
                Self::push_event(&mut g, id, IncidentEventKind::Note, actor, note);
            }
        } else {
            Self::push_event(&mut g, id, kind, actor, note);
        }
        Acknowledged {
            outcome: LifecycleOutcome::Updated(Box::new(updated)),
            listed: newly_listed,
        }
    }

    fn refuse(&self, id: Uuid, transition: IncidentTransition) -> Result<()> {
        let g = self.inner.lock();
        match g
            .incidents
            .iter()
            .find(|i| i.id == id)
            .and_then(|i| super::group_refusal(i, transition))
        {
            Some(refused) => Err(refused),
            None => Ok(()),
        }
    }

    /// As the Postgres store: a group incident resolved takes its members
    /// still open with it, owing no notice of their own.
    fn resolve_members(&self, group_incident: Uuid, actor: Actor) {
        let mut g = self.inner.lock();
        let now = Utc::now();
        let mut resolved = Vec::new();
        for i in g
            .incidents
            .iter_mut()
            .filter(|i| i.group.group_incident_id == Some(group_incident) && i.ended_at.is_none())
        {
            i.state = IncidentState::Resolved;
            i.ended_at = Some(i.recovering_since.take().unwrap_or(now));
            i.resolved_by = actor.user_id();
            i.next_escalation_at = None;
            resolved.push(i.id);
        }
        for id in resolved {
            Self::push_event(&mut g, id, IncidentEventKind::Resolved, actor, None);
        }
    }

    fn resolve_by(
        &self,
        id: Uuid,
        transition: IncidentTransition,
        actor: Actor,
        note: Option<String>,
        expect_generation: Option<i64>,
    ) -> Result<LifecycleOutcome> {
        self.refuse(id, transition)?;
        let outcome = self
            .apply(
                id,
                transition,
                IncidentEventKind::Resolved,
                actor,
                note,
                expect_generation,
                |i| {
                    i.state = IncidentState::Resolved;
                    let recovered = i.recovering_since.take();
                    i.ended_at
                        .get_or_insert_with(|| recovered.unwrap_or_else(Utc::now));
                    i.resolved_by = actor.user_id();
                    i.next_escalation_at = None;
                },
            )
            .outcome;
        if let LifecycleOutcome::Updated(inc) = &outcome
            && inc.origin == IncidentOrigin::Group
            && inc.state == IncidentState::Resolved
        {
            self.resolve_members(id, actor);
        }
        Ok(outcome)
    }
}

fn sev_rank(s: IncidentSeverity) -> u8 {
    match s {
        IncidentSeverity::Critical => 3,
        IncidentSeverity::Major => 2,
        IncidentSeverity::Minor => 1,
    }
}

fn in_mem_matches_query(inc: &OpsIncident, needle: Option<&str>) -> bool {
    needle.is_none_or(|n| {
        inc.title
            .as_deref()
            .is_some_and(|t| t.to_lowercase().contains(n))
    })
}

fn in_mem_listed(filter: &IncidentOpsFilter, inc: &OpsIncident) -> bool {
    (!filter.top_level || inc.group.group_incident_id.is_none())
        && filter
            .alert_source
            .is_none_or(|source| inc.alert.source_id() == Some(source))
        && (!filter.own_outages || own_outage(inc))
        && filter.monitor.is_none_or(|m| inc.target_ref == Some(m))
        && filter.since.is_none_or(|since| inc.started_at >= since)
        && filter.ids.as_ref().is_none_or(|ids| ids.contains(&inc.id))
}

fn own_outage(inc: &OpsIncident) -> bool {
    inc.group.group_incident_id.is_none() && inc.group.group_waiting_since.is_none()
}

/// The times on their own, and the longest with the incident that took it.
fn times(timed: Vec<(f64, Uuid)>) -> (Vec<f64>, Option<(f64, Uuid)>) {
    let longest = timed
        .iter()
        .copied()
        .max_by(|a, b| a.0.total_cmp(&b.0).then(b.1.cmp(&a.1)));
    (timed.into_iter().map(|(secs, _)| secs).collect(), longest)
}

fn median(vals: &[f64]) -> Option<f64> {
    let mut vals = vals.to_vec();
    vals.sort_by(f64::total_cmp);
    let mid = vals.len() / 2;
    match vals.len() {
        0 => None,
        n if n % 2 == 1 => Some(vals[mid]),
        _ => Some((vals[mid - 1] + vals[mid]) / 2.0),
    }
}

/// A group incident stores no error of its own; the first-started of its
/// members that reached `down` stands for it, or of all its members when none
/// did, passing over a member with no recorded error.
fn probe_error<'a>(state: &'a MemState, i: &'a OpsIncident) -> Option<&'a str> {
    match i.origin {
        IncidentOrigin::Monitor => i.error_sample.as_deref(),
        IncidentOrigin::Group => state
            .incidents
            .iter()
            .filter(|m| m.group.group_incident_id == Some(i.id) && m.error_sample.is_some())
            .min_by_key(|m| (!state.reached_down.contains(&m.id), m.started_at, m.id))
            .and_then(|m| m.error_sample.as_deref()),
        IncidentOrigin::Manual | IncidentOrigin::Alert => None,
    }
}

#[async_trait]
impl IncidentOpsStore for InMemoryIncidentOpsStore {
    async fn get(&self, _org: OrgId, id: Uuid) -> Result<Option<OpsIncident>> {
        Ok(self
            .inner
            .lock()
            .incidents
            .iter()
            .find(|i| i.id == id)
            .cloned())
    }

    async fn group_members(
        &self,
        _org: OrgId,
        group_incidents: &[Uuid],
        each: usize,
    ) -> Result<Vec<OpsIncident>> {
        let g = self.inner.lock();
        Ok(group_incidents
            .iter()
            .flat_map(|gi| {
                g.incidents
                    .iter()
                    .filter(move |i| i.group.group_incident_id == Some(*gi))
                    .take(each)
                    .cloned()
            })
            .collect())
    }

    async fn list(&self, _org: OrgId, filter: IncidentOpsFilter) -> Result<Vec<OpsIncident>> {
        let needle = filter
            .query
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_lowercase);
        let mut out: Vec<OpsIncident> = self
            .inner
            .lock()
            .incidents
            .iter()
            .filter(|i| filter.state.is_none_or(|s| i.state == s))
            .filter(|i| filter.severity.is_none_or(|s| i.severity == s))
            .filter(|i| filter.assignee.is_none_or(|u| i.assigned_to == Some(u)))
            .filter(|i| in_mem_matches_query(i, needle.as_deref()))
            .filter(|i| in_mem_listed(&filter, i))
            .cloned()
            .collect();
        match filter.sort {
            IncidentSort::Recent => out.sort_by_key(|i| std::cmp::Reverse(i.started_at)),
            IncidentSort::Oldest => out.sort_by_key(|i| i.started_at),
            IncidentSort::Severity => out.sort_by(|a, b| {
                sev_rank(b.severity)
                    .cmp(&sev_rank(a.severity))
                    .then(b.started_at.cmp(&a.started_at))
            }),
        }
        let lim = filter.limit.unwrap_or(100);
        Ok(out.into_iter().skip(filter.offset).take(lim).collect())
    }

    async fn count(&self, _org: OrgId, filter: &IncidentOpsFilter) -> Result<usize> {
        let needle = filter
            .query
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_lowercase);
        Ok(self
            .inner
            .lock()
            .incidents
            .iter()
            .filter(|i| filter.state.is_none_or(|s| i.state == s))
            .filter(|i| filter.severity.is_none_or(|s| i.severity == s))
            .filter(|i| filter.assignee.is_none_or(|u| i.assigned_to == Some(u)))
            .filter(|i| in_mem_matches_query(i, needle.as_deref()))
            .filter(|i| in_mem_listed(filter, i))
            .count())
    }

    async fn counts_by_state(
        &self,
        _org: OrgId,
        filter: &IncidentOpsFilter,
    ) -> Result<IncidentStateCounts> {
        let needle = filter
            .query
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_lowercase);
        let g = self.inner.lock();
        let mut c = IncidentStateCounts::default();
        for i in g.incidents.iter().filter(|i| {
            filter.severity.is_none_or(|s| i.severity == s)
                && filter.assignee.is_none_or(|u| i.assigned_to == Some(u))
                && in_mem_matches_query(i, needle.as_deref())
                && in_mem_listed(filter, i)
        }) {
            match i.state {
                IncidentState::Triggered => c.triggered += 1,
                IncidentState::Acknowledged => c.acknowledged += 1,
                IncidentState::Resolved => c.resolved += 1,
            }
        }
        Ok(c)
    }

    async fn metrics(&self, _org: OrgId, window_days: u32) -> Result<IncidentMetrics> {
        let now = Utc::now();
        let (previous, current) = report_windows(now, window_days);
        let since = current.from;
        let g = self.inner.lock();
        let mean = |vals: &[f64]| -> Option<f64> {
            (!vals.is_empty()).then(|| vals.iter().sum::<f64>() / vals.len() as f64)
        };
        let counted: Vec<&OpsIncident> = g
            .incidents
            .iter()
            .filter(|i| i.started_at >= since && own_outage(i))
            .collect();
        let deleted_with = |i: &OpsIncident| {
            i.closed_by_monitor_delete
                || i.group.closed_by_group_delete
                || i.alert.closed_by_source_delete
        };
        let timed = |i: &&OpsIncident, until: Option<DateTime<Utc>>| {
            until.map(|at| ((at - i.started_at).num_seconds() as f64, i.id))
        };
        let (mtta, slowest_ack) = times(
            counted
                .iter()
                .filter_map(|i| timed(i, i.acknowledged_at))
                .collect(),
        );
        let (mttr, slowest_resolve) = times(
            counted
                .iter()
                .filter(|i| !deleted_with(i))
                .filter_map(|i| timed(i, i.ended_at))
                .collect(),
        );

        let tally = |key_of: &dyn Fn(&OpsIncident) -> String| {
            MetricBucket::ranked(counted.iter().map(|i| (key_of(i), 1)))
        };

        let step = TrendStep::for_window(window_days);
        let mut opened: HashMap<NaiveDate, u64> = HashMap::new();
        for i in &counted {
            *opened.entry(step.bucket(i.started_at)).or_default() += 1;
        }

        let spans: Vec<IncidentSpan> = g
            .incidents
            .iter()
            .filter(|i| i.counts_as_downtime)
            .filter_map(|i| {
                Some(IncidentSpan {
                    target_id: i.target_ref?,
                    started_at: i.started_at,
                    ended_at: i.ended_at.or(i.recovering_since),
                    origin: i.origin.as_db_str().into(),
                    severity: i.severity,
                    status_at_start: if g.reached_down.contains(&i.id) {
                        "down".into()
                    } else {
                        "degraded".into()
                    },
                    regions_up: i.regions_up.clone(),
                })
            })
            .collect();
        let downtime = MonitorDowntime::over(&spans, current);

        let mut monitors: HashMap<Uuid, MonitorIncidentCount> = HashMap::new();
        for i in &g.incidents {
            let touches = i.ended_at.is_none_or(|ended| ended >= since);
            let (Some(target_ref), Some(name), true) = (i.target_ref, &i.target_name, touches)
            else {
                continue;
            };
            let monitor = monitors
                .entry(target_ref)
                .or_insert_with(|| MonitorIncidentCount {
                    target_id: i.target_id,
                    target_ref,
                    name: name.clone(),
                    count: 0,
                    downtime_secs: downtime.of(target_ref),
                });
            monitor.count += u64::from(i.started_at >= since);
        }
        let monitors: Vec<MonitorIncidentCount> = monitors.into_values().collect();

        Ok(IncidentMetrics {
            window_days,
            total: counted.len() as u64,
            mtta_secs: mean(&mtta),
            mtta_median_secs: median(&mtta),
            mtta_max_secs: slowest_ack.map(|(secs, _)| secs),
            mtta_max_incident_id: slowest_ack.map(|(_, id)| id),
            acknowledged: mtta.len() as u64,
            mttr_secs: mean(&mttr),
            mttr_median_secs: median(&mttr),
            mttr_max_secs: slowest_resolve.map(|(secs, _)| secs),
            mttr_max_incident_id: slowest_resolve.map(|(_, id)| id),
            downtime_secs: downtime.total(),
            previous: Some(PreviousIncidentWindow {
                total: g
                    .incidents
                    .iter()
                    .filter(|i| i.started_at >= previous.from && i.started_at < previous.to)
                    .filter(|i| own_outage(i))
                    .count() as u64,
                downtime_secs: MonitorDowntime::over(&spans, previous).total(),
            }),
            trend_step: step,
            trend: IncidentTrendBucket::series(step, since, now, &opened),
            by_severity: tally(&|i| i.severity.as_db_str().to_string()),
            by_state: tally(&|i| i.state.as_db_str().to_string()),
            by_cause: {
                let mut causes = CauseTally::default();
                for error in counted.iter().filter_map(|i| probe_error(&g, i)) {
                    causes.add(error, 1);
                }
                causes.into_buckets()
            },
            auto_resolved: counted
                .iter()
                .filter(|i| {
                    i.state == IncidentState::Resolved
                        && i.resolved_by.is_none()
                        && !deleted_with(i)
                })
                .count() as u64,
            human_resolved: counted
                .iter()
                .filter(|i| {
                    i.state == IncidentState::Resolved
                        && i.resolved_by.is_some()
                        && !deleted_with(i)
                })
                .count() as u64,
            closed_with_monitor: counted.iter().filter(|i| deleted_with(i)).count() as u64,
            top_monitors: MonitorIncidentCount::noisiest(&monitors),
            top_monitors_by_downtime: MonitorIncidentCount::longest_down(&monitors),
        })
    }

    async fn ids_by_cause(
        &self,
        _org: OrgId,
        since: DateTime<Utc>,
        cause: IncidentCause,
    ) -> Result<Vec<Uuid>> {
        let g = self.inner.lock();
        Ok(g.incidents
            .iter()
            .filter(|i| i.started_at >= since && own_outage(i))
            .filter(|i| probe_error(&g, i).is_some_and(|e| IncidentCause::of(e) == cause))
            .map(|i| i.id)
            .collect())
    }

    async fn declare(
        &self,
        org: OrgId,
        new: NewManualIncident,
        actor: Actor,
    ) -> Result<OpsIncident> {
        if new.target_id.is_some() && !new.status_page_ids.is_empty() {
            return Err(pages_with_monitor());
        }
        if new.notify && new.target_id.is_none() {
            return Err(notify_needs_monitor());
        }
        let monitor = match (&self.targets, new.target_id) {
            (Some(targets), Some(id)) => targets.get(org, id).await?,
            _ => None,
        };
        let now = Utc::now();
        let inc = OpsIncident {
            id: Uuid::now_v7(),
            target_id: new.target_id,
            target_ref: new.target_id,
            target_name: monitor.as_ref().map(|t| t.name.clone()),
            target_kind: monitor.as_ref().map(|t| t.check.kind().to_string()),
            closed_by_monitor_delete: false,
            group: Default::default(),
            alert: Default::default(),
            title: Some(new.title),
            state: IncidentState::Triggered,
            severity: new.severity,
            urgency: new.urgency,
            origin: IncidentOrigin::Manual,
            visibility: IncidentVisibility::Internal,
            paging_enabled: new.notify,
            counts_as_downtime: new.counts_as_downtime,
            started_at: now,
            ended_at: None,
            acknowledged_at: None,
            acknowledged_by: None,
            assigned_to: None,
            resolved_by: None,
            escalation_policy_id: None,
            escalation_level: 0,
            escalation_round: 0,
            next_escalation_at: None,
            recovering_since: None,
            check_count: 0,
            error_sample: None,
            regions_down: Vec::new(),
            regions_up: Vec::new(),
            created_at: now,
            updated_at: now,
        };
        let mut g = self.inner.lock();
        if may_page(&inc) {
            g.owed_pages.insert(inc.id, now);
        }
        g.incidents.push(inc.clone());
        g.status_pages.insert(inc.id, new.status_page_ids);
        Self::push_event(&mut g, inc.id, IncidentEventKind::Triggered, actor, None);
        Ok(inc)
    }

    async fn acknowledge(
        &self,
        _org: OrgId,
        id: Uuid,
        actor: Actor,
        note: Option<String>,
        expect_generation: Option<i64>,
    ) -> Result<Acknowledged> {
        self.refuse(id, IncidentTransition::Acknowledge)?;
        Ok(self.apply(
            id,
            IncidentTransition::Acknowledge,
            IncidentEventKind::Acknowledged,
            actor,
            note,
            expect_generation,
            |i| {
                i.state = IncidentState::Acknowledged;
                i.acknowledged_at.get_or_insert_with(Utc::now);
                if i.acknowledged_by.is_none() {
                    i.acknowledged_by = actor.user_id();
                }
                i.next_escalation_at = None;
            },
        ))
    }

    async fn resolve(
        &self,
        _org: OrgId,
        id: Uuid,
        actor: Actor,
        note: Option<String>,
    ) -> Result<LifecycleOutcome> {
        self.resolve_by(id, IncidentTransition::Resolve, actor, note, None)
    }

    async fn resolve_episode(
        &self,
        _org: OrgId,
        id: Uuid,
        actor: Actor,
        episode: i64,
    ) -> Result<LifecycleOutcome> {
        self.resolve_by(
            id,
            IncidentTransition::ResolveOpen,
            actor,
            None,
            Some(episode),
        )
    }

    async fn generation(&self, _org: OrgId, id: Uuid) -> Result<Option<i64>> {
        Ok(self.generation_of(id))
    }

    async fn auto_resolve(&self, _org: OrgId, id: Uuid) -> Result<LifecycleOutcome> {
        self.refuse(id, IncidentTransition::AutoResolve)?;
        Ok(self
            .apply(
                id,
                IncidentTransition::AutoResolve,
                IncidentEventKind::Resolved,
                Actor::System,
                None,
                None,
                |i| {
                    i.state = IncidentState::Resolved;
                    let recovered = i.recovering_since.take();
                    i.ended_at
                        .get_or_insert_with(|| recovered.unwrap_or_else(Utc::now));
                    i.resolved_by = None;
                    i.next_escalation_at = None;
                },
            )
            .outcome)
    }

    async fn reopen(
        &self,
        _org: OrgId,
        id: Uuid,
        actor: Actor,
        note: Option<String>,
    ) -> Result<LifecycleOutcome> {
        self.refuse(id, IncidentTransition::Reopen)?;
        let ended_with_monitor = self
            .inner
            .lock()
            .incidents
            .iter()
            .any(|i| i.id == id && i.ended_with_monitor());
        if ended_with_monitor {
            return Err(super::monitor_deleted());
        }
        let source_deleted = self
            .inner
            .lock()
            .incidents
            .iter()
            .any(|i| i.id == id && i.source_deleted());
        if source_deleted {
            return Err(super::alert_source_deleted());
        }
        let outcome = self
            .apply(
                id,
                IncidentTransition::Reopen,
                IncidentEventKind::Reopened,
                actor,
                note,
                None,
                |i| {
                    i.state = IncidentState::Triggered;
                    i.ended_at = None;
                    i.resolved_by = None;
                    i.acknowledged_at = None;
                    i.acknowledged_by = None;
                    i.escalation_level = 0;
                    i.escalation_round = 0;
                },
            )
            .outcome;
        if let LifecycleOutcome::Updated(inc) = &outcome {
            let mut g = self.inner.lock();
            match may_page(inc) {
                true => g.owed_pages.insert(inc.id, Utc::now()),
                false => g.owed_pages.remove(&inc.id),
            };
        }
        Ok(outcome)
    }

    async fn assign(
        &self,
        _org: OrgId,
        id: Uuid,
        assignee: Option<UserId>,
        actor: Actor,
    ) -> Result<Option<OpsIncident>> {
        let mut g = self.inner.lock();
        let Some(idx) = g.incidents.iter().position(|i| i.id == id) else {
            return Ok(None);
        };
        g.incidents[idx].assigned_to = assignee;
        g.incidents[idx].updated_at = Utc::now();
        let updated = g.incidents[idx].clone();
        let kind = if assignee.is_some() {
            IncidentEventKind::Assigned
        } else {
            IncidentEventKind::Unassigned
        };
        Self::push_event(&mut g, id, kind, actor, None);
        Ok(Some(updated))
    }

    async fn publish(
        &self,
        _org: OrgId,
        id: Uuid,
        _public_title: Option<String>,
        _public_description: Option<String>,
        status_page_ids: Option<Vec<Uuid>>,
        actor: Actor,
    ) -> Result<Option<OpsIncident>> {
        let mut g = self.inner.lock();
        let Some(idx) = g.incidents.iter().position(|i| i.id == id) else {
            return Ok(None);
        };
        if g.incidents[idx].origin == IncidentOrigin::Group {
            return Err(super::group_incident_internal());
        }
        if g.incidents[idx].target_id.is_none() {
            let ended_with_monitor = g.incidents[idx].ended_with_monitor();
            let shown = g.status_pages.get(&id).cloned().unwrap_or_default();
            if ended_with_monitor
                && let Some(wanted) = &status_page_ids
                && wanted.iter().any(|p| !shown.contains(p))
            {
                return Err(super::pages_beyond_deleted_monitor());
            }
            let pages = status_page_ids.unwrap_or(shown);
            if pages.is_empty() {
                return Err(if ended_with_monitor {
                    super::pages_beyond_deleted_monitor()
                } else {
                    status_page_required()
                });
            }
            g.status_pages.insert(id, pages);
        } else if status_page_ids.is_some_and(|p| !p.is_empty()) {
            return Err(pages_with_monitor());
        }
        g.incidents[idx].visibility = IncidentVisibility::Public;
        g.incidents[idx].updated_at = Utc::now();
        let updated = g.incidents[idx].clone();
        Self::push_event(&mut g, id, IncidentEventKind::Published, actor, None);
        Ok(Some(updated))
    }

    async fn status_pages(&self, _org: OrgId, id: Uuid) -> Result<Vec<Uuid>> {
        let g = self.inner.lock();
        if g.incidents
            .iter()
            .any(|i| i.id == id && i.target_id.is_some())
        {
            return Ok(Vec::new());
        }
        Ok(g.status_pages.get(&id).cloned().unwrap_or_default())
    }

    async fn kept_on_pages(&self, _org: OrgId, id: Uuid) -> Result<Vec<StatusPageId>> {
        let g = self.inner.lock();
        let pages = g.status_pages.get(&id).into_iter().flatten();
        Ok(pages.copied().map(StatusPageId).collect())
    }

    async fn closed_with_monitors(&self, _org: OrgId, monitors: &[Uuid]) -> Result<Vec<Uuid>> {
        let g = self.inner.lock();
        let deleted = |i: &OpsIncident| i.target_ref.is_some_and(|r| monitors.contains(&r));
        let groups: Vec<Uuid> = g
            .incidents
            .iter()
            .filter(|i| deleted(i))
            .filter_map(|i| i.group.group_incident_id)
            .collect();
        Ok(g.incidents
            .iter()
            .filter(|i| i.closed_by_monitor_delete)
            .filter(|i| (i.target_id.is_none() && deleted(i)) || groups.contains(&i.id))
            .map(|i| i.id)
            .collect())
    }

    async fn unpublish(&self, _org: OrgId, id: Uuid, actor: Actor) -> Result<Option<OpsIncident>> {
        let mut g = self.inner.lock();
        let Some(idx) = g.incidents.iter().position(|i| i.id == id) else {
            return Ok(None);
        };
        g.incidents[idx].visibility = IncidentVisibility::Internal;
        g.incidents[idx].updated_at = Utc::now();
        let updated = g.incidents[idx].clone();
        Self::push_event(&mut g, id, IncidentEventKind::Unpublished, actor, None);
        Ok(Some(updated))
    }

    async fn add_note(
        &self,
        _org: OrgId,
        id: Uuid,
        actor: Actor,
        message: String,
    ) -> Result<Option<IncidentEvent>> {
        let mut g = self.inner.lock();
        if !g.incidents.iter().any(|i| i.id == id) {
            return Ok(None);
        }
        Self::push_event(&mut g, id, IncidentEventKind::Note, actor, Some(message));
        Ok(g.events.last().cloned())
    }

    async fn timeline(&self, _org: OrgId, id: Uuid) -> Result<Vec<IncidentEvent>> {
        let mut out: Vec<IncidentEvent> = self
            .inner
            .lock()
            .events
            .iter()
            .filter(|e| e.incident_id == id)
            .cloned()
            .collect();
        out.sort_by_key(|e| e.occurred_at);
        out.truncate(INCIDENT_DETAIL_ROW_CAP as usize);
        Ok(out)
    }

    async fn states(&self, _org: OrgId, ids: &[Uuid]) -> Result<HashMap<Uuid, IncidentState>> {
        let g = self.inner.lock();
        Ok(g.incidents
            .iter()
            .filter(|i| ids.contains(&i.id))
            .map(|i| (i.id, i.state))
            .collect())
    }

    async fn acknowledgements(
        &self,
        _org: OrgId,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<IncidentAcknowledgement>>> {
        let g = self.inner.lock();
        let mut out: HashMap<Uuid, Vec<IncidentAcknowledgement>> = HashMap::new();
        for (episode, a, _) in &g.acknowledgements {
            if ids.contains(&a.incident_id) && *episode == reopen_count(&g, a.incident_id) {
                out.entry(a.incident_id).or_default().push(a.clone());
            }
        }
        Ok(out)
    }

    async fn append_event(
        &self,
        _org: OrgId,
        id: Uuid,
        kind: IncidentEventKind,
        actor: Actor,
        message: Option<String>,
    ) -> Result<()> {
        let mut g = self.inner.lock();
        if g.incidents.iter().any(|i| i.id == id) {
            Self::push_event(&mut g, id, kind, actor, message);
        }
        Ok(())
    }

    async fn notifications_for(&self, _org: OrgId, id: Uuid) -> Result<Vec<IncidentNotification>> {
        Ok(self
            .inner
            .lock()
            .notifications
            .iter()
            .filter(|(_, n)| n.incident_id == id)
            .map(|(_, n)| n.clone())
            .collect())
    }

    async fn record_notification(&self, n: NewIncidentNotification) -> Result<Uuid> {
        Ok(push_notification(&mut self.inner.lock(), n))
    }

    async fn record_fan_out(&self, f: FanOut) -> Result<Option<Vec<Uuid>>> {
        let mut g = self.inner.lock();
        let Some(idx) = g.incidents.iter().position(|i| {
            i.id == f.incident_id && may_page(i) && i.state != IncidentState::Resolved
        }) else {
            return Ok(None);
        };
        let group = g.incidents[idx].origin == IncidentOrigin::Group;
        if reopen_count(&g, f.incident_id) != f.episode {
            return Ok(None);
        }
        let owed = g.owed_pages.contains_key(&f.incident_id);
        let arm = match f.kind {
            FanOutKind::Opening(arm) => {
                if g.owed_pages.remove(&f.incident_id).is_none() {
                    return Ok(None);
                }
                let recorded = g
                    .notifications
                    .iter()
                    .any(|(_, n)| n.incident_id == f.incident_id && n.episode == f.episode);
                if recorded {
                    return Ok(None);
                }
                arm
            }
            FanOutKind::Release(arm) => {
                if owed {
                    return Ok(None);
                }
                arm
            }
            _ => None,
        };
        let inc = &mut g.incidents[idx];
        let triggered = inc.state == IncidentState::Triggered;
        if let Some(arm) = arm.filter(|_| triggered) {
            inc.escalation_policy_id = Some(arm.policy_id);
            inc.escalation_level = arm.level;
            inc.escalation_round = 0;
            inc.next_escalation_at = arm.next_at;
        }
        match f.kind {
            FanOutKind::Opening(_) | FanOutKind::Release(_) => {}
            FanOutKind::Rung {
                claim,
                level,
                round,
                next_at,
            } => {
                if !triggered
                    || inc.recovering_since.is_some()
                    || inc.next_escalation_at != Some(claim)
                {
                    return Ok(None);
                }
                inc.escalation_level = level;
                inc.escalation_round = round;
                inc.next_escalation_at = next_at;
            }
            FanOutKind::Reminder => {
                if !triggered || inc.recovering_since.is_some() || owed {
                    return Ok(None);
                }
                *g.renotify_counts.entry(f.incident_id).or_default() += 1;
            }
            // Members are not numbered here, so a digest names everyone down.
            FanOutKind::MemberDigest => {
                if !group {
                    return Ok(None);
                }
            }
            // No member waits here, so no notice is ever owed.
            FanOutKind::BelowRule => return Ok(None),
        }
        let ids: Vec<Uuid> = f
            .rows
            .into_iter()
            .map(|n| push_notification(&mut g, n))
            .collect();
        if group {
            let members = open_member_ids(&g, f.incident_id);
            for id in &ids {
                g.covered.insert(*id, members.clone());
            }
        }
        for (kind, message) in f.events {
            Self::push_event(&mut g, f.incident_id, kind, Actor::System, Some(message));
        }
        Ok(Some(ids))
    }

    async fn notice_members(&self, _org: OrgId, notification_id: Uuid) -> Result<Vec<String>> {
        let g = self.inner.lock();
        let Some(members) = g.covered.get(&notification_id) else {
            return Ok(Vec::new());
        };
        Ok(members
            .iter()
            .filter_map(|m| g.incidents.iter().find(|i| i.id == *m))
            .filter_map(|i| i.target_name.clone())
            .collect())
    }

    // Every group here is down on any member failing, so none is ever below
    // its rule: nothing waits, and no sweep has anything to judge.
    async fn judge_group(&self, _org: OrgId, _group: Uuid) -> Result<Option<GroupChange>> {
        Ok(Some(GroupChange::None))
    }

    async fn due_group_judgements(
        &self,
        _after: Option<(OrgId, Uuid)>,
        _limit: usize,
    ) -> Result<Vec<(OrgId, Uuid)>> {
        Ok(Vec::new())
    }

    async fn below_rule(&self, _org: OrgId, _member: Uuid) -> Result<Option<BelowRule>> {
        Ok(None)
    }

    async fn due_below_rule_notices(
        &self,
        _grace_secs: i64,
        _limit: usize,
    ) -> Result<Vec<(OrgId, Uuid)>> {
        Ok(Vec::new())
    }

    async fn still_down_at_close(&self, _org: OrgId, _group_incident: Uuid) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    async fn attach_member(&self, _org: OrgId, member: Uuid) -> Result<Attach> {
        let mut g = self.inner.lock();
        let Some(m) = g
            .incidents
            .iter()
            .find(|i| i.id == member && i.origin == IncidentOrigin::Monitor)
        else {
            return Ok(Attach::Settled);
        };
        if m.ended_at.is_some() || m.group.group_incident_id.is_some() {
            return Ok(Attach::Settled);
        }
        let Some(group) = m.group.routed_group_id else {
            return Ok(Attach::Standalone);
        };
        let (started_at, target_name) = (m.started_at, m.target_name.clone());
        let open = g.incidents.iter().find(|i| {
            i.origin == IncidentOrigin::Group
                && i.group.group_id() == Some(group)
                && i.ended_at.is_none()
        });
        let (group_incident, opened) = match open {
            Some(i) => (i.id, false),
            None => {
                let now = Utc::now();
                let id = Uuid::now_v7();
                g.incidents.push(OpsIncident {
                    id,
                    target_id: None,
                    target_ref: None,
                    target_name: None,
                    target_kind: None,
                    closed_by_monitor_delete: false,
                    group: IncidentGroupLink {
                        group: Some(IncidentGroupRef {
                            id: Some(group),
                            name: String::new(),
                        }),
                        ..Default::default()
                    },
                    alert: Default::default(),
                    title: None,
                    state: IncidentState::Triggered,
                    severity: Default::default(),
                    urgency: Default::default(),
                    origin: IncidentOrigin::Group,
                    visibility: IncidentVisibility::Internal,
                    paging_enabled: true,
                    counts_as_downtime: true,
                    started_at,
                    ended_at: None,
                    acknowledged_at: None,
                    acknowledged_by: None,
                    assigned_to: None,
                    resolved_by: None,
                    escalation_policy_id: None,
                    escalation_level: 0,
                    escalation_round: 0,
                    next_escalation_at: None,
                    recovering_since: None,
                    check_count: 0,
                    error_sample: None,
                    regions_down: Vec::new(),
                    regions_up: Vec::new(),
                    created_at: now,
                    updated_at: now,
                });
                g.owed_pages.insert(id, now);
                (id, true)
            }
        };
        let seq = g
            .incidents
            .iter()
            .filter(|i| i.group.group_incident_id == Some(group_incident))
            .count() as i32
            + 1;
        if let Some(m) = g.incidents.iter_mut().find(|i| i.id == member) {
            m.group.group_incident_id = Some(group_incident);
        }
        g.owed_pages.remove(&member);
        Self::push_event(
            &mut g,
            group_incident,
            IncidentEventKind::MemberDown,
            Actor::System,
            target_name,
        );
        Ok(Attach::Joined {
            group_incident,
            seq,
            opened,
        })
    }

    async fn due_member_digests(&self, _limit: usize) -> Result<Vec<super::DueDigest>> {
        Ok(Vec::new())
    }

    async fn member_digest_due(&self, _org: OrgId, _group_incident: Uuid) -> Result<bool> {
        Ok(false)
    }

    /// Members' monitors are not held here, so any member down is watched.
    async fn group_watched(&self, _org: OrgId, group_incident: Uuid) -> Result<bool> {
        Ok(!open_member_ids(&self.inner.lock(), group_incident).is_empty())
    }

    async fn pending_notifications(
        &self,
        now: DateTime<Utc>,
        limit: usize,
        max_attempts: i32,
    ) -> Result<Vec<PendingNotification>> {
        let queued_before = now - chrono::Duration::seconds(QUEUED_TAKEOVER_SECS);
        Ok(self
            .inner
            .lock()
            .notifications
            .iter()
            .filter(|(_, n)| {
                let due = match n.status {
                    NotificationStatus::Failed => n.attempt < max_attempts,
                    NotificationStatus::Queued => n.created_at < queued_before,
                    _ => false,
                };
                due && n.next_attempt_at.is_none_or(|t| t <= now)
            })
            .take(limit)
            .map(|(org, n)| PendingNotification {
                id: n.id,
                org: *org,
                incident_id: n.incident_id,
                channel_id: n.channel_id,
                transport: n.transport.clone(),
                reason: n.reason,
                attempt: n.attempt,
            })
            .collect())
    }

    async fn mark_notification(
        &self,
        org: OrgId,
        id: Uuid,
        outcome: NotificationOutcome,
    ) -> Result<()> {
        let mut g = self.inner.lock();
        if let Some((_, n)) = g.notifications.iter_mut().find(|(o, n)| {
            *o == org
                && n.id == id
                && (outcome.status == NotificationStatus::Sent
                    || (n.status != NotificationStatus::Sent && n.attempt <= outcome.attempt))
        }) {
            n.status = outcome.status;
            n.attempt = n.attempt.max(outcome.attempt);
            n.error = outcome.error;
            n.sent_at = outcome.sent_at;
            n.next_attempt_at = outcome.next_attempt_at;
            if outcome.provider_receipt.is_some() {
                n.provider_receipt = outcome.provider_receipt;
            }
        }
        Ok(())
    }

    async fn due_emergency_acks(&self, limit: usize) -> Result<Vec<EmergencyAck>> {
        let g = self.inner.lock();
        Ok(g.notifications
            .iter()
            .filter(|(_, n)| {
                n.status == NotificationStatus::Sent
                    && n.acked_at.is_none()
                    && n.provider_receipt.is_some()
                    && n.channel_id.is_some()
            })
            .take(limit)
            .map(|(org, n)| EmergencyAck {
                id: n.id,
                org: *org,
                incident_id: n.incident_id,
                channel_id: n.channel_id.expect("filtered some"),
                receipt: n.provider_receipt.clone().expect("filtered some"),
                generation: reopens_before(&g, n.incident_id, n.sent_at.unwrap_or(n.created_at)),
            })
            .collect())
    }

    async fn emergency_acks_for_incident(
        &self,
        org: OrgId,
        incident_id: Uuid,
    ) -> Result<Vec<EmergencyAck>> {
        let g = self.inner.lock();
        Ok(g.notifications
            .iter()
            .filter(|(o, n)| {
                *o == org
                    && n.incident_id == incident_id
                    && n.status == NotificationStatus::Sent
                    && n.acked_at.is_none()
                    && n.provider_receipt.is_some()
                    && n.channel_id.is_some()
            })
            .map(|(o, n)| EmergencyAck {
                id: n.id,
                org: *o,
                incident_id: n.incident_id,
                channel_id: n.channel_id.expect("filtered some"),
                receipt: n.provider_receipt.clone().expect("filtered some"),
                generation: reopens_before(&g, n.incident_id, n.sent_at.unwrap_or(n.created_at)),
            })
            .collect())
    }

    async fn mark_acked(&self, org: OrgId, id: Uuid, acked_at: DateTime<Utc>) -> Result<()> {
        let mut g = self.inner.lock();
        if let Some((_, n)) = g
            .notifications
            .iter_mut()
            .find(|(o, n)| *o == org && n.id == id)
        {
            n.acked_at = Some(acked_at);
        }
        Ok(())
    }

    async fn clear_receipt(&self, org: OrgId, id: Uuid) -> Result<()> {
        let mut g = self.inner.lock();
        if let Some((_, n)) = g
            .notifications
            .iter_mut()
            .find(|(o, n)| *o == org && n.id == id)
        {
            n.provider_receipt = None;
        }
        Ok(())
    }

    async fn record_escalation(
        &self,
        _org: OrgId,
        id: Uuid,
        level: i32,
        round: i32,
        next_at: Option<DateTime<Utc>>,
    ) -> Result<bool> {
        let mut g = self.inner.lock();
        if let Some(inc) = g
            .incidents
            .iter_mut()
            .find(|i| i.id == id && i.state == IncidentState::Triggered)
        {
            inc.escalation_level = level;
            inc.escalation_round = round;
            inc.next_escalation_at = next_at;
            return Ok(true);
        }
        Ok(false)
    }

    async fn due_for_escalation(
        &self,
        now: DateTime<Utc>,
        limit: usize,
        lease_secs: i64,
    ) -> Result<Vec<ClaimedEscalation>> {
        // Claim-and-lease, mirroring the Pg impl: bump next_escalation_at forward
        // as the rows are returned so a re-scan doesn't re-pick them.
        let lease_to = now + chrono::Duration::seconds(lease_secs.max(1));
        let mut g = self.inner.lock();
        let MemState {
            incidents, events, ..
        } = &mut *g;
        let mut out = Vec::new();
        for inc in incidents.iter_mut().filter(|i| {
            i.state == IncidentState::Triggered
                && !i.monitor_deleted()
                && i.next_escalation_at.is_some_and(|t| t <= now)
                && i.recovering_since.is_none()
        }) {
            if out.len() >= limit {
                break;
            }
            out.push(ClaimedEscalation {
                due: DueIncident {
                    id: inc.id,
                    org: OrgId(Uuid::nil()),
                    target_id: inc.target_id,
                    escalation_policy_id: inc.escalation_policy_id,
                    escalation_level: inc.escalation_level,
                    escalation_round: inc.escalation_round,
                },
                claim: lease_to,
                episode: events
                    .iter()
                    .filter(|e| e.incident_id == inc.id && e.kind.starts_episode())
                    .count() as i64,
            });
            inc.next_escalation_at = Some(lease_to);
        }
        Ok(out)
    }

    /// Whether the monitor is watched is a join this double has no tables for;
    /// the engine's own guard re-checks it before paging.
    async fn due_for_owed_page(
        &self,
        cutoff: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<OwedPage>> {
        let g = self.inner.lock();
        let mut due: Vec<OwedPage> = g
            .owed_pages
            .iter()
            .filter(|(_, at)| **at <= cutoff)
            .filter_map(|(id, at)| {
                let i = g.incidents.iter().find(|i| i.id == *id)?;
                (i.ended_at.is_none() && may_page(i)).then(|| OwedPage {
                    id: *id,
                    org: OrgId(Uuid::nil()),
                    owed_at: *at,
                })
            })
            .collect();
        due.sort_by_key(|o| o.owed_at);
        due.truncate(limit);
        Ok(due)
    }

    async fn requeue_owed_page(&self, _org: OrgId, id: Uuid, seen: DateTime<Utc>) -> Result<()> {
        if let Some(at) = self
            .inner
            .lock()
            .owed_pages
            .get_mut(&id)
            .filter(|at| **at == seen)
        {
            *at = Utc::now();
        }
        Ok(())
    }

    async fn claim_closing_notice(
        &self,
        _org: OrgId,
        id: Uuid,
        lease_secs: i64,
    ) -> Result<Option<DateTime<Utc>>> {
        let mut g = self.inner.lock();
        let now = Utc::now();
        let resolved = g
            .incidents
            .iter()
            .any(|i| i.id == id && i.state == IncidentState::Resolved);
        Ok(match g.closing_notices.get_mut(&id) {
            Some(at) if resolved && *at <= now => {
                *at = now + chrono::Duration::seconds(lease_secs.max(1));
                Some(*at)
            }
            _ => None,
        })
    }

    async fn due_closing_notices(
        &self,
        grace_secs: i64,
        window_secs: i64,
        lease_secs: i64,
        limit: usize,
    ) -> Result<DueClosingNotices> {
        let mut g = self.inner.lock();
        let now = Utc::now();
        let ripe_before = now - chrono::Duration::seconds(grace_secs.max(0));
        let ended_after = now - chrono::Duration::seconds(window_secs.max(1));
        let claim = now + chrono::Duration::seconds(lease_secs.max(1));
        let mut ripe: Vec<(Uuid, DateTime<Utc>)> = g
            .closing_notices
            .iter()
            .filter(|(_, at)| **at <= ripe_before)
            .map(|(id, at)| (*id, *at))
            .collect();
        ripe.sort_by_key(|(_, at)| *at);
        let mut due = DueClosingNotices::default();
        for (id, _) in ripe.into_iter().take(limit.max(1)) {
            let owed = g.incidents.iter().any(|i| {
                i.id == id
                    && i.state == IncidentState::Resolved
                    && i.ended_at.is_some_and(|ended| ended >= ended_after)
            });
            if owed {
                g.closing_notices.insert(id, claim);
                due.claimed.push(ClosingNotice {
                    id,
                    org: OrgId(Uuid::nil()),
                    claim,
                });
            } else {
                g.closing_notices.remove(&id);
                due.expired += 1;
            }
        }
        Ok(due)
    }

    async fn record_closing_notification(
        &self,
        n: NewIncidentNotification,
        claim: DateTime<Utc>,
        lease_secs: i64,
    ) -> Result<Option<(Uuid, DateTime<Utc>)>> {
        let mut g = self.inner.lock();
        let renewed = match g.closing_notices.get_mut(&n.incident_id) {
            Some(at) if *at == claim => {
                *at = Utc::now() + chrono::Duration::seconds(lease_secs.max(1));
                *at
            }
            _ => return Ok(None),
        };
        Ok(Some((push_notification(&mut g, n), renewed)))
    }

    async fn settle_closing_notice(
        &self,
        _org: OrgId,
        id: Uuid,
        claim: DateTime<Utc>,
    ) -> Result<()> {
        let mut g = self.inner.lock();
        if g.closing_notices.get(&id) == Some(&claim) {
            g.closing_notices.remove(&id);
        }
        Ok(())
    }

    // The reminder cadence depends on the per-target `renotify_interval_secs`,
    // which this single-tenant double doesn't hold (no targets table). The scan
    // is exercised against Postgres; engine tests drive the paging step directly.
    async fn due_for_renotify(
        &self,
        _now: DateTime<Utc>,
        _limit: usize,
    ) -> Result<Vec<DueIncident>> {
        Ok(Vec::new())
    }

    /// Whether a window still covers the target is a join this double has no
    /// tables for; the engine's own guard re-checks it before paging.
    async fn due_for_maintenance_release(&self, limit: usize) -> Result<Vec<DueIncident>> {
        let g = self.inner.lock();
        let held_at = |id: Uuid| {
            g.notifications
                .iter()
                .filter(|(_, n)| {
                    n.incident_id == id && n.channel_id.is_none() && n.transport == "maintenance"
                })
                .map(|(_, n)| n.created_at)
                .max()
        };
        let mut due: Vec<_> = g
            .incidents
            .iter()
            .filter(|i| {
                if i.state != IncidentState::Triggered
                    || i.target_id.is_none()
                    || i.recovering_since.is_some()
                {
                    return false;
                }
                let Some(at) = held_at(i.id) else {
                    return false;
                };
                !g.notifications
                    .iter()
                    .any(|(_, n)| n.incident_id == i.id && n.created_at > at)
            })
            .collect();
        due.sort_by_key(|i| held_at(i.id));
        Ok(due
            .into_iter()
            .take(limit)
            .map(|i| DueIncident {
                id: i.id,
                org: OrgId(Uuid::nil()),
                target_id: i.target_id,
                escalation_policy_id: i.escalation_policy_id,
                escalation_level: i.escalation_level,
                escalation_round: i.escalation_round,
            })
            .collect())
    }

    async fn due_for_flap_release(
        &self,
        now: DateTime<Utc>,
        hold: chrono::Duration,
        limit: usize,
    ) -> Result<Vec<DueIncident>> {
        let cutoff = now - hold;
        let g = self.inner.lock();
        Ok(g.incidents
            .iter()
            .filter(|i| {
                if i.state != IncidentState::Triggered
                    || i.monitor_deleted()
                    || i.recovering_since.is_some()
                {
                    return false;
                }
                let Some(held_at) = g
                    .notifications
                    .iter()
                    .filter(|(_, n)| {
                        n.incident_id == i.id && n.channel_id.is_none() && n.transport == "damped"
                    })
                    .map(|(_, n)| n.created_at)
                    .max()
                else {
                    return false;
                };
                held_at <= cutoff
                    && !g
                        .notifications
                        .iter()
                        .any(|(_, n)| n.incident_id == i.id && n.created_at > held_at)
            })
            .take(limit)
            .map(|i| DueIncident {
                id: i.id,
                org: OrgId(Uuid::nil()),
                target_id: i.target_id,
                escalation_policy_id: i.escalation_policy_id,
                escalation_level: i.escalation_level,
                escalation_round: i.escalation_round,
            })
            .collect())
    }

    async fn flapping_targets(
        &self,
        _org: OrgId,
        since: DateTime<Utc>,
        min_opens: u32,
    ) -> Result<std::collections::HashSet<Uuid>> {
        if min_opens == 0 {
            return Ok(Default::default());
        }
        let g = self.inner.lock();
        let mut counts: std::collections::HashMap<Uuid, u32> = Default::default();
        for i in g
            .incidents
            .iter()
            .filter(|i| i.started_at >= since && i.origin != IncidentOrigin::Manual)
        {
            if let Some(t) = i.target_id {
                *counts.entry(t).or_default() += 1;
            }
        }
        Ok(counts
            .into_iter()
            .filter(|(_, n)| *n >= min_opens)
            .map(|(t, _)| t)
            .collect())
    }

    async fn alert_opens_since(
        &self,
        _org: OrgId,
        source_ref: Uuid,
        dedup_key: &str,
        since: DateTime<Utc>,
    ) -> Result<u32> {
        let g = self.inner.lock();
        let n = g
            .incidents
            .iter()
            .filter(|i| {
                i.origin == IncidentOrigin::Alert
                    && i.alert.source_id() == Some(source_ref)
                    && i.alert.dedup_key.as_deref() == Some(dedup_key)
                    && i.started_at >= since
            })
            .count();
        Ok(u32::try_from(n).unwrap_or(u32::MAX))
    }

    async fn opens_since(&self, _org: OrgId, target_id: Uuid, since: DateTime<Utc>) -> Result<u32> {
        let g = self.inner.lock();
        let n = g
            .incidents
            .iter()
            .filter(|i| {
                i.target_id == Some(target_id)
                    && i.started_at >= since
                    && i.origin != IncidentOrigin::Manual
            })
            .count();
        Ok(u32::try_from(n).unwrap_or(u32::MAX))
    }
}
