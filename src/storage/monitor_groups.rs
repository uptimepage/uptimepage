//! Monitor groups: the row a monitor's `group_id` points at, its channels in
//! `group_channels`, and its delete, which closes the group's incident and
//! hands the members still down back to their own channels.
//!
//! LOCK ORDER: the account advisory lock, channels, groups, monitor rows,
//! incidents (each by its advisory lock, then its row; a group incident before
//! its members, members in id order).

use std::collections::{BTreeSet, HashMap};

use anyhow::anyhow;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

use crate::domain::{
    ActorType, DownRule, GroupChoice, GroupRule, GroupTally, IncidentEventKind, MAX_GROUP_NAME_LEN,
    MemberCounts, MonitorGroup, MonitorGroupUpdate, NewMonitorGroup, OrgId, StatusPageId,
    TargetAlerts, UserId, WriteSource, group_deleted_message, normalize_group_name,
};
use crate::error::{AppError, Result, codes, validation};
use crate::storage::accounts;
use crate::storage::channel_bindings::{
    ALERT_CHANNEL_FIELD, BindingOwner, group_alerts_column, insert_bindings, lock_bound_channels,
    set_bindings,
};
use crate::storage::db;
use crate::storage::group_incidents::{lock_group, lock_incident, retire_unsent_notices};
use crate::storage::incident_ops::may_page_predicate;
use crate::storage::locks::{account_lock_key, advisory_xact_lock, incident_lock_key};
use crate::storage::orgs::record_audit_tx;
use crate::storage::page_sections;

const GROUP_COLUMNS: &str = concat!(
    "g.id, g.name, g.alert_as_one, g.down_rule, g.down_count, g.below_rule_notice, \
     g.renotify_interval_secs, g.alert_again, g.tags, \
     g.escalation_policy_id, g.write_source, g.created_at, g.created_by, g.updated_at, \
     g.updated_by, ",
    group_alerts_column!("g")
);

#[derive(sqlx::FromRow)]
struct GroupRow {
    id: Uuid,
    name: String,
    alert_as_one: bool,
    down_rule: String,
    down_count: i32,
    below_rule_notice: bool,
    renotify_interval_secs: i32,
    alert_again: bool,
    tags: Vec<String>,
    escalation_policy_id: Option<Uuid>,
    write_source: String,
    created_at: DateTime<Utc>,
    created_by: Option<Uuid>,
    updated_at: DateTime<Utc>,
    updated_by: Option<Uuid>,
    alerts: serde_json::Value,
}

impl GroupRow {
    fn decode(self) -> Result<MonitorGroup> {
        let alerts: TargetAlerts = serde_json::from_value(self.alerts)
            .map_err(|e| AppError::Other(anyhow!("decoding group alerts: {e}")))?;
        Ok(MonitorGroup {
            id: self.id,
            name: self.name,
            alert_as_one: self.alert_as_one,
            rule: decode_rule(&self.down_rule, self.down_count)?,
            below_rule_notice: self.below_rule_notice,
            alerts,
            renotify_interval_secs: self.renotify_interval_secs.max(0) as u32,
            alert_again: self.alert_again,
            tags: self.tags,
            escalation_policy_id: self.escalation_policy_id,
            write_source: WriteSource::from_db(&self.write_source),
            created_at: self.created_at,
            created_by: self.created_by.map(UserId),
            updated_at: self.updated_at,
            updated_by: self.updated_by.map(UserId),
        })
    }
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

/// Whether the group aliased `group` goes by the default rule.
pub(crate) fn default_rule_sql(group: &str) -> String {
    let default = GroupRule::default();
    format!(
        "({group}.down_rule = '{}' AND {group}.down_count = {})",
        default.rule.as_db_str(),
        default.count
    )
}

/// What deleting a group did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeletedGroup {
    pub name: String,
    pub members: usize,
    /// The group incident the delete closed.
    pub closed_incident: Option<Uuid>,
    /// Member incidents still down, now paging on their own as a new episode.
    pub detached: Vec<Uuid>,
    /// Pages whose section for the group went with it.
    pub pages: Vec<StatusPageId>,
}

