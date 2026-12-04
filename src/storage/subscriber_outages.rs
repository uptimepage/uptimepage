//! Page outages for the subscriber planner: the open ones with what each
//! member's incident now says, the incidents no outage holds yet, and writing
//! back what the rules changed. Cross-org by design: one planner serves every
//! page.

use anyhow::Context;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::error::Result;
use crate::storage::monitor_groups::default_rule_sql;
use crate::storage::page_sql::{PAGE_PLAN_JOIN, PAGE_SERVED, PageRow, page_row_columns};
use crate::storage::subscriber_notices::EMAIL;
use crate::storage::subscribers::FANOUT_LOOKBACK_HOURS;

/// Whether the monitor `target` is, on the page `page`, in a section whose
/// group, aliased `rg`, meets `group_is`. `target`, `org` and `page` are id
/// expressions of the query around it.
fn in_section_sql(target: &str, org: &str, page: &str, group_is: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM targets rt
                 JOIN status_page_sections rs ON rs.group_id = rt.group_id AND rs.org_id = rt.org_id
                 JOIN monitor_groups rg ON rg.id = rs.group_id AND rg.org_id = rs.org_id
                 WHERE rt.id = {target} AND rt.org_id = {org} AND rs.status_page_id = {page}
                   AND {group_is})"
    )
}

/// One member of an open outage, with its outage and what its incident says.
#[derive(Debug, sqlx::FromRow)]
pub struct MemberRow {
    #[sqlx(flatten)]
    pub page: PageRow,
    pub outage_id: Uuid,
    pub opened_at: DateTime<Utc>,
    pub outage_started_at: DateTime<Utc>,
    pub recovered_at: Option<DateTime<Utc>>,
    pub started_told: bool,
    pub incident_id: Uuid,
    pub target_id: Uuid,
    pub component_name: String,
    /// The member's own end, kept as the page saw it.
    pub ended_at: Option<DateTime<Utc>>,
    pub closed_at: Option<DateTime<Utc>>,
    pub started_at: DateTime<Utc>,
    pub incident_ended_at: Option<DateTime<Utc>>,
    pub resolved_at: Option<DateTime<Utc>>,
    pub public_title: Option<String>,
    pub status_at_start: String,
    /// Public now, not just published once.
    pub public: bool,
    /// Still a component of a served page, not held.
    pub shows: bool,
    /// In a section that goes by a rule other than the default there.
    pub ruled: bool,
}

pub async fn open_members(conn: &mut sqlx::PgConnection) -> Result<Vec<MemberRow>> {
    let sql = format!(
        "SELECT {page},
                o.id AS outage_id, o.opened_at, o.started_at AS outage_started_at,
                o.recovered_at, o.started_told,
                m.incident_id, m.target_id, m.component_name, m.ended_at, m.closed_at,
                i.started_at, i.ended_at AS incident_ended_at, i.resolved_at, i.public_title,
                i.status_at_start,
                i.visibility = 'public' AS public,
                ({PAGE_SERVED} AND EXISTS (
                    SELECT 1 FROM status_page_components c
                    JOIN targets t ON t.id = c.target_id AND t.org_id = c.org_id
                    WHERE c.status_page_id = sp.id AND c.org_id = sp.org_id
                      AND c.target_id = i.target_id AND t.plan_hold_at IS NULL)) AS shows,
                {ruled} AS ruled
         FROM status_page_outages o
         JOIN status_page_outage_members m ON m.outage_id = o.id AND m.org_id = o.org_id
         JOIN incidents i ON i.id = m.incident_id AND i.org_id = m.org_id
         JOIN status_pages sp ON sp.id = o.status_page_id AND sp.org_id = o.org_id
         {PAGE_PLAN_JOIN}
         WHERE o.resolved_at IS NULL
         ORDER BY o.status_page_id, o.opened_at, m.joined_at",
        page = page_row_columns(),
        ruled = in_section_sql(
            "i.target_id",
            "i.org_id",
            "sp.id",
            &format!("NOT {}", default_rule_sql("rg"))
        ),
    );
    sqlx::query_as::<_, MemberRow>(&sql)
        .fetch_all(conn)
        .await
        .context("subscriber_outages::open_members")
        .map_err(Into::into)
}

