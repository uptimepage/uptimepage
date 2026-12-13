//! The incidents tab: its rows, its empty state and the badge on its tab.

use super::test_support::{ongoing_row, resolved_row, sample_incidents_page, sample_page};
use super::*;

fn domain_incident() -> crate::domain::Incident {
    use chrono::TimeZone;
    let start = Utc.with_ymd_and_hms(2026, 5, 12, 8, 0, 0).unwrap();
    let end = Utc.with_ymd_and_hms(2026, 5, 12, 8, 7, 0).unwrap();
    crate::domain::Incident {
        id: Uuid::nil(),
        target_id: Some(Uuid::nil()),
        target_name: None,
        started_at: start,
        ended_at: Some(end),
        status: crate::domain::CheckStatus::Down,
        duration_secs: None,
        check_count: 7,
        counts_as_downtime: true,
        error_sample: None,
        severity: Default::default(),
        public_title: None,
        public_description: None,
        created_at: None,
        updated_at: None,
        updates: Vec::new(),
        regions_down: Vec::new(),
        regions_up: Vec::new(),
        origin: Default::default(),
        recovering_since: None,
        recovered: Vec::new(),
        paused: Default::default(),
    }
}

#[test]
fn incident_row_falls_back_to_start_end_when_duration_secs_missing() {
    let row = IncidentRow::from(domain_incident());
    assert!(!row.ongoing);
    assert_eq!(row.duration_secs, Some(7 * 60));
}

#[test]
fn incidents_page_renders_empty_state_when_no_incidents() {
    let html = sample_incidents_page(vec![], 0).render().unwrap();
    assert!(html.starts_with("<!doctype html>"));
    assert!(html.contains("no incidents in the last 30d"));
    assert!(!html.contains("<table"));
    assert!(html.contains("aria-current=\"page\""));
}

