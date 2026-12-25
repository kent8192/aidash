/** The drawers that add and change indicators and record a value. */

import type { LoadedReport } from "../api/report.ts";
import { messages } from "../domain/i18n.ts";
import {
  countForLimit,
  type EvaluatedKgi,
  type EvaluatedKpi,
  type KgiData,
  type KpiData,
  type PersonInfo,
  type RecordEntry,
  type ReportsPlacementSettings,
} from "../domain/logic.ts";
import { effectiveTimeZone, servableKgis } from "../domain/viewer.ts";
import { html, SafeHtml } from "../lib/html.ts";
import {
  carryOverField,
  countingFields,
  directionField,
  field,
  formActions,
  group,
  measurementFields,
  NEW_MEANING,
  NEW_MEASUREMENT,
  options,
  paceField,
  renderDrawerShell,
  successorField,
  targetField,
  unitField,
} from "./fields.ts";

export function renderKgiCreateDrawer(
  { viewer, report, kpis, people }: LoadedReport,
  settings: ReportsPlacementSettings,
): SafeHtml {
  const m = messages(viewer.locale);
  const tenantCount = countForLimit("tenant_kgi", "tenant", report.kgis, kpis);
  const nodes = viewer.isTenantAdmin
    ? viewer.readableNodes
    : viewer.administeredNodes;
  const tenantAllowed = viewer.isTenantAdmin && viewer.defaultNode !== null;
  if (nodes.length === 0) {
    return renderDrawerShell(
      m.kgiCreateTitle,
      html`<p class="rp-hint">${m.kgiNoRight}</p>`,
      m,
    );
  }
  return renderDrawerShell(
    m.kgiCreateTitle,
    html`<form
      class="rp-form"
      hx-post="/kgis"
      hx-target="#app-content"
      hx-swap="innerHTML"
    >
      <p class="rp-hint">
        ${m.limitsHint(
          tenantCount,
          settings.limits.tenant_kgi,
          settings.limits.node_kgi,
        )}
      </p>
      ${viewer.isTenantAdmin && viewer.defaultNode === null
        ? html`<p class="rp-hint">${m.tenantOutside}</p>`
        : ""}
      ${group(
        m.grpWhat,
        html`${field(
            m.fName,
            html`<input
              class="rp-input"
              name="name"
              placeholder="${m.fNamePh}"
              required
            />`,
          )}
          <div class="rp-field-row">
            ${targetField(m, null)}${unitField(m, NEW_MEANING.unit)}
          </div>
          ${directionField(m, NEW_MEANING.direction)}
          <div class="rp-field-row">
            ${field(
              m.fScope,
              html`<select class="rp-select" name="scope">
                ${options([
                  ["node", m.scopeNode],
                  ...(tenantAllowed
                    ? [
                        [
                          "tenant",
                          m.scopeTenant(viewer.defaultNode as string),
                        ] as const,
                      ]
                    : []),
                ])}
              </select>`,
              tenantAllowed ? m.fScopeHint : "",
            )}${field(
              m.fNode,
              html`<select class="rp-select" name="node">
                ${options(nodes.map((n) => [n, n] as const))}
              </select>`,
              "",
              ["scope", "node"],
            )}
          </div>`,
      )}
      ${group(
        m.grpHow,
        html`${countingFields(m, NEW_MEANING)}
        ${field(
          m.fDeadline,
          html`<input
            class="rp-input"
            name="deadline"
            placeholder="2026-12-31T23:59:59Z"
          />`,
          m.fDeadlineHint,
          ["period", "cumulative"],
        )}`,
      )}
      ${group(m.grpMeasure, measurementFields(m, "kgi", NEW_MEASUREMENT))}
      <details class="rp-group rp-advanced">
        <summary>${m.grpAdvanced}</summary>
        ${field(
          m.fTimeZone,
          html`<input
            class="rp-input"
            name="time_zone"
            value="${effectiveTimeZone(viewer)}"
          />`,
        )}
        ${paceField(
          m,
          settings.default_follow_rules.default_pace_threshold_ratio,
        )}
        ${successorField(m, m.fSuccessor, people, viewer.subject, "")}
      </details>
      ${formActions(m, m.createKgi)}
    </form>`,
    m,
  );
}

export function renderKgiEditDrawer(
  kgi: RecordEntry<KgiData>,
  defaultThreshold: number,
  locale = "en",
  people: readonly PersonInfo[] = [],
): SafeHtml {
  const m = messages(locale);
  return renderDrawerShell(
    m.kgiEditTitle(kgi.data.name),
    html`<form
      class="rp-form"
      hx-post="/kgis/${encodeURIComponent(kgi.id)}/edit"
      hx-target="#app-content"
      hx-swap="innerHTML"
    >
      <input type="hidden" name="expected_version" value="${kgi.version}" />
      ${group(
        m.grpWhat,
        html`${targetField(m, kgi.data.target)}
        ${paceField(m, kgi.data.paceThreshold ?? defaultThreshold)}
        ${successorField(
          m,
          m.fSuccessorEdit,
          people,
          kgi.data.ownerId ?? null,
          kgi.data.successorId ?? "",
        )}`,
      )}
      ${group(
        m.grpMeasure,
        html`<p class="rp-hint rp-hint-warn">${m.kgiEditHint}</p>
          ${measurementFields(m, "kgi", kgi.data)} ${carryOverField(m, true)}`,
      )}
      ${formActions(m, m.saveChanges)}
    </form>`,
    m,
  );
}

