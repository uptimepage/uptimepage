import assert from "node:assert/strict";
import { beforeEach, test } from "node:test";

import { fieldValues, guardUnsaved } from "../../assets/js/ui/_unsaved.js";

let on;
let form;

beforeEach(() => {
    on = {};
    form = { addEventListener: (name, handler) => { on[name] = handler; } };
    globalThis.window = { addEventListener: (name, handler) => { on[name] = handler; } };
});

function asks() {
    let asked = false;
    on.beforeunload({ preventDefault() { asked = true; } });
    return asked;
}

function click(href, { target = "", ...keys } = {}) {
    const link = { target, protocol: new URL(href, "https://app.test/form").protocol, getAttribute: () => href };
    on.click({ target: { closest: () => link }, ...keys });
}

test("leaving is asked about only while something is unsaved", () => {
    let unsaved = false;
    guardUnsaved(form, () => unsaved);
    assert.equal(asks(), false);
    unsaved = true;
    assert.equal(asks(), true);
});

test("cancel leaves unasked, once: Back brings the edits and the guard back", () => {
    guardUnsaved(form, () => true);
    click("/settings/on-call");
    assert.equal(asks(), false);
    assert.equal(asks(), true);
});

test("a link that leaves nothing keeps the guard armed", () => {
    guardUnsaved(form, () => true);
    click("#level-2");
    click("mailto:hello@example.com");
    click("/settings/channels", { target: "_blank" });
    click("/settings/on-call", { metaKey: true });
    assert.equal(asks(), true);
});

test("field values follow page order and leave out what the form does not save", () => {
    const field = (props, inside) => ({ closest: (sel) => (inside && sel.includes(inside) ? {} : null), ...props });
    form.querySelectorAll = () => [
        field({ type: "text", value: "Primary" }),
        field({ type: "radio", value: "daily", checked: true }),
        field({ type: "search", value: "kyi" }, ".sm-combobox__panel"),
        field({ type: "time", value: "18:00" }, "[data-overrides]"),
    ];
    assert.deepEqual(fieldValues(form, "[data-overrides]"), ["Primary", true]);
    assert.deepEqual(fieldValues(form), ["Primary", true, "18:00"]);
});
