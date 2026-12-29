/** A form that creates Records. */

import {
  DATE_PICKER_RE,
  formatInputValue,
  type FormFieldConfig,
  type PlacementEnvelope,
} from "../domain/model.ts";
import { attrs, html, type SafeHtml } from "../lib/html.ts";
import { NOTHING, renderAlertBanner, renderViewHeader } from "./components.ts";

function renderFormField(field: FormFieldConfig): SafeHtml {
  const name = `f:${field.field}`;
  const label = field.label || field.field;
  const requiredAttr = attrs({ required: field.required === true });
  const placeholderAttr = attrs({ placeholder: field.placeholder || null });
  const defaultStr = formatInputValue(field.default_value);
  const configuredType =
    field.input_type ||
    (field.value_type === "boolean"
      ? "checkbox"
      : field.value_type === "integer" || field.value_type === "number"
        ? "number"
        : field.value_type === "datetime"
          ? "datetime-local"
          : "text");
  const inputType =
    configuredType === "datetime-local" && !DATE_PICKER_RE.test(defaultStr)
      ? "text"
      : configuredType;
  const requiredMark = field.required
    ? html` <span aria-hidden="true">*</span>`
    : "";

  if (inputType === "checkbox") {
    const checked = field.default_value === true ? " checked" : "";
    return html`
      <div class="cv-field">
        <input type="hidden" name="f_present:${field.field}" value="1" />
        <label class="cv-checkbox-row">
          <input type="checkbox" name="${name}" value="true" ${checked} />
          <span class="cv-label">${label}${requiredMark}</span>
        </label>
      </div>
    `;
  }
  if (inputType === "textarea") {
    return html`
      <div class="cv-field">
        <label class="cv-label">${label}${requiredMark}</label>
        <input type="hidden" name="f_present:${field.field}" value="1" />
        <textarea
          class="cv-textarea"
          name="${name}"
          ${requiredAttr}${placeholderAttr}
        >
${defaultStr}</textarea
        >
      </div>
    `;
  }
  if (inputType === "select") {
    const opts = (field.options ?? []).map((opt) => {
      const selected = opt === defaultStr ? " selected" : "";
      return html`<option value="${opt}" ${selected}>${opt}</option>`;
    });
    return html`
      <div class="cv-field">
        <label class="cv-label">${label}${requiredMark}</label>
        <input type="hidden" name="f_present:${field.field}" value="1" />
        <select class="cv-select" name="${name}" ${requiredAttr}>
          <option value="">Select...</option>
          ${opts}
        </select>
      </div>
    `;
  }
  const stepAttr = attrs({
    step:
      inputType === "number"
        ? field.value_type === "integer"
          ? "1"
          : "any"
        : null,
  });
  return html`
    <div class="cv-field">
      <label class="cv-label">${label}${requiredMark}</label>
      <input type="hidden" name="f_present:${field.field}" value="1" />
      <input
        class="cv-input"
        type="${inputType}"
        name="${name}"
        value="${defaultStr}"
        ${stepAttr}${requiredAttr}${placeholderAttr}
      />
    </div>
  `;
}

export function renderFormView(
  placement: PlacementEnvelope,
  banner: SafeHtml = NOTHING,
): SafeHtml {
  const form = placement.settings.form;
  if (!form || form.fields.length === 0) {
    return renderAlertBanner("Form view requires 'form.fields' settings.");
  }
  const submitLabel = form.submit_label || "Create record";
  const fieldsHtml = form.fields.map(renderFormField);
  const heading = form.title
    ? html`<h2 class="cv-title">${form.title}</h2>`
    : "";

  return html`
    <section
      class="cv-root"
      data-view="form"
      data-collection="${placement.settings.collection}"
    >
      ${renderViewHeader(placement, "Form")} ${banner}
      <div class="cv-surface">
        <div id="form-error" role="alert"></div>
        <form
          class="cv-form"
          hx-post="/records"
          hx-target="#form-error"
          hx-swap="innerHTML"
        >
          ${heading} ${fieldsHtml}
          <div class="cv-form-actions">
            <button type="submit" class="cv-btn cv-btn-primary">
              ${submitLabel}
            </button>
          </div>
        </form>
      </div>
    </section>
  `;
}