/// What a group holds now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GroupUsage {
    pub member_count: u32,
    /// Who is a member now: those with an incident of their own open, and
    /// those that could fail and have not. Nothing here is pending.
    pub members: GroupTally,
    pub open_incident: Option<OpenGroupIncident>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenGroupIncident {
    pub id: Uuid,
    pub started_at: DateTime<Utc>,
    pub acknowledged: bool,
}

#[async_trait]
pub trait MonitorGroupStore: Send + Sync {
    async fn list(&self, org: OrgId) -> Result<Vec<MonitorGroup>>;
    async fn get(&self, org: OrgId, id: Uuid) -> Result<Option<MonitorGroup>>;
    /// Usage of each of `ids` the org has; others are left out.
    async fn usage(&self, org: OrgId, ids: &[Uuid]) -> Result<HashMap<Uuid, GroupUsage>>;
    /// Monitors whose open incident waits below a group's rule, with the group
    /// that judges it: the one it failed in, which it may have left since.
    async fn waiting_members(&self, org: OrgId) -> Result<HashMap<Uuid, Uuid>>;
    /// Refused past `cap` groups across the account's orgs.
    async fn create(
        &self,
        org: OrgId,
        new: NewMonitorGroup,
        source: WriteSource,
        actor: Option<UserId>,
        cap: i64,
    ) -> Result<MonitorGroup>;
    async fn update(
        &self,
        org: OrgId,
        id: Uuid,
        update: MonitorGroupUpdate,
        source: WriteSource,
        actor: Option<UserId>,
    ) -> Result<Option<MonitorGroup>>;
    async fn delete(
        &self,
        org: OrgId,
        id: Uuid,
        actor: Option<UserId>,
    ) -> Result<Option<DeletedGroup>>;
}

pub struct PgMonitorGroupStore {
    pool: PgPool,
}

impl PgMonitorGroupStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn name_taken(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .is_some_and(|d| d.constraint() == Some("monitor_groups_org_id_name_key"))
}

fn name_taken_error() -> AppError {
    AppError::conflict(
        codes::GROUP_NAME_TAKEN,
        "a group with this name already exists",
    )
}

/// The stored form of a group's own name, which must name something.
pub(crate) fn required_name(raw: &str) -> Result<String> {
    let name = normalize_group_name(raw).ok_or_else(|| {
        AppError::bad_request_field(codes::INVALID_GROUP_NAME, "name must not be blank", "name")
    })?;
    validation::check_length(name, "name", MAX_GROUP_NAME_LEN, codes::GROUP_TOO_LONG)?;
    Ok(name.to_owned())
}

fn actor_type(actor: Option<UserId>) -> ActorType {
    match actor {
        Some(_) => ActorType::User,
        None => ActorType::System,
    }
}

/// The group a monitor write joins, held against a rename, delete or attach
/// until the write commits. A name no group has creates a label group, refused
/// past `cap` when the caller holds the account lock and passes one. `None`
/// for no choice or a blank name.
pub(crate) async fn resolve_group(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    choice: Option<GroupChoice<'_>>,
    source: WriteSource,
    actor: Option<UserId>,
    cap: Option<i64>,
) -> Result<Option<Uuid>> {
    match choice {
        None => Ok(None),
        Some(GroupChoice::Id(id)) => join_by_id(tx, org, id).await.map(Some),
        Some(GroupChoice::Name(name)) => resolve_named(tx, org, name, source, actor, cap).await,
    }
}

async fn join_by_id(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    id: Uuid,
) -> Result<Uuid> {
    match lock_group(tx, org, id).await? {
        true => Ok(id),
        false => Err(AppError::bad_request_field(
            codes::GROUP_NOT_FOUND,
            format!("group {id} does not exist"),
            "group_id",
        )),
    }
}

