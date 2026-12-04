//! The Postgres-backed [`IncidentStore`].

use anyhow::Context;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

use crate::domain::{ActorType, CheckStatus, GeneratedUpdate, IncidentEventKind, OrgId, Recovered};
use crate::error::Result;
use crate::storage::group_incidents::{self, GroupChange, MemberClose, MemberLeft};

use super::{Closed, IncidentStore, NewOpenIncident, OpenIncident};

/// The timeline entry an escalation leaves, so the incident shows when it got worse.
const ESCALATED_NOTE: &str = "raised to down: the monitor is confirmed down";

pub struct PgIncidentStore {
    pool: PgPool,
}

impl PgIncidentStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// A member routed to a group closes under its group's locks, so it cannot
    /// slip past an attach, and its group is judged again in the same
    /// transaction: the group incident closes once its rule no longer holds.
    async fn close_routed(
        &self,
        org: OrgId,
        incident_id: Uuid,
        ended_at: DateTime<Utc>,
    ) -> Result<Option<Closed>> {
        let route: Option<Option<Uuid>> = sqlx::query_scalar(
            "SELECT routed_group_id FROM incidents \
             WHERE id = $1 AND org_id = $2 AND ended_at IS NULL",
        )
        .bind(incident_id)
        .bind(org.0)
        .fetch_optional(&self.pool)
        .await
        .context("incident close: read route")?;
        let Some(route) = route else {
            return Ok(None);
        };
        let mut tx = self.pool.begin().await.context("incident close: begin")?;
        // A group delete since the plain close cleared the route, so the
        // member closes as a monitor of its own.
        let routed = match route {
            Some(group) => {
                match group_incidents::lock_for_member_close(&mut tx, org, incident_id, group)
                    .await?
                {
                    MemberClose::Gone => return Ok(None),
                    MemberClose::Unrouted => false,
                    MemberClose::Routed => true,
                }
            }
            None => false,
        };
        let closed: Option<Uuid> = sqlx::query_scalar(CLOSE_SQL)
            .bind(incident_id)
            .bind(ended_at)
            .bind(org.0)
            .bind(GeneratedUpdate::Recovered.text())
            .bind(routed)
            .fetch_optional(&mut *tx)
            .await
            .context("incident close: routed")?;
        if closed.is_none() {
            return Ok(None);
        }
        let mut closed = Closed::default();
        if let (true, Some(group)) = (routed, route)
            && let GroupChange::Closed(group_incident) = group_incidents::member_closed(
                &mut tx,
                org,
                group,
                incident_id,
                MemberLeft::Recovered,
                &[],
            )
            .await?
        {
            closed.group_incident = Some(group_incident);
        }
        tx.commit().await.context("incident close: commit")?;
        Ok(Some(closed))
    }
}

/// Recovery: close the row, resolve with no human resolver. For a public
/// incident, append a `resolved` update for the timeline. The UPDATE matches
/// only while ended_at was NULL, so the statement returns a row only for the
/// call that actually closed it — a re-run or the race loser returns None and
/// never re-pages. `closing_notice_at` is dated by the commit, not by `$2`: the
/// recovering check can predate it. A member attached to a group incident owes
/// no notice of its own. `$5` picks members routed to a group, which close
/// under the group's locks.
const CLOSE_SQL: &str = r#"WITH closed AS (
       UPDATE incidents
          SET ended_at = $2,
              duration_secs = GREATEST(0, EXTRACT(EPOCH FROM ($2 - started_at))::int),
              state = 'resolved',
              resolved_by = NULL,
              next_escalation_at = NULL,
              recovering_since = NULL,
              closing_notice_at = CASE WHEN group_incident_id IS NULL THEN now() END,
              below_rule_owed_at = NULL,
              resolved_at = now(),
              updated_at = now()
        WHERE id = $1 AND org_id = $3 AND ended_at IS NULL
          AND (routed_group_id IS NOT NULL) = $5
       RETURNING id, org_id, visibility
   ),
   ins AS (
       INSERT INTO incident_updates (org_id, incident_id, phase, message, author, generated)
       SELECT org_id, id, 'resolved', $4, 'system', true
       FROM closed WHERE visibility = 'public'
   )
   SELECT id FROM closed"#;

