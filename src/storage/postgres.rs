use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::postgres::PgPoolOptions;
use sqlx::types::Json;
use sqlx::{Executor, PgPool};
use uuid::Uuid;

use crate::config::PostgresConfig;
use crate::domain::metrics::{TagCount, TargetsSummary};
use crate::domain::target::MAX_TAGS_PER_TARGET;
use crate::domain::{
    CheckSpec, GroupChoice, MONITOR_DELETED_MESSAGE, NewTarget, OrgId, PlacedTarget,
    RegionIncidentPolicy, Target, TargetAlerts, TargetUpdate, UserId, WriteCaps, WriteSource,
};
use crate::error::{AppError, Result};
use crate::security::Cipher;
use crate::storage::accounts;
use crate::storage::channel_bindings::{
    ALERT_CHANNEL_FIELD, BULK_CHANNELS_FIELD, BindingOwner, insert_bindings, lock_bindings_of,
    lock_bound_channels, set_bindings,
};
use crate::storage::count_sql;
use crate::storage::locks::{account_lock_key, advisory_xact_lock};
use crate::storage::monitor_groups::{resolve_group, resolve_groups};
use crate::storage::page_sections::{GroupMove, follow_moves};
use crate::storage::postgres_secrets::{decrypt_in_place, encrypt_in_place};
use crate::storage::traits::{
    ChannelEdit, IntervalOutcome, RegionOption, TagAddOutcome, TargetFilter, TargetSort,
    TargetStore,
};

/// The embedded Postgres migrations, shared with the integration tests. One
/// this build does not know was applied by a newer build, so it boots anyway:
/// a failed deploy recovers by starting the previous image on that database.
pub static MIGRATOR: LazyLock<sqlx::migrate::Migrator> = LazyLock::new(|| {
    let mut migrator = sqlx::migrate!("./migrations/postgres");
    migrator.set_ignore_missing(true);
    migrator
});

/// The tags a monitor is listed and filtered by: its group's while the group
/// alerts as one, its own otherwise.
macro_rules! effective_tags {
    ($t:literal) => {
        concat!(
            "COALESCE((SELECT mg.tags FROM monitor_groups mg WHERE mg.id = ",
            $t,
            ".group_id AND mg.alert_as_one), ",
            $t,
            ".tags)"
        )
    };
}
pub(crate) use effective_tags;

/// What every query that decodes a [`TargetRow`] selects or returns, for the
/// targets row the query names `$t`.
macro_rules! target_columns {
    ($t:literal) => {
        concat!(
            $t,
            ".id",
            ", ",
            $t,
            ".name",
            ", ",
            $t,
            ".check_spec",
            ", ",
            $t,
            ".interval_secs",
            ", ",
            $t,
            ".enabled",
            ", ",
            $t,
            ".tags",
            ", ",
            $crate::storage::postgres::effective_tags!($t),
            " AS effective_tags, ",
            $crate::storage::channel_bindings::target_alerts_column!($t),
            ", ",
            $t,
            ".region_policy",
            ", ",
            $t,
            ".alert_confirmations",
            ", ",
            $t,
            ".notify_recovery",
            ", ",
            $t,
            ".renotify_interval_secs",
            ", ",
            $t,
            ".recovery_period_secs",
            ", ",
            "(SELECT mg.name FROM monitor_groups mg WHERE mg.id = ",
            $t,
            ".group_id) AS group_name",
            ", ",
            $t,
            ".group_id",
            ", ",
            $t,
            ".owner_user_id",
            ", ",
            $t,
            ".write_source",
            ", ",
            $t,
            ".created_at",
            ", ",
            $t,
            ".updated_at",
            ", ",
            $t,
            ".plan_hold_at",
            ", ",
            $t,
            ".slowed_at"
        )
    };
}
pub(crate) use target_columns;

const TARGET_COLUMNS: &str = target_columns!("targets");
const EFFECTIVE_TAGS: &str = effective_tags!("targets");

/// Org-scoped Postgres-backed target store. Every query binds the `org`
/// passed by the caller (resolved from the request's `CurrentOrg`) so reads,
/// updates, and deletes are isolated to that organisation. The store holds no
/// ambient org of its own — a missing scope is a compile error, not a silent
/// cross-tenant read. Cross-tenant operations (e.g. scheduler-wide
/// enumeration) go through `crate::storage::admin::AdminRepo`, never through
/// this type.
pub struct PostgresTargetStore {
    pool: PgPool,
    cipher: Option<Arc<Cipher>>,
    /// Region assigned to targets created through this store, so a new target
    /// is scheduled immediately instead of waiting for boot reconciliation.
    default_region: Arc<str>,
}

/// The owner check runs on its own connection, so a membership removed between
/// it and the write lands here as a constraint violation. Same answer either
/// way rather than a 500.
fn owner_left_the_org(e: &sqlx::Error) -> bool {
    e.as_database_error().is_some_and(|d| {
        d.code().as_deref() == Some("23503") && d.constraint() == Some("targets_owner_is_member_fk")
    })
}

fn owner_not_member() -> AppError {
    AppError::bad_request_field(
        crate::error::codes::OWNER_NOT_MEMBER,
        "owner_user_id is not a member of this org",
        "owner_user_id",
    )
}

fn kind_changed(e: &sqlx::Error) -> bool {
    e.as_database_error().is_some_and(|d| {
        d.code().as_deref() == Some("23514") && d.constraint() == Some("targets_kind_immutable")
    })
}

impl PostgresTargetStore {
    /// Open the pool and run Postgres migrations. Returns just the pool so
    /// startup can provision the default org before constructing the store.
    pub async fn connect_pool(cfg: &PostgresConfig) -> Result<PgPool> {
        tracing::info!(
            max_connections = cfg.max_connections,
            min_connections = cfg.min_connections,
            "connecting to postgres"
        );
        let pool = PgPoolOptions::new()
            .max_connections(cfg.max_connections)
            .min_connections(cfg.min_connections)
            .acquire_timeout(Duration::from_secs(cfg.acquire_timeout_secs))
            // Per-connection so self-host deploys without the tuned
            // postgresql.conf still cap leaked-transaction connection pins.
            .after_connect(|conn, _meta| {
                Box::pin(async move {
                    conn.execute("SET idle_in_transaction_session_timeout = '30s'")
                        .await?;
                    Ok(())
                })
            })
            .connect(&cfg.url)
            .await
            .context("failed to connect to postgres")?;
        tracing::info!("running postgres migrations");
        MIGRATOR.run(&pool).await.context("postgres migrations")?;
        // Non-fatal: the DEFAULT partition accepts writes even if provisioning
        // fails, and the daily retention tick retries. Don't block boot on it.
        if let Err(err) = super::partitions::ensure_partitions(&pool).await {
            tracing::warn!(?err, "partition provisioning at boot failed; continuing");
        }
        assert_default_plan_present(&pool).await?;
        tracing::info!("postgres ready");
        Ok(pool)
    }

    pub fn from_pool(pool: PgPool, cipher: Option<Arc<Cipher>>) -> Self {
        Self {
            pool,
            cipher,
            default_region: Arc::from("default"),
        }
    }

    /// Set the region new targets are assigned to. Wired from
    /// `scheduler.effective_default_region()` at boot.
    pub fn with_default_region(mut self, region: impl Into<Arc<str>>) -> Self {
        self.default_region = region.into();
        self
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    fn encode_check(&self, check: &CheckSpec) -> Result<serde_json::Value> {
        let mut v = serde_json::to_value(check).context("encoding check_spec JSON")?;
        if let Some(cipher) = &self.cipher {
            encrypt_in_place(&mut v, cipher)?;
        }
        Ok(v)
    }

    fn decode_row(&self, row: TargetRow) -> Result<Target> {
        decode_target_row(row, self.cipher.as_deref())
    }

    fn rows_to_targets(&self, rows: Vec<TargetRow>) -> Result<Vec<Target>> {
        rows.into_iter().map(|r| self.decode_row(r)).collect()
    }

    /// Writes each new target's region set inside the create transaction; an
    /// empty set takes the default region. The default's row is ensured first
    /// so a store configured with a not-yet-reconciled region can't FK-violate.
    async fn assign_regions(
        &self,
        conn: &mut sqlx::PgConnection,
        sets: &[(Uuid, &[String])],
    ) -> Result<()> {
        let default: &str = &self.default_region;
        sqlx::query(
            "INSERT INTO regions (id, name, city) VALUES ($1, $1, '') \
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(default)
        .execute(&mut *conn)
        .await
        .context("assign regions: ensure default region")?;
        let mut target_ids: Vec<Uuid> = Vec::new();
        let mut region_ids: Vec<&str> = Vec::new();
        for (id, regions) in sets {
            if regions.is_empty() {
                target_ids.push(*id);
                region_ids.push(default);
            }
            for region in *regions {
                target_ids.push(*id);
                region_ids.push(region);
            }
        }
        sqlx::query(
            "INSERT INTO target_regions (target_id, region) \
             SELECT * FROM unnest($1::uuid[], $2::text[]) ON CONFLICT DO NOTHING",
        )
        .bind(&target_ids)
        .bind(&region_ids)
        .execute(&mut *conn)
        .await
        .context("assign regions: insert")?;
        Ok(())
    }
}

/// Refuse to boot if the `'free'` org default or the `'founding'` signup-cutoff
/// target is missing — either would FK-violate on the next signup. Plan-id
/// renames are blocked at the schema layer (BEFORE-UPDATE trigger on `plans`),
/// so an absent row can only come from an operator-side `DELETE`.
async fn assert_default_plan_present(pool: &PgPool) -> Result<()> {
    let (ok,): (bool,) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM plans WHERE id = 'free') \
         AND EXISTS (SELECT 1 FROM plans WHERE id = 'founding')",
    )
    .fetch_one(pool)
    .await
    .context("assert_default_plan_present: query")?;
    if !ok {
        return Err(AppError::Other(anyhow::anyhow!(
            "plans 'free' and/or 'founding' are missing — org signup would FK-violate. Restore them from the plans seed."
        )));
    }
    Ok(())
}

