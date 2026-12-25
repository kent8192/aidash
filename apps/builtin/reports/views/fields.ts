/** The drawer around a form, and the fields its forms share. */

import type { Messages } from "../domain/i18n.ts";
import {
  AGGREGATIONS,
  MEASUREMENT_METHODS,
  PERIODS,
  type PersonInfo,
} from "../domain/logic.ts";
import { BUNDLED_MEASUREMENT_TOOL } from "../domain/measurement.ts";
import { attrs, html, joinHtml, SafeHtml } from "../lib/html.ts";
import { NOTHING } from "./components.ts";

export function renderDrawerShell(
  title: string,
  body: SafeHtml,
  m: Messages,
): SafeHtml {
  return html`<div class="rp-drawer-backdrop" data-drawer-close="backdrop">
    <aside
      class="rp-drawer"
      role="dialog"
      aria-modal="true"
      aria-labelledby="rp-drawer-title"
      lang="${m.lang}"
      tabindex="-1"
    >
      <div class="rp-drawer-header">
        <h2 class="rp-title" id="rp-drawer-title">${title}</h2>
        <button
          type="button"
          class="rp-btn rp-btn-ghost rp-btn-sm"
          data-drawer-close="true"
        >
          ${m.close}
        </button>
      </div>
      ${body}
    </aside>
  </div>`;
}

export function options(
  entries: ReadonlyArray<readonly [string, string]>,
  selected: string | null = null,
): SafeHtml {
  return joinHtml(
    entries.map(
      ([value, label]) =>
        html`<option value="${value}" ${value === selected ? " selected" : ""}>
          ${label}
        </option>`,
    ),
  );
}

/** `showWhen` names a field and the values for which this one applies. */
export function field(
  label: string,
  control: SafeHtml,
  hint = "",
  showWhen: readonly [string, string] | null = null,
): SafeHtml {
  const show = attrs({
    "data-show-field": showWhen?.[0],
    "data-show-values": showWhen?.[1],
  });
  return html`<label class="rp-field" ${show}
    ><span class="rp-label">${label}</span>${control}${hint
      ? html`<span class="rp-hint">${hint}</span>`
      : ""}</label
  >`;
}

export function group(title: string, inner: SafeHtml): SafeHtml {
  return html`<fieldset class="rp-group">
    <legend>${title}</legend>
    ${inner}
  </fieldset>`;
}

export function radios(
  name: string,
  title: string,
  entries: ReadonlyArray<readonly [string, string]>,
  selected: string,
): SafeHtml {
  return html`<fieldset class="rp-field rp-radios">
    <legend class="rp-label">${title}</legend>
    ${entries.map(
      ([value, label]) =>
        html`<label class="rp-checkbox-row"
          ><input
            type="radio"
            name="${name}"
            value="${value}"
            ${value === selected ? " checked" : ""}
          /><span>${label}</span></label
        >`,
    )}
  </fieldset>`;
}

const METHOD_ORDER = [
  "certified_script",
  "marketplace_measurement",
  "aidash_records",
  "manual_entry",
  "self_reported",
] as const satisfies typeof MEASUREMENT_METHODS;

interface MeaningDefaults {
  unit: string;
  direction: string;
  period: string;
  aggregation: string;
}

export function unitField(m: Messages, unit: string): SafeHtml {
  return field(
    m.fUnit,
    html`<input
      class="rp-input"
      name="unit"
      value="${unit}"
      placeholder="${m.fUnitPh}"
      required
    />`,
  );
}

export function directionField(m: Messages, direction: string): SafeHtml {
  return radios(
    "direction",
    m.fDirection,
    [
      ["higher_is_better", m.dirHigher],
      ["lower_is_better", m.dirLower],
    ],
    direction,
  );
}

