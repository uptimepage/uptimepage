+++
title = "Status page banner now follows active incidents"
date = "2026-12-03"
summary = "The banner no longer reads All Systems Operational above an active incident. A new Service Recovering state covers the recovery period."
+++

A status page could show a green All Systems Operational banner right above an active incident. It happened in two cases: while an incident waited out its monitor's recovery period after the checks came back, and for a published incident you declared without counting it as downtime.

The banner is now never better than an incident the page still lists as active. Once nothing is down or degraded, an incident in its recovery period holds the banner at **Service Recovering** until it closes. A declared incident raises the banner to its own severity even when it colours no component. Component states, the history strip and uptime figures are unchanged, and an incident on a component that is itself under maintenance still leaves the banner at Maintenance in progress. A monitor group's section heading follows the same rule over its own members.

**If you read the public JSON API.** `overall.state`, and `status` on a monitor group's section, can now be `recovering`, with the label `Service Recovering`. The other values are unchanged. If your own page or script maps these states, add the new one, and treat any state you do not know as not operational. The overall badge reads `recovering` in the same case.

Docs: [public status page](/docs/public-status#what-the-public-page-renders).
