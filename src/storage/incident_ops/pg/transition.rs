//! The state machine's write path: lock, check, update the row, log the event,
//! and the audit and public updates that go with it.

use serde_json::Value;
use uuid::Uuid;

use crate::domain::{
    GeneratedUpdate, IncidentEventKind, IncidentState, IncidentTransition, OrgId, next_state,
};
use crate::error::Result;
use crate::storage::group_incidents::{self, MemberLeft, lock_group_of, lock_route_of};
use crate::storage::incident_ops::{
    Acknowledged, Actor, EPISODE_EVENT_KINDS, LifecycleOutcome, UpdateText, alert_source_deleted,
    group_incident_no_reopen, monitor_deleted, unnamed_sender, use_group_incident,
};
use crate::storage::locks::{advisory_xact_lock, alert_source_lock_key, incident_lock_key};

use super::rows::{OPS_COLS, OpsIncidentRow, row_to_ops};

/// Public resolution line: the note, or a default when blank.
pub(in crate::storage::incident_ops) fn resolved_public_message(note: Option<&str>) -> UpdateText {
    UpdateText::or_default(note, GeneratedUpdate::Resolved.text())
}

/// Insert one internal timeline entry inside an open transaction. Assumes the
/// caller already proved the incident exists in `org` (e.g. via the locking
/// `SELECT ... FOR UPDATE`), so it binds `org.0` directly.
pub(crate) async fn insert_event_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    incident_id: Uuid,
    kind: IncidentEventKind,
    actor: Actor,
    message: Option<&str>,
) -> Result<()> {
    sqlx::query(
        r#"INSERT INTO incident_events (org_id, incident_id, kind, actor_type, actor_id, message)
           VALUES ($1, $2, $3, $4, $5, $6)"#,
    )
    .bind(org.0)
    .bind(incident_id)
    .bind(kind.as_db_str())
    .bind(actor.actor_type().as_db_str())
    .bind(actor.user_id())
    .bind(message)
    .execute(&mut **tx)
    .await
    .map_err(|e| anyhow::anyhow!("insert incident_event: {e}"))?;
    Ok(())
}

/// Resolving a group incident resolves its members still open, as the same
/// actor and owing no notice of their own: the group's covers them. A member
/// still failing opens a fresh incident on the writer's next tick.
async fn resolve_members_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    group_incident: Uuid,
    actor: Actor,
) -> Result<()> {
    let members: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM incidents \
         WHERE org_id = $1 AND group_incident_id = $2 AND ended_at IS NULL ORDER BY id",
    )
    .bind(org.0)
    .bind(group_incident)
    .fetch_all(&mut **tx)
    .await
    .map_err(|e| anyhow::anyhow!("group members to resolve: {e}"))?;
    for member in &members {
        advisory_xact_lock(&mut **tx, &incident_lock_key(*member))
            .await
            .map_err(|e| anyhow::anyhow!("member lock: {e}"))?;
    }
    let resolved: Vec<(Uuid, String)> = sqlx::query_as(
        "UPDATE incidents \
         SET state = 'resolved', ended_at = COALESCE(ended_at, recovering_since, now()), \
             duration_secs = COALESCE(duration_secs, GREATEST(0, EXTRACT(EPOCH FROM \
                 (COALESCE(ended_at, recovering_since, now()) - started_at))::int)), \
             resolved_by = $3, next_escalation_at = NULL, recovering_since = NULL, \
             resolved_at = now(), updated_at = now() \
         WHERE id = ANY($1) AND org_id = $2 AND ended_at IS NULL \
         RETURNING id, visibility",
    )
    .bind(&members)
    .bind(org.0)
    .bind(actor.user_id())
    .fetch_all(&mut **tx)
    .await
    .map_err(|e| anyhow::anyhow!("resolve group members: {e}"))?;
    let resolution = resolved_public_message(None);
    for (member, visibility) in resolved {
        insert_event_tx(tx, org, member, IncidentEventKind::Resolved, actor, None).await?;
        if visibility == "public" {
            sqlx::query(
                "INSERT INTO incident_updates (org_id, incident_id, phase, message, author, generated) \
                 VALUES ($1, $2, 'resolved', $3, 'system', true)",
            )
            .bind(org.0)
            .bind(member)
            .bind(&resolution.message)
            .execute(&mut **tx)
            .await
            .map_err(|e| anyhow::anyhow!("member public resolution: {e}"))?;
        }
    }
    Ok(())
}