#[derive(sqlx::FromRow)]
pub(crate) struct TargetRow {
    pub(crate) id: Uuid,
    pub(crate) name: String,
    pub(crate) check_spec: serde_json::Value,
    pub(crate) interval_secs: i32,
    pub(crate) enabled: bool,
    pub(crate) tags: Vec<String>,
    pub(crate) effective_tags: Vec<String>,
    pub(crate) alerts: serde_json::Value,
    pub(crate) region_policy: serde_json::Value,
    pub(crate) alert_confirmations: i32,
    pub(crate) notify_recovery: bool,
    pub(crate) renotify_interval_secs: i32,
    pub(crate) recovery_period_secs: i32,
    pub(crate) group_name: Option<String>,
    pub(crate) group_id: Option<Uuid>,
    pub(crate) owner_user_id: Option<Uuid>,
    pub(crate) write_source: String,
    pub(crate) created_at: DateTime<Utc>,
    pub(crate) updated_at: DateTime<Utc>,
    pub(crate) plan_hold_at: Option<DateTime<Utc>>,
    pub(crate) slowed_at: Option<DateTime<Utc>>,
}

/// Cap on named monitors in one audit row's metadata: past this the count
/// answers "what did they stop watching" as well as a full list would.
const AUDIT_SAMPLE: usize = 100;

fn pause_action(enabled: bool) -> &'static str {
    if enabled {
        "target.resumed"
    } else {
        "target.paused"
    }
}

/// Shared shape for an audit row naming many monitors, so a bulk call and a
/// single one read the same way to whoever is asking what happened to one.
fn named_targets_metadata<'a>(
    named: impl Iterator<Item = (&'a Uuid, &'a String)>,
) -> serde_json::Value {
    let named: Vec<(&Uuid, &String)> = named.collect();
    let sample: Vec<serde_json::Value> = named
        .iter()
        .take(AUDIT_SAMPLE)
        .map(|(id, name)| serde_json::json!({ "id": id, "name": name }))
        .collect();
    serde_json::json!({
        "count": named.len(),
        "targets": sample,
        "truncated": named.len() > AUDIT_SAMPLE,
    })
}

/// Audit row for monitors moved into `to` (None: out of any group), each with
/// the group it left.
fn group_change_metadata<'a>(
    to: Option<(Uuid, &str)>,
    moved: impl Iterator<Item = (Uuid, &'a str, Option<Uuid>)>,
) -> serde_json::Value {
    let moved: Vec<(Uuid, &str, Option<Uuid>)> = moved.collect();
    let sample: Vec<serde_json::Value> = moved
        .iter()
        .take(AUDIT_SAMPLE)
        .map(
            |(id, name, from)| serde_json::json!({ "id": id, "name": name, "from_group_id": from }),
        )
        .collect();
    serde_json::json!({
        "group": to.map(|(id, name)| serde_json::json!({ "id": id, "name": name })),
        "count": moved.len(),
        "targets": sample,
        "truncated": moved.len() > AUDIT_SAMPLE,
    })
}

/// The settings an edit changed, by name only: a check can carry credentials.
/// Pausing and group moves write rows of their own.
fn changed_settings(before: &Target, after: &Target) -> Vec<&'static str> {
    let check = |t: &Target| serde_json::to_value(&t.check).ok();
    [
        ("name", before.name != after.name),
        ("check", check(before) != check(after)),
        ("interval", before.interval != after.interval),
        ("tags", before.tags != after.tags),
        ("region_policy", before.region_policy != after.region_policy),
        (
            "alert_confirmations",
            before.alert_confirmations != after.alert_confirmations,
        ),
        (
            "notify_recovery",
            before.notify_recovery != after.notify_recovery,
        ),
        (
            "renotify_interval_secs",
            before.renotify_interval_secs != after.renotify_interval_secs,
        ),
        (
            "recovery_period_secs",
            before.recovery_period_secs != after.recovery_period_secs,
        ),
        ("owner_user_id", before.owner_user_id != after.owner_user_id),
    ]
    .into_iter()
    .filter_map(|(field, differs)| differs.then_some(field))
    .collect()
}

fn updated_metadata(id: Uuid, name: &str, changed: &[&str]) -> serde_json::Value {
    serde_json::json!({ "target_id": id, "name": name, "changed": changed })
}

/// One `target.bulk_updated` row for a bulk edit, naming only the monitors it
/// changed: a call that changed nothing leaves no row.
async fn record_bulk_update(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    actor: Option<UserId>,
    changed: &[&str],
    targets: &[(Uuid, String)],
) -> Result<()> {
    if targets.is_empty() {
        return Ok(());
    }
    let mut metadata = named_targets_metadata(targets.iter().map(|(id, name)| (id, name)));
    metadata["changed"] = serde_json::json!(changed);
    crate::storage::orgs::record_audit_tx(tx, org, actor, "target.bulk_updated", metadata).await
}

/// Starts or ends the pause on the open incidents of monitors whose `enabled`
/// just flipped. The writer's insert holds a key-share lock on the `targets`
/// row through its foreign key, so the flip's `FOR UPDATE` waits it out, and
/// this runs as its own statement after the flip so it sees that incident.
/// Dated by the wall clock, not the transaction's start: a bulk flip can wait
/// on row locks while the same monitor is resumed and paused again.
///
/// LOCK ORDER: `targets`, then `incidents`, as a monitor delete takes them.
async fn mark_incident_pauses(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    ids: &[Uuid],
    enabled: bool,
) -> Result<()> {
    let sql = if enabled {
        "UPDATE incidents SET paused_from = array_append(paused_from, paused_since), \
                paused_until = array_append(paused_until, clock_timestamp()), paused_since = NULL, \
                unconfirmed_since = CASE WHEN ended_at IS NULL THEN clock_timestamp() END \
         WHERE org_id = $1 AND target_id = ANY($2) AND paused_since IS NOT NULL"
    } else {
        "UPDATE incidents SET paused_since = clock_timestamp() \
         WHERE org_id = $1 AND target_id = ANY($2) AND origin = 'monitor' \
           AND ended_at IS NULL AND paused_since IS NULL"
    };
    sqlx::query(sql)
        .bind(org.0)
        .bind(ids)
        .execute(&mut **tx)
        .await
        .context("mark incident pauses")?;
    Ok(())
}

/// Build a `Target` from a row, decrypting `check_spec` if a cipher is
/// configured. Shared between [`PostgresTargetStore`] (org-scoped reads) and
/// [`crate::storage::AdminRepo`] (cross-tenant scheduler enumeration).
pub(crate) fn decode_target_row(row: TargetRow, cipher: Option<&Cipher>) -> Result<Target> {
    let mut check_json = row.check_spec;
    if let Some(cipher) = cipher {
        decrypt_in_place(&mut check_json, cipher, row.id)?;
    }
    let check: CheckSpec =
        serde_json::from_value(check_json).context("decoding check_spec JSON")?;
    let alerts: TargetAlerts =
        serde_json::from_value(row.alerts).context("decoding alerts JSON")?;
    // Degrade a malformed/unknown policy to the default rather than failing the
    // whole row — this read feeds the cross-tenant scheduler + incident writer,
    // so one bad value must not stop scheduling for the target (or its batch).
    let region_policy = serde_json::from_value(row.region_policy).unwrap_or_else(|e| {
        tracing::warn!(target_id = %row.id, error = %e, "invalid region_policy; defaulting to majority");
        Default::default()
    });
    Ok(Target {
        id: row.id,
        name: row.name,
        check,
        interval: Duration::from_secs(row.interval_secs.max(0) as u64),
        enabled: row.enabled,
        tags: row.tags,
        effective_tags: row.effective_tags,
        alerts,
        alert_confirmations: row.alert_confirmations.max(1) as u32,
        notify_recovery: row.notify_recovery,
        renotify_interval_secs: row.renotify_interval_secs.max(0) as u32,
        recovery_period_secs: row.recovery_period_secs.max(0) as u32,
        region_policy,
        group_name: row.group_name,
        group_id: row.group_id,
        owner_user_id: row.owner_user_id,
        write_source: WriteSource::from_db(&row.write_source),
        created_at: row.created_at,
        updated_at: row.updated_at,
        plan_hold_at: row.plan_hold_at,
        slowed_at: row.slowed_at,
    })
}

/// A delete leaves its monitors' groups, so it queues behind group changes on
/// the account lock as they do: a move locks two groups in no fixed order.
async fn lock_account_for_delete(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
) -> Result<()> {
    let account = accounts::account_for_org(&mut **tx, org).await?;
    advisory_xact_lock(&mut **tx, &account_lock_key(account))
        .await
        .context("delete target: account lock")?;
    Ok(())
}

