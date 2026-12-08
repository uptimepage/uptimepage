//! Aggregator that assembles a public status page payload from PostgreSQL and
//! ClickHouse.
//!
//! The aggregator is intentionally **read-only**, **idempotent**, and
//! **side-effect-free** — it owns no caches and no background tasks. Caching is
//! layered on top in [`super::cache`]; the incident materialisation writer
//! lives in its own module.
//!
//! Everything is scoped to a single page: a page selects its monitors via the
//! `status_page_components` join, and each binding carries the per-page public
//! name / group / order. Incidents, maintenance, and history are filtered to
//! the page's component (target_id) set; component names resolve from the
//! page's curation map, falling back to the monitor's own name.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Context;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use clickhouse::{Client as ClickhouseClient, Row};
use serde::Deserialize;
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

use crate::domain::{
    ComponentHistoryResponse, DayState, Downtime, GroupRule, ImpactSpan, IncidentSeverity,
    IncidentStatusPhase, Locale, MemberDisplay, OrgId, OverallState, Paused, PublicComponent,
    PublicComponentGroup, PublicComponentStatus, PublicGroupSummary, PublicIncident,
    PublicIncidentUpdate, PublicMaintenance, PublicStatusPage, Recovered, StatusPageId,
    outage_parts, page_display_name, stored_incident_impact, uptime_pct_from_downtime,
};
use crate::error::Result;
use crate::i18n::Tr;
use crate::security::Cipher;
use crate::storage::capability_token;
use crate::storage::group_incidents::decode_rule;
use crate::storage::maintenance::{started_sql, window_spans_sql};
use crate::storage::status_pages::{COMPONENT_ORDER, SECTION_JOIN};

use super::cache::{HistoryMarker, MarkerKind, PageSettings};
use super::history::{WindowQuery, page_windows, public_updates};
use super::overall_status::{
    ActiveIncident, IncidentImpact, IncidentSignal, PageMember, SectionState, component_status,
    day_state, overall_status, page_states,
};
use super::roster::{PageRoster, Recorded, RuleState, opened_in};
use super::section_card::{CardHistory, CardMember, Stretch, card_history};

/// Aggregator-local configuration. Holds only the knobs the aggregator reads
/// directly; the shared `AppConfig` may shadow these later when env overrides
/// are wired through.
#[derive(Debug, Clone)]
pub struct AggregatorConfig {
    pub history_days: u32,
    /// How far back the page lists finished incidents and maintenance.
    pub recent_days: u32,
    /// Rows each kind lists at most over that span.
    pub max_recent: u32,
    pub upcoming_maintenance_horizon: ChronoDuration,
}

impl Default for AggregatorConfig {
    fn default() -> Self {
        Self {
            history_days: crate::storage::maintenance::PAGE_HISTORY_DAYS as u32,
            recent_days: 30,
            max_recent: 50,
            upcoming_maintenance_horizon: ChronoDuration::days(30),
        }
    }
}

// Day-resolution strip reads the hour rollup (13-month tail), so it spans the
// full `history_days` window independent of the shorter raw TTL.
const CH_HISTORY_MV: &str = "check_results_1h";

/// Whether incident `i` shows on a page: through one of its components
/// (`components`, a uuid array), or through the pages it is linked to
/// (`page`): the pages a declared incident with no monitor was published to,
/// and the pages that kept a monitor's incident after the monitor left them.
/// A kept one shows only once it has ended, so the page's live view follows
/// its live components and only its history keeps what it showed.
pub(crate) fn on_page(components: &str, page: &str) -> String {
    format!(
        "(i.target_id = ANY({components}) OR ((i.target_id IS NULL OR i.ended_at IS NOT NULL) \
             AND EXISTS (\
             SELECT 1 FROM incident_status_pages isp \
             WHERE isp.incident_id = i.id AND isp.org_id = i.org_id \
               AND isp.status_page_id = {page})))"
    )
}

/// The name `page` gave an incident's monitor when the monitor left the page,
/// by removal or deletion; NULL while the monitor is on the page and for a
/// declared incident.
pub(crate) fn kept_component_name(page: &str) -> String {
    format!(
        "(SELECT isp.component_name FROM incident_status_pages isp \
          WHERE isp.incident_id = i.id AND isp.org_id = i.org_id \
            AND isp.status_page_id = {page}) AS kept_component_name"
    )
}

/// One monitor as it sits on a page: its target id, the resolved public name
/// (per-page override or the monitor's own name), and the page-local grouping.
struct PageComponent {
    id: Uuid,
    name: String,
    description: Option<String>,
    group: Option<String>,
    /// The monitor group section it shows in, which owns its heading.
    section: Option<Uuid>,
    /// When that group is down. The default outside a section.
    rule: GroupRule,
    /// How that section shows its members.
    display: MemberDisplay,
    /// Whether its section's rule counts it, as the rule that alerts would.
    counts: bool,
    detail_url: Option<String>,
}

impl PageComponent {
    /// The section that hides it: it is then no component of the page.
    fn hidden_in(&self) -> Option<Uuid> {
        self.section
            .filter(|_| self.display == MemberDisplay::Hidden)
    }
}

/// Who is on the page, a hidden member under its section's heading. Nothing
/// is known of a hidden section before `since` until its rule is applied.
fn page_roster(components: &[PageComponent], since: DateTime<Utc>) -> PageRoster {
    let mut roster = PageRoster::default();
    for c in components {
        match c.hidden_in() {
            Some(section) => {
                let heading = c.group.as_deref().unwrap_or_default();
                roster.add_hidden(c.id, section, c.rule, heading, since);
            }
            None => roster.add(c.id, c.name.clone()),
        }
    }
    roster
}

/// Page-scoped aggregator. Carries no ids of its own — every method takes the
/// `(page, org)` pair, so the compiler refuses a call site that forgot which
/// page is being built. `org` rides alongside `page` for tenant-scoped queries.
pub struct OrgAggregator {
    pg: PgPool,
    ch: ClickhouseClient,
    cfg: AggregatorConfig,
    /// `None` = no KEK, which is how the tokens were stored too.
    cipher: Option<Arc<Cipher>>,
}

impl OrgAggregator {
    pub fn new(
        pg: PgPool,
        ch: ClickhouseClient,
        cfg: AggregatorConfig,
        cipher: Option<Arc<Cipher>>,
    ) -> Self {
        Self {
            pg,
            ch,
            cfg,
            cipher,
        }
    }