#[derive(FromRow)]
struct OpenIncidentRow {
    id: Uuid,
    target_id: Uuid,
    started_at: DateTime<Utc>,
    region: Option<String>,
    regions_down: Option<Vec<String>>,
    status_at_start: String,
    recovering_since: Option<DateTime<Utc>>,
    recovered_from: Vec<DateTime<Utc>>,
    recovered_until: Vec<DateTime<Utc>>,
    unconfirmed_since: Option<DateTime<Utc>>,
}

impl OpenIncidentRow {
    fn into_open(self) -> OpenIncident {
        OpenIncident {
            id: self.id,
            target_id: self.target_id,
            started_at: self.started_at,
            region: self.region,
            regions_down: self.regions_down.unwrap_or_default(),
            // Unreadable reads as the worst, so it is never escalated past.
            worst_status: CheckStatus::from_label(&self.status_at_start)
                .unwrap_or(CheckStatus::Down),
            recovering_since: self.recovering_since,
            recovered: Recovered::paired(self.recovered_from, self.recovered_until),
            unconfirmed_since: self.unconfirmed_since,
        }
    }
}

#[async_trait]
impl IncidentStore for PgIncidentStore {
    async fn open_for_target(&self, org: OrgId, target_id: Uuid) -> Result<Option<OpenIncident>> {
        let row: Option<OpenIncidentRow> = sqlx::query_as::<_, OpenIncidentRow>(
            r#"SELECT id, target_id, started_at, region, regions_down, status_at_start,
                      recovering_since, recovered_from, recovered_until, unconfirmed_since
               FROM incidents
               WHERE target_id = $1 AND org_id = $2 AND ended_at IS NULL
                 AND origin = 'monitor'
               ORDER BY started_at DESC LIMIT 1"#,
        )
        .bind(target_id)
        .bind(org.0)
        .fetch_optional(&self.pool)
        .await
        .context("incident open_for_target")?;
        Ok(row.map(OpenIncidentRow::into_open))
    }

    async fn open_for_pairs(
        &self,
        pairs: &[(OrgId, Uuid)],
    ) -> Result<std::collections::HashMap<(OrgId, Uuid), Vec<OpenIncident>>> {
        if pairs.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        // UNNEST is the supported way to push a `(uuid, uuid)` zip into a
        // single SQL set without ballooning bind count or fanning out to
        // `IN ($1,$2),($3,$4),…`. Joining on the partial index
        // `incidents(org_id, target_id) WHERE ended_at IS NULL` makes this
        // O(page_size) index probes inside one round-trip.
        let (orgs, targets): (Vec<Uuid>, Vec<Uuid>) = pairs.iter().map(|(o, t)| (o.0, *t)).unzip();
        #[derive(FromRow)]
        struct Row {
            org_id: Uuid,
            #[sqlx(flatten)]
            open: OpenIncidentRow,
        }
        let rows: Vec<Row> = sqlx::query_as::<_, Row>(
            r#"SELECT i.org_id, i.id, i.target_id, i.started_at, i.region, i.regions_down,
                      i.status_at_start, i.recovering_since, i.recovered_from, i.recovered_until,
                      i.unconfirmed_since
               FROM incidents i
               JOIN unnest($1::uuid[], $2::uuid[]) AS pairs(org_id, target_id)
                 ON i.org_id = pairs.org_id AND i.target_id = pairs.target_id
               WHERE i.ended_at IS NULL AND i.origin = 'monitor'"#,
        )
        .bind(&orgs)
        .bind(&targets)
        .fetch_all(&self.pool)
        .await
        .context("incident open_for_pairs")?;
        let mut out: std::collections::HashMap<(OrgId, Uuid), Vec<OpenIncident>> =
            std::collections::HashMap::new();
        for r in rows {
            let open = r.open.into_open();
            out.entry((OrgId(r.org_id), open.target_id))
                .or_default()
                .push(open);
        }
        Ok(out)
    }

