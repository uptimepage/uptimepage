//! A group that alerts as one, judged by its rule. While the rule holds, the
//! group has one open incident with every failing member attached to it. Below
//! the rule a failing member waits: its own incident is open, attached to
//! nothing, and pages nobody.
//!
//! LOCK ORDER: the group row (`FOR NO KEY UPDATE`), then the group incident,
//! then member incidents in id order, each incident by its advisory lock and
//! then its row. Every judgement starts at the group row, so no two of them
//! and no close can slip past each other. A path that locks more than one
//! member holds the group row first.

use anyhow::anyhow;
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

use crate::domain::{
    DownRule, GroupRule, GroupStanding, GroupTally, IncidentEventKind, MemberCounts,
    NotificationReason, OrgId,
};
use crate::error::{AppError, Result};
use crate::storage::db;
use crate::storage::locks::{advisory_xact_lock, incident_lock_key};

/// What a member incident's route step did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attach {
    /// Joined the group's open incident, or opened it (`opened`), as member
    /// number `seq`.
    Joined {
        group_incident: Uuid,
        seq: i32,
        opened: bool,
    },
    /// Counted, with the group below its rule: it waits, and nobody is paged.
    Waiting,
    /// Not routed to a group, or its group was deleted: it pages on its own.
    Standalone,
    /// Nothing to do now: closed, attached or waiting already, or not shown
    /// failing since its monitor came back, which leaves it owed.
    Settled,
}

/// What a judgement did to the group's own incident.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupChange {
    None,
    /// The rule started to hold: this incident opened, owed its first page.
    Opened(Uuid),
    /// The rule stopped holding: this incident closed, owed its notice.
    Closed(Uuid),
}

#[derive(sqlx::FromRow)]
struct Member {
    id: Uuid,
    started_at: DateTime<Utc>,
    target_id: Option<Uuid>,
    target_name: Option<String>,
}

/// A group's rule and what it does below it, read under the group's lock.
struct Judged {
    rule: GroupRule,
    notice: bool,
}

/// A group's members counted under its lock.
#[derive(Debug, Clone, Copy)]
struct Counted {
    tally: GroupTally,
    /// The failing members whose check errored.
    errored: u32,
}

impl Counted {
    /// The status the group's incident opens in: down by
    /// [`GroupTally::is_down`], error when it takes the members whose check
    /// errored to make as many as the rule asks, degraded otherwise.
    fn opens_as(self, rule: GroupRule) -> &'static str {
        let tally = self.tally;
        if tally.is_down(rule) {
            "down"
        } else if self.errored >= 1 && tally.down + self.errored >= tally.need(rule) {
            "error"
        } else {
            "degraded"
        }
    }
}

/// Why a judgement that no member's opening asked for runs.
#[derive(Debug, Clone, Copy)]
enum Cause<'a> {
    /// A counted member closed. `gone` are the monitors being deleted with
    /// it, which no longer hold the group up.
    Left { left: MemberLeft, gone: &'a [Uuid] },
    /// Something no incident records: a pause, a window, a rule edit, a
    /// member joining or leaving.
    Sweep,
}

/// Takes the group row that attach, close and membership writes serialise on.
/// False when the group is gone.
pub(crate) async fn lock_group(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    id: Uuid,
) -> Result<bool> {
    let found: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM monitor_groups WHERE id = $1 AND org_id = $2 FOR NO KEY UPDATE",
    )
    .bind(id)
    .bind(org.0)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db("lock group"))?;
    Ok(found.is_some())
}

pub(crate) async fn lock_incident(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    id: Uuid,
) -> Result<bool> {
    advisory_xact_lock(&mut **tx, &incident_lock_key(id))
        .await
        .map_err(db("incident lock"))?;
    let open: Option<bool> = sqlx::query_scalar(
        "SELECT ended_at IS NULL FROM incidents WHERE id = $1 AND org_id = $2 FOR UPDATE",
    )
    .bind(id)
    .bind(org.0)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db("lock incident"))?;
    Ok(open == Some(true))
}

/// A rule this build cannot read is an error, never the default: read as
/// "any member", a group set to wait for all of them would page on the first.
pub(crate) fn decode_rule(down_rule: &str, down_count: i32) -> Result<GroupRule> {
    let rule = DownRule::from_db_str(down_rule)
        .ok_or_else(|| AppError::Other(anyhow!("unknown group rule {down_rule:?}")))?;
    Ok(GroupRule {
        rule,
        count: down_count.max(1) as u32,
    })
}

/// Takes the group row and reads its rule. `None` when the group is gone.
async fn lock_group_rule(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    id: Uuid,
) -> Result<Option<Judged>> {
    let row: Option<(String, i32, bool)> = sqlx::query_as(
        "SELECT down_rule, down_count, below_rule_notice FROM monitor_groups \
         WHERE id = $1 AND org_id = $2 FOR NO KEY UPDATE",
    )
    .bind(id)
    .bind(org.0)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db("lock group rule"))?;
    row.map(|(rule, count, notice)| {
        Ok(Judged {
            rule: decode_rule(&rule, count)?,
            notice,
        })
    })
    .transpose()
}

