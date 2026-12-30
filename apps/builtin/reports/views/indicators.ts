/** KGI and KPI cards: the state, the course and what can be done about them. */

import { formatCount, type Messages } from "../domain/i18n.ts";
import {
  accumulates,
  canAdministerKgi,
  type EvaluatedKgi,
  type EvaluatedKpi,
  type ViewerContext,
} from "../domain/logic.ts";
import { effectiveTimeZone } from "../domain/viewer.ts";
import { html, joinHtml, SafeHtml } from "../lib/html.ts";
import {
  drawerButton,
  icon,
  menu,
  NOTHING,
  openButton,
  postButton,
  status,
  tag,
  type Tone,
} from "./components.ts";
import { deltaPhrase, formatInTimeZone, percent } from "./format.ts";

export const DUTY_IDS_PER_PARAM = 25;

/** The dashboard takes 32 parameters; the fixed ones leave room for these. */
export const MAX_DUTY_ID_PARAMS = 16;

/**
 * The template parameters of an indicator's measurement Duty (d12, d13), or
 * null when no script measures it. The Duty acts for the person who creates it.
 */
export function measurementDutyParams(
  kind: "kgi" | "kpi",
  indicator: EvaluatedKgi | EvaluatedKpi,
): Record<string, string> | null {
  const tool =
    indicator.measurementMethod === "marketplace_measurement"
      ? indicator.marketplaceVersion
      : indicator.measurementMethod === "certified_script" ||
          indicator.measurementMethod === "aidash_records"
        ? indicator.scriptToolVersion
        : null;
  if (!tool) return null;
  return {
    node: indicator.node,
    indicator_id: indicator.id,
    indicator_kind: kind,
    name: indicator.name,
    script_tool: tool,
    time_zone: indicator.timeZone,
  };
}

interface KgiState {
  tone: Tone;
  label: string;
  /** Counted in "KGIs off course". */
  attention: boolean;
}

/**
 * The words for a KGI's standing. The judgment is the logic's; an average or a
 * latest value is worded against its target, which is what it is compared to.
 */
function kgiState(kgi: EvaluatedKgi, m: Messages): KgiState {
  if (kgi.lifecycle === "ended") {
    return { tone: "muted", label: m.ended, attention: false };
  }
  if (kgi.lifecycle === "awaiting_takeover") {
    return { tone: "warn", label: m.awaitingTakeover, attention: true };
  }
  const { pace } = kgi;
  const direct =
    kgi.currentValue !== null && kgi.target !== null && kgi.target !== 0
      ? (kgi.currentValue - kgi.target) / Math.abs(kgi.target)
      : null;
  if (pace.status === "on_track") {
    return { tone: "ok", label: m.onTrack, attention: false };
  }
  if (pace.status === "behind_pace") {
    const label = accumulates(kgi.aggregation)
      ? m.behindPace(percent(pace.deltaRatio))
      : direct !== null && direct < 0
        ? m.belowTarget(percent(direct))
        : m.behindPace("");
    return { tone: "warn", label, attention: true };
  }
  if (pace.status === "over_pace") {
    const label = accumulates(kgi.aggregation)
      ? m.overPace(percent(pace.deltaRatio))
      : direct !== null && direct > 0
        ? m.overTarget(percent(direct))
        : m.overPace("");
    return { tone: "warn", label, attention: true };
  }
  return {
    tone: "muted",
    label: m.paceNone[pace.reason ?? ""] ?? m.paceNa,
    attention: false,
  };
}

export function needsAttention(kgi: EvaluatedKgi, m: Messages): boolean {
  return (
    kgi.lifecycle !== "ended" &&
    (kgiState(kgi, m).attention || kgi.latestFailedAt !== null)
  );
}

/**
 * The value against its target, drawn so that the direction reads at a glance:
 * a fill toward the target when higher is better, a fill under a limit line
 * when lower is better, with the overshoot marked. Where the value adds up
 * over the period, a tick shows where it is expected to be today.
 */