    async fn last_closed_for_pairs(
        &self,
        pairs: &[(OrgId, Uuid)],
    ) -> Result<std::collections::HashMap<(OrgId, Uuid), DateTime<Utc>>> {
        if pairs.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        // The greatest close, not the latest started: incidents reopened from
        // the same evidence share a start, so start order says nothing about
        // which closed last. `idx_incidents_last_close` answers the max in
        // one probe per pair.
        let (orgs, targets): (Vec<Uuid>, Vec<Uuid>) = pairs.iter().map(|(o, t)| (o.0, *t)).unzip();
        let rows: Vec<(Uuid, Uuid, DateTime<Utc>)> = sqlx::query_as(
            r#"SELECT pairs.org_id, pairs.target_id, c.ended_at
               FROM unnest($1::uuid[], $2::uuid[]) AS pairs(org_id, target_id)
               JOIN LATERAL (
                   SELECT max(i.ended_at) AS ended_at FROM incidents i
                   WHERE i.org_id = pairs.org_id AND i.target_id = pairs.target_id
                     AND i.origin = 'monitor' AND i.ended_at IS NOT NULL
               ) c ON c.ended_at IS NOT NULL"#,
        )
        .bind(&orgs)
        .bind(&targets)
        .fetch_all(&self.pool)
        .await
        .context("incident last_closed_for_pairs")?;
        Ok(rows
            .into_iter()
            .map(|(org, target, ended)| ((OrgId(org), target), ended))
            .collect())
    }