/// Takes the group's open incident, if it has one.
async fn lock_open_incident(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    group: Uuid,
) -> Result<Option<Uuid>> {
    let open: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM incidents \
         WHERE org_id = $1 AND group_id = $2 AND origin = 'group' AND ended_at IS NULL",
    )
    .bind(org.0)
    .bind(group)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db("open group incident"))?;
    match open {
        Some(id) if lock_incident(tx, org, id).await? => Ok(Some(id)),
        _ => Ok(None),
    }
}

/// Whether the monitor aliased `t` is watched: it is not paused, and neither
/// its plan nor a maintenance window holds its alerts.
fn watched_sql() -> String {
    format!(
        "t.enabled AND t.plan_hold_at IS NULL AND NOT {window}",
        window = crate::storage::suppressing_window_sql("t.id", "t.org_id"),
    )
}

/// Whether the monitor aliased `t` could fail: it is watched and probed.
pub(crate) fn could_fail_sql() -> String {
    format!(
        "{watched} AND NOT EXISTS (SELECT 1 FROM monitor_silence_state s \
                                   WHERE s.target_id = t.id AND s.org_id = t.org_id \
                                     AND s.resolved_at IS NULL)",
        watched = watched_sql(),
    )
}

/// Whether the open incident `m` of the monitor `t` counts as a failure: the
/// monitor is watched, and a check has shown the failure since it last came
/// back from a pause or a plan hold. Losing sight of a monitor is no hold, so
/// one whose monitoring stopped while it was failing still counts.
pub(crate) fn failing_sql() -> String {
    format!("{} AND m.unconfirmed_since IS NULL", watched_sql())
}

/// Whether the monitor aliased `t` is in a rule's count at all, failing or
/// holding the group up.
pub(crate) fn in_count_sql() -> String {
    format!(
        "COALESCE((SELECT {failing} FROM incidents m \
                   WHERE m.org_id = t.org_id AND {OPEN}), {could_fail})",
        failing = failing_sql(),
        could_fail = could_fail_sql(),
    )
}

/// An incident the group has taken: attached to its open incident, waiting
/// below its rule, or being routed now. `$2` the group, `$3` the incident
/// being routed, `$4` the group's open incident.
const TAKEN: &str = "m.origin = 'monitor' AND m.ended_at IS NULL \
     AND (m.group_incident_id = $4 \
          OR (m.routed_group_id = $2 AND m.group_incident_id IS NULL \
              AND (m.group_waiting_since IS NOT NULL OR m.id = $3)))";

/// An incident the judge counts as failing: one the group has taken that
/// counts as a failure. A monitor paused or held after it failed leaves the
/// count until a check shows it failing again.
fn counted_sql() -> String {
    format!(
        "{TAKEN} AND EXISTS (SELECT 1 FROM targets t \
                             WHERE t.org_id = m.org_id AND t.id = m.target_id AND {})",
        failing_sql()
    )
}

/// The open incident of target `t`.
const OPEN: &str = "m.org_id = t.org_id AND m.target_id = t.id AND m.origin = 'monitor' \
     AND m.ended_at IS NULL";
/// An incident still owed its route step here.
const OWED_ROUTE: &str = "m.routed_group_id = $2 AND m.page_owed_at IS NOT NULL \
     AND m.group_incident_id IS NULL AND m.group_waiting_since IS NULL \
     AND m.id IS DISTINCT FROM $3";

/// Counts the group's members under its lock. Failing: open incidents routed
/// here that are attached to `group_incident` or waiting, with `opening`
/// counted as one of them. Holding: members that could fail and have no open
/// incident. Pending: failures still owed their route step here, whichever
/// group their monitor is in now, so members failing together are judged
/// together. A member that is paused,
/// held by the plan or in a window that holds alerts is in none of the three,
/// and neither is one back from a pause or a hold whose failure no check has
/// shown since.
async fn tally(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    group: Uuid,
    opening: Option<Uuid>,
    group_incident: Option<Uuid>,
    gone: &[Uuid],
) -> Result<Counted> {
    let could_fail = format!(
        "t.org_id = $1 AND t.group_id = $2 AND t.id <> ALL($5) AND {}",
        could_fail_sql()
    );
    let failing = failing_sql();
    let counted = counted_sql();
    let (failing, down, errored, holding, pending): (i64, i64, i64, i64, i64) =
        sqlx::query_as(&format!(
            "SELECT (SELECT count(*) FROM incidents m WHERE m.org_id = $1 AND {counted}), \
                (SELECT count(*) FROM incidents m WHERE m.org_id = $1 AND {counted} \
                    AND m.status_at_start = 'down'), \
                (SELECT count(*) FROM incidents m WHERE m.org_id = $1 AND {counted} \
                    AND m.status_at_start = 'error'), \
                (SELECT count(*) FROM targets t WHERE {could_fail} \
                    AND NOT EXISTS (SELECT 1 FROM incidents m WHERE {OPEN})), \
                (SELECT count(*) FROM incidents m \
                    JOIN targets t ON t.org_id = m.org_id AND t.id = m.target_id \
                    WHERE m.org_id = $1 AND m.origin = 'monitor' AND m.ended_at IS NULL \
                      AND t.id <> ALL($5) AND {OWED_ROUTE} AND {failing})"
        ))
        .bind(org.0)
        .bind(group)
        .bind(opening)
        .bind(group_incident)
        .bind(gone)
        .fetch_one(&mut **tx)
        .await
        .map_err(db("count group members"))?;
    let n = |v: i64| v.clamp(0, i64::from(u32::MAX)) as u32;
    Ok(Counted {
        tally: GroupTally {
            counts: MemberCounts {
                failing: n(failing),
                holding: n(holding),
                pending: n(pending),
            },
            down: n(down),
        },
        errored: n(errored),
    })
}

