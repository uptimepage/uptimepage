use chrono::{DateTime, Utc};
use serde::Serialize;
use uuid::Uuid;

use crate::domain::{
    GROUP_DELETED_MESSAGE, IncidentOrigin, IncidentSeverity, IncidentUrgency,
    MONITOR_DELETED_MESSAGE, NotificationReason,
};
use crate::text::{single_line, truncate_chars_with};

/// The incident-shaped payload handed to a transport. Serialized as-is for the
/// generic webhook channel.
#[derive(Debug, Clone, Serialize)]
pub struct IncidentNotice {
    pub incident_id: Uuid,
    pub reason: NotificationReason,
    /// Monitor name; `None` for a manual incident not tied to a monitor.
    pub monitor_name: Option<String>,
    /// The alert source that sent it in, for an alert incident.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub title: Option<String>,
    pub severity: IncidentSeverity,
    pub urgency: IncidentUrgency,
    /// Whether a monitor found this or an operator declared it. One that reads
    /// like a detection makes the product look like it misfired.
    pub origin: IncidentOrigin,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub error_sample: Option<String>,
    /// Regions that had confirmed the failure, and those that had not, when the
    /// notification was built. Empty for a single-region monitor.
    pub regions_down: Vec<String>,
    pub regions_up: Vec<String>,
    /// Deep link to the incident detail page, when a base URL is configured.
    pub url: Option<String>,
    /// Carries what the recipient needs to interpret the alert stream itself,
    /// such as the fact that further alerts from a flapping monitor are being
    /// held. Rides [`Self::plain_text`], which the text transports render; the
    /// card transports (Slack, Discord, Teams) and PagerDuty build their own
    /// bodies and carry it separately.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// The error is customer-controlled and unbounded in the database, so an
/// endpoint returning a page of HTML would otherwise fill a message on its own
/// and push everything after it, the flapping note included, past the
/// transports' truncation. An SMS gives it less when the rest needs the room.
const MAX_ERROR_CHARS: usize = 200;
/// Room for a source's name on its own line, so a long name cannot crowd a
/// short message.
const MAX_SOURCE_CHARS: usize = 60;

/// The punctuation of our own wording. An SMS gets the GSM-7 set, so our text
/// alone never pushes a message into UCS-2 and its shorter segments; customer
/// text passes through as written.
struct Punctuation {
    dash: &'static str,
    separator: &'static str,
    ellipsis: &'static str,
}

const RICH: Punctuation = Punctuation {
    dash: "—",
    separator: " · ",
    ellipsis: "…",
};

const GSM7: Punctuation = Punctuation {
    dash: "-",
    separator: "; ",
    ellipsis: "...",
};

impl IncidentNotice {
    /// Human label: monitor name, else title, else a generic fallback.
    pub fn label(&self) -> &str {
        self.monitor_name
            .as_deref()
            .or(self.title.as_deref())
            .unwrap_or("incident")
    }

    /// Whole-minute duration for a resolved notice, when `ended_at` is set.
    pub fn duration_minutes(&self) -> Option<i64> {
        self.ended_at
            .map(|end| (end - self.started_at).num_minutes().max(0))
    }

    /// How a member below its group's rule is doing. The notice says which,
    /// because nobody is asked to look.
    pub fn member_state(&self) -> &'static str {
        match self.severity {
            IncidentSeverity::Minor => "degraded",
            IncidentSeverity::Major | IncidentSeverity::Critical => "down",
        }
    }