async fn resolve_named(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    name: &str,
    source: WriteSource,
    actor: Option<UserId>,
    cap: Option<i64>,
) -> Result<Option<Uuid>> {
    let Some(name) = normalize_group_name(name) else {
        return Ok(None);
    };
    // A group a monitor names into being is declared by no `.tf`, so marking
    // it Terraform's would refuse every edit made outside it.
    let source = match source {
        WriteSource::Terraform => WriteSource::Api,
        other => other,
    };
    validation::check_length(
        name,
        "group_name",
        MAX_GROUP_NAME_LEN,
        codes::GROUP_TOO_LONG,
    )?;
    // A group created, renamed or deleted between the lookup and the insert is
    // found, or its name freed, on the next pass.
    for _ in 0..3 {
        let found: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM monitor_groups WHERE org_id = $1 AND name = $2 FOR NO KEY UPDATE",
        )
        .bind(org.0)
        .bind(name)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db("find group"))?;
        if found.is_some() {
            return Ok(found);
        }
        if let Some(cap) = cap {
            let account = accounts::account_for_org(&mut **tx, org).await?;
            accounts::refuse_past_cap(
                tx,
                account,
                &crate::storage::count_sql::groups(),
                crate::domain::quota::usage_keys::GROUPS,
                cap,
            )
            .await?;
        }
        let created: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO monitor_groups (org_id, name, write_source, created_by, updated_by) \
             VALUES ($1, $2, $3, $4, $4) ON CONFLICT (org_id, name) DO NOTHING RETURNING id",
        )
        .bind(org.0)
        .bind(name)
        .bind(source.as_str())
        .bind(actor.map(|u| u.0))
        .fetch_optional(&mut **tx)
        .await
        .map_err(db("create group"))?;
        if let Some(id) = created {
            record_audit_tx(
                tx,
                org,
                actor,
                "group.created",
                serde_json::json!({ "group_id": id, "name": name, "alert_as_one": false }),
            )
            .await?;
            return Ok(Some(id));
        }
    }
    Err(AppError::conflict(
        codes::GROUP_CHANGE_CONFLICT,
        "the group changed while saving; try again",
    ))
}

/// [`resolve_group`] for every choice of a batch: names in name order, then
/// ids in id order.
pub(crate) async fn resolve_groups(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    choices: &[Option<GroupChoice<'_>>],
    source: WriteSource,
    actor: Option<UserId>,
    cap: Option<i64>,
) -> Result<Vec<Option<Uuid>>> {
    fn named<'a>(c: &Option<GroupChoice<'a>>) -> Option<&'a str> {
        match *c {
            Some(GroupChoice::Name(n)) => normalize_group_name(n),
            _ => None,
        }
    }
    let names: BTreeSet<&str> = choices.iter().filter_map(named).collect();
    let mut by_name: HashMap<&str, Uuid> = HashMap::with_capacity(names.len());
    for name in names {
        if let Some(id) = resolve_named(tx, org, name, source, actor, cap).await? {
            by_name.insert(name, id);
        }
    }
    let ids: BTreeSet<Uuid> = choices
        .iter()
        .filter_map(|c| match *c {
            Some(GroupChoice::Id(id)) => Some(id),
            _ => None,
        })
        .collect();
    for id in ids {
        join_by_id(tx, org, id).await?;
    }
    Ok(choices
        .iter()
        .map(|c| match *c {
            Some(GroupChoice::Id(id)) => Some(id),
            _ => named(c).and_then(|n| by_name.get(n).copied()),
        })
        .collect())
}

#[async_trait]
impl MonitorGroupStore for PgMonitorGroupStore {
    async fn list(&self, org: OrgId) -> Result<Vec<MonitorGroup>> {
        let rows: Vec<GroupRow> = sqlx::query_as(&format!(
            "SELECT {GROUP_COLUMNS} FROM monitor_groups g WHERE g.org_id = $1 ORDER BY g.name"
        ))
        .bind(org.0)
        .fetch_all(&self.pool)
        .await
        .map_err(db("list groups"))?;
        rows.into_iter().map(GroupRow::decode).collect()
    }