/// A routed member incident's route step, judged by its group's rule: it
/// joins the group's open incident, or opens one owed its first page with
/// every waiting member attached, or waits. Its own page is settled either
/// way: the group pages for it, or nobody does. One whose failure no check
/// has shown since its monitor came back is left as it is, still owed.
pub async fn attach_member(pool: &PgPool, org: OrgId, member: Uuid) -> Result<Attach> {
    let mut tx = pool.begin().await.map_err(db("attach: begin"))?;
    let route: Option<(Option<Uuid>, bool)> = sqlx::query_as(
        "SELECT routed_group_id, ended_at IS NULL AND group_incident_id IS NULL \
                 AND group_waiting_since IS NULL \
         FROM incidents WHERE id = $1 AND org_id = $2 AND origin = 'monitor'",
    )
    .bind(member)
    .bind(org.0)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db("attach: read route"))?;
    let Some((route, pending)) = route else {
        return Ok(Attach::Settled);
    };
    if !pending {
        return Ok(Attach::Settled);
    }
    let Some(group) = route else {
        return Ok(Attach::Standalone);
    };
    let Some(judged) = lock_group_rule(&mut tx, org, group).await? else {
        return Ok(Attach::Standalone);
    };
    let group_incident = lock_open_incident(&mut tx, org, group).await?;

    advisory_xact_lock(&mut *tx, &incident_lock_key(member))
        .await
        .map_err(db("attach: member lock"))?;
    let still: Option<Member> = sqlx::query_as(
        "SELECT id, started_at, target_id, target_name FROM incidents \
             WHERE id = $1 AND org_id = $2 AND routed_group_id = $3 \
                 AND ended_at IS NULL AND group_incident_id IS NULL \
                 AND group_waiting_since IS NULL AND unconfirmed_since IS NULL \
             FOR UPDATE",
    )
    .bind(member)
    .bind(org.0)
    .bind(group)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db("attach: lock member"))?;
    let Some(opening) = still else {
        return Ok(Attach::Settled);
    };

    let counted = tally(&mut tx, org, group, Some(member), group_incident, &[]).await?;
    let tally = counted.tally;
    let attach = match group_incident {
        Some(group_incident) => {
            if tally.is_down(judged.rule) {
                raise(&mut tx, org, group_incident).await?;
            }
            let seq = join(&mut tx, org, group_incident, &opening).await?;
            Attach::Joined {
                group_incident,
                seq,
                opened: false,
            }
        }
        None if judged.rule.holds(tally.counts) => {
            let (group_incident, seq) = open_group_incident(
                &mut tx,
                org,
                group,
                Some(&opening),
                counted.opens_as(judged.rule),
            )
            .await?;
            Attach::Joined {
                group_incident,
                seq,
                opened: true,
            }
        }
        None => {
            wait(
                &mut tx,
                org,
                &[member],
                judged.notice,
                &format!("{}. Nobody was alerted.", tally.standing(judged.rule)),
            )
            .await?;
            Attach::Waiting
        }
    };
    tx.commit().await.map_err(db("attach: commit"))?;
    Ok(attach)
}

/// Judges a group nothing was opened or closed in: the rule may hold or have
/// stopped holding through a pause, a window, a rule edit or a membership
/// change. `None` when the group is gone.
pub async fn judge_group(pool: &PgPool, org: OrgId, group: Uuid) -> Result<Option<GroupChange>> {
    let mut tx = pool.begin().await.map_err(db("judge group: begin"))?;
    let Some(judged) = lock_group_rule(&mut tx, org, group).await? else {
        return Ok(None);
    };
    let change = settle(&mut tx, org, group, &judged, Cause::Sweep).await?;
    tx.commit().await.map_err(db("judge group: commit"))?;
    Ok(Some(change))
}

/// The group as the next judgement will find it, read without its lock: what
/// a form shows before a rule is saved, never what decides anything.
pub async fn standing(pool: &PgPool, org: OrgId, group: Uuid) -> Result<GroupStanding> {
    let mut tx = pool.begin().await.map_err(db("group standing: begin"))?;
    let open = open_incident(&mut *tx, org, group).await?;
    let tally = tally(&mut tx, org, group, None, open, &[]).await?.tally;
    Ok(GroupStanding {
        counts: tally.counts,
        open: open.is_some(),
    })
}

async fn open_incident<'e>(
    conn: impl sqlx::PgExecutor<'e>,
    org: OrgId,
    group: Uuid,
) -> Result<Option<Uuid>> {
    sqlx::query_scalar(
        "SELECT id FROM incidents \
         WHERE org_id = $1 AND group_id = $2 AND origin = 'group' AND ended_at IS NULL",
    )
    .bind(org.0)
    .bind(group)
    .fetch_optional(conn)
    .await
    .map_err(db("group's open incident"))
}

/// Where the count [`standing`] gives parts from the members failing now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CountGap {
    /// Members failing now whose incident the group never took and is not
    /// about to.
    pub left_out: u32,
    /// Failures the judge counts whose monitor is a member no longer.
    pub former: u32,
}

