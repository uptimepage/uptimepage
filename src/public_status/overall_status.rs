//! Pure status-mapping rules for the public status page.
//!
//! Every classifier derives from *confirmed* incidents — the incident
//! writer's per-region consecutive-failure gate plus region quorum — never
//! from raw check samples. A single failed probe from one region must not
//! repaint a public page; raw samples stay on the operator's region drawer.
//!
//! Independent classifiers:
//!  * [`component_status`] — worst open impact + active maintenance
//!    → [`PublicComponentStatus`].
//!  * [`overall_state`] — component statuses → their combined [`OverallState`].
//!  * [`headline`] — that state plus the active incident cards (the banner).
//!  * [`section_status`] — a monitor group's members → the group's state by
//!    its rule.
//!  * [`page_states`] — every section by its rule, and the banner reading each
//!    section as one component.
//!  * [`day_state`] — worst incident impact overlapping one day + whether the
//!    day had checks at all → [`DayState`] cell on the daily history strip.
//!  * [`day_tone`] — a day's state + its downtime → the colour its cell takes.
//!
//! Each is a referentially-transparent function so the truth tables can be
//! exhaustively unit-tested below.

pub use crate::domain::IncidentImpact;

use uuid::Uuid;

use crate::domain::{
    DayState, Downtime, GroupRule, MemberCounts, OverallState, OverallStatus,
    PublicComponentStatus, PublicIncident,
};
use crate::i18n::Tr;

/// Component status from the worst impact among its open incidents.
/// Maintenance dominates over any failure signal. An incident is positive
/// evidence and paints even with nothing recorded, matching [`day_state`], so
/// only a component with neither reaches `NoData`.
pub fn component_status(
    worst: Option<IncidentImpact>,
    maintenance_active: bool,
    has_evidence: bool,
) -> PublicComponentStatus {
    if maintenance_active {
        return PublicComponentStatus::Maintenance;
    }
    match worst {
        Some(IncidentImpact::MajorOutage) => PublicComponentStatus::MajorOutage,
        Some(IncidentImpact::PartialOutage) => PublicComponentStatus::PartialOutage,
        Some(IncidentImpact::Degraded) => PublicComponentStatus::Degraded,
        None if has_evidence => PublicComponentStatus::Operational,
        None => PublicComponentStatus::NoData,
    }
}

/// Combined state of a set of components.
///
/// A `NoData` component carries no evidence, so it neither raises the banner
/// nor holds it down.
///
/// Empty component list → `Operational`.
pub fn overall_state(components: &[PublicComponentStatus]) -> OverallState {
    if components.contains(&PublicComponentStatus::MajorOutage) {
        return OverallState::MajorOutage;
    }
    if components.contains(&PublicComponentStatus::PartialOutage) {
        return OverallState::PartialOutage;
    }
    if components.contains(&PublicComponentStatus::Degraded) {
        return OverallState::MinorDisruption;
    }
    let any_maintenance = components.contains(&PublicComponentStatus::Maintenance);
    let others_operational = components.iter().all(|s| {
        matches!(
            s,
            PublicComponentStatus::Maintenance
                | PublicComponentStatus::Operational
                | PublicComponentStatus::NoData
        )
    });
    if any_maintenance && others_operational {
        return OverallState::Maintenance;
    }
    OverallState::Operational
}

/// What an active incident card asks of a headline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncidentSignal {
    Ongoing(IncidentImpact),
    /// Back up and waiting out its recovery period.
    Recovering,
}

impl IncidentSignal {
    pub fn of(incident: &PublicIncident) -> Self {
        if incident.recovering {
            Self::Recovering
        } else {
            Self::Ongoing(incident.impact)
        }
    }
}

/// The banner: the components' combined state, never better than an incident
/// the page still lists as active. An ongoing one counts at its impact even
/// when it colours no component; one that is recovering holds a page with
/// nothing down or degraded at `Recovering` until it closes, ahead of planned
/// work.
pub fn headline(
    components: &[PublicComponentStatus],
    incidents: &[IncidentSignal],
) -> OverallState {
    let statuses: Vec<PublicComponentStatus> = components
        .iter()
        .copied()
        .chain(incidents.iter().filter_map(|signal| match signal {
            IncidentSignal::Ongoing(impact) => Some(component_status(Some(*impact), false, true)),
            IncidentSignal::Recovering => None,
        }))
        .collect();
    match overall_state(&statuses) {
        OverallState::Operational | OverallState::Maintenance
            if incidents.contains(&IncidentSignal::Recovering) =>
        {
            OverallState::Recovering
        }
        state => state,
    }
}

