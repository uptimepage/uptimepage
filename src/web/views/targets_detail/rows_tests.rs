//! A check row in the drawer: what failed, as the owner or a share reads it.

use super::*;
use crate::domain::{CheckResult, CheckStatus};

fn failed_row(network: Option<crate::domain::NetworkPath>) -> ResultRow {
    ResultRow::from(CheckResult {
        target_id: Uuid::nil(),
        org_id: Uuid::nil(),
        timestamp: "2026-05-13T12:00:00Z".parse().unwrap(),
        status: CheckStatus::Error,
        duration_ms: 3,
        dns_ms: Some(2),
        connect_ms: None,
        tls_ms: None,
        ttfb_ms: None,
        response_code: None,
        response_size: None,
        network,
        diagnostic: None,
        error: Some("connection refused".into()),
        details: None,
    })
}

fn owner_rows(rows: Vec<ResultRow>) -> String {
    DetailCheckRows {
        results: Arc::from(rows),
        show_region: false,
        owner_view: true,
    }
    .render()
    .unwrap()
}

fn graded(status: CheckStatus, details: crate::domain::CheckDetails) -> CheckResult {
    CheckResult::graded(
        Uuid::nil(),
        Uuid::nil(),
        "2026-05-13T12:00:00Z".parse().unwrap(),
        26,
        status,
        details,
    )
}

/// A row as the owner's drawer builds it.
fn graded_row(status: CheckStatus, details: crate::domain::CheckDetails) -> ResultRow {
    ResultRow::with_region(String::new(), graded(status, details))
}

fn line_text(row: &ResultRow) -> String {
    row.reading_line()
        .unwrap()
        .into_iter()
        .map(|s| s.text)
        .collect()
}

fn exact_set_miss() -> crate::domain::CheckDetails {
    crate::domain::CheckDetails::Dns(crate::domain::DnsDetails {
        domain: "acme.com".into(),
        record_type: crate::domain::DnsRecordType::A,
        missing: Some(vec!["192.0.2.10".into()]),
        unexpected: Some(vec!["192.0.2.9".into()]),
        answers: vec!["192.0.2.1".into(), "192.0.2.9".into()],
        aliases: Vec::new(),
        expected_contains: None,
        matched: Some(false),
    })
}