/// A monitor incident on a served page that no outage holds yet.
#[derive(Debug, sqlx::FromRow)]
pub struct CandidateRow {
    #[sqlx(flatten)]
    pub page: PageRow,
    pub incident_id: Uuid,
    pub target_id: Uuid,
    pub component_name: String,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub resolved_at: Option<DateTime<Utc>>,
    /// When the page first said something about it.
    pub said_at: DateTime<Utc>,
    pub public_title: Option<String>,
    pub status_at_start: String,
    pub public: bool,
    /// Left this page while down after its start was told, and is back: its
    /// return is not news. One that ended and was reopened is.
    pub told_before: bool,
}

/// Open incidents that sit in no unresolved outage on the page, and incidents
/// that ended inside the lookback and sit in no outage on the page at all, so
/// one that opened and closed between two passes is still told. A member of a
/// section that goes by a rule of its own is none: the page tells that
/// section's outage. Neither is one that ended before its section came back
/// to the default rule, which failed and recovered without the rule being met.
pub async fn candidates(conn: &mut sqlx::PgConnection) -> Result<Vec<CandidateRow>> {
    let select = format!(
        "SELECT {page},
                i.id AS incident_id, i.target_id,
                {public_name} AS component_name,
                i.started_at, i.ended_at, i.resolved_at,
                COALESCE((SELECT min(u.posted_at) FROM incident_updates u
                          WHERE u.incident_id = i.id AND u.org_id = i.org_id),
                         i.created_at) AS said_at,
                i.public_title, i.status_at_start, i.visibility = 'public' AS public,
                EXISTS (SELECT 1 FROM status_page_outage_members m
                        JOIN status_page_outages o ON o.id = m.outage_id AND o.org_id = m.org_id
                        WHERE m.status_page_id = sp.id AND m.incident_id = i.id
                          AND m.org_id = i.org_id AND o.started_told
                          AND m.closed_at IS NOT NULL AND m.ended_at IS NULL) AS told_before
         FROM incidents i
         JOIN status_page_components c ON c.org_id = i.org_id AND c.target_id = i.target_id
         JOIN targets t ON t.id = i.target_id AND t.org_id = i.org_id AND t.plan_hold_at IS NULL
         JOIN status_pages sp ON sp.id = c.status_page_id AND sp.org_id = c.org_id
         {PAGE_PLAN_JOIN}
         WHERE i.origin = 'monitor' AND {PAGE_SERVED} AND {told} AND NOT {section_speaks}",
        section_speaks = in_section_sql(
            "i.target_id",
            "i.org_id",
            "sp.id",
            &format!(
                "(NOT {} OR i.ended_at < rg.default_rule_since)",
                default_rule_sql("rg")
            )
        ),
        page = page_row_columns(),
        told = crate::storage::incidents::ever_public_sql("i", "i.org_id"),
        public_name = crate::storage::status_pages::public_name_sql("c", "t"),
    );
    let sql = format!(
        "{select}
           AND i.ended_at IS NULL
           AND NOT EXISTS (
               SELECT 1 FROM status_page_outage_members m
               JOIN status_page_outages o ON o.id = m.outage_id
               WHERE m.status_page_id = sp.id AND m.incident_id = i.id
                 AND o.resolved_at IS NULL)
         UNION ALL
         {select}
           AND i.ended_at >= now() - make_interval(hours => $1)
           AND NOT EXISTS (
               SELECT 1 FROM status_page_outage_members m
               WHERE m.status_page_id = sp.id AND m.incident_id = i.id)"
    );
    sqlx::query_as::<_, CandidateRow>(&sql)
        .bind(FANOUT_LOOKBACK_HOURS as i32)
        .fetch_all(conn)
        .await
        .context("subscriber_outages::candidates")
        .map_err(Into::into)
}

/// A section that goes by a rule of its own, with the outage it is in.
#[derive(Debug, sqlx::FromRow)]
pub struct SectionRow {
    #[sqlx(flatten)]
    pub page: PageRow,
    pub section_id: Uuid,
    /// The heading the page shows now.
    pub heading: String,
    /// Still under a rule other than the default, on a served page.
    pub ruled: bool,
    pub outage_id: Option<Uuid>,
    pub opened_at: Option<DateTime<Utc>>,
    pub outage_started_at: Option<DateTime<Utc>>,
    pub recovered_at: Option<DateTime<Utc>>,
    pub started_told: Option<bool>,
    /// The heading its outage was told under.
    pub told_heading: Option<String>,
}

