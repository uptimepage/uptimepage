//! What a monitor incident's checks failed with, in the few words an incident
//! report groups by. Read off the stored probe error, never stored itself, so a
//! sharper rule relabels old incidents too.

use crate::domain::{
    ErrorClass, MetricBucket, classify_check_error, is_timeout_error, strip_served_stale,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncidentCause {
    Dns,
    Tls,
    Timeout,
    ConnectionRefused,
    Http5xx,
    Http4xx,
    ContentMismatch,
    Other,
}

impl IncidentCause {
    pub const ALL: &'static [Self] = &[
        Self::Dns,
        Self::Tls,
        Self::Timeout,
        Self::ConnectionRefused,
        Self::Http5xx,
        Self::Http4xx,
        Self::ContentMismatch,
        Self::Other,
    ];

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|c| c.as_str() == key)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dns => "dns",
            Self::Tls => "tls",
            Self::Timeout => "timeout",
            Self::ConnectionRefused => "connection_refused",
            Self::Http5xx => "http_5xx",
            Self::Http4xx => "http_4xx",
            Self::ContentMismatch => "content_mismatch",
            Self::Other => "other",
        }
    }

    pub fn of(error: &str) -> Self {
        let error = probe_error(error);
        match classify_check_error(error) {
            ErrorClass::DnsFailed | ErrorClass::DnsNoRecord | ErrorClass::DnsRecordMismatch => {
                Self::Dns
            }
            ErrorClass::Tls
            | ErrorClass::CertChain
            | ErrorClass::CertExpired
            | ErrorClass::CertNotYetValid
            | ErrorClass::CertRevoked
            | ErrorClass::CertNotTrusted
            | ErrorClass::CertHostnameMismatch
            | ErrorClass::CertInvalid
            | ErrorClass::CertExpiry => Self::Tls,
            ErrorClass::Timeout
            | ErrorClass::ConnectTimeout
            | ErrorClass::NoResponse
            | ErrorClass::BodyTimeout => Self::Timeout,
            // A silent host and a send that failed share the class.
            ErrorClass::PingFailed if strip_served_stale(error).is_some_and(is_timeout_error) => {
                Self::Timeout
            }
            ErrorClass::ConnectionRefused => Self::ConnectionRefused,
            ErrorClass::UnexpectedStatus | ErrorClass::RateLimited => http_cause(error),
            ErrorClass::BodyMatchFailed => Self::ContentMismatch,
            ErrorClass::HeartbeatStateUnavailable
            | ErrorClass::FlowNotConfigured
            | ErrorClass::HeartbeatNotProbed
            | ErrorClass::Body
            | ErrorClass::Decode
            | ErrorClass::CircuitOpen
            | ErrorClass::Connect
            | ErrorClass::ConnectionReset
            | ErrorClass::HostUnreachable
            | ErrorClass::NetworkUnreachable
            | ErrorClass::Transport
            | ErrorClass::PingFailed
            | ErrorClass::WhoisLookup
            | ErrorClass::RdapLookup
            | ErrorClass::BodyOverCap
            | ErrorClass::AddressNotAllowed
            | ErrorClass::DomainExpiry
            | ErrorClass::FlowStep
            | ErrorClass::HeartbeatJob
            | ErrorClass::HeartbeatMissed
            | ErrorClass::ManualState
            | ErrorClass::Other => Self::Other,
        }
    }
}

/// An incident's sample can follow the probe error with the edge diagnosis,
/// its guidance and the region vote. A JSON error carries none of them, and its
/// record values may contain the separator.
fn probe_error(sample: &str) -> &str {
    if strip_served_stale(sample).is_some_and(|raw| raw.starts_with('{')) {
        return sample;
    }
    sample.split(" · ").next().unwrap_or(sample)
}

/// `unexpected status 503` and `rate-limited 429 (Retry-After: 30)` lead with
/// the code; a 3xx or a 2xx the monitor did not expect is neither family.
fn http_cause(error: &str) -> IncidentCause {
    let code = strip_served_stale(error)
        .and_then(|raw| {
            raw.strip_prefix("unexpected status ")
                .or_else(|| raw.strip_prefix("rate-limited "))
        })
        .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|digits| digits.parse::<u16>().ok());
    match code {
        Some(400..=499) => IncidentCause::Http4xx,
        Some(500..=599) => IncidentCause::Http5xx,
        _ => IncidentCause::Other,
    }
}

/// Incidents per cause, added up as their errors arrive, so a long window
/// holds one counter per cause rather than every distinct error.
#[derive(Debug, Default)]
pub struct CauseTally(Vec<(IncidentCause, u64)>);

impl CauseTally {
    pub fn add(&mut self, error: &str, incidents: u64) {
        let cause = IncidentCause::of(error);
        match self.0.iter_mut().find(|(seen, _)| *seen == cause) {
            Some((_, count)) => *count += incidents,
            None => self.0.push((cause, incidents)),
        }
    }

