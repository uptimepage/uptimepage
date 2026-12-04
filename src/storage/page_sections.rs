//! A monitor group shown on a status page as a live section. Its members are
//! the page's rows whose monitor is in the group, so a section has no rows of
//! its own: joining the group adds the monitor's row to every page with a
//! section for it, leaving deletes those rows, and every change runs inside
//! the transaction of the write that caused it.
//!
//! LOCK ORDER: the account advisory lock (held by every caller here), groups,
//! monitors, page rows. Under the account lock no two of these writers hold
//! one group while waiting on another.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::PgPool;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::domain::{MemberDisplay, OrgId, UserId};
use crate::error::{AppError, Result, codes};
use crate::storage::accounts::{self, live_orgs};
use crate::storage::db;
use crate::storage::group_incidents::lock_group;
use crate::storage::locks::{account_lock_key, advisory_xact_lock};
use crate::storage::orgs::record_audit_tx;
use crate::storage::page_sql::{PAGE_SERVED, page_has_email_subscriber};

type Tx<'a> = sqlx::Transaction<'a, sqlx::Postgres>;

pub const MAX_HEADING_LEN: usize = 50;

/// A group's section on one page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct PageSection {
    pub id: Uuid,
    pub group_id: Uuid,
    /// The group's name, the heading unless `heading` is set. Untrusted data.
    pub group_name: String,
    #[schema(nullable = true, max_length = 50)]
    pub heading: Option<String>,
    /// How the page shows the members: `shown` as a row each, `collapsed` as
    /// one card a reader can open, `hidden` as the card alone.
    pub member_display: MemberDisplay,
    /// The members on the page, in page order.
    pub members: Vec<Uuid>,
    /// Members the plan's public component limit keeps off the page.
    pub left_off: u32,
    pub created_at: DateTime<Utc>,
}

/// One monitor's group change in a write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GroupMove {
    pub target: Uuid,
    pub from: Option<Uuid>,
    pub to: Option<Uuid>,
}

/// The pages a membership change touched, for the cache clear after commit.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PageRowChange {
    pub pages: BTreeSet<Uuid>,
    /// Rows the public component limit left off.
    pub left_off: usize,
}

/// A monitor's row on a page, to take off it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LeavingRow {
    pub page: Uuid,
    pub target: Uuid,
    /// The group whose section showed it, for a monitor already out of that
    /// group. `None` reads the group it is in.
    pub left: Option<Uuid>,
}

impl From<(Uuid, Uuid)> for LeavingRow {
    fn from((page, target): (Uuid, Uuid)) -> Self {
        Self {
            page,
            target,
            left: None,
        }
    }
}

/// The rows the monitors in `moves` gain and lose on pages with a section for
/// the group they join or leave.
pub(crate) async fn follow_moves(
    tx: &mut Tx<'_>,
    org: OrgId,
    moves: &[GroupMove],
    max_public_components: i64,
    actor: Option<UserId>,
) -> Result<PageRowChange> {
    let moved: Vec<&GroupMove> = moves.iter().filter(|m| m.from != m.to).collect();
    if moved.is_empty() {
        return Ok(PageRowChange::default());
    }
    let targets: Vec<Uuid> = moved.iter().map(|m| m.target).collect();
    let from: Vec<Option<Uuid>> = moved.iter().map(|m| m.from).collect();
    let to: Vec<Option<Uuid>> = moved.iter().map(|m| m.to).collect();
    let pairs = |column: &'static str| {
        format!(
            "SELECT s.status_page_id, m.target, s.group_id FROM status_page_sections s \
             JOIN unnest($2::uuid[], $3::uuid[], $4::uuid[]) AS m(target, from_g, to_g) \
               ON s.group_id = m.{column} \
             WHERE s.org_id = $1 ORDER BY s.status_page_id, m.target"
        )
    };
    let leaving: Vec<(Uuid, Uuid, Uuid)> = sqlx::query_as(&pairs("from_g"))
        .bind(org.0)
        .bind(&targets)
        .bind(&from)
        .bind(&to)
        .fetch_all(&mut **tx)
        .await
        .map_err(db("sections left"))?;
    let joining: Vec<(Uuid, Uuid, Uuid)> = sqlx::query_as(&pairs("to_g"))
        .bind(org.0)
        .bind(&targets)
        .bind(&from)
        .bind(&to)
        .fetch_all(&mut **tx)
        .await
        .map_err(db("sections joined"))?;
    let leaving: Vec<LeavingRow> = leaving
        .into_iter()
        .map(|(page, target, group)| LeavingRow {
            page,
            target,
            left: Some(group),
        })
        .collect();
    let joining: Vec<(Uuid, Uuid)> = joining.into_iter().map(|(p, t, _)| (p, t)).collect();
    let mut change = remove_rows(tx, org, &leaving, actor).await?;
    let added = add_rows(tx, org, &joining, max_public_components, actor).await?;
    change.pages.extend(added.pages);
    change.left_off = added.left_off;
    Ok(change)
}

