// Progressive enhancement for the built-in Reports app (#1868): closing the
// drawer, asking the dashboard to open things, theme and locale, and keeping
// sections folded across refreshes. No inline event handlers.
(() => {
  // What the dashboard's bridge accepts (`validateBridgeMessage`).
  const OPEN_TARGETS = new Set(["card", "duty_template", "link"]);
  const MAX_ID_LENGTH = 512;
  const MAX_PARAMS = 32;
  const MAX_PARAM_LENGTH = 1024;
  const foldState = new Map();

  // The dashboard embeds this page without a referrer, so its origin comes from
  // the context message it sends once the page has loaded. Only the embedding
  // window can be its source, and `frame-ancestors` decides who may embed.
  let dashboardOrigin = null;

  const hasControlCharacters = (text) => /\p{Cc}/u.test(text);

  /** Returns why the dashboard was not asked, or null when it was. */
  function askDashboard(target, id, params) {
    if (globalThis.parent === globalThis.self) {
      return "Open Reports inside Aidash to use this.";
    }
    if (dashboardOrigin === null) {
      return "Aidash has not connected to this page yet. Try again in a moment.";
    }
    const entries = Object.entries(params);
    const allowed =
      OPEN_TARGETS.has(target) &&
      id !== "" &&
      id.length <= MAX_ID_LENGTH &&
      !hasControlCharacters(id) &&
      (target === "link"
        ? id.startsWith("/") && !id.startsWith("//") && !id.includes("\\")
        : /^[A-Za-z0-9._-]+$/.test(id)) &&
      entries.length <= MAX_PARAMS &&
      entries.every(
        ([key, value]) =>
          key !== "settings" &&
          typeof value === "string" &&
          value.length <= MAX_PARAM_LENGTH &&
          !hasControlCharacters(value),
      );
    if (!allowed) return "This cannot be opened from here.";
    globalThis.parent.postMessage(
      { type: "aidash:open", target, id, params },
      dashboardOrigin,
    );
    return null;
  }

  function showNotice(message) {
    const notice = document.getElementById("app-notice");
    if (!notice) return;
    notice.textContent = message ?? "";
    notice.hidden = !message;
  }

  function closeDrawer() {
    document.getElementById("drawer-slot")?.replaceChildren();
  }

  document.addEventListener(
    "toggle",
    (event) => {
      const id = event.target.dataset?.sectionId;
      if (id) foldState.set(id, event.target.open);
    },
    true,
  );

  document.addEventListener("htmx:afterSwap", (event) => {
    for (const details of event.target.querySelectorAll(
      "details[data-section-id]",
    )) {
      const { sectionId } = details.dataset;
      if (foldState.has(sectionId)) details.open = foldState.get(sectionId);
    }
  });

  // A saved form is done with; a refused one stays, with what was typed.
  document.addEventListener("htmx:afterRequest", (event) => {
    const { elt, successful } = event.detail ?? {};
    if (
      successful &&
      elt?.matches?.("[hx-post]") &&
      elt.closest("#drawer-slot")
    ) {
      closeDrawer();
    }
  });

  document.addEventListener("click", (event) => {
    if (event.target.closest("[data-drawer-close]")) {
      closeDrawer();
      return;
    }
    const button = event.target.closest("[data-open-target]");
    if (!button) return;
    const { openTarget, openId, openParams } = button.dataset;
    showNotice(
      askDashboard(openTarget, openId, JSON.parse(openParams || "{}")),
    );
  });

  document.addEventListener("keydown", (event) => {
    if (event.key === "Escape") closeDrawer();
  });

  globalThis.addEventListener("message", (event) => {
    if (
      globalThis.parent === globalThis.self ||
      event.source !== globalThis.parent ||
      !/^https?:\/\//.test(event.origin)
    ) {
      return;
    }
    const data = event.data;
    if (data?.type !== "aidash:context") return;
    dashboardOrigin = event.origin;
    showNotice(null);
    if (data.theme === "dark" || data.theme === "light") {
      document.documentElement.setAttribute("data-theme", data.theme);
    }
    if (typeof data.locale === "string" && data.locale.trim()) {
      document.documentElement.setAttribute("lang", data.locale.trim());
    }
  });
})();
