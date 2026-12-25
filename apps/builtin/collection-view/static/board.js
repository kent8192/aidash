// Progressive enhancement for Kanban drag-and-drop and drawer dismissal.
// Kept in a same-origin static module so zero inline handlers are required.
(() => {
  let draggedCard = null;

  /** The instant a local `YYYY-MM-DDTHH:MM[:SS]` names, or null when it names
   * none. The first of two is what `Date` gives by definition. */
  function instantOf(local) {
    const date = new Date(local);
    if (Number.isNaN(date.getTime())) return null;
    const [, hour, minute] = /T(\d{2}):(\d{2})/.exec(local) ?? [];
    return date.getHours() === Number(hour) &&
      date.getMinutes() === Number(minute)
      ? date.toISOString()
      : null;
  }

  document.addEventListener("dragstart", (event) => {
    const card = event.target.closest("[data-board-card]");
    if (!card) return;
    draggedCard = card;
    card.classList.add("cv-dragging");
    if (event.dataTransfer) {
      event.dataTransfer.effectAllowed = "move";
      event.dataTransfer.setData("text/plain", card.dataset.boardCard || "");
    }
  });

  document.addEventListener("dragend", () => {
    if (draggedCard) {
      draggedCard.classList.remove("cv-dragging");
      draggedCard = null;
    }
    for (const col of document.querySelectorAll(".cv-drop-active")) {
      col.classList.remove("cv-drop-active");
    }
  });

  document.addEventListener("dragover", (event) => {
    const col = event.target.closest("[data-board-column]");
    if (!col || !draggedCard) return;
    event.preventDefault();
    if (event.dataTransfer) {
      event.dataTransfer.dropEffect = "move";
    }
    col.classList.add("cv-drop-active");
  });

  document.addEventListener("dragleave", (event) => {
    const col = event.target.closest("[data-board-column]");
    if (!col) return;
    if (!col.contains(event.relatedTarget)) {
      col.classList.remove("cv-drop-active");
    }
  });

  document.addEventListener("drop", (event) => {
    const col = event.target.closest("[data-board-column]");
    if (!col || !draggedCard) return;
    event.preventDefault();
    col.classList.remove("cv-drop-active");

    const targetColumn = col.dataset.boardColumn ?? "";
    const sourceColumn =
      draggedCard.closest("[data-board-column]")?.dataset.boardColumn ?? "";
    if (targetColumn === sourceColumn) return;

    const form = draggedCard.querySelector("form[data-move-form]");
    if (!form) return;
    const select = form.querySelector('[name="column"]');
    if (!select) return;
    select.value = targetColumn;
    if (typeof form.requestSubmit === "function") {
      form.requestSubmit();
    } else {
      form.dispatchEvent(
        new Event("submit", { bubbles: true, cancelable: true }),
      );
    }
  });

  document.addEventListener("htmx:configRequest", (event) => {
    const request = event.detail;
    // A form shows no Records, and a refresh would clear what is typed in it.
    if (
      request.triggeringEvent?.type.startsWith("sse:") &&
      document.querySelector('[data-view="form"]')
    ) {
      event.preventDefault();
      return;
    }
    // A plain `/view` means what is shown now: a refresh stays on its page.
    if (request.path === "/view") {
      const main = document.getElementById("app-content");
      const shown = main?.querySelector("[data-offset]") ?? main;
      const offset = Number(shown?.dataset.offset ?? 0);
      if (offset > 0) request.path = `/view?offset=${offset}`;
    }
    // A date picker gives the viewer's local time without a zone, and only the
    // browser knows the zone. What the viewer did not edit stays as it was shown.
    // An hour that the clocks skip names no instant, so it is refused before
    // anything is sent. Of an hour that comes twice the first one is meant.
    if (!(request.elt instanceof HTMLFormElement)) return;
    for (const input of request.elt.querySelectorAll(
      'input[type="datetime-local"]',
    )) {
      const shown = request.parameters[`o:${input.name.slice(2)}`];
      if (input.value === "" || input.value === shown) continue;
      const instant = instantOf(input.value);
      if (instant === null) {
        input.setCustomValidity(
          "This time does not exist: the clocks go forward then. Choose another time.",
        );
        input.reportValidity();
        event.preventDefault();
        return;
      }
      request.parameters[input.name] = instant;
    }
  });

  // A refused time must not keep the form from being sent once it is changed.
  document.addEventListener("input", (event) => {
    if (event.target.type === "datetime-local")
      event.target.setCustomValidity("");
  });

  document.addEventListener("click", (event) => {
    const close = event.target.closest("[data-drawer-close]");
    if (!close) return;
    const slot = document.getElementById("drawer-slot");
    if (slot) slot.innerHTML = "";
  });

  document.addEventListener("keydown", (event) => {
    if (event.key !== "Escape") return;
    const slot = document.getElementById("drawer-slot");
    if (slot && slot.innerHTML.trim() !== "") {
      slot.innerHTML = "";
    }
  });
})();
