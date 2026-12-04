# Monitor groups

A group gathers monitors that belong together, such as every DNS record of one domain or every endpoint of one service. By default a group is a label: the monitors list files its members under one header showing the worst member's state, and each monitor still opens its own incident and pages on its own. Turn on **alert as one** and the group pages as a single thing. The first member failure opens one group incident, later failures join it, and the members' own channels stay quiet. A group also has a rule for when it is down: any member failing, at least a number of them, or all of them.

## Making a group

A monitor joins a group from the **Group** field on its form, or several at once with **Move to group…** in the monitors list's selection bar. Typing a name that does not exist yet creates the group; names are trimmed, at most 50 characters, and unique in the org. A monitor sits in at most one group. A group whose last monitor left stays listed with "0 monitors" until you delete it.

Open a group's settings from the ⋯ menu on its header in the monitors list. There you rename it, choose how it alerts, pick its channels, reminder, escalation policy (Team plan) and tags, and delete it. The page shows each member with its own channels and policy, marked muted while the group alerts as one.

An account holds as many groups as its plan allows monitors, counted across its organizations. Creating one past that is `422 QUOTA_EXCEEDED` with `quota: max_groups`.

## Label only or alert as one

| | Label only | Alert as one |
|---|---|---|
| Incident | one per failing monitor | one group incident, with each member's own incident attached to it |
| Who is paged | each monitor's channels and escalation policy | the group's channels and escalation policy |
| Reminders | each monitor's interval | the group's interval |
| Tags shown and matched by channel rules | the monitor's own | the group's |

Switching changes only failures that start afterwards. An incident open at the moment of the switch ends the way it started, and the switch itself never opens, closes or sends anything. The console asks before it saves a switch for that reason.

While the group alerts as one, a member's form shows its channels, escalation policy and tags greyed, with a note pointing to the group. They are kept, and come back when the monitor leaves the group or the group stops alerting as one. A channel with a tag rule follows the group's tags, so the group's channel picker marks a channel those tags already reach "by tag".

## When a group is down

A group has a rule for when it is down. Set it under **state** in the group's settings.

| Rule | The group is down when |
|---|---|
| any member fails | one member has an incident open. The default, and how every group worked before there was a rule. |
| at least N fail | N members have one open at the same time |
| every member fails | all of them do |

Use "every member" for a redundant set, such as four nameservers where three failing is not yet an outage, and "at least N" for a pool that needs a quorum. Below the rule a failing member makes the group degraded, not down.

**Who is counted.** A member fails when its own incident opens, so each still confirms its failure first, with its own failing checks, regions and recovery period. A member that is paused, held by the plan or inside a maintenance window that holds alerts is not counted at all, failing or not, so it cannot keep "every member" from being met and cannot take the group down either. After a pause or a plan hold, a member that was failing counts again once its checks show it still failing. A member whose monitoring stopped holds nothing up, but a failure it already had still counts: losing sight of a monitor does not end its outage. A number larger than the group is capped at the members that count, so no rule can leave a group unable to go down.

**What the rule decides.** The group's state in the monitors list and on every status page that shows the group, for a label group too. While the group alerts as one it also decides the alert: the group incident is the stretch during which the rule is met. It opens when the rule starts to be met and closes when it stops, even with members still down, and the recovery names them ("Still down: NS1, NS2 and NS3"). If the rule is met again, a new group incident opens and pages again, as a monitor that recovers and fails again does. With the default rule this is what it always was: the incident opens with the first member and closes with the last.

**Below the rule.** A member that fails while the rule is not met opens its own incident and alerts nobody. It is marked **below rule** in the monitors list and the incidents list, and its page says how the group stands. Acknowledge, resolve and reopen work on it as on any incident. When the rule is met, every member waiting below it joins the new group incident and the first page names them all. Incident metrics skip a member incident that waited below the rule, as they skip one attached to a group incident.

