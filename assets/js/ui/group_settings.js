// Group settings page: saves the form to PATCH /api/v1/groups/{id}, asking
// first when the save turns alerting as one on or off, and deletes the group
// after a confirm that names the incident it closes. Both return to the page
// that linked here. The state card says what saving another rule does now.
(function () {
    const form = document.getElementById("group-form");
    if (!form) return;
    const id = form.dataset.groupId;
    const back = form.dataset.back;
    const banner = document.getElementById("group-form-errors");
    const groupOnly = form.querySelectorAll("[data-group-only]");
    const ruleCard = form.querySelector("[data-rule-card]");
    const tagChips = form.querySelector("[data-tag-chips]");
    const headers = {
        "Content-Type": "application/json",
        "Accept": "application/json",
        "X-Requested-With": "uptimepage",
    };

    // A page restored from the back/forward cache after a save is stale.
    let saved = false;
    window.addEventListener("pageshow", (e) => {
        if (e.persisted && saved) window.location.reload();
    });

    const radio = (name) => form.querySelector(`input[name="${name}"]:checked`);
    const alertAsOne = () => radio("alert_as_one")?.value === "true";

    const nobody = form.querySelector("[data-nobody-warning]");
    // A policy pages in place of the channels. The select saves on its own,
    // so this is the binding as the page loaded.
    const escalating = "escalating" in form.dataset;
    const reachesNobody = () =>
        !escalating &&
        !form.querySelector("[data-channel-select]:checked") &&
        !Array.from(form.querySelectorAll("[data-rule-chip]")).some((c) => !c.hidden);
    // A notice goes to the channels the group alerts, never to one that
    // pages a person.
    const noticeNobody = form.querySelector("[data-notice-nobody]");
    const noticeReachesNobody = () => {
        const reached = Array.from(form.querySelectorAll("[data-channel-row]")).filter((row) => {
            const chip = row.querySelector("[data-rule-chip]");
            return row.querySelector("[data-channel-select]:checked") || (chip && !chip.hidden);
        });
        return reached.length > 0 && reached.every((row) => "pagesAPerson" in row.dataset);
    };
    const syncNobody = () => {
        if (nobody) nobody.hidden = !(alertAsOne() && reachesNobody());
        if (noticeNobody) {
            noticeNobody.hidden = !(alertAsOne() && !isDefault(draftRule()) &&
                radio("below_rule_notice")?.value === "true" && noticeReachesNobody());
        }
    };

    const MAX_COUNT = Number(form.querySelector('[name="down_count"]')?.max) || 1000;
    function draftRule() {
        const choice = radio("down_rule_choice")?.value;
        if (choice === "all") return { rule: "all", count: null };
        if (choice !== "n") return { rule: "count", count: 1 };
        const typed = parseInt(form.querySelector('[name="down_count"]').value, 10);
        return { rule: "count", count: Math.min(MAX_COUNT, Math.max(2, typed || 2)) };
    }
    const savedRule = () => {
        const choice = ruleCard.dataset.rule;
        if (choice === "all") return { rule: "all", count: null };
        return { rule: "count", count: choice === "n" ? Number(ruleCard.dataset.ruleCount) : 1 };
    };
    const isDefault = (r) => r.rule === "count" && r.count === 1;
    const need = (r, candidates) => (r.rule === "all" ? candidates : Math.min(r.count, candidates));
    // The group by a rule over the members with an incident open now.
    function stateBy(r) {
        const failing = Number(ruleCard.dataset.nowFailing) || 0;
        const down = Number(ruleCard.dataset.nowDown) || 0;
        const n = need(r, Number(ruleCard.dataset.nowWatched) || 0);
        if (failing >= 1 && failing >= n && down >= 1 && down >= n) return "down";
        return failing > 0 ? "degraded" : "up";
    }
    function ruleLines(r) {
        const down = r.rule === "all" ? "when every member fails"
            : r.count === 1 ? "when any member fails" : `when at least ${r.count} members fail`;
        const degraded = isDefault(r)
            ? "when a member is degraded and none is down"
            : "when a member fails and the group is not down";
        return `down      ${down}\ndegraded  ${degraded}\nup        when every member is up`;
    }
    function syncRule() {
        if (!ruleCard) return;
        const draft = draftRule();
        const saved = savedRule();
        form.querySelector("[data-rule-count-field]").hidden = !(draft.rule === "count" && draft.count > 1);
        form.querySelector("[data-rule-lines]").textContent = ruleLines(draft);
        const dirty = draft.rule !== saved.rule || (draft.rule === "count" && draft.count !== saved.count);
        const nowState = form.querySelector("[data-now-state]");
        if (nowState) {
            const now = stateBy(draft);
            const was = stateBy(saved);
            nowState.textContent = ` · ${now}` + (now === was ? "" : ` (${was} until saved)`);
        }
        const count = (name) => Number(ruleCard.dataset[name]) || 0;
        const met = (failing) => failing > 0 && failing >= need(draft, count("candidates"));
        const holds = met(count("failing"));
        const open = Boolean(form.dataset.openIncident);
        // A failure about to be counted keeps an open incident open.
        const stays = open && met(count("failing") + count("pending"));
        const effect = !dirty || holds === open || stays ? ""
            : holds ? ruleCard.dataset.warnOpens : ruleCard.dataset.warnCloses;
        // Read beside the switch's own note, the effect would look like its
        // opposite unless the group alerts as one before and after the save.
        const alerting = alertAsOne() && form.dataset.alertAsOne === "true";
        const warning = form.querySelector("[data-rule-warning]");
        warning.textContent = effect && !alerting ? `${effect} ${ruleCard.dataset.outlivesSwitch}` : effect;
        warning.hidden = !warning.textContent;
        form.querySelector("[data-subscribers-warning]").hidden =
            !("tellsSubscribers" in ruleCard.dataset && isDefault(draft) !== isDefault(saved));
    }

    form.addEventListener("change", (e) => {
        if (e.target.name === "alert_as_one") {
            for (const el of groupOnly) el.hidden = !alertAsOne();
        }
        syncNobody();
        syncRule();
    });
    form.querySelector('[name="down_count"]')?.addEventListener("input", syncRule);
    syncRule();

    function syncRuleChips() {
        const tags = tagChips?.collectTags ? tagChips.collectTags() : [];
        for (const row of form.querySelectorAll("[data-channel-row]")) {
            const chip = row.querySelector("[data-rule-chip]");
            if (!chip) continue;
            let rule = [];
            try { rule = JSON.parse(row.dataset.ruleTags || "[]"); } catch { rule = []; }
            chip.hidden = !(window.smTagRuleCovers && window.smTagRuleCovers(rule, tags));
        }
        syncNobody();
    }
    if (tagChips) {
        tagChips.addEventListener("change", syncRuleChips);
        new MutationObserver(syncRuleChips).observe(tagChips, { childList: true });
    }
    syncRuleChips();

    function body() {
        const out = {
            name: form.querySelector('[name="name"]').value,
            alert_as_one: alertAsOne(),
            alert_again: radio("alert_again")?.value === "true",
            alerts: Array.from(form.querySelectorAll("[data-channel-select]:checked"))
                .map((cb) => ({ channel_id: cb.value })),
        };
        if (ruleCard) {
            const rule = draftRule();
            out.down_rule = rule.rule;
            if (rule.count !== null) out.down_count = rule.count;
            out.below_rule_notice = radio("below_rule_notice")?.value === "true";
        }
        const renotify = radio("renotify_secs");
        if (renotify) out.renotify_interval_secs = Number(renotify.value);
        if (tagChips?.collectTags) out.tags = tagChips.collectTags();
        return out;
    }

    form.addEventListener("submit", async (e) => {
        e.preventDefault();
        window.smClearFormErrors(banner);
        const next = body();
        const was = form.dataset.alertAsOne === "true";
        if (next.alert_as_one !== was) {
            const members = Number(form.dataset.memberCount) || 0;
            const ruleEffect = form.querySelector("[data-rule-warning]")?.textContent;
            const pages = escalating ? "page through the group's escalation policy" : "page the group's channels";
            const ok = await window.smConfirm({
                title: next.alert_as_one ? "Alert as one?" : "Stop alerting as one?",
                body: (next.alert_as_one
                    ? `From the next failure, the ${members} monitor(s) in this group open one incident and ${pages}; their own channels and policy stay quiet. An incident open now ends the way it started.`
                    : `From the next failure, each monitor in this group alerts on its own channels again. An incident open now ends the way it started.`) +
                    (ruleEffect ? ` ${ruleEffect}` : "") +
                    (next.alert_as_one && reachesNobody() && nobody ? ` ${nobody.textContent}` : ""),
                confirmLabel: "Save",
            });
            if (!ok) return;
        }
        try {
            const res = await fetch(`/api/v1/groups/${id}`, {
                method: "PATCH",
                headers,
                body: JSON.stringify(next),
            });
            if (!res.ok) {
                window.smRenderClientError(banner, await window.smApiErrorMessage(res, "Save failed."));
                return;
            }
            saved = true;
            window.location.assign(back);
        } catch (err) {
            window.smRenderClientError(banner, "Network error: " + err.message);
        }
    });

    form.querySelector("[data-group-delete]")?.addEventListener("click", async () => {
        const members = Number(form.dataset.memberCount) || 0;
        const closing = form.dataset.openIncident
            ? " Its open incident closes with a note, not a recovery, and each member still down alerts on its own channels from then on."
            : "";
        const ok = await window.smConfirm({
            title: "Delete group?",
            body: `Its ${members} monitor(s) stay, ungrouped.${closing}`,
            confirmLabel: "Delete",
            danger: true,
        });
        if (!ok) return;
        try {
            const res = await fetch(`/api/v1/groups/${id}`, { method: "DELETE", headers });
            if (!res.ok) {
                window.smRenderClientError(banner, await window.smApiErrorMessage(res, "Delete failed."));
                return;
            }
            window.location.assign(back);
        } catch (err) {
            window.smRenderClientError(banner, "Network error: " + err.message);
        }
    });
})();
