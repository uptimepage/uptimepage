import assert from "node:assert/strict";
import { test } from "node:test";

import { coverHours } from "../../assets/js/ui/_cover_hours.js";

const KYIV = "Europe/Kyiv";

test("hours on one day are read in the schedule's zone", () => {
    assert.deepEqual(coverHours("2026-12-28", "2026-12-28", "18:00", "22:00", KYIV), {
        startsAt: "2026-12-28T16:00:00.000Z",
        endsAt: "2026-12-28T20:00:00.000Z",
        text: "Dec 28 18:00 → Dec 28 22:00",
    });
});

test("an end at or before the start of a single day runs into the next", () => {
    const night = coverHours("2026-12-31", "2026-12-31", "22:00", "06:00", KYIV);
    assert.equal(night.endsAt, "2027-01-01T04:00:00.000Z");
    assert.equal(night.text, "Dec 31 22:00 → Jan 1 06:00");
    const around = coverHours("2026-12-28", "2026-12-28", "09:00", "09:00", KYIV);
    assert.equal(around.endsAt, "2026-12-29T07:00:00.000Z");
});

test("an end at midnight closes the last day picked", () => {
    const evening = coverHours("2026-12-28", "2026-12-28", "18:00", "00:00", KYIV);
    assert.equal(evening.endsAt, "2026-12-28T22:00:00.000Z");
    assert.equal(evening.text, "Dec 28 18:00 → Dec 28 24:00");
    const days = coverHours("2026-12-28", "2026-12-30", "18:00", "00:00", KYIV);
    assert.equal(days.endsAt, "2026-12-30T22:00:00.000Z");
});

test("over several days the end is on the last one, however early", () => {
    const weekend = coverHours("2026-12-25", "2026-12-28", "18:00", "09:00", KYIV);
    assert.equal(weekend.startsAt, "2026-12-25T16:00:00.000Z");
    assert.equal(weekend.endsAt, "2026-12-28T07:00:00.000Z");
});

test("a night across a clock change keeps its local times", () => {
    const night = coverHours("2026-10-24", "2026-10-24", "22:00", "06:00", KYIV);
    assert.equal(night.startsAt, "2026-10-24T19:00:00.000Z");
    assert.equal(night.endsAt, "2026-10-25T04:00:00.000Z");
});

test("a missing time, or a window the clock change swallows, is an error", () => {
    assert.ok(coverHours("2026-12-28", "2026-12-28", "", "22:00", KYIV).error);
    assert.ok(coverHours("2026-03-29", "2026-03-29", "03:30", "04:00", KYIV).error);
});