/// Read without the group's lock, for a form to explain its two counts.
pub async fn count_gap(pool: &PgPool, org: OrgId, group: Uuid) -> Result<CountGap> {
    let open = open_incident(pool, org, group).await?;
    let (left_out, former): (i64, i64) = sqlx::query_as(&format!(
        "SELECT (SELECT count(*) FROM targets t \
                 WHERE t.org_id = $1 AND t.group_id = $2 \
                   AND EXISTS (SELECT 1 FROM incidents m WHERE {OPEN} AND {failing}) \
                   AND NOT EXISTS (SELECT 1 FROM incidents m \
                                   WHERE {OPEN} AND ({TAKEN} OR {OWED_ROUTE}))), \
                (SELECT count(*) FROM incidents m WHERE m.org_id = $1 AND {counted} \
                   AND NOT EXISTS (SELECT 1 FROM targets g WHERE g.org_id = m.org_id \
                        AND g.id = m.target_id AND g.group_id = $2))",
        failing = failing_sql(),
        counted = counted_sql(),
    ))
    .bind(org.0)
    .bind(group)
    .bind(None::<Uuid>)
    .bind(open)
    .fetch_one(pool)
    .await
    .map_err(db("group count gap"))?;
    let n = |v: i64| u32::try_from(v).unwrap_or(u32::MAX);
    Ok(CountGap {
        left_out: n(left_out),
        former: n(former),
    })
}

/// The most groups one scan for judgements returns.
pub const MAX_DUE_GROUPS: usize = 1000;

/// Cross-org groups a sweep has to judge: every group with a waiting member
/// and every group with an open incident, since a pause, a hold or a window
/// can change either's count with no incident to record it. They stay due
/// while that lasts, so a caller with more than `limit` of them passes the
/// last one it judged as `after` to reach the rest.
pub async fn due_group_judgements(
    pool: &PgPool,
    after: Option<(OrgId, Uuid)>,
    limit: usize,
) -> Result<Vec<(OrgId, Uuid)>> {
    let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT org_id, group_id FROM ( \
             SELECT org_id, routed_group_id AS group_id FROM incidents \
             WHERE group_waiting_since IS NOT NULL AND group_incident_id IS NULL \
               AND ended_at IS NULL AND routed_group_id IS NOT NULL \
             UNION \
             SELECT org_id, group_id FROM incidents \
             WHERE origin = 'group' AND ended_at IS NULL AND group_id IS NOT NULL) due \
         WHERE $2::uuid IS NULL OR (org_id, group_id) > ($2, $3) \
         ORDER BY 1, 2 LIMIT $1",
    )
    .bind(limit.clamp(1, MAX_DUE_GROUPS) as i64)
    .bind(after.map(|(org, _)| org.0))
    .bind(after.map(|(_, group)| group))
    .fetch_all(pool)
    .await
    .map_err(db("due group judgements"))?;
    Ok(rows.into_iter().map(|(org, g)| (OrgId(org), g)).collect())
}

/// A member waiting below its group's rule, as its notice words it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BelowRule {
    pub group: Uuid,
    pub group_name: String,
    /// Degraded, not down.
    pub degraded: bool,
    /// "1 of 4 failing, alerts at 4".
    pub standing: String,
    /// The notice is owed and due now: the member counts as failing and is not
    /// recovering, and the rule would not hold once the failures still owed
    /// their route step are judged, when the group is about to alert instead.
    pub due: bool,
}

/// How `member` stands below its group's rule now. `None` unless it is open,
/// waiting and its group exists. Read with no lock: it words a notice, and
/// recording one decides under the member's lock whether it is still owed.
pub async fn below_rule(pool: &PgPool, org: OrgId, member: Uuid) -> Result<Option<BelowRule>> {
    let mut tx = pool.begin().await.map_err(db("below rule: begin"))?;
    let row: Option<(Uuid, String, bool, bool, String, i32)> = sqlx::query_as(&format!(
        "SELECT g.id, g.name, m.status_at_start <> 'down', \
                m.below_rule_owed_at IS NOT NULL AND m.recovering_since IS NULL AND {failing}, \
                g.down_rule, g.down_count \
         FROM incidents m \
         JOIN monitor_groups g ON g.id = m.routed_group_id AND g.org_id = m.org_id \
         JOIN targets t ON t.id = m.target_id AND t.org_id = m.org_id \
         WHERE m.id = $1 AND m.org_id = $2 AND m.origin = 'monitor' AND m.ended_at IS NULL \
           AND m.group_incident_id IS NULL AND m.group_waiting_since IS NOT NULL",
        failing = failing_sql(),
    ))
    .bind(member)
    .bind(org.0)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db("below rule: read member"))?;
    let Some((group, group_name, degraded, owed_now, rule, count)) = row else {
        return Ok(None);
    };
    let rule = decode_rule(&rule, count)?;
    let tally = tally(&mut tx, org, group, None, None, &[]).await?.tally;
    Ok(Some(BelowRule {
        group,
        group_name,
        degraded,
        standing: tally.standing(rule),
        due: owed_now && !rule.keeps_open(tally.counts),
    }))
}

/// The longest a notice below the rule waits for the rest of its group to be
/// checked: members checked hours apart would otherwise hold it for hours.
const NOTICE_HOLD_CAP_SECS: f64 = 300.0;

