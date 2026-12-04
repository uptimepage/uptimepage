//! A monitor group's section as one card: the group's rule applied to its
//! members' history at every instant. Nothing is stored, so the card follows
//! today's rule and today's members back through the days it shows.

use chrono::{DateTime, Utc};

use crate::domain::{GroupRule, ImpactSpan, IncidentImpact, PublicComponentStatus};

use super::overall_status::{component_status, section_status};

/// A stretch of time, start included, end excluded.
pub(super) type Stretch = (DateTime<Utc>, DateTime<Utc>);

/// One member's history as the card reads it.
#[derive(Debug, Clone, Default)]
pub(super) struct CardMember {
    /// The start of its first checked day in the history shown. It counts
    /// from then on, so a monitor added yesterday does not turn last month's
    /// outage into a degraded day, and one not yet checked today still counts.
    pub(super) counts_from: Option<DateTime<Utc>>,
    /// Incidents its own checks opened, with planned work cut out.
    pub(super) outages: Vec<ImpactSpan>,
    /// Planned work on it, which takes it out of the count.
    pub(super) maintenance: Vec<Stretch>,
}

impl CardMember {
    fn status_at(&self, at: DateTime<Utc>) -> PublicComponentStatus {
        let covers = |start: DateTime<Utc>, end: DateTime<Utc>| start <= at && at < end;
        if self
            .maintenance
            .iter()
            .any(|(start, end)| covers(*start, *end))
        {
            return PublicComponentStatus::Maintenance;
        }
        let worst = self
            .outages
            .iter()
            .filter(|(start, end, _)| covers(*start, *end))
            .map(|(_, _, impact)| *impact)
            .max();
        component_status(
            worst,
            false,
            self.counts_from.is_some_and(|from| from <= at),
        )
    }
}

/// What the rule made of the members over a span.
#[derive(Debug, Default, PartialEq)]
pub(super) struct CardHistory {
    /// The stretches the section was degraded or in outage.
    pub(super) impacts: Vec<ImpactSpan>,
    /// The stretches planned work was all it had to say.
    pub(super) planned: Vec<Stretch>,
}

impl CardHistory {
    /// When the outage the section is in began, if it is in one at `now`, or
    /// when its last one ended. `None` when the history has no outage to
    /// show for the side asked about.
    pub(super) fn outage_edge(&self, outage: bool, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let mut last: Option<Stretch> = None;
        for (start, end, impact) in &self.impacts {
            if *impact < IncidentImpact::PartialOutage {
                continue;
            }
            last = match last {
                Some((from, until)) if until == *start => Some((from, *end)),
                _ => Some((*start, *end)),
            };
        }
        let (from, until) = last?;
        match (outage, until == now) {
            (true, true) => Some(from),
            (false, false) => Some(until),
            _ => None,
        }
    }
}