/// Mirror an operator's incident action into `org_audit_log`, the org's one
/// trail of who did what. System transitions are skipped, or every recovery
/// writes a row.
/// An actor with no user id still writes one, with its kind in the metadata to
/// say why `actor_id` is null.
pub(super) async fn record_incident_audit_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    actor: Actor,
    action: &str,
    mut metadata: Value,
) -> Result<()> {
    if matches!(actor, Actor::System) {
        return Ok(());
    }
    if let Value::Object(map) = &mut metadata {
        map.insert(
            "actor_type".to_string(),
            Value::from(actor.actor_type().as_db_str()),
        );
    }
    crate::storage::orgs::record_audit_tx(tx, org, actor.user_id(), action, metadata).await
}

/// Counted off the append-only timeline rather than a column of its own, so it
/// cannot run backwards: nothing deletes `incident_events` short of the
/// incident itself going with its org, which voids every link to it anyway.
pub(super) async fn reopen_count_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    id: Uuid,
) -> Result<i64> {
    sqlx::query_scalar(&format!(
        "SELECT count(*) FROM incident_events \
         WHERE incident_id = $1 AND org_id = $2 AND kind IN {EPISODE_EVENT_KINDS}"
    ))
    .bind(id)
    .bind(org.0)
    .fetch_one(&mut **tx)
    .await
    .map_err(|e| anyhow::anyhow!("reopen count: {e}").into())
}

/// Add `actor` to the people who acknowledged episode `episode`; false when
/// they already are. The unique indexes decide, so two presses racing each
/// other still land once.
async fn record_acknowledgement_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    id: Uuid,
    actor: Actor,
    episode: i64,
) -> Result<bool> {
    let row: Option<(Uuid,)> = sqlx::query_as(
        "INSERT INTO incident_acknowledgements \
             (org_id, incident_id, episode, actor_type, actor_id, anonymous, sender) \
         VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT DO NOTHING RETURNING id",
    )
    .bind(org.0)
    .bind(id)
    .bind(episode)
    .bind(actor.actor_type().as_db_str())
    .bind(actor.user_id())
    .bind(actor.user_id().is_none())
    .bind(unnamed_sender(actor).map(|s| s.hex()))
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| anyhow::anyhow!("record acknowledgement: {e}"))?;
    Ok(row.is_some())
}

async fn incident_was_published(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    id: Uuid,
) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM incident_events \
         WHERE incident_id = $1 AND org_id = $2 AND kind = 'published')",
    )
    .bind(id)
    .bind(org.0)
    .fetch_one(&mut **tx)
    .await
    .map_err(|e| anyhow::anyhow!("published-event check: {e}").into())
}

