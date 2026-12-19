// Progressive enhancement for Kanban drag-and-drop and drawer dismissal.
// Kept in a same-origin static module so zero inline handlers are required.
(() => {
  let draggedCard = null;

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