/// Cross-org members whose notice below the rule is due. Each waits until the
/// members of its group still up have been checked again, at most
/// [`NOTICE_HOLD_CAP_SECS`], plus `grace_secs`: members failing together
/// confirm that far apart, and the group alerting meanwhile drops the notice.
/// Each one listed comes due again `grace_secs` later, behind the rest, so one
/// not sent yet is tried again soon and never holds up the others.
pub async fn due_below_rule_notices(
    pool: &PgPool,
    grace_secs: i64,
    limit: usize,
) -> Result<Vec<(OrgId, Uuid)>> {
    let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(&format!(
        "WITH due AS ( \
             SELECT i.id, i.org_id, hold.secs FROM incidents i \
             CROSS JOIN LATERAL (SELECT LEAST($3::double precision, COALESCE( \
                 (SELECT max(t.interval_secs) FROM targets t \
                  WHERE t.org_id = i.org_id AND t.group_id = i.routed_group_id \
                    AND {could_fail} \
                    AND NOT EXISTS (SELECT 1 FROM incidents m WHERE {OPEN})), 0)) AS secs) hold \
             WHERE i.below_rule_owed_at <= now() - make_interval(secs => $1::double precision) \
               AND i.ended_at IS NULL \
               AND i.below_rule_owed_at \
                   <= now() - make_interval(secs => $1::double precision + hold.secs) \
             ORDER BY i.below_rule_owed_at LIMIT $2 FOR UPDATE OF i SKIP LOCKED) \
         UPDATE incidents i SET below_rule_owed_at = now() - make_interval(secs => due.secs) \
         FROM due WHERE i.id = due.id AND i.org_id = due.org_id \
         RETURNING i.org_id, i.id",
        could_fail = could_fail_sql(),
    ))
    .bind(grace_secs.max(0) as f64)
    .bind((limit as i64).clamp(1, 1000))
    .bind(NOTICE_HOLD_CAP_SECS)
    .fetch_all(pool)
    .await
    .map_err(db("due notices below the rule"))?;
    Ok(rows.into_iter().map(|(org, id)| (OrgId(org), id)).collect())
}

/// The members still down when `group_incident` closed below its rule, as its
/// closing notice names them. Empty for one that closed with its last member.
pub async fn still_down_at_close(
    pool: &PgPool,
    org: OrgId,
    group_incident: Uuid,
) -> Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT m.target_name FROM incident_events e \
         CROSS JOIN LATERAL jsonb_array_elements_text(e.detail -> 'still_down') \
             WITH ORDINALITY AS d(id, ord) \
         JOIN incidents m ON m.id = d.id::uuid AND m.org_id = e.org_id \
         WHERE e.incident_id = $1 AND e.org_id = $2 AND e.kind = $3 \
           AND m.target_name IS NOT NULL \
         ORDER BY d.ord",
    )
    .bind(group_incident)
    .bind(org.0)
    .bind(IncidentEventKind::Resolved.as_db_str())
    .fetch_all(pool)
    .await
    .map_err(db("members still down at close"))
}

/// Applies the rule to a group whose row is held: opens its incident when the
/// rule holds and it has none, closes it when the rule stopped holding, and
/// raises an open one to down by the rule's own test.
async fn settle(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    group: Uuid,
    judged: &Judged,
    cause: Cause<'_>,
) -> Result<GroupChange> {
    let group_incident = lock_open_incident(tx, org, group).await?;
    let gone = match cause {
        Cause::Left { gone, .. } => gone,
        Cause::Sweep => &[],
    };
    let counted = tally(tx, org, group, None, group_incident, gone).await?;
    let tally = counted.tally;
    let holds = judged.rule.holds(tally.counts);
    match group_incident {
        None if holds => {
            let (opened, _) =
                open_group_incident(tx, org, group, None, counted.opens_as(judged.rule)).await?;
            Ok(GroupChange::Opened(opened))
        }
        None => Ok(GroupChange::None),
        Some(open) if holds => {
            if tally.is_down(judged.rule) {
                raise(tx, org, open).await?;
            }
            Ok(GroupChange::None)
        }
        Some(_) if judged.rule.keeps_open(tally.counts) => Ok(GroupChange::None),
        Some(open) => {
            close_group_incident(tx, org, open, cause, &tally.standing(judged.rule)).await?;
            Ok(GroupChange::Closed(open))
        }
    }
}