    /// One atomic snapshot per call: page + 90-day popover markers + who is
    /// on the page under which name (cached for the incident read paths).
    pub async fn build(
        &self,
        page: StatusPageId,
        org: OrgId,
    ) -> Result<(
        PublicStatusPage,
        Vec<HistoryMarker>,
        PageRoster,
        PageSettings,
    )> {
        let now = Utc::now();
        let (components, (settings, site_name)) = tokio::try_join!(
            self.load_page_components(page, org),
            self.load_settings(page, org),
        )?;
        let tr = Tr::new(settings.locale);
        let component_ids: Vec<Uuid> = components.iter().map(|c| c.id).collect();

        let days = self.cfg.history_days;
        let since = now - ChronoDuration::days(days as i64);
        let mut roster = page_roster(&components, since);
        let (
            (active_maintenance, upcoming_maintenance, maintenance_by_target),
            active_incidents,
            (recent_incidents, recent_incidents_has_more),
            (recent_maintenance, recent_maintenance_has_more),
            marker_windows,
            paint_windows,
            window_spans,
            day_presence,
        ) = tokio::try_join!(
            self.load_maintenance(org, now, &roster),
            self.load_active_incidents(page, org, &component_ids),
            self.load_recent_incidents(page, org, now, &component_ids),
            self.load_recent_maintenance(page, org, now, &roster),
            self.load_marker_windows(org, now, &component_ids),
            self.load_paint_windows(org, now, &component_ids, days),
            self.load_window_spans(org, now, &component_ids, days),
            self.load_day_presence(org, &component_ids, now, days),
        )?;

        let mut open_worst: HashMap<Uuid, IncidentImpact> = HashMap::new();
        for w in paint_windows.iter().filter(|w| w.ongoing) {
            let impact = w.impact();
            open_worst
                .entry(w.target_id)
                .and_modify(|cur| *cur = (*cur).max(impact))
                .or_insert(impact);
        }

        // Planned work is not downtime on the public page: the strip and the
        // uptime figure read the incidents with their maintenance cut out.
        let unplanned = outside_maintenance(&paint_windows, &window_spans, now);
        let disrupted: std::collections::HashSet<Uuid> =
            paint_windows.iter().map(|w| w.target_id).collect();
        let history = SectionHistory {
            presence: &day_presence,
            windows: &unplanned,
            maintenance: &window_spans,
            now,
            days,
        };
        let mut strip_by_target = paint_strips(
            &component_ids,
            &day_presence,
            &unplanned,
            &window_spans,
            now,
            days,
        );
        let mut uptime_by_target =
            component_uptime(&component_ids, &day_presence, &unplanned, now, days);

        let mut groups: Vec<PublicComponentGroup> = Vec::new();
        // Neighbours share a group by key, never by heading text.
        let mut keys: Vec<(Option<Uuid>, Option<String>)> = Vec::new();
        let mut members: Vec<PageMember> = Vec::new();
        let mut section_rules: Vec<GroupRule> = Vec::new();
        for c in &components {
            let maint = maintenance_by_target.contains(&c.id);
            let DayStrip {
                states: history,
                downtime,
                checked,
            } = strip_by_target
                .remove(&c.id)
                .unwrap_or_else(|| DayStrip::silent(days as usize));
            // A check or a confirmed incident over the strip's span is
            // evidence; a maintenance window is not, and planned work cut out
            // of the strip still happened.
            let evidence = checked.contains(&true) || disrupted.contains(&c.id);
            let current = component_status(open_worst.get(&c.id).copied(), maint, evidence);
            let pc = PublicComponent {
                id: c.id,
                name: c.name.clone(),
                description: c.description.clone(),
                current_status: current,
                history,
                downtime,
                checked,
                uptime_pct: uptime_by_target.remove(&c.id).flatten(),
                detail_url: c.detail_url.clone(),
            };
            let key = (
                c.section,
                c.section.is_none().then(|| c.group.clone()).flatten(),
            );
            match groups.last_mut() {
                Some(g) if keys.last() == Some(&key) => g.components.push(pc),
                _ => {
                    if key.0.is_some() {
                        section_rules.push(c.rule);
                    }
                    keys.push(key);
                    groups.push(PublicComponentGroup {
                        name: c.group.clone(),
                        components: vec![pc],
                        status: None,
                        member_display: c.display,
                        summary: None,
                    });
                }
            }
            members.push(PageMember {
                id: c.id,
                status: current,
                section: c.section.map(|_| section_rules.len() - 1),
                counts: c.counts,
            });
        }
        // A section that is one card is ruled first: an incident on a member
        // it hides reads as the section did, which its rule decides.
        let mut cards: Vec<(usize, Uuid, RuledSection)> = Vec::new();
        let mut crossings: Vec<Crossing> = Vec::new();
        let sectioned = groups
            .iter()
            .zip(&keys)
            .filter_map(|(g, key)| Some((g, key.0?)));
        for (at, ((g, section), rule)) in sectioned.zip(&section_rules).enumerate() {
            let carded = !g.member_display.is_shown();
            if !carded && rule.is_default() {
                continue;
            }
            let members: Vec<Uuid> = g.components.iter().map(|c| c.id).collect();
            let ruled = history.rule(*rule, members);
            if g.member_display == MemberDisplay::Hidden {
                roster.rule(section, ruled.history.impacts.clone(), since);
            }
            if !rule.is_default() {
                crossings.push(Crossing {
                    at,
                    section,
                    began: ruled.history.outage_edge(true, now),
                    ended: ruled.history.outage_edge(false, now),
                });
            }
            if carded {
                cards.push((at, section, ruled));
            }
        }

        let history_markers: Vec<HistoryMarker> = marker_windows
            .into_iter()
            .map(|w| {
                let component_name = roster.name(w.target_id).unwrap_or_default();
                let ruled = roster.ruled_impact(
                    Some(w.target_id),
                    w.origin == "monitor",
                    w.started_at,
                    w.ended_at,
                    now,
                );
                let opened = match ruled {
                    Some(ruled) => opened_in(ruled),
                    None => w.status_at_start.as_str(),
                };
                HistoryMarker {
                    kind: MarkerKind::Incident,
                    id: w.id,
                    component_id: w.target_id,
                    title: truncate_title(
                        w.public_title
                            .unwrap_or_else(|| tr.auto_incident_title(component_name, opened)),
                    ),
                    started_at: w.started_at,
                    ended_at: w.ended_at,
                }
            })
            .chain(popover_windows(&window_spans, now).map(|w| HistoryMarker {
                kind: MarkerKind::Maintenance {
                    starts_at: w.window_starts_at,
                },
                id: w.id,
                component_id: w.target_id,
                title: truncate_title(
                    tr.t_args("popover-maintenance", [("title", w.title.as_str().into())]),
                ),
                started_at: w.starts_at,
                ended_at: Some(w.ends_at),
            }))
            .collect();
        let active_incidents = active_incidents.read_on(&roster, tr, now);
        let recent_incidents = recent_incidents.read_on(&roster, tr, now);

        let active: Vec<ActiveIncident> = active_incidents
            .iter()
            .map(|i| ActiveIncident {
                component: i.monitor,
                signal: IncidentSignal::of(i),
                automatic: i.automatic,
            })
            .collect();
        let (sections, banner) = page_states(&members, &section_rules, &active);
        let mut sectioned: Vec<&mut PublicComponentGroup> = groups
            .iter_mut()
            .zip(&keys)
            .filter(|(_, (section, _))| section.is_some())
            .map(|(g, _)| g)
            .collect();
        for (g, state) in sectioned.iter_mut().zip(&sections) {
            g.status = Some(state.status);
        }
        for crossing in crossings {
            let outage = matches!(
                sections[crossing.at].automatic,
                PublicComponentStatus::MajorOutage | PublicComponentStatus::PartialOutage
            );
            roster.watch(RuleState {
                section: crossing.section,
                outage,
                edge: if outage {
                    crossing.began
                } else {
                    crossing.ended
                },
            });
        }
        for (at, section, ruled) in cards {
            let g = &mut sectioned[at];
            g.summary = Some(ruled.summary(section, sections[at]));
            if g.member_display == MemberDisplay::Hidden {
                g.components.clear();
            }
        }
        let overall = overall_status(banner);

        Ok((
            PublicStatusPage {
                overall,
                generated_at: now,
                site_name,
                groups,
                active_incidents,
                recent_incidents,
                recent_incidents_has_more,
                active_maintenance,
                upcoming_maintenance,
                recent_maintenance,
                recent_maintenance_has_more,
            },
            history_markers,
            roster,
            settings,
        ))
    }

    /// Per-component history endpoint (`GET /api/public/v1/components/{id}/history`).
    /// 404s (via the error) when the target isn't on this page.
    pub async fn component_history(
        &self,
        page: StatusPageId,
        org: OrgId,
        id: Uuid,
        days: u32,
    ) -> Result<ComponentHistoryResponse> {
        let now = Utc::now();
        let components = self.load_page_components(page, org).await?;
        let component = components
            .into_iter()
            .find(|c| c.id == id && c.hidden_in().is_none())
            .ok_or_else(|| anyhow::anyhow!("component not on this page"))?;

        // Fetch only the requested span — this endpoint is uncached.
        let span = days.clamp(1, self.cfg.history_days);
        let ids = [id];
        let (paint_windows, window_spans, day_presence) = tokio::try_join!(
            self.load_paint_windows(org, now, &ids, span),
            self.load_window_spans(org, now, &ids, span),
            self.load_day_presence(org, &ids, now, span),
        )?;
        let unplanned = outside_maintenance(&paint_windows, &window_spans, now);
        let history = paint_strips(&ids, &day_presence, &unplanned, &window_spans, now, span)
            .remove(&id)
            .unwrap_or_else(|| DayStrip::silent(span as usize))
            .states;
        let history = pad_or_truncate(history, days as usize);

        Ok(ComponentHistoryResponse {
            component_id: id,
            component_name: component.name,
            days,
            history,
        })
    }

    // ── private helpers ─────────────────────────────────────────────────────

    /// The page's settings and public name. A missing row reads as hidden, so
    /// a fault publishes nothing.
    async fn load_settings(
        &self,
        page: StatusPageId,
        org: OrgId,
    ) -> Result<(PageSettings, String)> {
        let row: Option<(bool, String, Option<String>, String)> = sqlx::query_as(
            "SELECT sp.public_hide_from_search, sp.public_locale, sp.public_display_name, o.name \
             FROM status_pages sp JOIN organizations o ON o.id = sp.org_id \
             WHERE sp.id = $1 AND sp.org_id = $2 AND o.deleted_at IS NULL",
        )
        .bind(page.0)
        .bind(org.0)
        .fetch_optional(&self.pg)
        .await
        .context("load page settings")?;
        Ok(match row {
            Some((hide_from_search, locale, display_name, org_name)) => (
                PageSettings {
                    hide_from_search,
                    locale: Locale::from_db(&locale),
                },
                page_display_name(display_name.as_deref(), &org_name).to_owned(),
            ),
            None => (
                PageSettings {
                    hide_from_search: true,
                    locale: Locale::default(),
                },
                String::new(),
            ),
        })
    }