/// Settle the incidents of monitors about to be deleted, inside the delete's
/// transaction. The incidents outlive the monitors, so nothing else will close
/// a monitor's incident once its monitor is gone: it is closed here, as resolved
/// by whoever deleted the monitor and marked so it stays out of the resolution
/// metrics. A declared incident is a person's to close and stays open, with
/// paging switched off. Either way paging stops, since pages go out through
/// the monitor; notices that an incident ended still go out. An incident ever made public stays tied to the
/// pages that showed the monitor, and one closed here says so in a public
/// update rather than claiming a recovery. A maintenance window that already
/// started keeps those pages too, though it loses the monitor itself.
///
/// Locks the groups their open incidents route to, then the monitors, then the
/// group incidents and their incidents, the order every other writer takes them
/// in. An incident opening concurrently waits on the monitor and then fails on
/// its absence. A reopen that already holds its incident commits before the
/// close below reads it, so the close sees it open and closes it. A member of a
/// group incident leaves it with the delete, owing no notice of its own; the
/// one whose leaving takes the group below its rule closes the group incident
/// as deleted, not recovered.
async fn close_incidents_of_deleted_targets(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    ids: &[Uuid],
    actor: Option<UserId>,
) -> Result<u64> {
    let groups: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT routed_group_id FROM incidents \
         WHERE org_id = $2 AND target_id = ANY($1) AND ended_at IS NULL \
           AND routed_group_id IS NOT NULL ORDER BY 1",
    )
    .bind(ids)
    .bind(org.0)
    .fetch_all(&mut **tx)
    .await
    .context("delete target: member groups")?;
    for group in &groups {
        crate::storage::group_incidents::lock_group(tx, org, *group).await?;
    }
    sqlx::query("SELECT id FROM targets WHERE id = ANY($1) AND org_id = $2 ORDER BY id FOR UPDATE")
        .bind(ids)
        .bind(org.0)
        .execute(&mut **tx)
        .await
        .context("delete target: lock")?;
    let members: Vec<(Uuid, Uuid, Option<Uuid>)> = sqlx::query_as(
        "SELECT id, routed_group_id, group_incident_id FROM incidents \
         WHERE org_id = $2 AND target_id = ANY($1) AND ended_at IS NULL \
           AND routed_group_id IS NOT NULL ORDER BY group_incident_id, id",
    )
    .bind(ids)
    .bind(org.0)
    .fetch_all(&mut **tx)
    .await
    .context("delete target: routed members")?;
    let mut group_incidents: Vec<Uuid> = members.iter().filter_map(|(_, _, g)| *g).collect();
    group_incidents.dedup();
    for group_incident in &group_incidents {
        advisory_xact_lock(
            &mut **tx,
            &crate::storage::locks::incident_lock_key(*group_incident),
        )
        .await
        .context("delete target: group incident lock")?;
    }
    sqlx::query(
        "SELECT id FROM incidents WHERE id = ANY($1) AND org_id = $2 ORDER BY id FOR UPDATE",
    )
    .bind(&group_incidents)
    .bind(org.0)
    .execute(&mut **tx)
    .await
    .context("delete target: lock group incidents")?;
    sqlx::query(
        "SELECT id FROM incidents WHERE target_id = ANY($1) AND org_id = $2 ORDER BY id FOR UPDATE",
    )
    .bind(ids)
    .bind(org.0)
    .execute(&mut **tx)
    .await
    .context("delete target: lock incidents")?;
    // The pages to mute, locked in id order: a channel delete locks its
    // channel's pages in the same order, so the two never deadlock on the
    // pages they share. Only these ids are muted below; a page that becomes
    // eligible after this read is not.
    let muting: Vec<Uuid> = sqlx::query_scalar(
        "SELECT n.id FROM incident_notifications n \
         WHERE n.org_id = $2 \
           AND n.incident_id IN (SELECT id FROM incidents WHERE target_id = ANY($1) AND org_id = $2) \
           AND n.status IN ('queued', 'failed') AND n.reason <> 'resolved' \
         ORDER BY n.id FOR UPDATE OF n",
    )
    .bind(ids)
    .bind(org.0)
    .fetch_all(&mut **tx)
    .await
    .context("delete target: lock pages to mute")?;
    // One snapshot for every step: `owned` still sees the monitor links that
    // the delete is about to clear.
    let (closed,): (i64,) = sqlx::query_as(&format!(
        r#"WITH owned AS (
               SELECT id, origin, visibility, target_id, ended_at FROM incidents
               WHERE org_id = $2 AND target_id = ANY($1)
           ), closed AS (
               UPDATE incidents
               SET state = 'resolved',
                   ended_at = now(),
                   duration_secs = GREATEST(0, EXTRACT(EPOCH FROM now() - started_at))::int,
                   resolved_by = $3,
                   next_escalation_at = NULL,
                   closed_by_monitor_delete = true,
                   closing_notice_at = CASE WHEN group_incident_id IS NULL THEN now() END,
                   below_rule_owed_at = NULL,
                   resolved_at = now(),
                   updated_at = now()
               WHERE org_id = $2 AND ended_at IS NULL
                 AND id IN (SELECT id FROM owned WHERE origin = 'monitor')
               RETURNING id
           ), parked AS (
               -- A declared incident stays open but can no longer page: its
               -- pages went out through the monitor.
               UPDATE incidents
               SET paging_enabled = false, next_escalation_at = NULL, page_owed_at = NULL,
                   updated_at = now()
               WHERE org_id = $2 AND ended_at IS NULL
                 AND id IN (SELECT id FROM owned WHERE origin = 'manual')
           ), logged AS (
               INSERT INTO incident_events (org_id, incident_id, kind, actor_type, actor_id, message)
               SELECT $2, o.id, 'monitor_deleted',
                      CASE WHEN $3::uuid IS NULL THEN 'system' ELSE 'user' END, $3,
                      CASE WHEN o.origin = 'monitor'
                           THEN 'Monitor deleted. The incident was closed with it.'
                           ELSE 'Monitor deleted. The incident stays open without it.' END
               FROM owned o WHERE o.ended_at IS NULL
           ), shown AS (
               -- Ever public: one unpublished since still owes its subscribers
               -- the closing update, which reaches them through these pages.
               SELECT o.id, o.target_id FROM owned o
               WHERE {ever_public}
           ), pinned AS (
               INSERT INTO incident_status_pages (org_id, incident_id, status_page_id, component_name)
               SELECT $2, s.id, c.status_page_id, {public_name}
               FROM shown s
               JOIN status_page_components c ON c.org_id = $2 AND c.target_id = s.target_id
               JOIN targets t ON t.id = s.target_id AND t.org_id = $2
               ON CONFLICT (incident_id, status_page_id) DO NOTHING
           ), leaving AS (
               -- The windows lose this monitor when it is deleted; the pages
               -- that showed a started one keep it in their history.
               SELECT c.status_page_id, c.target_id, {public_name} AS name
               FROM status_page_components c
               JOIN targets t ON t.id = c.target_id AND t.org_id = $2
               WHERE c.org_id = $2 AND c.target_id = ANY($1)
           ), windows_kept AS (
               {keep_windows}
           ), told AS (
               INSERT INTO incident_updates (org_id, incident_id, phase, message, author, generated)
               SELECT $2, c.id, 'resolved', $4, COALESCE($3::uuid::text, 'system'), true
               FROM closed c WHERE c.id IN (SELECT id FROM shown)
           ), muted AS (
               UPDATE incident_notifications
               SET status = 'suppressed', next_attempt_at = NULL, error = 'monitor deleted'
               WHERE org_id = $2 AND id = ANY($5::uuid[])
                 AND status IN ('queued', 'failed') AND reason <> 'resolved'
           )
           SELECT count(*) FROM closed"#,
        ever_public = crate::storage::incidents::ever_public_sql("o", "$2"),
        keep_windows = crate::storage::maintenance::keep_started_windows_sql("leaving", "$2", None),
        public_name = crate::storage::page_sql::public_name_sql("c", "t"),
    ))
    .bind(ids)
    .bind(org.0)
    .bind(actor.map(|u| u.0))
    .bind(MONITOR_DELETED_MESSAGE)
    .bind(&muting)
    .fetch_one(&mut **tx)
    .await
    .context("delete target: close incidents")?;
    for (member, group, _) in members {
        crate::storage::group_incidents::member_closed(
            tx,
            org,
            group,
            member,
            crate::storage::group_incidents::MemberLeft::Deleted(actor),
            ids,
        )
        .await?;
    }
    Ok(closed.max(0) as u64)
}

