// A link carrying data-switch-org opens in that organization: the click
// switches the session's active organization, then follows the link. Opening
// the page switches nothing.

export const headers = { "X-Requested-With": "uptimepage" };

export function fail(message) {
    const result = document.querySelector("[data-action-result]");
    result.textContent = message;
    result.classList.add("flash-text--bad");
}

export function switchOrgOnClick() {
    const link = document.querySelector("[data-switch-org]");
    if (!link) return;
    link.addEventListener("click", async function (ev) {
        ev.preventDefault();
        try {
            const r = await fetch("/api/v1/me/active-org", {
                method: "POST",
                headers: { ...headers, "Content-Type": "application/json" },
                body: JSON.stringify({ org_id: link.dataset.switchOrg }),
            });
            if (r.status === 204) {
                window.location.href = link.href;
                return;
            }
            fail("Could not open it in that organization: HTTP " + r.status);
        } catch (err) {
            fail("Could not open it in that organization: " + err.message);
        }
    });
}
