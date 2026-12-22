//! Postgres [`IncidentOpsStore`]: the state machine, its activity log, and the
//! console read model. Every statement filters `org_id`, and transitions run
//! under a per-incident advisory lock.

use std::collections::HashMap;

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, Utc};
use futures::TryStreamExt;
use sqlx::{PgPool, Postgres, QueryBuilder};
use uuid::Uuid;

use crate::domain::{
    ActorType, CauseTally, IncidentAcknowledgement, IncidentCause, IncidentEvent,
    IncidentEventKind, IncidentMetrics, IncidentNotification, IncidentState, IncidentTransition,
    IncidentTrendBucket, MetricBucket, MonitorIncidentCount, NewIncidentNotification,
    NewManualIncident, NotificationOutcome, NotificationReason, OpsIncident, OrgId,
    PreviousIncidentWindow, StatusPageId, TrendStep, UserId,
};
use crate::error::Result;
use crate::storage::TimeRange;
use crate::storage::admin::NOT_HELD_PREDICATE;
use crate::storage::group_incidents::{self, BelowRule, GroupChange, GroupLock, lock_group_of};
use crate::storage::incidents::downtime_spans_with_deleted;
use crate::storage::locks::{advisory_xact_lock, incident_lock_key};

use super::{
    Acknowledged, Actor, ClaimedEscalation, ClosingNotice, DueClosingNotices, DueIncident,
    EPISODE_EVENT_KINDS, EmergencyAck, FanOut, FanOutKind, INCIDENT_DETAIL_ROW_CAP,
    IncidentOpsFilter, IncidentOpsStore, IncidentStateCounts, LifecycleOutcome, MonitorDowntime,
    OwedPage, PendingNotification, QUEUED_TAKEOVER_SECS, UpdateText, may_page_predicate,
    notify_needs_monitor, opening_update_message, pages_with_monitor, report_windows,
    status_page_required,
};

mod fan_out;
mod rows;
mod transition;

use fan_out::{
    Digest, ROUTE_STEP_DUE, SOURCE_WATCHED, UNGROUPED, arm_escalation_tx, cover_members,
    digest_due_sql, group_watched_sql, insert_notification, record_below_rule, take_digest,
};
use rows::{
    EventRow, NOTIF_COLS, NotifRow, OPS_COLS, OpsIncidentRow, row_to_event, row_to_notif,
    row_to_ops,
};
pub(crate) use transition::insert_event_tx;
pub(super) use transition::resolved_public_message;
pub use transition::{auto_resolve_in_tx, resolve_in_tx};
use transition::{record_incident_audit_tx, reopen_count_tx, resolve_sql, transition_tx};

pub struct PgIncidentOpsStore {
    pool: PgPool,
}

impl PgIncidentOpsStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

/// Point a monitor-less incident at exactly `pages`. A page outside `org`
/// is refused as unknown, so the answer never confirms another tenant's id.
async fn replace_status_pages_tx(
    conn: &mut sqlx::PgConnection,
    org: OrgId,
    id: Uuid,
    pages: &[Uuid],
) -> Result<Vec<Uuid>> {
    let mut wanted = pages.to_vec();
    wanted.sort_unstable();
    wanted.dedup();
    let known: i64 =
        sqlx::query_scalar("SELECT count(*) FROM status_pages WHERE org_id = $1 AND id = ANY($2)")
            .bind(org.0)
            .bind(&wanted)
            .fetch_one(&mut *conn)
            .await
            .map_err(|e| anyhow::anyhow!("check incident pages: {e}"))?;
    if known != wanted.len() as i64 {
        return Err(super::unknown_status_pages(
            wanted.len() - known.max(0) as usize,
        ));
    }
    // A page kept from before keeps its row, and with it the name a deleted
    // monitor had there.
    sqlx::query(
        "DELETE FROM incident_status_pages \
         WHERE org_id = $1 AND incident_id = $2 AND status_page_id <> ALL($3)",
    )
    .bind(org.0)
    .bind(id)
    .bind(&wanted)
    .execute(&mut *conn)
    .await
    .map_err(|e| anyhow::anyhow!("clear incident pages: {e}"))?;
    sqlx::query(
        "INSERT INTO incident_status_pages (org_id, incident_id, status_page_id) \
         SELECT $1, $2, unnest($3::uuid[]) \
         ON CONFLICT (incident_id, status_page_id) DO NOTHING",
    )
    .bind(org.0)
    .bind(id)
    .bind(&wanted)
    .execute(&mut *conn)
    .await
    .map_err(|e| anyhow::anyhow!("link incident pages: {e}"))?;
    Ok(wanted)
}

/// Names the pages in the audit row only when they are the incident's own;
/// a monitor's incident reaches pages through their components instead.
fn incident_audit_meta(mut meta: serde_json::Value, pages: &[Uuid]) -> serde_json::Value {
    if !pages.is_empty() {
        meta["status_page_ids"] = serde_json::json!(pages);
    }
    meta
}

/// A monitor's incident reaches pages through their components; a page that
/// kept it after the monitor left is history, not a page it was published to.
async fn status_pages_tx(conn: &mut sqlx::PgConnection, org: OrgId, id: Uuid) -> Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "SELECT isp.status_page_id FROM incident_status_pages isp \
         JOIN incidents i ON i.id = isp.incident_id AND i.org_id = isp.org_id \
         WHERE isp.org_id = $1 AND isp.incident_id = $2 AND i.target_id IS NULL \
         ORDER BY isp.status_page_id",
    )
    .bind(org.0)
    .bind(id)
    .fetch_all(&mut *conn)
    .await
    .map_err(|e| anyhow::anyhow!("incident pages: {e}").into())
}

/// A `%…%` `LIKE` pattern with the operator's wildcards neutralised, so a
/// literal `%` or `_` in the search box matches itself, not everything.
fn like_contains(s: &str) -> String {
    format!(
        "%{}%",
        s.replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    )
}

/// Closed by deleting its monitor, group or alert source: nothing was resolved.
const CLOSED_BY_DELETE: &str =
    "(closed_by_monitor_delete OR closed_by_group_delete OR closed_by_source_delete)";

/// An incident that counts as an outage of its own in the metrics: not a
/// member of a group incident, and not one that waited below its group's rule.
const OWN_OUTAGE: &str = "group_incident_id IS NULL AND group_waiting_since IS NULL";

/// Every monitor and group incident of `$1` opened since `$2` with the probe
/// error its cause is read from. A group incident stores no error of its own;
/// the first-started of its members that reached `down` stands for it, or of
/// all its members when none did, as a monitor's own incident keeps the error
/// recorded when it reached `down`. An `error` member ranks with a degraded
/// one: an error never escalates an incident either. A member with no recorded
/// error is passed over.
const CAUSE_ERRORS: &str = "SELECT i.id, CASE i.origin WHEN 'monitor' THEN i.error_sample ELSE ( \
         SELECT m.error_sample FROM incidents m \
         WHERE m.org_id = i.org_id AND m.group_incident_id = i.id \
           AND m.error_sample IS NOT NULL \
         ORDER BY (m.status_at_start = 'down') DESC, m.started_at, m.id \
         LIMIT 1) END AS error \
     FROM incidents i \
     WHERE i.org_id = $1 AND i.started_at >= $2 AND i.group_incident_id IS NULL \
       AND i.group_waiting_since IS NULL \
       AND i.origin IN ('monitor', 'group')";

/// Narrows a query already bound to its org.
fn push_filter(q: &mut QueryBuilder<'_, Postgres>, filter: &IncidentOpsFilter) {
    if let Some(state) = filter.state {
        q.push(" AND state = ").push_bind(state.as_db_str());
    }
    if let Some(severity) = filter.severity {
        q.push(" AND severity = ").push_bind(severity.as_db_str());
    }
    if let Some(assignee) = filter.assignee {
        q.push(" AND assigned_to = ").push_bind(assignee.0);
    }
    if let Some(query) = filter.query.as_deref().filter(|s| !s.is_empty()) {
        let like = like_contains(query);
        for (open, column) in [
            (" AND (", "title"),
            (" OR ", "target_name"),
            (" OR ", "group_name"),
        ] {
            q.push(open).push(column).push(" ILIKE ");
            q.push_bind(like.clone());
        }
        // The list leaves out member rows, so a member's name finds its group.
        q.push(
            " OR EXISTS (SELECT 1 FROM incidents m WHERE m.org_id = incidents.org_id \
             AND m.group_incident_id = incidents.id AND m.target_name ILIKE ",
        )
        .push_bind(like)
        .push("))");
    }
    if filter.top_level {
        q.push(" AND group_incident_id IS NULL");
    }
    if filter.own_outages {
        q.push(" AND ").push(OWN_OUTAGE);
    }
    if let Some(source) = filter.alert_source {
        q.push(" AND alert_source_ref = ").push_bind(source);
    }
    if let Some(monitor) = filter.monitor {
        q.push(" AND target_ref = ").push_bind(monitor);
    }
    if let Some(since) = filter.since {
        q.push(" AND started_at >= ").push_bind(since);
    }
    if let Some(ids) = &filter.ids {
        q.push(" AND id = ANY(").push_bind(ids.clone()).push(")");
    }
}

impl PgIncidentOpsStore {
    /// [`transition_tx`] in a transaction of its own.
    #[allow(clippy::too_many_arguments)]
    async fn transition(
        &self,
        org: OrgId,
        id: Uuid,
        transition: IncidentTransition,
        event_kind: IncidentEventKind,
        actor: Actor,
        note: Option<String>,
        update_sql: &str,
        public_resolution: Option<UpdateText>,
        expect_generation: Option<i64>,
    ) -> Result<Acknowledged> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| anyhow::anyhow!("begin: {e}"))?;
        let done = transition_tx(
            &mut tx,
            org,
            id,
            transition,
            event_kind,
            actor,
            note,
            update_sql,
            public_resolution,
            expect_generation,
        )
        .await?;
        tx.commit()
            .await
            .map_err(|e| anyhow::anyhow!("commit: {e}"))?;
        Ok(done)
    }

    async fn resolve_by(
        &self,
        org: OrgId,
        id: Uuid,
        transition: IncidentTransition,
        actor: Actor,
        note: Option<String>,
        expect_generation: Option<i64>,
    ) -> Result<LifecycleOutcome> {
        let sql = resolve_sql();
        let public_resolution = Some(resolved_public_message(note.as_deref()));
        self.transition(
            org,
            id,
            transition,
            IncidentEventKind::Resolved,
            actor,
            note,
            &sql,
            public_resolution,
            expect_generation,
        )
        .await
        .map(|a| a.outcome)
    }
}

