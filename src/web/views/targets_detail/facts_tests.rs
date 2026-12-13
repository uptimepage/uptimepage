//! The facts card: what a certificate, DNS or domain monitor last read.

use super::test_support::{sample_live, sample_page};
use super::*;
use crate::domain::{CheckResult, CheckStatus};

fn facts_card(
    kind: super::facts::FactsKind,
    rows: Vec<(&str, CheckStatus, crate::domain::CheckDetails)>,
) -> super::facts::CheckFacts {
    let now = chrono::Utc::now();
    let rows = rows
        .into_iter()
        .map(|(region, status, details)| {
            let result = CheckResult::graded(Uuid::nil(), Uuid::nil(), now, 5, status, details);
            (region.to_string(), result)
        })
        .collect();
    super::facts::CheckFacts::fold(kind, rows, now, &[])
}

fn cert_details(not_after: chrono::DateTime<chrono::Utc>) -> crate::domain::CheckDetails {
    crate::domain::CheckDetails::TlsCert(crate::domain::TlsCertDetails {
        days_remaining: 0,
        not_after,
        subject_common_name: "app.acme.com".into(),
        issuer_common_name: "R11".into(),
    })
}

#[test]
fn a_certificate_monitor_shows_what_it_read() {
    let mut p = sample_page();
    p.kind = "TLS";
    let expiry = chrono::Utc::now() + chrono::Duration::days(84) + chrono::Duration::hours(1);
    p.facts = Some(facts_card(
        super::facts::FactsKind::Cert,
        vec![("default", CheckStatus::Up, cert_details(expiry))],
    ));
    let html = p.render().unwrap();
    assert!(
        html.contains(r#"<section id="check-facts" class="space-y-2">"#),
        "{html}"
    );
    assert!(html.contains(r#"<p class="dashboard-kpi-card__label">expires in</p>"#));
    assert!(html.contains(r#">84<span class="dashboard-kpi-card__unit"> days</span>"#));
    assert!(html.contains(">Issued to</p>"));
    assert!(html.contains("app.acme.com"));
    assert!(html.contains("by R11"));
    assert!(html.contains(">Checked</p>"));
    assert!(html.contains("from default"));
    assert!(!html.contains(">Read by</p>"));
    assert!(html.contains(r#"id="check-facts-raw" data-keep-open"#));
    assert!(html.contains("&#34;type&#34;: &#34;tls_cert&#34;"));
    assert!(!html.contains(r#"<p class="mb-1.5 flag-label">default</p>"#));
    assert!(html.contains("js/public/keep_open"));
    let kpi = html.find(r#"id="detail-live-kpi""#).unwrap();
    assert!(kpi < html.find(r#"id="check-facts""#).unwrap());
}

#[test]
fn regions_reading_two_certificates_lead_with_the_worse() {
    let mut p = sample_page();
    p.kind = "TLS";
    let soon = chrono::Utc::now() + chrono::Duration::days(3) + chrono::Duration::hours(1);
    let later = chrono::Utc::now() + chrono::Duration::days(41) + chrono::Duration::hours(1);
    p.facts = Some(facts_card(
        super::facts::FactsKind::Cert,
        vec![
            ("eu-central", CheckStatus::Up, cert_details(later)),
            ("eu-north", CheckStatus::Up, cert_details(later)),
            ("ap-south", CheckStatus::Down, cert_details(soon)),
        ],
    ));
    let html = p.render().unwrap();
    assert!(html.contains(
        r#"dashboard-kpi-card__value dashboard-kpi-card__value--bad">3<span class="dashboard-kpi-card__unit"> days</span>"#
    ));
    assert!(html.contains("ap-south · <time"));
    assert!(html.contains(">Elsewhere</p>"));
    assert!(!html.contains(">elsewhere "));
    assert!(html.contains(">eu-central, eu-north · <time"));
    assert!(html.contains(">Read by</p>"));
    assert!(html.contains("2 certificates seen"));
}

#[test]
fn a_dns_monitor_shows_its_answers_and_what_moved() {
    let mut p = sample_page();
    p.kind = "DNS";
    let records = |answers: &[&str], missing: &[&str], unexpected: &[&str]| {
        let owned = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        crate::domain::CheckDetails::Dns(crate::domain::DnsDetails {
            domain: "app.acme.com".into(),
            record_type: crate::domain::DnsRecordType::A,
            missing: Some(owned(missing)),
            unexpected: Some(owned(unexpected)),
            answers: owned(answers),
            aliases: vec!["edge.cdn.example.net.".into()],
            expected_contains: None,
            matched: Some(missing.is_empty() && unexpected.is_empty()),
        })
    };
    p.facts = Some(facts_card(
        super::facts::FactsKind::Dns,
        vec![
            (
                "eu-central",
                CheckStatus::Up,
                records(&["192.0.2.1"], &[], &[]),
            ),
            (
                "us-east",
                CheckStatus::Down,
                records(&["192.0.2.9"], &["192.0.2.1"], &["192.0.2.9"]),
            ),
        ],
    ));
    let html = p.render().unwrap();
    assert!(html.contains(">A app.acme.com</p>"));
    assert!(html.contains(r#">2<span class="dashboard-kpi-card__unit"> answer sets</span>"#));
    assert!(html.contains(">not the expected set</p>"));
    assert!(html.contains("via edge.cdn.example.net."));
    let worst = html.find(r#"text-state-bad">us-east<span"#).unwrap();
    let fine = html.find(">eu-central<span").unwrap();
    assert!(worst < fine, "the failing region leads");
    assert!(html.contains(r#"<span class="record-chip record-chip--unexpected" title="answered, but not in the expected set"><span aria-hidden="true">+&nbsp;</span><span class="sr-only">answered, but not in the expected set: </span><span class="record-chip__value">192.0.2.9</span></span>"#));
    assert!(html.contains(r#"<span class="record-chip record-chip--missing" title="expected, but not answered"><span aria-hidden="true">−&nbsp;</span><span class="sr-only">expected, but not answered: </span><span class="record-chip__value">192.0.2.1</span></span>"#));
    assert!(html.contains(
        r#"<span class="record-chip "><span class="record-chip__value">192.0.2.1</span></span>"#
    ));
    assert!(html.contains(r#"<span class="sr-only"> (down)</span>"#));
}

#[test]
fn an_empty_answer_says_so_beside_what_it_lacked() {
    let mut p = sample_page();
    p.kind = "DNS";
    let details = crate::domain::CheckDetails::Dns(crate::domain::DnsDetails {
        domain: "acme.com".into(),
        record_type: crate::domain::DnsRecordType::A,
        missing: Some(vec!["192.0.2.1".into()]),
        unexpected: Some(Vec::new()),
        answers: Vec::new(),
        aliases: Vec::new(),
        expected_contains: None,
        matched: Some(false),
    });
    p.facts = Some(facts_card(
        super::facts::FactsKind::Dns,
        vec![("default", CheckStatus::Down, details)],
    ));
    let html = p.render().unwrap();
    assert!(html.contains(r#">0<span class="dashboard-kpi-card__unit"> records</span>"#));
    assert!(html.contains(">no A records</span>"));
    assert!(html.contains("record-chip--missing"));
}

#[test]
fn a_long_record_list_folds_behind_a_toggle() {
    let mut p = sample_page();
    p.kind = "DNS";
    let answers: Vec<String> = (1..=17).map(|n| format!("record-{n:02}")).collect();
    let details = crate::domain::CheckDetails::Dns(crate::domain::DnsDetails {
        domain: "acme.com".into(),
        record_type: crate::domain::DnsRecordType::Txt,
        missing: None,
        unexpected: None,
        answers,
        aliases: Vec::new(),
        expected_contains: Some("v=spf9".into()),
        matched: Some(false),
    });
    p.facts = Some(facts_card(
        super::facts::FactsKind::Dns,
        vec![("default", CheckStatus::Down, details)],
    ));
    let html = p.render().unwrap();
    assert!(html.contains(r#">17<span class="dashboard-kpi-card__unit"> records</span>"#));
    assert!(html.contains(">none contains v=spf9</p>"));
    assert!(html.contains(r#"id="check-facts-chips-default" data-keep-open"#));
    assert!(html.contains("[ +11 more ]"));
    let more = html.find("record-17").unwrap();
    let close = html.find("data-details-close").unwrap();
    assert!(more < close, "show fewer follows the last record");
}

#[test]
fn a_domain_monitor_shows_its_registration() {
    let mut p = sample_page();
    p.kind = "DOMAIN";
    let details = crate::domain::CheckDetails::DomainExpiry(crate::domain::DomainExpiryDetails {
        domain: "acme.com".into(),
        days_remaining: 0,
        expiration_date: chrono::Utc::now()
            + chrono::Duration::days(200)
            + chrono::Duration::hours(1),
        registrar: Some("Gandi SAS".into()),
    });
    p.facts = Some(facts_card(
        super::facts::FactsKind::Domain,
        vec![("default", CheckStatus::Up, details)],
    ));
    let html = p.render().unwrap();
    assert!(html.contains(r#">200<span class="dashboard-kpi-card__unit"> days</span>"#));
    assert!(html.contains(">Registrar</p>"));
    assert!(html.contains("Gandi SAS"));
    assert!(html.contains("for acme.com"));
}

#[test]
fn a_card_with_nothing_read_says_so() {
    let mut p = sample_page();
    p.facts = Some(facts_card(super::facts::FactsKind::Cert, Vec::new()));
    let html = p.render().unwrap();
    assert!(html.contains(">Certificate</p>"));
    assert!(html.contains("# nothing read yet"));
    assert!(!html.contains("check-facts-raw"));
}

#[test]
fn an_http_monitor_has_no_facts_card() {
    let html = sample_page().render().unwrap();
    assert!(!html.contains(r#"id="check-facts""#));
}

#[test]
fn live_partial_seams_stay_bare_with_a_facts_card() {
    let mut live = sample_live();
    live.facts = Some(facts_card(
        super::facts::FactsKind::Cert,
        vec![("default", CheckStatus::Up, cert_details(chrono::Utc::now()))],
    ));
    let html = live.render().unwrap();
    assert!(
        html.contains("</div><section id=\"check-facts\" hx-swap-oob=\"true\""),
        "{html}"
    );
    assert!(html.contains("</section><span id=\"detail-status-badge\""));
    assert!(html.ends_with("</span><div id=\"status-banner\" hx-swap-oob=\"true\" data-oob-if-changed class=\"empty:hidden\"></div><div id=\"failure-note\" hx-swap-oob=\"true\" hidden class=\"alert-card alert-card--muted space-y-1\" role=\"note\"></div>"));
}

#[test]
fn a_degraded_expiry_monitor_names_its_warning_window() {
    let banner = |kind: &'static str| {
        let mut p = sample_page();
        p.kind = kind;
        p.last_status = "degraded";
        p.render().unwrap()
    };
    assert!(banner("TLS").contains(
        "The certificate expires inside its warning window, or some regions cannot read it."
    ));
    assert!(banner("DOMAIN").contains(
        "The registration expires inside its warning window, or some regions cannot look it up."
    ));
    let http = banner("HTTP");
    assert!(http.contains("Response times are elevated"));
    assert!(!http.contains("warning window"));
}
