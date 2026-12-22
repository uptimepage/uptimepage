+++
title = "Incident reports with medians, downtime and a trend"
date = "2026-12-22"
summary = "Incident reports now show median response times, total downtime and a trend, and open the incidents behind their counts."
+++

**Medians.** Time to acknowledge and time to resolve on the incident reports page are now medians. One outage that ran all night used to move the average by hours. The longest time is shown beside each median and opens the incident that took it.

**Downtime.** The report adds up downtime across your monitors and ranks the ten that were down the longest, weighing a partial outage the way uptime does. An outage that began before the window counts for the part inside it.

**Trend.** Incidents opened are charted per day, or per week over 90 days. Incidents and downtime are also compared with the window of the same length before, once your organization is old enough to have one.

**From a count to its incidents.** The total and the counts by cause, severity, state and monitor open the incident list filtered to match. The filters show above the list, and you can remove them one at a time. A window with no incidents names the last one instead, or one that is still open.

**API and MCP.** `GET /api/v1/incidents/metrics` and the `get_incident_metrics` tool gain the same figures as new fields. `mtta_secs`, `mttr_secs` and `top_monitors` mean what they did before.

Docs: [metrics and reporting](/docs/incidents#metrics-and-reporting).
