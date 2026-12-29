/** The small parts every section of the Report is built from. */

import type { Messages } from "../domain/i18n.ts";
import type { DutyItem, ViewerContext } from "../domain/logic.ts";
import { attrs, html, raw, SafeHtml } from "../lib/html.ts";

/** No markup. */
export const NOTHING = raw("");

const ICON_PATHS = {
  check: html`<path d="M3 8.6l3.2 3.2L13 4.8" />`,
  alert: html`<path d="M8 2.3l6.2 10.9H1.8z" /><path d="M8 6.6v3M8 11.4v.3" />`,
  stop: html`<circle cx="8" cy="8" r="6" /><path d="M5.4 8h5.2" />`,
  clock: html`<circle cx="8" cy="8" r="6" /><path d="M8 4.8V8l2.3 1.4" />`,
  more: html`<circle cx="3.5" cy="8" r="1.1" /><circle
      cx="8"
      cy="8"
      r="1.1"
    /><circle cx="12.5" cy="8" r="1.1" />`,
  refresh: html`<path d="M13 8a5 5 0 1 1-1.5-3.6" /><path
      d="M13.2 2.8v2.8h-2.8"
    />`,
  bell: html`<path d="M4 11V7.4a4 4 0 0 1 8 0V11l1.1 1.6H2.9z" /><path
      d="M6.8 14.4h2.4"
    />`,
  info: html`<circle cx="8" cy="8" r="6" /><path d="M8 7.4v3.4M8 5.1v.3" />`,
  dot: html`<circle cx="8" cy="8" r="2.4" />`,
} as const;

export function icon(name: keyof typeof ICON_PATHS): SafeHtml {
  return html`<svg
    class="rp-icon"
    viewBox="0 0 16 16"
    aria-hidden="true"
    focusable="false"
  >
    ${ICON_PATHS[name]}
  </svg>`;
}

export type Tone = "ok" | "warn" | "bad" | "muted";

const TONE_ICONS: Record<Tone, keyof typeof ICON_PATHS> = {
  ok: "check",
  warn: "alert",
  bad: "stop",
  muted: "dot",
};

/** A state as an icon and words, so it never rests on colour alone. */
export function status(tone: Tone, label: string): SafeHtml {
  return html`<span class="rp-status rp-status-${tone}"
    >${icon(TONE_ICONS[tone])}<span>${label}</span></span
  >`;
}

export function tag(
  label: string,
  tone: Tone | "brand" | "plain" = "plain",
): SafeHtml {
  const cls =
    tone === "ok"
      ? " rp-badge-success"
      : tone === "warn"
        ? " rp-badge-warning"
        : tone === "bad"
          ? " rp-badge-danger"
          : tone === "brand"
            ? " rp-badge-brand"
            : "";
  return html`<span class="rp-badge${cls}">${label}</span>`;
}

export function renderAlertBanner(
  message: string,
  tone: "error" | "warning" | "success" = "error",
): SafeHtml {
  const toneClass =
    tone === "success"
      ? " rp-alert-success"
      : tone === "warning"
        ? " rp-alert-warning"
        : "";
  // Only a refusal interrupts a screen reader; the rest is read in turn.
  const role = tone === "error" ? "alert" : "status";
  const glyph =
    tone === "success" ? "check" : tone === "warning" ? "alert" : "stop";
  return html`<div class="rp-alert${toneClass}" role="${role}">
    <span class="rp-alert-text">${icon(glyph)}<span>${message}</span></span>
  </div>`;
}

/**
 * Attributes of a button that asks the dashboard to open something. The
 * dashboard opens a Card, a Run, a Drive Version or "create a Duty from a
 * template" (#1658), and nothing else.
 */
function openAttributes(
  target: "card" | "duty_template" | "duty" | "catalog_request",
  id: string,
  params: Record<string, string> = {},
): SafeHtml {
  return attrs({
    "data-open-target": target,
    "data-open-id": id,
    "data-open-params": JSON.stringify(params),
  });
}

export function openButton(
  label: string,
  target: "card" | "duty_template" | "duty" | "catalog_request",
  id: string,
  params: Record<string, string> = {},
  extraClass = "",
): SafeHtml {
  return html`<button
    type="button"
    class="rp-btn rp-btn-sm${extraClass}"
    ${openAttributes(target, id, params)}
  >
    ${label}
  </button>`;
}

export function openCard(
  m: Messages,
  cardId: string,
  node: string | null,
  extraClass = "",
): SafeHtml {
  return openButton(
    m.openCard,
    "card",
    cardId,
    node ? { node } : {},
    extraClass,
  );
}

/** The dashboard shows a Duty to its requester and to those who administer all. */
export function openDuty(
  m: Messages,
  duty: DutyItem | null | undefined,
  viewer: ViewerContext,
  label = m.openDuty,
): SafeHtml {
  return duty && (viewer.isTenantAdmin || duty.requesterId === viewer.subject)
    ? openButton(label, "duty", duty.id, { node: duty.node })
    : NOTHING;
}

