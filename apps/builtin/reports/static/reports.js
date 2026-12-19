// Progressive enhancement for the built-in Reports app (#1868).
// Zero inline event handlers; handles drawer dismissal, bridge `aidash:open`
// requests (including `duty_template` targeting the Tenant's default Node),
// theme/locale context sync, and section fold state preservation across SSE refreshes.
(() => {
  const ALLOWED_OPEN_TARGETS = new Set([
    "card",
    "run",
    "drive_version",
    "duty_template",
  ]);
  const FORBIDDEN_PARAM_KEYS = new Set([
    "__proto__",
    "constructor",
    "prototype",
    "settings",
  ]);
  const foldState = new Map();

  function resolveParentOrigin() {
    if (!document.referrer) return null;
    try {
      const refUrl = new URL(document.referrer);
      if (refUrl.protocol === "https:" || refUrl.protocol === "http:") {
        return refUrl.origin;
      }
    } catch {
      return null;
    }
    return null;
  }

  function emitOpenBridge(target, id, params) {
    if (!ALLOWED_OPEN_TARGETS.has(target)) return false;
    const cleanId = typeof id === "string" ? id.trim() : "";
    if (!cleanId || cleanId.startsWith("//")) return false;
    if (/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(cleanId)) return false;

    const payload = {
      type: "aidash:open",
      target,
      id: cleanId,
    };

    if (params && typeof params === "object") {
      const cleanParams = {};
      for (const [key, value] of Object.entries(params)) {
        if (FORBIDDEN_PARAM_KEYS.has(key)) continue;
        if (
          typeof value === "string" &&
          value.length > 0 &&
          value.length <= 1024
        ) {
          cleanParams[key] = value;
        }
      }
      if (Object.keys(cleanParams).length > 0) {
        payload.params = cleanParams;
      }
    }

    if (window.parent && window.parent !== window) {
      const targetOrigin = resolveParentOrigin();
      if (targetOrigin) {
        window.parent.postMessage(payload, targetOrigin);
        return true;
      }
    }
    return false;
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
      if (!id) return;
      foldState.set(id, el.open);
    },
    true,
  );

  document.body?.addEventListener?.("htmx:afterSwap", (event) => {
    applyStoredFoldState(event.target);
  });

  document.addEventListener("click", (event) => {
    const close = event.target.closest("[data-drawer-close]");
    if (close) {
      const slot = document.getElementById("drawer-slot");
      if (slot) slot.innerHTML = "";
      return;
    }

    const trigger = event.target.closest("[data-open-target]");
    if (!trigger) return;
    const target = trigger.getAttribute("data-open-target") || "";
    const id = trigger.getAttribute("data-open-id") || "";
    const params = {};
    const node = trigger.getAttribute("data-open-node");
    if (node) params.node = node;
    const scope = trigger.getAttribute("data-open-scope");
    if (scope) params.scope = scope;
    const batchMinutes = trigger.getAttribute("data-open-batch-minutes");
    if (batchMinutes) params.batch_minutes = batchMinutes;
    const indicatorId = trigger.getAttribute("data-open-indicator");
    if (indicatorId) params.indicator_id = indicatorId;

    if (emitOpenBridge(target, id, params)) {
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

  window.addEventListener("message", (event) => {
    const expectedOrigin = resolveParentOrigin();
    if (!expectedOrigin || event.origin !== expectedOrigin) return;
    const data = event.data;
    if (!data || typeof data !== "object") return;
    if (data.type !== "aidash:context") return;
    if (data.theme === "dark" || data.theme === "light") {
      document.documentElement.setAttribute("data-theme", data.theme);
    }
    if (typeof data.locale === "string" && data.locale.trim().length > 0) {
      document.documentElement.setAttribute("lang", data.locale.trim());
    }
  });
})();
