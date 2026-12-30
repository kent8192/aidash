/** Counts and sums over Records, as numbers or bars. */

import {
  formatGroupLabel,
  type AggregateRow,
  type PlacementEnvelope,
} from "../domain/model.ts";
import { html, type SafeHtml } from "../lib/html.ts";
import { NOTHING, renderAlertBanner, renderViewHeader } from "./components.ts";

function renderSkippedBadge(
  skippedCount: number,
  includeZero: boolean,
): SafeHtml {
  if (!Number.isFinite(skippedCount)) return NOTHING;
  if (skippedCount <= 0 && !includeZero) return NOTHING;
  const cls =
    skippedCount > 0 ? "cv-skipped-badge tabular" : "cv-badge tabular";
  return html`<span class="${cls}" data-skipped="${skippedCount}"
    >${skippedCount} skipped</span
  >`;
}

export function renderAggregateView(
  placement: PlacementEnvelope,
  rows: AggregateRow[],
): SafeHtml {
  const agg = placement.settings.aggregate;
  if (!agg || agg.aggregates.length === 0) {
    return renderAlertBanner(
      "Aggregate view requires 'aggregate.aggregates' settings.",
    );
  }
  const display = agg.display || "numbers";
  const includeZero = agg.include_zero_skipped === true;

  if (rows.length === 0) {
    return html`
      <section
        class="cv-root"
        data-view="aggregate"
        data-collection="${placement.settings.collection}"
      >
        ${renderViewHeader(placement, "Aggregate", "0 groups")}
        <div class="cv-surface">
          <div class="cv-empty">No matching records to aggregate.</div>
        </div>
      </section>
    `;
  }

  let bodyHtml: SafeHtml;
  if (display === "bars") {
    const sections = agg.aggregates.map((spec) => {
      const numericValues = rows.map((row) => {
        const val = row.values[spec.name];
        return typeof val === "number" && Number.isFinite(val) ? val : 0;
      });
      const maxVal = Math.max(...numericValues.map((n) => Math.abs(n)), 0);
      const bars = rows.map((row, idx) => {
        const label = formatGroupLabel(row.groups);
        const rawVal = row.values[spec.name];
        const num = numericValues[idx];
        const pct =
          maxVal > 0
            ? Math.max(0, Math.min(100, (Math.abs(num) / maxVal) * 100))
            : 0;
        const skipped = Number(row.skipped[spec.name] ?? 0);
        const valText =
          rawVal === null || rawVal === undefined ? "—" : String(rawVal);
        return html`
          <div class="cv-bar-row">
            <span class="cv-mono">${label}</span>
            <div
              class="cv-bar-track"
              role="img"
              aria-label="${`${label}: ${valText}`}"
            >
              <div class="cv-bar-fill" style="width: ${pct.toFixed(1)}%"></div>
            </div>
            <div class="cv-bar-value tabular">
              <span>${valText}</span>
              ${renderSkippedBadge(skipped, includeZero)}
            </div>
          </div>
        `;
      });
      return html`
        <article class="cv-agg-card">
          <div class="cv-agg-card-header">
            <h2 class="cv-title">${spec.name}</h2>
            <span class="cv-badge">${spec.op}</span>
          </div>
          <div class="cv-bars">${bars}</div>
        </article>
      `;
    });
    bodyHtml = html`<div class="cv-agg-grid">${sections}</div>`;
  } else {
    const cards = rows.map((row) => {
      const label = formatGroupLabel(row.groups);
      const metrics = agg.aggregates.map((spec) => {
        const rawVal = row.values[spec.name];
        const valText =
          rawVal === null || rawVal === undefined ? "—" : String(rawVal);
        const skipped = Number(row.skipped[spec.name] ?? 0);
        return html`
          <div class="cv-metric">
            <span class="cv-metric-label">${spec.name} (${spec.op})</span>
            <span class="cv-metric-value tabular">${valText}</span>
            ${renderSkippedBadge(skipped, includeZero)}
          </div>
        `;
      });
      return html`
        <article class="cv-agg-card">
          <div class="cv-agg-card-header">
            <h2 class="cv-title cv-mono">${label}</h2>
            <span class="cv-badge tabular">${row.totalCount} rows</span>
          </div>
          <div class="cv-agg-metrics">${metrics}</div>
        </article>
      `;
    });
    bodyHtml = html`<div class="cv-agg-grid">${cards}</div>`;
  }

  return html`
    <section
      class="cv-root"
      data-view="aggregate"
      data-collection="${placement.settings.collection}"
    >
      ${renderViewHeader(placement, "Aggregate", `${rows.length} groups`)}
      ${bodyHtml}
    </section>
  `;
}