    async fn get(&self, org: OrgId, id: Uuid) -> Result<Option<MonitorGroup>> {
        let row: Option<GroupRow> = sqlx::query_as(&format!(
            "SELECT {GROUP_COLUMNS} FROM monitor_groups g WHERE g.id = $1 AND g.org_id = $2"
        ))
        .bind(id)
        .bind(org.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(db("get group"))?;
        row.map(GroupRow::decode).transpose()
    }

    async fn usage(&self, org: OrgId, ids: &[Uuid]) -> Result<HashMap<Uuid, GroupUsage>> {
        type Row = (
            Uuid,
            i64,
            i64,
            i64,
            i64,
            Option<Uuid>,
            Option<DateTime<Utc>>,
            Option<bool>,
        );
        // At most one open group incident per group and one open incident of
        // its own per monitor (their partial unique indexes). Members are
        // counted from who is in the group now, not from what is routed to
        // it: a label group routes nothing. A member's open incident counts
        // as the judge counts one.
        let rows: Vec<Row> = sqlx::query_as(&format!(
            "SELECT g.id, c.members, c.failing, c.down, c.holding, \
                 i.id, i.started_at, i.acknowledged_at IS NOT NULL \
             FROM monitor_groups g \
             LEFT JOIN incidents i ON i.org_id = g.org_id AND i.group_id = g.id \
                 AND i.origin = 'group' AND i.ended_at IS NULL \
             CROSS JOIN LATERAL ( \
                 SELECT count(*) AS members, \
                        count(m.id) FILTER (WHERE {failing}) AS failing, \
                        count(m.id) FILTER (WHERE m.status_at_start = 'down' AND {failing}) \
                            AS down, \
                        count(*) FILTER (WHERE m.id IS NULL AND {could_fail}) AS holding \
                 FROM targets t \
                 LEFT JOIN incidents m ON m.org_id = t.org_id AND m.target_id = t.id \
                     AND m.origin = 'monitor' AND m.ended_at IS NULL \
                 WHERE t.org_id = g.org_id AND t.group_id = g.id) c \
             WHERE g.org_id = $1 AND g.id = ANY($2)",
            could_fail = crate::storage::group_incidents::could_fail_sql(),
            failing = crate::storage::group_incidents::failing_sql(),
        ))
        .bind(org.0)
        .bind(ids)
        .fetch_all(&self.pool)
        .await
        .map_err(db("group usage"))?;
        let n = |v: i64| u32::try_from(v).unwrap_or(u32::MAX);
        Ok(rows
            .into_iter()
            .map(
                |(id, members, failing, down, holding, open, started_at, acked)| {
                    let usage = GroupUsage {
                        member_count: n(members),
                        members: GroupTally {
                            counts: MemberCounts {
                                failing: n(failing),
                                holding: n(holding),
                                pending: 0,
                            },
                            down: n(down),
                        },
                        open_incident: open.zip(started_at).map(|(id, started_at)| {
                            OpenGroupIncident {
                                id,
                                started_at,
                                acknowledged: acked.unwrap_or_default(),
                            }
                        }),
                    };
                    (id, usage)
                },
            )
            .collect())
    }

    async fn waiting_members(&self, org: OrgId) -> Result<HashMap<Uuid, Uuid>> {
        let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT target_id, routed_group_id FROM incidents \
             WHERE org_id = $1 AND origin = 'monitor' AND ended_at IS NULL \
               AND group_waiting_since IS NOT NULL AND group_incident_id IS NULL \
               AND target_id IS NOT NULL AND routed_group_id IS NOT NULL",
        )
        .bind(org.0)
        .fetch_all(&self.pool)
        .await
        .map_err(db("waiting members"))?;
        Ok(rows.into_iter().collect())
    }