function renderMeter(kgi: EvaluatedKgi, tone: Tone): SafeHtml {
  const { currentValue: value, target } = kgi;
  if (value === null || target === null || target <= 0) {
    return html`<svg
      class="rp-meter"
      viewBox="0 0 100 10"
      preserveAspectRatio="none"
      aria-hidden="true"
      focusable="false"
    >
      <rect class="rp-meter-track" x="0" y="2" width="100" height="6" />
    </svg>`;
  }
  const lower = kgi.direction === "lower_is_better";
  const max = lower
    ? Math.max(target * 1.25, value * 1.08)
    : Math.max(target, value);
  const at = (n: number) =>
    Math.round(Math.min(100, Math.max(0, (n / max) * 100)) * 10) / 10;
  const valueAt = at(value);
  const targetAt = at(target);
  const expected =
    accumulates(kgi.aggregation) &&
    kgi.pace.expected !== null &&
    kgi.pace.elapsedShare !== null
      ? at(kgi.pace.expected)
      : null;
  const fillClass = lower
    ? "rp-meter-fill is-under"
    : `rp-meter-fill${tone === "warn" ? " is-warn" : ""}`;
  const parts = [
    html`<rect class="rp-meter-track" x="0" y="2" width="100" height="6" />`,
    html`<rect
      class="${fillClass}"
      x="0"
      y="2"
      width="${lower ? Math.min(valueAt, targetAt) : valueAt}"
      height="6"
    />`,
  ];
  if (lower && value > target) {
    parts.push(
      html`<rect
        class="rp-meter-fill is-over"
        x="${targetAt}"
        y="2"
        width="${Math.round((valueAt - targetAt) * 10) / 10}"
        height="6"
      />`,
    );
  }
  const marker = (cls: string, x: number) =>
    html`<rect
        class="rp-meter-halo"
        x="${Math.max(0, Math.min(98.4, x - 0.4))}"
        y="0"
        width="1.6"
        height="10"
      /><rect
        class="${cls}"
        x="${Math.min(99.2, x)}"
        y="0"
        width="0.8"
        height="10"
      />`;
  if (lower || value > target) parts.push(marker("rp-meter-target", targetAt));
  if (expected !== null) parts.push(marker("rp-meter-expected", expected));
  return html`<svg
    class="rp-meter"
    viewBox="0 0 100 10"
    preserveAspectRatio="none"
    aria-hidden="true"
    focusable="false"
  >
    ${parts}
  </svg>`;
}

function targetText(
  indicator: EvaluatedKgi | EvaluatedKpi,
  m: Messages,
  locale: string,
): string {
  const value = formatCount(indicator.target, locale);
  return indicator.direction === "lower_is_better"
    ? m.ceiling(value)
    : m.target(value);
}

function certificationTag(
  indicator: EvaluatedKgi | EvaluatedKpi,
  m: Messages,
  proposedByAgent: boolean,
): SafeHtml {
  const { certification } = indicator;
  const viaMarketplace = certification.marketplaceVersion;
  if (certification.state === "certified") {
    return joinHtml([
      tag(
        // Certified by choosing a Marketplace measurement: say which version.
        viaMarketplace ? m.certifiedVia(viaMarketplace) : m.certified,
        "ok",
      ),
      certification.certifierLeft && tag(m.certifierLeft),
    ]);
  }
  if (certification.state === "invalidated") return tag(m.lapsed, "warn");
  return tag(proposedByAgent ? m.uncertifiedProposed : m.uncertified);
}

function failedNote(
  indicator: EvaluatedKgi | EvaluatedKpi,
  tz: string,
  m: Messages,
  locale: string,
): SafeHtml {
  if (!indicator.latestFailedAt) return NOTHING;
  return html`<p class="rp-note rp-note-warn">
    ${icon("alert")}<span
      >${m.failedNote(
        formatInTimeZone(indicator.latestFailedAt, tz, locale),
        indicator.latestFailedError || m.measurementFailed,
        formatCount(indicator.lastGoodValue, locale),
        formatInTimeZone(indicator.lastGoodAt, tz, locale),
      )}</span
    >
  </p>`;
}

