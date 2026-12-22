/**
 * Reusable HTML view primitives built on `lib/html.ts`.
 *
 * Every dynamic value interpolated with `html`...`` is escaped automatically.
 */

import { html, when, type HtmlValue, type SafeHtml } from "../lib/html.ts";

export type Tone = "neutral" | "brand" | "success" | "warning" | "error";

export function alertBanner(message: string, tone: Tone = "error"): SafeHtml {
  return html`<div class="app-alert app-alert-${tone}" role="alert">
    <span>${message}</span>
  </div>`;
}

export function badge(label: string, tone: Tone = "neutral"): SafeHtml {
  const modifier = tone === "neutral" ? "" : ` app-badge-${tone}`;
  return html`<span class="app-badge${modifier}">${label}</span>`;
}

export function emptyState(message: string): SafeHtml {
  return html`<p class="app-empty">${message}</p>`;
}

export function drawerShell(title: string, body: HtmlValue): SafeHtml {
  return html`<div class="app-drawer-backdrop" data-drawer-close></div>
    <aside
      class="app-drawer"
      role="dialog"
      aria-modal="true"
      aria-label="${title}"
    >
      <header class="app-drawer-header">
        <h2 class="app-drawer-title">${title}</h2>
        <button type="button" class="app-btn app-btn-sm" data-drawer-close>
          Close
        </button>
      </header>
      <div class="app-drawer-body">${body}</div>
    </aside>`;
}