export function renderKpiCreateDrawer(
  { report, duties, viewer }: LoadedReport,
  settings: ReportsPlacementSettings,
  dutyId: string | null = null,
): SafeHtml {
  const m = messages(viewer.locale);
  return renderDrawerShell(
    m.kpiCreateTitle,
    html`<form
      class="rp-form"
      hx-post="/kpis"
      hx-target="#app-content"
      hx-swap="innerHTML"
    >
      <p class="rp-hint">${m.kpiCreateHint(settings.limits.duty_kpi)}</p>
      ${group(
        m.grpWhat,
        html`${field(
            m.fDuty,
            html`<select class="rp-select" name="duty_id" required>
              ${options(
                duties
                  .filter((d) => !d.reportFollowId)
                  .map((d) => [d.id, `${d.name} (${d.node})`] as const),
                dutyId,
              )}
            </select>`,
          )}
          ${field(
            m.fServedKgi,
            html`<select class="rp-select" name="kgi_id" required>
              ${options(
                servableKgis(report.kgis, null).map(
                  (k) =>
                    [
                      k.id,
                      `${k.name} (${k.scope === "tenant" ? "Tenant" : k.node})`,
                    ] as const,
                ),
              )}
            </select>`,
          )}
          ${field(
            m.fName,
            html`<input class="rp-input" name="name" required />`,
          )}
          <div class="rp-field-row">
            ${targetField(m, null)}${unitField(m, NEW_MEANING.unit)}
          </div>
          ${directionField(m, NEW_MEANING.direction)}`,
      )}
      ${group(m.grpHow, countingFields(m, NEW_MEANING))}
      ${group(m.grpMeasure, measurementFields(m, "kpi", NEW_MEASUREMENT))}
      ${formActions(m, m.createKpi)}
    </form>`,
    m,
  );
}

export function renderKpiEditDrawer(
  { report, viewer }: LoadedReport,
  kpi: RecordEntry<KpiData>,
): SafeHtml {
  const m = messages(viewer.locale);
  const served = servableKgis(report.kgis, kpi.node);
  return renderDrawerShell(
    m.kpiEditTitle(kpi.data.name),
    html`<form
      class="rp-form"
      hx-post="/kpis/${encodeURIComponent(kpi.id)}/edit"
      hx-target="#app-content"
      hx-swap="innerHTML"
    >
      <input type="hidden" name="expected_version" value="${kpi.version}" />
      <p class="rp-hint rp-hint-warn">${m.kpiEditHint}</p>
      ${group(
        m.grpWhat,
        html`<div class="rp-field-row">
            ${targetField(m, kpi.data.target)}${unitField(m, kpi.data.unit)}
          </div>
          ${directionField(m, kpi.data.direction)}
          ${field(
            m.fServedKgi,
            html`<select class="rp-select" name="kgi_id">
              ${options(
                [
                  // The current KGI may have ended or left the view; keeping it is no change.
                  ...(served.some((k) => k.id === kpi.data.kgiId)
                    ? []
                    : [[kpi.data.kgiId, m.currentKgiGone] as const]),
                  ...served.map(
                    (k) => [k.id, `${k.name} (${k.node})`] as const,
                  ),
                ],
                kpi.data.kgiId,
              )}
            </select>`,
          )}`,
      )}
      ${group(m.grpHow, countingFields(m, kpi.data))}
      ${group(
        m.grpMeasure,
        html`${measurementFields(m, "kpi", kpi.data)}
        ${carryOverField(
          m,
          viewer.isTenantAdmin || viewer.administeredNodes.includes(kpi.node),
        )}`,
      )}
      ${formActions(m, m.saveKpi)}
    </form>`,
    m,
  );
}

export function renderMeasurementDrawer({
  report,
  viewer,
}: LoadedReport): SafeHtml {
  const m = messages(viewer.locale);
  const entry = (kind: string, k: EvaluatedKgi | EvaluatedKpi) =>
    [
      `${k.node}|${k.id}`,
      m.indicatorEntry(kind, k.name, k.unit, k.node),
    ] as const;
  return renderDrawerShell(
    m.measurementTitle,
    html`<form
      class="rp-form"
      hx-post="/measurements"
      hx-target="#app-content"
      hx-swap="innerHTML"
    >
      <p class="rp-hint">${m.manualHint}</p>
      ${field(
        m.fIndicator,
        html`<select class="rp-select" name="indicator_ref" required>
          ${options([
            ...report.kgis
              .filter((k) => k.lifecycle !== "ended")
              .map((k) => entry("KGI", k)),
            ...[...report.certifiedKpis, ...report.uncertifiedKpis].map((k) =>
              entry("KPI", k),
            ),
          ])}
        </select>`,
      )}
      ${field(
        m.fValue,
        html`<input
          class="rp-input"
          name="value"
          type="number"
          step="any"
          required
        />`,
      )}
      ${formActions(m, m.writeMeasurement)}
    </form>`,
    m,
  );
}
