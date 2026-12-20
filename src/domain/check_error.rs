//! Single source for turning a probe's terse error code into display text,
//! shared by the web views, the JSON API, and MCP, plus the bounded
//! classification of that same code for operator metrics.

use std::net::IpAddr;

use crate::domain::{
    CheckDetails, CheckDiagnostic, CheckDiagnosticKind, CheckResult, CheckStatus, DnsDetails,
    DnsRecordType, expiry_words, is_breaker_skip, names_a_host, strip_served_stale,
};

pub fn humanize_check_error(raw: &str) -> String {
    let raw = match strip_served_stale(raw) {
        Some(r) => r,
        None => return "using last known result".into(),
    };
    if raw.starts_with('{') {
        if let Ok(dns) = serde_json::from_str::<DnsDetails>(raw) {
            return dns_label(&dns);
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(raw)
            && let Some(days) = v.get("days_remaining").and_then(|d| d.as_i64())
        {
            if let Some(cn) = v.get("subject_common_name").and_then(|s| s.as_str()) {
                return fmt_days_label("cert", days, cn);
            }
            if let Some(domain) = v.get("domain").and_then(|s| s.as_str()) {
                return fmt_days_label("domain", days, domain);
            }
        }
        // Never hand a raw JSON blob to a reader.
        return "check failed".into();
    }
    match raw {
        "timeout" => "timed out".into(),
        "circuit_open" => "skipped after repeated failures".into(),
        "connect timeout" => "couldn't connect (timed out)".into(),
        "no response" => "connected, but no response (timed out)".into(),
        "body timeout" => "response body timed out".into(),
        "tls" => "TLS handshake failed".into(),
        "tls handshake rejected" => "server rejected the TLS handshake".into(),
        "tls version or cipher mismatch" => "no TLS version or cipher in common".into(),
        "malformed tls response" => "malformed TLS response".into(),
        "tls handshake reset" => "TLS handshake reset".into(),
        "tls handshake closed early" => "server closed the TLS handshake early".into(),
        "certificate chain incomplete" => {
            "incomplete certificate chain (server sent only its own certificate)".into()
        }
        "certificate self-signed" => "self-signed certificate".into(),
        "connect" => "connection failed".into(),
        "address not allowed" => PRIVATE_ADDRESS.into(),
        "transport" => "transport error".into(),
        "reset before response" => "server reset the connection before responding".into(),
        "closed before response" => "server closed the connection before responding".into(),
        "invalid response" => "server sent an invalid HTTP response".into(),
        "response headers too large" => "response headers exceed the probe's limit".into(),
        "h2 protocol error" => "HTTP/2 protocol error".into(),
        "h2 internal error" => "server reported an HTTP/2 internal error".into(),
        "h2 stream refused" => "server refused the HTTP/2 stream".into(),
        "h2 stream cancelled" => "server cancelled the HTTP/2 stream".into(),
        "h2 enhance your calm" => {
            "server throttled the connection (HTTP/2 ENHANCE_YOUR_CALM)".into()
        }
        "dns: domain not found" => "domain not found (DNS)".into(),
        "dns: no address records" => "no DNS address records".into(),
        "dns: no IPv4 address" => "no IPv4 address (DNS A record)".into(),
        "dns: no IPv6 address" => "no IPv6 address (DNS AAAA record)".into(),
        "dns: lookup timed out" => "DNS lookup timed out".into(),
        "dns: lookup failed" => "DNS lookup failed".into(),
        "dns: server failure" => "DNS server failure (SERVFAIL)".into(),
        "dns: query refused" => "DNS server refused the query (REFUSED)".into(),
        other => humanize_prefixed(other),
    }
}

const PRIVATE_ADDRESS: &str = "resolves to a private or reserved address";

/// The request-phase fallbacks carry the peer's own text after a stable
/// prefix; only the prefix is reworded.
fn humanize_prefixed(raw: &str) -> String {
    // The host is already on the page beside the error.
    if raw.starts_with("no allowed addresses for ") {
        return PRIVATE_ADDRESS.into();
    }
    if let Some(rest) = raw.strip_prefix("transport: ") {
        return format!("transport error: {rest}");
    }
    if let Some(rest) = raw.strip_prefix("h2 rejected locally: ") {
        return format!(
            "HTTP/2 exchange rejected by the probe ({rest}): malformed frames, or over its limits"
        );
    }
    if let Some(rest) = raw.strip_prefix("h2 ") {
        return format!("HTTP/2 error: {rest}");
    }
    raw.into()
}

/// Who failed. Only `Internal` is alertable — the other three persist
/// legitimately for hours whenever customer sites are down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorFamily {
    /// This node could not run the check at all. Nothing here depends on what
    /// the target did, so none of it has an honest steady state.
    Internal,
    Transport,
    Verdict,
    /// Unclassified free text. Its size measures what the taxonomy still misses.
    Other,
}

impl ErrorFamily {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Internal => "internal",
            Self::Transport => "transport",
            Self::Verdict => "verdict",
            Self::Other => "other",
        }
    }
}

/// A probe error reduced to a fixed set of names. Raw errors interpolate
/// hostnames, IPs and vendor text, so they are unbounded and carry customer
/// data; they can never label a metric, and a class can.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorClass {
    HeartbeatStateUnavailable,
    FlowNotConfigured,
    HeartbeatNotProbed,
    Body,
    Decode,
    CircuitOpen,
    Timeout,
    ConnectTimeout,
    Connect,
    ConnectionRefused,
    ConnectionReset,
    HostUnreachable,
    NetworkUnreachable,
    NoResponse,
    Tls,
    Transport,
    BodyTimeout,
    DnsFailed,
    PingFailed,
    WhoisLookup,
    RdapLookup,
    UnexpectedStatus,
    RateLimited,
    BodyMatchFailed,
    BodyOverCap,
    DnsNoRecord,
    DnsRecordMismatch,
    AddressNotAllowed,
    CertChain,
    CertExpired,
    CertNotYetValid,
    CertRevoked,
    CertNotTrusted,
    CertHostnameMismatch,
    CertInvalid,
    CertExpiry,
    DomainExpiry,
    FlowStep,
    HeartbeatJob,
    HeartbeatMissed,
    ManualState,
    Other,
}

