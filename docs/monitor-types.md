# Monitor types

Nine kinds of monitor: eight checks that each answer a different question, and a manual monitor for what no check can judge. Picking the right one matters more than tuning it afterwards: a monitor that watches the wrong layer either misses the outage or pages you for something that was never broken.

The exact payload for each is in [REST API](api.md#check-specs). This page is about which to reach for.

## Choosing

| You want to know | Use |
|---|---|
| Is my site or API answering correctly | HTTP |
| Is this port open at all | TCP |
| Is this host reachable on the network | Ping |
| Did my cron job or worker run | Heartbeat |
| Is my certificate about to expire | TLS certificate |
| Is my domain about to expire | Domain expiry |
| Does this hostname still resolve where it should | DNS |
| Can a real user still log in | Flow |
| Is a service up that only people can judge | Manual |

Most orgs run mostly HTTP monitors, one TLS and one domain-expiry per property, a heartbeat per scheduled job, and a flow for the login path that would cost them the most.

## A new monitor fails but the service works for you

Checks run from probes on the public internet. A service you reach from your office or VPN can still be closed to them, and the monitor then fails from every region from its first check. The error says which wall it hit:

| Error | What it means | What to try |
|---|---|---|
| `no echo reply from <ip>` | The host did not answer ping. Many firewalls drop ICMP, so the host can be up. | A TCP or HTTP monitor on a port the service listens on. |
| `resolves to a private or reserved address` | The name points at an address inside a private network, such as `10.0.0.0/8` or `192.168.0.0/16`. Probes do not connect to those. | Monitor an address that is reachable from the internet. On your own instance, [`security.allow_private_targets`](configuration.md) lifts the block. |
| `TLS handshake reset`, `server closed the TLS handshake early` | The server took the connection and dropped it before TLS finished. A firewall or allowlist that refuses outside clients does this. | Monitor a public endpoint of the service. Before allowlisting probes by address, read [regions](hosted/regions.md). |
| `domain not found (DNS)`, `no DNS address records` | Public DNS has no address for the name. It may resolve only inside your network. | Publish the name, or monitor one that is public. |
| `couldn't connect (timed out)` | The connection never completed. A firewall that silently drops outside traffic looks like this. | Check the port is open to the internet. |

The monitor form shows the matching hint under a failed test when every region you tested fails the same way. The monitor page shows it under the cause while every region still fails that way and the monitor has not passed since you created or last edited it, looking back up to 7 days. Once it has passed, the same error means the target changed, not that the check does not fit. One hint holds whatever the monitor's history: [refused from some regions](#refused-from-some-regions).

Two more hints cover a server that answers but not with what the check expects: `unexpected status 401` or `403` (the page needs a sign-in or blocks automated clients: check a public health endpoint, send credentials in a header, or expect that status) and `unexpected status 404` (check the URL).

When the probe recognises what answered, for example a block page from an edge network, the error names it and the same line reads `recommended` instead of `hint`. That advice rests on what the probe saw, so it shows on a monitor that has passed before as well.

A DNS monitor answers a different question: it passes when the name resolves to what you expect, whether or not the host behind it is up.

## HTTP

The default. Requests a URL and decides up or down from the response.

Beyond status codes you can require a substring in the body, send custom headers, pick the method, post a body, and control redirect following. Expected status can be an exact code, a range, or a set, so an endpoint that legitimately answers 204 or 301 does not need a workaround.

A check sends `User-Agent: Mozilla/5.0 (compatible; uptimepage/<version>; +<bot_url>)`, where `bot_url` is the page the instance's operator set (see [Probe identity](bot.md)), `Accept: */*`, and `Accept-Encoding: gzip, br`. Setting `User-Agent` or `Accept` in the monitor's headers replaces the default rather than adding a second copy, so a target that needs its own identity string gets exactly one. `Accept-Encoding` is fixed: it advertises the compression the checker can actually decode, and a response in any other codec could not be matched against your body assertion.

Two behaviours worth knowing, because they prevent false pages:

- A `429` or `503` is recorded as **degraded**, not down. The upstream is answering and asking you to back off, which is not an outage. If you genuinely expect those codes, list them in the expected status and they count as up.
- A monitor can also *display* degraded without any check returning it, when some probe regions are failing but not enough to meet its region policy. See [Multi-region probes](multi-region.md#incident-detection-across-regions).
- Checks against the same host and port are throttled per org, so a burst of monitors against one upstream cannot look like a probe. An over-cap tick is dropped rather than recorded, so it never counts as a failure and never alerts.
- A response body is read up to 1 MiB on the wire, and up to 8 MiB once decompressed. A page bigger than either still passes on the status you expect, and its recorded size is blank because the read stopped early. Only a body substring assertion needs the whole page, and when it cannot be evaluated the result says `body over the 1 MiB read cap` or `body over the 8 MiB decoded cap` rather than reporting a transport failure. Large homepages are one more reason to assert against a health endpoint.

Some CDNs, WAFs, and bot-management services answer an automated probe with a challenge or access-denied page even while browsers can load the site. The HTTP verdict still follows your configured status and body assertions; Uptimepage does not silently treat a block page as healthy. On a failed result it may attach a separate `diagnostic` with `kind`, `confidence`, an optional `provider`, bounded evidence categories, and stable remediation codes. Provider attribution is emitted only from a documented vendor signal or a matching header-and-body fingerprint. High-confidence signatures currently cover Akamai, AWS WAF, Cloudflare, Azure Front Door, and DataDome. For Cloudflare that is its challenge and the pages it writes itself to refuse a request: a firewall rule (`1020`), a ban on the client's address, network, country or browser (`1005` to `1012`), and a WAF custom rule's block page, in HTML or, for a monitor that asks for JSON, Cloudflare's problem document. Vercel attribution is medium-confidence because Vercel does not document those response fields as a stable detector contract: a challenge needs its mitigation header, edge identity, and a challenge token or Security Checkpoint page, while a hard deny carries no page at all and is recognised from its vendor mitigation header alone. Ambiguous appliance pages stay generic, and raw block-page content, challenge tokens, or reference IDs are not persisted as diagnostic evidence.

A CDN can also answer for an origin that has stopped responding, and the bare status code then says nothing about which side broke. Where the edge serves its **own** error page, a failed result carries `origin_unreachable`, or `origin_tunnel_down` where the page names a dead tunnel, pointing you at the origin instead of at us. This is detected only from the responding edge's own error page, never from the status code or its headers: `530` is not reserved to any vendor, everything above `511` is unassigned, and an origin can return these codes itself. A `502` your origin genuinely produced, relayed unchanged by a CDN, is therefore reported without a diagnostic rather than blamed on your edge. A `HEAD` monitor, or a body past the read cap, leaves nothing to read and so carries no diagnostic either. Coverage is currently Cloudflare, for `502`, `520`–`524`, and `530`; edge-to-origin TLS failures (`525`, `526`) are origin-side too but are not yet attributed, because their fix is a certificate change rather than a reachability one.

Incident cause uses the same region quorum as outage detection: a lone vendor page cannot label an incident opened by a majority of regions. When enough of the regions that confirmed the failure agree, and there is more than one, the alert states how many of them do. If every region receives the same policy block, adding regions is unlikely to fix it. Prefer a dedicated health endpoint authenticated with an org-secret header, or create a narrow WAF exception for that path and header. Hosted egress IPs are not guaranteed stable in every region; contact support before relying on an IP allowlist. User-Agent spoofing and rotating proxies are not reliable monitoring controls.

### Refused from some regions

A site, or a firewall or CDN in front of it, can refuse traffic by where it comes from: a country rule, a list of cloud address ranges, a reputation score. The monitor then gets `403`, `451` or a recognised block page from some regions and a normal answer from others. When those refusals fail the monitor under its [region policy](multi-region.md#incident-detection-across-regions), and every failing region is refused while at least one gets through, the monitor page says so under the cause and names the refused regions, and `get_monitor` over [MCP](mcp.md) carries the same in `last_hint`. A block says nothing about the site's health, so there are two ways out: let the check past the block with a WAF exception for a secret header the monitor sends, kept in an org [variable](variables.md), or remove the refused regions from the monitor. Until then the refused regions count toward an outage like any other failure.

Point it at a real health endpoint rather than the homepage where you can. A homepage can render fine while the database behind it is gone.

Credentials do not belong in this form. Reference an org secret from a header instead, see [Variables and secrets](variables.md).

## TCP

Opens a connection to a host and port and reports whether it was accepted. No protocol knowledge, no payload.

Right for databases, message brokers, SMTP, SSH, and anything else that speaks a protocol you cannot easily assert on. Wrong as a substitute for HTTP: a listening port proves the process is alive, not that it is serving correct responses.

A mail server is watched with TCP, or with a TLS certificate monitor on an implicit-TLS port such as 465. The mail ports (25, 465, 587 and 2525) are open only to these two kinds. An HTTP check, a flow, a webhook or a DNS resolver aimed at one is refused at save, and an HTTP check redirected to one fails with `mail port not allowed`, because a mail server reads HTTP request lines as commands.

## Ping

One ICMP echo, timed. Answers reachability and round-trip latency only.

Useful for routers, gateways, and hosts that expose nothing else. Silence for the whole timeout is down, since ICMP has no way to refuse. Plenty of networks and cloud providers drop ICMP entirely, so confirm the target answers a ping at all before relying on it.

Self-hosting note: the probe needs permission to open an ICMP socket. See [Multi-region probes](multi-region.md).

## Heartbeat

The direction is reversed. Instead of us probing you, your system calls a URL we give you, and we alert when the call stops arriving.

This is how you monitor things that have no endpoint to poll: nightly backups, cron jobs, queue workers, data pipelines. Creating one mints a ping URL; call it at the end of each successful run, typically by appending `curl -fsS $URL` to the job.

You set a **period** (how often you expect the ping) and a **grace** (how late it may be before it counts as failed). A job that runs hourly with a ten-minute grace flips to failing ten minutes after the missed run, and the alert follows once the monitor's confirmation count is met (default 2 consecutive failing evaluations). A new monitor waits for its first ping before it is evaluated at all: until one arrives it reports no state, opens no incident and alerts nobody, so the gap between creating the monitor and deploying the job costs you nothing. A monitor that has pinged before and is then re-enabled gets a full period plus grace from the moment you resume it.

Because a monitor waiting for its first ping is silent, one that is never wired up would stay silent forever. Three days after you create it, if no ping has arrived, its owner gets a single reminder by email. One message, never repeated, and it stops mattering the moment the job reports in.

Set the period to how often the job *actually* runs, not how often you would like it to. A period shorter than the real cadence means every run is late by the time the next one arrives, and the monitor flaps all night for a job that is fine.

You do not have to get this right first time. Once five gaps between successful pings are on record, its page compares what you declared against what the job really does and says so if the two disagree, in either direction. Gaps are measured inside a 14-day window, so an hourly job is judged within hours and a nightly one after about five days. A job too slow to fit five gaps into a fortnight is never judged at all. A period shorter than the real cadence pages you for nothing; a period much longer than it leaves a dead job unnoticed for far longer than it needs to be.

### Telling us more than "alive"

The bare URL only says the job got to the end. A path segment after it says what the ping means:

```bash
curl -fsS $URL/start          # before the work

./nightly-backup.sh > backup.log 2>&1
code=$?                       # captured here; in the pipeline below $? is curl's

curl -fsS $URL/$code          # 0 succeeds, anything else fails with that exit code
```

`$URL/fail` does the same as a nonzero exit when you have no status to pass. Either way the monitor goes down immediately rather than waiting out the period, which is the difference between finding out at 03:05 and finding out at 04:15.

Pairing `/start` with a finish also times the run. Setting **max run time** then catches the case a plain heartbeat cannot see: a job that started, hung, and will never ping again. Without it you wait out the whole period before anything is said, which for a daily job is a day.

The first 4 KB of a POST body is kept as that run's output, so piping the end of the log in with `tail -c 4000 backup.log | curl -fsS --data-binary @- "$URL/$code"` puts the lines around the failure next to it. The monitor page then shows the exit code and that output on the last failure, which is usually the difference between reading the cause and going to find the machine that ran it. Whatever the job prints is what we store, so do not print secrets to it.

Pick grace with your deployment in mind. A ping sent while the control plane is unreachable is lost, so on a single-node self-host keep grace comfortably above your restart window.

Heartbeats never run on regional probes, and test and check-now do not apply to them: there is nothing on our side to probe.

### Rotating the ping URL

The URL is a bearer credential. Anyone holding it can mark the job healthy, which also means anyone holding it can keep a real outage invisible. It spreads by design, pasted into crontabs, CI config and runbooks, so when it leaks, or when someone who knew it leaves, rotate it from the monitor page or with `POST /api/v1/targets/{id}/heartbeat/rotate`. The monitor keeps its incidents, history, share links and status-page placement, and rotation does not restart the silence clock.

By default the old URL keeps working for 24 hours, because a URL that dies instantly does not alert: the job just goes quiet and pages you a full period plus grace later, long after you have moved on. Roll the new URL out, watch the monitor page say when the old one was last used, and end the overlap early once it goes quiet. If the URL actually leaked, do not wait the window out. Rotate, then end the overlap straight away from the same card, or pass `revoke_previous_immediately` to the API to skip it entirely. Either way a job still carrying the old URL reads as down until you update it.

## Manual

No check at all. Its state is whatever someone last set: up, degraded or down.

Some services fail in ways only the people running them can judge. A SIP trunk, a carrier interconnect or a partner's back office has nothing to probe, yet it belongs on the status page next to everything else. A manual monitor puts it there. It starts up, and you set its state from the monitor page, with `PUT /api/v1/targets/{id}/state`, or through the MCP `set_monitor_state` tool:

```bash
curl -X PUT "$BASE/api/v1/targets/$ID/state" \
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"status": "down", "note": "carrier reports a trunk outage"}'
```

From there it behaves like any other monitor. Down or degraded opens an incident within about 30 seconds and pages the channels bound to it, unless a maintenance window holds paging. Its status pages show a major outage or degraded performance, and up closes the incident. There is no confirmation count to wait out, because the person who set the state already confirmed it. Moving from degraded to down raises the open incident rather than opening a second one. The time it spends down counts against uptime like any other monitor's.

The optional note, one line of at most 200 characters, becomes the incident's cause, so write it for whoever gets paged. Each set replaces the previous note, and while an incident is open a new note replaces its cause too. The monitor's page shows when the current state was set and which member set it, every change is recorded with who made it, and setting the same state with the same note again changes nothing.

A manual monitor that is paused, or that your plan no longer covers, keeps a state you set and reports it once it runs again. Test and check-now do not apply, and it never runs on regional probes.

A manual monitor is for a state a person sets. When another tool already decides the state, such as Alertmanager, Grafana or Datadog, send its alerts to an [alert source](alert-sources.md) instead: its alerts open and close incidents directly, without a monitor in between.

## TLS certificate

Connects, reads the certificate, and reports how many days remain.

Two thresholds: a **warn** count that marks the monitor degraded, and a **critical** count that marks it down. The form starts at 30 and 7 days. Keep the warn threshold above your renewal automation's window, so a failed renewal surfaces while there is still time to fix it by hand.

Certificates move slowly, so the minimum interval is one hour and the form suggests twice a day. Checking more often tells you nothing new: a certificate changes on renewal, and a wrong one served mid-cycle is already caught by any HTTPS monitor on the same host.

## Domain expiry

Asks the registry how long is left on the domain registration itself, through RDAP.

Different failure from TLS and often worse: an expired certificate breaks HTTPS, an expired domain hands your name back to the market. Same warn and critical day thresholds. Worth one per domain you own, set to warn generously, since registrar transfers and renewal disputes take weeks rather than minutes.

A subdomain has no registration of its own, so the check reduces the name you give it to the registered domain: `app.example.com` and `api.example.com` both ask about `example.com`. One monitor per registered domain covers every name under it. When you type a subdomain, the form says so and offers to use the registered domain. If another domain expiry monitor in the organization already watches that registration, the form names that monitor instead of making the offer. Either way it is a note and saving still works, since a second monitor with other thresholds or channels can be what you want.

The floor here is twelve hours rather than one, and the form suggests daily. A registration changes about once a year, and RDAP rate-limits by source address, so polling faster risks the answers being refused rather than arriving sooner. That matters most when a script or a Terraform loop creates one monitor per domain.

## DNS

Resolves a name and checks the answer.

It checks the name, not the host. A server that is down still resolves, so a passing `A` check says only that the name points somewhere. To know a server is up, watch the service itself with [TCP](#tcp) or [HTTP](#http), or [Ping](#ping) for a host with no open port. When a test on the monitor form passes with a single `A` or `AAAA` address for a host's name, such as `dc01.example.com` or `myhost.duckdns.org`, the result carries a hint saying so. If that address is private or reserved, such as `10.0.0.5`, the probes do not connect to it, so no check reaches the host through that address. The hint then points to a [heartbeat](#heartbeat) sent by a job inside your network for a host with no public address. On your own instance, [`security.allow_private_targets`](configuration.md) lifts that block, and the usual hint shows. An apex name, a wildcard, several addresses or an expected answer means you are watching the records themselves, and gets none.

Pick a record type (`A`, `AAAA`, `CNAME`, `MX`, `NS`, `TXT`, `SOA`, `PTR`, `CAA`, `SRV`), optionally a specific resolver to query, and optionally what the answer must hold: a substring, or the exact set of records.

The name can carry underscore labels, so mail records such as `_dmarc.example.com` and `s1._domainkey.example.com` can be watched. A leftmost `*` label watches a wildcard record: `*.example.com` checks the record that answers for names that do not exist in the zone. A `PTR` check also takes an IP address, `192.0.2.1` or `2001:db8::1`, and looks up its reverse name; every other record type refuses an address, because it would look the address up as a name and never find it.

That last option is the point of the check. Without it, any answer at all counts as up, so you learn only that the name still resolves. With it, you learn that it resolves **to the right place** — which is what catches a hijacked record, a bad registrar change, or a regional misroute that a plain HTTP check from one location would sail straight past.

A substring passes as long as one answer contains it, so it misses an extra MX or NS record appearing next to yours, an SPF record rewritten around the part you watch, or one of several A records swapped. The exact set catches those: list every record, one per line, written as the check's answers show it (`10 mail.example.com.` for MX), and any record added, removed or changed fails the check. Order and TTL don't matter, names ignore case and the trailing dot, and TXT is compared exactly. A failure names what is missing and what is unexpected. For MX you can leave the preference off, as the example below shows. Skip SOA here: its serial changes on every zone edit.

An empty answer, including NXDOMAIN, is down. So is a mismatch when you have set an expected substring or record set, and so is a resolver that fails outright. Querying a specific resolver is how you verify propagation: point one monitor at your authoritative server and another at a public resolver, and a gap between them is a propagation problem.

The default resolver caches and honours TTL, so checking faster than the record's TTL mostly re-reads the cache. Five minutes suits most records. Naming a resolver explicitly queries it directly, which is where a tighter interval starts to earn its keep.

### An exact record set, by example

Say `example.com` sends its mail through Google and keeps a backup server, and an MX check on it answers:

```
1 smtp.google.com.
5 backup.example.com.
```

You set the exact set to:

```
smtp.google.com
5 backup.example.com
```

The first line has no preference, so it asks for one `smtp.google.com` record at any preference. The second pins `backup.example.com` to preference 5. Each line stands for one record, line order doesn't matter, and no number is filled in for a line you left without one. Nothing else may appear in the answer.

| The answer changes to | Result | What the failure names |
|---|---|---|
| `10 smtp.google.com.` and `5 backup.example.com.` | up | |
| `1 smtp.google.com.` and `7 backup.example.com.` | down | missing `5 backup.example.com`, unexpected `7 backup.example.com.` |
| both records, plus `0 mx.attacker.example.` | down | unexpected `0 mx.attacker.example.` |
| both records, plus `50 smtp.google.com.` | down | unexpected `50 smtp.google.com.` |
| `5 backup.example.com.` alone | down | missing `smtp.google.com` |

Write the preference whenever a change to it matters to you. Every other record type is compared whole, so an `A` set of `192.0.2.1` and `192.0.2.2` fails as soon as either address goes away or a third one appears.

## Flow

Drives a real headless browser through a scripted sequence, so it verifies that a user can still log in rather than that the login endpoint returns 200.

Steps run in order: navigate, fill a field, click, wait for a selector, assert text, assert URL. At least one assertion is required, so a broken login fails instead of quietly passing. Up to 30 steps, with a whole-run budget and a timeout for the steps that wait on something.

This is the check that catches what nothing else does: an expired OAuth secret, a broken JavaScript bundle, a session cookie that stopped being set. It is also the heaviest, so the minimum interval is five minutes and the number of flow monitors is capped by plan. On the hosted service every plan except Standard carries at least one; the counts are on [Plans and limits](hosted/plans-and-limits.md). A self-hosted install starts at zero, which is both the cap and the kill switch: set `flow.enabled` on the process that will run them and raise `max_flow_checks` on the plan the org sits on. See [Configuration](configuration.md#browser-flow-monitors).

Use a dedicated low-privilege account, never a real or admin login. Put the password in an org secret and reference it as `{{key}}` in the fill step, so the stored config holds the reference rather than the credential. Typing `{{` in a fill value lists your variables to pick from. Assertion text resolves plain variables too, so `assert_text` can expect `Welcome, {{test_user}}`. A secret is refused in an assertion, because a failed one reports the text it expected. See [Variables and secrets](variables.md).

Flows run only where a browser engine is available, so their regions are narrowed to that set rather than every region you have. Quorum needs two such regions to decide anything, so with one the monitor reports what that single region saw.

### What a flow cannot do

The step list is deliberately short, and every step finds its element with `document.querySelector` on the top-level document. That draws a hard line around what a flow can watch:

- **No iframes and no shadow DOM.** `querySelector` does not cross either boundary. A login widget embedded in an iframe, or a component built on a shadow root, is invisible to every step. The import flags recorded steps that came from an iframe rather than letting them fail later.
- **No key presses.** There is no step for pressing Enter. If your form submits that way, click the submit control instead. A recording that used Enter is flagged on import for exactly this reason.
- **No file uploads, no drag, no hover, no scrolling.** A recording that includes them drops those steps.
- **One page at a time.** A link that opens a new tab leads somewhere the flow cannot follow.
- **No plain `ws://` sockets.** Every browser request goes through a proxy on the probe that applies the address and port rules, and the engine cannot open an unencrypted WebSocket through it. A `wss://` socket works.
- **No screenshot, and no capture of failed network requests.** The engine has no graphical renderer, and its network events are not in a shape the client can read. See [When a step fails](#when-a-step-fails) for what you get instead.

A `fill` sets the field's value and then fires `input` and `change` events, which is what an ordinary form listens for. A framework that tracks its own value setter can ignore a value assigned this way, in which case the fill reports success and the form behaves as though nothing was typed. The assertion at the end is what catches it, which is the other reason a flow without one is refused.

Everything above is a limit of the browser engine, not of the check. When a journey needs something on this list, watch the part you can reach and put a plain HTTP monitor on the rest.

### Importing a recording

Writing selectors by hand is the slow part, so the form imports a recording instead. In Chrome, open DevTools, go to the Recorder panel, record yourself logging in, and export the recording as JSON. In the flow form, press **import a recording** and hand it the file. The import runs in your browser and the file is never uploaded, which matters because a recording contains whatever you typed, password included.

The mapping is direct:

| Recorded | Becomes |
|---|---|
| the first `navigate` | the start URL |
| a later `navigate` | `goto` |
| `change` | `fill` |
| `click`, `doubleClick` | `click` |
| `waitForElement` | `wait_for` |
| a navigation assertion on a step | `assert_url` on the path |
| `setViewport`, `scroll`, `hover`, key presses | dropped |

A recorder captures the deepest element under the cursor, which on an icon button is the icon rather than the button. Clicking that icon directly would fire an event but submit nothing, so a click step always acts on the nearest enclosing button, link, `summary` or `role="button"` when there is one, which is what a real mouse click would have activated. Naming the button yourself lands on the same element. The one case to know about: if you need to click something interactive that sits *inside* a link or button, the click goes to the outer one instead.

Two things get rewritten on the way in. A click on a field immediately followed by typing into it becomes one fill, because replaying the focus click spends a step to do nothing. A value recorded from anything that looks like a password or token is dropped rather than copied, and the row is flagged for you to point at a secret instead.

Then read what landed before you save. The import reports every step it could not carry: a selector Chrome only recorded as XPath or link text, a step inside an iframe, an Enter keypress that submitted the form and now needs an explicit click on the submit control. It also tells you when the recording produced no assertion at all, which the API would reject anyway.

### A worked example

This one runs against [the-internet.herokuapp.com](https://the-internet.herokuapp.com/login), a public practice site that prints its own credentials on the login page, so you can build it yourself and watch it pass. The password goes in an org secret named `login_password`:

```json
{
  "type": "flow",
  "start_url": "https://the-internet.herokuapp.com/login",
  "steps": [
    {"op": "fill",   "selector": "#username", "value": "tomsmith"},
    {"op": "fill",   "selector": "#password", "value": "{{login_password}}"},
    {"op": "click",  "selector": "#login > button"},
    {"op": "assert_url",  "contains": "/secure"},
    {"op": "assert_text", "contains": "secure area"}
  ],
  "timeout": 30000,
  "step_timeout": 10000,
  "verify_tls": true
}
```

Read it as a sequence of claims. The two fills prove the form fields still exist under those selectors, which catches a redesign that renamed them. The click proves the control is still there and still submits. `assert_url` proves the app moved you to the authenticated area, which is what fails when credentials are rejected. `assert_text` proves the page behind the login actually rendered, which catches the case where the URL changes but the app then errors.

The last two are what make the check meaningful. Without an assertion the flow reports up as long as the steps do not error, so a login that silently rejects you would pass. The API rejects a flow that has no assertion for that reason.

The click selector is worth a second look. That page's submit control is `<button class="radius" type="submit"><i class="fa fa-2x fa-sign-in"> Login</i></button>`, so a recorder writes down the `<i>`, not the button. The step targets the button because that is what a real click activates, which is the same rewrite the import performs.

`timeout` caps the whole run at 30 seconds. `step_timeout` caps how long a step will wait for what it is looking for, at 10 seconds. It applies to the steps that wait: `wait_for`, `assert_text` and `assert_url` poll until it runs out, and `goto` gives up on a page that will not load in it. `fill` and `click` do not wait at all, so if a field is rendered late, raising the step timeout will not help. Put a `wait_for` in front of the fill instead. A slow app needs that, not a higher interval.

The two interact. A waiting step never waits past the whole-run budget, so on a long journey the last steps get whatever is left of it rather than a full `step_timeout` each. When the budget is what ran out, the run says so and names the step it was on. When it ran out getting the browser and the first page up, it says that instead, because no step ran.

### When a step fails

A failing step reports which step and why, and a test run adds what the page looked like at that moment: the URL the browser had ended up on, the page title, the visible text, and anything the page logged to the browser console. Any secret the flow typed is scrubbed out of all of it before you are shown it.

The URL is usually the whole answer. Still sitting on `/login` after a submit means the credentials never took; landing somewhere unexpected means a redirect changed. Point the flow above at the wrong password and it comes back like this:

```
DOWN  step 4/5  assert_url: url does not contain "/secure"

URL         https://the-internet.herokuapp.com/login
Title       The Internet
Page text   Your password is invalid!
Console     (nothing logged)
```

Every declared step is recorded, not just the failing one: what it was, whether it passed, and how long it took. Steps after the failure are marked as never reached. That is what tells you a journey is drifting before it breaks, when a wait that used to take 200 ms starts taking four seconds.

The step names the fault, the URL says the submit never took, and the page says why in its own words. The console is where a broken bundle or an expired client-side token announces itself, but plenty of apps log nothing at all, and this one does not need to. The listener also attaches a moment after the first page starts loading, so a message logged during that first load can be missed. Anything logged from a later step is captured.

There is no screenshot. The browser engine has no graphical renderer, so no picture exists to take, and the text above is what stands in for one. Failed network requests are not captured either: this engine's network events are not in a shape the client can read.

### Watching a journey over time

Every run is kept, not just the failing ones, so the monitor page can answer whether a failure is new. The run list shows each run's steps with their outcome and duration, newest first, and a failed run opens to the page it captured. Runs sit under the range you have selected, and a failure stays in the list however many passes were written after it.

Below it, one small chart per step: how long that step took when it passed, over time. Steps the run never reached are left out, so a journey that stops early does not drag the steps behind it down to zero. Failures are left out of the line too, and counted next to it instead: a step that fails waits out its whole step timeout first, so a handful of failures would bury the timings of every run around them and hide the very drift the chart is for. A step that was reached but never passed says so rather than showing an empty chart.

Each step is drawn to its own scale, which is the point — a click that has crept from 11 ms to 44 ms has quadrupled, and on one shared axis beside a step taking a full second it would be a flat line on the floor. Every chart shows the current figure and how far it has moved across the range; anything up by half again is called out.

This is the picture worth watching. A login that still passes but whose redirect wait has climbed from 200 ms to four seconds is a step away from failing, and its chart says so weeks before the first red run does.

Durations are kept longer than the captured pages are — see [Quotas and limits](quotas.md).

## IP version

HTTP, TCP and TLS certificate monitors connect over IPv6 or IPv4, whichever answers first. That keeps a check green through a broken AAAA record, an IPv6 firewall rule or a load balancer listening on IPv4 alone, which is exactly what your IPv6 visitors run into.

Set **IP version** to IPv4 only or IPv6 only to check one family on its own. The check then asks DNS for that family's records only and connects to nothing else, so a name without an AAAA record fails with "no IPv6 address" instead of passing over IPv4. An HTTP monitor keeps the family on every redirect it follows.

To watch both, make two monitors, one per family: duplicate the first, then switch the copy's IP version. A monitor whose host is an IP address already has its family, so the setting can only match it. The other kinds have no IP version.

## Intervals

Every kind has a floor, and your plan sets its own on top. The effective minimum is whichever is higher, except for a manual monitor, which probes nothing and always runs at exactly 60 seconds. The floor is what the API accepts; the suggestion is what the form opens at, and what most people should run.

| Kind | Floor | Suggested |
|---|---|---|
| HTTP, TCP, Ping | 10 seconds | 60 seconds |
| DNS | 10 seconds | 5 minutes |
| Heartbeat | 60 seconds (evaluation cadence, at most a tenth of period + grace, capped at 5 minutes) | n/a, you set period and grace |
| Manual | 60 seconds, fixed (it restates its state; a change takes effect at once) | n/a |
| Flow | 5 minutes | 15 minutes |
| TLS certificate | 1 hour | 12 hours |
| Domain expiry | 12 hours | 24 hours |

The API enforces only the floor, so Terraform and the REST API can go faster than the suggestion. They rarely should.

Faster is not better. Interval decides how quickly you detect an outage, but the consecutive-failure setting decides how quickly you are told about one, and that is usually where the real tuning is. See [Notifications](notifications.md).

### Long-down monitors

A monitor that has failed every check from every region for 3 days, with its incident open for as long, is checked every 15 minutes instead of on its own interval. It is usually a test server that was switched off or a site that moved. Every region keeps checking it on its own schedule, so a recovery is still seen within 15 minutes.

It goes back to its own interval when its incident closes or is resolved, or when a maintenance window covering it starts. Any change you make to the monitor (an edit, pause or resume, or setting its regions, channels or escalation policy) puts it back at once. So does a check you run from its page that passes, which is the quickest way back after a fix. A maintenance window or an edit in the last 3 days restarts the count.

Only monitors whose interval is under 15 minutes are slowed, so TLS certificate and domain expiry monitors never are. Heartbeat and manual monitors are not probed, so neither are they.

The outage itself is unchanged. The incident stays open, uptime counts the whole stretch as down, and your status pages say what they said before. When the server comes back on its own, the incident closes by its usual rules, which take longer at the slower rate because each region confirms with its own consecutive checks 15 minutes apart. Its recorded end can trail the real recovery by up to 15 minutes.

The monitor's owner, or the organization's first owner when it names none, gets one email when it is slowed, listing every monitor slowed for them since they last heard, each with a link to its page where you can pause or delete it. The monitor page and the monitors list mark it while it lasts, and the API returns `slowed_at`. The stored interval never changes, so Terraform sees no drift.