    /// One bucket per cause seen, most first.
    pub fn into_buckets(self) -> Vec<MetricBucket> {
        MetricBucket::ranked(
            self.0
                .into_iter()
                .map(|(cause, count)| (cause.as_str().to_string(), count)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{CheckDiagnostic, DiagnosticEvidence};

    #[test]
    fn every_emitted_shape_lands_in_its_cause() {
        let cases = [
            ("dns: domain not found", IncidentCause::Dns),
            ("dns: no address records", IncidentCause::Dns),
            ("dns: lookup timed out", IncidentCause::Dns),
            ("dns: server failure", IncidentCause::Dns),
            (
                r#"{"domain":"example.com","record_type":"A","answers":[]}"#,
                IncidentCause::Dns,
            ),
            ("tls handshake reset", IncidentCause::Tls),
            ("tls handshake closed early", IncidentCause::Tls),
            ("certificate expired", IncidentCause::Tls),
            ("certificate chain incomplete", IncidentCause::Tls),
            ("certificate hostname mismatch", IncidentCause::Tls),
            (
                r#"{"days_remaining":12,"subject_common_name":"example.com"}"#,
                IncidentCause::Tls,
            ),
            ("timeout", IncidentCause::Timeout),
            ("connect timeout", IncidentCause::Timeout),
            ("no response", IncidentCause::Timeout),
            ("body timeout", IncidentCause::Timeout),
            (
                "no echo reply from 192.0.2.1 within 1000ms",
                IncidentCause::Timeout,
            ),
            ("connection refused", IncidentCause::ConnectionRefused),
            ("unexpected status 500", IncidentCause::Http5xx),
            (
                "unexpected status 502 · origin unreachable behind the Cloudflare edge",
                IncidentCause::Http5xx,
            ),
            ("rate-limited 503", IncidentCause::Http5xx),
            ("unexpected status 404", IncidentCause::Http4xx),
            ("rate-limited 429 (Retry-After: 30)", IncidentCause::Http4xx),
            ("body match failed", IncidentCause::ContentMismatch),
        ];
        for (error, cause) in cases {
            assert_eq!(IncidentCause::of(error), cause, "{error}");
        }
    }

    #[test]
    fn the_edge_diagnosis_on_an_incident_sample_does_not_hide_the_failure() {
        let edge = CheckDiagnostic::origin_unreachable(vec![DiagnosticEvidence::EdgeServer], false);
        for (error, cause) in [
            ("body timeout", IncidentCause::Timeout),
            ("body match failed", IncidentCause::ContentMismatch),
            ("unexpected status 522", IncidentCause::Http5xx),
        ] {
            let sample = format!(
                "{} · {} · 2/3 failing regions agree",
                edge.attributed(error),
                edge.guidance()
            );
            assert_eq!(IncidentCause::of(&sample), cause, "{sample}");
        }
    }

    #[test]
    fn a_record_value_holding_the_separator_stays_one_dns_error() {
        let sample = r#"{"domain":"example.com","record_type":"TXT","answers":["Acme · site verification"],"missing":["v=spf1 -all"]}"#;
        assert_eq!(IncidentCause::of(sample), IncidentCause::Dns);
    }

    #[test]
    fn failures_outside_the_named_causes_are_other() {
        for error in [
            "unexpected status 301",
            "unexpected status 200",
            "echo to 192.0.2.1 failed: permission denied",
            "connection reset",
            "host unreachable",
            "no ping for 300s, expected every 60s (+30s grace)",
            "step 2/5 goto: timed out loading the page",
            "marked down",
            r#"{"days_remaining":-3,"domain":"example.com"}"#,
            "redirect loop",
        ] {
            assert_eq!(IncidentCause::of(error), IncidentCause::Other, "{error}");
        }
    }

    #[test]
    fn a_stale_served_error_counts_as_the_failure_it_carries() {
        assert_eq!(
            IncidentCause::of("served_stale: last_verified_age_secs=60; unexpected status 503"),
            IncidentCause::Http5xx
        );
        assert_eq!(
            IncidentCause::of(
                "served_stale: last_verified_age_secs=60; no echo reply from 192.0.2.1 within 1000ms"
            ),
            IncidentCause::Timeout
        );
    }

    fn tally(errors: &[(&str, u64)]) -> Vec<(String, u64)> {
        let mut tally = CauseTally::default();
        for (error, n) in errors {
            tally.add(error, *n);
        }
        tally
            .into_buckets()
            .into_iter()
            .map(|b| (b.key, b.count))
            .collect()
    }

    #[test]
    fn tally_merges_errors_of_one_cause_most_first() {
        let got = tally(&[
            ("connect timeout", 3),
            ("unexpected status 503", 2),
            ("no response", 4),
            ("unexpected status 502", 2),
        ]);
        assert_eq!(got, [("timeout".into(), 7), ("http_5xx".into(), 4)]);
    }

    #[test]
    fn tally_breaks_count_ties_by_key() {
        let got = tally(&[("connection refused", 1), ("body match failed", 1)]);
        assert_eq!(
            got,
            [
                ("connection_refused".into(), 1),
                ("content_mismatch".into(), 1)
            ]
        );
    }
}