export function renderKgiCard(
  kgi: EvaluatedKgi,
  viewer: ViewerContext,
  nameOf: (id: string) => string,
  m: Messages,
): SafeHtml {
  const locale = viewer.locale;
  const tz = kgi.timeZone || effectiveTimeZone(viewer);
  const state = kgiState(kgi, m);
  const canDecide = canAdministerKgi(kgi, viewer);
  const path = `/kgis/${encodeURIComponent(kgi.id)}`;

  const items: SafeHtml[] = [];
  let takeOver: SafeHtml | null = null;
  if (kgi.lifecycle !== "ended") {
    const duty = measurementDutyParams("kgi", kgi);
    if (canDecide) {
      items.push(
        drawerButton(
          m.edit,
          `/forms/kgi/${encodeURIComponent(kgi.id)}`,
          " rp-menu-item",
        ),
      );
    }
    // A KGI's measurement Duty acts for its setter, who has to confirm it.
    if (
      duty &&
      !kgi.measurementStopped &&
      kgi.effectiveOwnerId === viewer.subject
    ) {
      items.push(
        openButton(
          m.measurementDuty,
          "duty_template",
          "reports.measurement",
          duty,
          " rp-menu-item",
        ),
      );
    }
    if (canDecide) {
      items.push(
        postButton(
          kgi.certification.state === "certified" ? m.certifyAgain : m.certify,
          `${path}/certify`,
          kgi.version,
          " rp-menu-item",
        ),
        html`<details class="rp-confirm">
          <summary class="rp-btn rp-btn-sm rp-menu-item">${m.endKgi}</summary>
          <p class="rp-note">${m.endKgiConfirm}</p>
          ${postButton(
            m.endKgiDo,
            `${path}/end`,
            kgi.version,
            " rp-btn-danger",
          )}
        </details>`,
      );
      if (kgi.lifecycle === "awaiting_takeover") {
        takeOver = postButton(
          m.takeOver,
          `${path}/takeover`,
          kgi.version,
          " rp-btn-primary",
        );
      }
    }
  }

  const tags: SafeHtml[] = [certificationTag(kgi, m, false)];
  if (kgi.lifecycle === "taken_over") {
    tags.push(tag(m.takenOverBy(nameOf(kgi.effectiveOwnerId))));
  }
  if (kgi.excludedModelCount > 0) {
    tags.push(tag(m.modelExcluded(kgi.excludedModelCount)));
  }
  if (kgi.excludedToolCount > 0) {
    tags.push(tag(m.toolExcluded(kgi.excludedToolCount)));
  }

  const expected =
    accumulates(kgi.aggregation) &&
    kgi.pace.expected !== null &&
    kgi.pace.elapsedShare !== null &&
    kgi.currentValue !== null
      ? html`<span class="rp-legend-expected"
          >${m.expectedToday(
            formatCount(Math.round(kgi.pace.expected * 10) / 10, locale),
          )}</span
        >`
      : "";
  const change = deltaPhrase(kgi.delta, m, locale);
  const basis = `${m.periods[kgi.period] ?? kgi.period} · ${m.aggregations[kgi.aggregation] ?? kgi.aggregation}${kgi.deadline ? ` · ${m.due(formatInTimeZone(kgi.deadline, tz, locale))}` : ""}`;
  const certReason = kgi.certification.reason
    ? html`<p class="rp-note">
        ${m.certificationReason(kgi.certification.reason)}
      </p>`
    : "";
  const stoppedNote =
    kgi.lifecycle === "awaiting_takeover"
      ? html`<p class="rp-note">${m.measurementStopped}</p>`
      : kgi.lifecycle === "ended"
        ? html`<p class="rp-note">${m.endedNote}</p>`
        : "";

  return html`<article
    id="kgi-${kgi.id}"
    class="rp-card rp-kgi${needsAttention(kgi, m) ? " is-attention" : ""}"
    tabindex="-1"
  >
    <div class="rp-card-header">
      <div class="rp-card-heading">
        <h3 class="rp-card-title">${kgi.name}</h3>
        <span class="rp-scope"
          >${kgi.scope === "tenant" ? m.tenantKgi : m.node(kgi.node)}</span
        >
      </div>
      ${menu(`menu-${kgi.id}`, m.actionsFor(kgi.name), items)}
    </div>
    <div class="rp-status-line">${status(state.tone, state.label)}</div>
    <div class="rp-metric-row tabular">
      <span class="rp-metric-value"
        >${formatCount(kgi.currentValue, locale)}
        <small>${kgi.unit}</small></span
      >
      <span class="rp-metric-target">${targetText(kgi, m, locale)}</span>
    </div>
    ${renderMeter(kgi, state.tone)}
    <div class="rp-card-meta tabular">
      <span>${basis}</span>
      ${expected} ${change ? html`<span>${change}</span>` : ""}
    </div>
    <div class="rp-card-tags">${tags}</div>
    ${certReason} ${failedNote(kgi, tz, m, locale)} ${stoppedNote}
    ${takeOver ? html`<div class="rp-card-actions">${takeOver}</div>` : ""}
  </article>`;
}