    pub fn open_state(&self) -> &'static str {
        match self.reason {
            NotificationReason::Reopened => "REOPENED",
            NotificationReason::Reminder => "STILL OPEN",
            NotificationReason::MemberDown => "SPREADING",
            _ => "OPEN",
        }
    }

    /// True only when more than one region is in play; single-region monitors
    /// skip the breakdown line.
    pub fn has_region_breakdown(&self) -> bool {
        self.regions_down.len() + self.regions_up.len() > 1
    }

    /// `down: a, b{sep}not confirmed: c`, each region name passed through `esc`.
    /// `None` for a single-region monitor. Transports supply their own escaping
    /// and separator. A region outside the quorum is not "up": it has not yet
    /// failed enough checks in a row, and often does one tick later.
    pub fn region_summary(&self, esc: impl Fn(&str) -> String, sep: &str) -> Option<String> {
        if !self.has_region_breakdown() {
            return None;
        }
        let join = |rs: &[String]| rs.iter().map(|r| esc(r)).collect::<Vec<_>>().join(", ");
        let mut parts = Vec::new();
        if !self.regions_down.is_empty() {
            parts.push(format!("down: {}", join(&self.regions_down)));
        }
        if !self.regions_up.is_empty() {
            parts.push(format!("not confirmed: {}", join(&self.regions_up)));
        }
        Some(parts.join(sep))
    }

    /// Plain text for chat-style transports: no markup of ours, with the
    /// optional error sample, region breakdown and link on their own lines.
    /// The customer text in it is raw, and an alert's can quote a third
    /// party, so a transport whose renderer reads markup in text (Google
    /// Chat, Mattermost) defuses it for its own dialect.
    pub fn plain_text(&self) -> String {
        self.text(&RICH, MAX_ERROR_CHARS)
    }

    /// [`Self::plain_text`] in GSM-7 punctuation, capped at `max_chars` after
    /// it is rendered, so the cap counts what is sent. The error gets only the
    /// room the rest of the message leaves, so the link and the note arrive
    /// whole; a message too long without it is cut at the tail.
    pub fn sms_text(&self, max_chars: usize) -> String {
        // Measured with no room, the error's ": " ends the line and loses its
        // space, which the error brings back.
        let rest = self.text(&GSM7, 0).chars().count() + 1;
        let room = max_chars.saturating_sub(rest).min(MAX_ERROR_CHARS);
        truncate_chars_with(&self.text(&GSM7, room), max_chars, GSM7.ellipsis)
    }

    fn text(&self, p: &Punctuation, error_room: usize) -> String {
        match &self.note {
            Some(note) => format!("{}\n\n{note}", self.body(p, error_room)),
            None => self.body(p, error_room),
        }
    }

    /// The state in one line: what, how bad, and why. Single owner of that
    /// wording, so a subject line and a chat title never disagree. Flattened,
    /// because a customer's error text reaches a mail header and a paging
    /// summary through here.
    pub fn summary(&self) -> String {
        single_line(&self.summary_text(&RICH, MAX_ERROR_CHARS))
    }

    /// `error_room` caps the error sample, in characters.
    fn summary_text(&self, p: &Punctuation, error_room: usize) -> String {
        let dash = p.dash;
        let err = || {
            self.error_sample
                .as_deref()
                .map(|e| format!(": {}", truncate_chars_with(e, error_room, p.ellipsis)))
                .unwrap_or_default()
        };
        match self.reason {
            NotificationReason::Opened
            | NotificationReason::Escalated
            | NotificationReason::Reopened
            | NotificationReason::Reminder
            | NotificationReason::MemberDown => format!(
                "{label} {dash} {sev} incident {state}{err}",
                label = self.label(),
                sev = self.severity.as_db_str(),
                state = self.open_state(),
                err = err(),
            ),
            NotificationReason::Resolved => {
                let dur = self
                    .duration_minutes()
                    .map(|m| format!(" after {m}m"))
                    .unwrap_or_default();
                format!(
                    "{label} {dash} incident RESOLVED{dur}",
                    label = self.label()
                )
            }
            NotificationReason::MonitorDeleted => {
                format!(
                    "{label} {dash} {MONITOR_DELETED_MESSAGE}",
                    label = self.label()
                )
            }
            NotificationReason::GroupDeleted => {
                format!(
                    "{label} {dash} {GROUP_DELETED_MESSAGE}",
                    label = self.label()
                )
            }
            NotificationReason::NoData => format!(
                "{label} {dash} NO DATA: monitoring interrupted, no check results received",
                label = self.label()
            ),
            NotificationReason::DataResumed => format!(
                "{label} {dash} monitoring RESUMED, receiving check results again",
                label = self.label()
            ),
            NotificationReason::BelowRule => format!(
                "{label} is {state}{err}",
                label = self.label(),
                state = self.member_state(),
                err = err(),
            ),
        }
    }

    fn body(&self, p: &Punctuation, error_room: usize) -> String {
        let mut out = single_line(&self.summary_text(p, error_room));
        let open = self.reason.awaits_acknowledgement();
        // Only an open incident names its regions; a resolved one is up everywhere.
        if open && let Some(regions) = self.region_summary(|r| r.to_string(), p.separator) {
            out.push('\n');
            out.push_str(&regions);
        }
        if let Some(url) = self.url.as_deref() {
            out.push('\n');
            out.push_str(url);
        }
        // Another tool's alert, not a detection of ours: say which source sent
        // it, as the cards and the email do. After the link, so a message cut
        // to fit an SMS loses this line before the link.
        if open && let Some(source) = self.source.as_deref() {
            out.push_str("\nsent by ");
            out.push_str(&truncate_chars_with(
                &single_line(source),
                MAX_SOURCE_CHARS,
                p.ellipsis,
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::IncidentSeverity;

    fn notice(reason: NotificationReason) -> IncidentNotice {
        IncidentNotice {
            incident_id: Uuid::from_u128(7),
            reason,
            monitor_name: Some("nightly-backup".into()),
            title: None,
            severity: IncidentSeverity::Major,
            urgency: IncidentUrgency::High,
            origin: IncidentOrigin::Monitor,
            started_at: DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            ended_at: None,
            error_sample: Some("job reported failure (exit 137)".into()),
            regions_down: Vec::new(),
            regions_up: Vec::new(),
            url: None,
            source: None,
            note: None,
        }
    }

    #[test]
    fn a_reopen_carries_the_same_evidence_as_the_first_page() {
        let text = notice(NotificationReason::Reopened).plain_text();
        assert!(text.contains("REOPENED"), "{text}");
        assert!(text.contains("exit 137"), "{text}");
        assert!(text.contains("major"), "{text}");
    }

    #[test]
    fn an_alert_names_the_source_that_sent_it() {
        let mut n = notice(NotificationReason::Opened);
        n.monitor_name = None;
        n.origin = IncidentOrigin::Alert;
        n.title = Some("Pod is crash looping".into());
        n.source = Some("prom-prod\nfake line".into());
        n.url = Some("https://app.test/i/7".into());
        let text = n.plain_text();
        assert!(text.ends_with("\nsent by prom-prod fake line"), "{text}");
        assert!(
            text.find("https://app.test/i/7").unwrap() < text.find("sent by").unwrap(),
            "the link comes first, so a cut message keeps it: {text}"
        );

        n.source = Some("x".repeat(100));
        let long = n.plain_text();
        let line = long.lines().last().unwrap();
        assert!(line.chars().count() <= "sent by ".len() + 60, "{line}");

        n.reason = NotificationReason::Resolved;
        assert!(
            !n.plain_text().contains("sent by"),
            "an all-clear leaves it off"
        );

        let monitor = notice(NotificationReason::Opened).plain_text();
        assert!(
            !monitor.contains("sent by"),
            "a monitor's own detection: {monitor}"
        );
    }

    #[test]
    fn an_open_still_reads_as_open() {
        let text = notice(NotificationReason::Opened).plain_text();
        assert!(text.contains("major incident OPEN"), "{text}");
        assert!(!text.contains("REOPENED"), "{text}");
    }
    /// The note rides `plain_text`, which every text transport renders, so a
    /// recipient on Telegram or WhatsApp learns about the hold too, not just
    /// whoever gets the email.
    #[test]
    fn a_note_is_appended_to_the_body_for_every_transport() {
        let mut n = notice(NotificationReason::Opened);
        let plain = n.plain_text();
        n.note = Some("alerts are held while this settles".into());
        let with_note = n.plain_text();

        assert!(
            with_note.starts_with(&plain),
            "the alert itself is unchanged"
        );
        assert!(with_note.ends_with("alerts are held while this settles"));
    }
    /// The summary lands in a mail header and a PagerDuty `payload.summary`,
    /// and the error text it interpolates is customer-controlled.
    #[test]
    fn a_multiline_error_cannot_break_the_summary_into_two_lines() {
        let mut n = notice(NotificationReason::Opened);
        n.error_sample = Some("HTTP 500\r\n<html><body>oops".into());
        let summary = n.summary();

        assert!(
            !summary.contains('\n') && !summary.contains('\r'),
            "{summary}"
        );
        assert!(summary.contains("HTTP 500 <html>"), "text kept: {summary}");
    }

    /// Every text transport gets at most `MAX_ERROR_CHARS` of the error,
    /// ellipsis included, however long the endpoint's answer was.
    #[test]
    fn a_long_error_is_capped_in_every_transports_text() {
        let mut n = notice(NotificationReason::Opened);
        n.error_sample = Some("x".repeat(5_000));
        let text = n.plain_text();
        let error = text.rsplit_once(": ").unwrap().1;
        assert_eq!(error.chars().count(), MAX_ERROR_CHARS, "{text}");
        assert!(error.ends_with('…'), "{text}");
    }
}
