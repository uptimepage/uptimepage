//! Writes a fan-out makes, and the SQL that decides which pages, digests and
//! notices are due.

use sqlx::PgPool;
use uuid::Uuid;

use crate::domain::{NewIncidentNotification, NotificationReason, OrgId};
use crate::error::Result;
use crate::storage::incident_ops::{Actor, Arming, FanOut, MEMBER_NOTICE_WINDOW_SECS};
use crate::storage::locks::{advisory_xact_lock, incident_lock_key};

use super::transition::{insert_event_tx, reopen_count_tx};

/// An alert incident's source, joined as `s`, is neither paused nor held by
/// the plan. NULL, so false, once the source is gone.
pub(super) const SOURCE_WATCHED: &str = "(s.enabled AND s.plan_hold_at IS NULL)";

/// Arm the ladder an opening found, only while the incident is triggered: an
/// ack or a resolve that landed first cleared the timer, and stays.
pub(super) async fn arm_escalation_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    id: Uuid,
    arm: Option<Arming>,
) -> Result<()> {
    let Some(arm) = arm else {
        return Ok(());
    };
    sqlx::query(
        "UPDATE incidents \
         SET escalation_policy_id = $3, escalation_level = $4, escalation_round = 0, \
             next_escalation_at = $5, updated_at = now() \
         WHERE id = $1 AND org_id = $2 AND state = 'triggered'",
    )
    .bind(id)
    .bind(org.0)
    .bind(arm.policy_id)
    .bind(arm.level)
    .bind(arm.next_at)
    .execute(&mut **tx)
    .await
    .map_err(|e| anyhow::anyhow!("arm escalation: {e}"))?;
    Ok(())
}

/// A group incident is watched while one of its members still down is: on,
/// held by no plan, in no window that holds alerts, and seen failing since it
/// last came back from a pause or a hold. With none of them so, its pages wait
/// as a paused monitor's do. For the incidents row the query names `i`.
pub(super) fn group_watched_sql(i: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM incidents m \
                 JOIN targets mt ON mt.id = m.target_id AND mt.org_id = m.org_id \
                 WHERE m.group_incident_id = {i}.id AND m.org_id = {i}.org_id \
                   AND m.ended_at IS NULL AND m.unconfirmed_since IS NULL \
                   AND mt.enabled AND mt.plan_hold_at IS NULL AND NOT {window})",
        window = crate::storage::suppressing_window_sql("mt.id", "mt.org_id"),
    )
}

/// Incident `i` is one its group may judge: routed to none, or shown failing
/// by a check since its monitor last came back from a pause or a hold. Until
/// then it keeps what it is owed.
pub(super) const ROUTE_STEP_DUE: &str =
    "(i.routed_group_id IS NULL OR i.unconfirmed_since IS NULL)";

/// Incident `i` pages on its own: it is neither a member of a group incident
/// nor waiting below its group's rule.
pub(super) const UNGROUPED: &str = "i.group_incident_id IS NULL AND i.group_waiting_since IS NULL";

/// Records the notice a waiting member owes, under the member's lock, and
/// settles it. `None` when nothing is owed any more: the member closed, was
/// attached or handed to its own monitor, or its episode was already told.
pub(super) async fn record_below_rule(pool: &PgPool, f: FanOut) -> Result<Option<Vec<Uuid>>> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| anyhow::anyhow!("begin: {e}"))?;
    advisory_xact_lock(&mut *tx, &incident_lock_key(f.incident_id))
        .await
        .map_err(|e| anyhow::anyhow!("incident lock: {e}"))?;
    let owed = sqlx::query(
        "UPDATE incidents SET below_rule_owed_at = NULL, updated_at = now() \
         WHERE id = $1 AND org_id = $2 AND origin = 'monitor' AND ended_at IS NULL \
           AND group_incident_id IS NULL AND group_waiting_since IS NOT NULL \
           AND below_rule_owed_at IS NOT NULL",
    )
    .bind(f.incident_id)
    .bind(f.org.0)
    .execute(&mut *tx)
    .await
    .map_err(|e| anyhow::anyhow!("settle notice below the rule: {e}"))?
    .rows_affected()
        > 0;
    if !owed || reopen_count_tx(&mut tx, f.org, f.incident_id).await? != f.episode {
        return Ok(None);
    }
    let told: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM incident_notifications \
         WHERE incident_id = $1 AND org_id = $2 AND episode = $3 AND reason = $4)",
    )
    .bind(f.incident_id)
    .bind(f.org.0)
    .bind(f.episode)
    .bind(NotificationReason::BelowRule.as_db_str())
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| anyhow::anyhow!("episode already told: {e}"))?;
    let mut ids = Vec::with_capacity(f.rows.len());
    if !told {
        for n in f.rows {
            ids.push(insert_notification(&mut *tx, n).await?);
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
    }
    tx.commit()
        .await
        .map_err(|e| anyhow::anyhow!("commit: {e}"))?;
    Ok((!told).then_some(ids))
}

