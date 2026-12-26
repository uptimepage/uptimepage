// Asks before the page is left while `unsaved()` holds. A link inside `form`,
// such as cancel or back, is a deliberate exit and is not asked about; one
// that opens another tab or a mail, or jumps within the page, leaves nothing.
export function guardUnsaved(form, unsaved) {
    let leaving = false;
    form.addEventListener("click", (evt) => {
        const link = evt.target.closest("a[href]");
        if (!link || link.target === "_blank" || link.getAttribute("href").startsWith("#")) return;
        if (!link.protocol.startsWith("http")) return;
        if (evt.defaultPrevented || evt.metaKey || evt.ctrlKey || evt.shiftKey) return;
        leaving = true;
    });
    window.addEventListener("beforeunload", (evt) => {
        // Good for one exit: Back can bring the page here again, edits and all.
        const deliberate = leaving;
        leaving = false;
        if (deliberate || !unsaved()) return;
        evt.preventDefault();
        evt.returnValue = "";
    });
}

// A picker's own search and time fields hold nothing the form saves.
const PICKERS = ".sm-combobox__panel, .sm-datetime__panel";

// What every field of `form` holds, in page order, so a row added, removed or
// moved reads as a change too. Fields inside `except` are left out.
export function fieldValues(form, except) {
    const skip = except ? `${PICKERS}, ${except}` : PICKERS;
    return Array.from(form.querySelectorAll("input, select, textarea"))
        .filter((f) => !f.closest(skip))
        .map((f) => (f.type === "checkbox" || f.type === "radio" ? f.checked : f.value));
}
