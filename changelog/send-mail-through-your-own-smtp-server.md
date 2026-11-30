+++
title = "Self-hosted installs can send mail through their own SMTP server"
date = "2026-11-30"
summary = "A new smtp mail provider sends sign-in links, invitations, alerts and status page updates through your own mail server, with STARTTLS or TLS, an optional login and a private CA."
+++

A self-hosted install could only send mail through one HTTP mail API. Set `email.provider = "smtp"` and every mail the app sends, from sign-in links to status page subscriber updates, goes through your own server instead, or through a relay in your home lab.

Pick `starttls`, `tls` or `none`, log in or not, and trust a server signed by a private CA with `ca_file`. Each refusal is read for what it refused. A recipient the server does not know fails that one mail, while a refused login or sender address holds the mail until the setup is fixed, so nothing is dropped while you sort it out.

The compose file and the Helm chart take the new settings.

Docs: [deployment](/docs/deployment#email-provider-smtp), [configuration](/docs/configuration).
