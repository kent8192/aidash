// Progressive enhancement for Aidash HTMX Tenant Apps.
// Zero inline event handlers; handles drawer dismissal, opening dashboard pages
// through the bridge, and `<details>` fold state.
(() => {
  const foldState = new Map();

  // `/_aidash/bridge.js` knows the dashboard and sets the theme and the language
  // it asks for. In a tab of its own a page has no dashboard to open things in.
  function openInDashboard(target, id, params) {
    if (!window.aidashBridge || window.parent === window) return false;
    if (!target || !id) return false;
    window.aidashBridge.open(target, id, params);
    return true;
  }

  function applyStoredFoldState(root) {
    const scope = root && root.querySelectorAll ? root : document;
    for (const details of scope.querySelectorAll("details[data-section-id]")) {
      const id = details.getAttribute("data-section-id");
      if (!id || !foldState.has(id)) continue;
      details.open = foldState.get(id);
    }
  }

  document.addEventListener(
    "toggle",
    (event) => {
      const el = event.target;
      if (!(el instanceof HTMLDetailsElement)) return;
      const id = el.getAttribute("data-section-id");
      if (id) foldState.set(id, el.open);
    },
    true,
  );

  document.body?.addEventListener?.("htmx:afterSwap", (event) => {
    applyStoredFoldState(event.target);
  });

  document.addEventListener("click", (event) => {
    if (event.target.closest("[data-drawer-close]")) {
      const slot = document.getElementById("drawer-slot");
      if (slot) slot.innerHTML = "";
      return;
    }

    const trigger = event.target.closest("[data-open-target]");
    if (!trigger) return;
    const target = trigger.getAttribute("data-open-target") || "";
    const id = trigger.getAttribute("data-open-id") || "";
    const params = {};
    for (const attr of trigger.attributes) {
      if (!attr.name.startsWith("data-open-param-")) continue;
      const key = attr.name.slice("data-open-param-".length);
      if (key && attr.value) params[key] = attr.value;
    }
    if (openInDashboard(target, id, params)) {
      event.preventDefault();
    }
  });

  document.addEventListener("keydown", (event) => {
    if (event.key !== "Escape") return;
    const slot = document.getElementById("drawer-slot");
    if (slot && slot.innerHTML.trim() !== "") {
      slot.innerHTML = "";
    }
  });
})();