impl ErrorClass {
    /// Lets a sweep zero the classes it did not see; an unwritten gauge freezes
    /// at its last value and the alert on it never clears.
    pub const ALL: &'static [ErrorClass] = &[
        Self::HeartbeatStateUnavailable,
        Self::FlowNotConfigured,
        Self::HeartbeatNotProbed,
        Self::Body,
        Self::Decode,
        Self::CircuitOpen,
        Self::Timeout,
        Self::ConnectTimeout,
        Self::Connect,
        Self::ConnectionRefused,
        Self::ConnectionReset,
        Self::HostUnreachable,
        Self::NetworkUnreachable,
        Self::NoResponse,
        Self::Tls,
        Self::Transport,
        Self::BodyTimeout,
        Self::DnsFailed,
        Self::PingFailed,
        Self::WhoisLookup,
        Self::RdapLookup,
        Self::UnexpectedStatus,
        Self::RateLimited,
        Self::BodyMatchFailed,
        Self::BodyOverCap,
        Self::DnsNoRecord,
        Self::DnsRecordMismatch,
        Self::AddressNotAllowed,
        Self::CertChain,
        Self::CertExpired,
        Self::CertNotYetValid,
        Self::CertRevoked,
        Self::CertNotTrusted,
        Self::CertHostnameMismatch,
        Self::CertInvalid,
        Self::CertExpiry,
        Self::DomainExpiry,
        Self::FlowStep,
        Self::HeartbeatJob,
        Self::HeartbeatMissed,
        Self::ManualState,
        Self::Other,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HeartbeatStateUnavailable => "heartbeat_state_unavailable",
            Self::FlowNotConfigured => "flow_not_configured",
            Self::HeartbeatNotProbed => "heartbeat_not_probed",
            Self::Body => "body",
            Self::Decode => "decode",
            Self::CircuitOpen => "circuit_open",
            Self::Timeout => "timeout",
            Self::ConnectTimeout => "connect_timeout",
            Self::Connect => "connect",
            Self::ConnectionRefused => "connection_refused",
            Self::ConnectionReset => "connection_reset",
            Self::HostUnreachable => "host_unreachable",
            Self::NetworkUnreachable => "network_unreachable",
            Self::NoResponse => "no_response",
            Self::Tls => "tls",
            Self::Transport => "transport",
            Self::BodyTimeout => "body_timeout",
            Self::DnsFailed => "dns_failed",
            Self::PingFailed => "ping_failed",
            Self::WhoisLookup => "whois_lookup",
            Self::RdapLookup => "rdap_lookup",
            Self::UnexpectedStatus => "unexpected_status",
            Self::RateLimited => "rate_limited",
            Self::BodyMatchFailed => "body_match_failed",
            Self::BodyOverCap => "body_over_cap",
            Self::DnsNoRecord => "dns_no_record",
            Self::DnsRecordMismatch => "dns_record_mismatch",
            Self::AddressNotAllowed => "address_not_allowed",
            Self::CertChain => "cert_chain",
            Self::CertExpired => "cert_expired",
            Self::CertNotYetValid => "cert_not_yet_valid",
            Self::CertRevoked => "cert_revoked",
            Self::CertNotTrusted => "cert_not_trusted",
            Self::CertHostnameMismatch => "cert_hostname_mismatch",
            Self::CertInvalid => "cert_invalid",
            Self::CertExpiry => "cert_expiry",
            Self::DomainExpiry => "domain_expiry",
            Self::FlowStep => "flow_step",
            Self::HeartbeatJob => "heartbeat_job",
            Self::HeartbeatMissed => "heartbeat_missed",
            Self::ManualState => "manual_state",
            Self::Other => "other",
        }
    }

    pub const fn family(self) -> ErrorFamily {
        match self {
            Self::HeartbeatStateUnavailable
            | Self::FlowNotConfigured
            | Self::HeartbeatNotProbed => ErrorFamily::Internal,
            Self::Timeout
            | Self::ConnectTimeout
            | Self::Connect
            | Self::ConnectionRefused
            | Self::ConnectionReset
            | Self::HostUnreachable
            | Self::NetworkUnreachable
            | Self::NoResponse
            | Self::Tls
            | Self::Transport
            // A slow origin starves the body read like any other phase.
            | Self::BodyTimeout
            // A mid-stream read failure is the connection dying, not us, and a
            // body that will not decode is bytes the origin mangled. Refusing an
            // oversized one is our decision, so that is `BodyOverCap` below.
            | Self::Body
            | Self::Decode
            // An open breaker on a target that keeps failing is honest.
            | Self::CircuitOpen
            | Self::DnsFailed
            | Self::PingFailed
            | Self::WhoisLookup
            | Self::RdapLookup => ErrorFamily::Transport,
            Self::UnexpectedStatus
            | Self::RateLimited
            | Self::BodyMatchFailed
            // Either cap with a body assertion on it is a settled fact about
            // the page, like a failed match.
            | Self::BodyOverCap
            | Self::DnsNoRecord
            // The records the owner pinned are not what resolved.
            | Self::DnsRecordMismatch
            // The target resolved to an address policy forbids probing.
            | Self::AddressNotAllowed
            | Self::CertChain
            // A certificate the target presented and we refused. Persists until
            // they reissue, so none of these can ever be `Internal`.
            | Self::CertExpired
            | Self::CertNotYetValid
            | Self::CertRevoked
            | Self::CertNotTrusted
            | Self::CertHostnameMismatch
            | Self::CertInvalid
            | Self::CertExpiry
            | Self::DomainExpiry
            | Self::FlowStep
            | Self::HeartbeatJob
            | Self::HeartbeatMissed
            | Self::ManualState => ErrorFamily::Verdict,
            Self::Other => ErrorFamily::Other,
        }
    }

    /// What an `error` of this class reads as when the target, not the probe,
    /// is why no verdict came back. Unreachable: no connection or TLS session
    /// could be set up, a refusal included, since the host turned the probe
    /// away. `Timeout` can also land after connect, on an HTTP check whose host
    /// accepted and then sent nothing, but the stored reason does not say which
    /// phase ran out, and on a TCP or certificate check it is a connect that
    /// never finished. Not responding: connected, then nothing came back in
    /// time. `Transport` and a broken body are neither: the host answered.
    pub const fn target_word(self) -> Option<&'static str> {
        match self {
            Self::Timeout
            | Self::ConnectTimeout
            | Self::Connect
            | Self::ConnectionRefused
            | Self::ConnectionReset
            | Self::HostUnreachable
            | Self::NetworkUnreachable
            | Self::Tls => Some(UNREACHABLE),
            Self::NoResponse => Some(NOT_RESPONDING),
            _ => None,
        }
    }
}

pub const UNREACHABLE: &str = "unreachable";
pub const NOT_RESPONDING: &str = "not responding";

/// The word a result's status reads as. A stored `error` means the probe
/// reached no verdict, which a reader takes for the monitoring failing, so one
/// the target caused says what the target did instead. `error` stays for
/// failures on the probe's side. A breaker skip repeats the failure that
/// opened the breaker, so it reads the same as the checks around it.
pub fn status_word(status: CheckStatus, error: Option<&str>) -> &'static str {
    if status != CheckStatus::Error {
        return status.as_str();
    }
    error
        .and_then(strip_served_stale)
        .and_then(|raw| classify_check_error(raw).target_word())
        .unwrap_or(status.as_str())
}

/// A probe that spent its whole budget waiting on the target. Matched on the
/// emitters' own strings: a class cannot tell a DNS lookup that timed out from
/// one that failed, or a silent ping host from a send error.
pub fn is_timeout_error(raw: &str) -> bool {
    matches!(
        raw,
        "timeout" | "connect timeout" | "no response" | "body timeout" | "dns: lookup timed out"
    ) || raw.starts_with("no echo reply from ")
}