/// Adds the `(page, monitor)` rows not there yet, in order, until the
/// account's distinct published monitors would pass `cap`; the rest are left
/// off. A monitor already published anywhere in the account costs nothing.
pub(crate) async fn add_rows(
    tx: &mut Tx<'_>,
    org: OrgId,
    pairs: &[(Uuid, Uuid)],
    cap: i64,
    actor: Option<UserId>,
) -> Result<PageRowChange> {
    if pairs.is_empty() {
        return Ok(PageRowChange::default());
    }
    // Held so a page deleted meanwhile drops out here instead of failing the
    // monitor's write on its foreign key.
    let wanted: Vec<Uuid> = pairs.iter().map(|p| p.0).collect();
    let live: HashSet<Uuid> = sqlx::query_scalar(
        "SELECT id FROM status_pages WHERE org_id = $1 AND id = ANY($2) ORDER BY id FOR KEY SHARE",
    )
    .bind(org.0)
    .bind(&wanted)
    .fetch_all(&mut **tx)
    .await
    .map_err(db("lock pages"))?
    .into_iter()
    .collect();
    let pairs: Vec<(Uuid, Uuid)> = pairs
        .iter()
        .copied()
        .filter(|p| live.contains(&p.0))
        .collect();
    let pairs = pairs.as_slice();
    let account = accounts::account_for_org(&mut **tx, org).await?;
    let pages: Vec<Uuid> = pairs.iter().map(|p| p.0).collect();
    let targets: Vec<Uuid> = pairs.iter().map(|p| p.1).collect();
    let pool_orgs = live_orgs("$2");
    let used: i64 = sqlx::query_scalar(&format!(
        "SELECT count(DISTINCT target_id) FROM status_page_components \
         WHERE org_id IN ({})",
        live_orgs("$1")
    ))
    .bind(account.0)
    .fetch_one(&mut **tx)
    .await
    .map_err(db("count published"))?;
    let published: Vec<Uuid> = sqlx::query_scalar(&format!(
        "SELECT DISTINCT target_id FROM status_page_components \
         WHERE org_id IN ({pool_orgs}) AND target_id = ANY($1)"
    ))
    .bind(&targets)
    .bind(account.0)
    .fetch_all(&mut **tx)
    .await
    .map_err(db("published members"))?;
    let present: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT spc.status_page_id, spc.target_id FROM status_page_components spc \
         JOIN unnest($2::uuid[], $3::uuid[]) AS r(page, target) \
           ON spc.status_page_id = r.page AND spc.target_id = r.target \
         WHERE spc.org_id = $1",
    )
    .bind(org.0)
    .bind(&pages)
    .bind(&targets)
    .fetch_all(&mut **tx)
    .await
    .map_err(db("rows present"))?;

    let present: HashSet<(Uuid, Uuid)> = present.into_iter().collect();
    let mut counted: HashSet<Uuid> = published.into_iter().collect();
    let mut used = used;
    let mut change = PageRowChange::default();
    let mut by_page: BTreeMap<Uuid, Vec<Uuid>> = BTreeMap::new();
    for &(page, target) in pairs {
        if present.contains(&(page, target)) {
            continue;
        }
        if !counted.contains(&target) {
            if used + 1 > cap {
                change.left_off += 1;
                continue;
            }
            used += 1;
            counted.insert(target);
        }
        by_page.entry(page).or_default().push(target);
    }
    if by_page.is_empty() {
        return Ok(change);
    }
    let (mut ins_pages, mut ins_targets, mut ins_nth) = (Vec::new(), Vec::new(), Vec::new());
    for (page, members) in &by_page {
        for (n, target) in (1_i32..).zip(members) {
            ins_pages.push(*page);
            ins_targets.push(*target);
            ins_nth.push(n);
        }
    }
    // A joining member goes last: a section's rows render together at its
    // first member's place, whatever their own order numbers.
    sqlx::query(
        "INSERT INTO status_page_components (org_id, status_page_id, target_id, sort_order) \
         SELECT $1, r.page, r.target, \
                COALESCE((SELECT max(c.sort_order) FROM status_page_components c \
                          WHERE c.status_page_id = r.page AND c.org_id = $1), -1) + r.nth \
         FROM unnest($2::uuid[], $3::uuid[], $4::int4[]) AS r(page, target, nth) \
         ON CONFLICT (status_page_id, target_id) DO NOTHING",
    )
    .bind(org.0)
    .bind(&ins_pages)
    .bind(&ins_targets)
    .bind(&ins_nth)
    .execute(&mut **tx)
    .await
    .map_err(db("add section rows"))?;
    for (page, members) in by_page {
        record_audit_tx(
            tx,
            org,
            actor,
            "status_page.component_added",
            serde_json::json!({ "page_id": page, "target_ids": members, "via": "group" }),
        )
        .await?;
        change.pages.insert(page);
    }
    Ok(change)
}