    /// The page's monitors, with per-page curation applied, in render order.
    async fn load_page_components(
        &self,
        page: StatusPageId,
        org: OrgId,
    ) -> Result<Vec<PageComponent>> {
        let rows: Vec<PageComponentRow> = sqlx::query_as::<_, PageComponentRow>(&format!(
            r#"SELECT spc.target_id, t.name AS monitor_name,
                      spc.public_name, spc.public_description,
                      spc.public_group, sec.id AS section_id,
                      COALESCE(sec.heading, mg.name) AS section_heading,
                      mg.down_rule, mg.down_count, sec.member_display,
                      {in_count} AS counts,
                      CASE WHEN spc.detail_link_enabled THEN ms.token_enc END AS share_token_enc
               FROM status_page_components spc
               JOIN targets t ON t.id = spc.target_id AND t.org_id = spc.org_id
               {SECTION_JOIN}
               LEFT JOIN monitor_groups mg ON mg.id = sec.group_id AND mg.org_id = sec.org_id
               LEFT JOIN monitor_shares ms
                      ON ms.id = spc.share_id
                     AND ms.revoked_at IS NULL
                     AND (ms.expires_at IS NULL OR ms.expires_at > now())
               WHERE spc.status_page_id = $1 AND spc.org_id = $2
                 AND t.plan_hold_at IS NULL
               ORDER BY {COMPONENT_ORDER}, t.name"#,
            in_count = crate::storage::group_incidents::in_count_sql(),
        ))
        .bind(page.0)
        .bind(org.0)
        .fetch_all(&self.pg)
        .await
        .context("load page components")?;
        rows.into_iter()
            .map(|r| {
                Ok(PageComponent {
                    id: r.target_id,
                    name: r.public_name.unwrap_or(r.monitor_name),
                    description: r.public_description,
                    group: match r.section_id {
                        Some(_) => r.section_heading,
                        None => r.public_group,
                    },
                    section: r.section_id,
                    rule: match (r.down_rule, r.down_count) {
                        (Some(rule), Some(count)) => decode_rule(&rule, count)?,
                        _ => GroupRule::default(),
                    },
                    display: match r.member_display.as_deref() {
                        Some(display) => MemberDisplay::from_db_str(display)
                            .with_context(|| format!("unknown member display {display:?}"))?,
                        None => MemberDisplay::Shown,
                    },
                    counts: r.counts,
                    detail_url: r
                        .share_token_enc
                        .as_deref()
                        .and_then(|sealed| capability_token::open(sealed, self.cipher.as_deref()))
                        .map(|token| format!("/m/{token}")),
                })
            })
            .collect()
    }

    async fn load_maintenance(
        &self,
        org: OrgId,
        now: DateTime<Utc>,
        roster: &PageRoster,
    ) -> Result<(Vec<PublicMaintenance>, Vec<PublicMaintenance>, Vec<Uuid>)> {
        let horizon_end = now + self.cfg.upcoming_maintenance_horizon;
        let rows: Vec<MaintenanceRow> = sqlx::query_as::<_, MaintenanceRow>(
            r#"SELECT mw.id, mw.title, mw.description, mw.starts_at, mw.ends_at,
                      COALESCE(
                        ARRAY_AGG(mwc.target_id) FILTER (WHERE mwc.target_id IS NOT NULL),
                        '{}'::uuid[]
                      ) AS component_ids
               FROM maintenance_windows mw
               LEFT JOIN maintenance_window_components mwc ON mwc.maintenance_id = mw.id
               WHERE mw.org_id = $3
                 AND mw.deleted_at IS NULL
                 AND mw.ends_at > $1
                 AND mw.starts_at < $2
               GROUP BY mw.id
               ORDER BY mw.starts_at ASC"#,
        )
        .bind(now)
        .bind(horizon_end)
        .bind(org.0)
        .fetch_all(&self.pg)
        .await
        .context("load maintenance windows")?;

        let mut active = Vec::new();
        let mut upcoming = Vec::new();
        let mut active_target_ids: Vec<Uuid> = Vec::new();
        for row in rows {
            // Only surface windows that touch at least one of THIS page's components.
            let on_page_components: Vec<Uuid> = row
                .component_ids
                .iter()
                .copied()
                .filter(|id| roster.contains(*id))
                .collect();
            if on_page_components.is_empty() {
                continue;
            }
            let pm = PublicMaintenance {
                affected_component_names: roster.names_of(&on_page_components),
                id: row.id,
                title: row.title,
                description: row.description,
                starts_at: row.starts_at,
                ends_at: row.ends_at,
                updates: Vec::new(),
            };
            if row.starts_at <= now && row.ends_at > now {
                active_target_ids.extend(on_page_components);
                active.push(pm);
            } else if row.starts_at > now {
                upcoming.push(pm);
            }
        }
        let shown: Vec<Uuid> = active.iter().chain(&upcoming).map(|m| m.id).collect();
        let mut updates = public_updates(&self.pg, org, &shown).await?;
        for m in active.iter_mut().chain(upcoming.iter_mut()) {
            m.updates = updates.remove(&m.id).unwrap_or_default();
        }
        Ok((active, upcoming, active_target_ids))
    }

    async fn load_active_incidents(
        &self,
        page: StatusPageId,
        org: OrgId,
        component_ids: &[Uuid],
    ) -> Result<LoadedIncidents> {
        let rows: Vec<IncidentRow> = sqlx::query_as::<_, IncidentRow>(&format!(
            r#"SELECT i.id, i.target_id,
                      i.started_at, i.ended_at, i.severity, i.status_at_start,
                      i.origin, i.regions_up, i.recovered_from, i.recovered_until,
                      i.paused_from, i.paused_until, i.paused_since,
                      i.recovering_since,
                      i.public_title, i.public_description, {kept}
               FROM incidents i
               WHERE i.org_id = $1
                 AND i.ended_at IS NULL
                 AND {on_page}
                 AND i.visibility = 'public'
               ORDER BY i.started_at DESC"#,
            on_page = on_page("$2", "$3"),
            kept = kept_component_name("$3"),
        ))
        .bind(org.0)
        .bind(component_ids)
        .bind(page.0)
        .fetch_all(&self.pg)
        .await
        .context("load active incidents")?;
        self.with_updates(org, rows).await
    }

    async fn load_recent_incidents(
        &self,
        page: StatusPageId,
        org: OrgId,
        now: DateTime<Utc>,
        component_ids: &[Uuid],
    ) -> Result<(LoadedIncidents, bool)> {
        let since = now - ChronoDuration::days(self.cfg.recent_days as i64);
        let peek_limit = self.cfg.max_recent as i64 + 1;
        let mut rows: Vec<IncidentRow> = sqlx::query_as::<_, IncidentRow>(&format!(
            r#"SELECT i.id, i.target_id,
                      i.started_at, i.ended_at, i.severity, i.status_at_start,
                      i.origin, i.regions_up, i.recovered_from, i.recovered_until,
                      i.paused_from, i.paused_until, i.paused_since,
                      i.recovering_since,
                      i.public_title, i.public_description, {kept}
               FROM incidents i
               WHERE i.org_id = $3
                 AND i.started_at >= $1
                 AND {on_page}
                 AND i.visibility = 'public'
               ORDER BY i.started_at DESC, i.id DESC
               LIMIT $2"#,
            on_page = on_page("$4", "$5"),
            kept = kept_component_name("$5"),
        ))
        .bind(since)
        .bind(peek_limit)
        .bind(org.0)
        .bind(component_ids)
        .bind(page.0)
        .fetch_all(&self.pg)
        .await
        .context("load recent incidents")?;
        let has_more = rows.len() as u32 > self.cfg.max_recent;
        if has_more {
            rows.truncate(self.cfg.max_recent as usize);
        }
        Ok((self.with_updates(org, rows).await?, has_more))
    }

    /// Windows that ended, over the span `load_recent_incidents` covers.
    async fn load_recent_maintenance(
        &self,
        page: StatusPageId,
        org: OrgId,
        now: DateTime<Utc>,
        roster: &PageRoster,
    ) -> Result<(Vec<PublicMaintenance>, bool)> {
        let max = self.cfg.max_recent as usize;
        let mut windows = page_windows(
            &self.pg,
            org,
            page.0,
            roster,
            WindowQuery {
                now,
                since: now - ChronoDuration::days(self.cfg.recent_days as i64),
                by_end: false,
                ended_only: true,
                cursor: None,
                limit: max as i64 + 1,
            },
        )
        .await?;
        let has_more = windows.len() > max;
        windows.truncate(max);
        Ok((windows, has_more))
    }

    /// 90-day slim incident pool for the popover matcher. 1000-row cap guards
    /// against an incident-spam tenant blowing the rendered JSON. Ends one
    /// waiting out its recovery where the strip ends it.
    async fn load_marker_windows(
        &self,
        org: OrgId,
        now: DateTime<Utc>,
        component_ids: &[Uuid],
    ) -> Result<Vec<MarkerWindowRow>> {
        if component_ids.is_empty() {
            return Ok(Vec::new());
        }
        let since = now - ChronoDuration::days(self.cfg.history_days as i64);
        let rows = sqlx::query_as::<_, MarkerWindowRow>(
            r#"SELECT i.id, i.target_id,
                      i.public_title, i.status_at_start, i.origin,
                      i.started_at, COALESCE(i.ended_at, i.recovering_since) AS ended_at
               FROM incidents i
               WHERE i.org_id = $2
                 AND (i.ended_at IS NULL OR i.ended_at >= $1)
                 AND i.target_id = ANY($3)
                 AND i.visibility = 'public'
               ORDER BY i.started_at DESC
               LIMIT 1000"#,
        )
        .bind(since)
        .bind(org.0)
        .bind(component_ids)
        .fetch_all(&self.pg)
        .await
        .context("load marker windows")?;
        Ok(rows)
    }

