// Renders every <time data-tz datetime="<UTC ISO8601>"> in the visitor's own
// browser timezone. The mode is chosen per element:
//   data-tz           — relative label for recency glances ("Just now",
//                        "2 mins ago", "Today at 2:30 PM"), absolute date once
//                        older. For summaries where "how recent" is the point.
//   data-tz="exact"   — full local date+time, always ("May 13, 2026, 2:03:22
//                        PM"). For data/audit tables (check results, incident
//                        times, sessions) where "exactly when" is the point and
//                        a drifting relative label would mislead.
//   data-tz="at"      — the day and time, worded to end a sentence such as
//                        "until …" ("today at 6:00 PM", "tomorrow at 9:00
//                        AM", "Mon at 9:00 AM", then the date). For instants
//                        near now or ahead of it, where "ago" would misread.
//   data-tz="date"    — the day alone ("Today", "Yesterday", then the date),
//                        tooltip included. For an instant known only to the
//                        hour, where a clock time would be made up.
//   data-tz="utc-day" — a UTC calendar day ("Dec 1"), never shifted into the
//                        visitor's zone. For a chart bucketed by UTC day,
//                        where the local day could be the one before.
//   data-tz="day-time" — the date and time, short ("Oct 6, 4:22 PM", the year
//                        added once it is not this one). For compact lists of
//                        past events, where seconds are noise.
//   data-tz="window"  — weekday, date and time with the zone named ("Tue, Oct
//                        20, 10:00 PM EDT", the year added once it is not this
//                        one). For a time readers plan around, such as a
//                        maintenance window, where they must know which zone
//                        they are reading.
// The title tooltip otherwise carries the full local timestamp with zone name.
//
// The server emits a UTC fallback as the element's text, so the page is fully
// readable without JavaScript; this script only upgrades it. Relative labels
// are refreshed on an interval so "2 mins ago" stays honest on long-lived pages.
//
// A page in a language other than English pins it on <html data-time-locale>,
// so its dates match its words; otherwise the browser's own locale decides.
(function () {
    "use strict";

    var pinned = document.documentElement.getAttribute("data-time-locale") || undefined;

    // Per-user 12h/24h preference, mirrored from users.time_format into the
    // sm_time_format cookie. "auto" (or absent) keeps the browser-locale
    // default; otherwise pin the hour cycle, since Intl follows the language
    // tag (en-US → 12h) and can't read the OS 24-hour setting.
    function hourCyclePref() {
        var m = document.cookie.match(/(?:^|;\s*)sm_time_format=([^;]+)/);
        var v = m && decodeURIComponent(m[1]);
        if (v === "12h") return "h12";
        if (v === "24h") return "h23";
        return undefined;
    }

    var timeFmt, timeSecFmt, dateFmt, dateYearFmt, dayTimeFmt, dayTimeYearFmt, windowFmt, windowYearFmt, weekdayFmt, exactFmt, utcDayFmt, utcFullFmt, fullDateFmt, fullFmt;
    try {
        // hourCycle is one of the few component options allowed alongside
        // timeStyle; undefined leaves the locale default untouched.
        var hc = hourCyclePref();
        timeFmt = new Intl.DateTimeFormat(pinned, { hour: "numeric", minute: "2-digit", hourCycle: hc });
        timeSecFmt = new Intl.DateTimeFormat(pinned, { hour: "numeric", minute: "2-digit", second: "2-digit", hourCycle: hc });
        dateFmt = new Intl.DateTimeFormat(pinned, { month: "short", day: "numeric" });
        dateYearFmt = new Intl.DateTimeFormat(pinned, { month: "short", day: "numeric", year: "numeric" });
        dayTimeFmt = new Intl.DateTimeFormat(pinned, { month: "short", day: "numeric", hour: "numeric", minute: "2-digit", hourCycle: hc });
        dayTimeYearFmt = new Intl.DateTimeFormat(pinned, { year: "numeric", month: "short", day: "numeric", hour: "numeric", minute: "2-digit", hourCycle: hc });
        windowFmt = new Intl.DateTimeFormat(pinned, { weekday: "short", month: "short", day: "numeric", hour: "numeric", minute: "2-digit", timeZoneName: "short", hourCycle: hc });
        windowYearFmt = new Intl.DateTimeFormat(pinned, { weekday: "short", year: "numeric", month: "short", day: "numeric", hour: "numeric", minute: "2-digit", timeZoneName: "short", hourCycle: hc });
        weekdayFmt = new Intl.DateTimeFormat(pinned, { weekday: "short" });
        exactFmt = new Intl.DateTimeFormat(pinned, { dateStyle: "medium", timeStyle: "medium", hourCycle: hc });
        utcDayFmt = new Intl.DateTimeFormat(pinned, { month: "short", day: "numeric", timeZone: "UTC" });
        utcFullFmt = new Intl.DateTimeFormat(pinned, { dateStyle: "full", timeZone: "UTC" });
        fullDateFmt = new Intl.DateTimeFormat(pinned, { dateStyle: "full" });
        fullFmt = new Intl.DateTimeFormat(pinned, { dateStyle: "full", timeStyle: "long", hourCycle: hc });
    } catch (_) { /* Intl unavailable: leave server text untouched */ }

    var relFmt = null;
    if (pinned) {
        try { relFmt = new Intl.RelativeTimeFormat(pinned, { numeric: "auto" }); } catch (_) { /* keep English */ }
    }
    // Chinese runs a day word into its time with a space, not a comma.
    var dayTimeSep = /^zh\b/.test(pinned || "") ? " " : ", ";

    function capitalize(s) {
        return s.charAt(0).toUpperCase() + s.slice(1);
    }

    // n: 0 today, 1 tomorrow, -1 yesterday.
    function dayWord(n) {
        if (relFmt) return relFmt.format(n, "day");
        return n === 0 ? "today" : n > 0 ? "tomorrow" : "yesterday";
    }

    function dayAt(n, then) {
        return relFmt
            ? dayWord(n) + dayTimeSep + timeFmt.format(then)
            : dayWord(n) + " at " + timeFmt.format(then);
    }

    // Shared local-timezone formatters (honouring the user's 12h/24h pref)
    // for scripts that build text outside <time data-tz> elements — e.g. the
    // ribbon tooltip. Null when Intl is unavailable; callers keep their
    // server-rendered fallback.
    window.smLocalFmt = fullFmt ? {
        time: function (d) { return timeFmt.format(d); },
        // Seconds, for stamps that have to separate two actions a moment apart.
        timeSec: function (d) { return timeSecFmt.format(d); },
        dayTime: function (d) { return dayTimeFmt.format(d); },
        // The label a <time data-tz> element shows, for one built in script.
        relative: function (d) { return relativeLabel(d, new Date()); },
    } : null;

    function sameDay(a, b) {
        return a.getFullYear() === b.getFullYear()
            && a.getMonth() === b.getMonth()
            && a.getDate() === b.getDate();
    }

    function shiftDays(d, n) {
        var out = new Date(d.getTime());
        out.setDate(d.getDate() + n);
        return out;
    }

    function atLabel(then, now) {
        if (sameDay(then, now)) return dayAt(0, then);
        if (sameDay(then, shiftDays(now, 1))) return dayAt(1, then);
        if (sameDay(then, shiftDays(now, -1))) return dayAt(-1, then);
        // Under six days ahead a weekday cannot be mistaken for today's.
        var ahead = then.getTime() - now.getTime();
        if (ahead > 0 && ahead < 6 * 86400000) {
            return relFmt
                ? weekdayFmt.format(then) + dayTimeSep + timeFmt.format(then)
                : weekdayFmt.format(then) + " at " + timeFmt.format(then);
        }
        return then.getFullYear() === now.getFullYear()
            ? dayTimeFmt.format(then)
            : dayTimeYearFmt.format(then);
    }

    function dateLabel(then, now) {
        return then.getFullYear() === now.getFullYear()
            ? dateFmt.format(then)
            : dateYearFmt.format(then);
    }

    function dayLabel(then, now) {
        if (sameDay(then, now)) return capitalize(dayWord(0));
        if (sameDay(then, shiftDays(now, -1))) return capitalize(dayWord(-1));
        return dateLabel(then, now);
    }

    function relativeLabel(then, now) {
        var elapsedSec = Math.round((now.getTime() - then.getTime()) / 1000);
        // Clock skew or pending writes can put an instant slightly ahead.
        if (elapsedSec < 45) return relFmt ? relFmt.format(0, "second") : "Just now";
        var mins = Math.round(elapsedSec / 60);
        if (mins < 60) {
            if (relFmt) return relFmt.format(-mins, "minute");
            return mins + (mins === 1 ? " min ago" : " mins ago");
        }
        if (sameDay(then, now)) return relFmt ? dayAt(0, then) : "Today at " + timeFmt.format(then);
        if (sameDay(then, shiftDays(now, -1))) return relFmt ? dayAt(-1, then) : "Yesterday at " + timeFmt.format(then);
        return dateLabel(then, now);
    }

    function decorate(root) {
        // fullFmt is the last formatter constructed, so its presence proves the
        // whole try-block (incl. the dateStyle/timeStyle formatters) succeeded.
        if (!fullFmt) return;
        var now = new Date();
        var nodes = (root || document).querySelectorAll("time[data-tz][datetime]");
        for (var i = 0; i < nodes.length; i++) {
            var el = nodes[i];
            var then = new Date(el.getAttribute("datetime"));
            if (isNaN(then.getTime())) continue;
            var mode = el.getAttribute("data-tz");
            var full = mode === "date" ? fullDateFmt.format(then)
                : mode === "utc-day" ? utcFullFmt.format(then)
                : fullFmt.format(then);
            el.textContent = mode === "exact" ? exactFmt.format(then)
                : mode === "day-time" ? (then.getFullYear() === now.getFullYear()
                    ? dayTimeFmt.format(then) : dayTimeYearFmt.format(then))
                : mode === "window" ? (then.getFullYear() === now.getFullYear()
                    ? windowFmt.format(then) : windowYearFmt.format(then))
                : mode === "utc-day" ? utcDayFmt.format(then)
                : mode === "at" ? atLabel(then, now)
                : mode === "date" ? dayLabel(then, now)
                : relativeLabel(then, now);
            // Visible relative text loses the precise instant; keep the full
            // local timestamp reachable to assistive tech and on hover.
            el.title = full;
            el.setAttribute("aria-label", full);
        }
    }

    function start() {
        decorate(document);
        // Keep relative labels current without re-fetching the page.
        setInterval(function () { decorate(document); }, 30000);
        if (document.body) {
            // Re-localize the whole document, not just the swap target: htmx
            // OOB swaps land outside the primary target (e.g. the detail
            // page's results rows), so a target-scoped pass would miss them.
            // Settle is timer-deferred, long enough to paint the UTC fallback.
            var relocalize = function () { decorate(document); };
            document.body.addEventListener("htmx:afterSwap", relocalize);
            document.body.addEventListener("htmx:afterSettle", relocalize);
        }
    }

    if (document.readyState === "loading") {
        document.addEventListener("DOMContentLoaded", start);
    } else { start(); }
})();