    async fn create(
        &self,
        org: OrgId,
        new: NewMonitorGroup,
        source: WriteSource,
        actor: Option<UserId>,
        cap: i64,
    ) -> Result<MonitorGroup> {
        let name = required_name(&new.name)?;
        let channels: Vec<Uuid> = new.alerts.iter().map(|b| b.channel_id).collect();
        let mut tx = self.pool.begin().await.map_err(db("create group: begin"))?;
        let account = accounts::account_for_org(&mut *tx, org).await?;
        advisory_xact_lock(&mut *tx, &account_lock_key(account))
            .await
            .map_err(db("create group: account lock"))?;
        accounts::refuse_past_cap(
            &mut tx,
            account,
            &crate::storage::count_sql::groups(),
            crate::domain::quota::usage_keys::GROUPS,
            cap,
        )
        .await?;
        lock_bound_channels(&mut tx, org, &channels, ALERT_CHANNEL_FIELD).await?;
        let row: Option<GroupRow> = sqlx::query_as(&format!(
            "INSERT INTO monitor_groups AS g \
                 (org_id, name, alert_as_one, renotify_interval_secs, alert_again, tags, \
                  write_source, created_by, updated_by, down_rule, down_count, \
                  below_rule_notice) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $8, $9, $10, $11) \
             ON CONFLICT (org_id, name) DO NOTHING \
             RETURNING {GROUP_COLUMNS}"
        ))
        .bind(org.0)
        .bind(&name)
        .bind(new.alert_as_one)
        .bind(new.renotify_interval_secs as i32)
        .bind(new.alert_again)
        .bind(&new.tags)
        .bind(source.as_str())
        .bind(actor.map(|u| u.0))
        .bind(new.down_rule.as_db_str())
        .bind(new.down_count as i32)
        .bind(new.below_rule_notice)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db("create group"))?;
        let row = row.ok_or_else(name_taken_error)?;
        let owners = vec![row.id; channels.len()];
        let positions: Vec<i32> = (0..).take(channels.len()).collect();
        insert_bindings(
            &mut tx,
            org,
            BindingOwner::Group,
            &owners,
            &channels,
            &positions,
        )
        .await?;
        record_audit_tx(
            &mut tx,
            org,
            actor,
            "group.created",
            serde_json::json!({
                "group_id": row.id,
                "name": name,
                "alert_as_one": new.alert_as_one,
            }),
        )
        .await?;
        tx.commit().await.map_err(db("create group: commit"))?;
        // Returned before the bindings above were written.
        let mut group = row.decode()?;
        group.alerts = new.alerts;
        Ok(group)
    }

    async fn update(
        &self,
        org: OrgId,
        id: Uuid,
        update: MonitorGroupUpdate,
        source: WriteSource,
        actor: Option<UserId>,
    ) -> Result<Option<MonitorGroup>> {
        let name = update.name.as_deref().map(required_name).transpose()?;
        let channels: Option<Vec<Uuid>> = update
            .alerts
            .as_ref()
            .map(|a| a.iter().map(|b| b.channel_id).collect());
        let mut tx = self.pool.begin().await.map_err(db("update group: begin"))?;
        if let Some(ids) = &channels {
            lock_bound_channels(&mut tx, org, ids, ALERT_CHANNEL_FIELD).await?;
        }
        let before: Option<GroupRow> = sqlx::query_as(&format!(
            "SELECT {GROUP_COLUMNS} FROM monitor_groups g \
             WHERE g.id = $1 AND g.org_id = $2 FOR UPDATE OF g"
        ))
        .bind(id)
        .bind(org.0)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db("lock group"))?;
        let Some(before) = before.map(GroupRow::decode).transpose()? else {
            return Ok(None);
        };
        if let Some(ids) = &channels {
            set_bindings(&mut tx, org, BindingOwner::Group, id, ids).await?;
        }
        // Nothing is judged here: the next sweep judges the group by the rule
        // saved. A save that takes the rule back to the default marks when,
        // so what its members did under the old one is not told as news.
        let default = GroupRule::default();
        let row: GroupRow = sqlx::query_as(&format!(
            "UPDATE monitor_groups AS g SET \
                 name = COALESCE($3, name), \
                 alert_as_one = COALESCE($4, alert_as_one), \
                 renotify_interval_secs = COALESCE($5, renotify_interval_secs), \
                 alert_again = COALESCE($6, alert_again), \
                 tags = COALESCE($7, tags), \
                 down_rule = COALESCE($10, down_rule), \
                 down_count = COALESCE($11, down_count), \
                 below_rule_notice = COALESCE($12, below_rule_notice), \
                 default_rule_since = CASE \
                     WHEN NOT {was_default} \
                          AND (COALESCE($10, down_rule), COALESCE($11, down_count)) = ($13, $14) \
                     THEN now() ELSE default_rule_since END, \
                 write_source = $8, updated_by = $9, updated_at = now() \
             WHERE g.id = $1 AND g.org_id = $2 \
             RETURNING {GROUP_COLUMNS}",
            was_default = default_rule_sql("g"),
        ))
        .bind(id)
        .bind(org.0)
        .bind(name)
        .bind(update.alert_as_one)
        .bind(update.renotify_interval_secs.map(|n| n as i32))
        .bind(update.alert_again)
        .bind(update.tags)
        .bind(source.as_str())
        .bind(actor.map(|u| u.0))
        .bind(update.down_rule.map(DownRule::as_db_str))
        .bind(update.down_count.map(|n| n as i32))
        .bind(update.below_rule_notice)
        .bind(default.rule.as_db_str())
        .bind(default.count as i32)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| match name_taken(&e) {
            true => name_taken_error(),
            false => db("update group")(e),
        })?;
        let after = row.decode()?;
        record_audit_tx(
            &mut tx,
            org,
            actor,
            "group.updated",
            updated_metadata(&before, &after),
        )
        .await?;
        tx.commit().await.map_err(db("update group: commit"))?;
        Ok(Some(after))
    }

    async fn delete(
        &self,
        org: OrgId,
        id: Uuid,
        actor: Option<UserId>,
    ) -> Result<Option<DeletedGroup>> {
        let mut tx = self.pool.begin().await.map_err(db("delete group: begin"))?;
        let account = accounts::account_for_org(&mut *tx, org).await?;
        advisory_xact_lock(&mut *tx, &account_lock_key(account))
            .await
            .map_err(db("delete group: account lock"))?;
        let name: Option<String> = sqlx::query_scalar(
            "SELECT name FROM monitor_groups WHERE id = $1 AND org_id = $2 FOR UPDATE",
        )
        .bind(id)
        .bind(org.0)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db("lock group"))?;
        let Some(name) = name else {
            return Ok(None);
        };
        // Taken now, before any incident: the delete's own set-null on them
        // would otherwise lock monitor rows after incidents.
        let members: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM targets WHERE org_id = $1 AND group_id = $2 ORDER BY id FOR UPDATE",
        )
        .bind(org.0)
        .bind(id)
        .fetch_all(&mut *tx)
        .await
        .map_err(db("lock group members"))?;
        let (closed_incident, detached) = close_group_incident(&mut tx, org, id, actor).await?;
        let rows: Vec<page_sections::LeavingRow> = page_sections::group_rows(&mut tx, org, id)
            .await?
            .into_iter()
            .map(Into::into)
            .collect();
        let pages = page_sections::remove_rows(&mut tx, org, &rows, actor)
            .await?
            .pages
            .into_iter()
            .map(StatusPageId)
            .collect();
        sqlx::query("DELETE FROM monitor_groups WHERE id = $1 AND org_id = $2")
            .bind(id)
            .bind(org.0)
            .execute(&mut *tx)
            .await
            .map_err(db("delete group"))?;
        record_audit_tx(
            &mut tx,
            org,
            actor,
            "group.deleted",
            serde_json::json!({
                "group_id": id,
                "name": name,
                "members": members.len(),
                "incident_closed": closed_incident,
                "detached": detached.len(),
            }),
        )
        .await?;
        tx.commit().await.map_err(db("delete group: commit"))?;
        Ok(Some(DeletedGroup {
            name,
            members: members.len(),
            closed_incident,
            detached,
            pages,
        }))
    }
}