/// Every section with an outage still open, and every section under a rule
/// other than the default on a served page that has someone to mail.
pub async fn sections(conn: &mut sqlx::PgConnection) -> Result<Vec<SectionRow>> {
    let sql = format!(
        "SELECT {page},
                s.id AS section_id, COALESCE(s.heading, g.name) AS heading,
                ({PAGE_SERVED} AND NOT {default}) AS ruled,
                o.id AS outage_id, o.opened_at, o.started_at AS outage_started_at,
                o.recovered_at, o.started_told, o.section_heading AS told_heading
         FROM status_page_sections s
         JOIN monitor_groups g ON g.id = s.group_id AND g.org_id = s.org_id
         JOIN status_pages sp ON sp.id = s.status_page_id AND sp.org_id = s.org_id
         {PAGE_PLAN_JOIN}
         LEFT JOIN status_page_outages o
                ON o.section_id = s.id AND o.org_id = s.org_id AND o.resolved_at IS NULL
         WHERE o.id IS NOT NULL
            OR ({PAGE_SERVED} AND NOT {default} AND EXISTS (
                    SELECT 1 FROM status_page_subscribers b
                    WHERE b.status_page_id = sp.id AND b.org_id = sp.org_id
                      AND b.channel = '{EMAIL}' AND b.verified_at IS NOT NULL))
         ORDER BY sp.id, s.id",
        page = page_row_columns(),
        default = default_rule_sql("g"),
    );
    sqlx::query_as::<_, SectionRow>(&sql)
        .fetch_all(conn)
        .await
        .context("subscriber_outages::sections")
        .map_err(Into::into)
}

/// A section's outage as the rules left it.
pub struct SectionWrite {
    pub id: Uuid,
    pub org_id: Uuid,
    pub page_id: Uuid,
    pub section_id: Uuid,
    pub heading: String,
    pub opened_at: DateTime<Utc>,
    pub started_at: DateTime<Utc>,
    pub recovered_at: Option<DateTime<Utc>>,
    pub resolved_at: Option<DateTime<Utc>>,
    pub started_told: bool,
    /// Not stored yet.
    pub new: bool,
}

/// Stores a section's outage while holding the section, and says whether it
/// did. A section deleted since it was read has its outage resolved by the
/// delete, with any start still queued left unsent: nothing is written then,
/// and a resolved row is never opened again.
pub async fn write_section(conn: &mut sqlx::PgConnection, w: &SectionWrite) -> Result<bool> {
    let held: Option<(i32,)> = sqlx::query_as(
        "SELECT 1 FROM status_page_sections WHERE id = $1 AND org_id = $2 FOR KEY SHARE",
    )
    .bind(w.section_id)
    .bind(w.org_id)
    .fetch_optional(&mut *conn)
    .await
    .context("subscriber_outages::write_section hold")?;
    if held.is_none() {
        return Ok(false);
    }
    let written = if w.new {
        sqlx::query(
            "INSERT INTO status_page_outages
                 (id, org_id, status_page_id, section_id, section_heading, opened_at, started_at,
                  recovered_at, resolved_at, started_told)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
             ON CONFLICT DO NOTHING",
        )
        .bind(w.id)
        .bind(w.org_id)
        .bind(w.page_id)
        .bind(w.section_id)
        .bind(&w.heading)
        .bind(w.opened_at)
        .bind(w.started_at)
        .bind(w.recovered_at)
        .bind(w.resolved_at)
        .bind(w.started_told)
    } else {
        sqlx::query(
            "UPDATE status_page_outages
             SET recovered_at = $3, resolved_at = $4, started_told = $5
             WHERE id = $1 AND org_id = $2 AND resolved_at IS NULL AND section_id IS NOT NULL",
        )
        .bind(w.id)
        .bind(w.org_id)
        .bind(w.recovered_at)
        .bind(w.resolved_at)
        .bind(w.started_told)
    }
    .execute(&mut *conn)
    .await
    .context("subscriber_outages::write_section")?;
    Ok(written.rows_affected() == 1)
}

