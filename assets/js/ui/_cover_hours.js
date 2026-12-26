import { parseZoned } from "./_zoned.js";

const DAY = new Intl.DateTimeFormat("en-US", { month: "short", day: "numeric", timeZone: "UTC" });
const label = (date) => DAY.format(new Date(`${date}T00:00:00Z`));

function nextDay(date) {
    const d = new Date(`${date}T00:00:00Z`);
    d.setUTCDate(d.getUTCDate() + 1);
    return d.toISOString().slice(0, 10);
}

// The window from `from` on day `first` until `to` on day `last`: days as
// `YYYY-MM-DD` and times as `HH:MM`, read in `tz`. An end at 00:00 closes the
// last day, and on a single day an end at or before the start runs into the
// next one. `text` spells the window out, `error` says why there is none.
export function coverHours(first, last, from, to, tz) {
    if (!from || !to) return { error: "pick a start and an end time" };
    const closesDay = to === "00:00";
    const end = closesDay || (first === last && to <= from) ? nextDay(last) : last;
    const startsAt = parseZoned(`${first}T${from}`, tz);
    const endsAt = parseZoned(`${end}T${to}`, tz);
    if (endsAt <= startsAt) return { error: "the clocks change here, and nothing is left between these times" };
    return {
        startsAt: startsAt.toISOString(),
        endsAt: endsAt.toISOString(),
        text: `${label(first)} ${from} → ${closesDay ? `${label(last)} 24:00` : `${label(end)} ${to}`}`,
    };
}