/// Opens the group's incident, owed its first page, and attaches every
/// waiting member and `opening` to it in the order they failed. Returns the
/// number `opening` got, or the last one handed out.
///
/// It starts when the rule became true: at the latest failure among its
/// members when one of them opening made it so, and now when something else
/// did.
async fn open_group_incident(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    group: Uuid,
    opening: Option<&Member>,
    status: &'static str,
) -> Result<(Uuid, i32)> {
    let waiting: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM incidents \
         WHERE org_id = $1 AND routed_group_id = $2 AND origin = 'monitor' \
           AND ended_at IS NULL AND group_incident_id IS NULL \
           AND group_waiting_since IS NOT NULL ORDER BY id",
    )
    .bind(org.0)
    .bind(group)
    .fetch_all(&mut **tx)
    .await
    .map_err(db("waiting members"))?;
    for member in &waiting {
        advisory_xact_lock(&mut **tx, &incident_lock_key(*member))
            .await
            .map_err(db("waiting member lock"))?;
    }
    let mut members: Vec<Member> = sqlx::query_as(
        "SELECT id, started_at, target_id, target_name FROM incidents \
         WHERE id = ANY($1) AND org_id = $2 AND routed_group_id = $3 \
           AND ended_at IS NULL AND group_incident_id IS NULL \
           AND group_waiting_since IS NOT NULL \
         ORDER BY id FOR UPDATE",
    )
    .bind(&waiting)
    .bind(org.0)
    .bind(group)
    .fetch_all(&mut **tx)
    .await
    .map_err(db("lock waiting members"))?;
    retire_unsent_notices(tx, org, &waiting, "the group alerted instead").await?;
    let started_at = opening.map(|o| {
        members
            .iter()
            .map(|m| m.started_at)
            .fold(o.started_at, DateTime::max)
    });
    if let Some(o) = opening {
        members.push(Member {
            id: o.id,
            started_at: o.started_at,
            target_id: o.target_id,
            target_name: o.target_name.clone(),
        });
    }
    members.sort_by_key(|m| (m.started_at, m.id));

    let group_incident: Uuid = sqlx::query_scalar(
        "INSERT INTO incidents \
             (org_id, group_id, origin, started_at, status_at_start, visibility, page_owed_at) \
         VALUES ($1, $2, 'group', COALESCE($3, now()), $4, 'internal', now()) RETURNING id",
    )
    .bind(org.0)
    .bind(group)
    .bind(started_at)
    .bind(status)
    .fetch_one(&mut **tx)
    .await
    .map_err(db("open group incident"))?;
    let mut seq = 0;
    let mut opening_seq = None;
    for m in &members {
        seq = join(tx, org, group_incident, m).await?;
        if opening.is_some_and(|o| o.id == m.id) {
            opening_seq = Some(seq);
        }
    }
    Ok((group_incident, opening_seq.unwrap_or(seq)))
}

/// Attaches a member, locked by the caller, to the group's incident as its
/// next member. Its own page and its wait are over: the group pages for it.
async fn join(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    group_incident: Uuid,
    member: &Member,
) -> Result<i32> {
    let seq: i32 = sqlx::query_scalar(
        "UPDATE incidents SET member_seq = member_seq + 1, updated_at = now() \
         WHERE id = $1 AND org_id = $2 RETURNING member_seq",
    )
    .bind(group_incident)
    .bind(org.0)
    .fetch_one(&mut **tx)
    .await
    .map_err(db("attach: number member"))?;
    sqlx::query(
        "UPDATE incidents SET group_incident_id = $3, group_member_seq = $4, \
             page_owed_at = NULL, group_waiting_since = NULL, below_rule_owed_at = NULL, \
             updated_at = now() \
         WHERE id = $1 AND org_id = $2",
    )
    .bind(member.id)
    .bind(org.0)
    .bind(group_incident)
    .bind(seq)
    .execute(&mut **tx)
    .await
    .map_err(db("attach: join"))?;
    log_member_event(
        tx,
        org,
        group_incident,
        IncidentEventKind::MemberDown,
        member.id,
        member.target_id,
        member.target_name.clone(),
        Some(seq),
    )
    .await?;
    Ok(seq)
}

/// Marks member incidents, locked by the caller, as waiting below the rule.
/// From here only a judgement reads them: their own page is no longer owed.
/// `owes_notice` is for a member waiting for the first time, when its group
/// tells its channels about members below the rule.
async fn wait(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    members: &[Uuid],
    owes_notice: bool,
    message: &str,
) -> Result<()> {
    sqlx::query(
        "UPDATE incidents SET group_incident_id = NULL, group_member_seq = NULL, \
             group_waiting_since = now(), page_owed_at = NULL, \
             below_rule_owed_at = CASE WHEN $3 THEN now() END, updated_at = now() \
         WHERE id = ANY($1) AND org_id = $2",
    )
    .bind(members)
    .bind(org.0)
    .bind(owes_notice)
    .execute(&mut **tx)
    .await
    .map_err(db("mark waiting"))?;
    sqlx::query(
        "INSERT INTO incident_events (org_id, incident_id, kind, actor_type, message) \
         SELECT $1, m, $3, 'system', $4 FROM unnest($2::uuid[]) AS m",
    )
    .bind(org.0)
    .bind(members)
    .bind(IncidentEventKind::GroupWaiting.as_db_str())
    .bind(message)
    .execute(&mut **tx)
    .await
    .map_err(db("log waiting"))?;
    Ok(())
}

/// A notice below the rule that never got out must not arrive after its
/// member is paged for, by its group or on its own, or come back to life when
/// the member waits again. `why` is kept on the rows.
pub(crate) async fn retire_unsent_notices(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    members: &[Uuid],
    why: &str,
) -> Result<()> {
    // Locked in id order, as a channel delete locks its channel's rows.
    sqlx::query(
        "WITH unsent AS ( \
             SELECT id FROM incident_notifications \
             WHERE org_id = $1 AND incident_id = ANY($2) AND reason = $3 \
               AND status IN ('queued', 'failed') \
             ORDER BY id FOR UPDATE) \
         UPDATE incident_notifications n \
         SET status = 'suppressed', next_attempt_at = NULL, error = $4 \
         FROM unsent WHERE n.id = unsent.id AND n.org_id = $1",
    )
    .bind(org.0)
    .bind(members)
    .bind(NotificationReason::BelowRule.as_db_str())
    .bind(why)
    .execute(&mut **tx)
    .await
    .map_err(db("retire notices below the rule"))?;
    Ok(())
}