#[test]
fn incidents_page_renders_table_rows_with_ongoing_emphasis() {
    let html = sample_incidents_page(vec![ongoing_row(), resolved_row()], 1)
        .render()
        .unwrap();
    assert!(html.contains("<table"));
    // Ongoing emphasis: themed left border + pulsing severity badge, and a
    // duration and end that say it is still open rather than a blank.
    assert!(html.contains("sm-incident-ongoing"));
    assert!(html.contains(r#"status-badge--down motion-safe:animate-pulse">down<"#));
    assert!(html.contains(r#"text-state-bad">ongoing</span>"#));
    assert!(html.contains("<span>now</span>"));
    // Resolved row uses the regular severity badge.
    assert!(html.contains(r#"status-badge status-badge--down">down<"#));
    // Each row has a hidden detail row + the chevron for expand.
    assert!(html.contains("data-incident-detail"));
    assert!(html.contains("data-incident-chevron"));
    // Row carries the window data the JS uses to fetch the timeline.
    assert!(html.contains(r#"data-from="2026-05-13T11:50:00Z""#));
}

#[test]
fn incidents_rows_link_to_the_incident_page() {
    // Not the monitor's own id, so a link built from the page id cannot pass.
    let html = sample_incidents_page(vec![resolved_row()], 0)
        .render()
        .unwrap();
    assert!(
        html.contains(r#"href="/incidents/00000000-0000-0000-0000-000000000002""#),
        "{html}"
    );
}

/// A declared incident has no failed checks of its own, but the window may
/// still hold results, so the drawer stays.
#[test]
fn a_declared_incident_without_a_title_keeps_its_timeline_toggle() {
    let mut row = resolved_row();
    row.check_count = 0;
    row.error_sample = String::new();
    let html = sample_incidents_page(vec![row], 0).render().unwrap();
    assert!(html.contains("data-incident-expand"), "{html}");
    assert!(html.contains("data-incident-detail"), "{html}");
    assert!(html.contains("data-incident-row"), "{html}");
    assert!(html.contains("Untitled incident"), "{html}");
    assert!(!html.contains("Declared by hand"), "{html}");

    let with_checks = sample_incidents_page(vec![resolved_row()], 0)
        .render()
        .unwrap();
    assert!(!with_checks.contains("Untitled incident"), "{with_checks}");
}

#[test]
fn an_operator_title_names_the_row_in_place_of_the_fallback() {
    let mut row = resolved_row();
    row.check_count = 0;
    row.error_sample = String::new();
    row.title = "Payment provider degraded".into();
    let html = sample_incidents_page(vec![row], 0).render().unwrap();
    assert!(html.contains("Payment provider degraded"), "{html}");
    assert!(!html.contains("Untitled incident"), "{html}");
}

#[test]
fn a_truncated_incident_list_says_how_many_it_shows() {
    let mut page = sample_incidents_page(vec![resolved_row()], 0);
    assert!(!page.render().unwrap().contains("most recent incidents"));
    page.incidents_has_more = true;
    assert!(
        page.render()
            .unwrap()
            .contains("Showing the 1 most recent incidents in this range.")
    );
}

/// An unexplained row beside a 100% figure is the confusion, pointed the other way.
#[test]
fn an_excluded_incident_says_so() {
    let counted = sample_incidents_page(vec![resolved_row()], 1)
        .render()
        .unwrap();
    assert!(!counted.contains("not counted"), "{counted}");

    let mut row = resolved_row();
    row.uptime_note = "not counted in uptime";
    let excluded = sample_incidents_page(vec![row], 1).render().unwrap();
    assert!(excluded.contains("not counted"), "{excluded}");
}

#[test]
fn an_incident_row_says_how_much_of_it_uptime_counts() {
    let base = domain_incident();
    let note = |inc: crate::domain::Incident| IncidentRow::from(inc).uptime_note;
    assert_eq!(note(base.clone()), "");
    assert_eq!(
        note(crate::domain::Incident {
            regions_up: vec!["eu-helsinki".into()],
            ..base.clone()
        }),
        "partial outage, 30% counted in uptime"
    );
    assert_eq!(
        note(crate::domain::Incident {
            status: crate::domain::CheckStatus::Degraded,
            ..base.clone()
        }),
        "degraded, not counted in uptime"
    );
    assert_eq!(
        note(crate::domain::Incident {
            counts_as_downtime: false,
            ..base
        }),
        "not counted in uptime"
    );
}

#[test]
fn incidents_page_ongoing_badge_appears_on_tab_strip() {
    let html = sample_incidents_page(vec![ongoing_row()], 1)
        .render()
        .unwrap();
    assert!(html.contains(r#"id="tab-incidents-badge""#));
    assert!(html.contains(r#"aria-label="1 ongoing">1<"#));
}

#[test]
fn incidents_page_omits_tab_badge_when_no_ongoing() {
    let html = sample_incidents_page(vec![resolved_row()], 0)
        .render()
        .unwrap();
    assert!(!html.contains(r#"id="tab-incidents-badge""#));
}

#[test]
fn detail_page_tab_strip_marks_monitor_subtab_active() {
    let html = sample_page().render().unwrap();
    // Both tabs link to their own paths.
    assert!(html.contains(r#"href="/targets/00000000-0000-0000-0000-000000000001""#));
    assert!(html.contains(r#"href="/targets/00000000-0000-0000-0000-000000000001/incidents""#));
    // The Monitor anchor must carry aria-current; the Incidents one must not.
    let monitor_href = r#"href="/targets/00000000-0000-0000-0000-000000000001""#;
    let monitor_pos = html.find(monitor_href).expect("monitor link present");
    let monitor_anchor_end = html[monitor_pos..]
        .find("</a>")
        .expect("monitor anchor terminator");
    let monitor_anchor = &html[monitor_pos..monitor_pos + monitor_anchor_end];
    assert!(monitor_anchor.contains("aria-current=\"page\""));
}

#[test]
fn incidents_page_subtab_active_is_incidents() {
    let html = sample_incidents_page(vec![], 0).render().unwrap();
    let incidents_href = r#"href="/targets/00000000-0000-0000-0000-000000000001/incidents""#;
    let pos = html.find(incidents_href).expect("incidents link present");
    let anchor_end = html[pos..].find("</a>").expect("anchor terminator");
    let anchor = &html[pos..pos + anchor_end];
    assert!(anchor.contains("aria-current=\"page\""));
}