/// A monitor group's section by the group's rule. A member in maintenance or
/// with no data counts neither way. In outage once enough members are: major
/// when that many are in major outage, else partial. Below the rule a member
/// in outage or degraded makes the section degraded.
pub fn section_status(rule: GroupRule, members: &[PublicComponentStatus]) -> PublicComponentStatus {
    let count = |status| members.iter().filter(|s| **s == status).count() as u32;
    let major = count(PublicComponentStatus::MajorOutage);
    let outages = major + count(PublicComponentStatus::PartialOutage);
    let degraded = count(PublicComponentStatus::Degraded);
    let operational = count(PublicComponentStatus::Operational);
    let counting = outages + degraded + operational;
    let standing = MemberCounts {
        failing: outages,
        holding: counting - outages,
        pending: 0,
    };
    if rule.holds(standing) {
        return if major >= rule.need(counting) {
            PublicComponentStatus::MajorOutage
        } else {
            PublicComponentStatus::PartialOutage
        };
    }
    if outages + degraded > 0 {
        PublicComponentStatus::Degraded
    } else if members.contains(&PublicComponentStatus::Maintenance) {
        PublicComponentStatus::Maintenance
    } else if operational > 0 {
        PublicComponentStatus::Operational
    } else {
        PublicComponentStatus::NoData
    }
}

/// A component's state with an incident of its own still ongoing: never
/// better than the incident's impact.
fn raised(status: PublicComponentStatus, impact: IncidentImpact) -> PublicComponentStatus {
    let own = match status {
        PublicComponentStatus::MajorOutage => Some(IncidentImpact::MajorOutage),
        PublicComponentStatus::PartialOutage => Some(IncidentImpact::PartialOutage),
        PublicComponentStatus::Degraded => Some(IncidentImpact::Degraded),
        _ => None,
    };
    component_status(own.max(Some(impact)), false, true)
}

/// A component as a page's headlines read it.
#[derive(Debug, Clone, Copy)]
pub struct PageMember {
    pub id: Uuid,
    pub status: PublicComponentStatus,
    /// Which monitor group section it shows in, counted down the page.
    pub section: Option<usize>,
    /// Whether its section's rule counts it, as the rule that alerts would:
    /// not while its monitor is paused or held.
    pub counts: bool,
}

/// A section's state when some members are out of its rule's count. Only the
/// members that count can put it in outage. Short of that it reads as all of
/// them do, so a member left out while failing keeps it degraded and planned
/// work still shows.
fn section_with_members_aside(
    rule: GroupRule,
    all: &[PublicComponentStatus],
    counted: &[PublicComponentStatus],
) -> PublicComponentStatus {
    use PublicComponentStatus::{Degraded, MajorOutage, PartialOutage};
    match section_status(rule, counted) {
        outage @ (MajorOutage | PartialOutage) => outage,
        _ => match section_status(rule, all) {
            MajorOutage | PartialOutage => Degraded,
            short_of_outage => short_of_outage,
        },
    }
}