#[async_trait]
impl TargetStore for PostgresTargetStore {
    async fn list(&self, org: OrgId, filter: TargetFilter) -> Result<Vec<Target>> {
        let limit = filter.limit.unwrap_or(100).min(10_000) as i64;
        let offset = filter.offset as i64;
        let order_clause = match filter.sort {
            TargetSort::RecentActivity => "ORDER BY updated_at DESC",
            TargetSort::Name => "ORDER BY name ASC",
            TargetSort::Created => "ORDER BY created_at ASC",
        };
        let q_like = filter
            .q
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| format!("%{s}%"));
        let group = filter
            .group
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let sql = format!(
            r#"SELECT {TARGET_COLUMNS}
               FROM targets
               WHERE org_id = $1
                 AND ($2::bool IS NULL OR enabled = $2)
                 AND ($3::text IS NULL OR $3 = ANY({EFFECTIVE_TAGS}))
                 AND ($4::text IS NULL OR name ILIKE $4)
                 AND ($5::text IS NULL OR group_id = (
                     SELECT mg.id FROM monitor_groups mg WHERE mg.org_id = $1 AND mg.name = $5))
                 AND ($6::uuid IS NULL OR owner_user_id = $6)
                 AND ($9::text IS NULL OR kind = $9)
                 AND ($10::text IS NULL OR EXISTS (
                     SELECT 1 FROM target_regions tr
                     WHERE tr.target_id = targets.id AND tr.region = $10))
               {order_clause}
               LIMIT $7 OFFSET $8"#,
        );
        let rows: Vec<TargetRow> = sqlx::query_as::<_, TargetRow>(&sql)
            .bind(org.0)
            .bind(filter.enabled)
            .bind(filter.tag)
            .bind(q_like)
            .bind(group)
            .bind(filter.owner)
            .bind(limit)
            .bind(offset)
            .bind(filter.kind)
            .bind(filter.region)
            .fetch_all(&self.pool)
            .await
            .context("query targets")?;
        self.rows_to_targets(rows)
    }

    async fn distinct_groups(&self, org: OrgId) -> Result<Vec<String>> {
        let rows: Vec<(String,)> =
            sqlx::query_as("SELECT name FROM monitor_groups WHERE org_id = $1 ORDER BY name")
                .bind(org.0)
                .fetch_all(&self.pool)
                .await
                .context("distinct target groups")?;
        Ok(rows.into_iter().map(|(g,)| g).collect())
    }

    async fn count_by_kind(
        &self,
        org: OrgId,
        filter: TargetFilter,
    ) -> Result<std::collections::HashMap<String, i64>> {
        let q_like = filter
            .q
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("%{s}%"));
        let group = filter
            .group
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let rows: Vec<(Option<String>, i64)> = sqlx::query_as(&format!(
            r#"SELECT kind, count(*)
               FROM targets
               WHERE org_id = $1
                 AND ($2::bool IS NULL OR enabled = $2)
                 AND ($3::text IS NULL OR $3 = ANY({EFFECTIVE_TAGS}))
                 AND ($4::text IS NULL OR name ILIKE $4)
                 AND ($5::text IS NULL OR group_id = (
                     SELECT mg.id FROM monitor_groups mg WHERE mg.org_id = $1 AND mg.name = $5))
                 AND ($6::uuid IS NULL OR owner_user_id = $6)
               GROUP BY kind"#,
        ))
        .bind(org.0)
        .bind(filter.enabled)
        .bind(filter.tag)
        .bind(q_like)
        .bind(group)
        .bind(filter.owner)
        .fetch_all(&self.pool)
        .await
        .context("count targets by kind")?;
        Ok(rows
            .into_iter()
            .filter_map(|(kind, n)| kind.map(|k| (k, n)))
            .collect())
    }

    async fn names(&self, org: OrgId) -> Result<std::collections::HashMap<Uuid, String>> {
        let rows: Vec<(Uuid, String)> =
            sqlx::query_as("SELECT id, name FROM targets WHERE org_id = $1")
                .bind(org.0)
                .fetch_all(&self.pool)
                .await
                .context("query target names")?;
        Ok(rows.into_iter().collect())
    }

    async fn names_and_kinds(
        &self,
        org: OrgId,
    ) -> Result<std::collections::HashMap<Uuid, (String, String)>> {
        let rows: Vec<(Uuid, String, Option<String>)> =
            sqlx::query_as("SELECT id, name, check_spec->>'type' FROM targets WHERE org_id = $1")
                .bind(org.0)
                .fetch_all(&self.pool)
                .await
                .context("query target names + kinds")?;
        Ok(rows
            .into_iter()
            .map(|(id, name, kind)| (id, (name, kind.unwrap_or_default())))
            .collect())
    }

    async fn hosts_by_kind(&self, org: OrgId, kinds: &[&str]) -> Result<Vec<(String, String)>> {
        // tls_cert keys its subject as `host`, dns and domain_expiry as `domain`.
        let rows: Vec<(Option<String>, Option<String>)> = sqlx::query_as(
            r#"SELECT kind, coalesce(check_spec->>'host', check_spec->>'domain')
               FROM targets
               WHERE org_id = $1 AND kind = ANY($2)"#,
        )
        .bind(org.0)
        .bind(kinds)
        .fetch_all(&self.pool)
        .await
        .context("query target hosts by kind")?;
        Ok(rows
            .into_iter()
            .filter_map(|(kind, host)| Some((kind?, host?)))
            .collect())
    }

    async fn get(&self, org: OrgId, id: Uuid) -> Result<Option<Target>> {
        let row: Option<TargetRow> = sqlx::query_as::<_, TargetRow>(&format!(
            "SELECT {TARGET_COLUMNS} FROM targets WHERE id = $1 AND org_id = $2"
        ))
        .bind(id)
        .bind(org.0)
        .fetch_optional(&self.pool)
        .await
        .context("get target by id")?;
        match row {
            Some(r) => Ok(Some(self.decode_row(r)?)),
            None => Ok(None),
        }
    }

    async fn create(
        &self,
        org: OrgId,
        new: NewTarget,
        source: WriteSource,
        actor: Option<UserId>,
        caps: WriteCaps,
    ) -> Result<Target> {
        let (max_targets, max_flow_checks) = (caps.targets, caps.flow_checks);
        let check_json = self.encode_check(&new.check)?;
        let region_policy_json = serde_json::to_value(new.region_policy.unwrap_or_default())
            .context("encoding region_policy JSON")?;
        // A per-account advisory lock held across count+INSERT in one tx. The
        // count-in-INSERT predicate alone is NOT race-safe under READ
        // COMMITTED — concurrent creators each see a snapshot count and all
        // pass `+1 <= limit`, overshooting. The subject is the account, not
        // the org: the cap is pooled, so two creates in two orgs of one
        // account have to contend.
        let mut tx = self.pool.begin().await.context("create target: begin")?;
        let account = accounts::account_for_org(&mut *tx, org).await?;
        advisory_xact_lock(&mut *tx, &account_lock_key(account))
            .await
            .context("create target: advisory lock")?;
        let (current,): (i64,) = sqlx::query_as(&count_sql::targets())
            .bind(account.0)
            .fetch_one(&mut *tx)
            .await
            .context("create target: count")?;
        if current + 1 > max_targets {
            tx.rollback().await.ok();
            return Err(AppError::quota_exceeded(
                "max_targets",
                current,
                max_targets,
                "free",
            ));
        }
        // Flow carries a tighter sub-cap, enforced under the same lock so
        // concurrent creators can't each pass a stale snapshot and overshoot it.
        if matches!(new.check, CheckSpec::Flow(_)) {
            let (flow_current,): (i64,) = sqlx::query_as(&count_sql::flow())
                .bind(account.0)
                .fetch_one(&mut *tx)
                .await
                .context("create target: flow count")?;
            if flow_current + 1 > max_flow_checks {
                tx.rollback().await.ok();
                return Err(AppError::quota_exceeded(
                    "max_flow_checks",
                    flow_current,
                    max_flow_checks,
                    "free",
                ));
            }
        }
        let channel_ids: Vec<Uuid> = new.alerts.iter().map(|b| b.channel_id).collect();
        lock_bound_channels(&mut tx, org, &channel_ids, ALERT_CHANNEL_FIELD).await?;
        let group_id = resolve_group(
            &mut tx,
            org,
            new.group_choice(),
            source,
            actor,
            Some(max_targets),
        )
        .await?;
        let row: TargetRow = sqlx::query_as::<_, TargetRow>(&format!(
            r#"INSERT INTO targets (org_id, name, check_spec, interval_secs, enabled, tags,
                                    group_id, owner_user_id, write_source, region_policy,
                                    alert_confirmations, notify_recovery, renotify_interval_secs,
                                    recovery_period_secs)
               VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
               RETURNING {TARGET_COLUMNS}"#,
        ))
        .bind(org.0)
        .bind(&new.name)
        .bind(check_json)
        .bind(new.interval.as_secs() as i32)
        .bind(new.enabled)
        .bind(&new.tags)
        .bind(group_id)
        .bind(new.owner())
        .bind(source.as_str())
        .bind(region_policy_json)
        .bind(new.alert_confirmations.max(1) as i32)
        .bind(new.notify_recovery)
        .bind(new.renotify_interval_secs as i32)
        .bind(new.recovery_period() as i32)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| match owner_left_the_org(&e) {
            true => owner_not_member(),
            false => anyhow::Error::new(e).context("insert target").into(),
        })?;
        let targets = vec![row.id; channel_ids.len()];
        let positions: Vec<i32> = (0..).take(channel_ids.len()).collect();
        insert_bindings(
            &mut tx,
            org,
            BindingOwner::Target,
            &targets,
            &channel_ids,
            &positions,
        )
        .await?;
        let regions = new.regions.as_deref().unwrap_or_default();
        self.assign_regions(&mut tx, &[(row.id, regions)]).await?;
        let joined = GroupMove {
            target: row.id,
            from: None,
            to: group_id,
        };
        follow_moves(&mut tx, org, &[joined], caps.public_components, actor).await?;
        crate::storage::orgs::record_audit_tx(
            &mut tx,
            org,
            actor,
            "target.created",
            serde_json::json!({
                "target_id": row.id,
                "name": new.name,
                "kind": new.check.kind(),
            }),
        )
        .await?;
        tx.commit().await.context("create target: commit")?;
        // Returned before the bindings above were written.
        let mut target = self.decode_row(row)?;
        target.alerts = new.alerts;
        Ok(target)
    }

    async fn update(
        &self,
        org: OrgId,
        id: Uuid,
        update: TargetUpdate,
        source: Option<WriteSource>,
        actor: Option<UserId>,
        caps: WriteCaps,
    ) -> Result<Option<Target>> {
        let check_json = update
            .check
            .as_ref()
            .map(|c| self.encode_check(c))
            .transpose()?;
        let interval_secs = update.interval.map(|d| d.as_secs() as i32);
        let region_policy_json = update
            .region_policy
            .map(|p| serde_json::to_value(p).context("encoding region_policy JSON"))
            .transpose()?;

        // Same contract as `set_enabled`: an update that enables the target
        // re-arms its heartbeat in the same statement.
        let rearm_cte = if update.enabled == Some(true) {
            r#"WITH rearmed AS (
                   UPDATE heartbeat_monitors hm SET armed_at = now()
                   FROM targets t
                   WHERE hm.org_id = $11 AND hm.target_id = $1
                     AND t.id = hm.target_id AND t.enabled = false
               )
            "#
        } else {
            ""
        };
        let channel_ids: Option<Vec<Uuid>> = update
            .alerts
            .as_ref()
            .map(|a| a.iter().map(|b| b.channel_id).collect());
        let mut tx = self.pool.begin().await.context("update target: begin")?;
        // LOCK ORDER: the account for a group change, channels, then the
        // groups left and joined, then the `targets` row, then its bindings.
        let choice = update.group_choice();
        if choice.is_some() {
            let account = accounts::account_for_org(&mut *tx, org).await?;
            advisory_xact_lock(&mut *tx, &account_lock_key(account))
                .await
                .context("update target: account lock")?;
        }
        if let Some(ids) = &channel_ids {
            lock_bound_channels(&mut tx, org, ids, ALERT_CHANNEL_FIELD).await?;
        }
        let mut left: Option<Uuid> = None;
        let group_id = match choice {
            Some(choice) => {
                left = sqlx::query_scalar(
                    "SELECT group_id FROM targets WHERE id = $1 AND org_id = $2",
                )
                .bind(id)
                .bind(org.0)
                .fetch_optional(&mut *tx)
                .await
                .context("update target: current group")?
                .flatten();
                let joined = resolve_group(
                    &mut tx,
                    org,
                    choice,
                    source.unwrap_or_default(),
                    actor,
                    Some(caps.targets),
                )
                .await?;
                if let Some(from) = left.filter(|g| Some(*g) != joined) {
                    crate::storage::group_incidents::lock_group(&mut tx, org, from).await?;
                }
                Some(joined)
            }
            None => None,
        };
        // Read under a row lock, so a concurrent edit can't land between the
        // state this compares against and the write that follows, and two
        // saves of one monitor's bindings run one after the other.
        //
        // LOCK ORDER: this takes the `targets` row before the statement below
        // touches `heartbeat_monitors`, matching `set_enabled`. Hoisting the
        // rearm ahead of this read would invert the pair and deadlock a resume
        // racing a bulk resume of the same monitor.
        let Some(before) = sqlx::query_as::<_, TargetRow>(&format!(
            "SELECT {TARGET_COLUMNS} FROM targets WHERE id = $1 AND org_id = $2 FOR UPDATE"
        ))
        .bind(id)
        .bind(org.0)
        .fetch_optional(&mut *tx)
        .await
        .context("update target: read current")?
        else {
            return Ok(None);
        };
        let before = self.decode_row(before)?;
        // Group changes hold the account lock, so the group read above holds.
        if group_id.is_some() && before.group_id != left {
            return Err(AppError::conflict(
                crate::error::codes::GROUP_CHANGE_CONFLICT,
                "the group changed while saving; try again",
            ));
        }
        let rebound = match &channel_ids {
            Some(ids) => set_bindings(&mut tx, org, BindingOwner::Target, id, ids).await?,
            None => false,
        };
        let sql = format!(
            r#"{rearm_cte}UPDATE targets SET
                 name = COALESCE($2, name),
                 check_spec = COALESCE($3, check_spec),
                 interval_secs = COALESCE($4, interval_secs),
                 enabled = COALESCE($5, enabled),
                 tags = COALESCE($6, tags),
                 region_policy = COALESCE($13, region_policy),
                 alert_confirmations = COALESCE($14, alert_confirmations),
                 notify_recovery = COALESCE($15, notify_recovery),
                 renotify_interval_secs = COALESCE($16, renotify_interval_secs),
                 recovery_period_secs = COALESCE($17, recovery_period_secs),
                 group_id = CASE WHEN $7::bool THEN $8 ELSE group_id END,
                 owner_user_id = CASE WHEN $9::bool THEN $10 ELSE owner_user_id END,
                 write_source = COALESCE($12, write_source),
                 updated_at = now()
               WHERE id = $1 AND org_id = $11
               RETURNING {TARGET_COLUMNS}"#,
        );
        let query = sqlx::query_as::<_, TargetRow>(&sql)
            .bind(id)
            .bind(update.name)
            .bind(check_json)
            .bind(interval_secs)
            .bind(update.enabled)
            .bind(update.tags)
            .bind(group_id.is_some())
            .bind(group_id.flatten())
            .bind(update.owner_user_id.is_some())
            .bind(update.owner_user_id.flatten())
            .bind(org.0)
            .bind(source.map(WriteSource::as_str))
            .bind(region_policy_json)
            .bind(update.alert_confirmations.map(|n| n.max(1) as i32))
            .bind(update.notify_recovery)
            .bind(update.renotify_interval_secs.map(|n| n as i32))
            .bind(update.recovery_period_secs.map(|n| n as i32));
        let after = query
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| {
                if owner_left_the_org(&e) {
                    owner_not_member()
                } else if kind_changed(&e) {
                    AppError::check_kind_immutable()
                } else {
                    anyhow::Error::new(e).context("update target").into()
                }
            })
            .and_then(|row| self.decode_row(row))?;
        if after.enabled != before.enabled {
            mark_incident_pauses(&mut tx, org, &[id], after.enabled).await?;
            crate::storage::orgs::record_audit_tx(
                &mut tx,
                org,
                actor,
                pause_action(after.enabled),
                named_targets_metadata(std::iter::once((&after.id, &after.name))),
            )
            .await?;
        }
        if after.group_id != before.group_id {
            crate::storage::orgs::record_audit_tx(
                &mut tx,
                org,
                actor,
                "target.group_changed",
                group_change_metadata(
                    after.group_id.zip(after.group_name.as_deref()),
                    std::iter::once((id, after.name.as_str(), before.group_id)),
                ),
            )
            .await?;
            let moved = GroupMove {
                target: id,
                from: before.group_id,
                to: after.group_id,
            };
            follow_moves(&mut tx, org, &[moved], caps.public_components, actor).await?;
        }
        let mut changed = changed_settings(&before, &after);
        if rebound {
            changed.push("alerts");
        }
        if !changed.is_empty() {
            crate::storage::orgs::record_audit_tx(
                &mut tx,
                org,
                actor,
                "target.updated",
                updated_metadata(id, &after.name, &changed),
            )
            .await?;
        }
        tx.commit().await.context("update target: commit")?;
        Ok(Some(after))
    }

    async fn delete(&self, org: OrgId, id: Uuid, actor: Option<UserId>) -> Result<bool> {
        let mut tx = self.pool.begin().await.context("delete target: begin")?;
        lock_account_for_delete(&mut tx, org).await?;
        let incidents_closed =
            close_incidents_of_deleted_targets(&mut tx, org, &[id], actor).await?;
        lock_bindings_of(&mut tx, org, &[id]).await?;
        // RETURNING, not a prior read: after the commit there is nothing left
        // to read the name from.
        let removed: Option<(String, String)> = sqlx::query_as(
            "DELETE FROM targets WHERE id = $1 AND org_id = $2 \
             RETURNING name, check_spec->>'type'",
        )
        .bind(id)
        .bind(org.0)
        .fetch_optional(&mut *tx)
        .await
        .context("delete target")?;
        if let Some((name, kind)) = &removed {
            crate::storage::orgs::record_audit_tx(
                &mut tx,
                org,
                actor,
                "target.deleted",
                serde_json::json!({
                    "target_id": id,
                    "name": name,
                    "kind": kind,
                    "incidents_closed": incidents_closed,
                }),
            )
            .await?;
        }
        tx.commit().await.context("delete target: commit")?;
        Ok(removed.is_some())
    }

    async fn bulk_create(
        &self,
        org: OrgId,
        items: Vec<PlacedTarget>,
        source: WriteSource,
        actor: Option<UserId>,
        caps: WriteCaps,
    ) -> Result<Vec<Target>> {
        let (max_targets, max_flow_checks) = (caps.targets, caps.flow_checks);
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let flow_len = items
            .iter()
            .filter(|i| matches!(i.target.check, CheckSpec::Flow(_)))
            .count() as i64;
        let mut region_sets: Vec<Vec<String>> = Vec::with_capacity(items.len());
        let mut escalation_policies: Vec<Option<Uuid>> = Vec::with_capacity(items.len());
        let items: Vec<NewTarget> = items
            .into_iter()
            .map(|i| {
                region_sets.push(i.regions);
                escalation_policies.push(i.escalation_policy_id);
                i.target
            })
            .collect();

        // Same lock-then-count-then-write pattern as the singular path:
        // the per-org advisory lock makes the count accurate against a
        // concurrent bulk (a count subquery alone is not race-safe under
        // READ COMMITTED). All-or-nothing on the cap.
        // Ids are minted here so each row's region set can be keyed to it
        // without leaning on RETURNING order, which Postgres does not promise.
        // A policy deleted since the caller read it binds nothing, as in
        // `set_target_policy`.
        let sql = format!(
            r#"INSERT INTO targets (id, org_id, name, check_spec, interval_secs, enabled, tags,
                                    group_id, owner_user_id, write_source,
                                    alert_confirmations, notify_recovery, renotify_interval_secs,
                                    recovery_period_secs, region_policy, escalation_policy_id)
               SELECT u.id, $8, u.name, u.check_spec, u.interval_secs, u.enabled,
                      ARRAY(SELECT jsonb_array_elements_text(u.tags)),
                      u.group_id, u.owner_user_id,
                      $9,
                      u.alert_confirmations, u.notify_recovery, u.renotify_interval_secs,
                      u.recovery_period_secs, u.region_policy,
                      (SELECT p.id FROM escalation_policies p
                        WHERE p.id = u.escalation_policy_id AND p.org_id = $8 AND p.deleted_at IS NULL)
               FROM UNNEST($1::text[], $2::jsonb[], $3::int4[], $4::bool[], $5::jsonb[],
                           $6::uuid[], $7::uuid[], $10::int4[], $11::bool[], $12::int4[],
                           $13::jsonb[], $14::uuid[], $15::int4[], $16::uuid[])
                    AS u(name, check_spec, interval_secs, enabled, tags,
                         group_id, owner_user_id, alert_confirmations, notify_recovery,
                         renotify_interval_secs, region_policy, id, recovery_period_secs,
                         escalation_policy_id)
               RETURNING {TARGET_COLUMNS}"#
        );

        let len = items.len();
        let mut names: Vec<String> = Vec::with_capacity(len);
        let mut intervals: Vec<i32> = Vec::with_capacity(len);
        let mut enabled: Vec<bool> = Vec::with_capacity(len);
        // Postgres rejects ragged 2-D arrays (text[][] must be rectangular), so
        // pass per-row tag lists as jsonb and unpack on the server side.
        let mut tags_json: Vec<Json<Vec<String>>> = Vec::with_capacity(len);
        let mut owner_user_id: Vec<Option<Uuid>> = Vec::with_capacity(len);
        let mut confirmations: Vec<i32> = Vec::with_capacity(len);
        let mut recoveries: Vec<bool> = Vec::with_capacity(len);
        let mut renotifies: Vec<i32> = Vec::with_capacity(len);
        let mut recovery_periods: Vec<i32> = Vec::with_capacity(len);
        let mut policies: Vec<Json<RegionIncidentPolicy>> = Vec::with_capacity(len);
        let ids: Vec<Uuid> = (0..len).map(|_| Uuid::new_v4()).collect();

        let mut tx = self.pool.begin().await.context("bulk create: begin")?;
        let account = accounts::account_for_org(&mut *tx, org).await?;
        advisory_xact_lock(&mut *tx, &account_lock_key(account))
            .await
            .context("bulk create: advisory lock")?;
        let (current,): (i64,) = sqlx::query_as(&count_sql::targets())
            .bind(account.0)
            .fetch_one(&mut *tx)
            .await
            .context("bulk create: count")?;
        if current + len as i64 > max_targets {
            tx.rollback().await.ok();
            return Err(AppError::quota_exceeded(
                "max_targets",
                current,
                max_targets,
                "free",
            ));
        }
        if flow_len > 0 {
            let (flow_current,): (i64,) = sqlx::query_as(&count_sql::flow())
                .bind(account.0)
                .fetch_one(&mut *tx)
                .await
                .context("bulk create: flow count")?;
            if flow_current + flow_len > max_flow_checks {
                tx.rollback().await.ok();
                return Err(AppError::quota_exceeded(
                    "max_flow_checks",
                    flow_current,
                    max_flow_checks,
                    "free",
                ));
            }
        }
        let (mut bound_targets, mut bound_channels, mut bound_at) =
            (Vec::new(), Vec::new(), Vec::new());
        for (id, new) in ids.iter().zip(&items) {
            for (position, binding) in (0_i32..).zip(new.alerts.iter()) {
                bound_targets.push(*id);
                bound_channels.push(binding.channel_id);
                bound_at.push(position);
            }
        }
        lock_bound_channels(&mut tx, org, &bound_channels, ALERT_CHANNEL_FIELD).await?;
        let choices: Vec<Option<GroupChoice<'_>>> =
            items.iter().map(|t| t.group_choice()).collect();
        let group_ids =
            resolve_groups(&mut tx, org, &choices, source, actor, Some(max_targets)).await?;
        let alerts: Vec<TargetAlerts> = items.iter().map(|t| t.alerts.clone()).collect();

        let rows: Vec<TargetRow> = if let Some(cipher) = &self.cipher {
            // Cipher path: walk each CheckSpec via serde_json::Value so credential
            // fields can be wrapped before binding.
            let mut check_specs: Vec<Json<serde_json::Value>> = Vec::with_capacity(len);
            for new in items {
                recovery_periods.push(new.recovery_period() as i32);
                let mut v = serde_json::to_value(&new.check).context("encoding check_spec JSON")?;
                encrypt_in_place(&mut v, cipher)?;
                names.push(new.name);
                check_specs.push(Json(v));
                intervals.push(new.interval.as_secs() as i32);
                enabled.push(new.enabled);
                tags_json.push(Json(new.tags));
                owner_user_id.push(new.owner_user_id.flatten());
                confirmations.push(new.alert_confirmations.max(1) as i32);
                recoveries.push(new.notify_recovery);
                renotifies.push(new.renotify_interval_secs as i32);
                policies.push(Json(new.region_policy.unwrap_or_default()));
            }
            sqlx::query_as::<_, TargetRow>(&sql)
                .bind(&names)
                .bind(&check_specs)
                .bind(&intervals)
                .bind(&enabled)
                .bind(&tags_json)
                .bind(&group_ids)
                .bind(&owner_user_id)
                .bind(org.0)
                .bind(source.as_str())
                .bind(&confirmations)
                .bind(&recoveries)
                .bind(&renotifies)
                .bind(&policies)
                .bind(&ids)
                .bind(&recovery_periods)
                .bind(&escalation_policies)
                .fetch_all(&mut *tx)
                .await
                .context("bulk insert targets")?
        } else {
            // Plaintext path: bind CheckSpec directly so sqlx serializes straight to
            // wire bytes, skipping the intermediate Value tree.
            let mut check_specs: Vec<Json<CheckSpec>> = Vec::with_capacity(len);
            for new in items {
                recovery_periods.push(new.recovery_period() as i32);
                names.push(new.name);
                check_specs.push(Json(new.check));
                intervals.push(new.interval.as_secs() as i32);
                enabled.push(new.enabled);
                tags_json.push(Json(new.tags));
                owner_user_id.push(new.owner_user_id.flatten());
                confirmations.push(new.alert_confirmations.max(1) as i32);
                recoveries.push(new.notify_recovery);
                renotifies.push(new.renotify_interval_secs as i32);
                policies.push(Json(new.region_policy.unwrap_or_default()));
            }
            sqlx::query_as::<_, TargetRow>(&sql)
                .bind(&names)
                .bind(&check_specs)
                .bind(&intervals)
                .bind(&enabled)
                .bind(&tags_json)
                .bind(&group_ids)
                .bind(&owner_user_id)
                .bind(org.0)
                .bind(source.as_str())
                .bind(&confirmations)
                .bind(&recoveries)
                .bind(&renotifies)
                .bind(&policies)
                .bind(&ids)
                .bind(&recovery_periods)
                .bind(&escalation_policies)
                .fetch_all(&mut *tx)
                .await
                .context("bulk insert targets")?
        };
        let joined: Vec<GroupMove> = rows
            .iter()
            .filter(|r| r.group_id.is_some())
            .map(|r| GroupMove {
                target: r.id,
                from: None,
                to: r.group_id,
            })
            .collect();
        follow_moves(&mut tx, org, &joined, caps.public_components, actor).await?;

        insert_bindings(
            &mut tx,
            org,
            BindingOwner::Target,
            &bound_targets,
            &bound_channels,
            &bound_at,
        )
        .await?;

        let sets: Vec<(Uuid, &[String])> = ids
            .iter()
            .copied()
            .zip(region_sets.iter().map(Vec::as_slice))
            .collect();
        self.assign_regions(&mut tx, &sets).await?;
        crate::storage::orgs::record_audit_tx(
            &mut tx,
            org,
            actor,
            "target.bulk_created",
            named_targets_metadata(rows.iter().map(|r| (&r.id, &r.name))),
        )
        .await?;
        tx.commit().await.context("bulk create: commit")?;
        let position: HashMap<Uuid, usize> =
            ids.iter().enumerate().map(|(i, id)| (*id, i)).collect();
        let mut rows = rows;
        rows.sort_by_key(|r| position[&r.id]);
        // Returned before the bindings above were written.
        let mut targets = self.rows_to_targets(rows)?;
        for (target, alerts) in targets.iter_mut().zip(alerts) {
            target.alerts = alerts;
        }
        Ok(targets)
    }

    async fn list_updated_since(&self, org: OrgId, since: DateTime<Utc>) -> Result<Vec<Target>> {
        let rows: Vec<TargetRow> = sqlx::query_as::<_, TargetRow>(&format!(
            "SELECT {TARGET_COLUMNS} FROM targets WHERE org_id = $1 AND updated_at > $2"
        ))
        .bind(org.0)
        .bind(since)
        .fetch_all(&self.pool)
        .await
        .context("query targets updated since")?;
        self.rows_to_targets(rows)
    }

    async fn list_tags(
        &self,
        org: OrgId,
        prefix: Option<String>,
        limit: usize,
    ) -> Result<Vec<TagCount>> {
        let prefix_pat = prefix.as_deref().map(|p| format!("{p}%"));
        let rows: Vec<(String, i64)> = sqlx::query_as(&format!(
            r#"SELECT tag, count(*) AS c
               FROM targets, unnest({EFFECTIVE_TAGS}) AS tag
               WHERE org_id = $1
                 AND ($2::text IS NULL OR tag LIKE $2)
               GROUP BY tag
               ORDER BY c DESC, tag ASC
               LIMIT $3"#,
        ))
        .bind(org.0)
        .bind(prefix_pat)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await
        .context("aggregate tag counts")?;
        Ok(rows
            .into_iter()
            .map(|(name, c)| TagCount {
                name,
                count: c.max(0) as u64,
            })
            .collect())
    }

    async fn summary(&self, org: OrgId) -> Result<TargetsSummary> {
        let row: (i64, i64) = sqlx::query_as(
            r#"SELECT count(*) FILTER (WHERE TRUE),
                      count(*) FILTER (WHERE enabled)
               FROM targets
               WHERE org_id = $1"#,
        )
        .bind(org.0)
        .fetch_one(&self.pool)
        .await
        .context("targets summary")?;
        let total = row.0.max(0) as u64;
        let enabled = row.1.max(0) as u64;
        Ok(TargetsSummary {
            total,
            enabled,
            disabled: total - enabled,
        })
    }

    async fn set_enabled(
        &self,
        org: OrgId,
        ids: &[Uuid],
        enabled: bool,
        actor: Option<UserId>,
    ) -> Result<Vec<Uuid>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        // `prev` is the pre-update snapshot, and it does three jobs: enabling
        // re-arms heartbeat monitors off it, so only real disabled→enabled flips
        // touch; it tells the audit row which ids actually changed state; and its
        // `FOR UPDATE` serialises two concurrent flips of the same monitor, which
        // would otherwise both read the same `was` and both write an audit row
        // for one state change.
        //
        // LOCK ORDER: targets first, then `heartbeat_monitors` — `prev` is what
        // `rearmed` reads, so the dependency pins that order. `update()` takes
        // the same two locks in the same order. Reversing either invites a
        // deadlock between a single resume and a bulk one.
        let sql = if enabled {
            r#"WITH prev AS (
                   SELECT id, name, enabled FROM targets
                   WHERE id = ANY($1) AND org_id = $3
                   FOR UPDATE
               ), rearmed AS (
                   UPDATE heartbeat_monitors hm SET armed_at = now()
                   FROM prev
                   WHERE hm.org_id = $3 AND hm.target_id = prev.id
                     AND prev.enabled = false
               )
               UPDATE targets t SET enabled = $2, updated_at = now()
               FROM prev WHERE t.id = prev.id AND t.org_id = $3
               RETURNING t.id, t.name, prev.enabled AS was"#
        } else {
            r#"WITH prev AS (
                   SELECT id, name, enabled FROM targets
                   WHERE id = ANY($1) AND org_id = $3
                   FOR UPDATE
               )
               UPDATE targets t SET enabled = $2, updated_at = now()
               FROM prev WHERE t.id = prev.id AND t.org_id = $3
               RETURNING t.id, t.name, prev.enabled AS was"#
        };
        let mut tx = self.pool.begin().await.context("bulk set_enabled: begin")?;
        let rows: Vec<(Uuid, String, bool)> = sqlx::query_as(sql)
            .bind(ids)
            .bind(enabled)
            .bind(org.0)
            .fetch_all(&mut *tx)
            .await
            .context("bulk set_enabled")?;
        // Re-pausing an already-paused monitor changed nothing, so it leaves no
        // row: an audit trail of non-events is one nobody can read.
        let flipped: Vec<&(Uuid, String, bool)> =
            rows.iter().filter(|(_, _, was)| *was != enabled).collect();
        if !flipped.is_empty() {
            let ids: Vec<Uuid> = flipped.iter().map(|(id, _, _)| *id).collect();
            mark_incident_pauses(&mut tx, org, &ids, enabled).await?;
            crate::storage::orgs::record_audit_tx(
                &mut tx,
                org,
                actor,
                pause_action(enabled),
                named_targets_metadata(flipped.iter().map(|(id, name, _)| (id, name))),
            )
            .await?;
        }
        tx.commit().await.context("bulk set_enabled: commit")?;
        Ok(rows.into_iter().map(|(id, _, _)| id).collect())
    }

    async fn delete_bulk(
        &self,
        org: OrgId,
        ids: &[Uuid],
        actor: Option<UserId>,
    ) -> Result<Vec<Uuid>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut tx = self.pool.begin().await.context("bulk delete: begin")?;
        lock_account_for_delete(&mut tx, org).await?;
        let incidents_closed = close_incidents_of_deleted_targets(&mut tx, org, ids, actor).await?;
        lock_bindings_of(&mut tx, org, ids).await?;
        let rows: Vec<(Uuid, String)> = sqlx::query_as(
            r#"DELETE FROM targets WHERE id = ANY($1) AND org_id = $2 RETURNING id, name"#,
        )
        .bind(ids)
        .bind(org.0)
        .fetch_all(&mut *tx)
        .await
        .context("bulk delete")?;
        if !rows.is_empty() {
            let mut metadata = named_targets_metadata(rows.iter().map(|(id, name)| (id, name)));
            metadata["incidents_closed"] = serde_json::json!(incidents_closed);
            crate::storage::orgs::record_audit_tx(
                &mut tx,
                org,
                actor,
                "target.bulk_deleted",
                metadata,
            )
            .await?;
        }
        tx.commit().await.context("bulk delete: commit")?;
        Ok(rows.into_iter().map(|(id, _)| id).collect())
    }

    async fn add_tags(
        &self,
        org: OrgId,
        ids: &[Uuid],
        tags: &[String],
        actor: Option<UserId>,
    ) -> Result<TagAddOutcome> {
        if ids.is_empty() || tags.is_empty() {
            return Ok(TagAddOutcome::default());
        }
        // Both the merge and the cap read `t.tags` rather than a CTE snapshot:
        // under READ COMMITTED a concurrent add re-runs them against the row it
        // re-fetched, where a snapshot would write back a list missing whatever
        // the other statement just added.
        let mut tx = self.pool.begin().await.context("bulk add_tags: begin")?;
        let rows: Vec<(Uuid, Option<String>, bool)> = sqlx::query_as(
            r#"WITH candidates AS (
                 SELECT id FROM targets WHERE id = ANY($1) AND org_id = $3
               ),
               applied AS (
                 UPDATE targets t
                 SET tags = (
                       SELECT array_agg(DISTINCT x) FROM unnest(t.tags || $2) AS x
                     ),
                     updated_at = now()
                 WHERE t.id IN (SELECT id FROM candidates)
                   AND t.org_id = $3
                   AND cardinality((
                         SELECT array_agg(DISTINCT x) FROM unnest(t.tags || $2) AS x
                       )) <= $4
                 RETURNING t.id, t.name, NOT (old.tags @> $2) AS gained
               )
               SELECT c.id, a.name, COALESCE(a.gained, false)
               FROM candidates c LEFT JOIN applied a ON a.id = c.id"#,
        )
        .bind(ids)
        .bind(tags)
        .bind(org.0)
        .bind(MAX_TAGS_PER_TARGET as i32)
        .fetch_all(&mut *tx)
        .await
        .context("bulk add_tags")?;
        let gained: Vec<(Uuid, String)> = rows
            .iter()
            .filter(|(_, _, gained)| *gained)
            .filter_map(|(id, name, _)| Some((*id, name.clone()?)))
            .collect();
        record_bulk_update(&mut tx, org, actor, &["tags"], &gained).await?;
        tx.commit().await.context("bulk add_tags: commit")?;
        let (updated, over_cap) = rows
            .into_iter()
            .partition::<Vec<_>, _>(|(_, name, _)| name.is_some());
        Ok(TagAddOutcome {
            updated: updated.into_iter().map(|(id, _, _)| id).collect(),
            over_cap: over_cap.into_iter().map(|(id, _, _)| id).collect(),
        })
    }

    async fn remove_tags(
        &self,
        org: OrgId,
        ids: &[Uuid],
        tags: &[String],
        actor: Option<UserId>,
    ) -> Result<Vec<Uuid>> {
        if ids.is_empty() || tags.is_empty() {
            return Ok(Vec::new());
        }
        let mut tx = self.pool.begin().await.context("bulk remove_tags: begin")?;
        let rows: Vec<(Uuid, String, bool)> = sqlx::query_as(
            r#"UPDATE targets
               SET tags = COALESCE((
                 SELECT array_agg(t)
                 FROM unnest(tags) AS t
                 WHERE NOT (t = ANY($2))
               ), ARRAY[]::text[]),
               updated_at = now()
               WHERE id = ANY($1) AND org_id = $3
               RETURNING id, name, old.tags && $2 AS dropped"#,
        )
        .bind(ids)
        .bind(tags)
        .bind(org.0)
        .fetch_all(&mut *tx)
        .await
        .context("bulk remove_tags")?;
        let dropped: Vec<(Uuid, String)> = rows
            .iter()
            .filter(|(_, _, dropped)| *dropped)
            .map(|(id, name, _)| (*id, name.clone()))
            .collect();
        record_bulk_update(&mut tx, org, actor, &["tags"], &dropped).await?;
        tx.commit().await.context("bulk remove_tags: commit")?;
        Ok(rows.into_iter().map(|(id, _, _)| id).collect())
    }

    async fn set_group(
        &self,
        org: OrgId,
        ids: &[Uuid],
        group: Option<&str>,
        actor: Option<UserId>,
        caps: WriteCaps,
    ) -> Result<Vec<Uuid>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut tx = self.pool.begin().await.context("bulk set_group: begin")?;
        let account = accounts::account_for_org(&mut *tx, org).await?;
        advisory_xact_lock(&mut *tx, &account_lock_key(account))
            .await
            .context("bulk set_group: account lock")?;
        let group_id = resolve_group(
            &mut tx,
            org,
            group.map(GroupChoice::Name),
            WriteSource::Ui,
            actor,
            Some(caps.targets),
        )
        .await?;
        let left: Vec<Uuid> = sqlx::query_scalar(
            "SELECT DISTINCT group_id FROM targets \
             WHERE id = ANY($1) AND org_id = $2 AND group_id IS NOT NULL ORDER BY 1",
        )
        .bind(ids)
        .bind(org.0)
        .fetch_all(&mut *tx)
        .await
        .context("bulk set_group: groups left")?;
        for from in left.into_iter().filter(|g| Some(*g) != group_id) {
            crate::storage::group_incidents::lock_group(&mut tx, org, from).await?;
        }
        let rows: Vec<(Uuid, String, Option<Uuid>)> = sqlx::query_as(
            r#"WITH locked AS (
                   SELECT id, group_id FROM targets
                   WHERE id = ANY($1) AND org_id = $3 ORDER BY id FOR UPDATE
               )
               UPDATE targets t SET group_id = $2, updated_at = now()
               FROM locked WHERE t.id = locked.id AND t.org_id = $3
               RETURNING t.id, t.name, locked.group_id"#,
        )
        .bind(ids)
        .bind(group_id)
        .bind(org.0)
        .fetch_all(&mut *tx)
        .await
        .context("bulk set_group")?;
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let moved: Vec<(Uuid, &str, Option<Uuid>)> = rows
            .iter()
            .filter(|(_, _, from)| *from != group_id)
            .map(|(id, name, from)| (*id, name.as_str(), *from))
            .collect();
        if !moved.is_empty() {
            let name = group.and_then(crate::domain::normalize_group_name);
            crate::storage::orgs::record_audit_tx(
                &mut tx,
                org,
                actor,
                "target.group_changed",
                group_change_metadata(group_id.zip(name), moved.iter().copied()),
            )
            .await?;
            let moves: Vec<GroupMove> = moved
                .iter()
                .map(|(target, _, from)| GroupMove {
                    target: *target,
                    from: *from,
                    to: group_id,
                })
                .collect();
            follow_moves(&mut tx, org, &moves, caps.public_components, actor).await?;
        }
        tx.commit().await.context("bulk set_group: commit")?;
        Ok(rows.into_iter().map(|(id, _, _)| id).collect())
    }

    async fn set_interval(
        &self,
        org: OrgId,
        ids: &[Uuid],
        interval: std::time::Duration,
        skip_kinds: &[&str],
        actor: Option<UserId>,
    ) -> Result<IntervalOutcome> {
        if ids.is_empty() {
            return Ok(IntervalOutcome::default());
        }
        let mut tx = self
            .pool
            .begin()
            .await
            .context("bulk set_interval: begin")?;
        let rows: Vec<(Uuid, String, Option<String>, bool)> = sqlx::query_as(
            r#"WITH candidates AS (
                 SELECT id, kind FROM targets WHERE id = ANY($1) AND org_id = $3
               ),
               applied AS (
                 UPDATE targets t SET interval_secs = $2, updated_at = now()
                 FROM candidates c
                 WHERE t.id = c.id AND t.org_id = $3 AND NOT (c.kind = ANY($4))
                 RETURNING t.id, t.name, old.interval_secs <> $2 AS moved
               )
               SELECT c.id, c.kind, a.name, COALESCE(a.moved, false)
               FROM candidates c LEFT JOIN applied a ON a.id = c.id"#,
        )
        .bind(ids)
        .bind(interval.as_secs() as i32)
        .bind(org.0)
        .bind(skip_kinds)
        .fetch_all(&mut *tx)
        .await
        .context("bulk set_interval")?;
        let moved: Vec<(Uuid, String)> = rows
            .iter()
            .filter(|(_, _, _, moved)| *moved)
            .filter_map(|(id, _, name, _)| Some((*id, name.clone()?)))
            .collect();
        record_bulk_update(&mut tx, org, actor, &["interval"], &moved).await?;
        tx.commit().await.context("bulk set_interval: commit")?;
        let mut outcome = IntervalOutcome::default();
        for (id, kind, name, _) in rows {
            match name {
                Some(_) => outcome.updated.push(id),
                None => outcome.skipped.push((id, kind)),
            }
        }
        Ok(outcome)
    }

    async fn edit_channels(
        &self,
        org: OrgId,
        ids: &[Uuid],
        edit: ChannelEdit<'_>,
        actor: Option<UserId>,
    ) -> Result<Vec<Uuid>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let channels = edit.channels();
        let mut tx = self
            .pool
            .begin()
            .await
            .context("bulk edit_channels: begin")?;
        // LOCK ORDER: channels, then the monitors in id order, then their
        // bindings. Remove binds nothing, so it has no channel to lock.
        if !matches!(edit, ChannelEdit::Remove(_)) {
            lock_bound_channels(&mut tx, org, &channels, BULK_CHANNELS_FIELD).await?;
        }
        let locked: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT id, name FROM targets WHERE id = ANY($1) AND org_id = $2 ORDER BY id FOR UPDATE",
        )
        .bind(ids)
        .bind(org.0)
        .fetch_all(&mut *tx)
        .await
        .context("bulk edit_channels: lock")?;
        if locked.is_empty() {
            return Ok(Vec::new());
        }
        let locked_ids: Vec<Uuid> = locked.iter().map(|(id, _)| *id).collect();
        let touched: Vec<Uuid> = match edit {
            // After each monitor's last binding, in the order named.
            ChannelEdit::Add(_) => sqlx::query_scalar(
                "INSERT INTO target_channels (target_id, channel_id, org_id, position) \
                 SELECT t.id, u.c, $3, (SELECT COALESCE(max(x.position), -1) \
                                          FROM target_channels x WHERE x.target_id = t.id) \
                                       + u.n::int \
                   FROM unnest($1::uuid[]) AS t(id) \
                  CROSS JOIN unnest($2::uuid[]) WITH ORDINALITY AS u(c, n) \
                 ON CONFLICT (target_id, channel_id) DO NOTHING \
                 RETURNING target_id",
            )
            .bind(&locked_ids)
            .bind(&channels)
            .bind(org.0)
            .fetch_all(&mut *tx)
            .await
            .context("bulk edit_channels: add")?,
            ChannelEdit::Remove(_) => sqlx::query_scalar(
                "DELETE FROM target_channels WHERE (target_id, channel_id) IN ( \
                     SELECT target_id, channel_id FROM target_channels \
                      WHERE target_id = ANY($1) AND org_id = $3 AND channel_id = ANY($2) \
                      ORDER BY target_id, channel_id FOR UPDATE) \
                 RETURNING target_id",
            )
            .bind(&locked_ids)
            .bind(&channels)
            .bind(org.0)
            .fetch_all(&mut *tx)
            .await
            .context("bulk edit_channels: remove")?,
            ChannelEdit::Replace(_) => {
                let mut dropped: Vec<Uuid> = sqlx::query_scalar(
                    "DELETE FROM target_channels WHERE (target_id, channel_id) IN ( \
                         SELECT target_id, channel_id FROM target_channels \
                          WHERE target_id = ANY($1) AND org_id = $3 AND channel_id <> ALL($2) \
                          ORDER BY target_id, channel_id FOR UPDATE) \
                     RETURNING target_id",
                )
                .bind(&locked_ids)
                .bind(&channels)
                .bind(org.0)
                .fetch_all(&mut *tx)
                .await
                .context("bulk edit_channels: replace, drop")?;
                let set: Vec<Uuid> = sqlx::query_scalar(
                    "INSERT INTO target_channels (target_id, channel_id, org_id, position) \
                     SELECT t.id, u.c, $3, (u.n - 1)::int \
                       FROM unnest($1::uuid[]) AS t(id) \
                      CROSS JOIN unnest($2::uuid[]) WITH ORDINALITY AS u(c, n) \
                     ON CONFLICT (target_id, channel_id) DO UPDATE SET position = EXCLUDED.position \
                     WHERE target_channels.position <> EXCLUDED.position \
                     RETURNING target_id",
                )
                .bind(&locked_ids)
                .bind(&channels)
                .bind(org.0)
                .fetch_all(&mut *tx)
                .await
                .context("bulk edit_channels: replace, set")?;
                dropped.extend(set);
                dropped
            }
        };
        sqlx::query("UPDATE targets SET updated_at = now() WHERE id = ANY($1) AND org_id = $2")
            .bind(&locked_ids)
            .bind(org.0)
            .execute(&mut *tx)
            .await
            .context("bulk edit_channels: touch")?;
        let touched: std::collections::HashSet<Uuid> = touched.into_iter().collect();
        let rebound: Vec<(Uuid, String)> = locked
            .into_iter()
            .filter(|(id, _)| touched.contains(id))
            .collect();
        record_bulk_update(&mut tx, org, actor, &["alerts"], &rebound).await?;
        tx.commit().await.context("bulk edit_channels: commit")?;
        Ok(locked_ids)
    }

    async fn ping(&self) -> Result<()> {
        sqlx::query("SELECT 1")
            .execute(&self.pool)
            .await
            .context("postgres ping")?;
        Ok(())
    }

    async fn regions_for_org(&self, org: OrgId) -> Result<Vec<String>> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT DISTINCT tr.region \
             FROM target_regions tr JOIN targets t ON t.id = tr.target_id \
             WHERE t.org_id = $1 \
             ORDER BY tr.region",
        )
        .bind(org.0)
        .fetch_all(&self.pool)
        .await
        .context("postgres regions_for_org")?;
        Ok(rows.into_iter().map(|(r,)| r).collect())
    }

    async fn available_regions(&self) -> Result<Vec<String>> {
        let rows: Vec<(String,)> =
            sqlx::query_as("SELECT id FROM regions WHERE enabled ORDER BY id")
                .fetch_all(&self.pool)
                .await
                .context("postgres available_regions")?;
        Ok(rows.into_iter().map(|(r,)| r).collect())
    }

    async fn flow_capable_regions(&self) -> Result<Vec<String>> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT DISTINCT a.region FROM agents a \
             JOIN regions r ON r.id = a.region \
             WHERE a.enabled AND a.flow_capable AND r.enabled ORDER BY a.region",
        )
        .fetch_all(&self.pool)
        .await
        .context("postgres flow_capable_regions")?;
        Ok(rows.into_iter().map(|(r,)| r).collect())
    }

    async fn default_selected_regions(&self) -> Result<Vec<String>> {
        let rows: Vec<(String,)> =
            sqlx::query_as("SELECT id FROM regions WHERE enabled AND default_selected ORDER BY id")
                .fetch_all(&self.pool)
                .await
                .context("postgres default_selected_regions")?;
        Ok(rows.into_iter().map(|(r,)| r).collect())
    }

    async fn available_regions_detailed(&self) -> Result<Vec<RegionOption>> {
        let rows: Vec<(
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<f64>,
            Option<f64>,
        )> = sqlx::query_as(
            "SELECT id, name, city, country_code, continent, latitude, longitude FROM regions \
             WHERE enabled ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await
        .context("postgres available_regions_detailed")?;
        Ok(rows
            .into_iter()
            .map(
                |(id, name, city, country_code, continent, latitude, longitude)| RegionOption {
                    id,
                    name,
                    city: city.unwrap_or_default(),
                    country_code,
                    continent,
                    latitude,
                    longitude,
                },
            )
            .collect())
    }

    async fn regions_for_target(&self, org: OrgId, target_id: Uuid) -> Result<Option<Vec<String>>> {
        let owns: (bool,) =
            sqlx::query_as("SELECT EXISTS(SELECT 1 FROM targets WHERE id = $1 AND org_id = $2)")
                .bind(target_id)
                .bind(org.0)
                .fetch_one(&self.pool)
                .await
                .context("postgres regions_for_target ownership")?;
        if !owns.0 {
            return Ok(None);
        }
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT region FROM target_regions WHERE target_id = $1 ORDER BY region",
        )
        .bind(target_id)
        .fetch_all(&self.pool)
        .await
        .context("postgres regions_for_target")?;
        Ok(Some(rows.into_iter().map(|(r,)| r).collect()))
    }

    async fn set_target_regions(
        &self,
        org: OrgId,
        target_id: Uuid,
        regions: &[String],
        actor: Option<UserId>,
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await.context("set regions: begin")?;
        let name: Option<String> = sqlx::query_scalar(
            "UPDATE targets SET updated_at = now() WHERE id = $1 AND org_id = $2 RETURNING name",
        )
        .bind(target_id)
        .bind(org.0)
        .fetch_optional(&mut *tx)
        .await
        .context("set regions: touch")?;
        let Some(name) = name else {
            tx.rollback().await.ok();
            return Ok(false);
        };
        let mut was: Vec<String> =
            sqlx::query_scalar("DELETE FROM target_regions WHERE target_id = $1 RETURNING region")
                .bind(target_id)
                .fetch_all(&mut *tx)
                .await
                .context("set regions: clear")?;
        sqlx::query(
            "INSERT INTO target_regions (target_id, region) \
             SELECT $1, unnest($2::text[])",
        )
        .bind(target_id)
        .bind(regions)
        .execute(&mut *tx)
        .await
        .context("set regions: insert")?;
        let mut now = regions.to_vec();
        was.sort_unstable();
        now.sort_unstable();
        if was != now {
            crate::storage::orgs::record_audit_tx(
                &mut tx,
                org,
                actor,
                "target.updated",
                updated_metadata(target_id, &name, &["regions"]),
            )
            .await?;
        }
        tx.commit().await.context("set regions: commit")?;
        Ok(true)
    }
}