    /// Uncapped confirmed incident windows feeding the open-incident component
    /// states and the day-strip paint. Auto incidents carry the writer's
    /// quorum-gated downtime, so they paint regardless of the visibility stamp;
    /// manual incidents paint only once published. Visibility still gates the
    /// curated cards, recent list, and popover markers. Paint must be complete
    /// or the strip renders green over a real outage; rows are slim (no titles)
    /// and bounded by the span window. An incident waiting out its recovery
    /// ends here where the recovery began: the component is back up. One that
    /// was back up for a while before failing again, or whose monitor was
    /// paused, is split around it.
    async fn load_paint_windows(
        &self,
        org: OrgId,
        now: DateTime<Utc>,
        component_ids: &[Uuid],
        span_days: u32,
    ) -> Result<Vec<PaintWindowRow>> {
        if component_ids.is_empty() {
            return Ok(Vec::new());
        }
        let since = now - ChronoDuration::days(span_days as i64);
        let rows = sqlx::query_as::<_, PaintWindowRow>(
            r#"SELECT i.target_id,
                      i.status_at_start, i.severity, i.origin, i.regions_up,
                      i.started_at, COALESCE(i.ended_at, i.recovering_since) AS ended_at,
                      i.ended_at IS NULL AND i.recovering_since IS NULL AS ongoing,
                      i.recovered_from, i.recovered_until,
                      i.paused_from, i.paused_until, i.paused_since
               FROM incidents i
               WHERE i.org_id = $2
                 AND (i.ended_at IS NULL OR i.ended_at >= $1)
                 AND i.target_id = ANY($3)
                 AND (i.origin = 'monitor' OR i.visibility = 'public')
                 -- A published declaration kept out of uptime is a notice, not an outage.
                 AND i.counts_as_downtime"#,
        )
        .bind(since)
        .bind(org.0)
        .bind(component_ids)
        .fetch_all(&self.pg)
        .await
        .context("load paint windows")?;
        Ok(rows.into_iter().flat_map(PaintWindowRow::split).collect())
    }

    /// Each started, not cancelled window's hold on each of `component_ids`
    /// over the span, for the strip's maintenance days, the downtime cut and
    /// the popover: from when the monitor joined the window, or its start,
    /// until the window ends or dropped the monitor, once per stretch the
    /// monitor spent in it.
    async fn load_window_spans(
        &self,
        org: OrgId,
        now: DateTime<Utc>,
        component_ids: &[Uuid],
        span_days: u32,
    ) -> Result<Vec<WindowSpanRow>> {
        if component_ids.is_empty() {
            return Ok(Vec::new());
        }
        let since = now - ChronoDuration::days(span_days as i64);
        let rows = sqlx::query_as::<_, WindowSpanRow>(&format!(
            r#"SELECT s.id, s.title, s.target_id, s.span_start AS starts_at,
                      s.span_end AS ends_at, s.departed,
                      s.starts_at AS window_starts_at, s.ends_at AS window_ends_at
               FROM ({spans}) s
               WHERE {started} AND s.span_end >= $4
               ORDER BY 4"#,
            spans = window_spans_sql("$1", "$2"),
            started = started_sql("s.", "$3"),
        ))
        .bind(org.0)
        .bind(component_ids)
        .bind(now)
        .bind(since)
        .fetch_all(&self.pg)
        .await
        .context("load maintenance spans")?;
        Ok(rows)
    }

    /// `roster` as it reads an incident that ended before the days the page's
    /// strip shows: the section hiding the incident's monitor is ruled over
    /// the time since the incident began. `None` when `roster` already reads
    /// it. A member counts from the day its monitor was created, which is all
    /// that is known of it that far back.
    pub(super) async fn roster_back_to(
        &self,
        org: OrgId,
        roster: &PageRoster,
        incident: &IncidentRow,
    ) -> Result<Option<PageRoster>> {
        let hiding = incident
            .target_id
            .filter(|_| incident.origin == "monitor")
            .and_then(|id| roster.hidden(id));
        let (Some(section), Some(ended_at)) = (hiding, incident.ended_at) else {
            return Ok(None);
        };
        if ended_at >= section.since {
            return Ok(None);
        }
        let now = Utc::now();
        let since = incident.started_at;
        let days = (now - since).num_days() as u32 + 1;
        let members = &section.members;
        let (windows, planned, created) = tokio::try_join!(
            self.load_paint_windows(org, now, members, days),
            self.load_window_spans(org, now, members, days),
            self.load_created_at(org, members),
        )?;
        let unplanned = outside_maintenance(&windows, &planned, now);
        let card: Vec<CardMember> = members
            .iter()
            .map(|id| card_member(*id, created.get(id).copied(), &unplanned, &planned, now))
            .collect();
        let history = card_history(section.rule, &card, since, now);
        let mut roster = roster.clone();
        roster.rule(section.id, history.impacts, since);
        Ok(Some(roster))
    }

    async fn load_created_at(
        &self,
        org: OrgId,
        monitors: &[Uuid],
    ) -> Result<HashMap<Uuid, DateTime<Utc>>> {
        let rows: Vec<(Uuid, DateTime<Utc>)> =
            sqlx::query_as("SELECT id, created_at FROM targets WHERE org_id = $1 AND id = ANY($2)")
                .bind(org.0)
                .bind(monitors)
                .fetch_all(&self.pg)
                .await
                .context("load monitor creation times")?;
        Ok(rows.into_iter().collect())
    }

    /// `rows` with their public updates.
    pub(super) async fn with_updates(
        &self,
        org: OrgId,
        rows: Vec<IncidentRow>,
    ) -> Result<LoadedIncidents> {
        if rows.is_empty() {
            return Ok(LoadedIncidents::default());
        }
        let ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
        let updates: Vec<IncidentUpdateRow> = sqlx::query_as::<_, IncidentUpdateRow>(
            r#"SELECT incident_id, posted_at, phase, message, generated
               FROM incident_updates
               WHERE incident_id = ANY($1) AND org_id = $2
               ORDER BY incident_id, posted_at ASC"#,
        )
        .bind(&ids)
        .bind(org.0)
        .fetch_all(&self.pg)
        .await
        .context("load incident updates")?;
        Ok(LoadedIncidents { rows, updates })
    }

    /// Per-(component, day) check counts from the hour rollup — the `NoData`
    /// signal for the day strip.
    async fn load_day_presence(
        &self,
        org: OrgId,
        component_ids: &[Uuid],
        now: DateTime<Utc>,
        span_days: u32,
    ) -> Result<Vec<HistoryDayRow>> {
        if component_ids.is_empty() {
            return Ok(Vec::new());
        }
        let from = now - ChronoDuration::days(span_days as i64);
        self.ch
            .query(&format!(
                r#"SELECT
                    target_id,
                    toInt64(toUnixTimestamp(toStartOfDay(hour))) AS day,
                    countMerge(total_checks) AS day_total,
                    toInt64(toUnixTimestamp(min(hour))) AS first_hour
                FROM {CH_HISTORY_MV}
                WHERE org_id = ?
                  AND has(arrayMap(x -> toUUID(x), ?), target_id)
                  AND hour >= fromUnixTimestamp(?)
                  AND hour < fromUnixTimestamp(?)
                GROUP BY target_id, day
                ORDER BY target_id, day"#
            ))
            .bind(org.0)
            .bind(component_ids)
            .bind(from.timestamp())
            .bind(now.timestamp())
            .fetch_all::<HistoryDayRow>()
            .await
            .context("ch day presence")
            .map_err(Into::into)
    }
}

/// One component's day strip, oldest first: the state each day reached and the
/// time it spent in each state, slot for slot.
struct DayStrip {
    states: Vec<DayState>,
    downtime: Vec<Downtime>,
    /// Whether a check ran each day.
    checked: Vec<bool>,
}

impl DayStrip {
    fn silent(days: usize) -> Self {
        Self {
            states: vec![DayState::NoData; days],
            downtime: vec![Downtime::default(); days],
            checked: vec![false; days],
        }
    }
}

/// Day-strip cells: data presence from the hour rollup (`NoData` detection),
/// outage paint from confirmed incident windows — a raw check blip that never
/// confirmed into an incident leaves the day green — and maintenance from the
/// windows on the component. Returns one strip of `span_days` slots per
/// component.
fn paint_strips(
    component_ids: &[Uuid],
    presence: &[HistoryDayRow],
    windows: &[PaintWindowRow],
    maintenance: &[WindowSpanRow],
    now: DateTime<Utc>,
    span_days: u32,
) -> HashMap<Uuid, DayStrip> {
    let days = span_days as usize;
    let has_data = checked_days(presence, now, span_days);
    let mut spans: HashMap<Uuid, Vec<ImpactSpan>> = HashMap::new();
    for w in windows {
        spans.entry(w.target_id).or_default().push(w.span(now));
    }
    let mut planned: HashMap<Uuid, Vec<Stretch>> = HashMap::new();
    for w in maintenance {
        planned
            .entry(w.target_id)
            .or_default()
            .push((w.starts_at, w.ends_at));
    }
    component_ids
        .iter()
        .map(|id| {
            let strip = day_strip(
                has_data
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| vec![false; days]),
                spans.get(id).map_or(&[], Vec::as_slice),
                planned.get(id).map_or(&[], Vec::as_slice),
                now,
            );
            (*id, strip)
        })
        .collect()
}