/// An incident a page lists as active, as its headlines read it.
#[derive(Debug, Clone, Copy)]
pub struct ActiveIncident {
    pub component: Option<Uuid>,
    pub signal: IncidentSignal,
    /// Opened by the component's own checks.
    pub automatic: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SectionState {
    /// The rule over the members, each raised by its own automatic incidents.
    pub automatic: PublicComponentStatus,
    /// That, never better than an incident on a member that an operator
    /// declared or that is recovering.
    pub status: OverallState,
}

/// Every section's state, one per rule in `rules`, and the banner. An
/// automatic incident still ongoing on a section's member speaks through that
/// member: it raises the member before the rule is applied and counts nowhere
/// else, so one member failing below the rule cannot turn the banner red. A
/// member that does not count cannot put its section in outage; one still
/// failing keeps the section degraded, since its incident is still listed.
/// The banner reads each section as one component. Any other incident counts
/// at its own impact, as [`headline`] has it. Planned work speaks for its
/// component, so an incident on one asks nothing.
pub fn page_states(
    members: &[PageMember],
    rules: &[GroupRule],
    incidents: &[ActiveIncident],
) -> (Vec<SectionState>, OverallState) {
    let mut statuses: Vec<PublicComponentStatus> = members.iter().map(|m| m.status).collect();
    let mut signals: Vec<(Option<usize>, IncidentSignal)> = Vec::new();
    for incident in incidents {
        let at = incident
            .component
            .and_then(|id| members.iter().position(|m| m.id == id));
        if at.is_some_and(|at| members[at].status == PublicComponentStatus::Maintenance) {
            continue;
        }
        let section = at.and_then(|at| members[at].section);
        match (at, incident.signal) {
            (Some(at), IncidentSignal::Ongoing(impact))
                if incident.automatic && section.is_some() =>
            {
                statuses[at] = raised(statuses[at], impact);
            }
            (_, signal) => signals.push((section, signal)),
        }
    }
    let within = |section: Option<usize>| {
        members
            .iter()
            .zip(&statuses)
            .filter(move |(m, _)| m.section == section)
    };
    let sections: Vec<SectionState> = rules
        .iter()
        .enumerate()
        .map(|(at, rule)| {
            let all: Vec<_> = within(Some(at)).map(|(_, status)| *status).collect();
            let counted: Vec<_> = within(Some(at))
                .filter(|(m, _)| m.counts)
                .map(|(_, status)| *status)
                .collect();
            let automatic = section_with_members_aside(*rule, &all, &counted);
            let own: Vec<IncidentSignal> = signals
                .iter()
                .filter(|(section, _)| *section == Some(at))
                .map(|(_, signal)| *signal)
                .collect();
            SectionState {
                automatic,
                status: headline(&[automatic], &own),
            }
        })
        .collect();
    let components: Vec<PublicComponentStatus> = within(None)
        .map(|(_, status)| *status)
        .chain(sections.iter().map(|s| s.automatic))
        .collect();
    let all: Vec<IncidentSignal> = signals.iter().map(|(_, signal)| *signal).collect();
    (sections, headline(&components, &all))
}

pub fn overall_label_id(state: OverallState) -> &'static str {
    match state {
        OverallState::Operational => "overall-operational",
        OverallState::Maintenance => "overall-maintenance",
        OverallState::Recovering => "overall-recovering",
        OverallState::MinorDisruption => "overall-minor",
        OverallState::PartialOutage => "overall-partial",
        OverallState::MajorOutage => "overall-major",
    }
}

/// The wire label is English whatever the page language.
pub fn overall_label(state: OverallState) -> String {
    Tr::default().t(overall_label_id(state))
}

pub fn overall_status(state: OverallState) -> OverallStatus {
    OverallStatus {
        state,
        label: overall_label(state),
    }
}

/// Daily history cell: the worst confirmed-incident impact overlapping the
/// day outside maintenance, else Maintenance when a window covered part of the
/// day, else Operational. An incident is positive evidence and always paints —
/// even with zero recorded checks (paused mid-incident, manual incident on an
/// unprobed component); so is a window. `NoData` is reserved for genuinely
/// silent days.
pub fn day_state(has_checks: bool, worst: Option<IncidentImpact>, maintenance: bool) -> DayState {
    match worst {
        Some(IncidentImpact::MajorOutage) => DayState::MajorOutage,
        Some(IncidentImpact::PartialOutage) => DayState::PartialOutage,
        Some(IncidentImpact::Degraded) => DayState::Degraded,
        None if maintenance => DayState::Maintenance,
        None if has_checks => DayState::Operational,
        None => DayState::NoData,
    }
}

/// Weighted downtime at which a day reads as an outage rather than a blip.
/// Atlassian Statuspage turns a day fully yellow at 20 minutes and fully red at
/// 60; the strip takes those two points as its band edges.
const TONE_OUTAGE_SECS: i64 = 20 * 60;
const TONE_MAJOR_SECS: i64 = 60 * 60;