/// Shared transition core, inside the caller's transaction so a caller that
/// already holds a lock of its own keeps it across the change: lock, read
/// current state, apply the pure state machine, run `update_sql` to mutate the
/// row, then log `event_kind`. `public_resolution`, when set, appends a
/// `resolved` public update when the incident is (or ever was) public. Nothing
/// is committed here, and an error leaves the transaction for the caller to
/// drop: a reopen refused by a unique index has already aborted it. Call it
/// holding no incident or group lock: it takes the group row and then the
/// incident's lock, the order attach and close use. A reopen of an alert
/// incident takes its source's lock before both, so call a reopen holding no
/// source lock either. Any other transition may run under one, as a source
/// delete's resolves do.
#[allow(clippy::too_many_arguments)]
pub(super) async fn transition_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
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
    let unlisted = |outcome| {
        Ok(Acknowledged {
            outcome,
            listed: false,
        })
    };
    // A reopen of an alert incident waits out a delete of its source, which
    // closes that source's incidents under the source lock.
    if transition == IncidentTransition::Reopen {
        let source: Option<Uuid> = sqlx::query_scalar(
            "SELECT alert_source_id FROM incidents \
             WHERE id = $1 AND org_id = $2 AND origin = 'alert'",
        )
        .bind(id)
        .bind(org.0)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|e| anyhow::anyhow!("alert source of incident: {e}"))?
        .flatten();
        if let Some(source) = source {
            advisory_xact_lock(&mut **tx, &alert_source_lock_key(source))
                .await
                .map_err(|e| anyhow::anyhow!("alert source lock: {e}"))?;
        }
    }
    // Resolving a group incident resolves its members.
    lock_group_of(tx, org, id).await?;
    // A routed member counts for its group's rule, or may come to.
    let route = lock_route_of(tx, org, id).await?;
    advisory_xact_lock(&mut **tx, &incident_lock_key(id))
        .await
        .map_err(|e| anyhow::anyhow!("incident lock: {e}"))?;

    let current: Option<(String, bool, Option<Uuid>, bool, bool)> = sqlx::query_as(
        "SELECT state, origin = 'monitor' AND target_id IS NULL AND target_name IS NOT NULL, \
                    group_incident_id, origin = 'group', \
                    origin = 'alert' AND alert_source_id IS NULL \
             FROM incidents WHERE id = $1 AND org_id = $2 FOR UPDATE",
    )
    .bind(id)
    .bind(org.0)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| anyhow::anyhow!("load incident state: {e}"))?;
    let Some((state_str, ended_with_monitor, attached, is_group, ended_with_source)) = current
    else {
        return unlisted(LifecycleOutcome::NotFound);
    };
    if let Some(group_incident) = attached {
        return Err(use_group_incident(group_incident));
    }
    if is_group && transition == IncidentTransition::Reopen {
        return Err(group_incident_no_reopen());
    }
    // Read under the row lock the monitor delete also takes, so a reopen
    // cannot land on an incident the delete has just closed.
    if ended_with_monitor && transition == IncidentTransition::Reopen {
        return Err(monitor_deleted());
    }
    // Nothing would page about it or close it again.
    if ended_with_source && transition == IncidentTransition::Reopen {
        return Err(alert_source_deleted());
    }
    // Under the transition's own locks, so a reopen cannot slip between
    // this check and the update.
    let episode = reopen_count_tx(tx, org, id).await?;
    if expect_generation.is_some_and(|expected| expected != episode) {
        return unlisted(LifecycleOutcome::Stale);
    }

    let from = IncidentState::from_db_str(&state_str);
    let to = match next_state(from, transition) {
        Ok(to) => to,
        Err(err) => return unlisted(LifecycleOutcome::IllegalTransition(err)),
    };
    // A transition that moves nothing leaves the row alone, so the first
    // acknowledger keeps the credit an unknown one included, which the
    // update's `COALESCE` would otherwise backfill. It is still logged: an
    // engineer taking a page a notification already acknowledged is a real
    // action. Someone acknowledging an episode they already took is not,
    // and neither is a repeated public update — subscribers should not
    // read the same resolution twice.
    let unchanged = from == to;
    let row: OpsIncidentRow = if unchanged {
        let sql = format!("SELECT {OPS_COLS} FROM incidents WHERE id = $1 AND org_id = $2");
        sqlx::query_as(&sql)
            .bind(id)
            .bind(org.0)
            .fetch_one(&mut **tx)
            .await
            .map_err(|e| anyhow::anyhow!("load unchanged incident: {e}"))?
    } else {
        match sqlx::query_as(update_sql)
            .bind(id)
            .bind(org.0)
            .bind(actor.user_id())
            .fetch_one(&mut **tx)
            .await
        {
            Ok(row) => row,
            // Reopen clears ended_at; if one of the same origin is already open
            // for the target, its unique index rejects it — surface 409.
            Err(e)
                if matches!(
                    e.as_database_error().and_then(|d| d.constraint()),
                    Some(
                        "idx_incidents_org_open_monitor"
                            | "idx_incidents_org_open_manual"
                            | "idx_incidents_org_open_alert"
                    )
                ) =>
            {
                let what = match e.as_database_error().and_then(|d| d.constraint()) {
                    Some("idx_incidents_org_open_alert") => "alert",
                    _ => "monitor",
                };
                return Err(crate::error::AppError::conflict(
                    crate::error::codes::INCIDENT_ALREADY_OPEN,
                    format!("another incident is already open for this {what}"),
                ));
            }
            Err(e) => return Err(anyhow::anyhow!("apply transition: {e}").into()),
        }
    };

    let acknowledging = transition == IncidentTransition::Acknowledge;
    let newly_listed = if acknowledging {
        record_acknowledgement_tx(tx, org, id, actor, episode).await?
    } else {
        false
    };
    let repeat = acknowledging && unchanged && !newly_listed;
    if repeat {
        // A note someone wrote is kept; a channel's is a fixed label.
        if let Some(note) = note.as_deref().filter(|_| actor.writes_notes()) {
            insert_event_tx(tx, org, id, IncidentEventKind::Note, actor, Some(note)).await?;
        }
    } else {
        insert_event_tx(tx, org, id, event_kind, actor, note.as_deref()).await?;
        if is_group && to == IncidentState::Resolved && !unchanged {
            resolve_members_tx(tx, org, id, actor).await?;
        }
        // Its closing notice, if this closes the group's incident, is the
        // sweep's: nothing signals from here.
        if let Some(group) = route.filter(|_| to == IncidentState::Resolved && !unchanged) {
            group_incidents::member_closed(tx, org, group, id, MemberLeft::Recovered, &[]).await?;
        }
        record_incident_audit_tx(
            tx,
            org,
            actor,
            &format!("incident.{}", event_kind.as_db_str()),
            serde_json::json!({ "incident_id": id, "target_id": row.target_id }),
        )
        .await?;
    }
    // An incident unpublished before it resolves still has subscribers who
    // were told it opened; write the closing update whenever it was ever
    // public, not only while currently public.
    if let Some(resolution) = public_resolution
        && !unchanged
        && (row.visibility == "public" || incident_was_published(tx, org, id).await?)
    {
        let author = actor
            .user_id()
            .map(|u| u.0.to_string())
            .unwrap_or_else(|| "system".to_string());
        sqlx::query(
            r#"INSERT INTO incident_updates
                       (org_id, incident_id, phase, message, author, generated)
                   VALUES ($1, $2, 'resolved', $3, $4, $5)"#,
        )
        .bind(org.0)
        .bind(id)
        .bind(resolution.message)
        .bind(author)
        .bind(resolution.generated)
        .execute(&mut **tx)
        .await
        .map_err(|e| anyhow::anyhow!("resolve public update: {e}"))?;
    }
    Ok(Acknowledged {
        outcome: LifecycleOutcome::Updated(Box::new(row_to_ops(row))),
        listed: newly_listed,
    })
}

