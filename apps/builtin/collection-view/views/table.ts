/** Records as rows. */

import {
  formatCellValue,
  getNestedValue,
  normalizeFields,
  type PlacementEnvelope,
  type RecordPage,
} from "../domain/model.ts";
import { html, type SafeHtml } from "../lib/html.ts";
import { renderPager, renderViewHeader } from "./components.ts";

export function renderTableView(
  placement: PlacementEnvelope,
  page: RecordPage,
): SafeHtml {
  const fields = normalizeFields(placement.settings.fields, page.records);
  const headerCells = fields.map(
    (f) => html`<th scope="col">${f.label || f.field}</th>`,
  );

  const bodyRows = page.records.map((record) => {
    const cells = fields.map((f) => {
      const val = formatCellValue(getNestedValue(record.data, f.field));
      return html`<td>${val}</td>`;
    });
    const safeId = record.id;
    const urlId = encodeURIComponent(record.id);
    return html`
      <tr data-record-id="${safeId}" data-version="${record.version}">
        ${cells}
        <td class="cv-mono tabular">v${record.version}</td>
        <td>
          <button
            type="button"
            class="cv-btn cv-btn-sm"
            hx-get="/records/${urlId}"
            hx-target="#drawer"
            hx-indicator="#drawer"
            command="show-modal"
            commandfor="drawer"
          >
            Details
          </button>
        </td>
      </tr>
    `;
  });

  const content =
    page.records.length === 0
      ? html`<div class="cv-empty">No records match this view.</div>`
      : html`
          <div class="cv-table-wrap">
            <table class="cv-table">
              <thead>
                <tr>
                  ${headerCells}
                  <th scope="col">Version</th>
                  <th scope="col">Actions</th>
                </tr>
              </thead>
              <tbody>
                ${bodyRows}
              </tbody>
            </table>
          </div>
        `;

  return html`
    <section
      class="cv-root"
      data-view="table"
      data-offset="${page.offset}"
      data-collection="${placement.settings.collection}"
    >
      ${renderViewHeader(placement, "Table", `${page.total} records`)}
      <div class="cv-surface">${content} ${renderPager(page)}</div>
    </section>
  `;
}