/// Deletes the `(page, monitor)` rows, keeping what the pages already showed
/// for them in their history as a hand removal does, and revokes each row's
/// detail link in the same transaction.
pub(crate) async fn remove_rows(
    tx: &mut Tx<'_>,
    org: OrgId,
    rows: &[LeavingRow],
    actor: Option<UserId>,
) -> Result<PageRowChange> {
    let removed = delete_rows(tx, org, rows, actor).await?;
    let mut by_page: BTreeMap<Uuid, Vec<Uuid>> = BTreeMap::new();
    for (page, target) in removed {
        by_page.entry(page).or_default().push(target);
    }
    let mut change = PageRowChange::default();
    for (page, members) in by_page {
        record_audit_tx(
            tx,
            org,
            actor,
            "status_page.component_removed",
            serde_json::json!({ "page_id": page, "target_ids": members, "via": "group" }),
        )
        .await?;
        change.pages.insert(page);
    }
    Ok(change)
}

/// The shared delete behind [`remove_rows`] and a hand removal: rows gone,
/// history kept, detail links revoked. Returns the rows it removed.
pub(crate) async fn delete_rows(
    tx: &mut Tx<'_>,
    org: OrgId,
    leaving: &[LeavingRow],
    actor: Option<UserId>,
) -> Result<Vec<(Uuid, Uuid)>> {
    if leaving.is_empty() {
        return Ok(Vec::new());
    }
    let pages: Vec<Uuid> = leaving.iter().map(|r| r.page).collect();
    let targets: Vec<Uuid> = leaving.iter().map(|r| r.target).collect();
    let left: Vec<Option<Uuid>> = leaving.iter().map(|r| r.left).collect();
    let rows: Vec<(Uuid, Uuid, Option<Uuid>)> = sqlx::query_as(&format!(
        r#"WITH removed AS (
               DELETE FROM status_page_components spc
               USING unnest($1::uuid[], $2::uuid[], $4::uuid[]) AS r(page, target, left_group)
               WHERE spc.status_page_id = r.page AND spc.target_id = r.target
                 AND spc.org_id = $3
               RETURNING spc.status_page_id, spc.target_id, spc.public_name, spc.share_id,
                         r.left_group
           ), leaving AS (
               SELECT r.status_page_id, r.target_id, {public_name} AS name
               FROM removed r
               JOIN targets t ON t.id = r.target_id AND t.org_id = $3
           ), windows AS (
               {keep_windows}
           ), incidents AS (
               INSERT INTO incident_status_pages
                   (org_id, incident_id, status_page_id, component_name)
               SELECT $3, i.id, l.status_page_id, l.name
               FROM leaving l
               JOIN incidents i ON i.target_id = l.target_id AND i.org_id = $3
               WHERE {ever_public}
                 AND i.started_at >= now() - make_interval(days => {kept_days})
               ON CONFLICT (incident_id, status_page_id) DO UPDATE
               SET component_name = COALESCE(incident_status_pages.component_name,
                                             EXCLUDED.component_name)
           ), revoked AS (
               UPDATE monitor_shares ms SET revoked_at = now()
               FROM removed r
               WHERE ms.id = r.share_id AND ms.org_id = $3 AND ms.revoked_at IS NULL
               RETURNING ms.id
           )
           SELECT r.status_page_id, r.target_id, rv.id
           FROM removed r LEFT JOIN revoked rv ON rv.id = r.share_id"#,
        keep_windows = crate::storage::maintenance::keep_started_windows_sql("leaving", "$3", None),
        ever_public = crate::storage::incidents::ever_public_sql("i", "$3"),
        kept_days = crate::storage::maintenance::PAGE_HISTORY_DAYS,
        public_name = crate::storage::status_pages::public_name_under_sql(
            "r",
            "t",
            "COALESCE(r.left_group, t.group_id)"
        ),
    ))
    .bind(&pages)
    .bind(&targets)
    .bind(org.0)
    .bind(&left)
    .fetch_all(&mut **tx)
    .await
    .map_err(db("remove page rows"))?;
    for (_, target, share) in &rows {
        if let Some(share) = share {
            record_audit_tx(
                tx,
                org,
                actor,
                "monitor_share.revoked",
                serde_json::json!({ "share_id": share, "target_id": target }),
            )
            .await?;
        }
    }
    Ok(rows.into_iter().map(|(p, t, _)| (p, t)).collect())
}