export function countingFields(
  m: Messages,
  current: MeaningDefaults,
): SafeHtml {
  return html`<div class="rp-field-row">
    ${field(
      m.fPeriod,
      html`<select class="rp-select" name="period">
        ${options(
          PERIODS.map((p) => [p, m.periodOpts[p] ?? p] as const),
          current.period,
        )}
      </select>`,
    )}${field(
      m.fAggregation,
      html`<select class="rp-select" name="aggregation">
        ${options(
          AGGREGATIONS.map((a) => [a, m.aggOpts[a] ?? a] as const),
          current.aggregation,
        )}
      </select>`,
    )}
  </div>`;
}

export function measurementFields(
  m: Messages,
  kind: "kgi" | "kpi",
  current: {
    measurementMethod: string;
    scriptToolVersion?: string | null;
    marketplaceVersion?: string | null;
  },
): SafeHtml {
  const methods = METHOD_ORDER.filter(
    // No number a model wrote counts for a KGI (d10).
    (method) => kind === "kpi" || method !== "self_reported",
  );
  return joinHtml([
    field(
      m.fMethod,
      html`<select class="rp-select" name="measurement_method">
        ${options(
          methods.map((method) => [method, m.methods[method]] as const),
          current.measurementMethod,
        )}
      </select>`,
    ),
    field(
      m.fScript,
      html`<input
        class="rp-input rp-mono"
        name="script_tool_version"
        value="${current.scriptToolVersion ?? BUNDLED_MEASUREMENT_TOOL}"
      />`,
      "",
      ["measurement_method", "certified_script,aidash_records"],
    ),
    field(
      m.fMarketplace,
      html`<input
        class="rp-input rp-mono"
        name="marketplace_version"
        value="${current.marketplaceVersion ?? ""}"
      />`,
      "",
      ["measurement_method", "marketplace_measurement"],
    ),
  ]);
}

export const NEW_MEANING: MeaningDefaults = {
  unit: "tasks",
  direction: "higher_is_better",
  period: "month",
  aggregation: "sum",
};

export const NEW_MEASUREMENT = { measurementMethod: "certified_script" };

export function targetField(
  m: Messages,
  value: number | null | undefined,
): SafeHtml {
  return field(
    m.fTarget,
    html`<input
      class="rp-input"
      name="target"
      type="number"
      step="any"
      value="${value ?? ""}"
      required
    />`,
  );
}

export function paceField(m: Messages, value: number): SafeHtml {
  return field(
    m.fPace,
    html`<input
      class="rp-input"
      name="pace_threshold"
      type="number"
      step="0.01"
      min="0.01"
      max="1"
      value="${value}"
    />`,
    m.fPaceHint,
  );
}

/** A successor is chosen by name where the people are known, and typed otherwise. */
export function successorField(
  m: Messages,
  label: string,
  people: readonly PersonInfo[],
  self: string | null,
  current: string,
): SafeHtml {
  const members = people.filter((p) => p.kind === "member" && p.id !== self);
  if (members.length === 0) {
    return field(
      label,
      html`<input class="rp-input" name="successor_id" value="${current}" />`,
      m.successorHint,
    );
  }
  return field(
    label,
    html`<select class="rp-select" name="successor_id">
      ${options(
        [
          ["", m.successorNone],
          ...(current && !members.some((p) => p.id === current)
            ? [[current, current] as const]
            : []),
          ...members.map((p) => [p.id, p.displayName] as const),
        ],
        current,
      )}
    </select>`,
    m.successorHint,
  );
}

export function formActions(m: Messages, submit: string): SafeHtml {
  return html`<div class="rp-form-actions">
    <button type="submit" class="rp-btn rp-btn-primary">${submit}</button
    ><button type="button" class="rp-btn rp-btn-ghost" data-drawer-close="true">
      ${m.cancel}
    </button>
  </div>`;
}

export function carryOverField(m: Messages, canCertify: boolean): SafeHtml {
  return canCertify
    ? html`<label
        class="rp-checkbox-row"
        data-show-field="measurement_method"
        data-show-values="marketplace_measurement"
        ><input type="checkbox" name="carry_over" value="true" /><span
          >${m.carryOver}</span
        ></label
      >`
    : NOTHING;
}