/// A digest is due on group incident `i` of group `g`: it is open and alerts
/// again, members joined past the last word, and that word went out a window
/// ago.
pub(super) fn digest_due_sql(i: &str, g: &str) -> String {
    format!(
        "{i}.ended_at IS NULL AND {g}.alert_again AND {i}.member_seq > {i}.member_notice_seq \
         AND {i}.last_member_notice_at <= now() - make_interval(secs => {window})",
        window = MEMBER_NOTICE_WINDOW_SECS,
    )
}

/// The members a due digest covers, numbered `from..=to` and still down.
pub(super) struct Digest {
    pub(super) from: i32,
    pub(super) to: i32,
    pub(super) down: Vec<Uuid>,
}

/// Takes the digest due on `group_incident`, the caller holding the group's
/// lock, and moves its watermark past the members it covers. `None` when none
/// is due; a range whose members are all back up is passed over with no rows,
/// and the minute keeps counting from the last word that went out.
pub(super) async fn take_digest(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    group_incident: Uuid,
) -> Result<Option<Digest>> {
    let range: Option<(i32, i32)> = sqlx::query_as(&format!(
        "SELECT i.member_notice_seq + 1, i.member_seq FROM incidents i \
         JOIN monitor_groups g ON g.id = i.group_id AND g.org_id = i.org_id \
         WHERE i.id = $1 AND i.org_id = $2 AND {}",
        digest_due_sql("i", "g")
    ))
    .bind(group_incident)
    .bind(org.0)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| anyhow::anyhow!("digest due: {e}"))?;
    let Some((from, to)) = range else {
        return Ok(None);
    };
    let down: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM incidents \
         WHERE org_id = $1 AND group_incident_id = $2 AND ended_at IS NULL \
           AND group_member_seq BETWEEN $3 AND $4 \
         ORDER BY group_member_seq",
    )
    .bind(org.0)
    .bind(group_incident)
    .bind(from)
    .bind(to)
    .fetch_all(&mut **tx)
    .await
    .map_err(|e| anyhow::anyhow!("digest members down: {e}"))?;
    sqlx::query(
        "UPDATE incidents SET member_notice_seq = $3, \
             last_member_notice_at = CASE WHEN $4 THEN now() ELSE last_member_notice_at END, \
             updated_at = now() \
         WHERE id = $1 AND org_id = $2",
    )
    .bind(group_incident)
    .bind(org.0)
    .bind(to)
    .bind(!down.is_empty())
    .execute(&mut **tx)
    .await
    .map_err(|e| anyhow::anyhow!("advance digest: {e}"))?;
    Ok(Some(Digest { from, to, down }))
}

/// Stores on a group page's rows the members still down that it names. The
/// first page to reach anyone also covers every member numbered so far, and
/// marks them told. The caller holds the group's lock, so no attach or close
/// lands between this read and the rows.
pub(super) async fn cover_members(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    group_incident: Uuid,
    rows: &[Uuid],
    first_word: bool,
) -> Result<()> {
    let first: Option<i32> = if first_word {
        sqlx::query_scalar(
            "UPDATE incidents SET member_notice_seq = member_seq, \
                 last_member_notice_at = now(), updated_at = now() \
             WHERE id = $1 AND org_id = $2 AND last_member_notice_at IS NULL \
             RETURNING member_seq",
        )
        .bind(group_incident)
        .bind(org.0)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|e| anyhow::anyhow!("mark members told: {e}"))?
    } else {
        None
    };
    sqlx::query(
        "UPDATE incident_notifications SET \
             member_from_seq = CASE WHEN $4::int IS NOT NULL THEN 1 END, \
             member_to_seq = $4, \
             member_incident_ids = ARRAY( \
                 SELECT id FROM incidents \
                 WHERE org_id = $2 AND group_incident_id = $3 AND ended_at IS NULL \
                 ORDER BY group_member_seq) \
         WHERE id = ANY($1) AND org_id = $2",
    )
    .bind(rows)
    .bind(org.0)
    .bind(group_incident)
    .bind(first)
    .execute(&mut **tx)
    .await
    .map_err(|e| anyhow::anyhow!("cover members: {e}"))?;
    Ok(())
}

pub(super) async fn insert_notification<'e, E: sqlx::PgExecutor<'e>>(
    executor: E,
    n: NewIncidentNotification,
) -> Result<Uuid> {
    let row: (Uuid,) = sqlx::query_as(
        r#"INSERT INTO incident_notifications
             (org_id, incident_id, escalation_level, target_user_id, channel_id,
              transport, reason, status, attempt, error, sent_at, episode)
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)
           RETURNING id"#,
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
    .fetch_one(executor)
    .await
    .map_err(|e| anyhow::anyhow!("record_notification: {e}"))?;
    Ok(row.0)
}