pub fn classify_check_error(raw: &str) -> ErrorClass {
    // A skipped check repeats a timeout no probe saw this time, so it counts
    // as skipped, not as another timeout.
    if is_breaker_skip(raw) {
        return ErrorClass::CircuitOpen;
    }
    // Any other stale-served error carries the payload it stood in for, so the
    // payload's own class wins. A bare annotation would be unclassified, which
    // `Other` reports honestly rather than inventing a class for it.
    let Some(raw) = strip_served_stale(raw) else {
        return ErrorClass::Other;
    };
    if raw.starts_with('{') {
        return classify_json(raw);
    }
    match raw {
        "body" => return ErrorClass::Body,
        "decode" => return ErrorClass::Decode,
        "heartbeat state unavailable on this node" => {
            return ErrorClass::HeartbeatStateUnavailable;
        }
        "flow engine not configured on this node" => return ErrorClass::FlowNotConfigured,
        "passive monitors are evaluated on the control plane, not probed" => {
            return ErrorClass::HeartbeatNotProbed;
        }
        "circuit_open" => return ErrorClass::CircuitOpen,
        "timeout" => return ErrorClass::Timeout,
        "connect timeout" => return ErrorClass::ConnectTimeout,
        "connect" => return ErrorClass::Connect,
        // Mirrors `tcp_reason` in http_client::connector — keep the two in step.
        "connection refused" => return ErrorClass::ConnectionRefused,
        "connection reset" => return ErrorClass::ConnectionReset,
        "host unreachable" => return ErrorClass::HostUnreachable,
        "network unreachable" => return ErrorClass::NetworkUnreachable,
        "address not allowed" => return ErrorClass::AddressNotAllowed,
        crate::domain::check::MAIL_PORT_REFUSED => return ErrorClass::AddressNotAllowed,
        // Mirrors `tls_reason` in the same module.
        "certificate expired" => return ErrorClass::CertExpired,
        "certificate not yet valid" => return ErrorClass::CertNotYetValid,
        "certificate revoked" => return ErrorClass::CertRevoked,
        "certificate not trusted" | "certificate self-signed" => {
            return ErrorClass::CertNotTrusted;
        }
        "certificate hostname mismatch" => return ErrorClass::CertHostnameMismatch,
        "certificate invalid" => return ErrorClass::CertInvalid,
        "rdap timeout" | "rdap throttled" => return ErrorClass::RdapLookup,
        "no response" => return ErrorClass::NoResponse,
        "tls" => return ErrorClass::Tls,
        // The TLS-phase reasons share `Tls`: the class is what dashboards
        // aggregate on and the phase has not changed, only how precisely the
        // customer is told about it.
        "tls handshake rejected"
        | "tls version or cipher mismatch"
        | "malformed tls response"
        | "tls handshake reset"
        | "tls handshake closed early" => return ErrorClass::Tls,
        // Mirrors `classify_hyper_error` in worker::http_check: the request
        // phase, after connect and TLS both succeeded.
        "transport"
        | "reset before response"
        | "closed before response"
        | "invalid response"
        | "response headers too large"
        | "h2 protocol error"
        | "h2 internal error"
        | "h2 stream refused"
        | "h2 stream cancelled"
        | "h2 enhance your calm" => return ErrorClass::Transport,
        "body timeout" => return ErrorClass::BodyTimeout,
        "body match failed" => return ErrorClass::BodyMatchFailed,
        "dns: domain not found"
        | "dns: no address records"
        | "dns: no IPv4 address"
        | "dns: no IPv6 address" => {
            return ErrorClass::DnsNoRecord;
        }
        "server returned no certificate chain"
        | "empty certificate chain"
        | "certificate chain incomplete" => {
            return ErrorClass::CertChain;
        }
        _ => {}
    }
    // Matched by stem: the worker interpolates the cap it compiled with, and
    // there are two of them, raw and decoded.
    if raw.starts_with("body over the ")
        && (raw.ends_with(" read cap") || raw.ends_with(" decoded cap"))
    {
        return ErrorClass::BodyOverCap;
    }
    if raw.starts_with("unexpected status ") {
        return ErrorClass::UnexpectedStatus;
    }
    if raw.starts_with("rate-limited ") {
        return ErrorClass::RateLimited;
    }
    if raw.starts_with("dns: ") {
        return ErrorClass::DnsFailed;
    }
    // `h2 <REASON>` for the rarer GOAWAY/RST_STREAM codes and `transport: <root
    // cause>` for anything hyper raised without a mapped shape.
    if raw.starts_with("h2 ") || raw.starts_with("transport: ") {
        return ErrorClass::Transport;
    }
    if raw.starts_with("parsing leaf certificate: ") {
        return ErrorClass::CertChain;
    }
    // The non-HTTP kinds interpolate the host into the SSRF rejection, so this
    // is the same condition HTTP reports as the exact `address not allowed`.
    if raw.starts_with("no allowed addresses for ") {
        return ErrorClass::AddressNotAllowed;
    }
    // `echo to <ip> failed: …` and `no echo reply from <ip> within <n>ms` both
    // interpolate the address, so neither can be matched whole.
    if raw.starts_with("echo to ") || raw.starts_with("no echo reply from ") {
        return ErrorClass::PingFailed;
    }
    if raw.starts_with("connecting to WHOIS server ")
        || raw.starts_with("sending WHOIS query to ")
        || raw.starts_with("reading WHOIS response from ")
    {
        return ErrorClass::WhoisLookup;
    }
    if raw.starts_with("invalid RDAP base url ") || raw.starts_with("building RDAP request for ") {
        return ErrorClass::RdapLookup;
    }
    if raw.starts_with("job reported failure") || raw.starts_with("job started ") {
        return ErrorClass::HeartbeatJob;
    }
    if raw.starts_with("no ping for ") {
        return ErrorClass::HeartbeatMissed;
    }
    if raw.starts_with("marked down") || raw.starts_with("marked degraded") {
        return ErrorClass::ManualState;
    }
    // `step N/M op: reason`
    if raw.starts_with("step ") && raw.contains(": ") {
        return ErrorClass::FlowStep;
    }
    ErrorClass::Other
}

fn classify_json(raw: &str) -> ErrorClass {
    if let Ok(dns) = serde_json::from_str::<DnsDetails>(raw) {
        return if dns.answers.is_empty() {
            ErrorClass::DnsNoRecord
        } else {
            ErrorClass::DnsRecordMismatch
        };
    }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) else {
        return ErrorClass::Other;
    };
    if v.get("days_remaining").is_none() {
        return ErrorClass::Other;
    }
    if v.get("subject_common_name").is_some() {
        return ErrorClass::CertExpiry;
    }
    if v.get("domain").is_some() {
        return ErrorClass::DomainExpiry;
    }
    ErrorClass::Other
}

/// What a check's result most likely means to whoever is setting the monitor
/// up, and what to try. Read off the result when it is shown and never stored,
/// so an old row cannot outlive the advice it was written with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CheckHint {
    IcmpNoReply,
    PrivateAddress,
    HandshakeDropped,
    NameNotPublic,
    NoAnswer,
    AccessRefused,
    NotFound,
    /// A pass: the name resolves, which says nothing about the host.
    ResolvesOnly,
    /// A pass to an address the probes refuse, so no check reaches the host
    /// through it.
    ResolvesToPrivate,
    /// Refused from some regions while another gets through: the target
    /// blocks where the probe comes from, not the check.
    RefusedInSomeRegions,
}

impl CheckHint {
    /// Stable for API and MCP clients; the text is free to be reworded.
    pub const fn code(self) -> &'static str {
        match self {
            Self::IcmpNoReply => "icmp_no_reply",
            Self::PrivateAddress => "private_address",
            Self::HandshakeDropped => "handshake_dropped",
            Self::NameNotPublic => "name_not_public",
            Self::NoAnswer => "no_answer",
            Self::AccessRefused => "access_refused",
            Self::NotFound => "not_found",
            Self::ResolvesOnly => "resolves_only",
            Self::ResolvesToPrivate => "resolves_to_private",
            Self::RefusedInSomeRegions => "refused_in_some_regions",
        }
    }

    pub const fn text(self) -> &'static str {
        match self {
            Self::IcmpNoReply => {
                "No reply to ping. Many firewalls drop ICMP, so a host can be up and still fail this check. A TCP or HTTP check on a port the service listens on tells you more."
            }
            Self::PrivateAddress => {
                "This host resolves to a private or reserved address. Probes run outside your network and do not connect to those."
            }
            Self::HandshakeDropped => {
                "The server accepted the connection, then dropped it before TLS finished. A firewall or allowlist that refuses clients from outside looks like this."
            }
            Self::NameNotPublic => {
                "Public DNS has no address for this name. A name that resolves only inside your network cannot be checked from outside."
            }
            Self::NoAnswer => {
                "The connection never completed. A firewall that silently drops traffic from outside looks like this, so check the port is open to the internet."
            }
            Self::AccessRefused => {
                "The server answered and refused the request. If the page needs a sign-in or blocks automated clients, check a public health endpoint, send credentials in a header, or expect this status."
            }
            Self::NotFound => "The server answered, but nothing is at this path. Check the URL.",
            Self::ResolvesOnly => {
                "The name resolves, and that is all a DNS check verifies: it stays up whether or not the host answers. To know the host is up, add a TCP or HTTP check on a port the service listens on, or a ping check for a host with none."
            }
            Self::ResolvesToPrivate => {
                "The name resolves to a private or reserved address, and that is all a DNS check verifies. Probes do not connect to those, so no check reaches the host through this address. If the host has no public address, a heartbeat sent by a job inside your network tells you it is up."
            }
            Self::RefusedInSomeRegions => {
                "Some regions are refused while others get through, so the site or a firewall in front of it blocks traffic from where those checks come from. Allow the check past the block with a secret header it sends, or remove the refused regions from this monitor."
            }
        }
    }

    /// Docs path, under the docs root, for the hints that come down to a
    /// target the probes cannot reach from outside, or to what a check covers.
    pub const fn docs_path(self) -> Option<&'static str> {
        match self {
            Self::IcmpNoReply
            | Self::PrivateAddress
            | Self::HandshakeDropped
            | Self::NameNotPublic
            | Self::NoAnswer => Some(UNREACHABLE_DOCS_PATH),
            Self::ResolvesOnly | Self::ResolvesToPrivate => Some(DNS_DOCS_PATH),
            Self::RefusedInSomeRegions => Some(REFUSED_IN_SOME_REGIONS_DOCS_PATH),
            Self::AccessRefused | Self::NotFound => None,
        }
    }
}

