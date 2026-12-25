/**
 * Main HTMX view fragments (`GET /view` and item cards).
 */

import type {
  ItemStatus,
  PlacementMeta,
  TemplateItem,
  ViewerSummary,
} from "../domain/model.ts";
import { formatInTimeZone } from "../lib/format.ts";
import { html, joinHtml, when, type SafeHtml } from "../lib/html.ts";
import { badge, emptyState, type Tone } from "./components.ts";

function statusTone(status: ItemStatus): Tone {
  switch (status) {
    case "done":
      return "success";
    case "in_progress":
      return "warning";
    default:
      return "brand";
  }
}

export function renderItemCard(
  item: TemplateItem,
  viewer: ViewerSummary,
): SafeHtml {
  return html`<article class="app-card" data-item-id="${item.id}">
    <div class="app-card-header">
      <h3 class="app-card-title">${item.title}</h3>
      <div class="app-card-meta">
        ${badge(item.status.replace("_", " "), statusTone(item.status))}
        ${badge(`v${item.version}`)}
      </div>
    </div>
    ${when(item.notes, () => html`<p class="app-card-notes">${item.notes}</p>`)}
    <footer class="app-card-footer">
      <span class="app-muted">
        Updated
        ${formatInTimeZone(item.updatedAt, viewer.timeZone, viewer.locale)} by
        ${item.updatedBy}
      </span>
    </footer>
  </article>`;
}

export interface MainViewModel {
  placement: PlacementMeta;
  viewer: ViewerSummary;
  node: string;
  items: readonly TemplateItem[];
  generatedAt: Date;
  banner?: SafeHtml;
}

export function renderMainView(vm: MainViewModel): SafeHtml {
  const heading = vm.placement.settings.title ?? vm.placement.name;
  return html`<div class="app-root">
    <header class="app-header">
      <div class="app-header-info">
        <h1 class="app-title">${heading}</h1>
        ${badge(`Node: ${vm.node}`, "brand")}
        ${badge(`Collection: ${vm.placement.settings.collection}`)}
        ${badge(`TZ: ${vm.viewer.timeZone}`)}
        <span class="app-muted">
          Updated
          ${formatInTimeZone(
            vm.generatedAt,
            vm.viewer.timeZone,
            vm.viewer.locale,
          )}
        </span>
      </div>
      <div class="app-header-actions">
        <button
          type="button"
          class="app-btn app-btn-sm app-btn-primary"
          hx-get="/forms/item"
          hx-target="#drawer"
          hx-indicator="#drawer"
          command="show-modal"
          commandfor="drawer"
        >
          New item
        </button>
      </div>
    </header>
    ${when(vm.banner && !vm.banner.isEmpty, () => vm.banner!)}
    <section class="app-section" data-section-id="items">
      <header class="app-section-header">
        <h2 class="app-section-title">Items</h2>
        <span class="app-count" data-count="items">${vm.items.length}</span>
      </header>
      <div id="items-list" class="app-card-grid">
        ${vm.items.length > 0
          ? joinHtml(vm.items.map((item) => renderItemCard(item, vm.viewer)))
          : emptyState(
              "No items yet. Use New item to create the first record.",
            )}
      </div>
    </section>
  </div>`;
}
