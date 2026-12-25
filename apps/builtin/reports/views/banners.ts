/** Notices above the Report about what Reports still needs. */

import type { CollectionStatus } from "../api/collections.ts";
import { messages } from "../domain/i18n.ts";
import type { ViewerContext } from "../domain/logic.ts";
import { administers, neededCollections } from "../domain/viewer.ts";
import { html, joinHtml, SafeHtml } from "../lib/html.ts";
import { icon, NOTHING } from "./components.ts";

/**
 * What an administrator has to do before Reports can use a Node (F1). The
 * Nodes the reader may set up share one guide; the others get one quiet line.
 */
export function renderCollectionsBanner(
  collections: readonly CollectionStatus[],
  viewer: ViewerContext,
): SafeHtml {
  const m = messages(viewer.locale);
  const administers = (node: string) =>
    viewer.isTenantAdmin || viewer.administeredNodes.includes(node);
  const needed = neededCollections(collections, viewer.defaultNode);
  const banners: SafeHtml[] = [];
  const own: string[] = [];
  const others: string[] = [];
  let leavesOutNotices = false;
  for (const node of new Set(needed.map((c) => c.node))) {
    const missing = needed.filter(
      (c) => c.node === node && c.state === "missing",
    );
    if (missing.length === 0) continue;
    (administers(node) ? own : others).push(node);
    leavesOutNotices ||= missing.some((c) => c.kind === "kgi");
  }
  if (own.length > 0) {
    banners.push(
      html`<section class="rp-setup" aria-labelledby="rp-setup-title">
        <h2 class="rp-setup-title" id="rp-setup-title">${m.setupTitle}</h2>
        <ol class="rp-steps">
          <li class="is-current">
            <div>
              <strong>${m.setupStep1}</strong
              ><span class="rp-note"
                >${m.setupStep1Hint}${leavesOutNotices
                  ? m.notSetUpNotices
                  : ""}</span
              >
            </div>
            <div class="rp-header-actions">
              ${own.map(
                (node) =>
                  html`<button
                    type="button"
                    class="rp-btn rp-btn-sm rp-btn-primary"
                    hx-post="/collections/setup"
                    hx-vals="${JSON.stringify({ node })}"
                    hx-target="#app-content"
                    hx-swap="innerHTML"
                  >
                    ${m.setupNode(node)}
                  </button>`,
              )}
            </div>
          </li>
          <li>
            <div>
              <strong>${m.setupStep2}</strong
              ><span class="rp-note">${m.setupStep2Hint}</span>
            </div>
          </li>
          <li>
            <div>
              <strong>${m.setupStep3}</strong
              ><span class="rp-note">${m.setupStep3Hint}</span>
            </div>
          </li>
        </ol>
      </section>`,
    );
  }
  for (const node of others) {
    banners.push(
      html`<div class="rp-alert rp-alert-info" role="status">
        <span class="rp-alert-text"
          >${icon("info")}<span>${m.notSetUp(node)}${m.askAdmin}</span></span
        >
      </div>`,
    );
  }
  for (const c of needed.filter((c) => c.state === "foreign")) {
    banners.push(
      html`<div class="rp-alert rp-alert-warning" role="status">
        <span class="rp-alert-text"
          >${icon("alert")}<span
            >${m.foreign(c.node, c.kind, c.id ?? "")}</span
          ></span
        >${administers(c.node)
          ? html` <details class="rp-confirm rp-confirm-inline">
              <summary class="rp-btn rp-btn-sm">${m.adopt}</summary>
              <p class="rp-note">
                ${m.adoptConfirm}${c.kind === "measurement"
                  ? m.adoptConfirmMeasurement
                  : ""}
              </p>
              <button
                type="button"
                class="rp-btn rp-btn-sm rp-btn-primary"
                hx-post="/collections/adopt"
                hx-vals="${JSON.stringify({
                  node: c.node,
                  kind: c.kind,
                  collection_id: c.id,
                })}"
                hx-target="#app-content"
                hx-swap="innerHTML"
              >
                ${m.adopt}
              </button>
            </details>`
          : ""}
      </div>`,
    );
  }
  return joinHtml(banners);
}

export function renderRetentionDriftBanner(
  drifted: readonly CollectionStatus[],
  desiredDays: number,
  locale = "en",
): SafeHtml {
  if (drifted.length === 0) return NOTHING;
  const m = messages(locale);
  const summary = drifted
    .map(
      (c) =>
        `${c.node} (${c.retentionDays === null ? m.unset : `${c.retentionDays} d`} → ${desiredDays} d)`,
    )
    .join(", ");
  return html`<div class="rp-alert rp-alert-warning" role="status">
    <span class="rp-alert-text"
      >${icon("alert")}<span>${m.retentionDrift(summary)}</span></span
    >
    <button
      type="button"
      class="rp-btn rp-btn-sm rp-btn-primary"
      hx-post="/retention/sync"
      hx-target="#app-content"
      hx-swap="innerHTML"
    >
      ${m.retentionApply(desiredDays)}
    </button>
  </div>`;
}
