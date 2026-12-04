DROP TRIGGER trg_status_page_sections_resolve_outage ON status_page_sections;
DROP FUNCTION status_page_sections_resolve_outage();

-- The old schema has no outage of a section as a whole.
DELETE FROM status_page_outages WHERE section_heading IS NOT NULL;
DROP TRIGGER trg_sp_outages_section_org_match ON status_page_outages;
ALTER TABLE status_page_outages
    DROP CONSTRAINT sp_outage_section_named,
    DROP COLUMN section_heading,
    DROP COLUMN section_id;

ALTER TABLE status_page_sections DROP COLUMN member_display;

DELETE FROM incident_notifications WHERE reason = 'below_rule';
ALTER TABLE incident_notifications
    DROP CONSTRAINT incident_notifications_reason_check,
    ADD CONSTRAINT incident_notifications_reason_check
        CHECK (reason IN ('opened','escalated','resolved','reopened','no_data','data_resumed',
                          'reminder','monitor_deleted','member_down','group_deleted'));

DELETE FROM incident_events WHERE kind = 'group_waiting';
ALTER TABLE incident_events DROP CONSTRAINT incident_events_kind_check;
ALTER TABLE incident_events ADD CONSTRAINT incident_events_kind_check
    CHECK (kind IN (
      'triggered','acknowledged','assigned','unassigned',
      'escalated','notified','note','severity_changed','downtime_changed',
      'state_changed','resolved','reopened','published','unpublished',
      'postmortem_published','postmortem_unpublished','monitor_deleted',
      'member_down','member_up','group_deleted','detached'
    ));

ALTER TABLE incidents
    DROP CONSTRAINT incident_waiting_is_monitor,
    DROP COLUMN unconfirmed_since,
    DROP COLUMN below_rule_owed_at,
    DROP COLUMN group_waiting_since;

ALTER TABLE monitor_groups
    DROP COLUMN default_rule_since,
    DROP COLUMN below_rule_notice,
    DROP COLUMN down_count,
    DROP COLUMN down_rule;
