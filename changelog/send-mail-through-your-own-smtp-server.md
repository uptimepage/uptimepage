+++
title = "Self-hosted installs can send mail through their own SMTP server"
date = "2026-11-30"
summary = "A new smtp mail provider sends sign-in links, invitations, alerts and status page updates through your own mail server, with STARTTLS or TLS, an optional login and a private CA."
+++

A self-hosted install could only send mail through one HTTP mail API. Set `email.provider = "smtp"` and every mail the app sends, from sign-in links to status page subscriber updates, goes through your own server instead, or through a relay in your home lab.

Pick `starttls`, `tls` or `none`, log in or not, and trust a server signed by a private CA with `ca_file`. Each refusal is read for what it refused. A recipient the server does not know fails that one mail, while a refused login or sender address holds the mail until the setup is fixed, so nothing is dropped while you sort it out.

The compose file and the Helm chart take the new settings.

**Also in 1.9.0.** When a check reaches no verdict because of the host, the monitor page and share link now say what happened: "unreachable" when the probe could not connect or set up TLS, and "not responding" when the host took the connection and sent nothing. The API and MCP still report `error`. A failed DNS lookup shows a plain reason instead of quoting the resolver, and names SERVFAIL and REFUSED. A DNS check whose test resolves a host's name to one address says it only proves the name resolves, and points to a TCP, HTTP or ping check, or to a heartbeat when the address is private. A dependency update clears RUSTSEC-2026-0620.

Docs: [deployment](/docs/deployment#email-provider-smtp), [configuration](/docs/configuration), [monitor types](/docs/monitor-types).