/// The page rows of every section the group has, for a group delete.
pub(crate) async fn group_rows(
    tx: &mut Tx<'_>,
    org: OrgId,
    group: Uuid,
) -> Result<Vec<(Uuid, Uuid)>> {
    sqlx::query_as(
        "SELECT spc.status_page_id, spc.target_id FROM status_page_sections s \
         JOIN targets t ON t.group_id = s.group_id AND t.org_id = s.org_id \
         JOIN status_page_components spc \
           ON spc.status_page_id = s.status_page_id AND spc.target_id = t.id \
         WHERE s.org_id = $1 AND s.group_id = $2 ORDER BY 1, 2",
    )
    .bind(org.0)
    .bind(group)
    .fetch_all(&mut **tx)
    .await
    .map_err(db("group page rows"))
}

#[derive(sqlx::FromRow)]
struct SectionRow {
    id: Uuid,
    group_id: Uuid,
    group_name: String,
    heading: Option<String>,
    member_display: String,
    members: Vec<Uuid>,
    group_size: i64,
    created_at: DateTime<Utc>,
}

impl SectionRow {
    /// A display this build cannot read is an error, never `shown`: read as
    /// that, a section that hides its members would be told to show them.
    fn decode(self) -> Result<PageSection> {
        let member_display = MemberDisplay::from_db_str(&self.member_display).ok_or_else(|| {
            AppError::Other(anyhow::anyhow!(
                "unknown member display {:?}",
                self.member_display
            ))
        })?;
        let r = self;
        let on_page = r.members.len() as i64;
        Ok(PageSection {
            id: r.id,
            group_id: r.group_id,
            group_name: r.group_name,
            heading: r.heading,
            member_display,
            left_off: u32::try_from((r.group_size - on_page).max(0)).unwrap_or(u32::MAX),
            members: r.members,
            created_at: r.created_at,
        })
    }
}