/// Whether a check ran each day of the span, per component with any.
fn checked_days(
    presence: &[HistoryDayRow],
    now: DateTime<Utc>,
    span_days: u32,
) -> HashMap<Uuid, Vec<bool>> {
    let mut has_data: HashMap<Uuid, Vec<bool>> = HashMap::new();
    for r in presence.iter().filter(|r| r.day_total > 0) {
        let day = ts_to_datetime(r.day).date_naive();
        if let Some(i) = days_ago_index(day, now, span_days) {
            has_data
                .entry(r.target_id)
                .or_insert_with(|| vec![false; span_days as usize])[i] = true;
        }
    }
    has_data
}

/// Each day slot of `[start, end)` inside a strip of `days` slots ending today.
fn day_slots(
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    now: DateTime<Utc>,
    days: usize,
) -> impl Iterator<Item = usize> {
    let from = now - ChronoDuration::days(days as i64);
    let end = end.min(now);
    std::iter::successors(Some(start.max(from).date_naive()), |d| d.succ_opt())
        .take_while(move |d| day_start_utc(*d) < end)
        .filter_map(move |d| days_ago_index(d, now, days as u32))
}

/// One strip, a slot per entry of `checked`, from the stretches something
/// spent at an impact and the stretches it spent in planned work.
fn day_strip(
    checked: Vec<bool>,
    spans: &[ImpactSpan],
    planned: &[Stretch],
    now: DateTime<Utc>,
) -> DayStrip {
    let days = checked.len();
    // Worst confirmed-incident impact per day slot. Half-open on the end
    // timestamp — a window ending exactly at midnight does not touch that day
    // — matching the popover's `day_related` so cell colour and popover
    // content never disagree.
    let mut worst: Vec<Option<IncidentImpact>> = vec![None; days];
    let mut day_spans: Vec<Vec<ImpactSpan>> = vec![Vec::new(); days];
    for &(started_at, ended_at, impact) in spans {
        let end = ended_at.min(now);
        for i in day_slots(started_at, end, now, days) {
            worst[i] = worst[i].max(Some(impact));
            day_spans[i].push((started_at, end, impact));
        }
    }
    let mut in_window = vec![false; days];
    for &(starts_at, ends_at) in planned {
        for i in day_slots(starts_at, ends_at, now, days) {
            in_window[i] = true;
        }
    }

    let today = now.date_naive();
    let states = (0..days)
        .map(|i| day_state(checked[i], worst[i], in_window[i]))
        .collect();
    let downtime = (0..days)
        .map(|i| {
            if day_spans[i].is_empty() {
                return Downtime::default();
            }
            let day = today - chrono::Days::new((days - 1 - i) as u64);
            let start = day_start_utc(day);
            Downtime::between(
                &day_spans[i],
                start,
                (start + ChronoDuration::days(1)).min(now),
            )
        })
        .collect();
    DayStrip {
        states,
        downtime,
        checked,
    }
}

/// Confirmed incident downtime over wall-clock time, from the first hour the
/// component was probed within the span to `now`. `None` when nothing was
/// probed. A day-count ratio would bill a four-minute outage as a tenth of a
/// ten-day history. Weighted as the day strip weighs it, and a declared outage
/// over the same hours as a monitor-opened one is one stretch of downtime,
/// not two.
fn component_uptime(
    component_ids: &[Uuid],
    presence: &[HistoryDayRow],
    windows: &[PaintWindowRow],
    now: DateTime<Utc>,
    span_days: u32,
) -> HashMap<Uuid, Option<f64>> {
    let span_from = now - ChronoDuration::days(span_days as i64);
    let first_seen = first_seen(presence);
    component_ids
        .iter()
        .map(|id| {
            let pct = first_seen.get(id).map(|seen| {
                let spans: Vec<ImpactSpan> = windows
                    .iter()
                    .filter(|w| w.target_id == *id)
                    .map(|w| w.span(now))
                    .collect();
                uptime_since((*seen).max(span_from), &spans, now)
            });
            (*id, pct)
        })
        .collect()
}

/// The first hour each component was probed in.
fn first_seen(presence: &[HistoryDayRow]) -> HashMap<Uuid, DateTime<Utc>> {
    let mut first_seen: HashMap<Uuid, DateTime<Utc>> = HashMap::new();
    for r in presence.iter().filter(|r| r.day_total > 0) {
        let at = ts_to_datetime(r.first_hour);
        first_seen
            .entry(r.target_id)
            .and_modify(|cur| *cur = (*cur).min(at))
            .or_insert(at);
    }
    first_seen
}

fn uptime_since(from: DateTime<Utc>, spans: &[ImpactSpan], now: DateTime<Utc>) -> f64 {
    let downtime_secs = Downtime::between(spans, from, now).weighted_secs();
    uptime_pct_from_downtime(downtime_secs, (now - from).num_seconds())
}

/// Incidents read for a page, before the page says how each reads on it.
#[derive(Default)]
pub(super) struct LoadedIncidents {
    rows: Vec<IncidentRow>,
    updates: Vec<IncidentUpdateRow>,
}

impl LoadedIncidents {
    pub(super) fn read_on(
        self,
        roster: &PageRoster,
        tr: Tr,
        now: DateTime<Utc>,
    ) -> Vec<PublicIncident> {
        let updates = self.updates;
        self.rows
            .into_iter()
            .map(|r| {
                let component_name = r
                    .target_id
                    .and_then(|t| roster.name(t).map(str::to_owned))
                    .or_else(|| r.kept_component_name.clone())
                    .unwrap_or_default();
                let my_updates: Vec<PublicIncidentUpdate> = updates
                    .iter()
                    .filter(|u| u.incident_id == r.id)
                    .map(|u| PublicIncidentUpdate {
                        posted_at: u.posted_at,
                        phase: IncidentStatusPhase::from_db_str(&u.phase),
                        message: tr.update_message(&u.message, u.generated),
                        generated: u.generated,
                    })
                    .collect();
                let status_phase = my_updates
                    .last()
                    .map(|u| u.phase)
                    .unwrap_or(IncidentStatusPhase::Investigating);
                let severity = IncidentSeverity::from_db_str(&r.severity);
                let reading = roster.reading(
                    &Recorded {
                        target: r.target_id,
                        origin: &r.origin,
                        severity,
                        status_at_start: &r.status_at_start,
                        regions_up: r.regions_up.as_deref(),
                        started_at: r.started_at,
                        ended_at: r.ended_at,
                    },
                    now,
                );
                let title = r
                    .public_title
                    .clone()
                    .unwrap_or_else(|| tr.auto_incident_title(&component_name, reading.opened_in));
                let recovering = r.ended_at.is_none() && r.recovering_since.is_some();
                // A monitor that left the page is not one of its components.
                let monitor = r.target_id.filter(|t| roster.contains(*t));
                PublicIncident {
                    id: r.id,
                    component_id: monitor.filter(|t| roster.hidden(*t).is_none()),
                    monitor,
                    component_name,
                    title,
                    description: PublicIncident::stored_description(r.public_description),
                    started_at: r.started_at,
                    ended_at: r.ended_at,
                    severity,
                    impact: reading.impact,
                    status_phase: status_phase.shown(recovering),
                    updates: my_updates,
                    recovered: Recovered::paired(r.recovered_from, r.recovered_until),
                    paused: Paused::stored(r.paused_from, r.paused_until, r.paused_since),
                    recovering,
                    automatic: r.origin == "monitor",
                    postmortem: None,
                }
            })
            .collect()
    }
}

/// What a page's sections are summed up from: its components' history over
/// the days the strip shows.
struct SectionHistory<'a> {
    presence: &'a [HistoryDayRow],
    /// Incident windows with planned work cut out.
    windows: &'a [PaintWindowRow],
    maintenance: &'a [WindowSpanRow],
    now: DateTime<Utc>,
    days: u32,
}

impl SectionHistory<'_> {
    /// What `rule` made of `members` over the days shown. It is applied to
    /// their own incidents at every instant; an incident an operator
    /// declared is kept apart, to be laid over that at its own impact as the
    /// live state reads it.
    fn rule(&self, rule: GroupRule, members: Vec<Uuid>) -> RuledSection {
        let (now, days) = (self.now, self.days);
        let from = now - ChronoDuration::days(days as i64);
        let mut checked = vec![false; days as usize];
        let mut seen: Option<DateTime<Utc>> = None;
        let mut declared: Vec<ImpactSpan> = Vec::new();
        let mut card: Vec<CardMember> = Vec::new();
        for id in &members {
            let days_checked = self
                .presence
                .iter()
                .filter(|r| r.target_id == *id && r.day_total > 0);
            let mut counts_from: Option<DateTime<Utc>> = None;
            for r in days_checked {
                let day = ts_to_datetime(r.day);
                if let Some(i) = days_ago_index(day.date_naive(), now, days) {
                    checked[i] = true;
                    counts_from = Some(counts_from.map_or(day, |cur| cur.min(day)));
                }
                let hour = ts_to_datetime(r.first_hour);
                seen = Some(seen.map_or(hour, |cur| cur.min(hour)));
            }
            let own = self.windows.iter().filter(|w| w.target_id == *id);
            declared.extend(own.filter(|w| !w.automatic()).map(|w| w.span(now)));
            card.push(card_member(
                *id,
                counts_from,
                self.windows,
                self.maintenance,
                now,
            ));
        }
        RuledSection {
            history: card_history(rule, &card, from, now),
            members,
            declared,
            checked,
            seen,
            from,
            now,
        }
    }
}