/// Raises a group incident to down, leaving a line on its timeline. Never
/// lowers one.
async fn raise(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    group_incident: Uuid,
) -> Result<()> {
    let raised = sqlx::query(
        "UPDATE incidents SET status_at_start = 'down', updated_at = now() \
         WHERE id = $1 AND org_id = $2 AND status_at_start <> 'down'",
    )
    .bind(group_incident)
    .bind(org.0)
    .execute(&mut **tx)
    .await
    .map_err(db("raise group incident"))?;
    if raised.rows_affected() > 0 {
        note_group_raised(tx, org, group_incident).await?;
    }
    Ok(())
}

/// Closes a group incident whose rule stopped holding and sends its members
/// still down back to waiting, owing no notice: the group's closing notice
/// names them. It ends with the latest of its members' recoveries when one of
/// them closing took it below the rule, and now when something else did.
async fn close_group_incident(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    group_incident: Uuid,
    cause: Cause<'_>,
    standing: &str,
) -> Result<()> {
    let (by_member, deleted, deleted_by) = match cause {
        Cause::Left {
            left: MemberLeft::Recovered,
            ..
        } => (true, false, None),
        Cause::Left {
            left: MemberLeft::Deleted(by),
            ..
        } => (true, true, by),
        Cause::Sweep => (false, false, None),
    };
    sqlx::query(
        "UPDATE incidents i SET ended_at = e.at, \
             duration_secs = GREATEST(0, EXTRACT(EPOCH FROM (e.at - i.started_at))::int), \
             state = 'resolved', resolved_by = $4, next_escalation_at = NULL, \
             recovering_since = NULL, closing_notice_at = now(), resolved_at = now(), \
             closed_by_monitor_delete = $3, updated_at = now() \
         FROM (SELECT GREATEST(g.started_at, COALESCE( \
                          (SELECT max(m.ended_at) FROM incidents m \
                            WHERE $5 AND m.org_id = $2 AND m.group_incident_id = $1), \
                          now())) AS at \
                 FROM incidents g WHERE g.id = $1 AND g.org_id = $2) e \
         WHERE i.id = $1 AND i.org_id = $2 AND i.ended_at IS NULL",
    )
    .bind(group_incident)
    .bind(org.0)
    .bind(deleted)
    .bind(deleted_by.map(|u| u.0))
    .bind(by_member)
    .execute(&mut **tx)
    .await
    .map_err(db("close group incident"))?;

    let open: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM incidents \
         WHERE org_id = $1 AND group_incident_id = $2 AND ended_at IS NULL ORDER BY id",
    )
    .bind(org.0)
    .bind(group_incident)
    .fetch_all(&mut **tx)
    .await
    .map_err(db("members still down"))?;
    if open.is_empty() {
        return Ok(());
    }
    for member in &open {
        advisory_xact_lock(&mut **tx, &incident_lock_key(*member))
            .await
            .map_err(db("member still down lock"))?;
    }
    let down: Vec<(Uuid, Option<String>)> = sqlx::query_as(
        "SELECT id, target_name FROM incidents \
         WHERE id = ANY($1) AND org_id = $2 AND group_incident_id = $3 AND ended_at IS NULL \
         ORDER BY id FOR UPDATE",
    )
    .bind(&open)
    .bind(org.0)
    .bind(group_incident)
    .fetch_all(&mut **tx)
    .await
    .map_err(db("lock members still down"))?;
    let ids: Vec<Uuid> = down.iter().map(|(id, _)| *id).collect();
    let names: Vec<String> = down.into_iter().filter_map(|(_, n)| n).collect();
    wait(
        tx,
        org,
        &ids,
        false,
        &format!("The group is below its rule again: {standing}. Still down, nobody is alerted."),
    )
    .await?;
    sqlx::query(
        "INSERT INTO incident_events (org_id, incident_id, kind, actor_type, detail, message) \
         VALUES ($1, $2, $3, 'system', jsonb_build_object('still_down', $4::uuid[]), $5)",
    )
    .bind(org.0)
    .bind(group_incident)
    .bind(IncidentEventKind::Resolved.as_db_str())
    .bind(&ids)
    .bind(crate::domain::below_rule_closed_message(&names))
    .execute(&mut **tx)
    .await
    .map_err(db("log group incident close"))?;
    Ok(())
}

/// What [`lock_group_of`] took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GroupLock {
    /// Not a group incident, or its group already deleted: nothing to take.
    NotGroup,
    /// The group incident's group row, held until the transaction ends.
    Held,
    /// Its group was deleted since the incident was read.
    Gone,
}

/// Takes a group incident's group row, which attach and close take before any
/// incident's, ahead of the incident's own locks.
pub(crate) async fn lock_group_of(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    incident: Uuid,
) -> Result<GroupLock> {
    let group: Option<Uuid> = sqlx::query_scalar(
        "SELECT group_id FROM incidents WHERE id = $1 AND org_id = $2 AND origin = 'group'",
    )
    .bind(incident)
    .bind(org.0)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db("group of incident"))?
    .flatten();
    let Some(group) = group else {
        return Ok(GroupLock::NotGroup);
    };
    Ok(match lock_group(tx, org, group).await? {
        true => GroupLock::Held,
        false => GroupLock::Gone,
    })
}

