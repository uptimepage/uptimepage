// Schedule calendar on the on-call form. The server renders each month: who is
// on call each day, overrides highlighted, and the overrides still to come. It
// draws the saved schedule, or the form's edits handed to `show`, on which no
// override can be placed. Click a start day, then an end day, then pick who
// covers, for whole days or from one time to another; the override is POSTed to
// /api/v1/on-call/schedules/{id}/overrides and the month reloads. Every day
// carries its own window as instants, so only hours are read in the schedule's
// zone, and the API refuses an override the same person already covers.
//
// A month is fetched here rather than by htmx, which answers a lapsed session
// by sending the tab to sign in, and the unsaved edits with it.
import { coverHours } from "./_cover_hours.js";
import { knowsZone } from "./_zoned.js";

export function attachCalendar(root) {
    const scheduleId = root.getAttribute("data-schedule-id");
    const box = root.querySelector("#on-call-calendar");
    const hint = root.querySelector("[data-cal-hint]");
    const picker = root.querySelector("[data-cal-picker]");
    const result = root.querySelector("[data-cal-result]");
    const pickerTmpl = root.querySelector("[data-cal-picker-template]");
    const HINT = hint.textContent;
    const PREVIEW_HINT = scheduleId
        ? "# a preview with your unsaved edits; save them to add an override"
        : "# a preview; create the schedule to put it on call";
    // The schedule body to draw, null for the schedule as saved, and the one
    // the month on screen was drawn from.
    let wanted = null;
    let onScreen = null;
    // Why the form's edits cannot be drawn, the last ones that could staying
    // up, and what `show` was last handed.
    let waits = "";
    let asked = "";
    // The month to show, and its request.
    let month = shownMonth();
    let loading = null;
    // The month on screen is missing something: a load was held back or
    // failed, or an override changed.
    let behind = false;
    // Why the last load failed, on show until one succeeds.
    let failure = "";
    const SELECTED = ["ring-2", "ring-inset", "ring-[color:var(--theme-accent)]"];

    // Indexes into the rendered days; `to` is null until the second click.
    let sel = null;
    // A change in flight holds the month, its selection and picker until it
    // lands, so its reload is the one that runs.
    let busy = false;

    let flashTimer;
    function flash(msg, ok) {
        clearTimeout(flashTimer);
        result.textContent = msg;
        result.className = "flash-text text-xs " + (ok ? "flash-text--ok" : "flash-text--bad");
        if (ok) flashTimer = setTimeout(() => { result.textContent = ""; }, 4000);
    }

    function days() {
        return Array.from(box.querySelectorAll("[data-day]"));
    }

    function range() {
        const to = sel.to ?? sel.from;
        return [Math.min(sel.from, to), Math.max(sel.from, to)];
    }

    function paint() {
        const [lo, hi] = sel ? range() : [-1, -1];
        days().forEach((cell, i) => {
            SELECTED.forEach((c) => cell.classList.toggle(c, i >= lo && i <= hi));
        });
    }

    function clearSelection() {
        sel = null;
        picker.hidden = true;
        window.smCleanupComboboxes?.(picker);
        picker.textContent = "";
        idle();
        paint();
    }

    // The hint while no day is picked.
    function idle() {
        if (sel) return;
        hint.textContent = waits ? `# the calendar waits: ${waits}` : onScreen === null ? HINT : PREVIEW_HINT;
    }

    function shownMonth() {
        return box.querySelector("[data-cal]")?.getAttribute("data-month") || "";
    }

    function request(body, signal) {
        const headers = { "X-Requested-With": "uptimepage" };
        if (body === null) {
            return fetch(
                `/web/partials/settings/on-call/${scheduleId}/calendar?month=${encodeURIComponent(month)}`,
                { headers, signal, redirect: "manual" },
            );
        }
        return fetch("/web/partials/settings/on-call/preview", {
            method: "POST",
            headers: { ...headers, "Content-Type": "application/json" },
            body: JSON.stringify({ draft: JSON.parse(body), schedule: scheduleId || null, month }),
            signal,
            redirect: "manual",
        });
    }

    // Draws `wanted`. The newest load wins, and one that fails leaves the month
    // on screen as it is.
    async function load() {
        drop();
        if (busy) {
            behind = true;
            return;
        }
        const body = wanted;
        // Nothing of a new schedule is saved to fall back on.
        if (body === null && !scheduleId) return;
        const mine = loading = new AbortController();
        let res = null;
        let text = "";
        try {
            res = await request(body, mine.signal);
            text = await res.text();
        } catch {
            res = null;
        }
        if (loading !== mine) return;
        loading = null;
        if (res?.ok) {
            box.innerHTML = text;
            onScreen = body;
            behind = false;
            if (result.textContent === failure) result.textContent = "";
            month = shownMonth();
            clearSelection();
            return;
        }
        month = shownMonth();
        if (res?.status === 422) {
            waits = reasonIn(text, "the edits are not complete");
            wanted = onScreen;
            idle();
            if (behind && body !== onScreen) load();
            return;
        }
        behind = true;
        failure = res?.type === "opaqueredirect" || res?.status === 401
            ? "✗ you are signed out; sign in on another tab to keep your edits"
            : "✗ could not load the calendar, try again";
        flash(failure, false);
    }

    function drop() {
        loading?.abort();
        loading = null;
    }

    // An override being saved: no month lands under it, and one it stopped is
    // loaded after.
    function hold() {
        busy = true;
        if (loading) behind = true;
        drop();
    }

    function release() {
        busy = false;
        if (behind) load();
    }

    // The API's reason for a refusal, or `fallback`.
    function reasonIn(text, fallback) {
        try {
            return JSON.parse(text)?.error?.message || fallback;
        } catch {
            return fallback;
        }
    }

    async function reason(res, fallback) {
        return reasonIn(await res.text(), fallback);
    }

    box.addEventListener("click", (evt) => {
        const remove = evt.target.closest("[data-override-remove]");
        if (remove) {
            if (busy) flash("✗ another change is still saving, try again", false);
            else removeOverride(remove);
            return;
        }
        const turn = evt.target.closest("[data-cal-month]");
        if (turn) {
            if (busy) return;
            month = turn.getAttribute("data-cal-month");
            load();
            return;
        }
        const more = evt.target.closest("[data-day-more]");
        if (more) {
            const rest = more.previousElementSibling;
            rest.hidden = !rest.hidden;
            more.textContent = rest.hidden ? more.getAttribute("data-day-more") : "show fewer";
            more.setAttribute("aria-expanded", String(!rest.hidden));
            return;
        }
        const cell = evt.target.closest("[data-day]");
        if (busy || !cell || cell.hasAttribute("data-past") || onScreen !== null) return;
        const i = days().indexOf(cell);
        if (!sel || sel.to !== null) {
            clearSelection();
            sel = { from: i, to: null };
            hint.textContent = `# start ${cell.getAttribute("data-label")}, now click the end day`;
            paint();
            return;
        }
        sel.to = i;
        paint();
        showPicker();
    });

    // What the picker covers: the days whole, or the hours typed for them.
    function covered(first, last) {
        const zone = box.querySelector("[data-cal]").getAttribute("data-zone");
        if (picker.querySelector("[data-cover-kind]:checked").value === "all day") {
            return {
                startsAt: first.getAttribute("data-start"),
                endsAt: last.getAttribute("data-end"),
                text: `midnight to midnight in ${zone}`,
            };
        }
        if (!knowsZone(zone)) return { error: `this browser cannot read times in ${zone}` };
        const cover = coverHours(
            first.getAttribute("data-date"),
            last.getAttribute("data-date"),
            picker.querySelector("[data-cover-from]").value,
            picker.querySelector("[data-cover-to]").value,
            zone,
        );
        return cover.error ? cover : { ...cover, text: `${cover.text} in ${zone}` };
    }

    function showPicker() {
        picker.replaceChildren(pickerTmpl.content.cloneNode(true));
        const select = picker.querySelector("[data-cover-who]");
        if (select.options.length === 0) {
            flash("✗ no members to assign", false);
            return;
        }
        const cells = days();
        const [lo, hi] = range();
        const first = cells[lo].getAttribute("data-label");
        const last = cells[hi].getAttribute("data-label");
        picker.querySelector("[data-cover-days]").textContent = `cover ${lo === hi ? first : `${first}–${last}`}:`;
        const assign = picker.querySelector("[data-cover-assign]");
        const cancel = picker.querySelector("[data-cover-cancel]");
        const sync = () => {
            const kind = picker.querySelector("[data-cover-kind]:checked").value;
            picker.querySelector("[data-cover-hours]").hidden = kind !== "hours";
            const cover = covered(cells[lo], cells[hi]);
            hint.textContent = `# ${cover.error ?? cover.text}`;
        };
        picker.querySelectorAll("[data-cover-kind], [data-cover-from], [data-cover-to]").forEach((input) => {
            input.addEventListener("input", sync);
            // Enter would submit the schedule form around the calendar.
            input.addEventListener("keydown", (evt) => {
                if (evt.key !== "Enter") return;
                evt.preventDefault();
                assign.click();
            });
        });
        assign.addEventListener("click", async () => {
            if (busy) return;
            const cover = covered(cells[lo], cells[hi]);
            if (cover.error) {
                flash("✗ " + cover.error, false);
                return;
            }
            assign.disabled = cancel.disabled = true;
            hold();
            const added = await assignOverride(cover.startsAt, cover.endsAt, select.value);
            if (added) {
                behind = true;
                clearSelection();
                flash("✓ override added", true);
            } else {
                assign.disabled = cancel.disabled = false;
            }
            release();
        });
        cancel.addEventListener("click", clearSelection);
        sync();
        window.smInitComboboxes?.();
        picker.hidden = false;
    }

    async function removeOverride(button) {
        const id = button.getAttribute("data-override-remove");
        const email = button.getAttribute("data-email");
        const ok = await window.smConfirm({
            title: "Remove override?",
            body: `${email} stops covering from now; any time already covered stays.`,
            confirmLabel: "remove",
            danger: true,
        });
        if (!ok) return;
        hold();
        let msg;
        try {
            const res = await fetch(`/api/v1/on-call/schedules/${scheduleId}/overrides/${id}`, {
                method: "DELETE",
                headers: { "X-Requested-With": "uptimepage" },
            });
            msg = res.ok || res.status === 404 ? null : "✗ " + await reason(res, "remove failed");
        } catch {
            msg = "✗ network error";
        }
        if (msg) {
            flash(msg, false);
        } else {
            behind = true;
            flash("✓ removed", true);
        }
        release();
    }

    // Whether the override was stored; a refusal is flashed.
    async function assignOverride(startsAt, endsAt, userId) {
        try {
            const res = await fetch(`/api/v1/on-call/schedules/${scheduleId}/overrides`, {
                method: "POST",
                headers: {
                    "Content-Type": "application/json",
                    "Accept": "application/json",
                    "X-Requested-With": "uptimepage",
                },
                body: JSON.stringify({ user_id: userId, starts_at: startsAt, ends_at: endsAt }),
            });
            if (res.status === 201) return true;
            flash("✗ " + await reason(res, "add failed"), false);
        } catch {
            flash("✗ network error", false);
        }
        return false;
    }

    // `next` is the form's edits as a schedule body, null when it holds none;
    // or, with `why`, not a schedule yet.
    function show(next, why = "") {
        const now = why || next || "";
        if (now === asked && !behind) return;
        asked = now;
        waits = why;
        wanted = why ? onScreen : next;
        idle();
        if (behind || loading || wanted !== onScreen) load();
    }

    return { show };
}