/// One member as a card counts it: from `counts_from` on, by its own
/// incidents in `windows` and out of the count through its planned work.
fn card_member(
    id: Uuid,
    counts_from: Option<DateTime<Utc>>,
    windows: &[PaintWindowRow],
    maintenance: &[WindowSpanRow],
    now: DateTime<Utc>,
) -> CardMember {
    CardMember {
        counts_from,
        outages: windows
            .iter()
            .filter(|w| w.target_id == id && w.automatic())
            .map(|w| w.span(now))
            .collect(),
        maintenance: maintenance
            .iter()
            .filter(|w| w.target_id == id)
            .map(|w| (w.starts_at, w.ends_at))
            .collect(),
    }
}

/// Where the members' record has the outage of a section under a rule of its
/// own begin, if it reaches now, and its last one end, for whoever tells the
/// page's subscribers about it.
struct Crossing {
    /// The section's place among the page's sections.
    at: usize,
    section: Uuid,
    began: Option<DateTime<Utc>>,
    ended: Option<DateTime<Utc>>,
}

/// A section's members under its rule over the days the strip shows.
struct RuledSection {
    history: CardHistory,
    members: Vec<Uuid>,
    /// Declared incidents on its members, at their own impact.
    declared: Vec<ImpactSpan>,
    /// Whether any member was checked each day.
    checked: Vec<bool>,
    /// The first hour any member was probed in.
    seen: Option<DateTime<Utc>>,
    from: DateTime<Utc>,
    now: DateTime<Utc>,
}

impl RuledSection {
    /// The section as one component, in `state` now.
    fn summary(self, section: Uuid, state: SectionState) -> PublicGroupSummary {
        let mut spans = self.history.impacts;
        spans.extend(self.declared);
        let uptime_pct = self
            .seen
            .map(|seen| uptime_since(seen.max(self.from), &spans, self.now));
        let strip = day_strip(self.checked, &spans, &self.history.planned, self.now);
        PublicGroupSummary {
            id: section,
            members: self.members,
            current_status: card_status(state),
            history: strip.states,
            downtime: strip.downtime,
            checked: strip.checked,
            uptime_pct,
        }
    }
}

/// A section's state in a component's words, for its card.
fn card_status(state: SectionState) -> PublicComponentStatus {
    match state.status {
        OverallState::MajorOutage => PublicComponentStatus::MajorOutage,
        OverallState::PartialOutage => PublicComponentStatus::PartialOutage,
        OverallState::MinorDisruption => PublicComponentStatus::Degraded,
        OverallState::Maintenance => PublicComponentStatus::Maintenance,
        // Back up, or never yet checked: the heading's own state says which.
        OverallState::Recovering | OverallState::Operational => match state.automatic {
            PublicComponentStatus::NoData => PublicComponentStatus::NoData,
            _ => PublicComponentStatus::Operational,
        },
    }
}

/// The stretches a day's popover can link to, leaving out one of a monitor a
/// running window dropped and has not taken back, which the archive lists
/// only once the window ends.
fn popover_windows(
    spans: &[WindowSpanRow],
    now: DateTime<Utc>,
) -> impl Iterator<Item = &WindowSpanRow> {
    spans.iter().filter(move |w| {
        !w.departed
            || w.window_ends_at <= now
            || spans
                .iter()
                .any(|live| !live.departed && live.id == w.id && live.target_id == w.target_id)
    })
}

/// The incident windows with every stretch inside a maintenance window on
/// the same component cut out. An open incident is cut up to `now`.
fn outside_maintenance(
    windows: &[PaintWindowRow],
    maintenance: &[WindowSpanRow],
    now: DateTime<Utc>,
) -> Vec<PaintWindowRow> {
    let mut holes: HashMap<Uuid, Vec<Stretch>> = HashMap::new();
    for m in maintenance {
        holes
            .entry(m.target_id)
            .or_default()
            .push((m.starts_at, m.ends_at));
    }
    for h in holes.values_mut() {
        h.sort();
    }
    windows
        .iter()
        .flat_map(|w| {
            let Some(h) = holes.get(&w.target_id) else {
                return vec![w.clone()];
            };
            minus(w.started_at, w.ended_at.unwrap_or(now), h)
                .into_iter()
                .map(|(started_at, ended_at)| PaintWindowRow {
                    started_at,
                    ended_at: Some(ended_at),
                    ..w.clone()
                })
                .collect()
        })
        .collect()
}

/// `[start, end)` without the `holes`, which are sorted by start and may overlap.
fn minus(start: DateTime<Utc>, end: DateTime<Utc>, holes: &[Stretch]) -> Vec<Stretch> {
    let mut parts = Vec::new();
    let mut from = start;
    for &(hole_start, hole_end) in holes {
        if hole_start >= end {
            break;
        }
        if hole_end <= from {
            continue;
        }
        if hole_start > from {
            parts.push((from, hole_start));
        }
        from = from.max(hole_end);
    }
    if from < end {
        parts.push((from, end));
    }
    parts
}

// ── PG row types ────────────────────────────────────────────────────────────

#[derive(FromRow)]
struct PageComponentRow {
    target_id: Uuid,
    monitor_name: String,
    public_name: Option<String>,
    public_description: Option<String>,
    public_group: Option<String>,
    section_id: Option<Uuid>,
    section_heading: Option<String>,
    down_rule: Option<String>,
    down_count: Option<i32>,
    member_display: Option<String>,
    counts: bool,
    share_token_enc: Option<String>,
}

#[derive(FromRow)]
struct MaintenanceRow {
    id: Uuid,
    title: String,
    description: Option<String>,
    starts_at: DateTime<Utc>,
    ends_at: DateTime<Utc>,
    component_ids: Vec<Uuid>,
}

#[derive(FromRow)]
pub(super) struct IncidentRow {
    pub(super) id: Uuid,
    target_id: Option<Uuid>,
    pub(super) started_at: DateTime<Utc>,
    ended_at: Option<DateTime<Utc>>,
    severity: String,
    status_at_start: String,
    origin: String,
    regions_up: Option<Vec<String>>,
    recovered_from: Vec<DateTime<Utc>>,
    recovered_until: Vec<DateTime<Utc>>,
    paused_from: Vec<DateTime<Utc>>,
    paused_until: Vec<DateTime<Utc>>,
    paused_since: Option<DateTime<Utc>>,
    recovering_since: Option<DateTime<Utc>>,
    public_title: Option<String>,
    public_description: Option<String>,
    kept_component_name: Option<String>,
}

#[derive(FromRow)]
struct MarkerWindowRow {
    id: Uuid,
    target_id: Uuid,
    public_title: Option<String>,
    status_at_start: String,
    origin: String,
    started_at: DateTime<Utc>,
    ended_at: Option<DateTime<Utc>>,
}

#[derive(FromRow, Clone)]
struct PaintWindowRow {
    target_id: Uuid,
    status_at_start: String,
    severity: String,
    origin: String,
    regions_up: Option<Vec<String>>,
    started_at: DateTime<Utc>,
    ended_at: Option<DateTime<Utc>>,
    /// The incident is still down, which sets the component's current state.
    /// Kept apart from `ended_at`: a pause ends the downtime, not the incident.
    ongoing: bool,
    recovered_from: Vec<DateTime<Utc>>,
    recovered_until: Vec<DateTime<Utc>>,
    paused_from: Vec<DateTime<Utc>>,
    paused_until: Vec<DateTime<Utc>>,
    paused_since: Option<DateTime<Utc>>,
}

impl PaintWindowRow {
    /// The stretches of it the component was down, one window each. The
    /// windows carry no stretches of their own: the split has used them.
    fn split(mut self) -> Vec<Self> {
        let recovered = Recovered::paired(
            std::mem::take(&mut self.recovered_from),
            std::mem::take(&mut self.recovered_until),
        );
        let paused = Paused::stored(
            std::mem::take(&mut self.paused_from),
            std::mem::take(&mut self.paused_until),
            self.paused_since.take(),
        );
        outage_parts(self.started_at, self.ended_at, &recovered, &paused)
            .into_iter()
            .map(|(started_at, ended_at)| Self {
                started_at,
                ended_at,
                ..self.clone()
            })
            .collect()
    }

    fn impact(&self) -> IncidentImpact {
        stored_incident_impact(
            &self.origin,
            IncidentSeverity::from_db_str(&self.severity),
            &self.status_at_start,
            self.regions_up.as_deref(),
        )
    }

    /// The stretch it painted, one still open running to `now`.
    fn span(&self, now: DateTime<Utc>) -> ImpactSpan {
        (self.started_at, self.ended_at.unwrap_or(now), self.impact())
    }

