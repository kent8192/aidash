/** Records as cards in columns, moved by dragging or with a form. */

import {
  columnKeyFromValue,
  columnLabelFromKey,
  deriveBoardColumns,
  EMPTY_COLUMN_SENTINEL,
  formatCellValue,
  getNestedValue,
  type PlacementEnvelope,
  type RecordItem,
  type RecordPage,
} from "../domain/model.ts";
import { html, type SafeHtml } from "../lib/html.ts";
import {
  NOTHING,
  renderAlertBanner,
  renderPager,
  renderViewHeader,
} from "./components.ts";

export function renderBoardView(
  placement: PlacementEnvelope,
  page: RecordPage,
  banner: SafeHtml = NOTHING,
): SafeHtml {
  const board = placement.settings.board;
  if (!board) {
    return renderAlertBanner("Board view requires 'board' settings.");
  }
  const columns = deriveBoardColumns(board, page.records);
  const grouped = new Map<string, RecordItem[]>();
  for (const col of columns) grouped.set(col, []);

  for (const rec of page.records) {
    const rawKey = columnKeyFromValue(
      getNestedValue(rec.data, board.column_field),
    );
    const bucketKey = grouped.has(rawKey)
      ? rawKey
      : grouped.has(EMPTY_COLUMN_SENTINEL)
        ? EMPTY_COLUMN_SENTINEL
        : (columns[0] ?? EMPTY_COLUMN_SENTINEL);
    const list = grouped.get(bucketKey) ?? [];
    list.push(rec);
    grouped.set(bucketKey, list);
  }

  const titleField = board.title_field;
  const subtitleField = board.subtitle_field;

  const columnHtml = columns.map((colKey) => {
    const items = grouped.get(colKey) ?? [];
    const cards = items.map((rec) => {
      const titleVal = titleField
        ? formatCellValue(getNestedValue(rec.data, titleField))
        : formatCellValue(
            getNestedValue(rec.data, "title") ??
              getNestedValue(rec.data, "name") ??
              rec.id.slice(0, 8),
          );
      const subtitleVal = subtitleField
        ? formatCellValue(getNestedValue(rec.data, subtitleField))
        : "";
      const urlId = encodeURIComponent(rec.id);
      const options = columns.map((opt) => {
        const selected = opt === colKey ? " selected" : "";
        return html`<option value="${opt}" ${selected}>
          ${columnLabelFromKey(opt)}
        </option>`;
      });

      return html`
        <article
          class="cv-card"
          draggable="true"
          data-board-card="${rec.id}"
          data-version="${rec.version}"
        >
          <div class="cv-card-title">${titleVal || rec.id.slice(0, 8)}</div>
          ${subtitleVal
            ? html`<div class="cv-card-subtitle">${subtitleVal}</div>`
            : ""}
          <div class="cv-card-footer">
            <button
              type="button"
              class="cv-btn cv-btn-ghost cv-btn-sm"
              hx-get="/records/${urlId}"
              hx-target="#drawer"
              hx-indicator="#drawer"
              command="show-modal"
              commandfor="drawer"
            >
              Edit · v${rec.version}
            </button>
            <form
              class="cv-move-form"
              data-move-form
              hx-post="/records/${urlId}/move?offset=${page.offset}"
              hx-target="#board-error"
              hx-swap="innerHTML"
            >
              <input
                type="hidden"
                name="expected_version"
                value="${rec.version}"
              />
              <select
                class="cv-select"
                name="column"
                aria-label="Move card to column"
              >
                ${options}
              </select>
              <button type="submit" class="cv-btn cv-btn-sm">Move</button>
            </form>
          </div>
        </article>
      `;
    });

    return html`
      <section class="cv-column" data-board-column="${colKey}">
        <div class="cv-column-header">
          <h2 class="cv-column-title">${columnLabelFromKey(colKey)}</h2>
          <span class="cv-badge tabular">${items.length}</span>
        </div>
        ${cards.length > 0
          ? cards
          : html`<p class="cv-hint">Drop cards here</p>`}
      </section>
    `;
  });

  return html`
    <section
      class="cv-root"
      data-view="board"
      data-offset="${page.offset}"
      data-collection="${placement.settings.collection}"
    >
      ${renderViewHeader(placement, "Board", `${page.total} records`)}
      <div id="board-error">${banner}</div>
      <div class="cv-board">
        ${columnHtml.length > 0
          ? columnHtml
          : html`<div class="cv-empty">No columns configured yet.</div>`}
      </div>
      ${page.total > page.records.length ? renderPager(page) : ""}
    </section>
  `;
}
