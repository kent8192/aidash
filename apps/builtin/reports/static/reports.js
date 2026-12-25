// Progressive enhancement for the built-in Reports app (#1868): menus and the
// drawer, asking the dashboard to open things, theme and locale, keeping
// sections folded across refreshes, and saying so when the page cannot load.
// No inline event handlers.
(() => {
  // What the dashboard's bridge accepts (`validateBridgeMessage`, #1658).
  const OPEN_TARGETS = new Set([
    "card",
    "run",
    "drive_version",
    "duty_template",
    "duty",
    "catalog_request",
  ]);
  const MAX_ID_LENGTH = 512;
  const MAX_PARAMS = 32;
  const MAX_PARAM_LENGTH = 1024;
  // Sections that start folded on a narrow screen, where the first screen is
  // for what waits, the KGIs and what stopped.
  const NARROW_FOLDS = new Set([
    "duty_finished_tasks",
    "goal_judgments",
    "spend",
    "duties_without_kgi",
  ]);
  const NARROW = "(max-width: 640px)";
  const FOCUSABLE =
    'a[href], button:not([disabled]), input:not([disabled]):not([type="hidden"]), select:not([disabled]), textarea:not([disabled]), summary, [tabindex]:not([tabindex="-1"])';
  const foldState = new Map();

  const TEXT = {
    en: {
      loading: "Building your Report…",
      outside: "Open Reports inside Aidash to use this.",
      notConnected:
        "Aidash has not connected to this page yet. Try again in a moment.",
      cannotOpen: "This cannot be opened from here.",
      failedTitle: "The Report could not be built",
      failedBody:
        "Nothing was changed. Check your connection and try again; if it keeps failing, tell an administrator.",
      retry: "Try again",
      updated: "Report updated.",
      requestFailed: "That did not go through. Nothing was changed. Try again.",
    },
    ja: {
      loading: "レポートを作成しています…",
      outside: "この操作は Aidash の中でレポートを開くと使えます。",
      notConnected:
        "Aidash とまだ接続できていません。少し待ってからもう一度お試しください。",
      cannotOpen: "ここからは開けません。",
      failedTitle: "レポートを作成できませんでした",
      failedBody:
        "何も変更されていません。接続を確認して、もう一度お試しください。続く場合は管理者に知らせてください。",
      retry: "もう一度試す",
      updated: "レポートを更新しました。",
      requestFailed:
        "処理できませんでした。何も変更されていません。もう一度お試しください。",
    },
  };

  function text(key) {
    const lang =
      document.querySelector(".rp-root")?.getAttribute("lang") ||
      document.documentElement.getAttribute("lang") ||
      "en";
    return (lang.toLowerCase().startsWith("ja") ? TEXT.ja : TEXT.en)[key];
  }

  // The dashboard embeds this page without a referrer, so its origin comes from
  // the context message it sends once the page has loaded. Only the embedding
  // window can be its source, and `frame-ancestors` decides who may embed.
  let dashboardOrigin = null;

  const hasControlCharacters = (value) => /\p{Cc}/u.test(value);

  /** Returns why the dashboard was not asked, or null when it was. */
  function askDashboard(target, id, params) {
    if (globalThis.parent === globalThis.self) return text("outside");
    if (dashboardOrigin === null) return text("notConnected");
    const entries = Object.entries(params);
    const allowed =
      OPEN_TARGETS.has(target) &&
      id !== "" &&
      id.length <= MAX_ID_LENGTH &&
      !hasControlCharacters(id) &&
      /^[A-Za-z0-9._-]+$/.test(id) &&
      entries.length <= MAX_PARAMS &&
      entries.every(
        ([key, value]) =>
          key !== "settings" &&
          typeof value === "string" &&
          value.length <= MAX_PARAM_LENGTH &&
          !hasControlCharacters(value),
      );
    if (!allowed) return text("cannotOpen");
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

  function announce(message) {
    const status = document.getElementById("app-status");
    if (status) status.textContent = message;
  }

  // --- Drawer: focus goes in, stays in, and returns to what opened it. ---

  let drawerOpener = null;
  const drawerSlot = () => document.getElementById("drawer-slot");
  const drawer = () => drawerSlot()?.querySelector(".rp-drawer") ?? null;

  function closeDrawer() {
    if (!drawer()) return;
    drawerSlot().replaceChildren();
    if (drawerOpener?.isConnected) drawerOpener.focus();
    drawerOpener = null;
  }

  /** Shows only the fields that apply to what is chosen. */
  function applyConditions(root) {
    for (const dependent of root.querySelectorAll("[data-show-field]")) {
      const form = dependent.closest("form");
      if (!form) continue;
      const controls = form.querySelectorAll(
        `[name="${dependent.dataset.showField}"]`,
      );
      const chosen = [...controls].flatMap((control) =>
        control.type === "radio" || control.type === "checkbox"
          ? control.checked
            ? [control.value]
            : []
          : [control.value],
      );
      const shown = dependent.dataset.showValues
        .split(",")
        .some((value) => chosen.includes(value));
      dependent.hidden = !shown;
    }
  }

  function closeMenus(except = null) {
    for (const open of document.querySelectorAll(".rp-menu[open]")) {
      if (open !== except) open.open = false;
    }
  }

  function applyFolds(root) {
    const narrow = globalThis.matchMedia?.(NARROW).matches;
    for (const details of root.querySelectorAll("details[data-section-id]")) {
      const { sectionId } = details.dataset;
      if (foldState.has(sectionId)) details.open = foldState.get(sectionId);
      else if (narrow && NARROW_FOLDS.has(sectionId)) details.open = false;
    }
  }

  function showFailure() {
    const content = document.getElementById("app-content");
    if (!content || content.querySelector("[data-section-id]")) {
      showNotice(text("requestFailed"));
      return;
    }
    const panel = document.createElement("section");
    panel.className = "rp-failure";
    panel.setAttribute("role", "alert");
    const title = document.createElement("h2");
    title.textContent = text("failedTitle");
    const body = document.createElement("p");
    body.className = "rp-note";
    body.textContent = text("failedBody");
    const server = content.querySelector(".rp-alert")?.textContent?.trim();
    const retry = document.createElement("button");
    retry.type = "button";
    retry.className = "rp-btn rp-btn-primary";
    retry.dataset.retry = "true";
    retry.textContent = text("retry");
    panel.append(title, body);
    if (server) {
      const detail = document.createElement("p");
      detail.className = "rp-note rp-mono";
      detail.textContent = server;
      panel.append(detail);
    }
    panel.append(retry);
    content.replaceChildren(panel);
    content.removeAttribute("aria-busy");
  }

  document.addEventListener(
    "toggle",
    (event) => {
      const id = event.target.dataset?.sectionId;
      if (id) foldState.set(id, event.target.open);
      if (event.target.matches?.(".rp-menu") && event.target.open) {
        closeMenus(event.target);
      }
    },
    true,
  );

  document.addEventListener("htmx:beforeRequest", (event) => {
    const { elt } = event.detail ?? {};
    if (
      elt?.closest?.("#drawer-slot") === null &&
      elt.matches?.("[hx-get^='/forms/']")
    ) {
      drawerOpener = elt.closest(".rp-menu")?.querySelector("summary") ?? elt;
    }
    if (elt?.dataset?.busyLabel) elt.setAttribute("aria-busy", "true");
  });

  document.addEventListener("htmx:afterSwap", (event) => {
    const target = event.target;
    if (target.id === "drawer-slot") {
      const opened = drawer();
      if (!opened) return;
      closeMenus();
      applyConditions(opened);
      (
        opened.querySelector(
          "form input:not([type='hidden']):not([disabled]), form select:not([disabled])",
        ) ?? opened
      ).focus();
      return;
    }
    if (target.id !== "app-content") return;
    target.removeAttribute("aria-busy");
    // A refusal that leaves no Report on the screen is a failure to say so.
    if (!target.querySelector("[data-section-id]")) {
      showFailure();
      return;
    }
    applyFolds(target);
    if (target.querySelector("[data-section-id]")) {
      showNotice(null);
      announce(
        target.querySelector(".rp-alert")?.textContent?.trim() ||
          text("updated"),
      );
    }
  });

  /** Repeats a refusal inside the open form, which covers the page's own. */
  function explainRefusal(form, html) {
    form.querySelector(":scope > .rp-alert")?.remove();
    const alert = new DOMParser()
      .parseFromString(html, "text/html")
      .querySelector(".rp-alert");
    if (alert) form.prepend(document.adoptNode(alert));
  }

  // A saved form is done with; a refused one stays, with what was typed.
  // htmx calls a refusal the page asked it to swap in successful too.
  document.addEventListener("htmx:afterRequest", (event) => {
    const { elt, xhr } = event.detail ?? {};
    elt?.removeAttribute?.("aria-busy");
    if (!elt?.matches?.("[hx-post]") || !elt.closest("#drawer-slot")) return;
    if (xhr?.status >= 200 && xhr.status < 300) closeDrawer();
    else if (xhr?.responseText) {
      explainRefusal(elt.closest("form") ?? elt, xhr.responseText);
    }
  });

  document.addEventListener("htmx:sendError", showFailure);
  document.addEventListener("htmx:timeout", showFailure);

  document.addEventListener("change", (event) => {
    const form = event.target.closest?.("#drawer-slot form");
    if (form) applyConditions(form);
  });

  document.addEventListener("click", (event) => {
    const target = event.target;
    if (target.closest("[data-retry]")) {
      globalThis.location.reload();
      return;
    }
    const closer = target.closest("[data-drawer-close]");
    if (
      closer &&
      (closer.dataset.drawerClose !== "backdrop" || target === closer)
    ) {
      closeDrawer();
      return;
    }
    // A link inside the page opens the section it points into.
    const link = target.closest('a[href^="#"]');
    if (link) {
      const goal = document.getElementById(link.getAttribute("href").slice(1));
      const section = goal?.matches(".rp-anchor")
        ? goal.nextElementSibling
        : goal?.closest("details[data-section-id]");
      if (section?.matches?.("details")) section.open = true;
      if (goal?.matches(".rp-card")) goal.focus({ preventScroll: true });
    }
    if (!target.closest(".rp-menu")) closeMenus();
    else if (target.closest(".rp-menu-list .rp-btn:not(summary)")) closeMenus();
    const button = target.closest("[data-open-target]");
    if (!button) return;
    const { openTarget, openId, openParams } = button.dataset;
    let params = {};
    try {
      params = JSON.parse(openParams || "{}");
    } catch {
      showNotice(text("cannotOpen"));
      return;
    }
    showNotice(askDashboard(openTarget, openId, params));
  });

  document.addEventListener("keydown", (event) => {
    if (event.key === "Escape") {
      const menu = document.querySelector(".rp-menu[open]");
      if (menu) {
        menu.open = false;
        menu.querySelector("summary")?.focus();
        return;
      }
      closeDrawer();
      return;
    }
    if (event.key !== "Tab") return;
    const open = drawer();
    if (!open) return;
    const stops = [...open.querySelectorAll(FOCUSABLE)].filter(
      (el) => el.offsetParent !== null,
    );
    if (stops.length === 0) return;
    const first = stops[0];
    const last = stops[stops.length - 1];
    if (!open.contains(document.activeElement)) {
      event.preventDefault();
      first.focus();
    } else if (event.shiftKey && document.activeElement === first) {
      event.preventDefault();
      last.focus();
    } else if (!event.shiftKey && document.activeElement === last) {
      event.preventDefault();
      first.focus();
    }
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

  // Before the dashboard says which language, the browser's is the best guess.
  if ((navigator.language || "").toLowerCase().startsWith("ja")) {
    document.documentElement.setAttribute("lang", "ja");
  }
  const caption = document.querySelector(".rp-skeleton-caption");
  if (caption) caption.textContent = text("loading");
})();