**A notice below the rule.** On by default. The group's channels get one message when a member starts failing below the rule ("NS2 is down. example.com DNS holds: 1 of 4 failing, alerts at 4.") and one when it is back. The message waits until the members still up have been checked once more, up to about five minutes: members that fail together get the group's alert and no notice before it, and none goes out for a member back up by then, nor while one is paused or held. It is a notice, not an alert: nothing to acknowledge, no reminders, no escalation. Chat, email and webhook channels get it as a normal message, and ntfy, Pushover and Gotify as a low-urgency one. PagerDuty and SMS never get it, because they page a person. A group whose only channels are of that kind gets no notice, and its settings say so. A webhook channel sees `reason: "below_rule"`. Choose **stay quiet** under **A member fails below the rule** and nothing is sent below the rule; the member's incident is open in the app either way.

**A change applies at once.** The group is judged again whenever the count can change: a member fails, recovers, is paused or resumed, joins or leaves, a maintenance window starts or ends, or the rule is edited. Changes that no incident records are picked up within 15 seconds. So saving a rule that the members failing now already meet opens the group incident and alerts, and saving one they no longer meet closes it with a recovery. The settings page says which before you save. This differs from the alert as one switch above, which only changes failures that start afterwards.

## How a group incident runs

While the group alerts as one, the group incident opens when its [rule](#when-a-group-is-down) is met, which with the default rule is the first member failure, and pages the group's channels, or its escalation policy where one applies. The message names every member down when it goes out: "example.com DNS is down: NS, A and 12 more".

**Another member down.** With **alert again** on, the default, members that fail later are announced in at most one message a minute, naming every member that failed since the last one: "MX and 85 more are down too". A provider-wide outage across a hundred members sends one or two messages, not a hundred. With it off, a later failure only adds a line to the incident's timeline. Either way an acknowledgement stays and the escalation ladder does not restart.

**Reminders and escalation** run on the group's settings while the group incident stays unacknowledged, and name every member still down.

**Recovery.** The group incident closes when its rule is no longer met, which with the default rule is when the last member incident it holds closes, and the recovery goes to the channels the incident reached. Members still down are named in it and go back to waiting below the rule.

Each member still opens its own incident, so its uptime, its incident history and the status pages that show it work as before. Attached to the group incident, it pages nobody, reminds nobody and sends no recovery of its own. The incidents list shows the group incident with its members nested under it, and a member incident links to the group incident it is part of.

### Members that change during an outage

- **Paused or held.** A member that is paused, held by the plan or inside a maintenance window that holds alerts is not counted while that lasts, whether it failed before or after. If the members still counted no longer meet the rule, the group incident closes with a notice that names it as still down. After a pause or a plan hold it counts again once its checks show it still failing: its failure joins the group incident, or opens one and alerts. If it was fixed meanwhile, nobody is alerted. After a maintenance window it counts again when the window ends, since it was checked throughout. A window that only announces work changes nothing.
- **Monitoring stopped.** A member that stops reporting while it is failing stays in the group incident. No data is not a recovery.
- **Moved out of the group.** Its current failure stays in the group incident until it recovers. Its next failure alerts on its own.
- **Deleted.** It leaves the incident with a timeline line. If that takes the group below its rule, the group incident closes with a monitor-deleted note, not a recovery.

## Acting on a group incident

Acknowledge and resolve the group incident, not its members. Resolving it resolves its open member incidents too; a member still failing opens a fresh incident on its next check, as a resolved monitor incident does. On a member incident, acknowledge, resolve and reopen are refused with the group incident's id (`409 USE_GROUP_INCIDENT`). A group incident cannot be reopened (`409 GROUP_INCIDENT_NO_REOPEN`): it follows its members, so nothing would close it again, and the next member failure opens a new one. The buttons on an alert give the same answers.

A group incident stays internal and cannot be published (`409 GROUP_INCIDENT_INTERNAL`). Status pages show the members, so publish a member's incident and post updates to it, as for any monitor.

Incident metrics count the group incident once: MTTA, MTTR and incident counts take the group incident and skip the member incidents attached to it.

## Monitoring stopped notices

When the probes covering a member go silent, the "monitoring stopped" notice goes to the group's channels while the group alerts as one. Members that go silent together share one notice: "Monitoring stopped for NS, A and 12 more". A member that goes silent while that notice stands joins it quietly, and "monitoring resumed" goes out once, when every one of them is back, naming them all.

## Deleting a group

Deleting a group keeps its monitors; they become ungrouped. An open group incident closes with a note, not a recovery, and each member still down alerts on its own channels from then on, so the outage is not lost: "Group deleted while NS and A are still down; they now alert on their own." The closed incident keeps the group's name, shown as "name (deleted)". The group also leaves every status page that shows it as a section, taking its members' rows with it.

## On a status page

A group can be shown on a status page as a live section: a heading with the group's state, and each member as its own row with its own public name, order and detail link. The section mirrors the group, so a monitor that joins the group appears on the page and one that leaves it is taken off. This works for label groups too.

Add one in the page editor under **monitor groups**, with **+ add group**. The heading defaults to the group's name; set your own if the group's name is operator-facing. A member already on the page by hand moves into the section with its settings. Members past the plan's public component limit stay off the page, and the editor says how many. They stay off when room frees up later: remove the group from the page and add it again.

A section member cannot be taken off the page on its own (`409 SECTION_MEMBER`): take the monitor out of the group, or remove the section. Joining or leaving a group that a page shows changes that page, so the monitor form warns first: picking such a group says the monitor will appear there and under what name, and leaving one says it comes off those pages with its page name and detail link.

### State on the page

The section's state is the group's [rule](#when-a-group-is-down) applied to its members' public states, and the page banner reads the section as one component. Below the rule, a member in outage makes the section Degraded and the banner a minor disruption, not an outage. Once the rule is met the section reads major outage when enough members are in major outage, otherwise partial outage. Members in maintenance or with no data count neither way. A paused member is left out of the rule as it is for alerts, and so is one back from a pause until its checks show it still failing: it cannot put the section in outage, and while its incident stays listed the section reads Degraded. For a section on the default rule that is the only change: such a member no longer counts toward its outage. An incident you declared by hand on a member still counts at its own impact for the section and the banner.

### Members: shown, collapsed or hidden

Each section has a **Members** setting in the page editor, per page, so one group can be a card on a customer page and rows on an internal one.

| Setting | What the page shows |
|---|---|
| shown | the heading and every member as its own row. The default. |
| collapsed | one card with the heading, the group's state, its own day strip and uptime. A reader can open it to see the member rows. |
| hidden | the card alone. The members are not on the page in any form. |

The card's day strip and uptime are worked out from the members' incident history with the group's rule applied at every moment, so under "every member" a day when one nameserver was down is a short yellow mark, not an outage. Nothing is stored for it: it uses today's rule and today's members, so changing either redraws the card's past.

With **hidden**, the section is the component and a member is never named on that page. A published incident or a maintenance window on a member names the heading, the member's detail link and history stop answering on that page, and notices to the page's subscribers carry the heading. An automatic incident on a hidden member is listed with the state the rule gave the section while it was open, never below degraded, so the list cannot say major outage under a card that says degraded. The publish dialog on an incident names the published pages where its monitor shows under a group heading.

Collapsed and hidden members still count toward the plan's public component limit, one each.

### What subscribers are told

On a section whose group has a rule other than the default, email subscribers hear about the section and not about its members: one mail when the section goes into outage by its rule, one when it is back, and nothing below the rule. See [Subscriptions](public-status.md#subscriptions).

## API, MCP and Terraform

- REST: `/api/v1/groups` lists, creates, changes and deletes groups, with the rule as `down_rule`, `down_count` and `below_rule_notice`, and `/api/v1/groups/{id}/escalation-policy` sets a group's policy on the Team plan. A monitor joins by `group_id` or by `group_name`. Sections are `/api/v1/status-pages/{id}/sections`, with `member_display`. See [REST API](api.md#monitor-groups).
- MCP: `list_monitor_groups` reads groups with their rule and how many members are failing, and `update_monitor_group` changes one. `add_status_page_components` and `update_status_page_component` take a section's `member_display`. See [MCP server](mcp.md#write-tools).
- Terraform: provider 0.19.0 adds the `uptimepage_monitor_group` and `uptimepage_status_page_section` resources and the `uptimepage_monitor_group` data source, and a monitor joins by `group_id` or `group_name`. Provider 0.23.0 adds the rule and a section's `member_display`. See [Terraform](terraform.md#monitor-groups).