/// Closes the group's open incident for a delete holding the group row, and
/// hands its members still down to their own monitors, with any waiting below
/// its rule: each becomes a new episode of its own incident, owed a first page
/// to its own channels. Nothing would judge them again.
async fn close_group_incident(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    group: Uuid,
    actor: Option<UserId>,
) -> Result<(Option<Uuid>, Vec<Uuid>)> {
    let open: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM incidents \
         WHERE org_id = $1 AND group_id = $2 AND origin = 'group' AND ended_at IS NULL",
    )
    .bind(org.0)
    .bind(group)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db("open group incident"))?;
    let open = match open {
        Some(incident) if lock_incident(tx, org, incident).await? => Some(incident),
        _ => None,
    };

    // Members of the open incident, or the ones waiting for one.
    let counted: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM incidents \
         WHERE org_id = $1 AND origin = 'monitor' AND ended_at IS NULL \
           AND (group_incident_id = $3 \
                OR (routed_group_id = $2 AND group_incident_id IS NULL \
                    AND group_waiting_since IS NOT NULL)) \
         ORDER BY id",
    )
    .bind(org.0)
    .bind(group)
    .bind(open)
    .fetch_all(&mut **tx)
    .await
    .map_err(db("group members down"))?;
    for member in &counted {
        advisory_xact_lock(&mut **tx, &incident_lock_key(*member))
            .await
            .map_err(db("member incident lock"))?;
    }
    let down: Vec<(Uuid, Option<String>)> = sqlx::query_as(
        "SELECT id, target_name FROM incidents \
         WHERE id = ANY($1) AND org_id = $2 AND ended_at IS NULL \
         ORDER BY id FOR UPDATE",
    )
    .bind(&counted)
    .bind(org.0)
    .fetch_all(&mut **tx)
    .await
    .map_err(db("lock group members down"))?;
    let detached: Vec<Uuid> = down.iter().map(|(id, _)| *id).collect();
    let names: Vec<String> = down.into_iter().filter_map(|(_, n)| n).collect();
    let note = group_deleted_message(&names);

    retire_unsent_notices(tx, org, &detached, "the group was deleted").await?;
    sqlx::query(&format!(
        "UPDATE incidents SET group_incident_id = NULL, routed_group_id = NULL, \
             group_member_seq = NULL, group_waiting_since = NULL, below_rule_owed_at = NULL, \
             detached_at = now(), \
             page_owed_at = CASE WHEN {} THEN now() END, updated_at = now() \
         WHERE id = ANY($1) AND org_id = $2",
        may_page_predicate!("incidents"),
    ))
    .bind(&detached)
    .bind(org.0)
    .execute(&mut **tx)
    .await
    .map_err(db("detach group members"))?;
    sqlx::query(
        "INSERT INTO incident_events (org_id, incident_id, kind, actor_type, actor_id, message) \
         SELECT $1, m, $3, $4, $5, $6 FROM unnest($2::uuid[]) AS m",
    )
    .bind(org.0)
    .bind(&detached)
    .bind(IncidentEventKind::Detached.as_db_str())
    .bind(actor_type(actor).as_db_str())
    .bind(actor.map(|u| u.0))
    .bind(&note)
    .execute(&mut **tx)
    .await
    .map_err(db("log detach"))?;
    let Some(incident) = open else {
        return Ok((None, detached));
    };

    sqlx::query(
        "UPDATE incidents SET state = 'resolved', ended_at = now(), \
             duration_secs = GREATEST(0, EXTRACT(EPOCH FROM (now() - started_at))::int), \
             resolved_by = $3, resolved_at = now(), next_escalation_at = NULL, \
             recovering_since = NULL, closing_notice_at = now(), \
             closed_by_group_delete = true, updated_at = now() \
         WHERE id = $1 AND org_id = $2",
    )
    .bind(incident)
    .bind(org.0)
    .bind(actor.map(|u| u.0))
    .execute(&mut **tx)
    .await
    .map_err(db("close group incident"))?;
    sqlx::query(
        "INSERT INTO incident_events (org_id, incident_id, kind, actor_type, actor_id, message) \
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(org.0)
    .bind(incident)
    .bind(IncidentEventKind::GroupDeleted.as_db_str())
    .bind(actor_type(actor).as_db_str())
    .bind(actor.map(|u| u.0))
    .bind(&note)
    .execute(&mut **tx)
    .await
    .map_err(db("log group delete"))?;
    Ok((Some(incident), detached))
}

