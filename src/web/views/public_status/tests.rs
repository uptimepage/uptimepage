use super::incident_display::*;
use super::og::*;
use super::view::*;
use super::*;
use crate::public_status::urls::*;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use uuid::Uuid;

use crate::domain::OverallStatus;
use crate::domain::{
    DayState, Downtime, IncidentImpact, IncidentSeverity, IncidentStatusPhase,
    MaintenanceUpdatePhase, OverallState, PublicComponent, PublicComponentGroup,
    PublicComponentStatus, PublicIncident, PublicIncidentUpdate, PublicMaintenance,
    PublicMaintenanceUpdate, PublicOrgBranding, PublicStatusPage,
};
use crate::i18n::Tr;
use crate::public_status::history::HistoryEntry;
use crate::public_status::{HistoryMarker, MarkerKind};
use crate::web::views::page_branding::BrandingView;

fn sample_page() -> PublicStatusPage {
    PublicStatusPage {
        overall: OverallStatus {
            state: OverallState::Operational,
            label: "All Systems Operational".into(),
        },
        generated_at: Utc::now(),
        site_name: "Acme".into(),
        groups: vec![PublicComponentGroup {
            status: None,
            member_display: Default::default(),
            summary: None,
            name: Some("API".into()),
            components: vec![PublicComponent {
                id: Uuid::nil(),
                name: "Gateway".into(),
                description: Some("Customer-facing edge".into()),
                current_status: PublicComponentStatus::Operational,
                history: vec![DayState::Operational; HISTORY_LEN],
                downtime: vec![Downtime::default(); HISTORY_LEN],
                checked: Vec::new(),
                uptime_pct: Some(99.9),
                detail_url: None,
            }],
        }],
        active_incidents: vec![],
        recent_incidents: vec![],
        recent_incidents_has_more: false,
        recent_maintenance: Vec::new(),
        recent_maintenance_has_more: false,
        active_maintenance: vec![],
        upcoming_maintenance: vec![],
    }
}

static HOST: std::sync::LazyLock<PagePaths> = std::sync::LazyLock::new(PagePaths::host);
static PRIMARY: std::sync::LazyLock<PagePaths> = std::sync::LazyLock::new(PagePaths::primary);

fn all_tab() -> HistoryRequest<'static> {
    HistoryRequest {
        tab: HistoryTab::All,
        paths: &HOST,
    }
}