/** A write names the version its button showed, so nobody acts unseen. */
export function postButton(
  label: string,
  path: string,
  version: number,
  extraClass = "",
  target = "#app-content",
): SafeHtml {
  return html`<button
    type="button"
    class="rp-btn rp-btn-sm${extraClass}"
    hx-post="${path}"
    hx-vals="${JSON.stringify({ expected_version: version })}"
    hx-target="${target}"
  >
    ${label}
  </button>`;
}

/** Where a form in the drawer says why it was refused. */
export const DRAWER_ERROR = "#drawer-error";

/** Attributes of a button that shows the drawer and asks for what fills it. */
export function opensDrawer(path: string): SafeHtml {
  return attrs({
    "hx-get": path,
    "hx-target": "#drawer",
    "hx-indicator": "#drawer",
    command: "show-modal",
    commandfor: "drawer",
  });
}

export function drawerButton(
  label: string,
  path: string,
  extraClass = "",
): SafeHtml {
  return html`<button
    type="button"
    class="rp-btn rp-btn-sm${extraClass}"
    ${opensDrawer(path)}
  >
    ${label}
  </button>`;
}

/**
 * Rare actions, out of the reading view until asked for. htmx leaves the
 * keyboard on a button it replaces only when the button has an id.
 */
export function menu(
  id: string,
  label: string,
  items: readonly SafeHtml[],
): SafeHtml {
  if (items.length === 0) return NOTHING;
  return html`<button
      type="button"
      id="${id}-button"
      class="rp-btn rp-btn-ghost rp-btn-icon"
      aria-label="${label}"
      title="${label}"
      popovertarget="${id}"
    >
      ${icon("more")}
    </button>
    ${menuList(id, items)}`;
}

/** What a `popovertarget` button opens. The browser closes and stacks it. */
export function menuList(id: string, items: readonly SafeHtml[]): SafeHtml {
  return html`<div id="${id}" class="rp-menu-list" popover>${items}</div>`;
}

/** Rows a list shows before the rest folds. */
export const LIST_LIMIT = 5;

/** The first rows of a list, and the rest behind one fold. */
export function foldRows(
  rows: readonly SafeHtml[],
  limit: number,
  m: Messages,
  wrap: (rows: readonly SafeHtml[]) => SafeHtml = (inner) =>
    html`<div class="rp-list">${inner}</div>`,
): SafeHtml {
  if (rows.length <= limit) return wrap(rows);
  return html`${wrap(rows.slice(0, limit))}
    <details class="rp-more">
      <summary>${m.showMore(rows.length - limit)}</summary>
      ${wrap(rows.slice(limit))}
    </details>`;
}

/** Sections that start folded on a narrow screen, where the first screen is for
 * what waits, the KGIs and what stopped. */
const NARROW_FOLDS = new Set([
  "duty_finished_tasks",
  "goal_judgments",
  "spend",
  "duties_without_kgi",
]);

/**
 * A foldable section; an empty one is a single closed line. A link to `anchor`
 * opens it, because the anchor is inside.
 */
export function foldSection(
  id: string,
  title: string,
  count: string,
  body: SafeHtml,
  empty: boolean,
  open: boolean,
  m: Messages,
  anchor?: string,
): SafeHtml {
  return html`<details
    class="rp-section"
    data-section-id="${id}"
    ${attrs({ "data-fold": NARROW_FOLDS.has(id) ? "narrow" : null })}
    ${open && !empty ? " open" : ""}
  >
    <summary class="rp-section-header${empty ? " is-empty" : ""}">
      <h2 class="rp-section-title"><span class="rp-caret"></span>${title}</h2>
      ${empty
        ? html`<span class="rp-section-none">${m.none}</span>`
        : html`<span class="rp-badge tabular">${count}</span>`}
    </summary>
    <div class="rp-section-body" ${attrs({ id: anchor })}>${body}</div>
  </details>`;
}

/** What stands where the Report would, when it could not be built. */
export function renderFailure(m: Messages, detail: SafeHtml): SafeHtml {
  return html`<section class="rp-failure">
    <h2>${m.failedTitle}</h2>
    ${detail}
    <p class="rp-note">${m.failedBody}</p>
    <button
      type="button"
      class="rp-btn rp-btn-primary"
      hx-post="/open"
      hx-target="#app-content"
    >
      ${m.retry}
    </button>
  </section>`;
}

export function glanceTile(
  href: string,
  tone: Tone,
  value: string,
  label: string,
  detail: string,
): SafeHtml {
  return html`<a class="rp-glance-tile rp-glance-${tone}" href="${href}">
    <span class="rp-glance-value tabular"
      >${icon(TONE_ICONS[tone])}<span>${value}</span></span
    >
    <span class="rp-glance-label">${label}</span>
    <span class="rp-glance-detail">${detail}</span>
  </a>`;
}