fn updated_metadata(before: &MonitorGroup, after: &MonitorGroup) -> serde_json::Value {
    let changed: Vec<&str> = [
        ("name", before.name != after.name),
        ("alert_as_one", before.alert_as_one != after.alert_as_one),
        ("alerts", before.alerts != after.alerts),
        (
            "renotify_interval_secs",
            before.renotify_interval_secs != after.renotify_interval_secs,
        ),
        ("alert_again", before.alert_again != after.alert_again),
        ("tags", before.tags != after.tags),
        ("down_rule", before.rule.rule != after.rule.rule),
        ("down_count", before.rule.count != after.rule.count),
        (
            "below_rule_notice",
            before.below_rule_notice != after.below_rule_notice,
        ),
    ]
    .into_iter()
    .filter_map(|(field, differs)| differs.then_some(field))
    .collect();
    let mut meta = serde_json::json!({
        "group_id": after.id,
        "name": after.name,
        "changed": changed,
    });
    if before.alert_as_one != after.alert_as_one {
        meta["alert_as_one"] = serde_json::json!(after.alert_as_one);
    }
    meta
}

/// Single-tenant test double: groups by id, no members or incidents behind
/// them.
#[derive(Default)]
pub struct InMemoryMonitorGroupStore {
    groups: parking_lot::Mutex<Vec<MonitorGroup>>,
}

impl InMemoryMonitorGroupStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&self, group: MonitorGroup) {
        self.groups.lock().push(group);
    }
}

#[async_trait]
impl MonitorGroupStore for InMemoryMonitorGroupStore {
    async fn list(&self, _org: OrgId) -> Result<Vec<MonitorGroup>> {
        let mut groups = self.groups.lock().clone();
        groups.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(groups)
    }

    async fn get(&self, _org: OrgId, id: Uuid) -> Result<Option<MonitorGroup>> {
        Ok(self.groups.lock().iter().find(|g| g.id == id).cloned())
    }

    async fn usage(&self, _org: OrgId, ids: &[Uuid]) -> Result<HashMap<Uuid, GroupUsage>> {
        Ok(self
            .groups
            .lock()
            .iter()
            .filter(|g| ids.contains(&g.id))
            .map(|g| (g.id, GroupUsage::default()))
            .collect())
    }

    async fn waiting_members(&self, _org: OrgId) -> Result<HashMap<Uuid, Uuid>> {
        Ok(HashMap::new())
    }

    async fn create(
        &self,
        _org: OrgId,
        new: NewMonitorGroup,
        source: WriteSource,
        actor: Option<UserId>,
        cap: i64,
    ) -> Result<MonitorGroup> {
        let name = required_name(&new.name)?;
        let mut groups = self.groups.lock();
        if groups.iter().any(|g| g.name == name) {
            return Err(name_taken_error());
        }
        if groups.len() as i64 >= cap {
            return Err(AppError::quota_exceeded(
                crate::domain::quota::usage_keys::GROUPS,
                groups.len() as i64,
                cap,
                "current",
            ));
        }
        let now = Utc::now();
        let group = MonitorGroup {
            id: Uuid::now_v7(),
            name,
            alert_as_one: new.alert_as_one,
            rule: new.rule(),
            below_rule_notice: new.below_rule_notice,
            alerts: new.alerts,
            renotify_interval_secs: new.renotify_interval_secs,
            alert_again: new.alert_again,
            tags: new.tags,
            escalation_policy_id: None,
            write_source: source,
            created_at: now,
            created_by: actor,
            updated_at: now,
            updated_by: actor,
        };
        groups.push(group.clone());
        Ok(group)
    }

    async fn update(
        &self,
        _org: OrgId,
        id: Uuid,
        update: MonitorGroupUpdate,
        source: WriteSource,
        actor: Option<UserId>,
    ) -> Result<Option<MonitorGroup>> {
        let name = update.name.as_deref().map(required_name).transpose()?;
        let mut groups = self.groups.lock();
        if let Some(name) = &name
            && groups.iter().any(|g| g.id != id && &g.name == name)
        {
            return Err(name_taken_error());
        }
        let Some(g) = groups.iter_mut().find(|g| g.id == id) else {
            return Ok(None);
        };
        if let Some(name) = name {
            g.name = name;
        }
        if let Some(v) = update.alert_as_one {
            g.alert_as_one = v;
        }
        if let Some(v) = update.alerts {
            g.alerts = v;
        }
        if let Some(v) = update.renotify_interval_secs {
            g.renotify_interval_secs = v;
        }
        if let Some(v) = update.alert_again {
            g.alert_again = v;
        }
        if let Some(v) = update.tags {
            g.tags = v;
        }
        if let Some(v) = update.down_rule {
            g.rule.rule = v;
        }
        if let Some(v) = update.down_count {
            g.rule.count = v;
        }
        if let Some(v) = update.below_rule_notice {
            g.below_rule_notice = v;
        }
        g.write_source = source;
        g.updated_by = actor;
        g.updated_at = Utc::now();
        Ok(Some(g.clone()))
    }

    async fn delete(
        &self,
        _org: OrgId,
        id: Uuid,
        _actor: Option<UserId>,
    ) -> Result<Option<DeletedGroup>> {
        let mut groups = self.groups.lock();
        let Some(at) = groups.iter().position(|g| g.id == id) else {
            return Ok(None);
        };
        let gone = groups.remove(at);
        Ok(Some(DeletedGroup {
            name: gone.name,
            members: 0,
            closed_incident: None,
            detached: Vec::new(),
            pages: Vec::new(),
        }))
    }
}