#[test]
fn full_page_renders_chrome_and_components() {
    let view = build_view(
        &sample_page(),
        &[],
        &Default::default(),
        all_tab(),
        Tr::default(),
    );
    let html = StatusFullPage {
        reader: Reader::default(),
        tr: Tr::default(),
        view,
        branding: BrandingView::sample(PublicOrgBranding::default()),
        og: OgMeta::default(),
    }
    .render()
    .unwrap();
    assert!(html.starts_with("<!doctype html>"));
    assert!(html.contains("Acme Status"));
    assert!(html.contains("All Systems Operational"));
    assert!(html.contains("Gateway"));
    // Relative so the poll stays on whichever URL served the page.
    assert!(html.contains(r#"hx-get="?fragment=1""#));
    assert!(html.contains(r#"hx-trigger="every 30s, sm:poll-resume from:body""#));
    // An unpublished page 404s the fragment; reload rather than ask forever.
    assert!(html.contains("data-reload-on-404"));
    assert!(html.contains("data-tz"));
    assert!(html.contains(&crate::templates::assets::url("js/htmx.min.js")));
    // Without it nothing honours [data-poll-pause] and the region polls on.
    assert!(html.contains(&crate::templates::assets::url("js/ui/polling.js")));
    assert!(html.contains(&crate::templates::assets::url("js/ui/localtime.js")));
    assert!(html.contains(&crate::templates::assets::url("js/public/day_popover.js")));
    assert!(html.contains("/api/public/v1/incidents.rss"));
}

#[test]
fn day_strip_renders_trigger_buttons_and_blob() {
    let view = build_view(
        &sample_page(),
        &[],
        &Default::default(),
        all_tab(),
        Tr::default(),
    );
    let html = StatusRegion {
        tr: Tr::default(),
        view,
    }
    .render()
    .unwrap();
    assert!(html.contains("data-day-trigger"));
    assert!(html.contains(r#"data-comp="#));
    assert!(html.contains(r#"data-day="#));
    // Shared popover + content template + JSON blob — each appears once.
    assert_eq!(html.matches(r#"id="day-popover""#).count(), 1);
    assert_eq!(html.matches(r#"id="day-popover-related-tpl""#).count(), 1);
    assert_eq!(html.matches(r#"id="day-popover-span-tpl""#).count(), 1);
    assert_eq!(html.matches(r#"id="day-strip-data""#).count(), 1);
    // Roving tabindex: one `tabindex="0"` per component strip; the rest
    // are `tabindex="-1"`. Sample has 1 component × 90 days = 1 stop.
    assert_eq!(html.matches(r#"tabindex="0""#).count(), 1);
    assert_eq!(html.matches(r#"tabindex="-1""#).count(), 89);
}

#[test]
fn day_strip_blob_links_overlapping_incident() {
    let mut p = sample_page();
    // Replace `today` with a bad day, then add a marker for a 40m
    // incident on the matching component.
    let comp_id = p.groups[0].components[0].id;
    let last = p.groups[0].components[0].history.len() - 1;
    p.groups[0].components[0].history[last] = DayState::MajorOutage;
    p.groups[0].components[0].downtime[last] = Downtime {
        major_secs: 40 * 60,
        partial_secs: 5 * 60,
        degraded_secs: 0,
    };
    let marker = HistoryMarker {
        kind: MarkerKind::Incident,
        id: Uuid::new_v4(),
        component_id: comp_id,
        title: "Edge nodes returning 502".into(),
        started_at: p.generated_at - ChronoDuration::minutes(45),
        ended_at: Some(p.generated_at - ChronoDuration::minutes(5)),
    };
    let view = build_view(&p, &[marker], &Default::default(), all_tab(), Tr::default());
    // The JSON blob is the data source — assert against it, not the
    // rendered <li> markup (the JS builds those at runtime).
    assert!(view.day_strip_json.contains("Edge nodes returning 502"));
    let blob: serde_json::Value = serde_json::from_str(&view.day_strip_json).unwrap();
    let today = &blob[comp_id.to_string()]["days"][last];
    assert_eq!(
        today["spans"],
        serde_json::json!([
            { "state": "Major outage", "state_class": "day-pop-status--maj", "duration": "40m" },
            { "state": "Partial outage", "state_class": "day-pop-status--part", "duration": "5m" },
        ]),
        "worst first, each state with its own time"
    );
    assert_eq!(
        blob[comp_id.to_string()]["days"][0]["spans"],
        serde_json::json!([])
    );
}

#[test]
fn a_day_nothing_was_checked_says_no_data() {
    let mut p = sample_page();
    let comp_id = p.groups[0].components[0].id;
    p.groups[0].components[0].history[0] = DayState::NoData;
    let view = build_view(&p, &[], &Default::default(), all_tab(), Tr::default());
    let blob: serde_json::Value = serde_json::from_str(&view.day_strip_json).unwrap();
    let days = &blob[comp_id.to_string()]["days"];
    assert_eq!(
        days[0]["spans"],
        serde_json::json!([
            { "state": "No data", "state_class": "day-pop-status--none", "duration": "" },
        ])
    );
    assert_eq!(
        days[1]["spans"],
        serde_json::json!([]),
        "a checked day reads as no downtime"
    );
}

#[test]
fn an_incident_header_does_not_repeat_a_component_its_title_names() {
    let now = Utc::now();
    let mut inc = fake_incident(now, 1, "API down");
    assert_eq!(
        build_incident_header(&inc, now, Tr::default()).component_name,
        ""
    );
    for title in ["Latency spike", "APIs slow", "RAPID-APIv2"] {
        inc.title = title.into();
        let header = build_incident_header(&inc, now, Tr::default());
        assert_eq!(header.component_name, "API", "{title}");
    }
    inc.title = "Errors on the API.".into();
    assert_eq!(
        build_incident_header(&inc, now, Tr::default()).component_name,
        ""
    );
}

#[test]
fn a_day_cell_is_coloured_by_how_long_it_was_down() {
    let mut p = sample_page();
    let c = &mut p.groups[0].components[0];
    let n = c.history.len();
    // A four-minute total outage, then a day that lost an hour and a half.
    c.history[n - 2] = DayState::MajorOutage;
    c.downtime[n - 2].major_secs = 4 * 60;
    c.history[n - 1] = DayState::MajorOutage;
    c.downtime[n - 1].major_secs = 90 * 60;
    let view = build_view(&p, &[], &Default::default(), all_tab(), Tr::default());
    let cells = &view.groups[0].components[0].history;
    assert_eq!(cells[n - 2].class, "day-cell--deg");
    assert_eq!(cells[n - 1].class, "day-cell--maj");
    assert!(
        cells[n - 2].aria_label.ends_with("— Major outage 4m"),
        "{}",
        cells[n - 2].aria_label
    );
    assert!(cells[0].aria_label.ends_with("— Operational"));
}

#[test]
fn day_strip_blob_html_safe() {
    // An attacker-controlled incident title may not introduce ANY raw
    // `<`, `>`, or `&` into the inline JSON — those would let a title
    // close the <script>, open a comment (`<!--`), or break CDATA.
    let p = sample_page();
    let comp_id = p.groups[0].components[0].id;
    let marker = HistoryMarker {
        kind: MarkerKind::Incident,
        id: Uuid::new_v4(),
        component_id: comp_id,
        title: "evil </script><!--<img src=x>& bad".into(),
        started_at: p.generated_at - ChronoDuration::minutes(30),
        ended_at: Some(p.generated_at - ChronoDuration::minutes(5)),
    };
    let view = build_view(&p, &[marker], &Default::default(), all_tab(), Tr::default());
    assert!(!view.day_strip_json.contains('<'));
    assert!(!view.day_strip_json.contains('>'));
    // `&` appears only as `&` — never raw.
    assert!(!view.day_strip_json.contains('&'));
    assert!(view.day_strip_json.contains("\\u003c"));
    // Round-trip safety: the encoded blob still parses back to the
    // original string after JSON.parse.
    let parsed: serde_json::Value = serde_json::from_str(&view.day_strip_json).expect("valid json");
    let title = parsed[comp_id.to_string()]["days"]
        .as_array()
        .and_then(|days| {
            days.iter()
                .rev()
                .find(|d| !d["related"].as_array().unwrap().is_empty())
        })
        .map(|d| d["related"][0]["title"].as_str().unwrap().to_string())
        .expect("found title");
    assert_eq!(title, "evil </script><!--<img src=x>& bad");
}

#[test]
fn day_related_keeps_incidents_touching_the_day() {
    let comp_id = Uuid::new_v4();
    let now = Utc::now();
    let day_start = now
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .map(|nd| DateTime::<Utc>::from_naive_utc_and_offset(nd, Utc))
        .unwrap();
    let day_end = day_start + ChronoDuration::days(1);
    let inc = HistoryMarker {
        kind: MarkerKind::Incident,
        id: Uuid::new_v4(),
        component_id: comp_id,
        title: "spans midnight".into(),
        started_at: day_start - ChronoDuration::hours(3),
        ended_at: Some(day_start + ChronoDuration::hours(2)),
    };
    let pool: Vec<&HistoryMarker> = vec![&inc];
    assert_eq!(day_related(&pool, &HOST, day_start, day_end, now).len(), 1);
    let before = day_start - ChronoDuration::days(1);
    assert!(day_related(&pool, &HOST, before - ChronoDuration::days(1), before, now).is_empty());
    let empty: Vec<&HistoryMarker> = Vec::new();
    assert!(day_related(&empty, &HOST, day_start, day_end, now).is_empty());
}

#[test]
fn fragment_renders_region_without_doctype() {
    let view = build_view(
        &sample_page(),
        &[],
        &Default::default(),
        all_tab(),
        Tr::default(),
    );
    let html = StatusRegion {
        tr: Tr::default(),
        view,
    }
    .render()
    .unwrap();
    assert!(!html.contains("<!doctype html>"));
    assert!(!html.contains("<header"), "no page chrome");
    assert!(html.contains(r#"id="status-region""#));
    assert!(html.contains(r#"hx-trigger="every 30s, sm:poll-resume from:body""#));
    assert!(html.contains("Gateway"));
    // Re-armed on every swap, so both markers survive the zone replacing itself.
    assert!(html.contains("data-poll-pause"));
    assert!(html.contains("data-reload-on-404"));
    // An outerHTML swap inserts every top-level node beside the target.
    assert!(html.starts_with("<div id=\"status-region\""));
    assert!(html.ends_with("</div>"));
}

#[test]
fn empty_page_renders_with_zero_components() {
    let mut p = sample_page();
    p.groups.clear();
    let view = build_view(&p, &[], &Default::default(), all_tab(), Tr::default());
    let html = StatusFullPage {
        reader: Reader::default(),
        tr: Tr::default(),
        view,
        branding: BrandingView::sample(PublicOrgBranding::default()),
        og: OgMeta::default(),
    }
    .render()
    .unwrap();
    assert!(html.contains("No public components"));
}

#[test]
fn active_incident_banner_renders_when_present() {
    let mut p = sample_page();
    p.overall = OverallStatus {
        state: OverallState::MinorDisruption,
        label: "Minor Service Disruption".into(),
    };
    p.active_incidents.push(PublicIncident {
        id: Uuid::nil(),
        component_id: Some(Uuid::nil()),
        monitor: Some(Uuid::nil()),
        component_name: "Gateway".into(),
        title: "Latency spike".into(),
        description: None,
        started_at: Utc::now() - ChronoDuration::minutes(14),
        ended_at: None,
        severity: IncidentSeverity::Major,
        impact: IncidentImpact::MajorOutage,
        status_phase: IncidentStatusPhase::Identified,
        updates: vec![PublicIncidentUpdate {
            posted_at: Utc::now() - ChronoDuration::minutes(2),
            phase: IncidentStatusPhase::Identified,
            message: "Rolling back the deploy.".into(),
            generated: false,
        }],
        postmortem: None,
        recovered: Vec::new(),
        paused: Default::default(),
        recovering: false,
        automatic: false,
    });
    let view = build_view(&p, &[], &Default::default(), all_tab(), Tr::default());
    let html = StatusFullPage {
        reader: Reader::default(),
        tr: Tr::default(),
        view,
        branding: BrandingView::sample(PublicOrgBranding::default()),
        og: OgMeta::default(),
    }
    .render()
    .unwrap();
    assert!(html.contains("Active incident"));
    assert!(html.contains("Latency spike"));
    assert!(html.contains("Identified"));
    assert!(html.contains("Rolling back the deploy."));
}

#[test]
fn a_recovering_page_says_so_in_its_banner() {
    let mut p = sample_page();
    p.overall.state = OverallState::Recovering;
    let view = build_view(&p, &[], &Default::default(), all_tab(), Tr::default());
    assert_eq!(view.overall_label, "Service Recovering");
    assert_eq!(view.overall_class, "public-overall--rec");
    assert_eq!(view.overall_icon, "\u{21BB}");
}

fn update(message: &str) -> PublicIncidentUpdate {
    PublicIncidentUpdate {
        posted_at: Utc::now(),
        phase: IncidentStatusPhase::Investigating,
        message: message.into(),
        generated: false,
    }
}

fn status_html(incident: PublicIncident) -> String {
    let mut p = sample_page();
    p.active_incidents.push(incident);
    let view = build_view(&p, &[], &Default::default(), all_tab(), Tr::default());
    StatusFullPage {
        reader: Reader::default(),
        tr: Tr::default(),
        view,
        branding: BrandingView::sample(PublicOrgBranding::default()),
        og: OgMeta::default(),
    }
    .render()
    .unwrap()
}

fn detail_html(incident: &PublicIncident) -> String {
    IncidentDetailPage {
        tr: Tr::default(),
        branding: BrandingView::sample(PublicOrgBranding::default()),
        incident: IncidentDetailView::from_incident(incident, Utc::now(), Tr::default()),
        generated_at: Utc::now(),
        reader: Reader::default(),
        og: OgMeta::default(),
    }
    .render()
    .unwrap()
}

#[test]
fn an_incident_description_shows_under_its_title_on_the_card_and_its_page() {
    let mut inc = fake_incident(Utc::now() - ChronoDuration::minutes(20), 7, "API down");
    inc.ended_at = None;
    inc.description = Some("Checkout fails for **EU** cards <b>now</b>.".into());
    inc.updates.push(update("Rolling back the deploy."));

    let card = status_html(inc.clone());
    assert!(
        card.contains("Checkout fails for EU cards &#60;b&#62;now&#60;/b&#62;."),
        "plain words, escaped: {card}"
    );
    assert!(card.contains("Rolling back the deploy."));

    let page = detail_html(&inc);
    assert!(
        page.contains("Checkout fails for <strong>EU</strong> cards &lt;b&gt;now&lt;/b&gt;."),
        "{page}"
    );
}

#[test]
fn a_description_an_update_already_says_is_not_shown_twice() {
    let mut inc = fake_incident(Utc::now() - ChronoDuration::minutes(20), 7, "API down");
    inc.ended_at = None;
    inc.description = Some("Checkout fails for EU cards.".into());
    inc.updates.push(update("Checkout fails for EU cards."));
    assert_eq!(
        status_html(inc.clone())
            .matches("Checkout fails for EU cards.")
            .count(),
        1,
        "the card shows the opening update alone"
    );
    assert_eq!(
        detail_html(&inc)
            .matches("Checkout fails for EU cards.")
            .count(),
        1
    );

    inc.updates.push(update("Rolling back the deploy."));
    let card = status_html(inc.clone());
    assert!(
        card.contains("Checkout fails for EU cards."),
        "the card shows only the latest update, so the description stands: {card}"
    );
    assert_eq!(
        detail_html(&inc)
            .matches("Checkout fails for EU cards.")
            .count(),
        1,
        "the page still lists the update that says it"
    );
}

#[test]
fn a_description_matches_an_update_whatever_its_line_endings() {
    let mut inc = fake_incident(Utc::now(), 7, "API down");
    inc.description = Some("EU cards fail.\n\nRefunds are safe.".into());
    inc.updates
        .push(update("EU cards fail.\r\n\r\nRefunds are safe.  "));
    assert_eq!(inc.description_beside(&inc.updates), None);

    inc.updates[0].message = "EU cards fail.".into();
    assert!(inc.description_beside(&inc.updates).is_some());
}

#[test]
fn maintenance_card_renders_when_present() {
    let mut p = sample_page();
    p.active_maintenance.push(PublicMaintenance {
        updates: vec![
            PublicMaintenanceUpdate {
                posted_at: Utc::now() - ChronoDuration::minutes(4),
                phase: MaintenanceUpdatePhase::InProgress,
                message: "Started on time.".into(),
            },
            PublicMaintenanceUpdate {
                posted_at: Utc::now() - ChronoDuration::minutes(1),
                phase: MaintenanceUpdatePhase::InProgress,
                message: "Running late, done by 23:30 UTC.".into(),
            },
        ],
        id: Uuid::nil(),
        title: "DB upgrade".into(),
        description: Some("Brief".into()),
        starts_at: Utc::now() - ChronoDuration::minutes(5),
        ends_at: Utc::now() + ChronoDuration::hours(1),
        affected_component_names: vec!["Gateway".into()],
    });
    let view = build_view(&p, &[], &Default::default(), all_tab(), Tr::default());
    let html = StatusFullPage {
        reader: Reader::default(),
        tr: Tr::default(),
        view,
        branding: BrandingView::sample(PublicOrgBranding::default()),
        og: OgMeta::default(),
    }
    .render()
    .unwrap();
    assert!(html.contains("Scheduled maintenance"));
    assert!(html.contains("DB upgrade"));
    assert!(html.contains("Gateway"));
    assert!(html.contains("Latest update"));
    assert!(html.contains("Running late, done by 23:30 UTC."));
    assert!(!html.contains("Started on time."), "only the newest update");
    assert!(
        html.contains(r#"data-tz="window""#),
        "a window's times name their zone"
    );
}

#[test]
fn a_maintenance_day_links_to_the_window_in_the_archive() {
    let mut p = sample_page();
    p.generated_at = p
        .generated_at
        .date_naive()
        .and_hms_opt(12, 0, 0)
        .unwrap()
        .and_utc();
    let comp_id = p.groups[0].components[0].id;
    let last = p.groups[0].components[0].history.len() - 1;
    p.groups[0].components[0].history[last] = DayState::Maintenance;
    let id = Uuid::from_u128(7);
    let started = p.generated_at - ChronoDuration::hours(4);
    // The monitor left the window and came back: two stretches, one day.
    let stretch = |from: i64, until: i64| HistoryMarker {
        kind: MarkerKind::Maintenance { starts_at: started },
        id,
        component_id: comp_id,
        title: "Maintenance: Database upgrade".into(),
        started_at: p.generated_at - ChronoDuration::minutes(from),
        ended_at: Some(p.generated_at - ChronoDuration::minutes(until)),
    };
    let markers = [stretch(150, 120), stretch(90, 60)];
    let view = build_view(&p, &markers, &Default::default(), all_tab(), Tr::default());
    assert_eq!(
        view.groups[0].components[0].history[last].class,
        "day-cell--mnt"
    );
    let blob: serde_json::Value = serde_json::from_str(&view.day_strip_json).unwrap();
    let day = &blob[comp_id.to_string()]["days"][last]["related"];
    assert_eq!(day.as_array().unwrap().len(), 1, "one link per window");
    let related = &day[0];
    assert_eq!(related["title"], "Maintenance: Database upgrade");
    let url = related["url"].as_str().unwrap();
    let (path, anchor) = url.split_once('#').unwrap();
    assert_eq!(anchor, format!("past-{id}"));
    let cursor = path
        .strip_prefix("/status/incidents?show=maintenance&cursor=")
        .unwrap();
    let from = crate::pagination::HistoryCursor::decode(cursor).unwrap();
    assert!(
        (started, id) < (from.started_at, from.id),
        "the archive page starts with the window"
    );
    let tied_after = Uuid::from_u128(id.as_u128() + 1);
    assert!(
        (started, tied_after) >= (from.started_at, from.id),
        "a window that started with it and sorts above it is on an earlier page"
    );
}

#[test]
fn day_classes_cover_all_states() {
    for s in [
        DayState::Operational,
        DayState::Degraded,
        DayState::PartialOutage,
        DayState::MajorOutage,
        DayState::Maintenance,
        DayState::NoData,
    ] {
        let (class, label, tint) = day_classes(s);
        assert!(!class.is_empty());
        assert!(!label.is_empty());
        assert!(tint.starts_with("day-pop-status--"));
    }
}

#[test]
fn every_status_label_has_a_message_in_every_locale() {
    let mut ids = Vec::new();
    for s in [
        OverallState::Operational,
        OverallState::Maintenance,
        OverallState::Recovering,
        OverallState::MinorDisruption,
        OverallState::PartialOutage,
        OverallState::MajorOutage,
    ] {
        let (_, _, aria) = overall_classes(s);
        ids.extend([
            crate::public_status::overall_status::overall_label_id(s),
            aria,
        ]);
    }
    for s in [
        PublicComponentStatus::Operational,
        PublicComponentStatus::Degraded,
        PublicComponentStatus::PartialOutage,
        PublicComponentStatus::MajorOutage,
        PublicComponentStatus::Maintenance,
        PublicComponentStatus::NoData,
    ] {
        ids.push(component_classes(s).0);
    }
    for s in [
        DayState::Operational,
        DayState::Degraded,
        DayState::PartialOutage,
        DayState::MajorOutage,
        DayState::Maintenance,
        DayState::NoData,
    ] {
        ids.push(day_classes(s).1);
    }
    for i in [
        IncidentImpact::Degraded,
        IncidentImpact::PartialOutage,
        IncidentImpact::MajorOutage,
    ] {
        ids.push(impact_classes(i).0);
    }
    for p in [
        IncidentStatusPhase::Investigating,
        IncidentStatusPhase::Identified,
        IncidentStatusPhase::Monitoring,
        IncidentStatusPhase::Resolved,
        IncidentStatusPhase::Postmortem,
    ] {
        ids.push(phase_classes(p).0);
    }
    for locale in crate::domain::Locale::ALL {
        for id in &ids {
            assert_ne!(Tr::new(locale).t(id), *id, "{locale:?} has no {id}");
        }
    }
}

fn render_status(tr: Tr) -> String {
    StatusFullPage {
        reader: Reader::default(),
        tr,
        view: build_view(&sample_page(), &[], &Default::default(), all_tab(), tr),
        branding: BrandingView::sample(PublicOrgBranding::default()),
        og: OgMeta::default(),
    }
    .render()
    .unwrap()
}

#[test]
fn german_page_renders_german_chrome() {
    let html = render_status(Tr::new(crate::domain::Locale::De));
    assert!(
        html.contains(r#"<html lang="de" data-time-locale="de">"#),
        "{html}"
    );
    assert!(html.contains(r#"<meta property="og:locale" content="de_DE">"#));
    assert!(html.contains("Updates abonnieren"));
    assert!(html.contains("Verfügbarkeit"));
    assert!(!html.contains("Subscribe to updates"));
    assert!(!html.contains("Last checked"));
    assert!(!html.contains('\u{2068}'));
}

#[test]
fn european_portuguese_page_carries_its_full_tag() {
    let html = render_status(Tr::new(crate::domain::Locale::PtPt));
    assert!(
        html.contains(r#"<html lang="pt-PT" data-time-locale="pt-PT">"#),
        "{html}"
    );
    assert!(html.contains(r#"<meta property="og:locale" content="pt_PT">"#));
    assert!(html.contains("Subscrever atualizações"));
    assert!(!html.contains("Subscribe to updates"));
}

#[test]
fn simplified_chinese_page_renders_chinese_chrome() {
    let html = render_status(Tr::new(crate::domain::Locale::ZhCn));
    assert!(
        html.contains(r#"<html lang="zh-CN" data-time-locale="zh-CN">"#),
        "{html}"
    );
    assert!(html.contains(r#"<meta property="og:locale" content="zh_CN">"#));
    assert!(html.contains("订阅更新"));
    assert!(!html.contains("Subscribe to updates"));
    assert!(!html.contains("Last checked"));
}

#[test]
fn german_summary_counts_days_and_outages_in_german() {
    let tr = Tr::new(crate::domain::Locale::De);
    let mut h = vec![DayState::Operational; 90];
    h[10] = DayState::MajorOutage;
    assert_eq!(
        history_summary(&h, &[], tr),
        "90 Tage, 1 Ausfall, 0 beeinträchtigt"
    );
    assert_eq!(
        history_summary(&[DayState::Operational], &[], tr),
        "1 Tag, keine Störungen"
    );
}

#[test]
fn history_summary_tallies_painted_days() {
    let mut h = vec![DayState::Operational; 90];
    h[10] = DayState::MajorOutage;
    assert_eq!(
        history_summary(&h, &[], Tr::default()),
        "90 days, 1 outage, 0 degraded"
    );
    assert_eq!(
        history_summary(&[DayState::NoData; 90], &[], Tr::default()),
        "90 days, no data"
    );
    let mut planned = vec![DayState::NoData; 90];
    planned[40] = DayState::Maintenance;
    planned[41] = DayState::Maintenance;
    assert_eq!(
        history_summary(&planned, &[], Tr::default()),
        "90 days, no data",
        "a window is no evidence of health"
    );
    let mut checked = vec![false; 90];
    checked[40] = true;
    checked[41] = true;
    assert_eq!(
        history_summary(&planned, &checked, Tr::default()),
        "2 days, no incidents",
        "checked through the window, its days count"
    );
    checked[41] = false;
    planned[50] = DayState::Operational;
    assert_eq!(
        history_summary(&planned, &checked, Tr::default()),
        "2 days, no incidents",
        "an unchecked maintenance day does not"
    );
}

#[test]
fn component_uptime_is_the_aggregator_figure_not_a_day_ratio() {
    let mut c = sample_page().groups[0].components[0].clone();
    c.history[10] = DayState::MajorOutage;
    c.uptime_pct = Some(99.972);
    let view = build_component(
        &c,
        &Default::default(),
        &DayText::new(Tr::default(), Utc::now(), 90),
    );
    assert_eq!(view.uptime_label, "99.97%");
    c.uptime_pct = Some(100.0);
    assert_eq!(
        build_component(
            &c,
            &Default::default(),
            &DayText::new(Tr::default(), Utc::now(), 90)
        )
        .uptime_label,
        "100%"
    );
    c.uptime_pct = None;
    assert_eq!(
        build_component(
            &c,
            &Default::default(),
            &DayText::new(Tr::default(), Utc::now(), 90)
        )
        .uptime_label,
        "—"
    );
}

#[test]
fn incident_detail_renders() {
    let inc = PublicIncident {
        id: Uuid::nil(),
        component_id: Some(Uuid::nil()),
        monitor: Some(Uuid::nil()),
        component_name: "Gateway".into(),
        title: "Latency spike".into(),
        description: None,
        started_at: Utc::now() - ChronoDuration::minutes(30),
        ended_at: Some(Utc::now()),
        severity: IncidentSeverity::Major,
        impact: IncidentImpact::MajorOutage,
        status_phase: IncidentStatusPhase::Resolved,
        updates: vec![
            PublicIncidentUpdate {
                posted_at: Utc::now() - ChronoDuration::minutes(25),
                phase: IncidentStatusPhase::Investigating,
                message: "Looking into it.".into(),
                generated: false,
            },
            PublicIncidentUpdate {
                posted_at: Utc::now() - ChronoDuration::minutes(5),
                phase: IncidentStatusPhase::Resolved,
                message: "Rolled back the deploy.".into(),
                generated: false,
            },
        ],
        postmortem: None,
        recovered: Vec::new(),
        paused: Default::default(),
        recovering: false,
        automatic: false,
    };
    let detail = IncidentDetailView::from_incident(&inc, Utc::now(), Tr::default());
    let html = IncidentDetailPage {
        tr: Tr::default(),
        branding: BrandingView::sample(PublicOrgBranding::default()),
        incident: detail,
        generated_at: Utc::now(),
        reader: Reader::default(),
        og: OgMeta::default(),
    }
    .render()
    .unwrap();
    assert!(html.starts_with("<!doctype html>"));
    assert!(html.contains("Latency spike"));
    assert!(html.contains("Investigating"));
    assert!(html.contains("Resolved"));
    assert!(html.contains("Rolled back the deploy."));
}

#[test]
fn a_recovering_incident_reads_as_monitoring_without_the_ongoing_badge() {
    let mut inc = fake_incident(Utc::now() - ChronoDuration::minutes(20), 7, "API down");
    inc.ended_at = None;
    let page = |inc: &PublicIncident| {
        IncidentDetailPage {
            tr: Tr::default(),
            branding: BrandingView::sample(PublicOrgBranding::default()),
            incident: IncidentDetailView::from_incident(inc, Utc::now(), Tr::default()),
            generated_at: Utc::now(),
            reader: Reader::default(),
            og: OgMeta::default(),
        }
        .render()
        .unwrap()
    };
    assert!(
        page(&inc).contains("status-badge--down"),
        "down and ongoing"
    );

    inc.status_phase = IncidentStatusPhase::Investigating.shown(true);
    inc.recovering = true;
    let html = page(&inc);
    assert!(!html.contains("status-badge--down"), "{html}");
    assert!(html.contains("public-phase--monitoring"));
}

#[test]
fn incident_detail_renders_published_postmortem() {
    let mut inc = fake_incident(Utc::now() - ChronoDuration::hours(2), 9, "DB outage");
    inc.postmortem = Some(crate::domain::PublicPostmortem {
        summary: Some("Connection pool exhausted.".into()),
        root_cause: Some("Missing timeout.".into()),
        impact: None,
        action_items: vec![crate::domain::PublicActionItem {
            text: "Cap pool checkout".into(),
            done: true,
        }],
        published_at: Utc::now(),
    });
    let html = IncidentDetailPage {
        tr: Tr::default(),
        branding: BrandingView::sample(PublicOrgBranding::default()),
        incident: IncidentDetailView::from_incident(&inc, Utc::now(), Tr::default()),
        generated_at: Utc::now(),
        reader: Reader::default(),
        og: OgMeta::default(),
    }
    .render()
    .unwrap();
    assert!(html.contains("Postmortem"));
    assert!(html.contains("Connection pool exhausted."));
    assert!(html.contains("Cap pool checkout"));

    // No postmortem → no section.
    let mut plain = fake_incident(Utc::now() - ChronoDuration::hours(2), 8, "Blip");
    plain.postmortem = None;
    let html2 = IncidentDetailPage {
        tr: Tr::default(),
        branding: BrandingView::sample(PublicOrgBranding::default()),
        incident: IncidentDetailView::from_incident(&plain, Utc::now(), Tr::default()),
        generated_at: Utc::now(),
        reader: Reader::default(),
        og: OgMeta::default(),
    }
    .render()
    .unwrap();
    assert!(!html2.contains("Postmortem"));
}

#[test]
fn branding_renders_logo_about_and_color() {
    let view = build_view(
        &sample_page(),
        &[],
        &Default::default(),
        all_tab(),
        Tr::default(),
    );
    let branding = BrandingView::sample(PublicOrgBranding {
        public_display_name: Some("Acme Public".into()),
        public_about: Some("**hi** there".into()),
        public_brand_color: Some("#ff0000".into()),
        logo_hash: Some("deadbeefcafef00d".into()),
        public_show_powered_by: Some(false),
        ..PublicOrgBranding::default()
    });
    let html = StatusFullPage {
        reader: Reader::default(),
        tr: Tr::default(),
        view,
        branding,
        og: OgMeta::default(),
    }
    .render()
    .unwrap();
    assert!(html.contains("Acme Public Status"));
    assert!(html.contains("--brand-color: #ff0000;"));
    assert!(html.contains(r#"src="/status/branding/logo?v=deadbeefcafef00d""#));
    assert!(html.contains("<strong>hi</strong> there"));
    assert!(!html.contains("Powered by"));
    assert!(!html.contains("uptimepage.dev/free-status-page"));
}

#[test]
fn og_tags_render_with_image_when_marketing_origin_set() {
    let view = build_view(
        &sample_page(),
        &[],
        &Default::default(),
        all_tab(),
        Tr::default(),
    );
    let html = StatusFullPage {
        reader: Reader::default(),
        tr: Tr::default(),
        view,
        branding: BrandingView::sample(PublicOrgBranding::default()),
        og: OgMeta {
            title: "Acme Status".into(),
            description: "Live operational status for Acme.".into(),
            og_type: "website",
            url: "https://acme.uptimepage.dev/status".into(),
            image: "https://uptimepage.dev/static/marketing/og-status.png".into(),
            site_name: "Acme".into(),
        },
    }
    .render()
    .unwrap();
    assert!(html.contains(r#"<meta property="og:title" content="Acme Status">"#));
    assert!(html.contains(r#"<meta property="og:site_name" content="Acme">"#));
    assert!(html.contains(r#"<link rel="canonical" href="https://acme.uptimepage.dev/status">"#));
    assert!(
        html.contains(r#"<meta property="og:url" content="https://acme.uptimepage.dev/status">"#)
    );
    assert!(html.contains(
        r#"<meta property="og:image" content="https://uptimepage.dev/static/marketing/og-status.png">"#
    ));
    assert!(html.contains(r#"<meta name="twitter:card" content="summary_large_image">"#));
    assert!(html.contains(
        r#"<meta name="twitter:image" content="https://uptimepage.dev/static/marketing/og-status.png">"#
    ));
}

#[test]
fn incident_description_drops_the_subject_when_the_component_is_unnamed() {
    assert!(
        incident_description("Checkout 500s", "API", "Acme", Tr::default())
            .starts_with("Checkout 500s, affecting API:")
    );
    assert!(
        incident_description("Checkout 500s", "", "Acme", Tr::default())
            .starts_with("Checkout 500s: current")
    );
}

#[test]
fn incident_description_names_the_page_once() {
    assert!(
        incident_description("Outage", "", "Acme", Tr::default())
            .ends_with("on the Acme Status page.")
    );
    assert!(
        incident_description("Outage", "", "Acme Status", Tr::default())
            .ends_with("on the Acme Status page.")
    );
    let long = incident_description(
        "Outage",
        "",
        "Northwind Trading Co. Status Page",
        Tr::default(),
    );
    assert!(long.ends_with(" Status page."), "{long}");
    let ends_in_status = incident_description(
        "Outage",
        "",
        "Northwind Trading Company Status",
        Tr::default(),
    );
    assert!(
        ends_in_status.ends_with("on the Northwind Trading Company Status page."),
        "{ends_in_status}"
    );
    let longer = incident_description(
        "Outage",
        "",
        "Northwind Trading Company Europe Status",
        Tr::default(),
    );
    assert!(longer.ends_with(" Status page."), "{longer}");
}

#[test]
fn incident_descriptions_differ_per_incident() {
    assert_ne!(
        incident_description("Checkout 500s", "API", "Acme", Tr::default()),
        incident_description("Latency spike", "API", "Acme", Tr::default())
    );
}

#[test]
fn a_page_with_the_badge_shares_the_branded_card_from_the_site() {
    assert_eq!(
        og_image(
            "https://uptimepage.dev",
            Some("https://acme.uptimepage.dev"),
            true
        ),
        "https://uptimepage.dev/static/marketing/og-status.png"
    );
}

/// White-label pages and self-hosted ones advertise nobody.
#[test]
fn every_other_page_shares_the_brand_free_card_from_its_own_host() {
    for (site, branded) in [("https://uptimepage.dev", false), ("", true), ("", false)] {
        let image = og_image(site, Some("https://status.acme.test"), branded);
        assert!(
            image.starts_with("https://status.acme.test/static/img/og-status.png"),
            "{image}"
        );
    }
    assert!(og_image("", None, false).is_empty());
}

#[test]
fn og_tags_fall_back_to_summary_when_image_empty() {
    let view = build_view(
        &sample_page(),
        &[],
        &Default::default(),
        all_tab(),
        Tr::default(),
    );
    let html = StatusFullPage {
        reader: Reader::default(),
        tr: Tr::default(),
        view,
        branding: BrandingView::sample(PublicOrgBranding::default()),
        og: OgMeta {
            title: "Acme Status".into(),
            description: "Live operational status for Acme.".into(),
            og_type: "website",
            url: String::new(),
            image: String::new(),
            site_name: String::new(),
        },
    }
    .render()
    .unwrap();
    assert!(html.contains(r#"<meta name="twitter:card" content="summary">"#));
    assert!(!html.contains("og:image"));
    assert!(!html.contains("og:site_name"));
    assert!(!html.contains("og:url"));
    assert!(!html.contains("rel=\"canonical\""));
    assert!(!html.contains("twitter:image"));
}

#[test]
fn powered_by_shown_by_default() {
    let view = build_view(
        &sample_page(),
        &[],
        &Default::default(),
        all_tab(),
        Tr::default(),
    );
    let html = StatusFullPage {
        reader: Reader::default(),
        tr: Tr::default(),
        view,
        branding: BrandingView::sample(PublicOrgBranding::default()),
        og: OgMeta::default(),
    }
    .render()
    .unwrap();
    assert!(html.contains("Powered by"));
    assert!(
        html.contains(r#"<a href="https://uptimepage.dev/free-status-page?utm_source=status-page&#38;utm_medium=powered-by&#38;utm_campaign=footer" class="hover:text-body"><svg "#),
        "{html}"
    );
    assert!(html.contains("<title>uptimepage</title>"), "{html}");
}

/// The credit carries the page's host, so a visit to the site can be traced
/// to the page it came from, and links the landing in the page's language.
#[test]
fn powered_by_names_the_page_that_sent_the_visit() {
    let branding = BrandingView {
        credit_host: Some("status.acme.test".into()),
        ..BrandingView::sample(PublicOrgBranding::default())
    };
    let html = StatusFullPage {
        reader: Reader::default(),
        tr: Tr::new(crate::domain::Locale::De),
        view: build_view(
            &sample_page(),
            &[],
            &Default::default(),
            all_tab(),
            Tr::default(),
        ),
        branding,
        og: OgMeta::default(),
    }
    .render()
    .unwrap();
    assert!(
        html.contains(
            "https://uptimepage.dev/de/free-status-page?utm_source=status-page&#38;utm_medium=powered-by\
             &#38;utm_campaign=footer&#38;utm_content=status.acme.test"
        ),
        "{html}"
    );
}

#[test]
fn footer_source_links_follow_their_flag() {
    let branding = |show_source_links| BrandingView {
        show_source_links,
        ..BrandingView::sample(PublicOrgBranding::default())
    };
    let status = |b: BrandingView| {
        StatusFullPage {
            reader: Reader::default(),
            tr: Tr::default(),
            view: build_view(
                &sample_page(),
                &[],
                &Default::default(),
                all_tab(),
                Tr::default(),
            ),
            branding: b,
            og: OgMeta::default(),
        }
        .render()
        .unwrap()
    };
    let incident = |b: BrandingView| {
        let inc = fake_incident(Utc::now() - ChronoDuration::hours(2), 8, "Blip");
        IncidentDetailPage {
            tr: Tr::default(),
            branding: b,
            incident: IncidentDetailView::from_incident(&inc, Utc::now(), Tr::default()),
            generated_at: Utc::now(),
            reader: Reader::default(),
            og: OgMeta::default(),
        }
        .render()
        .unwrap()
    };
    for render in [&status as &dyn Fn(BrandingView) -> String, &incident] {
        let html = render(branding(true));
        assert!(html.contains(">Licenses</a>"));
        assert!(html.contains("Source code (AGPL-3.0)"));
        let html = render(branding(false));
        assert!(!html.contains(">Licenses</a>"));
        assert!(!html.contains("Source code (AGPL-3.0)"));
    }
}

// PRE-MORTEM PM #6: a relaxed DB/app validator must not let a crafted
// brand colour break out of the `:root` rule. The template-side
// sanitiser is the independent layer that holds even then.
#[test]
fn malicious_brand_color_cannot_escape_style_rule() {
    let view = build_view(
        &sample_page(),
        &[],
        &Default::default(),
        all_tab(),
        Tr::default(),
    );
    let branding = BrandingView::sample(PublicOrgBranding {
        public_brand_color: Some("red; } body { display: none } /*".into()),
        ..PublicOrgBranding::default()
    });
    let html = StatusFullPage {
        reader: Reader::default(),
        tr: Tr::default(),
        view,
        branding,
        og: OgMeta::default(),
    }
    .render()
    .unwrap();
    // Exactly one `--brand-color:` declaration, and it is the default —
    // `var(--brand-color)` uses have no colon so they don't match.
    assert_eq!(html.matches("--brand-color:").count(), 1);
    assert!(html.contains("--brand-color: #3b82f6;"));
    assert!(!html.contains("display: none"));
    assert!(!html.contains("} body {"));
}

fn fake_incident(started_at: DateTime<Utc>, id_low: u8, title: &str) -> PublicIncident {
    let mut id_bytes = [0u8; 16];
    id_bytes[15] = id_low;
    PublicIncident {
        id: Uuid::from_bytes(id_bytes),
        component_id: Some(Uuid::nil()),
        monitor: Some(Uuid::nil()),
        component_name: "API".into(),
        title: title.into(),
        description: None,
        started_at,
        ended_at: Some(started_at + ChronoDuration::minutes(15)),
        severity: IncidentSeverity::Minor,
        impact: IncidentImpact::Degraded,
        status_phase: IncidentStatusPhase::Resolved,
        updates: Vec::new(),
        postmortem: None,
        recovered: Vec::new(),
        paused: Default::default(),
        recovering: false,
        automatic: false,
    }
}

#[test]
fn a_long_update_is_cut_by_characters_not_bytes() {
    let mut inc = fake_incident(Utc::now(), 1, "Störung");
    inc.updates.push(PublicIncidentUpdate {
        posted_at: Utc::now(),
        phase: IncidentStatusPhase::Identified,
        message: format!("{}ü{}", "a".repeat(239), "b".repeat(20)),
        generated: false,
    });
    let summary = build_incident_summary(&inc, &HOST, Utc::now(), Tr::default());
    assert_eq!(
        summary.latest_message.as_deref(),
        Some(format!("{}ü…", "a".repeat(239)).as_str())
    );
}

#[test]
fn bucket_by_month_groups_consecutive_incidents() {
    let now = Utc::now();
    let may_a = chrono::DateTime::parse_from_rfc3339("2026-05-22T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let may_b = chrono::DateTime::parse_from_rfc3339("2026-05-01T03:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let apr = chrono::DateTime::parse_from_rfc3339("2026-04-15T11:30:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let window = PublicMaintenance {
        updates: Vec::new(),
        id: Uuid::now_v7(),
        title: "Database upgrade".into(),
        description: None,
        starts_at: may_b + ChronoDuration::days(3),
        ends_at: may_b + ChronoDuration::days(3) + ChronoDuration::hours(1),
        affected_component_names: vec!["API".into()],
    };
    let items = vec![
        HistoryEntry::from(fake_incident(may_a, 1, "May late")),
        HistoryEntry::Maintenance(window),
        HistoryEntry::from(fake_incident(may_b, 2, "May early")),
        HistoryEntry::from(fake_incident(apr, 3, "April")),
    ];
    let buckets = bucket_by_month(items, &HOST, now, Tr::default());
    assert_eq!(buckets.len(), 2);
    assert_eq!(buckets[0].label, "May 2026");
    let may: Vec<&str> = buckets[0].rows.iter().map(|r| r.title.as_str()).collect();
    assert_eq!(may, ["May late", "Database upgrade", "May early"]);
    assert_eq!(buckets[1].label, "April 2026");
    assert_eq!(buckets[1].rows.len(), 1);
}

fn archive_page(
    tab: HistoryTab,
    months: Vec<MonthBucket>,
    cursor: Option<&str>,
    robots: &'static str,
) -> IncidentArchivePage {
    let tr = Tr::default();
    IncidentArchivePage {
        tr,
        branding: BrandingView::sample(PublicOrgBranding::default()),
        heading: tab.t(tr, "archive-heading"),
        empty: tab.t(tr, "archive-empty"),
        tabs: super::past::tab_links(&HOST.archive(), "", tab, tr),
        months,
        older_url: cursor.map(|c| archive_path(&HOST, tab, Some(c))),
        reader: Reader::default(),
        robots,
        og: OgMeta::default(),
    }
}

#[test]
fn archive_page_renders_buckets_and_next_link() {
    let now = Utc::now();
    let started = chrono::DateTime::parse_from_rfc3339("2026-05-22T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let items = vec![HistoryEntry::from(fake_incident(
        started,
        1,
        "ECS rolled back",
    ))];
    let months = bucket_by_month(items, &HOST, now, Tr::default());
    let html = archive_page(
        HistoryTab::Incidents,
        months,
        Some("opaque-cursor-token"),
        "noindex,follow",
    )
    .render()
    .unwrap();
    assert!(html.contains("<title>Incident history · "));
    assert!(html.contains("May 2026"));
    assert!(html.contains("ECS rolled back"));
    assert!(
        html.contains("/status/incidents?show=incidents&#38;cursor=opaque-cursor-token"),
        "the next page stays on the tab"
    );
    assert!(
        html.contains(
            r#"<a href="/status/incidents" id="history-tab-1" class="history-tab">All</a>"#
        )
    );
    assert!(html.contains(
        r#"<a href="/status/incidents?show=incidents" id="history-tab-2" class="history-tab" aria-current="page">Incidents</a>"#
    ));
}

#[test]
fn archive_path_keeps_the_tab_and_the_cursor() {
    assert_eq!(
        archive_path(&HOST, HistoryTab::All, None),
        "/status/incidents"
    );
    assert_eq!(
        archive_path(&HOST, HistoryTab::All, Some("c")),
        "/status/incidents?cursor=c"
    );
    assert_eq!(
        archive_path(&HOST, HistoryTab::Maintenance, Some("c")),
        "/status/incidents?show=maintenance&cursor=c"
    );
}

#[test]
fn status_url_puts_the_page_where_the_deploy_serves_it() {
    assert_eq!(
        PagePaths::published(true, "acme").url("https://acme.example.com"),
        "https://acme.example.com"
    );
    assert_eq!(
        PagePaths::published(false, "acme").url("https://status.acme.test"),
        "https://status.acme.test/status/acme"
    );
}

#[test]
fn only_the_cursorless_archive_page_on_the_default_tab_is_indexable() {
    let branding = BrandingView::sample(PublicOrgBranding::default());
    assert_eq!(
        archive_robots(HistoryTab::All, None, &branding),
        "index,follow"
    );
    assert_eq!(
        archive_robots(HistoryTab::All, Some("opaque-cursor-token"), &branding),
        "noindex,follow"
    );
    assert_eq!(
        archive_robots(HistoryTab::Maintenance, None, &branding),
        "noindex,follow"
    );
}

#[test]
fn only_a_plan_that_sells_white_label_follows_the_operators_link() {
    let page = |follow: bool| {
        let mut branding = BrandingView::sample(PublicOrgBranding {
            public_website_url: Some("https://acme.example".into()),
            ..Default::default()
        });
        branding.follow_website_link = follow;
        StatusFullPage {
            reader: Reader::default(),
            tr: Tr::default(),
            view: build_view(
                &sample_page(),
                &[],
                &Default::default(),
                all_tab(),
                Tr::default(),
            ),
            branding,
            og: OgMeta::default(),
        }
        .render()
        .unwrap()
    };
    assert!(page(true).contains(r#"<a href="https://acme.example""#));
    assert!(!page(true).contains("nofollow"));
    assert!(page(false).contains(r#"<a href="https://acme.example" rel="nofollow""#));
}

#[test]
fn the_header_brand_falls_back_to_the_status_page_root() {
    let html = StatusFullPage {
        reader: Reader::default(),
        tr: Tr::default(),
        view: build_view(
            &sample_page(),
            &[],
            &Default::default(),
            all_tab(),
            Tr::default(),
        ),
        branding: BrandingView::sample(PublicOrgBranding::default()),
        og: OgMeta::default(),
    }
    .render()
    .unwrap();
    assert!(html.contains(r#"<a href="/""#));
    assert!(!html.contains("nofollow"), "an internal link takes no rel");
}

#[test]
fn hiding_a_page_from_search_takes_every_page_with_it() {
    let branding = BrandingView::sample(PublicOrgBranding {
        public_hide_from_search: true,
        ..Default::default()
    });
    assert_eq!(branding.robots(), "noindex,follow");
    assert_eq!(
        archive_robots(HistoryTab::All, None, &branding),
        "noindex,follow"
    );

    let html = StatusFullPage {
        reader: Reader::default(),
        tr: Tr::default(),
        view: build_view(
            &sample_page(),
            &[],
            &Default::default(),
            all_tab(),
            Tr::default(),
        ),
        branding,
        og: OgMeta::default(),
    }
    .render()
    .unwrap();
    assert!(html.contains(r#"<meta name="robots" content="noindex,follow">"#));
}

#[test]
fn archive_page_renders_empty_state_without_next_link() {
    let html = archive_page(HistoryTab::Maintenance, Vec::new(), None, "noindex,follow")
        .render()
        .unwrap();
    assert!(html.contains("No maintenance recorded."));
    assert!(html.contains("Maintenance history"));
    assert!(!html.contains("Older entries"));
    assert!(html.contains(r#"<meta name="robots" content="noindex,follow">"#));
}

#[test]
fn branding_defaults_when_all_fields_null() {
    // With every override unset, the display name falls back to the org
    // name and no logo image is emitted (the header shows text). The
    // default colour and powered-by footer are covered by their own
    // tests above; this one pins the resolved-name + no-logo path.
    let view = build_view(
        &sample_page(),
        &[],
        &Default::default(),
        all_tab(),
        Tr::default(),
    );
    let branding = BrandingView::sample(PublicOrgBranding::default());
    let html = StatusFullPage {
        reader: Reader::default(),
        tr: Tr::default(),
        view,
        branding,
        og: OgMeta::default(),
    }
    .render()
    .unwrap();

    assert!(html.contains("Acme Status"), "display name = org name");
    assert!(
        !html.contains("/status/branding/logo"),
        "no logo img when path unset"
    );
}

#[test]
fn past_incidents_render_as_rows_with_older_ones_folded_away() {
    let mut p = sample_page();
    let now = p.generated_at;
    // Two blips on one component twenty minutes apart, and one from last month.
    p.recent_incidents = vec![
        fake_incident(now - ChronoDuration::hours(2), 1, "API degraded"),
        fake_incident(now - ChronoDuration::minutes(155), 2, "API degraded again"),
        fake_incident(now - ChronoDuration::days(20), 3, "API slow"),
    ];
    let view = build_view(&p, &[], &Default::default(), all_tab(), Tr::default());
    let html = StatusRegion {
        tr: Tr::default(),
        view,
    }
    .render()
    .unwrap();
    assert!(html.contains("History (30 days)"));
    let folded = format!(
        r#"<details class="past-fold" id="past-{}" data-keep-open>"#,
        Uuid::from_bytes([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2])
    );
    assert!(html.contains(&folded), "the two blips share one row");
    assert!(html.contains("2 incidents"));
    assert!(html.contains(r#"<details class="past-earlier" id="past-earlier" data-keep-open>"#));
    assert!(html.contains("1 earlier entry"));
    assert!(html.contains(r#"data-tz="day-time""#));
    assert!(!html.contains("No resolved incidents or completed maintenance in the past 7 days."));

    p.recent_incidents.truncate(0);
    p.recent_incidents
        .push(fake_incident(now - ChronoDuration::days(20), 3, "API slow"));
    let view = build_view(&p, &[], &Default::default(), all_tab(), Tr::default());
    let html = StatusRegion {
        tr: Tr::default(),
        view,
    }
    .render()
    .unwrap();
    assert!(html.contains("No resolved incidents or completed maintenance in the past 7 days."));
    assert!(!html.contains(r#"class="past-fold"#));
}

#[test]
fn a_page_with_no_history_still_shows_the_section_and_the_archive_link() {
    let view = build_view(
        &sample_page(),
        &[],
        &Default::default(),
        all_tab(),
        Tr::default(),
    );
    let html = StatusRegion {
        tr: Tr::default(),
        view,
    }
    .render()
    .unwrap();
    assert!(html.contains(r#"<section id="history""#));
    assert!(html.contains("History (30 days)"));
    assert!(html.contains("No resolved incidents or completed maintenance in the past 30 days."));
    assert!(html.contains(r#"<a href="/status/incidents" class="font-medium"#));
    assert!(html.contains(
        r#"<a href="/#history" id="history-tab-1" class="history-tab" aria-current="page">All</a>"#
    ));
}

#[test]
fn a_tab_keeps_itself_through_the_refresh_and_into_the_archive() {
    let mut p = sample_page();
    let now = p.generated_at;
    p.recent_incidents = vec![fake_incident(
        now - ChronoDuration::hours(2),
        1,
        "API degraded",
    )];
    p.recent_maintenance = vec![PublicMaintenance {
        updates: Vec::new(),
        id: Uuid::from_u128(9),
        title: "Database upgrade".into(),
        description: Some("Primary moves to new hardware.".into()),
        starts_at: now - ChronoDuration::hours(5),
        ends_at: now - ChronoDuration::hours(4),
        affected_component_names: vec!["Gateway".into()],
    }];
    let history = HistoryRequest {
        tab: HistoryTab::Maintenance,
        paths: &PRIMARY,
    };
    let view = build_view(&p, &[], &Default::default(), history, Tr::default());
    let html = StatusRegion {
        tr: Tr::default(),
        view,
    }
    .render()
    .unwrap();
    assert!(html.contains(r#"hx-get="?fragment=1&#38;show=maintenance""#));
    assert!(html.contains(r#"href="/status/incidents?show=maintenance""#));
    assert!(html.contains(
        r#"<a href="/status?show=maintenance#history" id="history-tab-3" class="history-tab" aria-current="page">Maintenance</a>"#
    ));
    assert!(html.contains("Database upgrade"));
    assert!(html.contains(r#"<span class="public-chip public-sev--mnt">Maintenance</span>"#));
    assert!(html.contains("Primary moves to new hardware."));
    assert!(
        !html.contains("API degraded"),
        "incidents are on their own tab"
    );

    let view = build_view(&p, &[], &Default::default(), all_tab(), Tr::default());
    let html = StatusRegion {
        tr: Tr::default(),
        view,
    }
    .render()
    .unwrap();
    assert!(html.contains("Database upgrade") && html.contains("API degraded"));
    assert!(html.contains(r#"hx-get="?fragment=1""#));
}

#[test]
fn a_long_maintenance_description_opens_in_place_and_hides_its_preview() {
    let mut p = sample_page();
    let now = p.generated_at;
    let full = "Traffic moves to the standby links. ".repeat(12);
    p.recent_maintenance = vec![PublicMaintenance {
        updates: Vec::new(),
        id: Uuid::from_u128(9),
        title: "Network maintenance".into(),
        description: Some(full.clone()),
        starts_at: now - ChronoDuration::hours(5),
        ends_at: now - ChronoDuration::hours(4),
        affected_component_names: vec!["Gateway".into()],
    }];
    let view = build_view(&p, &[], &Default::default(), all_tab(), Tr::default());
    let html = StatusRegion {
        tr: Tr::default(),
        view,
    }
    .render()
    .unwrap();
    assert!(
        has_class(&html, r#" id="past-"#, "group/fold"),
        "the long description opens in place"
    );
    assert!(
        has_class(&html, ">Traffic moves", "group-open/fold:hidden"),
        "the preview hides itself once the row is open"
    );
    assert!(
        html.contains(full.trim_end()),
        "the open row shows all of it"
    );
}

/// Whether the tag open where `text` first appears carries `class`.
fn has_class(html: &str, text: &str, class: &str) -> bool {
    let at = html
        .find(text)
        .unwrap_or_else(|| panic!("{text:?} is not on the page"));
    let tag = &html[html[..at].rfind('<').unwrap()..at];
    let Some(start) = tag.find("class=\"").map(|i| i + 7) else {
        return false;
    };
    tag[start..start + tag[start..].find('"').unwrap()]
        .split(' ')
        .any(|c| c == class)
}

#[test]
fn written_text_keeps_its_line_breaks() {
    let mut p = sample_page();
    let now = p.generated_at;
    let window = |id: u128, description: &str, starts_at, ends_at| PublicMaintenance {
        updates: Vec::new(),
        id: Uuid::from_u128(id),
        title: format!("Window {id}"),
        description: Some(description.into()),
        starts_at,
        ends_at,
        affected_component_names: vec!["Gateway".into()],
    };
    let update = |message: &str| PublicIncidentUpdate {
        posted_at: now - ChronoDuration::minutes(1),
        phase: IncidentStatusPhase::Identified,
        message: message.into(),
        generated: false,
    };
    p.active_maintenance = vec![window(
        1,
        "Running now.\nRead-only meanwhile.",
        now - ChronoDuration::minutes(5),
        now + ChronoDuration::hours(1),
    )];
    p.upcoming_maintenance = vec![window(
        2,
        "Starts soon.\n\nNo action needed.",
        now + ChronoDuration::hours(2),
        now + ChronoDuration::hours(3),
    )];
    let mut late = window(
        3,
        "Disks swap one by one.",
        now - ChronoDuration::hours(6),
        now - ChronoDuration::hours(5),
    );
    late.updates.push(PublicMaintenanceUpdate {
        posted_at: now - ChronoDuration::hours(5),
        phase: MaintenanceUpdatePhase::Completed,
        message: "Ran late.\n\nAll disks swapped.".into(),
    });
    p.recent_maintenance = vec![
        window(
            4,
            "Done early.\n\nNo data lost.",
            now - ChronoDuration::hours(4),
            now - ChronoDuration::hours(3),
        ),
        late,
    ];
    let mut open = fake_incident(now - ChronoDuration::minutes(14), 1, "Latency spike");
    open.ended_at = None;
    open.status_phase = IncidentStatusPhase::Identified;
    open.updates
        .push(update("Investigating.\n\nNext update in 30 minutes."));
    let mut resolved = fake_incident(now - ChronoDuration::hours(8), 2, "API degraded");
    resolved
        .updates
        .push(update("Rolled back.\n\nErrors cleared."));
    p.active_incidents = vec![open];
    p.recent_incidents = vec![resolved];
    let view = build_view(&p, &[], &Default::default(), all_tab(), Tr::default());
    let html = StatusRegion {
        tr: Tr::default(),
        view,
    }
    .render()
    .unwrap();
    for text in [
        "“Investigating.\n\nNext update in 30 minutes.”",
        ">Done early.\n\nNo data lost.<",
        ">Ran late.\n\nAll disks swapped.<",
        ">Rolled back.\n\nErrors cleared.<",
    ] {
        assert!(
            has_class(&html, text, "whitespace-pre-line"),
            "the preview {text:?} keeps its line breaks"
        );
    }
    for written in [
        "<p>Running now.<br>\nRead-only meanwhile.</p>",
        "<p>Starts soon.</p>\n<p>No action needed.</p>",
        "<p>Ran late.</p>\n<p>All disks swapped.</p>",
    ] {
        assert!(html.contains(written), "{written:?} keeps its line breaks");
    }
}

#[test]
fn written_markdown_renders_and_previews_show_its_words() {
    let mut p = sample_page();
    let now = p.generated_at;
    let window = |id: u128, description: &str, starts_at, ends_at| PublicMaintenance {
        updates: Vec::new(),
        id: Uuid::from_u128(id),
        title: format!("Window {id}"),
        description: Some(description.into()),
        starts_at,
        ends_at,
        affected_component_names: vec!["Gateway".into()],
    };
    p.active_maintenance = vec![window(
        1,
        "Writes **pause**, see [the plan](https://example.com/plan).",
        now - ChronoDuration::minutes(5),
        now + ChronoDuration::hours(1),
    )];
    p.recent_maintenance = vec![window(
        2,
        "- one disk\n- then <the other>",
        now - ChronoDuration::hours(6),
        now - ChronoDuration::hours(5),
    )];
    let mut open = fake_incident(now - ChronoDuration::minutes(14), 1, "Latency spike");
    open.ended_at = None;
    open.updates.push(PublicIncidentUpdate {
        posted_at: now - ChronoDuration::minutes(1),
        phase: IncidentStatusPhase::Identified,
        message: "**Investigating** the `api` pool.".into(),
        generated: false,
    });
    p.active_incidents = vec![open];
    let view = build_view(&p, &[], &Default::default(), all_tab(), Tr::default());
    let html = StatusRegion {
        tr: Tr::default(),
        view,
    }
    .render()
    .unwrap();
    assert!(
        html.contains(
            "<p>Writes <strong>pause</strong>, see \
             <a href=\"https://example.com/plan\" rel=\"noopener nofollow\">the plan</a>.</p>"
        ),
        "the description renders its Markdown"
    );
    assert!(
        html.contains("“Investigating the api pool.”"),
        "the incident quote is a preview, without the markup"
    );
    assert!(
        has_class(
            &html,
            r#" id="past-00000000-0000-0000-0000-000000000002""#,
            "group/fold"
        ),
        "a formatted description opens to show it"
    );
    assert!(
        html.contains(">• one disk\n• then &#60;the other&#62;<"),
        "the preview keeps the list's lines"
    );
    assert!(
        html.contains("<li>then &lt;the other&gt;</li>"),
        "the open row shows the list, its HTML as typed"
    );
}

#[test]
fn the_status_page_loads_the_script_that_keeps_rows_open() {
    let view = build_view(
        &sample_page(),
        &[],
        &Default::default(),
        all_tab(),
        Tr::default(),
    );
    let html = StatusFullPage {
        reader: Reader::default(),
        tr: Tr::default(),
        view,
        branding: BrandingView::sample(PublicOrgBranding::default()),
        og: OgMeta::default(),
    }
    .render()
    .unwrap();
    assert!(html.contains(&crate::templates::assets::url("js/public/keep_open.js")));
}

#[test]
fn a_day_touched_for_no_measurable_time_still_names_its_state() {
    let mut p = sample_page();
    let comp_id = p.groups[0].components[0].id;
    let last = p.groups[0].components[0].history.len() - 1;
    p.groups[0].components[0].history[last] = DayState::PartialOutage;
    let view = build_view(&p, &[], &Default::default(), all_tab(), Tr::default());
    let cell = &view.groups[0].components[0].history[last];
    assert_eq!(
        cell.class, "day-cell--deg",
        "off green, at the lightest tint"
    );
    assert!(
        cell.aria_label.ends_with("— Partial outage"),
        "{}",
        cell.aria_label
    );
    let blob: serde_json::Value = serde_json::from_str(&view.day_strip_json).unwrap();
    assert_eq!(
        blob[comp_id.to_string()]["days"][last]["spans"],
        serde_json::json!([
            { "state": "Partial outage", "state_class": "day-pop-status--part", "duration": "" },
        ])
    );
}

fn served(paths: PagePaths) -> ServedPage {
    ServedPage {
        page: PageRef {
            page: crate::domain::StatusPageId(Uuid::nil()),
            org: crate::domain::OrgId(Uuid::nil()),
        },
        paths,
    }
}

fn location(resp: Option<axum::response::Response>) -> Option<String> {
    resp.map(|r| {
        assert_eq!(r.status(), axum::http::StatusCode::TEMPORARY_REDIRECT);
        r.headers()[axum::http::header::LOCATION]
            .to_str()
            .unwrap()
            .to_owned()
    })
}

#[test]
fn the_primary_page_s_old_addresses_lead_to_its_own_path() {
    let primary = served(PagePaths::scoped("acme"));
    let none = PageInPath::default();
    for (old, new) in [
        ("/status", "/status/acme"),
        (
            "/status?fragment=1&show=incidents",
            "/status/acme?fragment=1&show=incidents",
        ),
        (
            "/status/incidents?cursor=c",
            "/status/acme/incidents?cursor=c",
        ),
        ("/status/incidents/7", "/status/acme/incidents/7"),
        (
            "/status/branding/logo?v=h",
            "/status/acme/branding/logo?v=h",
        ),
    ] {
        let uri: axum::http::Uri = old.parse().unwrap();
        assert_eq!(
            location(own_path(&primary, &none, &uri)).as_deref(),
            Some(new)
        );
    }
}

#[test]
fn a_page_at_its_own_address_or_on_its_own_host_stays_put() {
    let uri: axum::http::Uri = "/status/acme/incidents".parse().unwrap();
    let named = PageInPath(Some("acme".into()));
    assert!(own_path(&served(PagePaths::scoped("acme")), &named, &uri).is_none());
    let uri: axum::http::Uri = "/status/incidents".parse().unwrap();
    let none = PageInPath::default();
    assert!(own_path(&served(PagePaths::host()), &none, &uri).is_none());
    assert!(own_path(&served(PagePaths::primary()), &none, &uri).is_none());
}

fn carded_page() -> (PublicStatusPage, Uuid, Uuid) {
    let (section, member) = (Uuid::from_u128(7), Uuid::from_u128(8));
    let mut page = sample_page();
    let group = &mut page.groups[0];
    group.name = Some("DNS".into());
    group.status = Some(OverallState::MinorDisruption);
    group.member_display = crate::domain::MemberDisplay::Collapsed;
    group.components[0].id = member;
    group.components[0].name = "ns1".into();
    group.components[0].detail_url = Some("/m/abc".into());
    let mut history = vec![DayState::Operational; HISTORY_LEN];
    history[HISTORY_LEN - 1] = DayState::Degraded;
    let mut downtime = vec![Downtime::default(); HISTORY_LEN];
    downtime[HISTORY_LEN - 1].degraded_secs = 600;
    group.summary = Some(crate::domain::PublicGroupSummary {
        id: section,
        members: vec![member],
        current_status: PublicComponentStatus::Degraded,
        history,
        downtime,
        checked: vec![true; HISTORY_LEN],
        uptime_pct: Some(100.0),
    });
    (page, section, member)
}

fn render_region(page: &PublicStatusPage, silenced: &std::collections::HashSet<Uuid>) -> String {
    let view = build_view(page, &[], silenced, all_tab(), Tr::default());
    StatusRegion {
        tr: Tr::default(),
        view,
    }
    .render()
    .unwrap()
}

#[test]
fn a_collapsed_section_is_one_card_with_its_members_folded_inside() {
    let (page, section, member) = carded_page();
    let html = render_region(&page, &Default::default());

    assert!(
        !html.contains("<h2 id=\"group-1-heading\""),
        "the card is the heading"
    );
    assert!(html.contains(r#"<section aria-label="DNS" class="space-y-3">"#));
    assert!(html.contains(r#"<span class="shrink-0 text-xs text-quiet">1 component</span>"#));
    let fold = format!(
        r#"<details class="past-earlier card-members" id="members-{section}" data-keep-open>"#
    );
    let (card, members) = html.split_once(&fold).expect("the members fold");
    assert!(card.contains(&format!(r#"data-comp="{section}""#)));
    assert!(card.contains("Degraded"));
    assert!(!card.contains("/m/abc"), "a card has no detail link");
    assert!(members.contains("show components"));
    assert!(members.contains(&format!(r#"data-comp="{member}""#)));
    assert!(members.contains("/m/abc"));

    let view = build_view(&page, &[], &Default::default(), all_tab(), Tr::default());
    let blob: serde_json::Value = serde_json::from_str(&view.day_strip_json).unwrap();
    let day = &blob[section.to_string()]["days"][HISTORY_LEN - 1];
    assert_eq!(blob[section.to_string()]["name"], "DNS");
    assert_eq!(day["spans"][0]["duration"], "10m", "{day}");
    assert!(blob[member.to_string()].is_object());
}

#[test]
fn a_card_links_each_day_to_its_members_incidents_once() {
    let (mut page, section, member) = carded_page();
    let other = Uuid::from_u128(9);
    page.groups[0].summary.as_mut().unwrap().members.push(other);
    let incident = Uuid::from_u128(40);
    let marker = |component_id| HistoryMarker {
        kind: MarkerKind::Incident,
        id: incident,
        component_id,
        title: "Resolver errors".into(),
        started_at: page.generated_at - ChronoDuration::minutes(30),
        ended_at: None,
    };
    let view = build_view(
        &page,
        &[marker(member), marker(other)],
        &Default::default(),
        all_tab(),
        Tr::default(),
    );
    let blob: serde_json::Value = serde_json::from_str(&view.day_strip_json).unwrap();
    let related = blob[section.to_string()]["days"][HISTORY_LEN - 1]["related"]
        .as_array()
        .unwrap();
    assert_eq!(related.len(), 1, "{related:?}");
    assert_eq!(related[0]["title"], "Resolver errors");
}

#[test]
fn a_card_reads_no_data_only_when_every_member_is_silent() {
    let (mut page, _, member) = carded_page();
    let other = Uuid::from_u128(9);
    page.groups[0].summary.as_mut().unwrap().members.push(other);
    let text = DayText::new(Tr::default(), page.generated_at, HISTORY_LEN);

    let one = std::collections::HashSet::from([member]);
    let card = build_group(&page.groups[0], &one, &text).card.unwrap();
    assert_eq!(card.status_label, "Degraded");
    assert_eq!(card.note.as_deref(), Some("2 components"));

    let both = std::collections::HashSet::from([member, other]);
    let card = build_group(&page.groups[0], &both, &text).card.unwrap();
    assert_eq!(card.status_label, "No data");
}

#[test]
fn a_card_without_member_rows_stands_alone() {
    let (mut page, section, _) = carded_page();
    page.groups[0].components.clear();
    let html = render_region(&page, &Default::default());
    assert!(html.contains(&format!(r#"data-comp="{section}""#)));
    assert!(!html.contains("card-members"));
    assert!(!html.contains("No public components have been configured yet."));
}