/// The section's state by `rule` over `[from, now)`. No member changes
/// between two edges of its own history, so the rule is applied once per
/// stretch between neighbouring edges.
pub(super) fn card_history(
    rule: GroupRule,
    members: &[CardMember],
    from: DateTime<Utc>,
    now: DateTime<Utc>,
) -> CardHistory {
    let mut edges: Vec<DateTime<Utc>> = vec![from, now];
    for m in members {
        edges.extend(m.counts_from);
        edges.extend(m.outages.iter().flat_map(|(start, end, _)| [*start, *end]));
        edges.extend(m.maintenance.iter().flat_map(|(start, end)| [*start, *end]));
    }
    edges.retain(|at| from <= *at && *at <= now);
    edges.sort();
    edges.dedup();

    let mut history = CardHistory::default();
    for piece in edges.windows(2) {
        let (start, end) = (piece[0], piece[1]);
        let statuses: Vec<PublicComponentStatus> =
            members.iter().map(|m| m.status_at(start)).collect();
        let impact = match section_status(rule, &statuses) {
            PublicComponentStatus::MajorOutage => IncidentImpact::MajorOutage,
            PublicComponentStatus::PartialOutage => IncidentImpact::PartialOutage,
            PublicComponentStatus::Degraded => IncidentImpact::Degraded,
            PublicComponentStatus::Maintenance => {
                match history.planned.last_mut() {
                    Some(last) if last.1 == start => last.1 = end,
                    _ => history.planned.push((start, end)),
                }
                continue;
            }
            PublicComponentStatus::Operational | PublicComponentStatus::NoData => continue,
        };
        match history.impacts.last_mut() {
            Some(last) if last.1 == start && last.2 == impact => last.1 = end,
            _ => history.impacts.push((start, end, impact)),
        }
    }
    history
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, TimeZone};

    use super::*;
    use crate::domain::DownRule;

    const EVERY: GroupRule = GroupRule {
        rule: DownRule::All,
        count: 1,
    };

    fn at(day: u32, hour: u32, minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, day, hour, minute, 0)
            .unwrap()
    }

    fn checked_since(day: u32) -> CardMember {
        CardMember {
            counts_from: Some(at(day, 0, 0)),
            ..Default::default()
        }
    }

    fn down(mut member: CardMember, start: DateTime<Utc>, end: DateTime<Utc>) -> CardMember {
        member
            .outages
            .push((start, end, IncidentImpact::MajorOutage));
        member
    }

    #[test]
    fn an_outage_begins_where_the_rule_was_met_and_ends_where_it_was_not() {
        let now = at(12, 12, 0);
        let both = [
            down(checked_since(1), at(12, 9, 0), now),
            down(checked_since(1), at(12, 10, 0), now),
        ];
        let open = card_history(EVERY, &both, at(1, 0, 0), now);
        assert_eq!(open.outage_edge(true, now), Some(at(12, 10, 0)));
        assert_eq!(
            open.outage_edge(false, now),
            None,
            "the page says it is over"
        );

        let one_back = [
            down(checked_since(1), at(12, 9, 0), now),
            down(checked_since(1), at(12, 10, 0), at(12, 11, 0)),
        ];
        let over = card_history(EVERY, &one_back, at(1, 0, 0), now);
        assert_eq!(over.outage_edge(false, now), Some(at(12, 11, 0)));
        assert_eq!(
            over.outage_edge(true, now),
            None,
            "nothing recorded reaches now"
        );

        let below = [one_back[0].clone(), checked_since(1)];
        let never = card_history(EVERY, &below, at(1, 0, 0), now);
        assert_eq!(never.outage_edge(true, now), None);
        assert_eq!(never.outage_edge(false, now), None);
    }

    #[test]
    fn one_member_down_is_degraded_and_all_down_is_an_outage() {
        let outage = (at(12, 9, 0), at(12, 9, 5));
        let long = down(checked_since(1), at(10, 8, 0), at(12, 9, 5));
        let members = [
            long,
            down(checked_since(1), outage.0, outage.1),
            down(checked_since(1), outage.0, outage.1),
            down(checked_since(1), outage.0, outage.1),
        ];
        let history = card_history(EVERY, &members, at(1, 0, 0), at(20, 0, 0));
        assert_eq!(
            history.impacts,
            [
                (at(10, 8, 0), outage.0, IncidentImpact::Degraded),
                (outage.0, outage.1, IncidentImpact::MajorOutage),
            ]
        );
        assert!(history.planned.is_empty());

        let any = card_history(GroupRule::default(), &members, at(1, 0, 0), at(20, 0, 0));
        assert_eq!(
            any.impacts,
            [(at(10, 8, 0), outage.1, IncidentImpact::MajorOutage)]
        );
    }

    #[test]
    fn a_member_counts_only_from_its_first_checked_day() {
        let outage = (at(5, 9, 0), at(5, 10, 0));
        let members = [
            down(checked_since(1), outage.0, outage.1),
            down(checked_since(1), outage.0, outage.1),
            checked_since(19),
        ];
        let history = card_history(EVERY, &members, at(1, 0, 0), at(20, 0, 0));
        assert_eq!(
            history.impacts,
            [(outage.0, outage.1, IncidentImpact::MajorOutage)],
            "a monitor added later does not rewrite the outage before it"
        );

        let late = [
            down(checked_since(1), at(19, 9, 0), at(19, 10, 0)),
            checked_since(19),
        ];
        let history = card_history(EVERY, &late, at(1, 0, 0), at(20, 0, 0));
        assert_eq!(
            history.impacts,
            [(at(19, 9, 0), at(19, 10, 0), IncidentImpact::Degraded)],
            "from its first checked day it holds the group up"
        );
    }

    #[test]
    fn an_incident_counts_a_member_that_was_never_checked() {
        let unchecked = down(CardMember::default(), at(5, 9, 0), at(5, 10, 0));
        let history = card_history(
            EVERY,
            &[unchecked, checked_since(1)],
            at(1, 0, 0),
            at(20, 0, 0),
        );
        assert_eq!(
            history.impacts,
            [(at(5, 9, 0), at(5, 10, 0), IncidentImpact::Degraded)]
        );
    }

    #[test]
    fn planned_work_takes_a_member_out_of_the_count() {
        let window = (at(5, 9, 0), at(5, 11, 0));
        let mut resting = checked_since(1);
        resting.maintenance.push(window);
        let members = [down(checked_since(1), at(5, 10, 0), at(5, 12, 0)), resting];
        let history = card_history(EVERY, &members, at(1, 0, 0), at(20, 0, 0));
        assert_eq!(
            history.impacts,
            [
                (at(5, 10, 0), window.1, IncidentImpact::MajorOutage),
                (window.1, at(5, 12, 0), IncidentImpact::Degraded),
            ],
            "the only member left to count is down while the other rests"
        );
        assert_eq!(history.planned, [(window.0, at(5, 10, 0))]);
    }

    #[test]
    fn history_is_clipped_to_the_span_shown() {
        let members = [down(
            checked_since(1),
            at(1, 0, 0) - Duration::days(3),
            at(2, 6, 0),
        )];
        let history = card_history(EVERY, &members, at(1, 0, 0), at(2, 0, 0));
        assert_eq!(
            history.impacts,
            [(at(1, 0, 0), at(2, 0, 0), IncidentImpact::MajorOutage)]
        );
    }
}