    async fn insert_open(&self, org: OrgId, new: NewOpenIncident) -> Result<Option<Uuid>> {
        let status_at_start = status_to_db(new.status_at_start)
            .ok_or_else(|| anyhow::anyhow!("cannot open incident from status=up"))?;
        // ON CONFLICT on the partial unique index is the race-safe single-open
        // guarantee: a concurrent writer yields no row → None → no page. Scoped
        // to monitor origin so an operator's open declaration cannot shadow a
        // real detection.
        // The NOT EXISTS is the same line the writer draws when it reads: a
        // tick that loaded its evidence before a human resolved the incident
        // must not reopen it from that evidence after. It is judged on the
        // statement's snapshot, which can predate that resolution while the
        // insert itself waits on the conflict with the incident being resolved
        // and lands once it commits; the check after the insert sees that
        // commit, so the transaction is rolled back rather than paging. A pause
        // that committed since the tick read the monitor is caught the same
        // way: a paused monitor opens nothing.
        // Visibility is derived here, not by the caller: an incident is public
        // only while its monitor is a component of an enabled status page that
        // the plan still covers. A held page shows nobody anything, so an
        // incident opened behind one starts internal and is not fanned out.
        // A public one also gets its opening update here: subscriber fan-out
        // sends per update, and `close` only ever writes the closing one. The
        // first page is owed from this statement, so a signal lost after the
        // commit is still paged. The route is fixed here: a monitor in a group
        // that alerts as one at this moment pages through the group, however
        // the switch moves before the incident ends.
        let mut tx = self
            .pool
            .begin()
            .await
            .context("incident insert_open: begin")?;
        // The route, with its group row locked before the insert's foreign
        // keys share-lock the monitor: a group delete takes the group first.
        let routed: Option<Uuid> = sqlx::query_scalar(
            "SELECT g.id FROM monitor_groups g \
             JOIN targets t ON t.group_id = g.id AND t.org_id = g.org_id \
             WHERE t.id = $1 AND t.org_id = $2 AND g.alert_as_one \
             FOR KEY SHARE OF g",
        )
        .bind(new.target_id)
        .bind(org.0)
        .fetch_optional(&mut *tx)
        .await
        .context("incident insert_open: lock group")?;
        let row: Option<(Uuid,)> = sqlx::query_as(
            r#"WITH opened AS (
                   INSERT INTO incidents (org_id, target_id, started_at, status_at_start, check_count, error_sample, region, regions_down, regions_up, origin, visibility, page_owed_at, routed_group_id)
                   SELECT $6, $1, $2, $3, $4, $5, $7, $8, $9, 'monitor',
                          CASE WHEN EXISTS (
                              SELECT 1 FROM status_page_components spc
                              JOIN status_pages sp ON sp.id = spc.status_page_id
                              WHERE spc.target_id = $1 AND spc.org_id = $6 AND sp.enabled = true
                                AND sp.plan_hold_at IS NULL
                          ) THEN 'public' ELSE 'internal' END,
                          now(), $11
                   WHERE NOT EXISTS (
                       SELECT 1 FROM incidents c
                       WHERE c.org_id = $6 AND c.target_id = $1 AND c.origin = 'monitor'
                         AND c.ended_at >= $2
                   )
                   ON CONFLICT (org_id, target_id) WHERE ended_at IS NULL AND origin = 'monitor'
                   DO NOTHING
                   RETURNING id, org_id, visibility
               ),
               ins AS (
                   INSERT INTO incident_updates (org_id, incident_id, phase, message, author, generated)
                   SELECT org_id, id, 'investigating', $10, 'system', true
                   FROM opened WHERE visibility = 'public'
               )
               SELECT id FROM opened"#,
        )
        .bind(new.target_id)
        .bind(new.started_at)
        .bind(status_at_start)
        .bind(new.check_count as i32)
        .bind(new.error_sample)
        .bind(org.0)
        .bind(new.region)
        .bind(&new.regions_down)
        .bind(&new.regions_up)
        .bind(GeneratedUpdate::Detected.text())
        .bind(routed)
        .fetch_optional(&mut *tx)
        .await
        .context("incident insert_open")?;
        let Some((id,)) = row else {
            tx.rollback()
                .await
                .context("incident insert_open: rollback")?;
            return Ok(None);
        };
        let refused: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM incidents c
                 WHERE c.org_id = $1 AND c.target_id = $2 AND c.origin = 'monitor'
                   AND c.id <> $3 AND c.ended_at >= $4
             ) OR NOT EXISTS (
                 SELECT 1 FROM targets t WHERE t.org_id = $1 AND t.id = $2 AND t.enabled
             )",
        )
        .bind(org.0)
        .bind(new.target_id)
        .bind(id)
        .bind(new.started_at)
        .fetch_one(&mut *tx)
        .await
        .context("incident insert_open: recheck")?;
        if refused {
            tx.rollback()
                .await
                .context("incident insert_open: rollback")?;
            return Ok(None);
        }
        tx.commit().await.context("incident insert_open: commit")?;
        Ok(Some(id))
    }

    async fn close(
        &self,
        org: OrgId,
        incident_id: Uuid,
        ended_at: DateTime<Utc>,
    ) -> Result<Option<Closed>> {
        let closed: Option<Uuid> = sqlx::query_scalar(CLOSE_SQL)
            .bind(incident_id)
            .bind(ended_at)
            .bind(org.0)
            .bind(GeneratedUpdate::Recovered.text())
            .bind(false)
            .fetch_optional(&self.pool)
            .await
            .context("incident close")?;
        if closed.is_some() {
            return Ok(Some(Closed::default()));
        }
        self.close_routed(org, incident_id, ended_at).await
    }

    async fn set_recovering(
        &self,
        org: OrgId,
        incident_id: Uuid,
        since: Option<DateTime<Utc>>,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE incidents SET recovering_since = $3, updated_at = now() \
             WHERE id = $1 AND org_id = $2 AND ended_at IS NULL",
        )
        .bind(incident_id)
        .bind(org.0)
        .bind(since)
        .execute(&self.pool)
        .await
        .context("incident set_recovering")?;
        Ok(())
    }

    async fn relapse(&self, org: OrgId, incident_id: Uuid, recovered: Recovered) -> Result<()> {
        // Every SET reads the row as it was, so a stretch already kept is
        // left as it is and the mark goes only if this stretch began it.
        sqlx::query(
            "UPDATE incidents \
                SET recovered_from = CASE WHEN $3 = ANY(recovered_from) THEN recovered_from \
                                          ELSE array_append(recovered_from, $3) END, \
                    recovered_until = CASE WHEN $3 = ANY(recovered_from) THEN recovered_until \
                                           ELSE array_append(recovered_until, $4) END, \
                    recovering_since = CASE WHEN recovering_since = $3 THEN NULL \
                                            ELSE recovering_since END, \
                    updated_at = now() \
              WHERE id = $1 AND org_id = $2 AND ended_at IS NULL",
        )
        .bind(incident_id)
        .bind(org.0)
        .bind(recovered.from)
        .bind(recovered.until)
        .execute(&self.pool)
        .await
        .context("incident relapse")?;
        Ok(())
    }

    async fn widen(&self, org: OrgId, incident_id: Uuid, regions: &[String]) -> Result<()> {
        sqlx::query(
            r#"UPDATE incidents
                  SET regions_down = COALESCE(regions_down, '{}')
                        || ARRAY(SELECT r FROM unnest($3::text[]) AS r
                                  WHERE r <> ALL(COALESCE(regions_down, '{}'))),
                      regions_up = ARRAY(SELECT r FROM unnest(COALESCE(regions_up, '{}')) AS r
                                          WHERE r <> ALL($3::text[])),
                      updated_at = now()
                WHERE id = $1 AND org_id = $2 AND ended_at IS NULL"#,
        )
        .bind(incident_id)
        .bind(org.0)
        .bind(regions)
        .execute(&self.pool)
        .await
        .context("incident widen")?;
        Ok(())
    }

    async fn escalate(
        &self,
        org: OrgId,
        incident_id: Uuid,
        error_sample: Option<String>,
    ) -> Result<()> {
        let mut tx = self
            .pool
            .begin()
            .await
            .context("incident escalate: begin")?;
        // The group incident before its member, the order an attach takes
        // them, and in one transaction so the group cannot stay degraded.
        raise_group(&mut *tx, org, incident_id).await?;
        sqlx::query(
            "WITH raised AS ( \
                 UPDATE incidents SET status_at_start = 'down', \
                        error_sample = COALESCE($3, error_sample), updated_at = now() \
                 WHERE id = $1 AND org_id = $2 AND ended_at IS NULL \
                   AND origin = 'monitor' AND status_at_start <> 'down' \
                 RETURNING id, org_id) \
             INSERT INTO incident_events (org_id, incident_id, kind, actor_type, message) \
             SELECT org_id, id, $4, $5, $6 FROM raised",
        )
        .bind(incident_id)
        .bind(org.0)
        .bind(error_sample)
        .bind(IncidentEventKind::Note.as_db_str())
        .bind(ActorType::System.as_db_str())
        .bind(ESCALATED_NOTE)
        .execute(&mut *tx)
        .await
        .context("incident escalate")?;
        tx.commit().await.context("incident escalate: commit")?;
        // An attach that held the member while it waited read it degraded and
        // has committed by now; this sees that join.
        raise_group(&self.pool, org, incident_id).await
    }

    async fn confirm(&self, org: OrgId, incident_id: Uuid, since: DateTime<Utc>) -> Result<()> {
        sqlx::query(
            "UPDATE incidents SET unconfirmed_since = NULL, updated_at = now() \
             WHERE id = $1 AND org_id = $2 AND ended_at IS NULL AND unconfirmed_since = $3",
        )
        .bind(incident_id)
        .bind(org.0)
        .bind(since)
        .execute(&self.pool)
        .await
        .context("incident confirm")?;
        Ok(())
    }
}