    /// Opened by the component's own checks, not declared by an operator.
    fn automatic(&self) -> bool {
        self.origin == "monitor"
    }
}

#[derive(FromRow)]
struct WindowSpanRow {
    id: Uuid,
    title: String,
    target_id: Uuid,
    starts_at: DateTime<Utc>,
    ends_at: DateTime<Utc>,
    /// A stretch the monitor spent in the window before the window dropped it.
    departed: bool,
    /// The window's own times; `starts_at` and `ends_at` are the stretch's.
    window_starts_at: DateTime<Utc>,
    window_ends_at: DateTime<Utc>,
}

#[derive(FromRow)]
struct IncidentUpdateRow {
    incident_id: Uuid,
    posted_at: DateTime<Utc>,
    phase: String,
    message: String,
    generated: bool,
}

// ── CH row types ────────────────────────────────────────────────────────────

#[derive(Row, Deserialize)]
struct HistoryDayRow {
    #[serde(with = "clickhouse::serde::uuid")]
    target_id: Uuid,
    day: i64, // DateTime in seconds; ClickHouse `toStartOfDay` returns DateTime
    day_total: u64,
    /// First hour bucket with checks that day, in seconds.
    first_hour: i64,
}

// ── helpers ─────────────────────────────────────────────────────────────────

/// Cap popover title length so a runaway tenant can't blow up the inline strip
/// JSON. Snaps to the last char-boundary at or before the cap.
fn truncate_title(mut s: String) -> String {
    const MAX: usize = 140;
    if s.len() <= MAX {
        return s;
    }
    let mut end = MAX;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    s.push('…');
    s
}

fn ts_to_datetime(secs: i64) -> DateTime<Utc> {
    chrono::DateTime::<Utc>::from_timestamp(secs, 0).unwrap_or_else(Utc::now)
}

fn day_start_utc(day: chrono::NaiveDate) -> DateTime<Utc> {
    day.and_hms_opt(0, 0, 0)
        .expect("midnight is valid for every date")
        .and_utc()
}

/// Maps a calendar day to its slot in the `history_days`-long oldest-first
/// strip. Returns `None` when the day falls outside the window.
fn days_ago_index(day: chrono::NaiveDate, now: DateTime<Utc>, history_days: u32) -> Option<usize> {
    let today = now.date_naive();
    let diff = (today - day).num_days();
    if diff < 0 || diff >= history_days as i64 {
        return None;
    }
    // Oldest first: idx 0 = oldest day, idx = history_days - 1 = today.
    Some((history_days as i64 - 1 - diff) as usize)
}