/// Every section on `page`, oldest first.
pub async fn list(pool: &PgPool, org: OrgId, page: Uuid) -> Result<Vec<PageSection>> {
    let rows: Vec<SectionRow> = sqlx::query_as(
        "SELECT s.id, s.group_id, g.name AS group_name, s.heading, s.member_display, \
                s.created_at, \
                COALESCE(array_agg(spc.target_id ORDER BY spc.sort_order, t.name) \
                         FILTER (WHERE spc.target_id IS NOT NULL), '{}') AS members, \
                count(t.id) AS group_size \
         FROM status_page_sections s \
         JOIN monitor_groups g ON g.id = s.group_id AND g.org_id = s.org_id \
         LEFT JOIN targets t ON t.group_id = s.group_id AND t.org_id = s.org_id \
         LEFT JOIN status_page_components spc \
           ON spc.status_page_id = s.status_page_id AND spc.target_id = t.id \
         WHERE s.org_id = $1 AND s.status_page_id = $2 \
         GROUP BY s.id, g.name ORDER BY s.created_at, s.id",
    )
    .bind(org.0)
    .bind(page)
    .fetch_all(pool)
    .await
    .map_err(db("list sections"))?;
    rows.into_iter().map(SectionRow::decode).collect()
}

/// A page that names `target` only by the heading of the section it is
/// hidden in.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct HiddenUnder {
    pub page: String,
    pub heading: String,
}

/// Every live page, enabled and still covered by the plan, where `target` is
/// a member of a section that hides its members.
pub async fn hidden_under(pool: &PgPool, org: OrgId, target: Uuid) -> Result<Vec<HiddenUnder>> {
    sqlx::query_as(
        "SELECT sp.name AS page, COALESCE(s.heading, g.name) AS heading \
         FROM status_page_sections s \
         JOIN monitor_groups g ON g.id = s.group_id AND g.org_id = s.org_id \
         JOIN targets t ON t.group_id = s.group_id AND t.org_id = s.org_id \
         JOIN status_page_components c \
           ON c.status_page_id = s.status_page_id AND c.target_id = t.id \
         JOIN status_pages sp ON sp.id = s.status_page_id AND sp.org_id = s.org_id \
         WHERE s.org_id = $1 AND t.id = $2 AND s.member_display = $3 \
           AND sp.enabled AND sp.plan_hold_at IS NULL \
         ORDER BY sp.name, sp.id",
    )
    .bind(org.0)
    .bind(target)
    .bind(MemberDisplay::Hidden.as_db_str())
    .fetch_all(pool)
    .await
    .map_err(db("pages hiding a member"))
}

pub fn section_not_found() -> AppError {
    AppError::not_found(codes::SECTION_NOT_FOUND, "section not found")
}