/// Takes the group row of a member incident that is routed and attached to
/// nothing, ahead of the incident's own locks, and returns the group. Such a
/// member counts for its group's rule or may come to, so a resolve of it is
/// judged under the row a judgement holds. `None` for any other incident, and
/// once the group is gone.
pub(crate) async fn lock_route_of(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    incident: Uuid,
) -> Result<Option<Uuid>> {
    let group: Option<Uuid> = sqlx::query_scalar(
        "SELECT routed_group_id FROM incidents \
         WHERE id = $1 AND org_id = $2 AND origin = 'monitor' AND group_incident_id IS NULL",
    )
    .bind(incident)
    .bind(org.0)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db("route of incident"))?
    .flatten();
    match group {
        Some(group) if lock_group(tx, org, group).await? => Ok(Some(group)),
        _ => Ok(None),
    }
}

/// Where a routed member's close stands once [`lock_for_member_close`] holds
/// its locks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MemberClose {
    /// No longer open.
    Gone,
    /// Its group was deleted since the route was read, which cleared the
    /// route: it closes as a monitor of its own.
    Unrouted,
    /// Still routed, with the group's locks held.
    Routed,
}

/// Takes the locks a routed member's close needs ahead of the member row: its
/// group's row and, when attached, the group incident.
pub(crate) async fn lock_for_member_close(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    member: Uuid,
    group: Uuid,
) -> Result<MemberClose> {
    if !lock_group(tx, org, group).await? {
        return Ok(MemberClose::Unrouted);
    }
    let attached: Option<Option<Uuid>> = sqlx::query_scalar(
        "SELECT group_incident_id FROM incidents \
         WHERE id = $1 AND org_id = $2 AND routed_group_id = $3 AND ended_at IS NULL",
    )
    .bind(member)
    .bind(org.0)
    .bind(group)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db("close: read attachment"))?;
    let Some(attached) = attached else {
        return Ok(MemberClose::Gone);
    };
    if let Some(group_incident) = attached {
        lock_incident(tx, org, group_incident).await?;
    }
    advisory_xact_lock(&mut **tx, &incident_lock_key(member))
        .await
        .map_err(db("close: member lock"))?;
    Ok(MemberClose::Routed)
}

/// Why a routed member's incident closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MemberLeft {
    Recovered,
    /// Its monitor was deleted, by this user when one is named.
    Deleted(Option<crate::domain::UserId>),
}

/// Judges a group after one of its routed members closed, in the close's own
/// transaction, which holds the group row. An attached member's close is
/// recorded on the group incident. The group incident closes once the rule no
/// longer holds: as a recovery, or as the monitor-deleted close when the
/// member that took it below the rule left by its monitor's delete. Its
/// notice then rides `closing_notice_at` like any closed incident's.
pub(crate) async fn member_closed(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    group: Uuid,
    member: Uuid,
    left: MemberLeft,
    gone: &[Uuid],
) -> Result<GroupChange> {
    let Some(judged) = lock_group_rule(tx, org, group).await? else {
        return Ok(GroupChange::None);
    };
    let (target_id, target_name, group_incident): (Option<Uuid>, Option<String>, Option<Uuid>) =
        sqlx::query_as(
            "SELECT target_id, target_name, group_incident_id FROM incidents \
             WHERE id = $1 AND org_id = $2",
        )
        .bind(member)
        .bind(org.0)
        .fetch_one(&mut **tx)
        .await
        .map_err(db("close: read member"))?;
    if let Some(group_incident) = group_incident {
        let kind = match left {
            MemberLeft::Recovered => IncidentEventKind::MemberUp,
            MemberLeft::Deleted(_) => IncidentEventKind::MonitorDeleted,
        };
        log_member_event(
            tx,
            org,
            group_incident,
            kind,
            member,
            target_id,
            target_name,
            None,
        )
        .await?;
    }
    settle(tx, org, group, &judged, Cause::Left { left, gone }).await
}

/// The timeline line a group incident gets when a member takes it to down.
pub(crate) const GROUP_RAISED_NOTE: &str = "raised to down: a member is confirmed down";

async fn note_group_raised(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    group_incident: Uuid,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO incident_events (org_id, incident_id, kind, actor_type, message) \
         VALUES ($1, $2, $3, 'system', $4)",
    )
    .bind(org.0)
    .bind(group_incident)
    .bind(IncidentEventKind::Note.as_db_str())
    .bind(GROUP_RAISED_NOTE)
    .execute(&mut **tx)
    .await
    .map_err(db("note group raised"))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn log_member_event(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    group_incident: Uuid,
    kind: IncidentEventKind,
    member: Uuid,
    target_id: Option<Uuid>,
    target_name: Option<String>,
    seq: Option<i32>,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO incident_events (org_id, incident_id, kind, actor_type, detail, message) \
         VALUES ($1, $2, $3, 'system', \
                 jsonb_strip_nulls(jsonb_build_object('incident_id', $4::uuid, \
                     'target_id', $5::uuid, 'seq', $6::int)), $7)",
    )
    .bind(org.0)
    .bind(group_incident)
    .bind(kind.as_db_str())
    .bind(member)
    .bind(target_id)
    .bind(seq)
    .bind(target_name)
    .execute(&mut **tx)
    .await
    .map_err(db("log member event"))?;
    Ok(())
}
