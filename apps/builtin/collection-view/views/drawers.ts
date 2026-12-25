/** One Record, to read and to edit. */

import {
  DATE_PICKER_RE,
  formatInputValue,
  getNestedValue,
  inferValueType,
  isPlainObject,
  normalizeFields,
  type PlacementEnvelope,
  type RecordItem,
} from "../domain/model.ts";
import { attrs, html, type SafeHtml } from "../lib/html.ts";
import { NOTHING } from "./components.ts";

/** The top of `<dialog id="drawer">`: what it shows, and the way out. */
function drawerHeader(heading: SafeHtml): SafeHtml {
  return html`<header class="cv-drawer-header">
    <div>${heading}</div>
    <button
      type="button"
      class="cv-btn cv-btn-sm"
      command="close"
      commandfor="drawer"
    >
      Close
    </button>
  </header>`;
}

/** A Record that did not load leaves a drawer that says so and can be closed. */
export function renderFailedDrawer(banner: SafeHtml): SafeHtml {
  return html`${drawerHeader(
      html`<h2 id="drawer-title" class="cv-title">Could not open</h2>`,
    )}
    <div role="alert">${banner}</div>`;
}

export function renderRecordDrawer(
  placement: PlacementEnvelope,
  record: RecordItem,
  banner: SafeHtml = NOTHING,
): SafeHtml {
  const fields = normalizeFields(placement.settings.fields, [record]);
  const urlId = encodeURIComponent(record.id);
  const editInputs = fields.map((f) => {
    const value = getNestedValue(record.data, f.field);
    const label = f.label || f.field;
    if (isPlainObject(value) || Array.isArray(value)) {
      return html`
        <div class="cv-field">
          <label class="cv-label">${label}</label>
          <pre class="cv-json-preview">${JSON.stringify(value, null, 2)}</pre>
          <span class="cv-hint"
            >Edit structured values with Merge Patch JSON below.</span
          >
        </div>
      `;
    }
    const valueType = f.value_type ?? inferValueType(value);
    const name = f.field;
    const shown =
      valueType === "boolean"
        ? value === true
          ? "true"
          : ""
        : formatInputValue(value);
    // The save leaves out what was not edited, so it needs what was shown.
    const markers = html` <input
        type="hidden"
        name="f_present:${name}"
        value="1"
      />
      <input type="hidden" name="o:${name}" value="${shown}" />
      ${valueType
        ? html`<input type="hidden" name="t:${name}" value="${valueType}" />`
        : ""}`;
    if (valueType === "boolean") {
      return html`
        <div class="cv-field">
          ${markers}
          <label class="cv-checkbox-row">
            <input
              type="checkbox"
              name="f:${name}"
              value="true"
              ${shown ? " checked" : ""}
            />
            <span class="cv-label">${label}</span>
          </label>
        </div>
      `;
    }
    if (shown.includes("\n")) {
      // A browser drops the line break that opens a text area, so it gets one
      // to drop. As a value it also survives the formatter.
      const lines = `\n${shown}`;
      return html`
        <div class="cv-field">
          <label class="cv-label">${label}</label>${markers}
          <textarea class="cv-textarea" name="f:${name}">${lines}</textarea>
        </div>
      `;
    }
    const inputType =
      valueType === "integer" || valueType === "number"
        ? "number"
        : valueType === "datetime" && DATE_PICKER_RE.test(shown)
          ? "datetime-local"
          : "text";
    // An inferred whole number may become a fraction.
    const stepAttr = attrs({
      step:
        inputType === "number"
          ? f.value_type === "integer"
            ? "1"
            : "any"
          : null,
    });
    return html`
      <div class="cv-field">
        <label class="cv-label">${label}</label>${markers}
        <input
          class="cv-input"
          type="${inputType}"
          name="f:${name}"
          value="${shown}"
          ${stepAttr}
        />
      </div>
    `;
  });

  return html`
    ${drawerHeader(html`
      <h2 id="drawer-title" class="cv-title cv-mono">${record.id}</h2>
      <span class="cv-badge cv-badge-brand tabular">v${record.version}</span>
    `)}
    <div id="drawer-error" data-aidash-notice role="alert">${banner}</div>
    <dl class="cv-meta-grid">
      <div>
        <dt class="cv-meta-label">Created by</dt>
        <dd>${record.createdBy}</dd>
      </div>
      <div>
        <dt class="cv-meta-label">Updated by</dt>
        <dd>${record.updatedBy}</dd>
      </div>
      <div>
        <dt class="cv-meta-label">Updated at</dt>
        <dd class="tabular">${record.updatedAt}</dd>
      </div>
    </dl>
    <form class="cv-form" hx-post="/records/${urlId}" hx-target="#drawer-error">
      <input type="hidden" name="expected_version" value="${record.version}" />
      ${editInputs}
      <div class="cv-field">
        <label class="cv-label">Merge Patch JSON (optional, RFC 7396)</label>
        <textarea
          class="cv-textarea cv-mono"
          name="patch_json"
          placeholder='{"nested": {"field": "value"}}'
        ></textarea>
        <span class="cv-hint">Fields not listed are preserved untouched.</span>
      </div>
      <div class="cv-form-actions">
        <button type="submit" class="cv-btn cv-btn-primary">
          Save changes
        </button>
        <button
          type="button"
          class="cv-btn"
          command="close"
          commandfor="drawer"
        >
          Cancel
        </button>
      </div>
    </form>
    <details>
      <summary class="cv-hint">Raw Record JSON</summary>
      <pre class="cv-json-preview">${JSON.stringify(record.data, null, 2)}</pre>
    </details>
  `;
}