/// Adds `group` to `page` as a section: every member gets a row, a member
/// already there by hand moves into it with its settings, and members past
/// `cap` are left off.
pub async fn add(
    pool: &PgPool,
    org: OrgId,
    page: Uuid,
    new: NewSection,
    cap: i64,
    actor: Option<UserId>,
) -> Result<(Uuid, PageRowChange)> {
    let NewSection {
        group,
        heading,
        member_display,
    } = new;
    let mut tx = pool.begin().await.map_err(db("add section: begin"))?;
    let account = accounts::account_for_org(&mut *tx, org).await?;
    advisory_xact_lock(&mut *tx, &account_lock_key(account))
        .await
        .map_err(db("add section: account lock"))?;
    let page_ok: Option<i32> =
        sqlx::query_scalar("SELECT 1 FROM status_pages WHERE id = $1 AND org_id = $2")
            .bind(page)
            .bind(org.0)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db("add section: page"))?;
    if page_ok.is_none() {
        return Err(AppError::not_found(
            codes::STATUS_PAGE_NOT_FOUND,
            "status page not found",
        ));
    }
    if !lock_group(&mut tx, org, group).await? {
        return Err(AppError::not_found(
            codes::GROUP_NOT_FOUND,
            "group not found",
        ));
    }
    let id: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO status_page_sections \
             (org_id, status_page_id, group_id, heading, created_by, updated_by, \
              member_display) \
         VALUES ($1, $2, $3, $4, $5, $5, $6) \
         ON CONFLICT (status_page_id, group_id) DO NOTHING RETURNING id",
    )
    .bind(org.0)
    .bind(page)
    .bind(group)
    .bind(&heading)
    .bind(actor.map(|u| u.0))
    .bind(member_display.as_db_str())
    .fetch_optional(&mut *tx)
    .await
    .map_err(db("add section"))?;
    let Some(id) = id else {
        return Err(AppError::conflict(
            codes::SECTION_EXISTS,
            "this group already has a section on the page",
        ));
    };
    let members: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM targets WHERE org_id = $1 AND group_id = $2 ORDER BY name, id",
    )
    .bind(org.0)
    .bind(group)
    .fetch_all(&mut *tx)
    .await
    .map_err(db("add section: members"))?;
    let pairs: Vec<(Uuid, Uuid)> = members.iter().map(|m| (page, *m)).collect();
    let mut change = add_rows(&mut tx, org, &pairs, cap, actor).await?;
    change.pages.insert(page);
    record_audit_tx(
        &mut tx,
        org,
        actor,
        "status_page.section_added",
        serde_json::json!({
            "page_id": page,
            "section_id": id,
            "group_id": group,
            "heading": heading,
            "member_display": member_display.as_db_str(),
            "left_off": change.left_off,
        }),
    )
    .await?;
    tx.commit().await.map_err(db("add section: commit"))?;
    Ok((id, change))
}

/// A group about to be shown on a page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewSection {
    pub group: Uuid,
    /// `None` shows the group's name.
    pub heading: Option<String>,
    pub member_display: MemberDisplay,
}

/// What an edit of a section changes; `None` leaves a field as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SectionEdit {
    /// `Some(None)` goes back to the group's name.
    pub heading: Option<Option<String>>,
    pub member_display: Option<MemberDisplay>,
}

/// Writes what `edit` changes and records it. An edit that names nothing, or
/// only what the section already has, writes nothing.
pub async fn update(
    pool: &PgPool,
    org: OrgId,
    page: Uuid,
    section: Uuid,
    edit: SectionEdit,
    actor: Option<UserId>,
) -> Result<()> {
    let mut tx = pool.begin().await.map_err(db("update section: begin"))?;
    let stored: Option<(Option<String>, String)> = sqlx::query_as(
        "SELECT heading, member_display FROM status_page_sections \
         WHERE id = $1 AND status_page_id = $2 AND org_id = $3 FOR UPDATE",
    )
    .bind(section)
    .bind(page)
    .bind(org.0)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db("update section: read"))?;
    let Some((heading, display)) = stored else {
        return Err(section_not_found());
    };
    let heading = edit.heading.filter(|to| *to != heading);
    let display = edit.member_display.filter(|to| to.as_db_str() != display);
    if heading.is_none() && display.is_none() {
        return Ok(());
    }
    sqlx::query(
        "UPDATE status_page_sections SET \
             heading = CASE WHEN $4 THEN $5 ELSE heading END, \
             member_display = COALESCE($6, member_display), \
             updated_by = $7, updated_at = now() \
         WHERE id = $1 AND status_page_id = $2 AND org_id = $3",
    )
    .bind(section)
    .bind(page)
    .bind(org.0)
    .bind(heading.is_some())
    .bind(heading.as_ref().and_then(|h| h.as_deref()))
    .bind(display.map(MemberDisplay::as_db_str))
    .bind(actor.map(|u| u.0))
    .execute(&mut *tx)
    .await
    .map_err(db("update section"))?;
    let mut meta = serde_json::json!({ "page_id": page, "section_id": section });
    if let Some(heading) = &heading {
        meta["heading"] = serde_json::json!(heading);
    }
    if let Some(display) = display {
        meta["member_display"] = serde_json::json!(display.as_db_str());
    }
    record_audit_tx(&mut tx, org, actor, "status_page.section_updated", meta).await?;
    tx.commit().await.map_err(db("update section: commit"))
}