/// Ends an incident. `resolved_by` is the actor's user, bound as $3, and NULL
/// for the system. One waiting out its recovery ended where the recovery began.
pub(super) fn resolve_sql() -> String {
    format!(
        "UPDATE incidents \
         SET state = 'resolved', ended_at = COALESCE(ended_at, recovering_since, now()), \
             duration_secs = COALESCE(duration_secs, GREATEST(0, EXTRACT(EPOCH FROM \
                 (COALESCE(ended_at, recovering_since, now()) - started_at))::int)), \
             resolved_by = $3, next_escalation_at = NULL, recovering_since = NULL, \
             closing_notice_at = now(), below_rule_owed_at = NULL, resolved_at = now(), \
             updated_at = now() \
         WHERE id = $1 AND org_id = $2 RETURNING {OPS_COLS}"
    )
}

/// Resolve `id` as `actor`, with `note` on the timeline and the default line
/// for status page readers, inside the caller's transaction. Nothing is
/// committed here, and the lock order of `transition_tx` applies.
pub async fn resolve_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    id: Uuid,
    actor: Actor,
    note: String,
) -> Result<LifecycleOutcome> {
    transition_tx(
        tx,
        org,
        id,
        IncidentTransition::Resolve,
        IncidentEventKind::Resolved,
        actor,
        Some(note),
        &resolve_sql(),
        Some(resolved_public_message(None)),
        None,
    )
    .await
    .map(|a| a.outcome)
}

/// Resolve `id` as the system, the way a recovery does, inside the caller's
/// transaction. Nothing is committed here, and the lock order of
/// `transition_tx` applies.
pub async fn auto_resolve_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    id: Uuid,
) -> Result<LifecycleOutcome> {
    transition_tx(
        tx,
        org,
        id,
        IncidentTransition::AutoResolve,
        IncidentEventKind::Resolved,
        Actor::System,
        None,
        &resolve_sql(),
        Some(UpdateText {
            message: GeneratedUpdate::Recovered.text().to_string(),
            generated: true,
        }),
        None,
    )
    .await
    .map(|a| a.outcome)
}