export function renderKpiCard(
  kpi: EvaluatedKpi,
  viewer: ViewerContext,
  requesterOf: (dutyId: string) => string | null,
  m: Messages,
): SafeHtml {
  const locale = viewer.locale;
  const tz = kpi.timeZone || effectiveTimeZone(viewer);
  const tags: SafeHtml[] = [certificationTag(kpi, m, kpi.agentProposed)];
  if (kpi.selfReported) {
    tags.push(
      html`<span class="rp-badge rp-badge-self" title="${m.selfReportedHint}"
        >${icon("info")}${m.selfReported}</span
      >`,
    );
  }
  if (kpi.kgiEnded) tags.push(tag(m.kgiEnded, "bad"));

  const canCertify =
    viewer.isTenantAdmin || viewer.administeredNodes.includes(kpi.node);
  // A KPI's measurement Duty acts for the requester of the measured Duty (d12).
  const duty =
    !kpi.kgiEnded && requesterOf(kpi.dutyId) === viewer.subject
      ? measurementDutyParams("kpi", kpi)
      : null;
  const items = [
    drawerButton(
      m.edit,
      `/forms/kpi/${encodeURIComponent(kpi.id)}`,
      " rp-menu-item",
    ),
    ...(duty
      ? [
          openButton(
            m.measurementDuty,
            "duty_template",
            "reports.measurement",
            duty,
            " rp-menu-item",
          ),
        ]
      : []),
    ...(canCertify
      ? [
          postButton(
            kpi.certification.state === "certified"
              ? m.certifyAgain
              : m.certify,
            `/kpis/${encodeURIComponent(kpi.id)}/certify`,
            kpi.version,
            " rp-menu-item",
          ),
        ]
      : []),
  ];
  const change = deltaPhrase(kpi.delta, m, locale);
  const certReason = kpi.certification.reason
    ? html`<p class="rp-note">
        ${m.certificationReason(kpi.certification.reason)}
      </p>`
    : "";

  return html`<article
    id="kpi-${kpi.id}"
    class="rp-card rp-kpi${kpi.selfReported ? " is-self-reported" : ""}"
  >
    <div class="rp-card-header">
      <div class="rp-card-heading">
        <h3 class="rp-card-title">${kpi.name}</h3>
        <span class="rp-scope"
          >${m.servesKgi(kpi.kgiName || kpi.kgiId)} ·
          ${m.ofDuty(kpi.dutyName || kpi.dutyId)}</span
        >
      </div>
      ${menu(`menu-${kpi.id}`, m.actionsFor(kpi.name), items)}
    </div>
    <div class="rp-metric-row tabular">
      <span class="rp-metric-value"
        >${formatCount(kpi.currentValue, locale)}
        <small>${kpi.unit}</small></span
      >
      <span class="rp-metric-target"
        >${targetText(kpi, m, locale)}${change ? ` · ${change}` : ""}</span
      >
    </div>
    <div class="rp-card-tags">${tags}</div>
    ${certReason} ${failedNote(kpi, tz, m, locale)}
  </article>`;
}