#[async_trait]
impl IncidentOpsStore for PgIncidentOpsStore {
    async fn get(&self, org: OrgId, id: Uuid) -> Result<Option<OpsIncident>> {
        let sql = format!("SELECT {OPS_COLS} FROM incidents WHERE id = $1 AND org_id = $2");
        let row: Option<OpsIncidentRow> = sqlx::query_as(&sql)
            .bind(id)
            .bind(org.0)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| anyhow::anyhow!("get ops incident: {e}"))?;
        Ok(row.map(row_to_ops))
    }

    async fn group_members(
        &self,
        org: OrgId,
        group_incidents: &[Uuid],
        each: usize,
    ) -> Result<Vec<OpsIncident>> {
        let sql = format!(
            "SELECT {OPS_COLS} FROM ( \
                 SELECT *, row_number() OVER ( \
                     PARTITION BY group_incident_id ORDER BY group_member_seq) AS nth \
                 FROM incidents WHERE org_id = $1 AND group_incident_id = ANY($2) \
             ) m WHERE nth <= $3 ORDER BY group_incident_id, group_member_seq"
        );
        let rows: Vec<OpsIncidentRow> = sqlx::query_as(&sql)
            .bind(org.0)
            .bind(group_incidents)
            .bind(i64::try_from(each).unwrap_or(i64::MAX))
            .fetch_all(&self.pool)
            .await
            .map_err(|e| anyhow::anyhow!("group members: {e}"))?;
        Ok(rows.into_iter().map(row_to_ops).collect())
    }

    async fn list(&self, org: OrgId, filter: IncidentOpsFilter) -> Result<Vec<OpsIncident>> {
        let mut q = QueryBuilder::new(format!("SELECT {OPS_COLS} FROM incidents WHERE org_id = "));
        q.push_bind(org.0);
        push_filter(&mut q, &filter);
        q.push(" ORDER BY ")
            .push(filter.sort.order_sql())
            .push(" LIMIT ")
            .push_bind(filter.limit.unwrap_or(100).clamp(1, 1000) as i64)
            .push(" OFFSET ")
            .push_bind(filter.offset as i64);
        let rows: Vec<OpsIncidentRow> = q
            .build_query_as()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| anyhow::anyhow!("list ops incidents: {e}"))?;
        Ok(rows.into_iter().map(row_to_ops).collect())
    }

    async fn count(&self, org: OrgId, filter: &IncidentOpsFilter) -> Result<usize> {
        let mut q = QueryBuilder::new("SELECT count(*) FROM incidents WHERE org_id = ");
        q.push_bind(org.0);
        push_filter(&mut q, filter);
        let n: i64 = q
            .build_query_scalar()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| anyhow::anyhow!("count ops incidents: {e}"))?;
        Ok(n.max(0) as usize)
    }

    async fn counts_by_state(
        &self,
        org: OrgId,
        filter: &IncidentOpsFilter,
    ) -> Result<IncidentStateCounts> {
        let any_state = IncidentOpsFilter {
            state: None,
            ..filter.clone()
        };
        let mut q = QueryBuilder::new("SELECT state, count(*) FROM incidents WHERE org_id = ");
        q.push_bind(org.0);
        push_filter(&mut q, &any_state);
        q.push(" GROUP BY state");
        let rows: Vec<(String, i64)> = q
            .build_query_as()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| anyhow::anyhow!("counts_by_state: {e}"))?;
        let mut c = IncidentStateCounts::default();
        for (state, n) in rows {
            let n = n.max(0) as usize;
            match IncidentState::from_db_str(&state) {
                IncidentState::Triggered => c.triggered = n,
                IncidentState::Acknowledged => c.acknowledged = n,
                IncidentState::Resolved => c.resolved = n,
            }
        }
        Ok(c)
    }

    async fn metrics(&self, org: OrgId, window_days: u32) -> Result<IncidentMetrics> {
        let now = Utc::now();
        let (previous, current) = report_windows(now, window_days);
        let since = current.from;

        #[derive(sqlx::FromRow)]
        struct Scalars {
            total: i64,
            acknowledged: i64,
            mtta: Option<f64>,
            mtta_median: Option<f64>,
            mtta_max: Option<f64>,
            mtta_max_id: Option<Uuid>,
            mttr: Option<f64>,
            mttr_median: Option<f64>,
            mttr_max: Option<f64>,
            mttr_max_id: Option<Uuid>,
            auto_resolved: i64,
            human_resolved: i64,
            closed_with_monitor: i64,
        }
        // A group incident counts once for its members, which are left out,
        // as is one that waited below its group's rule. A member a group
        // delete detached counts, but its time to that point was the group's
        // outage.
        let s: Scalars = sqlx::query_as(&format!(
            "SELECT count(*) AS total, \
                 count(ack_secs) AS acknowledged, \
                 avg(ack_secs) AS mtta, \
                 percentile_cont(0.5) WITHIN GROUP (ORDER BY ack_secs) AS mtta_median, \
                 max(ack_secs) AS mtta_max, \
                 (array_agg(id ORDER BY ack_secs DESC, id) \
                     FILTER (WHERE ack_secs IS NOT NULL))[1] AS mtta_max_id, \
                 avg(resolve_secs) AS mttr, \
                 percentile_cont(0.5) WITHIN GROUP (ORDER BY resolve_secs) AS mttr_median, \
                 max(resolve_secs) AS mttr_max, \
                 (array_agg(id ORDER BY resolve_secs DESC, id) \
                     FILTER (WHERE resolve_secs IS NOT NULL))[1] AS mttr_max_id, \
                 count(*) FILTER (WHERE state = 'resolved' AND resolved_by IS NULL \
                     AND NOT {deleted}) AS auto_resolved, \
                 count(*) FILTER (WHERE state = 'resolved' AND resolved_by IS NOT NULL \
                     AND NOT {deleted}) AS human_resolved, \
                 count(*) FILTER (WHERE {deleted}) AS closed_with_monitor \
             FROM (SELECT *, \
                     CASE WHEN detached_at IS NULL THEN \
                         extract(epoch FROM (acknowledged_at - started_at))::float8 \
                     END AS ack_secs, \
                     CASE WHEN detached_at IS NULL AND NOT {deleted} THEN \
                         extract(epoch FROM (ended_at - started_at))::float8 \
                     END AS resolve_secs \
                 FROM incidents \
                 WHERE org_id = $1 AND started_at >= $2 AND {OWN_OUTAGE}) i",
            deleted = CLOSED_BY_DELETE,
        ))
        .bind(org.0)
        .bind(since)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("incident metrics scalars: {e}"))?;

        let bucket = |sql: &str| {
            let sql = sql.to_string();
            async move {
                let rows: Vec<(String, i64)> = sqlx::query_as(&sql)
                    .bind(org.0)
                    .bind(since)
                    .fetch_all(&self.pool)
                    .await
                    .map_err(|e| anyhow::anyhow!("incident metrics bucket: {e}"))?;
                Ok::<_, anyhow::Error>(MetricBucket::ranked(
                    rows.into_iter()
                        .map(|(key, count)| (key, count.max(0) as u64)),
                ))
            }
        };
        let by_severity = bucket(&format!(
            "SELECT severity, count(*) FROM incidents \
             WHERE org_id = $1 AND started_at >= $2 AND {OWN_OUTAGE} \
             GROUP BY severity"
        ))
        .await?;
        let by_state = bucket(&format!(
            "SELECT state, count(*) FROM incidents \
             WHERE org_id = $1 AND started_at >= $2 AND {OWN_OUTAGE} \
             GROUP BY state"
        ))
        .await?;
        // Added up as they stream in, so the app never buffers every distinct
        // error.
        let by_cause = {
            let mut causes = CauseTally::default();
            let sql = format!(
                "SELECT error, count(*) FROM ({CAUSE_ERRORS}) causes \
                 WHERE error IS NOT NULL GROUP BY error"
            );
            let mut rows = sqlx::query_as::<_, (String, i64)>(&sql)
                .bind(org.0)
                .bind(since)
                .fetch(&self.pool);
            while let Some((error, count)) = rows
                .try_next()
                .await
                .map_err(|e| anyhow::anyhow!("incident metrics causes: {e}"))?
            {
                causes.add(&error, count.max(0) as u64);
            }
            causes.into_buckets()
        };

        let step = TrendStep::for_window(window_days);
        let opened: Vec<(NaiveDate, i64)> = sqlx::query_as(&format!(
            "SELECT date_trunc($3, started_at AT TIME ZONE 'UTC')::date, count(*) FROM incidents \
             WHERE org_id = $1 AND started_at >= $2 AND {OWN_OUTAGE} GROUP BY 1"
        ))
        .bind(org.0)
        .bind(since)
        .bind(step.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("incident metrics trend: {e}"))?;
        let opened = opened
            .into_iter()
            .map(|(start, count)| (start, count.max(0) as u64))
            .collect();

        let (existed, previous_total): (Option<bool>, i64) = sqlx::query_as(&format!(
            "SELECT (SELECT created_at <= $2 FROM organizations WHERE id = $1), count(*) \
             FROM incidents \
             WHERE org_id = $1 AND started_at >= $2 AND started_at < $3 AND {OWN_OUTAGE}"
        ))
        .bind(org.0)
        .bind(previous.from)
        .bind(previous.to)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("incident metrics previous window: {e}"))?;

        let both = TimeRange {
            from: previous.from,
            to: current.to,
        };
        let spans = downtime_spans_with_deleted(&self.pool, org, both).await?;
        let downtime = MonitorDowntime::over(&spans, current);

        // Grouped by the monitor's kept id, so two deleted monitors that shared
        // a name stay two rows.
        let monitors: Vec<(Option<Uuid>, Uuid, String, i64)> = sqlx::query_as(
            "SELECT target_id, target_ref, target_name, count(*) FILTER (WHERE started_at >= $2) \
             FROM incidents \
             WHERE org_id = $1 AND target_ref IS NOT NULL \
                 AND (started_at >= $2 OR ended_at IS NULL OR ended_at >= $2) \
             GROUP BY target_ref, target_id, target_name",
        )
        .bind(org.0)
        .bind(since)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("incident metrics monitors: {e}"))?;
        let monitors: Vec<MonitorIncidentCount> = monitors
            .into_iter()
            .map(
                |(target_id, target_ref, name, count)| MonitorIncidentCount {
                    target_id,
                    target_ref,
                    name,
                    count: count.max(0) as u64,
                    downtime_secs: downtime.of(target_ref),
                },
            )
            .collect();

        Ok(IncidentMetrics {
            window_days,
            total: s.total.max(0) as u64,
            mtta_secs: s.mtta,
            mtta_median_secs: s.mtta_median,
            mtta_max_secs: s.mtta_max,
            mtta_max_incident_id: s.mtta_max_id,
            acknowledged: s.acknowledged.max(0) as u64,
            mttr_secs: s.mttr,
            mttr_median_secs: s.mttr_median,
            mttr_max_secs: s.mttr_max,
            mttr_max_incident_id: s.mttr_max_id,
            downtime_secs: downtime.total(),
            previous: (existed == Some(true)).then(|| PreviousIncidentWindow {
                total: previous_total.max(0) as u64,
                downtime_secs: MonitorDowntime::over(&spans, previous).total(),
            }),
            trend_step: step,
            trend: IncidentTrendBucket::series(step, since, now, &opened),
            by_severity,
            by_state,
            by_cause,
            auto_resolved: s.auto_resolved.max(0) as u64,
            human_resolved: s.human_resolved.max(0) as u64,
            closed_with_monitor: s.closed_with_monitor.max(0) as u64,
            top_monitors: MonitorIncidentCount::noisiest(&monitors),
            top_monitors_by_downtime: MonitorIncidentCount::longest_down(&monitors),
        })
    }

    async fn ids_by_cause(
        &self,
        org: OrgId,
        since: DateTime<Utc>,
        cause: IncidentCause,
    ) -> Result<Vec<Uuid>> {
        let sql = format!("SELECT id, error FROM ({CAUSE_ERRORS}) causes WHERE error IS NOT NULL");
        let mut rows = sqlx::query_as::<_, (Uuid, String)>(&sql)
            .bind(org.0)
            .bind(since)
            .fetch(&self.pool);
        let mut ids = Vec::new();
        while let Some((id, error)) = rows
            .try_next()
            .await
            .map_err(|e| anyhow::anyhow!("incidents by cause: {e}"))?
        {
            if IncidentCause::of(&error) == cause {
                ids.push(id);
            }
        }
        Ok(ids)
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
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| anyhow::anyhow!("begin: {e}"))?;
        // status_at_start is a non-null column shared with monitor-opened
        // incidents; a declared incident has no check status, so it records the
        // declared problem as 'down'.
        // A target-bound declare conflicts only with another open declaration;
        // DO NOTHING yields no row → 409, not a 500.
        let sql = format!(
            "INSERT INTO incidents \
                (org_id, target_id, started_at, status_at_start, origin, state, \
                 severity, urgency, title, visibility, paging_enabled, counts_as_downtime, \
                 page_owed_at) \
             VALUES ($1, $2, now(), 'down', 'manual', 'triggered', $3, $4, $5, 'internal', $6, $7, \
                     CASE WHEN $6 AND $2::uuid IS NOT NULL THEN now() END) \
             ON CONFLICT (org_id, target_id) WHERE ended_at IS NULL AND origin = 'manual' \
             DO NOTHING \
             RETURNING {OPS_COLS}"
        );
        let row: Option<OpsIncidentRow> = sqlx::query_as(&sql)
            .bind(org.0)
            .bind(new.target_id)
            .bind(new.severity.as_db_str())
            .bind(new.urgency.as_db_str())
            .bind(new.title)
            .bind(new.notify)
            .bind(new.counts_as_downtime)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| anyhow::anyhow!("declare incident: {e}"))?;
        let row = row.ok_or_else(|| {
            crate::error::AppError::conflict(
                crate::error::codes::INCIDENT_ALREADY_OPEN,
                "this monitor already has an open incident",
            )
        })?;
        let id = row.id;
        let pages = replace_status_pages_tx(&mut tx, org, id, &new.status_page_ids).await?;
        insert_event_tx(&mut tx, org, id, IncidentEventKind::Triggered, actor, None).await?;
        record_incident_audit_tx(
            &mut tx,
            org,
            actor,
            "incident.declared",
            incident_audit_meta(
                serde_json::json!({
                    "incident_id": id,
                    "target_id": row.target_id,
                    "severity": row.severity,
                    "urgency": row.urgency,
                }),
                &pages,
            ),
        )
        .await?;
        tx.commit()
            .await
            .map_err(|e| anyhow::anyhow!("commit: {e}"))?;
        Ok(row_to_ops(row))
    }

    async fn acknowledge(
        &self,
        org: OrgId,
        id: Uuid,
        actor: Actor,
        note: Option<String>,
        expect_generation: Option<i64>,
    ) -> Result<Acknowledged> {
        // COALESCE preserves the first acker + ack time on a re-ack (the state
        // machine treats Acknowledged→Acknowledged as idempotent), so MTTA and
        // on-call attribution reflect who actually took the page first.
        let sql = format!(
            "UPDATE incidents \
             SET state = 'acknowledged', \
                 acknowledged_at = COALESCE(acknowledged_at, now()), \
                 acknowledged_by = COALESCE(acknowledged_by, $3), \
                 next_escalation_at = NULL, updated_at = now() \
             WHERE id = $1 AND org_id = $2 RETURNING {OPS_COLS}"
        );
        self.transition(
            org,
            id,
            IncidentTransition::Acknowledge,
            IncidentEventKind::Acknowledged,
            actor,
            note,
            &sql,
            None,
            expect_generation,
        )
        .await
    }

    async fn generation(&self, org: OrgId, id: Uuid) -> Result<Option<i64>> {
        let row: Option<(i64,)> = sqlx::query_as(&format!(
            "SELECT (SELECT count(*) FROM incident_events e \
                     WHERE e.incident_id = i.id AND e.org_id = i.org_id \
                       AND e.kind IN {EPISODE_EVENT_KINDS}) \
             FROM incidents i WHERE i.id = $1 AND i.org_id = $2"
        ))
        .bind(id)
        .bind(org.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("incident generation: {e}"))?;
        Ok(row.map(|(n,)| n))
    }

    async fn resolve(
        &self,
        org: OrgId,
        id: Uuid,
        actor: Actor,
        note: Option<String>,
    ) -> Result<LifecycleOutcome> {
        self.resolve_by(org, id, IncidentTransition::Resolve, actor, note, None)
            .await
    }

    async fn resolve_episode(
        &self,
        org: OrgId,
        id: Uuid,
        actor: Actor,
        episode: i64,
    ) -> Result<LifecycleOutcome> {
        self.resolve_by(
            org,
            id,
            IncidentTransition::ResolveOpen,
            actor,
            None,
            Some(episode),
        )
        .await
    }

    async fn auto_resolve(&self, org: OrgId, id: Uuid) -> Result<LifecycleOutcome> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| anyhow::anyhow!("begin: {e}"))?;
        let outcome = auto_resolve_in_tx(&mut tx, org, id).await?;
        tx.commit()
            .await
            .map_err(|e| anyhow::anyhow!("commit: {e}"))?;
        Ok(outcome)
    }

    async fn reopen(
        &self,
        org: OrgId,
        id: Uuid,
        actor: Actor,
        note: Option<String>,
    ) -> Result<LifecycleOutcome> {
        // Reopen does not use the actor's user id in the row, but the shared
        // `transition` helper always binds it as $3 (ack/resolve do use it), so
        // the predicate references $3 as a deliberate no-op to keep the bound
        // parameter count in step with the statement. An incident running again
        // no longer owes the notice that it ended, and owes its first page
        // anew if it may page. One that waited below its group's rule is
        // judged again by its route step. One reopened on a monitor
        // paused since it closed is paused from that close: the checks had
        // cleared it, then nothing checked it.
        let sql = format!(
            "UPDATE incidents \
             SET state = 'triggered', ended_at = NULL, duration_secs = NULL, resolved_by = NULL, \
                 acknowledged_at = NULL, acknowledged_by = NULL, \
                 escalation_level = 0, escalation_round = 0, renotify_count = 0, \
                 closing_notice_at = NULL, resolved_at = NULL, recovering_since = NULL, \
                 group_waiting_since = NULL, below_rule_owed_at = NULL, unconfirmed_since = NULL, \
                 page_owed_at = CASE WHEN {may_page} THEN now() END, \
                 paused_since = CASE WHEN paused_since IS NULL AND origin = 'monitor' AND EXISTS ( \
                     SELECT 1 FROM targets t \
                     WHERE t.id = incidents.target_id AND t.org_id = incidents.org_id AND NOT t.enabled \
                 ) THEN ended_at ELSE paused_since END, \
                 updated_at = now() \
             WHERE id = $1 AND org_id = $2 AND ($3::uuid IS NULL OR true) RETURNING {OPS_COLS}",
            may_page = may_page_predicate!("incidents"),
        );
        self.transition(
            org,
            id,
            IncidentTransition::Reopen,
            IncidentEventKind::Reopened,
            actor,
            note,
            &sql,
            None,
            None,
        )
        .await
        .map(|a| a.outcome)
    }

    async fn assign(
        &self,
        org: OrgId,
        id: Uuid,
        assignee: Option<UserId>,
        actor: Actor,
    ) -> Result<Option<OpsIncident>> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| anyhow::anyhow!("begin: {e}"))?;
        // The assignee must belong to this org — the FK only proves the user
        // exists globally, so without this an org could pin (and the 200-vs-error
        // result would probe for) a user from another tenant.
        if let Some(uid) = assignee {
            let member: Option<Uuid> = sqlx::query_scalar(
                "SELECT user_id FROM memberships WHERE user_id = $1 AND org_id = $2",
            )
            .bind(uid.0)
            .bind(org.0)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| anyhow::anyhow!("validate assignee membership: {e}"))?;
            if member.is_none() {
                return Err(crate::error::AppError::unprocessable(
                    crate::error::codes::ASSIGNEE_NOT_MEMBER,
                    "assignee is not a member of this organization",
                ));
            }
        }
        let sql = format!(
            "UPDATE incidents SET assigned_to = $3, updated_at = now() \
             WHERE id = $1 AND org_id = $2 RETURNING {OPS_COLS}"
        );
        let row: Option<OpsIncidentRow> = sqlx::query_as(&sql)
            .bind(id)
            .bind(org.0)
            .bind(assignee)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| anyhow::anyhow!("assign incident: {e}"))?;
        let Some(row) = row else {
            return Ok(None);
        };
        let kind = if assignee.is_some() {
            IncidentEventKind::Assigned
        } else {
            IncidentEventKind::Unassigned
        };
        insert_event_tx(&mut tx, org, id, kind, actor, None).await?;
        tx.commit()
            .await
            .map_err(|e| anyhow::anyhow!("commit: {e}"))?;
        Ok(Some(row_to_ops(row)))
    }

    async fn publish(
        &self,
        org: OrgId,
        id: Uuid,
        public_title: Option<String>,
        public_description: Option<String>,
        status_page_ids: Option<Vec<Uuid>>,
        actor: Actor,
    ) -> Result<Option<OpsIncident>> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| anyhow::anyhow!("begin: {e}"))?;
        // Lock the row and read the pre-publish visibility so the opening
        // update below only fires on an internal->public transition, not on a
        // re-publish.
        let prior: Option<(String, Option<Uuid>, bool, bool)> = sqlx::query_as(
            "SELECT visibility, target_id, \
                    origin = 'monitor' AND target_id IS NULL AND target_name IS NOT NULL, \
                    origin = 'group' \
             FROM incidents WHERE id = $1 AND org_id = $2 FOR UPDATE",
        )
        .bind(id)
        .bind(org.0)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| anyhow::anyhow!("publish lock: {e}"))?;
        let Some((prior_visibility, target_id, ended_with_monitor, is_group)) = prior else {
            return Ok(None);
        };
        if is_group {
            return Err(super::group_incident_internal());
        }
        let pages = if target_id.is_none() {
            // No other page ever carried the deleted monitor, and none would
            // know what to call it.
            if ended_with_monitor && let Some(wanted) = &status_page_ids {
                let shown = status_pages_tx(&mut tx, org, id).await?;
                if wanted.iter().any(|p| !shown.contains(p)) {
                    return Err(super::pages_beyond_deleted_monitor());
                }
            }
            let pages = match &status_page_ids {
                Some(pages) => replace_status_pages_tx(&mut tx, org, id, pages).await?,
                None => status_pages_tx(&mut tx, org, id).await?,
            };
            if pages.is_empty() {
                return Err(if ended_with_monitor {
                    super::pages_beyond_deleted_monitor()
                } else {
                    status_page_required()
                });
            }
            pages
        } else if status_page_ids.is_some_and(|p| !p.is_empty()) {
            return Err(pages_with_monitor());
        } else {
            Vec::new()
        };
        let opening_message =
            opening_update_message(public_title.as_deref(), public_description.as_deref());
        // A provided narration field overwrites; an omitted one keeps the stored
        // copy (clearing is the narration patch endpoint's job, not publish's).
        let sql = format!(
            "UPDATE incidents \
             SET visibility = 'public', \
                 public_title = CASE WHEN $3::bool THEN $4 ELSE public_title END, \
                 public_description = CASE WHEN $5::bool THEN $6 ELSE public_description END, \
                 updated_at = now() \
             WHERE id = $1 AND org_id = $2 RETURNING {OPS_COLS}"
        );
        let row: Option<OpsIncidentRow> = sqlx::query_as(&sql)
            .bind(id)
            .bind(org.0)
            .bind(public_title.is_some())
            .bind(public_title)
            .bind(public_description.is_some())
            .bind(public_description)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| anyhow::anyhow!("publish incident: {e}"))?;
        let Some(row) = row else { return Ok(None) };
        insert_event_tx(&mut tx, org, id, IncidentEventKind::Published, actor, None).await?;
        record_incident_audit_tx(
            &mut tx,
            org,
            actor,
            "incident.published",
            incident_audit_meta(
                serde_json::json!({ "incident_id": id, "target_id": row.target_id }),
                &pages,
            ),
        )
        .await?;
        // On the first publish of a still-active incident, post an opening
        // update unless the operator already narrated one, so subscriber
        // fan-out has a row to send. A retro-published, already-resolved
        // incident gets no "investigating" blast.
        if prior_visibility == "internal" && row.state != "resolved" {
            let has_update: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM incident_updates WHERE incident_id = $1 AND org_id = $2)",
            )
            .bind(id)
            .bind(org.0)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| anyhow::anyhow!("publish update check: {e}"))?;
            if !has_update {
                let author = actor
                    .user_id()
                    .map(|u| u.0.to_string())
                    .unwrap_or_else(|| "system".to_string());
                sqlx::query(
                    "INSERT INTO incident_updates \
                         (org_id, incident_id, phase, message, author, generated) \
                     VALUES ($1, $2, 'investigating', $3, $4, $5)",
                )
                .bind(org.0)
                .bind(id)
                .bind(opening_message.message)
                .bind(author)
                .bind(opening_message.generated)
                .execute(&mut *tx)
                .await
                .map_err(|e| anyhow::anyhow!("publish opening update: {e}"))?;
            }
        }
        tx.commit()
            .await
            .map_err(|e| anyhow::anyhow!("commit: {e}"))?;
        Ok(Some(row_to_ops(row)))
    }

    async fn status_pages(&self, org: OrgId, id: Uuid) -> Result<Vec<Uuid>> {
        let mut conn = self
            .pool
            .acquire()
            .await
            .map_err(|e| anyhow::anyhow!("acquire: {e}"))?;
        status_pages_tx(&mut conn, org, id).await
    }

    async fn kept_on_pages(&self, org: OrgId, id: Uuid) -> Result<Vec<StatusPageId>> {
        sqlx::query_scalar(
            "SELECT status_page_id FROM incident_status_pages \
             WHERE org_id = $1 AND incident_id = $2 ORDER BY status_page_id",
        )
        .bind(org.0)
        .bind(id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("kept pages: {e}").into())
    }

    async fn closed_with_monitors(&self, org: OrgId, monitors: &[Uuid]) -> Result<Vec<Uuid>> {
        // A group incident whose last member down left with its monitor
        // closed in the same delete.
        sqlx::query_scalar(
            "SELECT id FROM incidents i \
             WHERE org_id = $1 AND closed_by_monitor_delete AND ( \
                 (target_ref = ANY($2) AND target_id IS NULL) \
                 OR (origin = 'group' AND EXISTS ( \
                     SELECT 1 FROM incidents m \
                     WHERE m.org_id = i.org_id AND m.group_incident_id = i.id \
                       AND m.target_ref = ANY($2))))",
        )
        .bind(org.0)
        .bind(monitors)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("incidents closed with monitors: {e}").into())
    }

    async fn unpublish(&self, org: OrgId, id: Uuid, actor: Actor) -> Result<Option<OpsIncident>> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| anyhow::anyhow!("begin: {e}"))?;
        let sql = format!(
            "UPDATE incidents SET visibility = 'internal', updated_at = now() \
             WHERE id = $1 AND org_id = $2 RETURNING {OPS_COLS}"
        );
        let row: Option<OpsIncidentRow> = sqlx::query_as(&sql)
            .bind(id)
            .bind(org.0)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| anyhow::anyhow!("unpublish incident: {e}"))?;
        let Some(row) = row else { return Ok(None) };
        insert_event_tx(
            &mut tx,
            org,
            id,
            IncidentEventKind::Unpublished,
            actor,
            None,
        )
        .await?;
        record_incident_audit_tx(
            &mut tx,
            org,
            actor,
            "incident.unpublished",
            serde_json::json!({ "incident_id": id, "target_id": row.target_id }),
        )
        .await?;
        tx.commit()
            .await
            .map_err(|e| anyhow::anyhow!("commit: {e}"))?;
        Ok(Some(row_to_ops(row)))
    }

    async fn add_note(
        &self,
        org: OrgId,
        id: Uuid,
        actor: Actor,
        message: String,
    ) -> Result<Option<IncidentEvent>> {
        // SELECT-guarded INSERT: appending to another tenant's incident (or a
        // missing one) yields a clean no-op rather than an orphan event.
        let row: Option<EventRow> = sqlx::query_as(
            r#"INSERT INTO incident_events (org_id, incident_id, kind, actor_type, actor_id, message)
               SELECT i.org_id, $1, 'note', $2, $3, $4
               FROM incidents i WHERE i.id = $1 AND i.org_id = $5
               RETURNING id, incident_id, occurred_at, kind, actor_type, actor_id, detail, message"#,
        )
        .bind(id)
        .bind(actor.actor_type().as_db_str())
        .bind(actor.user_id())
        .bind(message)
        .bind(org.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("add_note: {e}"))?;
        Ok(row.map(row_to_event))
    }

    async fn timeline(&self, org: OrgId, id: Uuid) -> Result<Vec<IncidentEvent>> {
        let rows: Vec<EventRow> = sqlx::query_as(
            r#"SELECT id, incident_id, occurred_at, kind, actor_type, actor_id, detail, message
               FROM incident_events
               WHERE incident_id = $1 AND org_id = $2
               ORDER BY occurred_at ASC LIMIT $3"#,
        )
        .bind(id)
        .bind(org.0)
        .bind(INCIDENT_DETAIL_ROW_CAP)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("incident timeline: {e}"))?;
        Ok(rows.into_iter().map(row_to_event).collect())
    }

    async fn states(&self, org: OrgId, ids: &[Uuid]) -> Result<HashMap<Uuid, IncidentState>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows: Vec<(Uuid, String)> =
            sqlx::query_as("SELECT id, state FROM incidents WHERE org_id = $1 AND id = ANY($2)")
                .bind(org.0)
                .bind(ids)
                .fetch_all(&self.pool)
                .await
                .map_err(|e| anyhow::anyhow!("incident states: {e}"))?;
        Ok(rows
            .into_iter()
            .map(|(id, state)| (id, IncidentState::from_db_str(&state)))
            .collect())
    }

    async fn acknowledgements(
        &self,
        org: OrgId,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<IncidentAcknowledgement>>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        // Rows are stamped at insert, under the incident lock, so their order
        // is the order the acknowledgements landed and the credited one leads.
        let rows: Vec<(Uuid, String, Option<Uuid>, bool, DateTime<Utc>)> =
            sqlx::query_as(&format!(
                "WITH current AS ( \
                 SELECT i.id, (SELECT count(*) FROM incident_events r \
                               WHERE r.incident_id = i.id AND r.org_id = i.org_id \
                                 AND r.kind IN {EPISODE_EVENT_KINDS}) AS episode \
                 FROM incidents i WHERE i.org_id = $1 AND i.id = ANY($2)) \
             SELECT a.incident_id, a.actor_type, a.actor_id, a.anonymous, a.acknowledged_at \
             FROM incident_acknowledgements a \
             JOIN current c ON c.id = a.incident_id AND c.episode = a.episode \
             WHERE a.org_id = $1 \
             ORDER BY a.acknowledged_at, a.id"
            ))
            .bind(org.0)
            .bind(ids)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| anyhow::anyhow!("list acknowledgements: {e}"))?;
        let mut out: HashMap<Uuid, Vec<IncidentAcknowledgement>> = HashMap::new();
        for (incident_id, actor_type, actor_id, anonymous, at) in rows {
            out.entry(incident_id)
                .or_default()
                .push(IncidentAcknowledgement {
                    incident_id,
                    actor_type: ActorType::from_db_str(&actor_type),
                    actor_id: actor_id.map(UserId),
                    anonymous,
                    at,
                });
        }
        Ok(out)
    }

    async fn append_event(
        &self,
        org: OrgId,
        id: Uuid,
        kind: IncidentEventKind,
        actor: Actor,
        message: Option<String>,
    ) -> Result<()> {
        // SELECT-guarded so an event can't be appended to another tenant's (or
        // a missing) incident.
        sqlx::query(
            r#"INSERT INTO incident_events (org_id, incident_id, kind, actor_type, actor_id, message)
               SELECT i.org_id, $1, $2, $3, $4, $5
               FROM incidents i WHERE i.id = $1 AND i.org_id = $6"#,
        )
        .bind(id)
        .bind(kind.as_db_str())
        .bind(actor.actor_type().as_db_str())
        .bind(actor.user_id())
        .bind(message)
        .bind(org.0)
        .execute(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("append incident_event: {e}"))?;
        Ok(())
    }

    async fn notifications_for(&self, org: OrgId, id: Uuid) -> Result<Vec<IncidentNotification>> {
        let sql = format!(
            "SELECT {NOTIF_COLS} FROM incident_notifications \
             WHERE incident_id = $1 AND org_id = $2 ORDER BY created_at ASC"
        );
        let rows: Vec<NotifRow> = sqlx::query_as(&sql)
            .bind(id)
            .bind(org.0)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| anyhow::anyhow!("notifications_for: {e}"))?;
        Ok(rows.into_iter().filter_map(row_to_notif).collect())
    }

    async fn record_notification(&self, n: NewIncidentNotification) -> Result<Uuid> {
        insert_notification(&self.pool, n).await
    }

    async fn record_fan_out(&self, f: FanOut) -> Result<Option<Vec<Uuid>>> {
        if matches!(f.kind, FanOutKind::BelowRule) {
            return record_below_rule(&self.pool, f).await;
        }
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| anyhow::anyhow!("begin: {e}"))?;
        // A group page names its members under the group's lock.
        let group = match lock_group_of(&mut tx, f.org, f.incident_id).await? {
            GroupLock::Gone => return Ok(None),
            GroupLock::Held => Some(()),
            GroupLock::NotGroup => None,
        };
        // The lifecycle transitions' lock and order, so a reopen and a page
        // serialise and each reads what the other committed.
        advisory_xact_lock(&mut *tx, &incident_lock_key(f.incident_id))
            .await
            .map_err(|e| anyhow::anyhow!("incident lock: {e}"))?;
        let pageable: Option<(bool,)> = sqlx::query_as(concat!(
            "SELECT page_owed_at IS NOT NULL FROM incidents \
             WHERE id = $1 AND org_id = $2 AND ",
            may_page_predicate!("incidents"),
            " AND state <> 'resolved' FOR UPDATE"
        ))
        .bind(f.incident_id)
        .bind(f.org.0)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| anyhow::anyhow!("lock incident for fan-out: {e}"))?;
        let Some((owed,)) = pageable else {
            return Ok(None);
        };
        if reopen_count_tx(&mut tx, f.org, f.incident_id).await? != f.episode {
            return Ok(None);
        }
        let mut digest = None;
        let settled =
            match f.kind {
                FanOutKind::Opening(arm) => {
                    if !owed {
                        return Ok(None);
                    }
                    sqlx::query(
                        "UPDATE incidents SET page_owed_at = NULL, updated_at = now() \
                     WHERE id = $1 AND org_id = $2",
                    )
                    .bind(f.incident_id)
                    .bind(f.org.0)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| anyhow::anyhow!("settle owed page: {e}"))?;
                    // A row of the episode already there was recorded by a build
                    // that does not settle what is owed, as one still running
                    // beside this one during a deploy: the page went out, so
                    // settle it and record nothing.
                    let recorded: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM incident_notifications \
                     WHERE incident_id = $1 AND org_id = $2 AND episode = $3)",
                    )
                    .bind(f.incident_id)
                    .bind(f.org.0)
                    .bind(f.episode)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(|e| anyhow::anyhow!("episode already paged: {e}"))?;
                    if recorded {
                        tx.commit()
                            .await
                            .map_err(|e| anyhow::anyhow!("commit: {e}"))?;
                        return Ok(None);
                    }
                    arm_escalation_tx(&mut tx, f.org, f.incident_id, arm).await?;
                    true
                }
                // Only an opening makes a hold, and it settles what is owed, so a
                // hold met by an owed page is a past episode's: the page owed now
                // is the one to send.
                FanOutKind::Release(arm) => {
                    if owed {
                        return Ok(None);
                    }
                    arm_escalation_tx(&mut tx, f.org, f.incident_id, arm).await?;
                    true
                }
                FanOutKind::Rung {
                    claim,
                    level,
                    round,
                    next_at,
                } => {
                    sqlx::query(
                        "UPDATE incidents \
                 SET escalation_level = $3, escalation_round = $4, \
                     next_escalation_at = $5, updated_at = now() \
                 WHERE id = $1 AND org_id = $2 AND state = 'triggered' \
                     AND recovering_since IS NULL AND next_escalation_at = $6",
                    )
                    .bind(f.incident_id)
                    .bind(f.org.0)
                    .bind(level)
                    .bind(round)
                    .bind(next_at)
                    .bind(claim)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| anyhow::anyhow!("advance escalation: {e}"))?
                    .rows_affected()
                        > 0
                }
                // Recorded above, by its own rules.
                FanOutKind::BelowRule => false,
                FanOutKind::MemberDigest => {
                    if group.is_none() {
                        return Ok(None);
                    }
                    let Some(range) = take_digest(&mut tx, f.org, f.incident_id).await? else {
                        return Ok(None);
                    };
                    digest = Some(range);
                    true
                }
                FanOutKind::Reminder => sqlx::query(
                    "UPDATE incidents SET renotify_count = renotify_count + 1, updated_at = now() \
                 WHERE id = $1 AND org_id = $2 AND state = 'triggered' \
                     AND recovering_since IS NULL AND page_owed_at IS NULL",
                )
                .bind(f.incident_id)
                .bind(f.org.0)
                .execute(&mut *tx)
                .await
                .map_err(|e| anyhow::anyhow!("count reminder: {e}"))?
                .rows_affected()
                    > 0,
            };
        if !settled {
            return Ok(None);
        }
        if digest.as_ref().is_some_and(|d| d.down.is_empty()) {
            tx.commit()
                .await
                .map_err(|e| anyhow::anyhow!("commit: {e}"))?;
            return Ok(Some(Vec::new()));
        }
        let reaches = f.rows.iter().any(|n| n.channel_id.is_some());
        let first_word = reaches
            && matches!(
                f.kind,
                FanOutKind::Opening(_) | FanOutKind::Release(_) | FanOutKind::Rung { .. }
            );
        let mut ids = Vec::with_capacity(f.rows.len());
        for n in f.rows {
            ids.push(insert_notification(&mut *tx, n).await?);
        }
        match digest {
            Some(Digest { from, to, down }) => {
                sqlx::query(
                    "UPDATE incident_notifications \
                     SET member_from_seq = $3, member_to_seq = $4, member_incident_ids = $5 \
                     WHERE id = ANY($1) AND org_id = $2",
                )
                .bind(&ids)
                .bind(f.org.0)
                .bind(from)
                .bind(to)
                .bind(&down)
                .execute(&mut *tx)
                .await
                .map_err(|e| anyhow::anyhow!("digest members: {e}"))?;
            }
            None if group.is_some() => {
                cover_members(&mut tx, f.org, f.incident_id, &ids, first_word).await?;
            }
            None => {}
        }
        for (kind, message) in &f.events {
            insert_event_tx(
                &mut tx,
                f.org,
                f.incident_id,
                *kind,
                Actor::System,
                Some(message),
            )
            .await?;
        }
        tx.commit()
            .await
            .map_err(|e| anyhow::anyhow!("commit: {e}"))?;
        Ok(Some(ids))
    }

    async fn notice_members(&self, org: OrgId, notification_id: Uuid) -> Result<Vec<String>> {
        sqlx::query_scalar(
            "SELECT i.target_name FROM incident_notifications n \
             CROSS JOIN LATERAL unnest(n.member_incident_ids) WITH ORDINALITY AS m(id, ord) \
             JOIN incidents i ON i.id = m.id AND i.org_id = n.org_id \
             WHERE n.id = $1 AND n.org_id = $2 AND i.target_name IS NOT NULL \
             ORDER BY m.ord",
        )
        .bind(notification_id)
        .bind(org.0)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("notice members: {e}").into())
    }

    async fn attach_member(&self, org: OrgId, member: Uuid) -> Result<super::Attach> {
        group_incidents::attach_member(&self.pool, org, member).await
    }

    async fn judge_group(&self, org: OrgId, group: Uuid) -> Result<Option<GroupChange>> {
        group_incidents::judge_group(&self.pool, org, group).await
    }

    async fn due_group_judgements(
        &self,
        after: Option<(OrgId, Uuid)>,
        limit: usize,
    ) -> Result<Vec<(OrgId, Uuid)>> {
        group_incidents::due_group_judgements(&self.pool, after, limit).await
    }

    async fn below_rule(&self, org: OrgId, member: Uuid) -> Result<Option<BelowRule>> {
        group_incidents::below_rule(&self.pool, org, member).await
    }

    async fn due_below_rule_notices(
        &self,
        grace_secs: i64,
        limit: usize,
    ) -> Result<Vec<(OrgId, Uuid)>> {
        group_incidents::due_below_rule_notices(&self.pool, grace_secs, limit).await
    }

    async fn still_down_at_close(&self, org: OrgId, group_incident: Uuid) -> Result<Vec<String>> {
        group_incidents::still_down_at_close(&self.pool, org, group_incident).await
    }

    async fn member_digest_due(&self, org: OrgId, group_incident: Uuid) -> Result<bool> {
        sqlx::query_scalar(&format!(
            "SELECT EXISTS (SELECT 1 FROM incidents i \
             JOIN monitor_groups g ON g.id = i.group_id AND g.org_id = i.org_id \
             WHERE i.id = $1 AND i.org_id = $2 AND {})",
            digest_due_sql("i", "g")
        ))
        .bind(group_incident)
        .bind(org.0)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("member digest due: {e}").into())
    }

    async fn group_watched(&self, org: OrgId, group_incident: Uuid) -> Result<bool> {
        sqlx::query_scalar(&format!(
            "SELECT EXISTS (SELECT 1 FROM incidents i \
             WHERE i.id = $1 AND i.org_id = $2 AND {})",
            group_watched_sql("i")
        ))
        .bind(group_incident)
        .bind(org.0)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("group watched: {e}").into())
    }

    async fn due_member_digests(&self, limit: usize) -> Result<Vec<super::DueDigest>> {
        let cap = (limit as i64).clamp(1, 1000);
        // Unwatched ones wait without holding the head of the queue.
        let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(&format!(
            "SELECT i.id, i.org_id FROM incidents i \
             JOIN monitor_groups g ON g.id = i.group_id AND g.org_id = i.org_id \
             WHERE i.origin = 'group' AND {} AND {} \
             ORDER BY i.last_member_notice_at LIMIT $1",
            digest_due_sql("i", "g"),
            group_watched_sql("i")
        ))
        .bind(cap)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("due member digests: {e}"))?;
        Ok(rows
            .into_iter()
            .map(|(id, org)| super::DueDigest {
                id,
                org: OrgId(org),
            })
            .collect())
    }

    async fn pending_notifications(
        &self,
        now: DateTime<Utc>,
        limit: usize,
        max_attempts: i32,
    ) -> Result<Vec<PendingNotification>> {
        let cap = (limit as i64).clamp(1, 1000);
        #[derive(sqlx::FromRow)]
        struct Row {
            id: Uuid,
            org_id: Uuid,
            incident_id: Uuid,
            channel_id: Option<Uuid>,
            transport: String,
            reason: String,
            attempt: i32,
        }
        let queued_before = now - chrono::Duration::seconds(QUEUED_TAKEOVER_SECS);
        // A row whose reason this build cannot read waits for a build that
        // can, without taking a place in the batch.
        let readable: Vec<&str> = NotificationReason::ALL
            .iter()
            .map(|r| r.as_db_str())
            .collect();
        let rows: Vec<Row> = sqlx::query_as(
            r#"SELECT id, org_id, incident_id, channel_id, transport, reason, attempt
               FROM incident_notifications
               WHERE ((status = 'failed' AND attempt < $1)
                      OR (status = 'queued' AND created_at < $4))
                 AND (next_attempt_at IS NULL OR next_attempt_at <= $3)
                 AND reason = ANY($5)
               ORDER BY next_attempt_at ASC NULLS FIRST LIMIT $2"#,
        )
        .bind(max_attempts)
        .bind(cap)
        .bind(now)
        .bind(queued_before)
        .bind(readable)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("pending_notifications: {e}"))?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                Some(PendingNotification {
                    id: r.id,
                    org: OrgId(r.org_id),
                    incident_id: r.incident_id,
                    channel_id: r.channel_id,
                    transport: r.transport,
                    reason: NotificationReason::from_db_str(&r.reason)?,
                    attempt: r.attempt,
                })
            })
            .collect())
    }

    async fn mark_notification(
        &self,
        org: OrgId,
        id: Uuid,
        outcome: NotificationOutcome,
    ) -> Result<()> {
        sqlx::query(
            r#"UPDATE incident_notifications
               SET status = $3, attempt = GREATEST(attempt, $4), error = $5, sent_at = $6,
                   next_attempt_at = $7, provider_receipt = COALESCE($8, provider_receipt)
               WHERE id = $1 AND org_id = $2
                 AND ($3 = 'sent' OR (status <> 'sent' AND attempt <= $4))
                 AND NOT ($3 = 'failed' AND status = 'suppressed')"#,
        )
        .bind(id)
        .bind(org.0)
        .bind(outcome.status.as_db_str())
        .bind(outcome.attempt)
        .bind(outcome.error)
        .bind(outcome.sent_at)
        .bind(outcome.next_attempt_at)
        .bind(outcome.provider_receipt)
        .execute(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("mark_notification: {e}"))?;
        Ok(())
    }

    /// Dated by `sent_at`: the retry sweep reuses the row it was queued on, so
    /// an attempt that failed before a reopen and landed after it belongs to
    /// the new episode.
    async fn due_emergency_acks(&self, limit: usize) -> Result<Vec<EmergencyAck>> {
        let cap = (limit as i64).clamp(1, 1000);
        #[derive(sqlx::FromRow)]
        struct Row {
            id: Uuid,
            org_id: Uuid,
            incident_id: Uuid,
            channel_id: Uuid,
            provider_receipt: String,
            generation: i64,
        }
        let rows: Vec<Row> = sqlx::query_as(&format!(
            r#"SELECT id, org_id, incident_id, channel_id, provider_receipt,
                      (SELECT count(*) FROM incident_events e
                       WHERE e.incident_id = n.incident_id AND e.org_id = n.org_id
                         AND e.kind IN {EPISODE_EVENT_KINDS}
                         AND e.occurred_at <= COALESCE(n.sent_at, n.created_at)) AS generation
               FROM incident_notifications n
               WHERE provider_receipt IS NOT NULL AND acked_at IS NULL
                 AND status = 'sent' AND channel_id IS NOT NULL
               ORDER BY sent_at ASC LIMIT $1"#
        ))
        .bind(cap)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("due_emergency_acks: {e}"))?;
        Ok(rows
            .into_iter()
            .map(|r| EmergencyAck {
                id: r.id,
                org: OrgId(r.org_id),
                incident_id: r.incident_id,
                channel_id: r.channel_id,
                receipt: r.provider_receipt,
                generation: r.generation,
            })
            .collect())
    }

    async fn emergency_acks_for_incident(
        &self,
        org: OrgId,
        incident_id: Uuid,
    ) -> Result<Vec<EmergencyAck>> {
        #[derive(sqlx::FromRow)]
        struct Row {
            id: Uuid,
            org_id: Uuid,
            incident_id: Uuid,
            channel_id: Uuid,
            provider_receipt: String,
            generation: i64,
        }
        let rows: Vec<Row> = sqlx::query_as(&format!(
            r#"SELECT id, org_id, incident_id, channel_id, provider_receipt,
                      (SELECT count(*) FROM incident_events e
                       WHERE e.incident_id = n.incident_id AND e.org_id = n.org_id
                         AND e.kind IN {EPISODE_EVENT_KINDS}
                         AND e.occurred_at <= COALESCE(n.sent_at, n.created_at)) AS generation
               FROM incident_notifications n
               WHERE org_id = $1 AND incident_id = $2
                 AND provider_receipt IS NOT NULL AND acked_at IS NULL
                 AND status = 'sent' AND channel_id IS NOT NULL"#
        ))
        .bind(org.0)
        .bind(incident_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("emergency_acks_for_incident: {e}"))?;
        Ok(rows
            .into_iter()
            .map(|r| EmergencyAck {
                id: r.id,
                org: OrgId(r.org_id),
                incident_id: r.incident_id,
                channel_id: r.channel_id,
                receipt: r.provider_receipt,
                generation: r.generation,
            })
            .collect())
    }

    async fn mark_acked(&self, org: OrgId, id: Uuid, acked_at: DateTime<Utc>) -> Result<()> {
        sqlx::query(
            "UPDATE incident_notifications SET acked_at = $3 WHERE id = $1 AND org_id = $2",
        )
        .bind(id)
        .bind(org.0)
        .bind(acked_at)
        .execute(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("mark_acked: {e}"))?;
        Ok(())
    }

    async fn clear_receipt(&self, org: OrgId, id: Uuid) -> Result<()> {
        sqlx::query(
            "UPDATE incident_notifications SET provider_receipt = NULL WHERE id = $1 AND org_id = $2",
        )
        .bind(id)
        .bind(org.0)
        .execute(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("clear_receipt: {e}"))?;
        Ok(())
    }

    async fn record_escalation(
        &self,
        org: OrgId,
        id: Uuid,
        level: i32,
        round: i32,
        next_at: Option<DateTime<Utc>>,
    ) -> Result<bool> {
        let res = sqlx::query(
            "UPDATE incidents \
             SET escalation_level = $3, escalation_round = $4, \
                 next_escalation_at = $5, updated_at = now() \
             WHERE id = $1 AND org_id = $2 AND state = 'triggered'",
        )
        .bind(id)
        .bind(org.0)
        .bind(level)
        .bind(round)
        .bind(next_at)
        .execute(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("record_escalation: {e}"))?;
        Ok(res.rows_affected() > 0)
    }

    // `target_id IS NOT NULL OR target_name IS NULL` leaves out an incident whose
    // monitor was deleted. The delete closes those; this keeps one left open by
    // any other path from being picked up every tick with nothing to page.
    // The owed-page and release scans join the monitor, which leaves those out
    // too.
    async fn due_for_escalation(
        &self,
        now: DateTime<Utc>,
        limit: usize,
        lease_secs: i64,
    ) -> Result<Vec<ClaimedEscalation>> {
        let cap = (limit as i64).clamp(1, 1000);
        #[derive(sqlx::FromRow)]
        struct Row {
            id: Uuid,
            org_id: Uuid,
            target_id: Option<Uuid>,
            escalation_policy_id: Option<Uuid>,
            escalation_level: i32,
            escalation_round: i32,
            next_escalation_at: DateTime<Utc>,
            episode: i64,
        }
        // Claim-and-lease: lock the due rows with SKIP LOCKED and push their
        // timer forward so a concurrent engine instance never re-selects them
        // before this one pages + records the real next time.
        let rows: Vec<Row> = sqlx::query_as(&format!(
            "UPDATE incidents SET next_escalation_at = $1 + make_interval(secs => $2::double precision) \
             WHERE id IN ( \
                 SELECT id FROM incidents \
                 WHERE state = 'triggered' AND next_escalation_at IS NOT NULL \
                     AND next_escalation_at <= $1 AND recovering_since IS NULL \
                     AND (target_id IS NOT NULL OR target_name IS NULL) \
                 ORDER BY next_escalation_at ASC LIMIT $3 \
                 FOR UPDATE SKIP LOCKED \
             ) \
             RETURNING id, org_id, target_id, escalation_policy_id, escalation_level, \
                 escalation_round, next_escalation_at, \
                 (SELECT count(*) FROM incident_events e \
                  WHERE e.incident_id = incidents.id AND e.org_id = incidents.org_id \
                      AND e.kind IN {EPISODE_EVENT_KINDS}) AS episode"
        ))
        .bind(now)
        .bind(lease_secs.max(1) as f64)
        .bind(cap)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("due_for_escalation: {e}"))?;
        Ok(rows
            .into_iter()
            .map(|r| ClaimedEscalation {
                due: DueIncident {
                    id: r.id,
                    org: OrgId(r.org_id),
                    target_id: r.target_id,
                    escalation_policy_id: r.escalation_policy_id,
                    escalation_level: r.escalation_level,
                    escalation_round: r.escalation_round,
                },
                claim: r.next_escalation_at,
                episode: r.episode,
            })
            .collect())
    }

    async fn due_for_owed_page(
        &self,
        cutoff: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<OwedPage>> {
        let cap = (limit as i64).clamp(1, 1000);
        #[derive(sqlx::FromRow)]
        struct Row {
            id: Uuid,
            org_id: Uuid,
            page_owed_at: DateTime<Utc>,
        }
        let sql = format!(
            "SELECT i.id, i.org_id, i.page_owed_at \
             FROM incidents i \
             LEFT JOIN targets t ON t.id = i.target_id AND t.org_id = i.org_id \
             LEFT JOIN alert_sources s \
                 ON i.origin = 'alert' AND s.id = i.alert_source_id AND s.org_id = i.org_id \
             WHERE i.page_owed_at IS NOT NULL AND i.page_owed_at <= $1 \
                 AND i.ended_at IS NULL AND {may_page} \
                 AND CASE WHEN i.origin = 'group' THEN {group_watched} \
                          WHEN i.origin = 'alert' THEN {source_watched} \
                          ELSE t.enabled AND {NOT_HELD_PREDICATE} AND {ROUTE_STEP_DUE} END \
             ORDER BY i.page_owed_at ASC LIMIT $2",
            may_page = may_page_predicate!("i"),
            group_watched = group_watched_sql("i"),
            source_watched = SOURCE_WATCHED,
        );
        let rows: Vec<Row> = sqlx::query_as(&sql)
            .bind(cutoff)
            .bind(cap)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| anyhow::anyhow!("due_for_owed_page: {e}"))?;
        Ok(rows
            .into_iter()
            .map(|r| OwedPage {
                id: r.id,
                org: OrgId(r.org_id),
                owed_at: r.page_owed_at,
            })
            .collect())
    }

    async fn requeue_owed_page(&self, org: OrgId, id: Uuid, seen: DateTime<Utc>) -> Result<()> {
        sqlx::query(
            "UPDATE incidents SET page_owed_at = now() \
             WHERE id = $1 AND org_id = $2 AND page_owed_at = $3",
        )
        .bind(id)
        .bind(org.0)
        .bind(seen)
        .execute(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("requeue_owed_page: {e}"))?;
        Ok(())
    }

    // Every closing-notice statement reads the database's clock, the one the
    // close stamped the notice with.
    async fn claim_closing_notice(
        &self,
        org: OrgId,
        id: Uuid,
        lease_secs: i64,
    ) -> Result<Option<DateTime<Utc>>> {
        sqlx::query_scalar(
            "UPDATE incidents \
             SET closing_notice_at = now() + make_interval(secs => $3::double precision) \
             WHERE id = $1 AND org_id = $2 AND state = 'resolved' AND closing_notice_at <= now() \
             RETURNING closing_notice_at",
        )
        .bind(id)
        .bind(org.0)
        .bind(lease_secs.max(1) as f64)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("claim_closing_notice: {e}").into())
    }

    async fn due_closing_notices(
        &self,
        grace_secs: i64,
        window_secs: i64,
        lease_secs: i64,
        limit: usize,
    ) -> Result<DueClosingNotices> {
        let cap = (limit as i64).clamp(1, 1000);
        // One statement claims what is owed and withdraws what went stale, so
        // a notice nobody will send does not stay in the index.
        let rows: Vec<(Uuid, Uuid, Option<DateTime<Utc>>)> = sqlx::query_as(
            "WITH due AS ( \
                 SELECT id, org_id, state = 'resolved' \
                     AND ended_at >= now() - make_interval(secs => $2::double precision) AS owed \
                 FROM incidents \
                 WHERE closing_notice_at <= now() - make_interval(secs => $1::double precision) \
                 ORDER BY closing_notice_at ASC LIMIT $4 \
                 FOR UPDATE SKIP LOCKED \
             ) \
             UPDATE incidents i \
             SET closing_notice_at = CASE WHEN due.owed \
                 THEN now() + make_interval(secs => $3::double precision) END \
             FROM due WHERE i.id = due.id AND i.org_id = due.org_id \
             RETURNING i.id, i.org_id, i.closing_notice_at",
        )
        .bind(grace_secs.max(0) as f64)
        .bind(window_secs.max(1) as f64)
        .bind(lease_secs.max(1) as f64)
        .bind(cap)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("due_closing_notices: {e}"))?;
        let mut due = DueClosingNotices::default();
        for (id, org_id, claim) in rows {
            match claim {
                Some(claim) => due.claimed.push(ClosingNotice {
                    id,
                    org: OrgId(org_id),
                    claim,
                }),
                None => due.expired += 1,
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
        // The renewal locks the incident row, so a sender taking the notice
        // over either waits for this row to commit and finds the lease
        // renewed, or commits first and this inserts nothing.
        sqlx::query_as(
            r#"WITH held AS (
                   UPDATE incidents
                   SET closing_notice_at = now() + make_interval(secs => $13::double precision)
                   WHERE id = $2 AND org_id = $1 AND closing_notice_at = $14
                   RETURNING id, org_id, closing_notice_at
               ), recorded AS (
                   INSERT INTO incident_notifications
                     (org_id, incident_id, escalation_level, target_user_id, channel_id,
                      transport, reason, status, attempt, error, sent_at, episode)
                   SELECT held.org_id, held.id, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12
                   FROM held
                   RETURNING id
               )
               SELECT recorded.id, held.closing_notice_at FROM recorded, held"#,
        )
        .bind(n.org.0)
        .bind(n.incident_id)
        .bind(n.escalation_level)
        .bind(n.target_user_id)
        .bind(n.channel_id)
        .bind(n.transport)
        .bind(n.reason.as_db_str())
        .bind(n.status.as_db_str())
        .bind(n.attempt)
        .bind(n.error)
        .bind(n.sent_at)
        .bind(n.episode)
        .bind(lease_secs.max(1) as f64)
        .bind(claim)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("record_closing_notification: {e}").into())
    }

    async fn settle_closing_notice(
        &self,
        org: OrgId,
        id: Uuid,
        claim: DateTime<Utc>,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE incidents SET closing_notice_at = NULL \
             WHERE id = $1 AND org_id = $2 AND closing_notice_at = $3",
        )
        .bind(id)
        .bind(org.0)
        .bind(claim)
        .execute(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("settle_closing_notice: {e}"))?;
        Ok(())
    }

    async fn due_for_renotify(&self, now: DateTime<Utc>, limit: usize) -> Result<Vec<DueIncident>> {
        let cap = (limit as i64).clamp(1, 1000);
        #[derive(sqlx::FromRow)]
        struct Row {
            id: Uuid,
            org_id: Uuid,
            target_id: Option<Uuid>,
            escalation_policy_id: Option<Uuid>,
            escalation_level: i32,
            escalation_round: i32,
        }
        // Only rows that reached a channel count as attempts: the damper's
        // bookkeeping rows have no `channel_id`, and counting them would pin
        // this gate open forever on a held incident.
        // Cadence keys off the last page *attempt* (`max(created_at)`), not the
        // last success: gating on `sent_at` would leave a failing channel's
        // incident perpetually overdue and re-page it every tick. NULL (no page
        // yet) fails the `<=`, leaving an unpaged incident to its first page.
        // Each reminder doubles the next gap, capped at a day but never shorter
        // than the interval the monitor asked for. Each one writes a fresh row,
        // advancing the gate past the widened gap; within-interval delivery
        // retries are the retry sweep's job. The
        // `(org_id, incident_id, created_at)` index serves the max as an
        // index-only scan.
        // A group incident takes its interval from its group, and is watched
        // while one of its members still down is.
        let sql = format!(
            "SELECT i.id, i.org_id, i.target_id, i.escalation_policy_id, \
                    i.escalation_level, i.escalation_round \
             FROM incidents i \
             LEFT JOIN targets t ON t.id = i.target_id AND t.org_id = i.org_id \
             LEFT JOIN monitor_groups g \
                 ON i.origin = 'group' AND g.id = i.group_id AND g.org_id = i.org_id \
             LEFT JOIN alert_sources s \
                 ON i.origin = 'alert' AND s.id = i.alert_source_id AND s.org_id = i.org_id \
             CROSS JOIN LATERAL (SELECT COALESCE(t.renotify_interval_secs, g.renotify_interval_secs, \
                                                 s.renotify_interval_secs) AS secs) r \
             WHERE i.state = 'triggered' AND i.ended_at IS NULL \
                 AND i.recovering_since IS NULL \
                 AND i.next_escalation_at IS NULL \
                 AND i.page_owed_at IS NULL \
                 AND {UNGROUPED} \
                 AND r.secs > 0 \
                 AND CASE WHEN g.id IS NOT NULL THEN {group_watched} \
                          WHEN s.id IS NOT NULL THEN {source_watched} \
                          ELSE t.id IS NOT NULL AND {not_held} AND NOT {window} END \
                 AND ( \
                     SELECT max(n.created_at) FROM incident_notifications n \
                     WHERE n.incident_id = i.id AND n.org_id = i.org_id \
                       AND n.channel_id IS NOT NULL \
                 ) <= $1 - make_interval(secs => GREATEST( \
                     r.secs::double precision, \
                     LEAST(r.secs::double precision \
                               * pow(2, LEAST(i.renotify_count, 20)), \
                           86400))) \
             ORDER BY ( \
                 SELECT max(n.created_at) FROM incident_notifications n \
                 WHERE n.incident_id = i.id AND n.org_id = i.org_id \
                       AND n.channel_id IS NOT NULL \
                 ) ASC \
             LIMIT $2",
            not_held = crate::storage::admin::NOT_HELD_PREDICATE,
            window = crate::storage::suppressing_window_sql("t.id", "t.org_id"),
            group_watched = group_watched_sql("i"),
            source_watched = SOURCE_WATCHED,
        );
        let rows: Vec<Row> = sqlx::query_as(&sql)
            .bind(now)
            .bind(cap)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| anyhow::anyhow!("due_for_renotify: {e}"))?;
        Ok(rows
            .into_iter()
            .map(|r| DueIncident {
                id: r.id,
                org: OrgId(r.org_id),
                target_id: r.target_id,
                escalation_policy_id: r.escalation_policy_id,
                escalation_level: r.escalation_level,
                escalation_round: r.escalation_round,
            })
            .collect())
    }

    async fn due_for_maintenance_release(&self, limit: usize) -> Result<Vec<DueIncident>> {
        let cap = (limit as i64).clamp(1, 1000);
        #[derive(sqlx::FromRow)]
        struct Row {
            id: Uuid,
            org_id: Uuid,
            target_id: Option<Uuid>,
            escalation_policy_id: Option<Uuid>,
            escalation_level: i32,
            escalation_round: i32,
        }
        // Same "nothing newer than the hold" shape as the flap release: it is
        // what makes this fire once even when the release reaches no channel.
        // The marker EXISTS runs first so a fleet holding nothing pays neither
        // the LATERAL nor the window join. A paused or held monitor's hold
        // waits for it to come back rather than being let go into nothing.
        let sql = format!(
            "SELECT i.id, i.org_id, i.target_id, i.escalation_policy_id, i.escalation_level, \
                    i.escalation_round \
             FROM incidents i \
             JOIN targets t ON t.id = i.target_id AND t.org_id = i.org_id \
             JOIN LATERAL ( \
                 SELECT max(created_at) AS held_at FROM incident_notifications h \
                 WHERE h.incident_id = i.id AND h.org_id = i.org_id \
                   AND h.channel_id IS NULL AND h.transport = 'maintenance' \
             ) held ON TRUE \
             WHERE EXISTS ( \
                   SELECT 1 FROM incident_notifications m \
                   WHERE m.incident_id = i.id AND m.org_id = i.org_id \
                     AND m.channel_id IS NULL AND m.transport = 'maintenance' \
               ) \
               AND i.state = 'triggered' AND i.ended_at IS NULL \
               AND i.recovering_since IS NULL \
               AND {UNGROUPED} \
               AND t.enabled AND {not_held} AND {ROUTE_STEP_DUE} \
               AND held.held_at IS NOT NULL \
               AND NOT EXISTS ( \
                   SELECT 1 FROM incident_notifications n \
                   WHERE n.incident_id = i.id AND n.org_id = i.org_id \
                     AND n.created_at > held.held_at \
               ) \
               AND NOT {window} \
             ORDER BY held.held_at ASC LIMIT $1",
            not_held = crate::storage::admin::NOT_HELD_PREDICATE,
            window = crate::storage::suppressing_window_sql("i.target_id", "i.org_id"),
        );
        let rows: Vec<Row> = sqlx::query_as(&sql)
            .bind(cap)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| anyhow::anyhow!("due_for_maintenance_release: {e}"))?;
        Ok(rows
            .into_iter()
            .map(|r| DueIncident {
                id: r.id,
                org: OrgId(r.org_id),
                target_id: r.target_id,
                escalation_policy_id: r.escalation_policy_id,
                escalation_level: r.escalation_level,
                escalation_round: r.escalation_round,
            })
            .collect())
    }

    async fn due_for_flap_release(
        &self,
        now: DateTime<Utc>,
        hold: chrono::Duration,
        limit: usize,
    ) -> Result<Vec<DueIncident>> {
        let cap = (limit as i64).clamp(1, 1000);
        #[derive(sqlx::FromRow)]
        struct Row {
            id: Uuid,
            org_id: Uuid,
            target_id: Option<Uuid>,
            escalation_policy_id: Option<Uuid>,
            escalation_level: i32,
            escalation_round: i32,
        }
        // "Nothing newer than the hold" is what makes this fire once even when
        // the release reaches no channel, and what lets a reopened incident be
        // held and released again on its own merits. A paused or held monitor's
        // hold waits for it to come back rather than being let go into nothing.
        let sql = format!(
            "SELECT i.id, i.org_id, i.target_id, i.escalation_policy_id, i.escalation_level, \
                    i.escalation_round \
             FROM incidents i \
             LEFT JOIN targets t ON t.id = i.target_id AND t.org_id = i.org_id \
             LEFT JOIN alert_sources s \
                 ON i.origin = 'alert' AND s.id = i.alert_source_id AND s.org_id = i.org_id \
             JOIN LATERAL ( \
                 SELECT max(created_at) AS held_at FROM incident_notifications h \
                 WHERE h.incident_id = i.id AND h.org_id = i.org_id \
                   AND h.channel_id IS NULL AND h.transport = 'damped' \
             ) held ON TRUE \
             WHERE i.state = 'triggered' AND i.recovering_since IS NULL \
               AND {UNGROUPED} \
               AND CASE WHEN i.origin = 'alert' THEN {source_watched} \
                        ELSE t.enabled AND {not_held} AND {ROUTE_STEP_DUE} END \
               AND held.held_at IS NOT NULL \
               AND held.held_at <= $1 \
               AND NOT EXISTS ( \
                   SELECT 1 FROM incident_notifications n \
                   WHERE n.incident_id = i.id AND n.org_id = i.org_id \
                     AND n.created_at > held.held_at \
               ) \
             ORDER BY held.held_at ASC LIMIT $2",
            not_held = crate::storage::admin::NOT_HELD_PREDICATE,
            source_watched = SOURCE_WATCHED,
        );
        let rows: Vec<Row> = sqlx::query_as(&sql)
            .bind(now - hold)
            .bind(cap)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| anyhow::anyhow!("due_for_flap_release: {e}"))?;
        Ok(rows
            .into_iter()
            .map(|r| DueIncident {
                id: r.id,
                org: OrgId(r.org_id),
                target_id: r.target_id,
                escalation_policy_id: r.escalation_policy_id,
                escalation_level: r.escalation_level,
                escalation_round: r.escalation_round,
            })
            .collect())
    }

    async fn flapping_targets(
        &self,
        org: OrgId,
        since: DateTime<Utc>,
        min_opens: u32,
    ) -> Result<std::collections::HashSet<Uuid>> {
        if min_opens == 0 {
            return Ok(Default::default());
        }
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT target_id FROM incidents \
             WHERE org_id = $1 AND started_at >= $2 AND target_id IS NOT NULL \
               AND origin <> 'manual' \
             GROUP BY target_id HAVING count(*) >= $3",
        )
        .bind(org.0)
        .bind(since)
        .bind(i64::from(min_opens))
        .fetch_all(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("flapping_targets: {e}"))?;
        Ok(ids.into_iter().collect())
    }

    async fn opens_since(&self, org: OrgId, target_id: Uuid, since: DateTime<Utc>) -> Result<u32> {
        // A hand-declared incident (maintenance, a customer report) must not
        // push a monitor over the threshold and silence its next real alert.
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM incidents \
             WHERE org_id = $1 AND target_id = $2 AND started_at >= $3 \
               AND origin <> 'manual'",
        )
        .bind(org.0)
        .bind(target_id)
        .bind(since)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("opens_since: {e}"))?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    async fn alert_opens_since(
        &self,
        org: OrgId,
        source_ref: Uuid,
        dedup_key: &str,
        since: DateTime<Utc>,
    ) -> Result<u32> {
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM incidents \
             WHERE org_id = $1 AND origin = 'alert' AND alert_source_ref = $2 \
               AND dedup_key = $3 AND started_at >= $4",
        )
        .bind(org.0)
        .bind(source_ref)
        .bind(dedup_key)
        .bind(since)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("alert_opens_since: {e}"))?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }
}