fn pad_or_truncate(mut v: Vec<DayState>, len: usize) -> Vec<DayState> {
    if v.len() == len {
        return v;
    }
    if v.len() > len {
        let extra = v.len() - len;
        v.drain(..extra);
        return v;
    }
    let pad = len - v.len();
    let mut out = Vec::with_capacity(len);
    out.extend(std::iter::repeat_n(DayState::NoData, pad));
    out.extend(v);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn days_ago_index_today_is_last_slot() {
        let now = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
        assert_eq!(days_ago_index(now.date_naive(), now, 90), Some(89));
    }

    #[test]
    fn days_ago_index_oldest_in_window_is_first_slot() {
        let now = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
        let oldest = (now - ChronoDuration::days(89)).date_naive();
        assert_eq!(days_ago_index(oldest, now, 90), Some(0));
    }

    #[test]
    fn days_ago_index_out_of_window_returns_none() {
        let now = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
        let too_old = (now - ChronoDuration::days(90)).date_naive();
        assert!(days_ago_index(too_old, now, 90).is_none());
        let future = (now + ChronoDuration::days(1)).date_naive();
        assert!(days_ago_index(future, now, 90).is_none());
    }

    #[test]
    fn pad_or_truncate_pads_with_no_data_at_start() {
        let v = vec![DayState::Operational; 3];
        let out = pad_or_truncate(v, 5);
        assert_eq!(out.len(), 5);
        assert_eq!(out[0], DayState::NoData);
        assert_eq!(out[4], DayState::Operational);
    }

    #[test]
    fn pad_or_truncate_truncates_from_front() {
        let mut v = vec![DayState::NoData; 5];
        v.push(DayState::Operational);
        v.push(DayState::MajorOutage);
        let out = pad_or_truncate(v, 3);
        assert_eq!(out.len(), 3);
        assert_eq!(out[2], DayState::MajorOutage);
    }

    fn window(
        target_id: Uuid,
        origin: &str,
        severity: &str,
        status: &str,
        regions_up: Option<Vec<String>>,
        started_at: DateTime<Utc>,
        ended_at: Option<DateTime<Utc>>,
    ) -> PaintWindowRow {
        PaintWindowRow {
            target_id,
            status_at_start: status.into(),
            severity: severity.into(),
            origin: origin.into(),
            regions_up,
            started_at,
            ended_at,
            ongoing: ended_at.is_none(),
            recovered_from: Vec::new(),
            recovered_until: Vec::new(),
            paused_from: Vec::new(),
            paused_until: Vec::new(),
            paused_since: None,
        }
    }

    fn presence_row(target_id: Uuid, at: DateTime<Utc>) -> HistoryDayRow {
        HistoryDayRow {
            target_id,
            day: day_start_utc(at.date_naive()).timestamp(),
            day_total: 1,
            first_hour: at.timestamp() / 3600 * 3600,
        }
    }

    #[test]
    fn manual_incident_impact_follows_severity() {
        let t = Uuid::nil();
        let now = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
        for (severity, expected) in [
            ("minor", IncidentImpact::Degraded),
            ("major", IncidentImpact::PartialOutage),
            ("critical", IncidentImpact::MajorOutage),
        ] {
            let w = window(t, "manual", severity, "down", None, now, None);
            assert_eq!(w.impact(), expected, "severity {severity}");
        }
    }

    #[test]
    fn auto_incident_impact_ignores_severity_column() {
        let t = Uuid::nil();
        let now = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
        let partial = window(
            t,
            "monitor",
            "major",
            "down",
            Some(vec!["eu".into()]),
            now,
            None,
        );
        assert_eq!(partial.impact(), IncidentImpact::PartialOutage);
        let total = window(t, "monitor", "minor", "down", Some(vec![]), now, None);
        assert_eq!(total.impact(), IncidentImpact::MajorOutage);
        let degraded = window(t, "monitor", "critical", "degraded", None, now, None);
        assert_eq!(degraded.impact(), IncidentImpact::Degraded);
    }

    fn span(target_id: Uuid, starts_at: DateTime<Utc>, ends_at: DateTime<Utc>) -> WindowSpanRow {
        WindowSpanRow {
            id: Uuid::now_v7(),
            title: "Database upgrade".into(),
            target_id,
            starts_at,
            ends_at,
            departed: false,
            window_starts_at: starts_at,
            window_ends_at: ends_at,
        }
    }

    #[test]
    fn minus_cuts_overlapping_holes_out_of_a_stretch() {
        let t0 = Utc.with_ymd_and_hms(2026, 10, 9, 22, 0, 0).unwrap();
        let m = |mins: i64| t0 + ChronoDuration::minutes(mins);
        assert_eq!(minus(m(0), m(60), &[]), [(m(0), m(60))]);
        assert_eq!(
            minus(
                m(0),
                m(60),
                &[(m(10), m(20)), (m(15), m(30)), (m(50), m(90))]
            ),
            [(m(0), m(10)), (m(30), m(50))]
        );
        assert!(minus(m(10), m(20), &[(m(0), m(60))]).is_empty());
        assert_eq!(minus(m(0), m(60), &[(m(-30), m(5))]), [(m(5), m(60))]);
    }

    #[test]
    fn an_outage_inside_a_window_paints_maintenance_and_costs_no_uptime() {
        let t = Uuid::now_v7();
        let other = Uuid::now_v7();
        let now = Utc.with_ymd_and_hms(2026, 10, 15, 12, 0, 0).unwrap();
        let starts = Utc.with_ymd_and_hms(2026, 10, 13, 21, 0, 0).unwrap();
        let ends = starts + ChronoDuration::hours(1);
        let inside = window(
            t,
            "monitor",
            "major",
            "down",
            None,
            starts + ChronoDuration::minutes(10),
            Some(starts + ChronoDuration::minutes(25)),
        );
        let past_the_end = window(
            other,
            "monitor",
            "major",
            "down",
            None,
            ends - ChronoDuration::minutes(5),
            Some(ends + ChronoDuration::minutes(10)),
        );
        let planned = [span(t, starts, ends), span(other, starts, ends)];
        let presence = [
            presence_row(t, starts),
            presence_row(t, now),
            presence_row(other, starts),
            presence_row(other, now),
        ];
        let paint = [inside, past_the_end];
        let unplanned = outside_maintenance(&paint, &planned, now);
        let strips = paint_strips(&[t, other], &presence, &unplanned, &planned, now, 90);

        assert_eq!(strips[&t].states[87], DayState::Maintenance);
        assert_eq!(strips[&t].downtime[87], Downtime::default());
        assert_eq!(strips[&t].states[89], DayState::Operational);
        assert_eq!(
            strips[&other].states[87],
            DayState::MajorOutage,
            "the ten minutes after the window still count"
        );
        assert_eq!(strips[&other].downtime[87].major_secs, 10 * 60);

        let uptime = component_uptime(&[t, other], &presence, &unplanned, now, 90);
        assert_eq!(uptime[&t], Some(100.0));
        assert!(uptime[&other].is_some_and(|pct| pct < 100.0));
    }

    #[test]
    fn a_window_is_no_evidence_of_health() {
        let t = Uuid::now_v7();
        let now = Utc.with_ymd_and_hms(2026, 10, 15, 12, 0, 0).unwrap();
        let starts = Utc.with_ymd_and_hms(2026, 10, 9, 22, 0, 0).unwrap();
        let planned = [span(t, starts, starts + ChronoDuration::hours(1))];
        let strips = paint_strips(&[t], &[], &[], &planned, now, 90);
        assert_eq!(strips[&t].states[83], DayState::Maintenance);
        assert!(
            !strips[&t].checked.contains(&true),
            "never probed stays No data"
        );
        let probed = paint_strips(&[t], &[presence_row(t, now)], &[], &planned, now, 90);
        assert!(probed[&t].checked[89]);
    }

    #[test]
    fn a_window_paints_every_day_it_touched_and_no_other_component() {
        let t = Uuid::now_v7();
        let bystander = Uuid::now_v7();
        let now = Utc.with_ymd_and_hms(2026, 10, 15, 12, 0, 0).unwrap();
        let starts = Utc.with_ymd_and_hms(2026, 10, 9, 22, 0, 0).unwrap();
        let planned = [span(t, starts, starts + ChronoDuration::hours(3))];
        let strips = paint_strips(&[t, bystander], &[], &[], &planned, now, 90);
        assert_eq!(strips[&t].states[83], DayState::Maintenance, "9 Oct");
        assert_eq!(strips[&t].states[84], DayState::Maintenance, "10 Oct");
        assert_eq!(strips[&t].states[85], DayState::NoData);
        assert_eq!(strips[&bystander].states[83], DayState::NoData);
    }

    #[test]
    fn paint_ends_exactly_at_midnight_excludes_that_day() {
        let t = Uuid::now_v7();
        let now = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
        let midnight = Utc.with_ymd_and_hms(2026, 5, 13, 0, 0, 0).unwrap();
        let w = window(
            t,
            "monitor",
            "major",
            "down",
            None,
            midnight - ChronoDuration::hours(3),
            Some(midnight),
        );
        let presence = [
            presence_row(t, now),
            presence_row(t, midnight - ChronoDuration::hours(3)),
        ];
        let strips = paint_strips(&[t], &presence, &[w], &[], now, 90);
        let strip = &strips[&t].states;
        // Yesterday (the incident's real day) painted, today untouched.
        assert_eq!(strip[88], DayState::MajorOutage);
        assert_eq!(strip[89], DayState::Operational);
    }

    #[test]
    fn each_day_carries_the_time_it_spent_down() {
        // A four-minute total outage before midnight and a two-hour partial
        // one that runs across it: each day gets only its own share.
        let t = Uuid::now_v7();
        let now = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
        let midnight = Utc.with_ymd_and_hms(2026, 5, 13, 0, 0, 0).unwrap();
        let blip = window(
            t,
            "monitor",
            "major",
            "down",
            None,
            midnight - ChronoDuration::hours(5),
            Some(midnight - ChronoDuration::hours(5) + ChronoDuration::minutes(4)),
        );
        let partial = window(
            t,
            "monitor",
            "major",
            "down",
            Some(vec!["eu".into()]),
            midnight - ChronoDuration::minutes(30),
            Some(midnight + ChronoDuration::minutes(90)),
        );
        let strips = paint_strips(&[t], &[], &[blip, partial], &[], now, 90);
        let strip = &strips[&t];
        assert_eq!(strip.downtime[88].major_secs, 240);
        assert_eq!(strip.downtime[88].partial_secs, 30 * 60);
        assert_eq!(strip.downtime[89].partial_secs, 90 * 60);
        assert_eq!(strip.downtime[89].major_secs, 0);
        assert_eq!(strip.downtime[87], Downtime::default());
    }

    #[test]
    fn an_open_incident_counts_until_now() {
        let t = Uuid::now_v7();
        let now = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
        let open = window(
            t,
            "monitor",
            "major",
            "down",
            None,
            now - ChronoDuration::minutes(25),
            None,
        );
        let strips = paint_strips(&[t], &[], &[open], &[], now, 90);
        assert_eq!(strips[&t].downtime[89].major_secs, 25 * 60);
    }

    #[test]
    fn uptime_is_downtime_over_probed_time_not_a_day_count() {
        let t = Uuid::now_v7();
        let now = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
        // Ten days of checks, one four-minute outage.
        let presence: Vec<HistoryDayRow> = (0..10)
            .map(|d| presence_row(t, now - ChronoDuration::days(d)))
            .collect();
        let outage_start = now - ChronoDuration::days(3);
        let w = window(
            t,
            "monitor",
            "major",
            "down",
            None,
            outage_start,
            Some(outage_start + ChronoDuration::minutes(4)),
        );
        let pct = component_uptime(&[t], &presence, &[w], now, 90)[&t].expect("probed");
        assert!((99.96..99.98).contains(&pct), "{pct}");

        let silent = Uuid::now_v7();
        assert_eq!(
            component_uptime(&[silent], &[], &[], now, 90)[&silent],
            None
        );
    }

    #[test]
    fn uptime_merges_a_declared_outage_over_a_measured_one() {
        let t = Uuid::now_v7();
        let now = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
        let presence = [presence_row(t, now - ChronoDuration::days(1))];
        let start = now - ChronoDuration::hours(12);
        let measured = window(t, "monitor", "major", "down", None, start, Some(now));
        let declared = window(
            t,
            "manual",
            "critical",
            "down",
            None,
            start - ChronoDuration::hours(1),
            Some(now - ChronoDuration::hours(6)),
        );
        let pct =
            component_uptime(&[t], &presence, &[measured, declared], now, 90)[&t].expect("probed");
        // Thirteen hours down out of twenty-four, counted once.
        assert!((45.0..46.0).contains(&pct), "{pct}");
    }

    #[test]
    fn a_stretch_back_up_inside_an_incident_is_neither_down_nor_painted() {
        let t = Uuid::now_v7();
        let now = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
        let presence = [presence_row(t, now - ChronoDuration::days(1))];
        let mut w = window(
            t,
            "monitor",
            "major",
            "down",
            None,
            now - ChronoDuration::hours(12),
            Some(now - ChronoDuration::hours(6)),
        );
        w.recovered_from = vec![now - ChronoDuration::hours(11)];
        w.recovered_until = vec![now - ChronoDuration::hours(7)];
        let parts = w.split();
        assert_eq!(parts.len(), 2);
        assert!(parts.iter().all(|p| p.recovered_from.is_empty()));
        let pct = component_uptime(&[t], &presence, &parts, now, 90)[&t].expect("probed");
        // Two hours down out of twenty-four, not six.
        assert!((91.6..91.7).contains(&pct), "{pct}");
    }

    #[test]
    fn uptime_weighs_a_partial_outage_and_ignores_degraded_performance() {
        let t = Uuid::now_v7();
        let now = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
        let presence = [presence_row(t, now - ChronoDuration::days(1))];
        let partial = window(
            t,
            "monitor",
            "major",
            "down",
            Some(vec!["eu-helsinki".into()]),
            now - ChronoDuration::hours(10),
            Some(now),
        );
        let slow = window(
            t,
            "monitor",
            "major",
            "degraded",
            None,
            now - ChronoDuration::hours(20),
            Some(now - ChronoDuration::hours(12)),
        );
        let pct = component_uptime(&[t], &presence, &[partial, slow], now, 90)[&t].expect("probed");
        // Ten hours of partial outage count as three of twenty-four.
        assert!((87.4..87.6).contains(&pct), "{pct}");
    }

    #[test]
    fn uptime_counts_an_open_incident_up_to_now_and_clips_to_the_span() {
        let t = Uuid::now_v7();
        let now = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
        let presence = [presence_row(t, now - ChronoDuration::days(200))];
        let w = window(
            t,
            "monitor",
            "major",
            "down",
            None,
            now - ChronoDuration::days(200),
            None,
        );
        let pct = component_uptime(&[t], &presence, &[w], now, 90)[&t].expect("probed");
        assert_eq!(pct, 0.0, "down for the whole span");
    }

    #[test]
    fn paint_open_incident_wins_over_missing_checks() {
        let t = Uuid::now_v7();
        let now = Utc.with_ymd_and_hms(2026, 5, 13, 12, 0, 0).unwrap();
        let w = window(
            t,
            "monitor",
            "major",
            "down",
            None,
            now - ChronoDuration::hours(1),
            None,
        );
        let strips = paint_strips(&[t], &[], &[w], &[], now, 90);
        let strip = &strips[&t].states;
        assert_eq!(
            strip[89],
            DayState::MajorOutage,
            "incident paints without checks"
        );
        assert_eq!(strip[0], DayState::NoData, "silent day stays NoData");
    }
}
