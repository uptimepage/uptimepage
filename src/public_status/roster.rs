//! Who is on a page and how each reads there. A member of a section that
//! hides its members is not a component of the page: it goes by the section's
//! heading, and an incident its own checks opened reads as the section did
//! while the incident was open, so a list never says outage under a card that
//! says degraded.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::domain::{
    GroupRule, ImpactSpan, IncidentImpact, IncidentSeverity, stored_incident_impact,
};

/// A section that hides its members, and what its rule made of them.
#[derive(Debug, Clone)]
pub struct HiddenSection {
    pub id: Uuid,
    pub rule: GroupRule,
    pub members: Vec<Uuid>,
    /// The stretches the rule had the section degraded or in outage, from
    /// `since` on.
    ruled: Vec<ImpactSpan>,
    pub since: DateTime<Utc>,
}

impl HiddenSection {
    /// The worst state the rule gave the section over `[from, until)`, never
    /// below degraded: an incident was open on one of its members.
    fn worst(&self, from: DateTime<Utc>, until: DateTime<Utc>) -> IncidentImpact {
        self.ruled
            .iter()
            .filter(|(start, end, _)| *start < until && from < *end)
            .map(|(_, _, impact)| *impact)
            .max()
            .unwrap_or(IncidentImpact::Degraded)
            .max(IncidentImpact::Degraded)
    }
}

/// A section whose group goes by a rule other than the default, as the page
/// reads it now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuleState {
    pub section: Uuid,
    /// In outage by its rule, before anything an operator declared.
    pub outage: bool,
    /// When the members' record has that outage begin, or the last one end.
    pub edge: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default)]
pub struct PageRoster {
    /// In page order.
    ids: Vec<Uuid>,
    names: HashMap<Uuid, String>,
    hidden: HashMap<Uuid, usize>,
    sections: Vec<HiddenSection>,
    rule_states: Vec<RuleState>,
}

impl PageRoster {
    /// Adds a monitor under the name it goes by on the page.
    pub fn add(&mut self, id: Uuid, name: String) {
        self.ids.push(id);
        self.names.insert(id, name);
    }

    /// Adds a monitor its section hides. It goes by the section's `heading`,
    /// and nothing is known of the section before `since`.
    pub fn add_hidden(
        &mut self,
        id: Uuid,
        section: Uuid,
        rule: GroupRule,
        heading: &str,
        since: DateTime<Utc>,
    ) {
        self.add(id, heading.to_owned());
        let at = match self.sections.iter().position(|s| s.id == section) {
            Some(at) => at,
            None => {
                self.sections.push(HiddenSection {
                    id: section,
                    rule,
                    members: Vec::new(),
                    ruled: Vec::new(),
                    since,
                });
                self.sections.len() - 1
            }
        };
        self.sections[at].members.push(id);
        self.hidden.insert(id, at);
    }

    /// Every monitor on the page, hidden members included, in page order.
    pub fn ids(&self) -> &[Uuid] {
        &self.ids
    }

    pub fn contains(&self, id: Uuid) -> bool {
        self.names.contains_key(&id)
    }

    pub fn name(&self, id: Uuid) -> Option<&str> {
        self.names.get(&id).map(String::as_str)
    }

    /// The section hiding `id`, when one does.
    pub fn hidden(&self, id: Uuid) -> Option<&HiddenSection> {
        self.hidden.get(&id).map(|at| &self.sections[*at])
    }

    /// Records what `section`'s rule made of its members from `since` on.
    pub fn rule(&mut self, section: Uuid, ruled: Vec<ImpactSpan>, since: DateTime<Utc>) {
        if let Some(s) = self.sections.iter_mut().find(|s| s.id == section) {
            s.ruled = ruled;
            s.since = since;
        }
    }

    pub fn watch(&mut self, state: RuleState) {
        self.rule_states.push(state);
    }

    /// The sections that go by a rule other than the default.
    pub fn rule_states(&self) -> &[RuleState] {
        &self.rule_states
    }

    /// The names `touched` go by, in page order, a hidden section's heading
    /// once however many of its members are among them.
    pub fn names_of(&self, touched: &[Uuid]) -> Vec<String> {
        let touched: HashSet<&Uuid> = touched.iter().collect();
        let mut named: HashSet<usize> = HashSet::new();
        self.ids
            .iter()
            .filter(|id| touched.contains(id))
            .filter(|id| self.hidden.get(id).is_none_or(|at| named.insert(*at)))
            .filter_map(|id| self.names.get(id).cloned())
            .collect()
    }