/// The colour a day cell takes: how long the component was down that day, not
/// just the worst state it touched, so a four-minute blip does not paint the
/// day the way a lost afternoon does. The state still names what happened;
/// this picks which state's colour the cell borrows. Any disruption at all
/// keeps the day off green.
pub fn day_tone(state: DayState, downtime: Downtime) -> DayState {
    match state {
        DayState::Degraded | DayState::PartialOutage | DayState::MajorOutage => {
            match downtime.weighted_secs() {
                w if w >= TONE_MAJOR_SECS => DayState::MajorOutage,
                w if w >= TONE_OUTAGE_SECS => DayState::PartialOutage,
                _ => DayState::Degraded,
            }
        }
        DayState::Operational | DayState::Maintenance | DayState::NoData => state,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── component_status truth table ────────────────────────────────────────

    #[test]
    fn component_maintenance_dominates_even_with_major_impact() {
        assert_eq!(
            component_status(Some(IncidentImpact::MajorOutage), true, true),
            PublicComponentStatus::Maintenance
        );
    }

    #[test]
    fn component_maintenance_dominates_with_no_incident() {
        assert_eq!(
            component_status(None, true, true),
            PublicComponentStatus::Maintenance
        );
    }

    #[test]
    fn component_no_open_incident_is_operational() {
        assert_eq!(
            component_status(None, false, true),
            PublicComponentStatus::Operational
        );
    }

    #[test]
    fn component_without_evidence_is_no_data_not_operational() {
        assert_eq!(
            component_status(None, false, false),
            PublicComponentStatus::NoData,
            "a job that has never run is not operational"
        );
    }

    #[test]
    fn an_incident_paints_a_component_that_recorded_nothing() {
        // A manual incident on an unprobed component still shows as an outage.
        assert_eq!(
            component_status(Some(IncidentImpact::MajorOutage), false, false),
            PublicComponentStatus::MajorOutage
        );
        assert_eq!(
            component_status(None, true, false),
            PublicComponentStatus::Maintenance
        );
    }

    #[test]
    fn component_maps_each_impact() {
        assert_eq!(
            component_status(Some(IncidentImpact::Degraded), false, true),
            PublicComponentStatus::Degraded
        );
        assert_eq!(
            component_status(Some(IncidentImpact::PartialOutage), false, true),
            PublicComponentStatus::PartialOutage
        );
        assert_eq!(
            component_status(Some(IncidentImpact::MajorOutage), false, true),
            PublicComponentStatus::MajorOutage
        );
    }

    // ── overall_state truth table ───────────────────────────────────────────

    #[test]
    fn overall_ignores_components_with_no_evidence() {
        use PublicComponentStatus as S;
        // Indistinguishable from the empty page, which already reads operational.
        assert_eq!(overall_state(&[S::NoData]), OverallState::Operational);
        assert_eq!(
            overall_state(&[S::NoData, S::Operational]),
            OverallState::Operational
        );
        for (other, expected) in [
            (S::MajorOutage, OverallState::MajorOutage),
            (S::PartialOutage, OverallState::PartialOutage),
            (S::Degraded, OverallState::MinorDisruption),
        ] {
            assert_eq!(
                overall_state(&[S::NoData, other]),
                expected,
                "silence never masks a real outage"
            );
        }
        assert_eq!(
            overall_state(&[S::NoData, S::Maintenance]),
            OverallState::Maintenance,
            "a silent component does not block the maintenance banner"
        );
    }

    #[test]
    fn overall_empty_is_operational() {
        assert_eq!(overall_state(&[]), OverallState::Operational);
    }

    #[test]
    fn overall_all_operational_is_operational() {
        let s = [PublicComponentStatus::Operational; 3];
        assert_eq!(overall_state(&s), OverallState::Operational);
    }

    #[test]
    fn overall_maintenance_with_operational_is_maintenance() {
        let s = [
            PublicComponentStatus::Maintenance,
            PublicComponentStatus::Operational,
        ];
        assert_eq!(overall_state(&s), OverallState::Maintenance);
    }

    #[test]
    fn overall_only_maintenance_is_maintenance() {
        let s = [PublicComponentStatus::Maintenance];
        assert_eq!(overall_state(&s), OverallState::Maintenance);
    }

    #[test]
    fn overall_maintenance_plus_degraded_is_minor_disruption() {
        // Maintenance wins only when *all others* are Operational. Mixed
        // Maintenance + Degraded → MinorDisruption.
        let s = [
            PublicComponentStatus::Maintenance,
            PublicComponentStatus::Degraded,
        ];
        assert_eq!(overall_state(&s), OverallState::MinorDisruption);
    }

    #[test]
    fn overall_any_degraded_is_minor_disruption() {
        let s = [
            PublicComponentStatus::Operational,
            PublicComponentStatus::Degraded,
        ];
        assert_eq!(overall_state(&s), OverallState::MinorDisruption);
    }

    #[test]
    fn overall_partial_with_degraded_is_partial() {
        let s = [
            PublicComponentStatus::Degraded,
            PublicComponentStatus::PartialOutage,
        ];
        assert_eq!(overall_state(&s), OverallState::PartialOutage);
    }

    #[test]
    fn overall_partial_alone_is_partial() {
        let s = [PublicComponentStatus::PartialOutage];
        assert_eq!(overall_state(&s), OverallState::PartialOutage);
    }

    #[test]
    fn overall_major_dominates_partial() {
        let s = [
            PublicComponentStatus::PartialOutage,
            PublicComponentStatus::MajorOutage,
        ];
        assert_eq!(overall_state(&s), OverallState::MajorOutage);
    }

    #[test]
    fn overall_major_alone_is_major() {
        let s = [PublicComponentStatus::MajorOutage];
        assert_eq!(overall_state(&s), OverallState::MajorOutage);
    }

    // ── headline truth table ────────────────────────────────────────────────

    #[test]
    fn headline_without_incidents_is_the_components_state() {
        use PublicComponentStatus as S;
        assert_eq!(headline(&[S::Operational], &[]), OverallState::Operational);
        assert_eq!(headline(&[S::Maintenance], &[]), OverallState::Maintenance);
        assert_eq!(
            headline(&[S::Operational, S::PartialOutage], &[]),
            OverallState::PartialOutage
        );
    }

    #[test]
    fn a_recovering_incident_keeps_a_clear_page_off_operational() {
        use PublicComponentStatus as S;
        let recovering = [IncidentSignal::Recovering];
        assert_eq!(
            headline(&[S::Operational], &recovering),
            OverallState::Recovering
        );
        assert_eq!(headline(&[], &recovering), OverallState::Recovering);
        assert_eq!(
            headline(&[S::Operational, S::Maintenance], &recovering),
            OverallState::Recovering,
            "an unresolved incident outranks planned work"
        );
    }

    #[test]
    fn a_recovering_incident_never_softens_a_disruption() {
        use PublicComponentStatus as S;
        let recovering = [IncidentSignal::Recovering];
        for (status, want) in [
            (S::Degraded, OverallState::MinorDisruption),
            (S::PartialOutage, OverallState::PartialOutage),
            (S::MajorOutage, OverallState::MajorOutage),
        ] {
            assert_eq!(headline(&[S::Operational, status], &recovering), want);
        }
    }

    #[test]
    fn an_ongoing_incident_raises_the_headline_past_its_component() {
        use PublicComponentStatus as S;
        for (impact, want) in [
            (IncidentImpact::Degraded, OverallState::MinorDisruption),
            (IncidentImpact::PartialOutage, OverallState::PartialOutage),
            (IncidentImpact::MajorOutage, OverallState::MajorOutage),
        ] {
            assert_eq!(
                headline(&[S::Operational], &[IncidentSignal::Ongoing(impact)]),
                want
            );
        }
        assert_eq!(
            headline(
                &[S::MajorOutage],
                &[IncidentSignal::Ongoing(IncidentImpact::Degraded)]
            ),
            OverallState::MajorOutage,
            "the worse of the two stands"
        );
        assert_eq!(
            headline(
                &[S::Operational],
                &[
                    IncidentSignal::Recovering,
                    IncidentSignal::Ongoing(IncidentImpact::Degraded)
                ]
            ),
            OverallState::MinorDisruption
        );
    }

    #[test]
    fn overall_labels_match_expected_strings() {
        assert_eq!(
            overall_label(OverallState::Operational),
            "All Systems Operational"
        );
        assert_eq!(
            overall_label(OverallState::Maintenance),
            "Maintenance in progress"
        );
        assert_eq!(
            overall_label(OverallState::Recovering),
            "Service Recovering"
        );
        assert_eq!(
            overall_label(OverallState::MinorDisruption),
            "Minor Service Disruption"
        );
        assert_eq!(
            overall_label(OverallState::PartialOutage),
            "Partial System Outage"
        );
        assert_eq!(
            overall_label(OverallState::MajorOutage),
            "Major System Outage"
        );
    }

    // ── day_state truth table ───────────────────────────────────────────────

    #[test]
    fn day_incident_paints_even_without_checks() {
        assert_eq!(
            day_state(false, Some(IncidentImpact::MajorOutage), false),
            DayState::MajorOutage
        );
    }

    #[test]
    fn day_silent_without_incident_is_no_data() {
        assert_eq!(day_state(false, None, false), DayState::NoData);
    }

    #[test]
    fn day_with_checks_and_no_incident_is_operational() {
        assert_eq!(day_state(true, None, false), DayState::Operational);
    }

    #[test]
    fn a_window_paints_maintenance_unless_an_outage_outside_it_paints_worse() {
        assert_eq!(day_state(true, None, true), DayState::Maintenance);
        assert_eq!(day_state(false, None, true), DayState::Maintenance);
        assert_eq!(
            day_state(true, Some(IncidentImpact::Degraded), true),
            DayState::Degraded
        );
    }

    #[test]
    fn day_maps_each_impact() {
        assert_eq!(
            day_state(true, Some(IncidentImpact::Degraded), false),
            DayState::Degraded
        );
        assert_eq!(
            day_state(true, Some(IncidentImpact::PartialOutage), false),
            DayState::PartialOutage
        );
        assert_eq!(
            day_state(true, Some(IncidentImpact::MajorOutage), false),
            DayState::MajorOutage
        );
    }

    #[test]
    fn a_day_is_tinted_by_how_long_it_was_down() {
        let major = |m: i64| Downtime {
            major_secs: m * 60,
            ..Default::default()
        };
        let partial = |m: i64| Downtime {
            partial_secs: m * 60,
            ..Default::default()
        };
        for (state, downtime, tone) in [
            (DayState::MajorOutage, major(4), DayState::Degraded),
            (DayState::MajorOutage, major(19), DayState::Degraded),
            (DayState::MajorOutage, major(20), DayState::PartialOutage),
            (DayState::MajorOutage, major(59), DayState::PartialOutage),
            (DayState::MajorOutage, major(60), DayState::MajorOutage),
            (DayState::PartialOutage, partial(66), DayState::Degraded),
            (
                DayState::PartialOutage,
                partial(67),
                DayState::PartialOutage,
            ),
            (DayState::PartialOutage, partial(200), DayState::MajorOutage),
            (DayState::Degraded, Downtime::default(), DayState::Degraded),
            (
                DayState::Operational,
                Downtime::default(),
                DayState::Operational,
            ),
            (DayState::NoData, Downtime::default(), DayState::NoData),
            (DayState::Maintenance, major(90), DayState::Maintenance),
        ] {
            assert_eq!(day_tone(state, downtime), tone, "{state:?} {downtime:?}");
        }
    }

    // ── section_status and page_states ──────────────────────────────────────

    use crate::domain::DownRule;
    use PublicComponentStatus::{
        Degraded, Maintenance, MajorOutage, NoData, Operational, PartialOutage,
    };

    const EVERY: GroupRule = GroupRule {
        rule: DownRule::All,
        count: 1,
    };

    fn at_least(count: u32) -> GroupRule {
        GroupRule {
            rule: DownRule::Count,
            count,
        }
    }

    #[test]
    fn the_default_rule_reads_a_section_by_its_worst_member() {
        let any = GroupRule::default();
        for (members, expected) in [
            (&[MajorOutage, Operational][..], MajorOutage),
            (&[PartialOutage, Degraded], PartialOutage),
            (&[PartialOutage, MajorOutage], MajorOutage),
            (&[Degraded, Operational], Degraded),
            (&[Maintenance, Operational], Maintenance),
            (&[Maintenance, Degraded], Degraded),
            (&[Operational, NoData], Operational),
            (&[NoData], NoData),
            (&[], NoData),
        ] {
            assert_eq!(section_status(any, members), expected, "{members:?}");
        }
    }

    #[test]
    fn a_section_is_in_outage_once_its_rule_holds() {
        for (rule, members, expected) in [
            (
                EVERY,
                &[MajorOutage, Operational, Operational, Operational][..],
                Degraded,
            ),
            (
                EVERY,
                &[MajorOutage, MajorOutage, MajorOutage, Operational],
                Degraded,
            ),
            (
                EVERY,
                &[MajorOutage, MajorOutage, MajorOutage, Degraded],
                Degraded,
            ),
            (EVERY, &[MajorOutage; 4], MajorOutage),
            (
                EVERY,
                &[MajorOutage, MajorOutage, MajorOutage, PartialOutage],
                PartialOutage,
            ),
            (EVERY, &[PartialOutage; 2], PartialOutage),
            (EVERY, &[Degraded; 2], Degraded),
            (
                at_least(2),
                &[MajorOutage, Operational, Operational],
                Degraded,
            ),
            (
                at_least(2),
                &[MajorOutage, PartialOutage, Operational, Operational],
                PartialOutage,
            ),
            (
                at_least(2),
                &[MajorOutage, MajorOutage, PartialOutage, Operational],
                MajorOutage,
            ),
            (at_least(5), &[MajorOutage, Operational], Degraded),
            (at_least(5), &[MajorOutage, MajorOutage], MajorOutage),
        ] {
            assert_eq!(
                section_status(rule, members),
                expected,
                "{rule:?} {members:?}"
            );
        }
    }

    #[test]
    fn a_member_in_maintenance_or_with_no_data_counts_neither_way() {
        for (members, expected) in [
            (&[MajorOutage, MajorOutage, Maintenance][..], MajorOutage),
            (&[MajorOutage, MajorOutage, NoData], MajorOutage),
            (&[MajorOutage, Operational, Maintenance], Degraded),
            (&[Maintenance, Maintenance], Maintenance),
            (&[Maintenance, NoData], Maintenance),
            (&[Operational, Maintenance], Maintenance),
            (&[NoData, NoData], NoData),
        ] {
            assert_eq!(section_status(EVERY, members), expected, "{members:?}");
        }
    }

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn member(n: u128, status: PublicComponentStatus, section: Option<usize>) -> PageMember {
        PageMember {
            id: id(n),
            status,
            section,
            counts: true,
        }
    }

    fn incident(on: Option<u128>, signal: IncidentSignal, automatic: bool) -> ActiveIncident {
        ActiveIncident {
            component: on.map(id),
            signal,
            automatic,
        }
    }

    #[test]
    fn an_automatic_incident_speaks_through_its_member_and_a_declared_one_for_itself() {
        let nameservers: Vec<PageMember> =
            (1..=4).map(|n| member(n, Operational, Some(0))).collect();
        let major = IncidentSignal::Ongoing(IncidentImpact::MajorOutage);
        let read = |members: &[PageMember], incidents: &[ActiveIncident]| {
            let (sections, banner) = page_states(members, &[EVERY], incidents);
            (sections[0].automatic, sections[0].status, banner)
        };

        let one_failing = [incident(Some(1), major, true)];
        assert_eq!(
            read(&nameservers, &one_failing),
            (
                Degraded,
                OverallState::MinorDisruption,
                OverallState::MinorDisruption
            )
        );
        let declared = [one_failing[0], incident(Some(1), major, false)];
        assert_eq!(
            read(&nameservers, &declared),
            (
                Degraded,
                OverallState::MajorOutage,
                OverallState::MajorOutage
            )
        );
        let all_failing: Vec<ActiveIncident> =
            (1..=4).map(|n| incident(Some(n), major, true)).collect();
        assert_eq!(
            read(&nameservers, &all_failing),
            (
                MajorOutage,
                OverallState::MajorOutage,
                OverallState::MajorOutage
            )
        );
        let recovering = [incident(Some(1), IncidentSignal::Recovering, true)];
        assert_eq!(
            read(&nameservers, &recovering),
            (
                Operational,
                OverallState::Recovering,
                OverallState::Recovering
            )
        );
    }

    #[test]
    fn a_member_that_does_not_count_is_left_out_of_its_sections_rule() {
        let major = IncidentSignal::Ongoing(IncidentImpact::MajorOutage);
        let held = PageMember {
            counts: false,
            ..member(1, Operational, Some(0))
        };
        let read = |members: &[PageMember], rule, incidents: &[ActiveIncident]| {
            let (sections, banner) = page_states(members, &[rule], incidents);
            (sections[0].automatic, banner)
        };

        let own = [incident(Some(1), major, true)];
        assert_eq!(
            read(
                &[held, member(2, Operational, Some(0))],
                GroupRule::default(),
                &own
            ),
            (Degraded, OverallState::MinorDisruption),
            "its listed incident keeps the section off operational, never in outage"
        );
        assert_eq!(
            read(
                &[held, member(2, Operational, Some(0))],
                GroupRule::default(),
                &[]
            ),
            (Operational, OverallState::Operational)
        );
        assert_eq!(
            read(&[held, member(2, MajorOutage, Some(0))], EVERY, &[]),
            (MajorOutage, OverallState::MajorOutage),
            "healthy and left out, it holds nothing up"
        );
        let both = [own[0], incident(Some(2), major, true)];
        assert_eq!(
            read(&[held, member(2, Operational, Some(0))], EVERY, &both),
            (MajorOutage, OverallState::MajorOutage),
            "every member that counts is down"
        );
        assert_eq!(
            read(&[held], GroupRule::default(), &own),
            (Degraded, OverallState::MinorDisruption)
        );
        assert_eq!(
            read(&[held], GroupRule::default(), &[]),
            (Operational, OverallState::Operational),
            "short of outage the section reads as all its members do"
        );
        let in_window = |n| PageMember {
            counts: false,
            ..member(n, Maintenance, Some(0))
        };
        for rule in [GroupRule::default(), EVERY] {
            assert_eq!(
                read(&[in_window(1), in_window(2)], rule, &own),
                (Maintenance, OverallState::Maintenance),
                "planned work still shows"
            );
            assert_eq!(
                read(&[in_window(1), member(2, Operational, Some(0))], rule, &[]),
                (Maintenance, OverallState::Maintenance)
            );
        }
        assert_eq!(
            read(
                &[
                    PageMember {
                        status: MajorOutage,
                        ..held
                    },
                    member(2, MajorOutage, Some(0)),
                    member(3, Operational, Some(0))
                ],
                at_least(2),
                &[]
            ),
            (Degraded, OverallState::MinorDisruption),
            "two failing, one of them left out, is below a rule of two"
        );
        let down_before = PageMember {
            status: MajorOutage,
            ..held
        };
        assert_eq!(
            read(&[down_before, member(2, Operational, Some(0))], EVERY, &[]),
            (Degraded, OverallState::MinorDisruption),
            "by its own state too, with no incident named"
        );
        let declared = [incident(Some(1), major, false)];
        assert_eq!(
            read(
                &[held, member(2, Operational, Some(0))],
                GroupRule::default(),
                &declared
            ),
            (Operational, OverallState::MajorOutage),
            "an incident someone declared on it still speaks"
        );
        let outside = PageMember {
            section: None,
            status: MajorOutage,
            ..held
        };
        assert_eq!(
            page_states(&[outside], &[], &[]).1,
            OverallState::MajorOutage,
            "a component outside a section reads as it did"
        );
    }

    #[test]
    fn a_member_in_planned_work_is_not_raised_by_its_incident() {
        let members = [
            member(1, Maintenance, Some(0)),
            member(2, Operational, Some(0)),
        ];
        let failing = [incident(
            Some(1),
            IncidentSignal::Ongoing(IncidentImpact::MajorOutage),
            true,
        )];
        let (sections, banner) = page_states(&members, &[GroupRule::default()], &failing);
        assert_eq!(sections[0].automatic, Maintenance);
        assert_eq!(banner, OverallState::Maintenance);
    }

    /// The page's headlines as they were before sections had a rule: every
    /// listed incident a signal at its own impact, every component read alone.
    fn before_rules(
        members: &[PageMember],
        sections: usize,
        incidents: &[ActiveIncident],
    ) -> (Vec<OverallState>, OverallState) {
        let on_page = |i: &&ActiveIncident| {
            let member = i
                .component
                .and_then(|id| members.iter().find(|m| m.id == id));
            !member.is_some_and(|m| m.status == Maintenance)
        };
        let signals: Vec<&ActiveIncident> = incidents.iter().filter(on_page).collect();
        let section = |at: usize| {
            let own: Vec<&PageMember> = members.iter().filter(|m| m.section == Some(at)).collect();
            let statuses: Vec<PublicComponentStatus> = own.iter().map(|m| m.status).collect();
            let theirs: Vec<IncidentSignal> = signals
                .iter()
                .filter(|i| i.component.is_some_and(|id| own.iter().any(|m| m.id == id)))
                .map(|i| i.signal)
                .collect();
            headline(&statuses, &theirs)
        };
        let statuses: Vec<PublicComponentStatus> = members.iter().map(|m| m.status).collect();
        let all: Vec<IncidentSignal> = signals.iter().map(|i| i.signal).collect();
        (
            (0..sections).map(section).collect(),
            headline(&statuses, &all),
        )
    }

    #[test]
    fn under_the_default_rule_every_page_reads_as_it_did_before_sections_had_one() {
        const STATUSES: [PublicComponentStatus; 6] = [
            Operational,
            Degraded,
            PartialOutage,
            MajorOutage,
            Maintenance,
            NoData,
        ];
        const PLACEMENTS: [[Option<usize>; 3]; 4] = [
            [Some(0), Some(0), None],
            [Some(0), Some(1), None],
            [Some(0), Some(0), Some(0)],
            [Some(0), None, None],
        ];
        let signals = [
            IncidentSignal::Ongoing(IncidentImpact::Degraded),
            IncidentSignal::Ongoing(IncidentImpact::PartialOutage),
            IncidentSignal::Ongoing(IncidentImpact::MajorOutage),
            IncidentSignal::Recovering,
        ];
        // On the page itself, on either of two members, or on a monitor that
        // has left the page: an incident that colours no component.
        let mut one: Vec<ActiveIncident> = Vec::new();
        for on in [None, Some(1), Some(2), Some(9)] {
            for signal in signals {
                for automatic in [true, false] {
                    one.push(incident(on, signal, automatic));
                }
            }
        }
        let mut listed: Vec<Vec<ActiveIncident>> = vec![Vec::new()];
        for (at, first) in one.iter().enumerate() {
            listed.push(vec![*first]);
            listed.extend(one[at..].iter().map(|second| vec![*first, *second]));
        }
        let rules = [GroupRule::default(); 2];
        for placement in PLACEMENTS {
            for a in STATUSES {
                for b in STATUSES {
                    for c in STATUSES {
                        let members = [
                            member(1, a, placement[0]),
                            member(2, b, placement[1]),
                            member(3, c, placement[2]),
                        ];
                        for incidents in &listed {
                            let (sections, banner) = page_states(&members, &rules, incidents);
                            let now: Vec<OverallState> =
                                sections.iter().map(|s| s.status).collect();
                            assert_eq!(
                                (now, banner),
                                before_rules(&members, rules.len(), incidents),
                                "{members:?} {incidents:?}"
                            );
                        }
                    }
                }
            }
        }
    }
}
