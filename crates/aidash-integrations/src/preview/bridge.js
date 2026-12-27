(() => {
  "use strict";
  const ALLOWED_ORIGIN = __ALLOWED_ORIGIN__;
  const EVENTS_URL = "/_aidash/events";
  const NAMED_EVENTS = __NAMED_EVENTS__;
  const HIDDEN_CLOSE_MS = 5 * 60 * 1000;
  const state = { theme: null, locale: null, node: null, placementId: null };
  let eventSource = null;
  let hiddenTimer = null;
  let seenReady = false;

  function closeEvents() {
    if (hiddenTimer !== null) {
      window.clearTimeout(hiddenTimer);
      hiddenTimer = null;
    }
    if (eventSource !== null) {
      eventSource.close();
      eventSource = null;
    }
  }

  function dispatchHtmxEvent(eventName, detail) {
    const target = document.body || document.documentElement;
    if (!target) return;
    if (window.htmx && typeof window.htmx.trigger === "function") {
      window.htmx.trigger(target, eventName, detail);
    } else {
      target.dispatchEvent(
        new CustomEvent(eventName, { bubbles: true, detail }),
      );
    }
  }

  function connectEvents() {
    if (eventSource !== null || typeof EventSource !== "function") return;
    const source = new EventSource(EVENTS_URL);
    eventSource = source;
    const relay = (event) => {
      const detail = {
        event: event.type,
        data: event.data,
        lastEventId: event.lastEventId || "",
      };
      window.dispatchEvent(new CustomEvent("aidash:event", { detail }));
      if (event.type === "ready") {
        // Reconnections create a fresh server Position; invalidate so changes
        // committed while disconnected are fetched.
        if (seenReady) {
          dispatchHtmxEvent("aidash:data_change", {
            ...detail,
            event: "data_change",
            reconnected: true,
          });
        }
        seenReady = true;
        return;
      }
      if (event.type !== "message") {
        dispatchHtmxEvent("aidash:" + event.type, detail);
      }
    };
    source.addEventListener("ready", relay);
    source.addEventListener("message", relay);
    for (const eventName of NAMED_EVENTS) {
      source.addEventListener(eventName, relay);
    }
  }

  window.addEventListener("message", (event) => {
    if (event.origin !== ALLOWED_ORIGIN || event.source !== window.parent)
      return;
    const data = event.data;
    if (!data || typeof data !== "object" || data.type !== "aidash:context")
      return;
    if (data.theme === "dark" || data.theme === "light") {
      state.theme = data.theme;
      document.documentElement.setAttribute("data-theme", data.theme);
    }
    if (typeof data.locale === "string") {
      state.locale = data.locale;
      document.documentElement.setAttribute("lang", data.locale);
    }
    if (typeof data.node === "string") {
      state.node = data.node;
    }
    if (typeof data.placementId === "string") {
      state.placementId = data.placementId;
    }
    window.dispatchEvent(
      new CustomEvent("aidash:context", {
        detail: {
          theme: state.theme,
          locale: state.locale,
          node: state.node,
          placementId: state.placementId,
        },
      }),
    );
  });

  function navigate(path) {
    if (
      typeof path !== "string" ||
      !path.startsWith("/") ||
      path.startsWith("//")
    )
      return;
    window.parent.postMessage(
      { type: "aidash:navigate", path },
      ALLOWED_ORIGIN,
    );
  }

  function open(target, id, params) {
    if (typeof target !== "string" || typeof id !== "string" || !id) return;
    const message = { type: "aidash:open", target, id };
    if (params && typeof params === "object") message.params = { ...params };
    window.parent.postMessage(message, ALLOWED_ORIGIN);
  }

  window.addEventListener("popstate", () => {
    navigate(
      window.location.pathname + window.location.search + window.location.hash,
    );
  });

  document.addEventListener("visibilitychange", () => {
    if (document.hidden === true) {
      if (hiddenTimer === null) {
        hiddenTimer = window.setTimeout(closeEvents, HIDDEN_CLOSE_MS);
      }
    } else {
      if (hiddenTimer !== null) {
        window.clearTimeout(hiddenTimer);
        hiddenTimer = null;
      }
      connectEvents();
    }
  });

  window.addEventListener("pagehide", closeEvents);

  window.aidashBridge = Object.freeze({
    getContext: () => ({
      theme: state.theme,
      locale: state.locale,
      node: state.node,
      placementId: state.placementId,
    }),
    navigate,
    open,
    connectEvents,
    closeEvents,
  });

  // What pages ask for with attributes, so that an app needs no script of its own.
  const TEXT = {
    en: {
      outside: "Open this app inside Aidash to use this.",
      cannotOpen: "This cannot be opened from here.",
      unreachable:
        "That did not go through: Aidash could not be reached. Nothing is known to have changed.",
      retry: "Reload",
    },
    ja: {
      outside: "この操作は Aidash の中でアプリを開くと使えます。",
      cannotOpen: "ここからは開けません。",
      unreachable: "Aidash に接続できず、処理を確認できませんでした。",
      retry: "再読み込み",
    },
  };
  const text = (key) =>
    (document.documentElement.lang.toLowerCase().startsWith("ja")
      ? TEXT.ja
      : TEXT.en)[key];

  // Says it in `[data-aidash-notice]`, in the open dialog first: it covers the page's own.
  let notice = null;
  function clearNotice() {
    notice?.replaceChildren();
    notice = null;
  }
  function say(key, reload) {
    clearNotice();
    notice =
      document.querySelector("dialog[open] [data-aidash-notice]") ??
      document.querySelector("[data-aidash-notice]");
    if (!notice) return;
    const said = document.createElement("span");
    said.setAttribute("role", "alert");
    said.textContent = text(key);
    notice.append(said);
    if (!reload || notice.closest("dialog")) return;
    const button = document.createElement("button");
    button.type = "button";
    button.textContent = text("retry");
    button.addEventListener("click", () => window.location.reload());
    notice.append(" ", button);
  }

  // `data-open-target`, `data-open-id` and `data-open-params` (a JSON object).
  document.addEventListener("click", (event) => {
    const trigger = event.target.closest?.("[data-open-target]");
    if (!trigger) return;
    event.preventDefault();
    clearNotice();
    if (window.parent === window) return say("outside");
    const { openTarget, openId, openParams } = trigger.dataset;
    let params;
    try {
      params = JSON.parse(openParams || "{}");
    } catch {
      return say("cannotOpen");
    }
    open(openTarget, openId, params);
  });

  // `<details data-section-id>` stays as the viewer left it when htmx replaces
  // it. With `data-fold="narrow"` it starts closed on a narrow screen.
  const folds = new Map();
  function applyFolds(root) {
    const narrow = window.matchMedia("(max-width: 640px)").matches;
    for (const details of root.querySelectorAll("details[data-section-id]")) {
      const { sectionId, fold } = details.dataset;
      if (folds.has(sectionId)) details.open = folds.get(sectionId);
      else if (narrow && fold === "narrow") details.open = false;
    }
  }
  document.addEventListener(
    "toggle",
    (event) => {
      const id = event.target.dataset?.sectionId;
      if (id) folds.set(id, event.target.open);
    },
    true,
  );
  document.addEventListener("htmx:afterSwap", (event) =>
    applyFolds(event.target),
  );
  applyFolds(document);

  // A dialog gives the keyboard back to the button that opened it. When that
  // button sat in a popover, it is gone by then: the popover's own button gets it.
  let openedFrom = null;
  document.addEventListener(
    "click",
    (event) => {
      const button = event.target.closest?.('[command="show-modal"]');
      if (button) openedFrom = button.closest("[popover]")?.id ?? null;
    },
    true,
  );
  document.addEventListener(
    "close",
    (event) => {
      if (event.target.localName !== "dialog" || !openedFrom) return;
      const from = `[popovertarget="${CSS.escape(openedFrom)}"]`;
      openedFrom = null;
      const { activeElement, body } = document;
      if (activeElement === body || event.target.contains(activeElement))
        document.querySelector(from)?.focus();
    },
    true,
  );

  // `HX-Trigger: aidash:close` on the answer to a form closes the dialog it is in.
  document.addEventListener("aidash:close", (event) => {
    event.target.closest?.("dialog")?.close();
  });

  // A request that got no answer. A dialog whose content never came has nothing to show.
  function unreachable(event) {
    const { requestConfig, target } = event.detail;
    if (requestConfig?.verb === "get") target?.closest?.("dialog")?.close();
    say("unreachable", true);
  }
  document.addEventListener("htmx:sendError", unreachable);
  document.addEventListener("htmx:timeout", unreachable);
  document.addEventListener("htmx:beforeOnLoad", clearNotice);

  if (document.hidden !== true) {
    connectEvents();
  }
})();