#[test]
fn the_owner_line_names_the_records_that_failed() {
    let row = graded_row(CheckStatus::Down, exact_set_miss());
    assert_eq!(
        line_text(&row),
        "A records −192.0.2.10 +192.0.2.9 · acme.com"
    );
    let html = owner_rows(vec![row]);
    assert!(
        html.contains(r#"A records <span class="text-state-bad">−192.0.2.10</span> <span class="text-state-bad">+192.0.2.9</span> · acme.com</td>"#),
        "{html}"
    );
    assert!(html.contains(r#"<span class="text-muted">records:</span>"#));
    assert!(html.contains("record-chip--missing"));
    assert!(html.contains("record-chip--unexpected"));
}

#[test]
fn the_share_view_keeps_the_plain_error() {
    let html = DetailCheckRows {
        results: Arc::from(vec![ResultRow::from(graded(
            CheckStatus::Down,
            exact_set_miss(),
        ))]),
        show_region: false,
        owner_view: false,
    }
    .render()
    .unwrap();
    assert!(html.contains("A records changed: 1 missing, 1 unexpected · acme.com"));
    for value in ["192.0.2.10", "192.0.2.9", "record-chip", "records:"] {
        assert!(!html.contains(value), "{value} in {html}");
    }
}

#[test]
fn a_missed_substring_line_names_what_was_looked_for() {
    let details = crate::domain::CheckDetails::Dns(crate::domain::DnsDetails {
        domain: "acme.com".into(),
        record_type: crate::domain::DnsRecordType::Txt,
        missing: None,
        unexpected: None,
        answers: vec!["v=spf1 -all".into(), "verify=1".into()],
        aliases: Vec::new(),
        expected_contains: Some("v=spf9".into()),
        matched: Some(false),
    });
    let row = graded_row(CheckStatus::Down, details);
    assert_eq!(
        line_text(&row),
        "TXT acme.com: none of 2 records contains v=spf9"
    );
    assert!(
        owner_rows(vec![row])
            .contains("a record containing <span class=\"text-state-bad\">v=spf9</span>")
    );
}

#[test]
fn an_expiring_certificate_line_adds_its_issuer() {
    let details = crate::domain::CheckDetails::TlsCert(crate::domain::TlsCertDetails {
        days_remaining: 3,
        not_after: "2026-05-16T23:59:59Z".parse().unwrap(),
        subject_common_name: "acme.com".into(),
        issuer_common_name: "R3".into(),
    });
    let row = graded_row(CheckStatus::Degraded, details);
    assert!(line_text(&row).ends_with(" · by R3"), "{}", line_text(&row));
    let html = owner_rows(vec![row]);
    assert!(html.contains(r#"<span class="text-muted">certificate:</span>"#));
    assert!(html.contains(r#"<span class="record-chip">by R3</span>"#));
}

#[test]
fn only_a_failing_row_in_the_owner_drawer_carries_a_reading() {
    assert!(
        graded_row(CheckStatus::Up, exact_set_miss())
            .facts
            .is_none()
    );
    assert!(
        ResultRow::from(graded(CheckStatus::Down, exact_set_miss()))
            .facts
            .is_none()
    );
    assert!(
        graded_row(CheckStatus::Down, exact_set_miss())
            .facts
            .is_some()
    );
}

#[test]
fn a_long_diff_folds_and_a_lone_record_reads_singular() {
    let many: Vec<String> = (1..=9).map(|n| format!("192.0.2.{n}")).collect();
    let details = crate::domain::CheckDetails::Dns(crate::domain::DnsDetails {
        domain: "acme.com".into(),
        record_type: crate::domain::DnsRecordType::A,
        missing: Some(Vec::new()),
        unexpected: Some(many.clone()),
        answers: many,
        aliases: Vec::new(),
        expected_contains: None,
        matched: Some(false),
    });
    assert!(line_text(&graded_row(CheckStatus::Down, details)).ends_with(" +3 more · acme.com"));

    let lone = crate::domain::CheckDetails::Dns(crate::domain::DnsDetails {
        domain: "acme.com".into(),
        record_type: crate::domain::DnsRecordType::Txt,
        missing: None,
        unexpected: None,
        answers: vec!["v=spf1 -all".into()],
        aliases: Vec::new(),
        expected_contains: Some("v=spf9".into()),
        matched: Some(false),
    });
    assert_eq!(
        line_text(&graded_row(CheckStatus::Down, lone)),
        "TXT acme.com: the only record lacks v=spf9"
    );
}

#[test]
fn a_failed_connect_lists_what_it_tried_and_names_no_server() {
    let html = owner_rows(vec![failed_row(Some(crate::domain::NetworkPath {
        tried_ips: vec!["192.0.2.1".parse().unwrap(), "2001:db8::1".parse().unwrap()],
        ..Default::default()
    }))]);
    assert!(html.contains("tried:"), "{html}");
    assert!(html.contains("192.0.2.1, 2001:db8::1"), "{html}");
    assert!(!html.contains("server IP:"), "{html}");
}

#[test]
fn a_record_already_expired_shows_no_cached_until() {
    let html = owner_rows(vec![failed_row(Some(crate::domain::NetworkPath {
        dns: Some(crate::domain::DnsAnswer {
            resolver: "192.0.2.53".parse().unwrap(),
            addresses: vec!["192.0.2.1".parse().unwrap()],
            ttl_secs: 0,
        }),
        ..Default::default()
    }))]);
    assert!(html.contains("dns 192.0.2.53:"), "{html}");
    assert!(!html.contains("cached until"), "{html}");
}

#[test]
fn a_refused_connection_row_reads_unreachable() {
    let html = owner_rows(vec![failed_row(None)]);
    assert!(
        html.contains(r#"status-badge status-badge--error">unreachable</span>"#),
        "{html}"
    );
    assert!(html.contains("result-row--bad"));
}

#[test]
fn a_failure_without_a_path_shows_no_network_lines() {
    let html = owner_rows(vec![failed_row(None)]);
    for label in ["server IP:", "tried:", "final URL:", "dns "] {
        assert!(!html.contains(label), "{label} in {html}");
    }
}
