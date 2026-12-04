+++
title = "A rule for when a monitor group is down, and one status card per group"
date = "2026-12-05"
summary = "A monitor group can be down only when all, or at least N, of its members fail. A status page can show the group as one card."
+++

**A group is down when its rule says so.** Until now a monitor group was down as soon as one member failed. A group now has a rule: any member fails, at least N fail, or every member fails. Put four nameservers in a group under "every member fails", and one of them failing makes the group degraded, while all four failing make it down. Set the rule under **state** in the group's settings. The default is "any member fails", so no existing group changes.

**The alert follows the rule.** While the group alerts as one, the group incident opens when the rule is met and closes when it stops being met, and the recovery names the members still down. A member that fails below the rule opens its own incident, marked **below rule** in the monitors and incidents lists, and alerts nobody. By default the group's channels get one notice for it, once the other members have been checked again, and one when it is back, with nothing to acknowledge, no reminders and no escalation. PagerDuty and SMS channels never get that notice, and you can turn it off for the group. A change of the rule applies at once, and the settings page says before you save when saving would open or close a group incident.

**A paused or held member is not counted.** A member that is paused, held by the plan or inside a maintenance window that holds alerts is left out of its group's count while that lasts: in the monitors list, on status pages and for alerts. This changes groups that alert as one today. Pausing the only failing member used to keep the group incident open and quiet until the member was resumed and had recovered. Now the incident closes with a notice that names the member as still down, and the group alerts again once the member's checks show it still failing after it is resumed. A member fixed while it was paused alerts nobody. On a status page a paused member cannot put its section in outage, under any rule: while it is still failing the section reads Degraded, unless the other members meet the rule.

**One card per group on a status page.** A section that shows a group has a new **Members** setting in the page editor. **Shown** lists every member as a row, as before. **Collapsed** shows one card with the group's state, its own day strip and uptime, which a reader can open to see the rows. **Hidden** shows the card alone: the members are never named on that page, and their incidents and maintenance appear under the section's heading. The card's history is worked out from the members' history by the group's rule, so it covers the days before you turned it on.

**The page follows the rule too.** A section's state and the page banner go by the group's rule, for a group that does not alert as one as well. Below the rule a member in outage makes the section Degraded, not an outage. Email subscribers of the page hear about a section with a rule as one component: one mail when it goes into outage by its rule and one when it is back.

**If you use the API.** Nothing changes for a group left on the default rule and a section left on shown, apart from paused members above and one exception in the list below.

- Groups (`/api/v1/groups`) take `down_rule` (`count` or `all`), `down_count` and `below_rule_notice`, and return `failing_count`. An incident carries `group_waiting_since` once it has failed below its group's rule.
- Sections (`/api/v1/status-pages/{id}/sections`) take and return `member_display` (`shown`, `collapsed` or `hidden`). **Changed:** a section `PATCH` that leaves `heading` out now keeps the heading. Before, it cleared it. Send `"heading": null` to go back to the group's name.
- Public JSON (`/api/public/v1/status`): a section with collapsed or hidden members carries `member_display` and a `summary` with the card's `current_status`, `history` and `uptime_pct`. A hidden section's `components` list is empty, and its members' incidents and maintenance carry the heading as the component name. A section's `status` and `overall.state` keep their values and change only for a group with a rule other than the default, or while a member is paused as described above.
- Notification webhooks: the notice below the rule arrives with `reason: "below_rule"`. Treat a reason you do not know as informational.
- MCP: `update_monitor_group` takes the rule, `list_monitor_groups` shows it with the failing count, and `add_status_page_components` and `update_status_page_component` take `member_display`.
- Terraform: the provider gains these attributes in its next release. An earlier provider leaves a rule set in the app as it is.

Docs: [monitor groups](/docs/groups#when-a-group-is-down) and [showing a group on a status page](/docs/groups#on-a-status-page).