const UNREACHABLE_DOCS_PATH: &str =
    "/monitor-types#a-new-monitor-fails-but-the-service-works-for-you";
const DNS_DOCS_PATH: &str = "/monitor-types#dns";
const REFUSED_IN_SOME_REGIONS_DOCS_PATH: &str = "/monitor-types#refused-from-some-regions";

/// The server or an edge in front of it would not serve this client: a block
/// the probe recognised, or a status that means the same.
pub fn is_refusal(error: Option<&str>, diagnostic: Option<CheckDiagnosticKind>) -> bool {
    diagnostic == Some(CheckDiagnosticKind::AccessInterference)
        || error
            .and_then(strip_served_stale)
            .and_then(|raw| raw.strip_prefix("unexpected status "))
            .is_some_and(|code| matches!(code, "403" | "451"))
}

/// Narrows inside the class where the class is wider than the advice: a class
/// is a metric label, so it cannot be split to fit a sentence.
fn hint_for_check_error(raw: &str) -> Option<CheckHint> {
    // A check the breaker skipped repeats a timeout, and gets that timeout's hint.
    let raw = strip_served_stale(raw)?;
    match classify_check_error(raw) {
        // `echo to <ip> failed` is the probe failing to send, not a silent host.
        ErrorClass::PingFailed if is_timeout_error(raw) => Some(CheckHint::IcmpNoReply),
        ErrorClass::AddressNotAllowed if raw != crate::domain::check::MAIL_PORT_REFUSED => {
            Some(CheckHint::PrivateAddress)
        }
        ErrorClass::Tls if matches!(raw, "tls handshake reset" | "tls handshake closed early") => {
            Some(CheckHint::HandshakeDropped)
        }
        // A DNS check reports a document instead, and an empty answer there is
        // the thing it was asked to watch. A name missing in one forced family
        // still resolves.
        ErrorClass::DnsNoRecord
            if matches!(raw, "dns: domain not found" | "dns: no address records") =>
        {
            Some(CheckHint::NameNotPublic)
        }
        ErrorClass::ConnectTimeout => Some(CheckHint::NoAnswer),
        ErrorClass::UnexpectedStatus => match raw.strip_prefix("unexpected status ")? {
            "401" | "403" => Some(CheckHint::AccessRefused),
            "404" => Some(CheckHint::NotFound),
            _ => None,
        },
        _ => None,
    }
}

/// One address for a host's name reads as a server, and a green DNS check on
/// a server reads as the server being up. Several addresses, an apex, a
/// wildcard or an asserted answer is someone watching the records themselves.
/// `reachable` is whether the probes would connect to an address.
fn hint_for_pass(result: &CheckResult, reachable: impl Fn(IpAddr) -> bool) -> Option<CheckHint> {
    let Some(CheckDetails::Dns(dns)) = &result.details else {
        return None;
    };
    let [answer] = dns.answers.as_slice() else {
        return None;
    };
    let address = matches!(dns.record_type, DnsRecordType::A | DnsRecordType::Aaaa);
    let host_name = !dns.domain.starts_with("*.") && names_a_host(&dns.domain);
    if result.status != CheckStatus::Up || dns.matched.is_some() || !address || !host_name {
        return None;
    }
    let refused = answer.parse::<IpAddr>().is_ok_and(|ip| !reachable(ip));
    Some(if refused {
        CheckHint::ResolvesToPrivate
    } else {
        CheckHint::ResolvesOnly
    })
}

/// What to try about a result: a failure a different check or target would
/// fix, or a pass that proves less than it seems to. A diagnostic rests on
/// evidence the probe saw, so its guidance takes the place of a hint, which
/// has only the error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckAdvice {
    Diagnosed(CheckDiagnosticKind),
    Hint(CheckHint),
}

impl CheckAdvice {
    pub fn of(error: Option<&str>, diagnostic: Option<CheckDiagnosticKind>) -> Option<Self> {
        match diagnostic {
            Some(kind) => Some(Self::Diagnosed(kind)),
            None => hint_for_check_error(error?).map(Self::Hint),
        }
    }

    /// `reachable` is whether the probes would connect to an address, which
    /// the deployment's private-target policy decides.
    pub fn for_result(result: &CheckResult, reachable: impl Fn(IpAddr) -> bool) -> Option<Self> {
        Self::of(
            result.error.as_deref(),
            result.diagnostic.as_ref().map(|d| d.kind),
        )
        .or_else(|| hint_for_pass(result, reachable).map(Self::Hint))
    }

    /// Where it came from, for API clients.
    pub const fn source(self) -> &'static str {
        match self {
            Self::Diagnosed(_) => "diagnostic",
            Self::Hint(_) => "hint",
        }
    }

    /// How a page labels it: the drawer already calls a diagnostic's guidance
    /// `recommended`.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Diagnosed(_) => "recommended",
            Self::Hint(_) => "hint",
        }
    }

    pub const fn code(self) -> &'static str {
        match self {
            Self::Diagnosed(kind) => kind.as_str(),
            Self::Hint(hint) => hint.code(),
        }
    }

    pub const fn text(self) -> &'static str {
        match self {
            Self::Diagnosed(kind) => kind.guidance(),
            Self::Hint(hint) => hint.text(),
        }
    }

    pub const fn docs_path(self) -> Option<&'static str> {
        match self {
            Self::Diagnosed(_) => None,
            Self::Hint(hint) => hint.docs_path(),
        }
    }

    pub const fn hint(self) -> Option<CheckHint> {
        match self {
            Self::Diagnosed(_) => None,
            Self::Hint(hint) => Some(hint),
        }
    }

    /// The advice every region agrees on. One region failing its own way, or
    /// passing, makes the failure a matter of the path there, not of the
    /// monitor.
    pub fn agreed(per_region: impl IntoIterator<Item = Option<Self>>) -> Option<Self> {
        let mut advice = per_region.into_iter();
        let first = advice.next()??;
        advice.all(|other| other == Some(first)).then_some(first)
    }
}

/// The error in a reader's words, with what a diagnostic attributes it to.
pub fn explain_check_error(
    error: Option<&str>,
    diagnostic: Option<&CheckDiagnostic>,
) -> Option<String> {
    let text = error.map(humanize_check_error);
    match diagnostic {
        Some(diagnostic) => Some(diagnostic.attributed(text.as_deref().unwrap_or_default())),
        None => text,
    }
}

