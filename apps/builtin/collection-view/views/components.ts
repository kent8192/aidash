/** Parts that more than one view of this app shows. */

import type { PlacementEnvelope, RecordPage } from "../domain/model.ts";
import { html, raw, type SafeHtml } from "../lib/html.ts";

/** Shown where a view has nothing to add. */
export const NOTHING: SafeHtml = raw("");

export function renderAlertBanner(
  message: string,
  details = "",
  variant: "error" | "success" = "error",
): SafeHtml {
  const cls = variant === "success" ? "cv-alert cv-alert-success" : "cv-alert";
  const detailHtml = details
    ? html`<span class="cv-hint cv-mono">${details}</span>`
    : "";
  return html`
    <div class="${cls}" role="${variant === "success" ? "status" : "alert"}">
      <div>
        <strong>${message}</strong>
        ${detailHtml}
      </div>
    </div>
  `;
}

export function renderConflictBanner(
  message: string,
  reloadUrl = "/view",
  reloadTarget = "#app-content",
): SafeHtml {
  return html`
    <div class="cv-alert cv-conflict-banner" role="alert" data-conflict="true">
      <div>
        <strong>Version conflict</strong>
        <p class="cv-subtitle">
          ${message} Reload to fetch the latest version before retrying.
        </p>
      </div>
      <button
        type="button"
        class="cv-btn cv-btn-primary cv-btn-sm"
        hx-get="${reloadUrl}"
        hx-target="${reloadTarget}"
        hx-swap="innerHTML"
      >
        Refresh
      </button>
    </div>
  `;
}

export function renderViewHeader(
  placement: PlacementEnvelope,
  badgeText: string,
  rightText?: string,
): SafeHtml {
  const heading =
    placement.settings.title || placement.name || placement.settings.collection;
  const rightHtml = rightText
    ? html`<span class="cv-subtitle tabular">${rightText}</span>`
    : "";
  return html`
    <header class="cv-header">
      <div class="cv-header-meta">
        <h1 class="cv-title">${heading}</h1>
        <span class="cv-badge cv-badge-brand">${badgeText}</span>
        <span class="cv-badge cv-mono">${placement.settings.collection}</span>
      </div>
      <div class="cv-header-meta">
        ${rightHtml}
        <button
          type="button"
          class="cv-btn cv-btn-sm"
          hx-get="/view"
          hx-target="#app-content"
          hx-swap="innerHTML"
        >
          Refresh
        </button>
      </div>
    </header>
  `;
}

export function renderPager(page: RecordPage): SafeHtml {
  const start = page.records.length === 0 ? 0 : page.offset + 1;
  const end = Math.min(page.offset + page.records.length, page.total);
  const turn = (offset: number, label: string) =>
    html`<button
      type="button"
      class="cv-btn cv-btn-sm"
      hx-get="/view?offset=${offset}"
      hx-target="#app-content"
      hx-swap="innerHTML"
    >
      ${label}
    </button>`;
  const nextOffset = page.offset + page.limit;
  return html`
    <footer class="cv-pager">
      <span class="tabular">Showing ${start}-${end} of ${page.total}</span>
      <div class="cv-pager-actions">
        ${page.offset > 0
          ? turn(Math.max(0, page.offset - page.limit), "Previous")
          : ""}
        ${nextOffset < page.total ? turn(nextOffset, "Next") : ""}
      </div>
    </footer>
  `;
}
