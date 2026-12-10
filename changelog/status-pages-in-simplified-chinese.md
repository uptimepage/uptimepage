+++
title = "Status pages in Simplified Chinese"
date = "2026-12-10"
summary = "A status page can now be in Simplified Chinese: its labels, dates, subscribe flow and subscriber emails."
+++

Status pages now come in Simplified Chinese as well as English, German, Spanish and European Portuguese. Pick 简体中文 under Language in the page editor, set `public_locale` to `zh-CN` through the REST API, or set `locale` on `uptimepage_status_page` with Terraform provider 0.24.0 and later.

It covers what the other languages cover: status labels and headings, the subscribe dialog, private page sign-in, dates and durations, the title of an incident you never named, the status badge, and the emails your subscribers get. Dates read the Chinese way, as in 2026年12月3日, in every browser, and the page sends `Content-Language: zh-CN`. Text you write appears as written.

The status badge also sizes Chinese, Japanese and Korean characters at their full width now, so a page or component name in those scripts no longer runs past the edge of the badge.

Docs: [language](/docs/public-status#language).