    /// The state an incident reads in on the page when that is its section's
    /// and not its own: one a hidden member's own checks opened (`automatic`)
    /// reads as the section did while it was open.
    pub fn ruled_impact(
        &self,
        target: Option<Uuid>,
        automatic: bool,
        started_at: DateTime<Utc>,
        ended_at: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Option<IncidentImpact> {
        let section = target
            .filter(|_| automatic)
            .and_then(|id| self.hidden(id))?;
        Some(section.worst(started_at, ended_at.unwrap_or(now)))
    }

    /// How an incident reads on the page.
    pub fn reading<'a>(&self, incident: &Recorded<'a>, now: DateTime<Utc>) -> Reading<'a> {
        let ruled = self.ruled_impact(
            incident.target,
            incident.origin == "monitor",
            incident.started_at,
            incident.ended_at,
            now,
        );
        Reading {
            impact: ruled.unwrap_or_else(|| {
                stored_incident_impact(
                    incident.origin,
                    incident.severity,
                    incident.status_at_start,
                    incident.regions_up,
                )
            }),
            opened_in: match ruled {
                Some(ruled) => opened_in(ruled),
                None => incident.status_at_start,
            },
        }
    }
}

/// An incident as its own record states it.
#[derive(Debug, Clone, Copy)]
pub struct Recorded<'a> {
    pub target: Option<Uuid>,
    pub origin: &'a str,
    pub severity: IncidentSeverity,
    pub status_at_start: &'a str,
    pub regions_up: Option<&'a [String]>,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
}

/// How an incident reads on a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reading<'a> {
    pub impact: IncidentImpact,
    /// The status a generated title says it opened in.
    pub opened_in: &'a str,
}

/// What a generated title says an incident opened in, when the incident reads
/// by its section's state: the title and the impact beside it agree.
pub fn opened_in(ruled: IncidentImpact) -> &'static str {
    match ruled {
        IncidentImpact::Degraded => "degraded",
        IncidentImpact::PartialOutage | IncidentImpact::MajorOutage => "down",
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn at(hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 20, hour, 0, 0).unwrap()
    }

    fn roster() -> (PageRoster, [Uuid; 3]) {
        let ids = [Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3)];
        let section = Uuid::from_u128(9);
        let mut roster = PageRoster::default();
        roster.add(ids[0], "Website".into());
        for member in &ids[1..] {
            roster.add_hidden(*member, section, GroupRule::default(), "DNS", at(0));
        }
        roster.rule(
            section,
            vec![
                (at(1), at(3), IncidentImpact::Degraded),
                (at(3), at(4), IncidentImpact::MajorOutage),
            ],
            at(0),
        );
        (roster, ids)
    }

    #[test]
    fn a_hidden_member_goes_by_its_heading_once() {
        let (roster, ids) = roster();
        assert_eq!(roster.ids(), ids);
        assert_eq!(roster.name(ids[2]), Some("DNS"));
        assert_eq!(
            roster.names_of(&[ids[2], ids[0], ids[1]]),
            ["Website", "DNS"]
        );
        assert!(roster.hidden(ids[0]).is_none());
    }

    #[test]
    fn a_hidden_members_incident_reads_as_its_section_did() {
        let (roster, ids) = roster();
        let read = |member: Uuid, from, until: Option<u32>| {
            roster.ruled_impact(Some(member), true, at(from), until.map(at), at(9))
        };
        assert_eq!(read(ids[1], 1, Some(2)), Some(IncidentImpact::Degraded));
        assert_eq!(read(ids[1], 2, Some(4)), Some(IncidentImpact::MajorOutage));
        assert_eq!(read(ids[2], 3, None), Some(IncidentImpact::MajorOutage));
        assert_eq!(
            read(ids[2], 6, Some(7)),
            Some(IncidentImpact::Degraded),
            "never below degraded"
        );
        assert_eq!(opened_in(IncidentImpact::Degraded), "degraded");
        assert_eq!(opened_in(IncidentImpact::MajorOutage), "down");
    }

    #[test]
    fn a_shown_component_and_a_declared_incident_keep_their_own() {
        let (roster, ids) = roster();
        assert_eq!(
            roster.ruled_impact(Some(ids[0]), true, at(1), Some(at(2)), at(9)),
            None
        );
        assert_eq!(
            roster.ruled_impact(Some(ids[1]), false, at(1), Some(at(2)), at(9)),
            None
        );
        assert_eq!(roster.ruled_impact(None, false, at(1), None, at(9)), None);
    }

    #[test]
    fn a_reading_keeps_the_record_unless_the_section_rules() {
        let (roster, ids) = roster();
        let record = |target| Recorded {
            target: Some(target),
            origin: "monitor",
            severity: IncidentSeverity::Major,
            status_at_start: "down",
            regions_up: None,
            started_at: at(1),
            ended_at: Some(at(2)),
        };
        assert_eq!(
            roster.reading(&record(ids[0]), at(9)),
            Reading {
                impact: IncidentImpact::MajorOutage,
                opened_in: "down",
            }
        );
        assert_eq!(
            roster.reading(&record(ids[1]), at(9)),
            Reading {
                impact: IncidentImpact::Degraded,
                opened_in: "degraded",
            }
        );
    }
}
