SET LOCAL lock_timeout = '5s';

-- When a group is down: `count` members failing (1 is "any member") or `all`
-- of them. down_count is kept under `all`, so switching back restores it.
ALTER TABLE monitor_groups
    ADD COLUMN down_rule          TEXT    NOT NULL DEFAULT 'count' CHECK (down_rule IN ('count', 'all')),
    ADD COLUMN down_count         INTEGER NOT NULL DEFAULT 1 CHECK (down_count BETWEEN 1 AND 1000),
    ADD COLUMN below_rule_notice  BOOLEAN NOT NULL DEFAULT true,
    -- When a save last took the rule from another one back to the default.
    ADD COLUMN default_rule_since TIMESTAMPTZ;

-- A member that failed while its group's rule did not hold waits: open, marked
-- and attached to nothing. The mark stays on the row after it closes. Nothing
-- ties the mark to group_incident_id: a build from before this one attaches a
-- marked row as it would any other, and a constraint would refuse it forever.
ALTER TABLE incidents
    ADD COLUMN group_waiting_since TIMESTAMPTZ,
    -- The notice a member waiting for the first time owes its group's channels.
    ADD COLUMN below_rule_owed_at  TIMESTAMPTZ,
    -- When its monitor came back from a pause or a plan hold with it still
    -- open. No check has shown the failure since, so no group counts it.
    ADD COLUMN unconfirmed_since   TIMESTAMPTZ,
    ADD CONSTRAINT incident_waiting_is_monitor CHECK (
        (group_waiting_since IS NULL AND below_rule_owed_at IS NULL) OR origin = 'monitor');
CREATE INDEX idx_incidents_group_waiting ON incidents (org_id, routed_group_id)
    WHERE group_waiting_since IS NOT NULL AND group_incident_id IS NULL AND ended_at IS NULL;
CREATE INDEX idx_incidents_below_rule_owed ON incidents (below_rule_owed_at)
    WHERE below_rule_owed_at IS NOT NULL AND ended_at IS NULL;

-- Constraint keeps its generated name; the drift test looks it up by name.
ALTER TABLE incident_events DROP CONSTRAINT incident_events_kind_check;
ALTER TABLE incident_events ADD CONSTRAINT incident_events_kind_check
    CHECK (kind IN (
      'triggered','acknowledged','assigned','unassigned',
      'escalated','notified','note','severity_changed','downtime_changed',
      'state_changed','resolved','reopened','published','unpublished',
      'postmortem_published','postmortem_unpublished','monitor_deleted',
      'member_down','member_up','group_deleted','detached','group_waiting'
    ));

ALTER TABLE incident_notifications
    DROP CONSTRAINT incident_notifications_reason_check,
    ADD CONSTRAINT incident_notifications_reason_check
        CHECK (reason IN ('opened','escalated','resolved','reopened','no_data','data_resumed',
                          'reminder','monitor_deleted','member_down','group_deleted','below_rule'));

ALTER TABLE status_page_sections
    ADD COLUMN member_display TEXT NOT NULL DEFAULT 'shown'
        CHECK (member_display IN ('shown', 'collapsed', 'hidden'));

-- An outage of a section as a whole has no member rows and outlives its
-- section. section_heading is set on every such row, so it still marks one
-- after section_id is gone.
ALTER TABLE status_page_outages
    ADD COLUMN section_id      UUID REFERENCES status_page_sections(id) ON DELETE SET NULL,
    ADD COLUMN section_heading TEXT,
    ADD CONSTRAINT sp_outage_section_named CHECK (section_id IS NULL OR section_heading IS NOT NULL);
CREATE UNIQUE INDEX idx_sp_outages_section_open ON status_page_outages (status_page_id, section_id)
    WHERE section_id IS NOT NULL AND resolved_at IS NULL;
CREATE INDEX idx_sp_outages_section ON status_page_outages (section_id) WHERE section_id IS NOT NULL;
CREATE TRIGGER trg_sp_outages_section_org_match
    BEFORE INSERT OR UPDATE OF section_id, org_id ON status_page_outages
    FOR EACH ROW WHEN (NEW.section_id IS NOT NULL)
    EXECUTE FUNCTION assert_org_matches_parent('status_page_sections', 'section_id');

-- A start mail still queued is skipped once its outage is resolved, so the
-- outage of a section being deleted is resolved before the row lets go of it.
CREATE FUNCTION status_page_sections_resolve_outage() RETURNS TRIGGER AS $$
BEGIN
    UPDATE status_page_outages
       SET recovered_at = COALESCE(recovered_at, now()), resolved_at = now()
     WHERE section_id = OLD.id AND org_id = OLD.org_id AND resolved_at IS NULL;
    RETURN OLD;
END;
$$ LANGUAGE plpgsql
SET search_path = pg_catalog, public;
CREATE TRIGGER trg_status_page_sections_resolve_outage
    BEFORE DELETE ON status_page_sections
    FOR EACH ROW EXECUTE FUNCTION status_page_sections_resolve_outage();