// Counts, not values: the share page shows this line, and answers stay off
// it like every other address.
fn dns_label(dns: &DnsDetails) -> String {
    let kind = dns.record_type.as_str();
    let what = match (&dns.missing, &dns.unexpected) {
        _ if dns.answers.is_empty() => format!("no {kind} records"),
        (Some(missing), Some(unexpected)) => {
            let counts: Vec<String> =
                [(missing.len(), "missing"), (unexpected.len(), "unexpected")]
                    .into_iter()
                    .filter(|(n, _)| *n > 0)
                    .map(|(n, word)| format!("{n} {word}"))
                    .collect();
            format!("{kind} records changed: {}", counts.join(", "))
        }
        _ => format!("no {kind} record has the expected value"),
    };
    format!("{what} · {}", dns.domain)
}

fn fmt_days_label(kind: &str, days: i64, name: &str) -> String {
    format!("{kind} {} · {name}", expiry_words(days))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::SERVED_STALE_PREFIX;

    #[test]
    fn a_check_that_never_reached_the_target_reads_unreachable() {
        let skipped = CheckResult::error(uuid::Uuid::nil(), uuid::Uuid::nil(), "connect timeout")
            .repeated_by_breaker();
        for raw in [
            skipped.error.as_deref().unwrap(),
            "tls handshake reset",
            "connection refused",
            "connect timeout",
            "tls handshake rejected",
            "timeout",
        ] {
            assert_eq!(
                status_word(CheckStatus::Error, Some(raw)),
                UNREACHABLE,
                "{raw}"
            );
        }
    }

    /// The host took the connection and then said nothing: reachable, so the
    /// word must not contradict the "connected" its cause line reads.
    #[test]
    fn a_host_that_connected_and_went_quiet_reads_not_responding() {
        let skipped = CheckResult::error(uuid::Uuid::nil(), uuid::Uuid::nil(), "no response")
            .repeated_by_breaker();
        for raw in ["no response", skipped.error.as_deref().unwrap()] {
            assert_eq!(
                status_word(CheckStatus::Error, Some(raw)),
                NOT_RESPONDING,
                "{raw}"
            );
        }
    }

    #[test]
    fn a_failure_on_the_probe_side_still_reads_error() {
        for raw in [
            "circuit_open",
            "flow engine not configured on this node",
            "body timeout",
            "dns: lookup failed",
            "response headers too large",
            "reset before response",
        ] {
            assert_eq!(status_word(CheckStatus::Error, Some(raw)), "error", "{raw}");
        }
        assert_eq!(status_word(CheckStatus::Error, None), "error");
    }

    #[test]
    fn only_an_error_status_is_relabelled() {
        assert_eq!(
            status_word(CheckStatus::Down, Some("connection refused")),
            "down"
        );
        assert_eq!(status_word(CheckStatus::Up, Some("timeout")), "up");
    }

    #[test]
    fn expands_terse_transport_codes() {
        assert_eq!(
            humanize_check_error("no response"),
            "connected, but no response (timed out)"
        );
        assert_eq!(humanize_check_error("tls"), "TLS handshake failed");
        assert_eq!(
            humanize_check_error("connect timeout"),
            "couldn't connect (timed out)"
        );
    }

    #[test]
    fn expands_request_phase_codes() {
        assert_eq!(
            humanize_check_error("reset before response"),
            "server reset the connection before responding"
        );
        assert_eq!(
            humanize_check_error("closed before response"),
            "server closed the connection before responding"
        );
        assert_eq!(
            humanize_check_error("h2 stream refused"),
            "server refused the HTTP/2 stream"
        );
        assert_eq!(
            humanize_check_error("h2 HTTP_1_1_REQUIRED"),
            "HTTP/2 error: HTTP_1_1_REQUIRED"
        );
        assert_eq!(
            humanize_check_error("h2 rejected locally: PROTOCOL_ERROR"),
            "HTTP/2 exchange rejected by the probe (PROTOCOL_ERROR): malformed frames, or over its limits"
        );
        assert_eq!(
            humanize_check_error("response headers too large"),
            "response headers exceed the probe's limit"
        );
        assert_eq!(
            humanize_check_error("transport: operation was canceled"),
            "transport error: operation was canceled"
        );
    }

    #[test]
    fn de_machines_dns_reasons() {
        assert_eq!(
            humanize_check_error("dns: domain not found"),
            "domain not found (DNS)"
        );
        assert_eq!(
            humanize_check_error("dns: lookup timed out"),
            "DNS lookup timed out"
        );
        assert_eq!(
            humanize_check_error("dns: server failure"),
            "DNS server failure (SERVFAIL)"
        );
        assert_eq!(
            humanize_check_error("dns: query refused"),
            "DNS server refused the query (REFUSED)"
        );
    }

    #[test]
    fn formats_tls_cert_json() {
        let raw = r#"{"days_remaining":12,"subject_common_name":"example.com"}"#;
        assert_eq!(
            humanize_check_error(raw),
            "cert expires in 12 days · example.com"
        );
    }

    #[test]
    fn formats_domain_expiry_json() {
        let raw = r#"{"days_remaining":-3,"domain":"example.com"}"#;
        assert_eq!(
            humanize_check_error(raw),
            "domain expired 3 days ago · example.com"
        );
    }

    // Pinned against the emitter in `worker::dns` tests.
    const DNS_NO_RECORDS: &str = r#"{"domain":"example.com","record_type":"A","answers":[],"expected_contains":null,"matched":null}"#;
    const DNS_SET_CHANGED: &str = r#"{"domain":"example.com","record_type":"A","missing":["192.0.2.1"],"unexpected":["192.0.2.9"],"answers":["192.0.2.9"],"expected_contains":null,"matched":false}"#;
    const DNS_SUBSTRING_MISSED: &str = r#"{"domain":"example.com","record_type":"A","answers":["192.0.2.1"],"expected_contains":"203.0.113.7","matched":false}"#;

    #[test]
    fn words_a_dns_failure_without_its_values() {
        assert_eq!(
            humanize_check_error(DNS_NO_RECORDS),
            "no A records · example.com"
        );
        assert_eq!(
            humanize_check_error(DNS_SET_CHANGED),
            "A records changed: 1 missing, 1 unexpected · example.com"
        );
        assert_eq!(
            humanize_check_error(DNS_SUBSTRING_MISSED),
            "no A record has the expected value · example.com"
        );
        for raw in [DNS_SET_CHANGED, DNS_SUBSTRING_MISSED] {
            let line = humanize_check_error(raw);
            assert!(!line.contains("192.0.2."), "{line}");
            assert!(!line.contains("203.0.113.7"), "{line}");
        }
    }

    #[test]
    fn a_set_diff_names_only_the_side_that_moved() {
        let removed = r#"{"domain":"example.com","record_type":"MX","missing":["10 mx2.example.com."],"unexpected":[],"answers":["10 mx1.example.com."],"expected_contains":null,"matched":false}"#;
        assert_eq!(
            humanize_check_error(removed),
            "MX records changed: 1 missing · example.com"
        );
    }

    #[test]
    fn never_leaks_raw_json() {
        assert_eq!(humanize_check_error(r#"{"weird":"shape"}"#), "check failed");
    }

    #[test]
    fn passes_through_clean_reasons_and_unknown() {
        assert_eq!(
            humanize_check_error("connection refused"),
            "connection refused"
        );
        assert_eq!(
            humanize_check_error("certificate expired"),
            "certificate expired"
        );
    }

    #[test]
    fn served_stale_with_payload_decodes_and_hides_annotation() {
        let raw = r#"served_stale: last_verified_age_secs=3600; refresh_failed=whois_timeout; {"domain":"example.com","days_remaining":5}"#;
        let out = humanize_check_error(raw);
        assert_eq!(out, "domain expires in 5 days · example.com");
        assert!(!out.contains("served_stale"));
        assert!(!out.contains("refresh_failed"));
    }

    #[test]
    fn served_stale_reason_reads_as_the_reason_it_repeats() {
        let raw = "served_stale: refresh_failed=circuit_open; no response";
        assert_eq!(
            humanize_check_error(raw),
            "connected, but no response (timed out)"
        );
        assert_eq!(classify_check_error(raw), ErrorClass::CircuitOpen);
    }

    #[test]
    fn a_bare_circuit_open_is_worded() {
        assert_eq!(
            humanize_check_error("circuit_open"),
            "skipped after repeated failures"
        );
    }

    /// One sample per error shape the executors emit, kept by hand. It pins the
    /// shapes listed here against a reordered or broken match. Two things it
    /// cannot do: notice a new executor error, which lands in `Other` until
    /// someone adds it; or notice that a sample here is not a string any
    /// executor produces, which passes while the real path falls through.
    /// Copy samples from a real emitter, never from the match arm.
    const EMITTED: &[(&str, ErrorClass)] = &[
        ("body", ErrorClass::Body),
        ("decode", ErrorClass::Decode),
        (
            "heartbeat state unavailable on this node",
            ErrorClass::HeartbeatStateUnavailable,
        ),
        (
            "flow engine not configured on this node",
            ErrorClass::FlowNotConfigured,
        ),
        (
            "passive monitors are evaluated on the control plane, not probed",
            ErrorClass::HeartbeatNotProbed,
        ),
        ("circuit_open", ErrorClass::CircuitOpen),
        ("timeout", ErrorClass::Timeout),
        ("connect timeout", ErrorClass::ConnectTimeout),
        ("connect", ErrorClass::Connect),
        ("connection refused", ErrorClass::ConnectionRefused),
        ("connection reset", ErrorClass::ConnectionReset),
        ("host unreachable", ErrorClass::HostUnreachable),
        ("network unreachable", ErrorClass::NetworkUnreachable),
        ("address not allowed", ErrorClass::AddressNotAllowed),
        (
            crate::domain::check::MAIL_PORT_REFUSED,
            ErrorClass::AddressNotAllowed,
        ),
        ("certificate expired", ErrorClass::CertExpired),
        ("certificate not yet valid", ErrorClass::CertNotYetValid),
        ("certificate revoked", ErrorClass::CertRevoked),
        ("certificate not trusted", ErrorClass::CertNotTrusted),
        ("certificate self-signed", ErrorClass::CertNotTrusted),
        ("certificate chain incomplete", ErrorClass::CertChain),
        (
            "certificate hostname mismatch",
            ErrorClass::CertHostnameMismatch,
        ),
        ("certificate invalid", ErrorClass::CertInvalid),
        ("rdap timeout", ErrorClass::RdapLookup),
        ("rdap throttled", ErrorClass::RdapLookup),
        (
            "no echo reply from 2a01:116f:4013:3c00::1 within 3000ms",
            ErrorClass::PingFailed,
        ),
        ("no response", ErrorClass::NoResponse),
        ("tls", ErrorClass::Tls),
        ("tls handshake rejected", ErrorClass::Tls),
        ("tls version or cipher mismatch", ErrorClass::Tls),
        ("malformed tls response", ErrorClass::Tls),
        ("tls handshake reset", ErrorClass::Tls),
        ("tls handshake closed early", ErrorClass::Tls),
        ("transport", ErrorClass::Transport),
        ("reset before response", ErrorClass::Transport),
        ("closed before response", ErrorClass::Transport),
        ("invalid response", ErrorClass::Transport),
        ("h2 protocol error", ErrorClass::Transport),
        ("h2 internal error", ErrorClass::Transport),
        ("h2 stream refused", ErrorClass::Transport),
        ("h2 stream cancelled", ErrorClass::Transport),
        ("h2 enhance your calm", ErrorClass::Transport),
        ("h2 HTTP_1_1_REQUIRED", ErrorClass::Transport),
        ("h2 rejected locally: PROTOCOL_ERROR", ErrorClass::Transport),
        ("response headers too large", ErrorClass::Transport),
        ("transport: operation was canceled", ErrorClass::Transport),
        ("body timeout", ErrorClass::BodyTimeout),
        ("body match failed", ErrorClass::BodyMatchFailed),
        ("body over the 1 MiB read cap", ErrorClass::BodyOverCap),
        ("body over the 8 MiB decoded cap", ErrorClass::BodyOverCap),
        ("unexpected status 403", ErrorClass::UnexpectedStatus),
        (
            "rate-limited 429 (Retry-After: 30)",
            ErrorClass::RateLimited,
        ),
        ("rate-limited 503", ErrorClass::RateLimited),
        // One class for both, so dashboards and alert grouping do not split
        // when a spent budget turns out to be a loop.
        ("too many redirects", ErrorClass::Other),
        ("redirect loop", ErrorClass::Other),
        ("dns: domain not found", ErrorClass::DnsNoRecord),
        ("dns: no address records", ErrorClass::DnsNoRecord),
        ("dns: no IPv4 address", ErrorClass::DnsNoRecord),
        ("dns: no IPv6 address", ErrorClass::DnsNoRecord),
        // Interpolated by `worker::mod`, and by the connector's Display with a
        // literal `host`. Both must classify, so the sample carries a real host.
        (
            "no allowed addresses for 127.0.0.1",
            ErrorClass::AddressNotAllowed,
        ),
        (
            "no allowed addresses for host",
            ErrorClass::AddressNotAllowed,
        ),
        ("dns: lookup timed out", ErrorClass::DnsFailed),
        ("dns: lookup failed", ErrorClass::DnsFailed),
        ("dns: server failure", ErrorClass::DnsFailed),
        ("dns: query refused", ErrorClass::DnsFailed),
        (
            "server returned no certificate chain",
            ErrorClass::CertChain,
        ),
        ("empty certificate chain", ErrorClass::CertChain),
        (
            "parsing leaf certificate: unexpected tag",
            ErrorClass::CertChain,
        ),
        (
            "echo to 192.0.2.1 failed: permission denied",
            ErrorClass::PingFailed,
        ),
        (
            "connecting to WHOIS server whois.nic.example",
            ErrorClass::WhoisLookup,
        ),
        (
            "sending WHOIS query to whois.nic.example",
            ErrorClass::WhoisLookup,
        ),
        (
            "reading WHOIS response from whois.nic.example",
            ErrorClass::WhoisLookup,
        ),
        ("invalid RDAP base url 'not a url'", ErrorClass::RdapLookup),
        (
            "building RDAP request for 'example.com'",
            ErrorClass::RdapLookup,
        ),
        ("job reported failure", ErrorClass::HeartbeatJob),
        ("job reported failure (exit 137)", ErrorClass::HeartbeatJob),
        (
            "job started 900s ago and has not finished, past the 600s max runtime",
            ErrorClass::HeartbeatJob,
        ),
        (
            "no ping for 700s, expected every 600s (+60s grace)",
            ErrorClass::HeartbeatMissed,
        ),
        ("marked down", ErrorClass::ManualState),
        ("marked degraded: one trunk of two", ErrorClass::ManualState),
        (
            "step 2/5 http_get: connection refused",
            ErrorClass::FlowStep,
        ),
        (
            r#"{"days_remaining":12,"subject_common_name":"example.com"}"#,
            ErrorClass::CertExpiry,
        ),
        (
            r#"{"days_remaining":-3,"domain":"example.com"}"#,
            ErrorClass::DomainExpiry,
        ),
        (DNS_NO_RECORDS, ErrorClass::DnsNoRecord),
        (DNS_SET_CHANGED, ErrorClass::DnsRecordMismatch),
        (DNS_SUBSTRING_MISSED, ErrorClass::DnsRecordMismatch),
    ];

    #[test]
    fn every_emitted_error_has_a_class() {
        for (raw, want) in EMITTED {
            assert_eq!(
                classify_check_error(raw),
                *want,
                "unclassified or misclassified: {raw}"
            );
        }
    }

    #[test]
    fn only_failures_to_run_the_check_at_all_are_internal() {
        let internal: Vec<&str> = EMITTED
            .iter()
            .filter(|(_, c)| c.family() == ErrorFamily::Internal)
            .map(|(raw, _)| *raw)
            .collect();
        assert_eq!(
            internal,
            vec![
                "heartbeat state unavailable on this node",
                "flow engine not configured on this node",
                "passive monitors are evaluated on the control plane, not probed",
            ],
            "the alertable family must stay narrow; a class that persists \
             legitimately buries the alert in customer downtime"
        );
    }

    /// `body` is a connection dying mid-stream and `decode` is a page that
    /// inflates past the decoded cap on every check. Both are properties of
    /// the target, so both sit at full share on one monitor indefinitely.
    #[test]
    fn target_shaped_failures_never_reach_the_alertable_family() {
        for raw in [
            "body",
            "decode",
            "circuit_open",
            "body over the 1 MiB read cap",
        ] {
            assert_ne!(
                classify_check_error(raw).family(),
                ErrorFamily::Internal,
                "{raw} can persist honestly for hours"
            );
        }
    }

    #[test]
    fn free_text_is_other_not_a_guess() {
        assert_eq!(classify_check_error("something new"), ErrorClass::Other);
        assert_eq!(
            classify_check_error(r#"{"weird":"shape"}"#),
            ErrorClass::Other
        );
        assert_eq!(ErrorClass::Other.family(), ErrorFamily::Other);
    }

    #[test]
    fn served_stale_classifies_the_payload_it_wraps() {
        let raw = r#"served_stale: last_verified_age_secs=3600; {"domain":"example.com","days_remaining":5}"#;
        assert_eq!(classify_check_error(raw), ErrorClass::DomainExpiry);
    }

    #[test]
    fn class_names_are_unique() {
        let mut names: Vec<&str> = ErrorClass::ALL.iter().map(|c| c.as_str()).collect();
        let before = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(before, names.len(), "two classes share a name");
    }

    #[test]
    fn all_lists_every_class_the_classifier_returns() {
        for (raw, _) in EMITTED {
            let class = classify_check_error(raw);
            assert!(
                ErrorClass::ALL.contains(&class),
                "{} is missing from ALL, so its gauge would never be zeroed",
                class.as_str()
            );
        }
        assert!(ErrorClass::ALL.contains(&ErrorClass::Other));
    }

    /// Samples copied from the emitters, like `EMITTED`. The status codes are
    /// `worker::http_check`'s `unexpected status {code}`.
    const HINTED: &[(&str, CheckHint)] = &[
        (
            "no echo reply from 2a01:116f:4013:3c00::1 within 3000ms",
            CheckHint::IcmpNoReply,
        ),
        ("address not allowed", CheckHint::PrivateAddress),
        (
            "no allowed addresses for 127.0.0.1",
            CheckHint::PrivateAddress,
        ),
        ("no allowed addresses for host", CheckHint::PrivateAddress),
        ("tls handshake reset", CheckHint::HandshakeDropped),
        ("tls handshake closed early", CheckHint::HandshakeDropped),
        ("dns: domain not found", CheckHint::NameNotPublic),
        ("dns: no address records", CheckHint::NameNotPublic),
        ("connect timeout", CheckHint::NoAnswer),
        ("unexpected status 401", CheckHint::AccessRefused),
        ("unexpected status 403", CheckHint::AccessRefused),
        ("unexpected status 404", CheckHint::NotFound),
    ];

    #[test]
    fn hinted_errors_get_their_hint() {
        for (raw, want) in HINTED {
            assert_eq!(hint_for_check_error(raw), Some(*want), "{raw}");
        }
    }

    /// Guards the narrowing: a class's other errors must not borrow its hint.
    #[test]
    fn every_other_emitted_error_gets_none() {
        for (raw, _) in EMITTED {
            if HINTED.iter().any(|(hinted, _)| hinted == raw) {
                continue;
            }
            assert_eq!(hint_for_check_error(raw), None, "{raw}");
        }
        assert_eq!(hint_for_check_error("unexpected status 500"), None);
    }

    #[test]
    fn a_skipped_check_gets_the_hint_of_the_timeout_it_repeats() {
        let raw = "served_stale: refresh_failed=circuit_open; connect timeout";
        assert_eq!(hint_for_check_error(raw), Some(CheckHint::NoAnswer));
        assert_eq!(hint_for_check_error(SERVED_STALE_PREFIX), None);
    }

    /// A plain 403 gets the generic hint; one with an edge block behind it
    /// must get the diagnostic's guidance, not less than the plain one.
    #[test]
    fn a_diagnosed_result_is_advised_by_its_diagnostic() {
        use crate::domain::{DiagnosticConfidence, EdgeProvider};
        let mut result = CheckResult::error(
            uuid::Uuid::nil(),
            uuid::Uuid::nil(),
            "unexpected status 403",
        );
        let plain = CheckAdvice::for_result(&result, refuses_private).unwrap();
        assert_eq!(plain, CheckAdvice::Hint(CheckHint::AccessRefused));
        assert_eq!(plain.label(), "hint");

        let diagnostic = CheckDiagnostic::access_interference(
            DiagnosticConfidence::High,
            Some(EdgeProvider::Cloudflare),
            Vec::new(),
        );
        result.diagnostic = Some(diagnostic.clone());
        let advice = CheckAdvice::for_result(&result, refuses_private).unwrap();
        assert_eq!(
            advice,
            CheckAdvice::Diagnosed(CheckDiagnosticKind::AccessInterference)
        );
        assert_eq!(advice.text(), diagnostic.guidance());
        assert_eq!(advice.code(), "access_interference");
        assert_eq!(advice.label(), "recommended");
        assert_eq!(advice.hint(), None);
        assert_eq!(
            explain_check_error(result.error.as_deref(), result.diagnostic.as_ref()).as_deref(),
            Some("unexpected status 403 · access-policy block detected at the Cloudflare edge")
        );

        result.diagnostic = None;
        result.error = None;
        assert_eq!(CheckAdvice::for_result(&result, refuses_private), None);
        assert_eq!(explain_check_error(None, None), None);
    }

    #[test]
    fn regions_must_agree_on_the_advice() {
        let ping = Some(CheckAdvice::Hint(CheckHint::IcmpNoReply));
        let blocked = Some(CheckAdvice::Diagnosed(
            CheckDiagnosticKind::AccessInterference,
        ));
        let refused = Some(CheckAdvice::Hint(CheckHint::AccessRefused));
        assert_eq!(CheckAdvice::agreed([ping]), ping);
        assert_eq!(CheckAdvice::agreed([ping, ping, ping]), ping);
        assert_eq!(CheckAdvice::agreed([blocked, blocked]), blocked);
        assert_eq!(CheckAdvice::agreed([ping, None]), None);
        assert_eq!(CheckAdvice::agreed([None, ping]), None);
        assert_eq!(
            CheckAdvice::agreed([ping, Some(CheckAdvice::Hint(CheckHint::NoAnswer))]),
            None
        );
        // One region saw the block page, another only the status.
        assert_eq!(CheckAdvice::agreed([blocked, refused]), None);
        assert_eq!(CheckAdvice::agreed([]), None);
    }

    const ALL_HINTS: &[CheckHint] = &[
        CheckHint::IcmpNoReply,
        CheckHint::PrivateAddress,
        CheckHint::HandshakeDropped,
        CheckHint::NameNotPublic,
        CheckHint::NoAnswer,
        CheckHint::AccessRefused,
        CheckHint::NotFound,
        CheckHint::ResolvesOnly,
        CheckHint::ResolvesToPrivate,
        CheckHint::RefusedInSomeRegions,
    ];

    /// Stops compiling when a hint is added without joining the list above.
    const fn _every_hint_is_listed(hint: CheckHint) {
        match hint {
            CheckHint::IcmpNoReply
            | CheckHint::PrivateAddress
            | CheckHint::HandshakeDropped
            | CheckHint::NameNotPublic
            | CheckHint::NoAnswer
            | CheckHint::AccessRefused
            | CheckHint::NotFound
            | CheckHint::ResolvesOnly
            | CheckHint::ResolvesToPrivate
            | CheckHint::RefusedInSomeRegions => {}
        }
    }

    #[test]
    fn hint_codes_are_unique_and_every_hint_is_reachable() {
        let mut codes: Vec<&str> = ALL_HINTS.iter().map(|h| h.code()).collect();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), ALL_HINTS.len(), "two hints share a code");
        let passed = ["93.184.215.14", "10.0.0.5"].map(|ip| {
            hint_for_pass(
                &dns_pass("dc01.example.com", DnsRecordType::A, &[ip]),
                refuses_private,
            )
        });
        // Read across regions rather than off one result: `targets::failure` covers it.
        let per_result = ALL_HINTS
            .iter()
            .filter(|h| **h != CheckHint::RefusedInSomeRegions);
        for hint in per_result {
            assert!(
                HINTED.iter().any(|(_, h)| h == hint) || passed.contains(&Some(*hint)),
                "no emitted result leads to {}",
                hint.code()
            );
        }
    }

    /// What hosted probes refuse, narrowed to the private range: the fixtures
    /// use public addresses for every other case.
    fn refuses_private(ip: IpAddr) -> bool {
        !matches!(ip, IpAddr::V4(v4) if v4.is_private())
    }

    fn dns_pass(domain: &str, record_type: DnsRecordType, answers: &[&str]) -> CheckResult {
        CheckResult::graded(
            uuid::Uuid::nil(),
            uuid::Uuid::nil(),
            chrono::Utc::now(),
            12,
            CheckStatus::Up,
            CheckDetails::Dns(DnsDetails {
                domain: domain.into(),
                record_type,
                missing: None,
                unexpected: None,
                answers: answers.iter().map(|a| (*a).to_string()).collect(),
                aliases: Vec::new(),
                expected_contains: None,
                matched: None,
            }),
        )
    }

    #[test]
    fn one_address_for_a_host_name_says_the_check_covers_only_the_name() {
        for result in [
            dns_pass(
                "dc01.corp.example.com",
                DnsRecordType::A,
                &["93.184.215.14"],
            ),
            dns_pass("myhost.duckdns.org", DnsRecordType::A, &["93.184.215.14"]),
            dns_pass(
                "ec2-192-0-2-1.compute-1.amazonaws.com",
                DnsRecordType::A,
                &["93.184.215.14"],
            ),
            dns_pass(
                "print.example.co.uk.",
                DnsRecordType::Aaaa,
                &["2606:2800:21f:cb07:6820:80da:af6b:8b2c"],
            ),
        ] {
            let advice = CheckAdvice::for_result(&result, refuses_private);
            assert_eq!(advice, Some(CheckAdvice::Hint(CheckHint::ResolvesOnly)));
            assert_eq!(advice.unwrap().docs_path(), Some("/monitor-types#dns"));
        }
    }

    #[test]
    fn one_address_the_probes_refuse_says_no_probe_reaches_the_host() {
        let result = dns_pass("dc01.example.com", DnsRecordType::A, &["10.0.0.5"]);
        let advice = CheckAdvice::for_result(&result, refuses_private);
        assert_eq!(
            advice,
            Some(CheckAdvice::Hint(CheckHint::ResolvesToPrivate))
        );
        assert_eq!(advice.unwrap().docs_path(), Some("/monitor-types#dns"));
        // An instance that allows private targets can check the host itself.
        assert_eq!(
            CheckAdvice::for_result(&result, |_| true),
            Some(CheckAdvice::Hint(CheckHint::ResolvesOnly))
        );
    }

    #[test]
    fn a_pass_that_watches_the_records_gets_no_hint() {
        let two = ["93.184.215.14", "93.184.215.15"];
        let mut asserted = dns_pass("api.example.com", DnsRecordType::A, &["93.184.215.14"]);
        if let Some(CheckDetails::Dns(dns)) = &mut asserted.details {
            dns.expected_contains = Some("93.184.215.14".into());
            dns.matched = Some(true);
        }
        for result in [
            dns_pass("example.com", DnsRecordType::A, &["93.184.215.14"]),
            dns_pass("www.example.co.uk", DnsRecordType::A, &two),
            dns_pass("*.example.com", DnsRecordType::A, &["93.184.215.14"]),
            dns_pass("duckdns.org", DnsRecordType::A, &["93.184.215.14"]),
            dns_pass("github.io", DnsRecordType::A, &["93.184.215.14"]),
            dns_pass(
                "us-east-1.amazonaws.com",
                DnsRecordType::A,
                &["93.184.215.14"],
            ),
            dns_pass("example.com", DnsRecordType::Mx, &["10 mail.example.com."]),
            dns_pass(
                "mail.example.com",
                DnsRecordType::Cname,
                &["ghs.example.net."],
            ),
            asserted,
        ] {
            assert_eq!(
                CheckAdvice::for_result(&result, refuses_private),
                None,
                "{:?}",
                result.details
            );
        }
    }

    #[test]
    fn a_failing_host_name_keeps_its_failure_hint() {
        let mut result = dns_pass("dc01.example.com", DnsRecordType::A, &["93.184.215.14"]);
        result.status = CheckStatus::Down;
        assert_eq!(CheckAdvice::for_result(&result, refuses_private), None);
        result.error = Some("dns: domain not found".into());
        assert_eq!(
            CheckAdvice::for_result(&result, refuses_private),
            Some(CheckAdvice::Hint(CheckHint::NameNotPublic))
        );
    }

    /// The docs site slugs a heading by lowercasing it and dashing its spaces.
    #[test]
    fn hint_docs_link_lands_on_a_heading_that_exists() {
        let docs = include_str!("../../docs/monitor-types.md");
        for hint in ALL_HINTS {
            let Some(path) = hint.docs_path() else {
                continue;
            };
            let (page, anchor) = path.split_once('#').expect("anchored link");
            assert_eq!(page, "/monitor-types");
            let found = docs
                .lines()
                .filter_map(|line| line.strip_prefix("## ").or(line.strip_prefix("### ")))
                .any(|heading| {
                    let slug: String = heading
                        .chars()
                        .filter_map(|c| match c {
                            c if c.is_alphanumeric() => Some(c.to_ascii_lowercase()),
                            ' ' | '-' | '_' => Some('-'),
                            _ => None,
                        })
                        .collect();
                    slug == anchor
                });
            assert!(found, "no heading for #{anchor}");
        }
    }

    #[test]
    fn a_refused_address_reads_the_same_from_every_kind() {
        for raw in [
            "address not allowed",
            "no allowed addresses for intranet.example.com",
        ] {
            assert_eq!(
                humanize_check_error(raw),
                "resolves to a private or reserved address"
            );
        }
    }

    #[test]
    fn served_stale_without_renderable_is_generic() {
        assert_eq!(
            humanize_check_error(SERVED_STALE_PREFIX),
            "using last known result"
        );
        assert_eq!(
            humanize_check_error("served_stale: last_verified_age_secs=10"),
            "using last known result"
        );
    }
}