/// Raises the group incident `member` belongs to, if it is still below down
/// and its group is down on any member failing. Under any other rule one
/// member down is not the group down: the next judgement raises it by the
/// rule's own test.
async fn raise_group<'e, E>(db: E, org: OrgId, member: Uuid) -> Result<()>
where
    E: sqlx::PgExecutor<'e>,
{
    sqlx::query(
        "WITH raised AS ( \
             UPDATE incidents g SET status_at_start = 'down', updated_at = now() \
             FROM incidents m, monitor_groups r \
             WHERE m.id = $1 AND m.org_id = $2 AND m.ended_at IS NULL \
               AND g.id = m.group_incident_id AND g.org_id = m.org_id \
               AND g.ended_at IS NULL AND g.status_at_start <> 'down' \
               AND r.id = g.group_id AND r.org_id = g.org_id \
               AND r.down_rule = 'count' AND r.down_count = 1 \
             RETURNING g.id, g.org_id) \
         INSERT INTO incident_events (org_id, incident_id, kind, actor_type, message) \
         SELECT org_id, id, $3, $4, $5 FROM raised",
    )
    .bind(member)
    .bind(org.0)
    .bind(IncidentEventKind::Note.as_db_str())
    .bind(ActorType::System.as_db_str())
    .bind(crate::storage::group_incidents::GROUP_RAISED_NOTE)
    .execute(db)
    .await
    .context("incident escalate group")?;
    Ok(())
}

fn status_to_db(s: CheckStatus) -> Option<&'static str> {
    match s {
        CheckStatus::Down => Some("down"),
        CheckStatus::Degraded => Some("degraded"),
        CheckStatus::Error => Some("error"),
        CheckStatus::Up => None,
    }
}