/// An outage as the rules left it.
pub struct OutageWrite {
    pub id: Uuid,
    pub org_id: Uuid,
    pub page_id: Uuid,
    pub opened_at: DateTime<Utc>,
    pub started_at: DateTime<Utc>,
    pub recovered_at: Option<DateTime<Utc>>,
    pub resolved_at: Option<DateTime<Utc>>,
    pub started_told: bool,
}

pub struct MemberWrite {
    pub outage_id: Uuid,
    pub org_id: Uuid,
    pub page_id: Uuid,
    pub incident_id: Uuid,
    pub target_id: Uuid,
    pub component_name: String,
    pub ended_at: Option<DateTime<Utc>>,
    pub closed_at: Option<DateTime<Utc>>,
}

/// Inserts new outages and members and updates changed ones, outages first.
pub async fn write(
    conn: &mut sqlx::PgConnection,
    outages: &[OutageWrite],
    members: &[MemberWrite],
) -> Result<()> {
    if !outages.is_empty() {
        sqlx::query(
            "INSERT INTO status_page_outages
                 (id, org_id, status_page_id, opened_at, started_at, recovered_at, resolved_at,
                  started_told)
             SELECT * FROM UNNEST($1::uuid[], $2::uuid[], $3::uuid[], $4::timestamptz[],
                                  $5::timestamptz[], $6::timestamptz[], $7::timestamptz[],
                                  $8::bool[])
             ON CONFLICT (id) DO UPDATE SET
                 started_at = EXCLUDED.started_at,
                 recovered_at = EXCLUDED.recovered_at,
                 resolved_at = EXCLUDED.resolved_at,
                 started_told = EXCLUDED.started_told",
        )
        .bind(outages.iter().map(|o| o.id).collect::<Vec<_>>())
        .bind(outages.iter().map(|o| o.org_id).collect::<Vec<_>>())
        .bind(outages.iter().map(|o| o.page_id).collect::<Vec<_>>())
        .bind(outages.iter().map(|o| o.opened_at).collect::<Vec<_>>())
        .bind(outages.iter().map(|o| o.started_at).collect::<Vec<_>>())
        .bind(outages.iter().map(|o| o.recovered_at).collect::<Vec<_>>())
        .bind(outages.iter().map(|o| o.resolved_at).collect::<Vec<_>>())
        .bind(outages.iter().map(|o| o.started_told).collect::<Vec<_>>())
        .execute(&mut *conn)
        .await
        .context("subscriber_outages::write outages")?;
    }
    if !members.is_empty() {
        sqlx::query(
            "INSERT INTO status_page_outage_members
                 (outage_id, org_id, status_page_id, incident_id, target_id, component_name,
                  ended_at, closed_at)
             SELECT * FROM UNNEST($1::uuid[], $2::uuid[], $3::uuid[], $4::uuid[], $5::uuid[],
                                  $6::text[], $7::timestamptz[], $8::timestamptz[])
             ON CONFLICT (outage_id, incident_id) DO UPDATE SET
                 ended_at = EXCLUDED.ended_at, closed_at = EXCLUDED.closed_at",
        )
        .bind(members.iter().map(|m| m.outage_id).collect::<Vec<_>>())
        .bind(members.iter().map(|m| m.org_id).collect::<Vec<_>>())
        .bind(members.iter().map(|m| m.page_id).collect::<Vec<_>>())
        .bind(members.iter().map(|m| m.incident_id).collect::<Vec<_>>())
        .bind(members.iter().map(|m| m.target_id).collect::<Vec<_>>())
        .bind(
            members
                .iter()
                .map(|m| m.component_name.clone())
                .collect::<Vec<_>>(),
        )
        .bind(members.iter().map(|m| m.ended_at).collect::<Vec<_>>())
        .bind(members.iter().map(|m| m.closed_at).collect::<Vec<_>>())
        .execute(&mut *conn)
        .await
        .context("subscriber_outages::write members")?;
    }
    Ok(())
}

/// Periodic cleanup: outages that ended more than 30 days ago, and their
/// members with them.
pub async fn purge_old(pool: &sqlx::PgPool) -> sqlx::Result<u64> {
    let res = sqlx::query(
        "DELETE FROM status_page_outages
         WHERE resolved_at < now() - INTERVAL '30 days'",
    )
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}