/// Removes the section and its members' rows.
pub async fn remove(
    pool: &PgPool,
    org: OrgId,
    page: Uuid,
    section: Uuid,
    actor: Option<UserId>,
) -> Result<PageRowChange> {
    let mut tx = pool.begin().await.map_err(db("remove section: begin"))?;
    let account = accounts::account_for_org(&mut *tx, org).await?;
    advisory_xact_lock(&mut *tx, &account_lock_key(account))
        .await
        .map_err(db("remove section: account lock"))?;
    let group: Option<Uuid> = sqlx::query_scalar(
        "SELECT group_id FROM status_page_sections \
         WHERE id = $1 AND status_page_id = $2 AND org_id = $3",
    )
    .bind(section)
    .bind(page)
    .bind(org.0)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db("remove section: read"))?;
    let Some(group) = group else {
        return Err(section_not_found());
    };
    lock_group(&mut tx, org, group).await?;
    let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT spc.status_page_id, spc.target_id FROM status_page_components spc \
         JOIN targets t ON t.id = spc.target_id AND t.org_id = spc.org_id \
         WHERE spc.org_id = $1 AND spc.status_page_id = $2 AND t.group_id = $3",
    )
    .bind(org.0)
    .bind(page)
    .bind(group)
    .fetch_all(&mut *tx)
    .await
    .map_err(db("remove section: rows"))?;
    let rows: Vec<LeavingRow> = rows.into_iter().map(Into::into).collect();
    let mut change = remove_rows(&mut tx, org, &rows, actor).await?;
    change.pages.insert(page);
    sqlx::query("DELETE FROM status_page_sections WHERE id = $1 AND org_id = $2")
        .bind(section)
        .bind(org.0)
        .execute(&mut *tx)
        .await
        .map_err(db("remove section"))?;
    record_audit_tx(
        &mut tx,
        org,
        actor,
        "status_page.section_removed",
        serde_json::json!({
            "page_id": page,
            "section_id": section,
            "group_id": group,
            "removed": rows.len(),
        }),
    )
    .await?;
    tx.commit().await.map_err(db("remove section: commit"))?;
    Ok(change)
}

/// Whether a served page that shows `group` has a confirmed email subscriber:
/// the only readers a section's outage and recovery are mailed to.
pub async fn mails_subscribers(pool: &PgPool, org: OrgId, group: Uuid) -> Result<bool> {
    sqlx::query_scalar(&format!(
        "SELECT EXISTS (SELECT 1 FROM status_page_sections s \
         JOIN status_pages sp ON sp.id = s.status_page_id AND sp.org_id = s.org_id \
         JOIN organizations sp_org ON sp_org.id = sp.org_id \
         WHERE s.org_id = $1 AND s.group_id = $2 AND {PAGE_SERVED} AND {mailed})",
        mailed = page_has_email_subscriber(),
    ))
    .bind(org.0)
    .bind(group)
    .fetch_one(pool)
    .await
    .map_err(db("pages mailing a group"))
}

/// How many pages show each group, by group name, for the monitor form's
/// warning that joining a group publishes the monitor.
pub async fn pages_per_group(
    pool: &PgPool,
    org: OrgId,
) -> Result<std::collections::HashMap<String, i64>> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT g.name, count(*) FROM status_page_sections s \
         JOIN monitor_groups g ON g.id = s.group_id AND g.org_id = s.org_id \
         WHERE s.org_id = $1 GROUP BY g.name",
    )
    .bind(org.0)
    .fetch_all(pool)
    .await
    .map_err(db("pages per group"))?;
    Ok(rows.into_iter().collect())
}
