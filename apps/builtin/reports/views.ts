/**
 * HTML of the Reports app (#1868). Deterministic: same input, same page.
 *
 * The page answers three questions before anything else: what waits for the
 * reader, whether the KGIs are on course, and what stopped. The nine sections
 * of decision 2 follow in their order; maintenance sits behind menus.
 */

import type { CollectionStatus, LoadedReport } from "./app_data.ts";
import {
  DAILY_CHECK_SECONDS,
  FOLLOW_TOPIC_PREFIX,
  type FollowData,
  followedDuties,
  type FollowSource,
  MAX_BATCH_MINUTES,
  MIN_BATCH_MINUTES,
} from "./follow.ts";
import { formatCount, type Lang, type Messages, messages } from "./i18n.ts";
import {
  accumulates,
  AGGREGATIONS,
  canAdministerKgi,
  countForLimit,
  type DecisionItem,
  type DutyItem,
  type EvaluatedKgi,
  type EvaluatedKpi,
  type KgiData,
  type KpiData,
  MEASUREMENT_METHODS,
  PERIODS,
  type PersonInfo,
  type RecordEntry,
  type ReportsPlacementSettings,
  type StoppedWorkItem,
  type ViewerContext,
} from "./logic.ts";

/** The bundled tool that measures from Aidash's own Tasks. */
export const BUNDLED_MEASUREMENT_TOOL =
  "aidash.reports.measure-throughput@1.0.0";
const MEASUREMENT_CRON = "0 3 * * *";
const MIN_MEASUREMENT_MINUTES = 15;
const DUTY_IDS_PER_PARAM = 25;
/** The dashboard takes 32 parameters; the fixed ones leave room for these. */
const MAX_DUTY_ID_PARAMS = 16;
/** A wait this long is marked as long. */
const LONG_WAIT_SECONDS = 86_400;
/** Rows a list shows before the rest folds. */
const LIST_LIMIT = 5;
const TABLE_LIMIT = 8;

export function escapeHtml(value: unknown): string {
  const str = value === null || value === undefined ? "" : String(value);
  return str
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

export function formatInTimeZone(
  iso: string | null | undefined,
  timeZone: string,
  locale = "en",
): string {
  if (!iso) return "—";
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return iso;
  try {
    return new Intl.DateTimeFormat(locale || "en", {
      dateStyle: "medium",
      timeStyle: "short",
      timeZone: timeZone || "UTC",
    }).format(date);
  } catch {
    return new Intl.DateTimeFormat("en", {
      dateStyle: "medium",
      timeStyle: "short",
      timeZone: "UTC",
    }).format(date);
  }
}

export function effectiveTimeZone(viewer: ViewerContext): string {
  return (
    viewer.timeZone?.trim() || viewer.tenantDefaultTimeZone?.trim() || "UTC"
  );
}

function signed(delta: number, locale: string): string {
  return `${delta > 0 ? "+" : ""}${formatCount(delta, locale)}`;
}

/** A change for a table cell; a dash when there is nothing to compare. */
function deltaCell(delta: number | null | undefined, locale: string): string {
  if (delta === null || delta === undefined || !Number.isFinite(delta)) {
    return "—";
  }
  return signed(delta, locale);
}

/** A change as a phrase; empty when there is nothing to compare. */
function deltaPhrase(
  delta: number | null | undefined,
  m: Messages,
  locale: string,
  unit = "",
): string {
  if (delta === null || delta === undefined || !Number.isFinite(delta)) {
    return "";
  }
  if (delta === 0) return m.noChange;
  return m.sincePrev(`${signed(delta, locale)}${unit ? ` ${unit}` : ""}`);
}

function formatDuration(seconds: number, lang: Lang): string {
  const units =
    lang === "ja"
      ? { s: " 秒", m: " 分", h: " 時間", d: " 日" }
      : { s: "s", m: "m", h: "h", d: "d" };
  if (!Number.isFinite(seconds) || seconds < 0) return `0${units.m}`;
  if (seconds < 60) return `${Math.floor(seconds)}${units.s}`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes}${units.m}`;
  const hours = Math.floor(minutes / 60);
  if (hours < 48) return `${hours}${units.h}`;
  return `${Math.floor(hours / 24)}${units.d}`;
}

const ICON_PATHS = {
  check: `<path d="M3 8.6l3.2 3.2L13 4.8"/>`,
  alert: `<path d="M8 2.3l6.2 10.9H1.8z"/><path d="M8 6.6v3M8 11.4v.3"/>`,
  stop: `<circle cx="8" cy="8" r="6"/><path d="M5.4 8h5.2"/>`,
  clock: `<circle cx="8" cy="8" r="6"/><path d="M8 4.8V8l2.3 1.4"/>`,
  more: `<circle cx="3.5" cy="8" r="1.1"/><circle cx="8" cy="8" r="1.1"/><circle cx="12.5" cy="8" r="1.1"/>`,
  refresh: `<path d="M13 8a5 5 0 1 1-1.5-3.6"/><path d="M13.2 2.8v2.8h-2.8"/>`,
  bell: `<path d="M4 11V7.4a4 4 0 0 1 8 0V11l1.1 1.6H2.9z"/><path d="M6.8 14.4h2.4"/>`,
  info: `<circle cx="8" cy="8" r="6"/><path d="M8 7.4v3.4M8 5.1v.3"/>`,
  dot: `<circle cx="8" cy="8" r="2.4"/>`,
} as const;

function icon(name: keyof typeof ICON_PATHS): string {
  return `<svg class="rp-icon" viewBox="0 0 16 16" aria-hidden="true" focusable="false">${ICON_PATHS[name]}</svg>`;
}

type Tone = "ok" | "warn" | "bad" | "muted";

const TONE_ICONS: Record<Tone, keyof typeof ICON_PATHS> = {
  ok: "check",
  warn: "alert",
  bad: "stop",
  muted: "dot",
};

/** A state as an icon and words, so it never rests on colour alone. */
function status(tone: Tone, label: string): string {
  return `<span class="rp-status rp-status-${tone}">${icon(TONE_ICONS[tone])}<span>${escapeHtml(label)}</span></span>`;
}

function tag(label: string, tone: Tone | "brand" | "plain" = "plain"): string {
  const cls =
    tone === "ok"
      ? " rp-badge-success"
      : tone === "warn"
        ? " rp-badge-warning"
        : tone === "bad"
          ? " rp-badge-danger"
          : tone === "brand"
            ? " rp-badge-brand"
            : "";
  return `<span class="rp-badge${cls}">${escapeHtml(label)}</span>`;
}

export function renderAlertBanner(
  message: string,
  tone: "error" | "warning" | "success" = "error",
): string {
  const toneClass =
    tone === "success"
      ? " rp-alert-success"
      : tone === "warning"
        ? " rp-alert-warning"
        : "";
  // Only a refusal interrupts a screen reader; the rest is read in turn.
  const role = tone === "error" ? "alert" : "status";
  const glyph =
    tone === "success" ? "check" : tone === "warning" ? "alert" : "stop";
  return `<div class="rp-alert${toneClass}" role="${role}"><span class="rp-alert-text">${icon(glyph)}<span>${escapeHtml(message)}</span></span></div>`;
}

/**
 * Attributes of a button that asks the dashboard to open something. The
 * dashboard opens a Card, a Run, a Drive Version or "create a Duty from a
 * template" (#1658), and nothing else.
 */
function openAttributes(
  target: "card" | "duty_template" | "duty" | "catalog_request",
  id: string,
  params: Record<string, string> = {},
): string {
  return `data-open-target="${target}" data-open-id="${escapeHtml(id)}" data-open-params="${escapeHtml(JSON.stringify(params))}"`;
}

function openButton(
  label: string,
  target: "card" | "duty_template" | "duty" | "catalog_request",
  id: string,
  params: Record<string, string> = {},
  extraClass = "",
): string {
  return `<button type="button" class="rp-btn rp-btn-sm${extraClass}" ${openAttributes(target, id, params)}>${escapeHtml(label)}</button>`;
}

function openCard(
  m: Messages,
  cardId: string,
  node: string | null,
  extraClass = "",
): string {
  return openButton(
    m.openCard,
    "card",
    cardId,
    node ? { node } : {},
    extraClass,
  );
}

/** The dashboard shows a Duty to its requester and to those who administer all. */
function openDuty(
  m: Messages,
  duty: DutyItem | null | undefined,
  viewer: ViewerContext,
  label = m.openDuty,
): string {
  return duty && (viewer.isTenantAdmin || duty.requesterId === viewer.subject)
    ? openButton(label, "duty", duty.id, { node: duty.node })
    : "";
}

/** A write names the version its button showed, so nobody acts unseen. */
function postButton(
  label: string,
  path: string,
  version: number,
  extraClass = "",
): string {
  return `<button type="button" class="rp-btn rp-btn-sm${extraClass}" hx-post="${escapeHtml(path)}" hx-vals="${escapeHtml(JSON.stringify({ expected_version: version }))}" hx-target="#app-content" hx-swap="innerHTML">${escapeHtml(label)}</button>`;
}

function drawerButton(label: string, path: string, extraClass = ""): string {
  return `<button type="button" class="rp-btn rp-btn-sm${extraClass}" hx-get="${escapeHtml(path)}" hx-target="#drawer-slot">${escapeHtml(label)}</button>`;
}

/** Rare actions, out of the reading view until asked for. */
function menu(label: string, items: readonly string[], align = ""): string {
  if (items.length === 0) return "";
  return `<details class="rp-menu${align}"><summary class="rp-btn rp-btn-ghost rp-btn-icon" aria-label="${escapeHtml(label)}" title="${escapeHtml(label)}">${icon("more")}</summary><div class="rp-menu-list">${items.join("")}</div></details>`;
}

/** The first rows of a list, and the rest behind one fold. */
function foldRows(
  rows: readonly string[],
  limit: number,
  m: Messages,
  wrap: (inner: string) => string = (inner) =>
    `<div class="rp-list">${inner}</div>`,
): string {
  if (rows.length <= limit) return wrap(rows.join(""));
  return `${wrap(rows.slice(0, limit).join(""))}<details class="rp-more"><summary>${escapeHtml(m.showMore(rows.length - limit))}</summary>${wrap(rows.slice(limit).join(""))}</details>`;
}

/**
 * The template parameters of an indicator's measurement Duty (d12, d13), or
 * null when no script measures it. The Duty acts for `requester`.
 */
export function measurementDutyParams(
  kind: "kgi" | "kpi",
  indicator: EvaluatedKgi | EvaluatedKpi,
  requester: string,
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
    script_tool: tool,
    cron: MEASUREMENT_CRON,
    time_zone: indicator.timeZone,
    min_interval_minutes: String(MIN_MEASUREMENT_MINUTES),
    requester,
  };
}

function percent(ratio: number | null): string {
  return ratio === null || !Number.isFinite(ratio)
    ? ""
    : ` ${Math.round(Math.abs(ratio) * 100)}%`;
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

function needsAttention(kgi: EvaluatedKgi, m: Messages): boolean {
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
function renderMeter(kgi: EvaluatedKgi, tone: Tone): string {
  const { currentValue: value, target } = kgi;
  if (value === null || target === null || target <= 0) {
    return `<svg class="rp-meter" viewBox="0 0 100 10" preserveAspectRatio="none" aria-hidden="true" focusable="false"><rect class="rp-meter-track" x="0" y="2" width="100" height="6"/></svg>`;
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
    `<rect class="rp-meter-track" x="0" y="2" width="100" height="6"/>`,
    `<rect class="${fillClass}" x="0" y="2" width="${lower ? Math.min(valueAt, targetAt) : valueAt}" height="6"/>`,
  ];
  if (lower && value > target) {
    parts.push(
      `<rect class="rp-meter-fill is-over" x="${targetAt}" y="2" width="${Math.round((valueAt - targetAt) * 10) / 10}" height="6"/>`,
    );
  }
  const marker = (cls: string, x: number) =>
    `<rect class="rp-meter-halo" x="${Math.max(0, Math.min(98.4, x - 0.4))}" y="0" width="1.6" height="10"/><rect class="${cls}" x="${Math.min(99.2, x)}" y="0" width="0.8" height="10"/>`;
  if (lower || value > target) parts.push(marker("rp-meter-target", targetAt));
  if (expected !== null) parts.push(marker("rp-meter-expected", expected));
  return `<svg class="rp-meter" viewBox="0 0 100 10" preserveAspectRatio="none" aria-hidden="true" focusable="false">${parts.join("")}</svg>`;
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
): string {
  const { certification } = indicator;
  const viaMarketplace = certification.marketplaceVersion;
  if (certification.state === "certified") {
    return (
      tag(
        // Certified by choosing a Marketplace measurement: say which version.
        viaMarketplace ? m.certifiedVia(viaMarketplace) : m.certified,
        "ok",
      ) + (certification.certifierLeft ? tag(m.certifierLeft) : "")
    );
  }
  if (certification.state === "invalidated") return tag(m.lapsed, "warn");
  return tag(proposedByAgent ? m.uncertifiedProposed : m.uncertified);
}

function failedNote(
  indicator: EvaluatedKgi | EvaluatedKpi,
  tz: string,
  m: Messages,
  locale: string,
): string {
  if (!indicator.latestFailedAt) return "";
  return `<p class="rp-note rp-note-warn">${icon("alert")}<span>${escapeHtml(
    m.failedNote(
      formatInTimeZone(indicator.latestFailedAt, tz, locale),
      indicator.latestFailedError || m.measurementFailed,
      formatCount(indicator.lastGoodValue, locale),
      formatInTimeZone(indicator.lastGoodAt, tz, locale),
    ),
  )}</span></p>`;
}

function renderKgiCard(
  kgi: EvaluatedKgi,
  viewer: ViewerContext,
  nameOf: (id: string) => string,
  m: Messages,
): string {
  const locale = viewer.locale;
  const tz = kgi.timeZone || effectiveTimeZone(viewer);
  const state = kgiState(kgi, m);
  const canDecide = canAdministerKgi(kgi, viewer);
  const path = `/kgis/${encodeURIComponent(kgi.id)}`;

  const items: string[] = [];
  let takeOver = "";
  if (kgi.lifecycle !== "ended") {
    const duty = measurementDutyParams("kgi", kgi, viewer.subject);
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
        `<details class="rp-confirm"><summary class="rp-btn rp-btn-sm rp-menu-item">${escapeHtml(m.endKgi)}</summary><p class="rp-note">${escapeHtml(m.endKgiConfirm)}</p>${postButton(m.endKgiDo, `${path}/end`, kgi.version, " rp-btn-danger")}</details>`,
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

  const tags: string[] = [certificationTag(kgi, m, false)];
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
      ? `<span class="rp-legend-expected">${escapeHtml(m.expectedToday(formatCount(Math.round(kgi.pace.expected * 10) / 10, locale)))}</span>`
      : "";
  const change = deltaPhrase(kgi.delta, m, locale);
  const basis = `${m.periods[kgi.period] ?? kgi.period} · ${m.aggregations[kgi.aggregation] ?? kgi.aggregation}${kgi.deadline ? ` · ${m.due(formatInTimeZone(kgi.deadline, tz, locale))}` : ""}`;
  const certReason = kgi.certification.reason
    ? `<p class="rp-note">${escapeHtml(m.certificationReason(kgi.certification.reason))}</p>`
    : "";
  const stoppedNote =
    kgi.lifecycle === "awaiting_takeover"
      ? `<p class="rp-note">${escapeHtml(m.measurementStopped)}</p>`
      : kgi.lifecycle === "ended"
        ? `<p class="rp-note">${escapeHtml(m.endedNote)}</p>`
        : "";

  return `<article id="kgi-${escapeHtml(kgi.id)}" class="rp-card rp-kgi${needsAttention(kgi, m) ? " is-attention" : ""}" tabindex="-1">
    <div class="rp-card-header">
      <div class="rp-card-heading">
        <h3 class="rp-card-title">${escapeHtml(kgi.name)}</h3>
        <span class="rp-scope">${escapeHtml(kgi.scope === "tenant" ? m.tenantKgi : m.node(kgi.node))}</span>
      </div>
      ${menu(m.actionsFor(kgi.name), items)}
    </div>
    <div class="rp-status-line">${status(state.tone, state.label)}</div>
    <div class="rp-metric-row tabular">
      <span class="rp-metric-value">${escapeHtml(formatCount(kgi.currentValue, locale))} <small>${escapeHtml(kgi.unit)}</small></span>
      <span class="rp-metric-target">${escapeHtml(targetText(kgi, m, locale))}</span>
    </div>
    ${renderMeter(kgi, state.tone)}
    <div class="rp-card-meta tabular">
      <span>${escapeHtml(basis)}</span>
      ${expected}
      ${change ? `<span>${escapeHtml(change)}</span>` : ""}
    </div>
    <div class="rp-card-tags">${tags.join("")}</div>
    ${certReason}
    ${failedNote(kgi, tz, m, locale)}
    ${stoppedNote}
    ${takeOver ? `<div class="rp-card-actions">${takeOver}</div>` : ""}
  </article>`;
}

function renderKpiCard(
  kpi: EvaluatedKpi,
  viewer: ViewerContext,
  requesterOf: (dutyId: string) => string | null,
  m: Messages,
): string {
  const locale = viewer.locale;
  const tz = kpi.timeZone || effectiveTimeZone(viewer);
  const tags: string[] = [
    certificationTag(
      kpi,
      m,
      kpi.certification.state === "uncertified" && kpi.selfReported,
    ),
  ];
  if (kpi.selfReported) {
    tags.push(
      `<span class="rp-badge rp-badge-self" title="${escapeHtml(m.selfReportedHint)}">${icon("info")}${escapeHtml(m.selfReported)}</span>`,
    );
  }
  if (kpi.kgiEnded) tags.push(tag(m.kgiEnded, "bad"));

  const canCertify =
    viewer.isTenantAdmin || viewer.administeredNodes.includes(kpi.node);
  // A KPI's measurement Duty acts for the requester of the measured Duty (d12).
  const duty =
    !kpi.kgiEnded && requesterOf(kpi.dutyId) === viewer.subject
      ? measurementDutyParams("kpi", kpi, viewer.subject)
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
    ? `<p class="rp-note">${escapeHtml(m.certificationReason(kpi.certification.reason))}</p>`
    : "";

  return `<article id="kpi-${escapeHtml(kpi.id)}" class="rp-card rp-kpi${kpi.selfReported ? " is-self-reported" : ""}">
    <div class="rp-card-header">
      <div class="rp-card-heading">
        <h3 class="rp-card-title">${escapeHtml(kpi.name)}</h3>
        <span class="rp-scope">${escapeHtml(m.servesKgi(kpi.kgiName || kpi.kgiId))} · ${escapeHtml(m.ofDuty(kpi.dutyName || kpi.dutyId))}</span>
      </div>
      ${menu(m.actionsFor(kpi.name), items)}
    </div>
    <div class="rp-metric-row tabular">
      <span class="rp-metric-value">${escapeHtml(formatCount(kpi.currentValue, locale))} <small>${escapeHtml(kpi.unit)}</small></span>
      <span class="rp-metric-target">${escapeHtml(targetText(kpi, m, locale))}${change ? ` · ${escapeHtml(change)}` : ""}</span>
    </div>
    <div class="rp-card-tags">${tags.join("")}</div>
    ${certReason}
    ${failedNote(kpi, tz, m, locale)}
  </article>`;
}

function decisionRow(d: DecisionItem, m: Messages, lang: Lang): string {
  const kind = m.decisionKinds[d.kind] ?? m.decisionOther;
  const subject = d.title ?? null;
  const long = d.waitedSeconds !== null && d.waitedSeconds >= LONG_WAIT_SECONDS;
  const wait =
    d.waitedSeconds === null
      ? m.waitingUnknown
      : m.waiting(formatDuration(d.waitedSeconds, lang));
  const action = d.cardId
    ? openCard(m, d.cardId, d.node, " rp-btn-strong")
    : d.kind === "kgi_takeover"
      ? `<a class="rp-btn rp-btn-sm rp-btn-strong" href="#kgi-${escapeHtml(d.id.replace("kgi-takeover:", ""))}">${escapeHtml(m.viewKgi)}</a>`
      : d.kind === "catalog_approval"
        ? openButton(
            m.openRequest,
            "catalog_request",
            d.id,
            d.node ? { node: d.node } : {},
            " rp-btn-strong",
          )
        : "";
  return `<div class="rp-list-item rp-decision">
    <div class="rp-item-main">
      <strong>${escapeHtml(subject || kind)}</strong>
      <div class="rp-card-meta">
        ${subject ? `<span>${escapeHtml(kind)}</span>` : ""}
        <span>${d.node === null ? escapeHtml(m.tenantWide) : escapeHtml(m.node(d.node))}</span>
      </div>
    </div>
    <span class="rp-wait tabular${long ? " is-long" : ""}">${icon("clock")}<span>${escapeHtml(wait)}</span></span>
    <div class="rp-item-action">${action}</div>
  </div>`;
}

function stoppedRow(
  s: StoppedWorkItem,
  duties: readonly DutyItem[],
  viewer: ViewerContext,
  tz: string,
  m: Messages,
  locale: string,
): string {
  const kind = m.stoppedKinds[s.kind] ?? s.kind;
  const duty =
    s.kind === "stopped_duty" ? duties.find((d) => d.id === s.dutyId) : null;
  const stop = s.dutyStop ?? null;
  const reason = s.spent
    ? m.spentOf(
        formatCount(s.spent.amount, locale),
        s.spent.hardLimit === null
          ? null
          : formatCount(s.spent.hardLimit, locale),
        s.spent.currency,
      )
    : s.dutyStop
      ? m.dutyStops[s.dutyStop]
      : s.kind === "failed_measurement"
        ? (s.error ?? m.measurementFailed)
        : m.stuckReason;
  const lastGood = s.lastGoodAt
    ? ` · ${m.lastGood(formatCount(s.lastGoodValue, locale), formatInTimeZone(s.lastGoodAt, tz, locale))}`
    : "";
  const next = stop ? m.dutyStopNext[stop] : "";
  const indicator = s.kgiId ?? s.indicatorId;
  const action = s.cardId
    ? openCard(m, s.cardId, s.node)
    : s.kind === "failed_measurement" && indicator
      ? `<a class="rp-btn rp-btn-sm" href="#${s.kgiId ? "kgi" : "kpi"}-${escapeHtml(indicator)}">${escapeHtml(m.viewIndicator)}</a>${drawerButton(m.recordValue, "/forms/measurement")}`
      : openDuty(m, duty, viewer);
  return `<div class="rp-list-item rp-stopped">
    <div class="rp-item-main">
      <strong>${escapeHtml(s.title)}</strong>
      <div class="rp-card-meta">
        ${status(s.kind === "hard_limit" ? "bad" : "warn", kind)}
        <span>${escapeHtml(s.node ?? m.tenantWide)}</span>
        <span>${escapeHtml(reason)}${escapeHtml(lastGood)}</span>
      </div>
      ${next ? `<p class="rp-note">${escapeHtml(next)}</p>` : ""}
    </div>
    <div class="rp-item-action">${action}</div>
  </div>`;
}

/** A foldable section; an empty one is a single closed line. */
function foldSection(
  id: string,
  title: string,
  count: string,
  body: string,
  empty: boolean,
  open: boolean,
  m: Messages,
): string {
  return `<details class="rp-section" data-section-id="${id}"${open && !empty ? " open" : ""}>
      <summary class="rp-section-header${empty ? " is-empty" : ""}">
        <h2 class="rp-section-title"><span class="rp-caret"></span>${escapeHtml(title)}</h2>
        ${empty ? `<span class="rp-section-none">${escapeHtml(m.none)}</span>` : `<span class="rp-badge tabular">${escapeHtml(count)}</span>`}
      </summary>
      <div class="rp-section-body">${body}</div>
    </details>`;
}

function glanceTile(
  href: string,
  tone: Tone,
  value: string,
  label: string,
  detail: string,
): string {
  return `<a class="rp-glance-tile rp-glance-${tone}" href="${href}">
      <span class="rp-glance-value tabular">${icon(TONE_ICONS[tone])}<span>${escapeHtml(value)}</span></span>
      <span class="rp-glance-label">${escapeHtml(label)}</span>
      <span class="rp-glance-detail">${escapeHtml(detail)}</span>
    </a>`;
}

/**
 * Pure HTML renderer for the exact 9 Report sections in #1868 decision 2 order.
 */
export function renderReportHtml(
  {
    report,
    people,
    duties,
    collections,
  }: Pick<LoadedReport, "report" | "people" | "duties"> & {
    collections?: readonly CollectionStatus[];
  },
  bannerHtml = "",
): string {
  const viewer = report.viewer;
  const locale = viewer.locale;
  const m = messages(locale);
  const nameOf = (id: string) =>
    people.find((p) => p.id === id)?.displayName ?? id;
  const requesterOf = (id: string) =>
    duties.find((d) => d.id === id)?.requesterId ?? null;
  const tz = effectiveTimeZone(viewer);
  const hasPrevious = report.previousReportAt !== null;
  const canSetKgi = viewer.isTenantAdmin || viewer.administeredNodes.length > 0;
  // A first KGI needs somewhere to be kept; the setup guide comes before it.
  const kgiNodeReady =
    collections === undefined ||
    collections.some(
      (c) =>
        c.kind === "kgi" &&
        c.state === "managed" &&
        (viewer.isTenantAdmin || viewer.administeredNodes.includes(c.node)),
    );
  const warningsHtml = report.limitWarnings
    .map((w) => renderAlertBanner(m.limitWarning(w), "warning"))
    .join("");

  const ignoredHtml =
    report.ignoredRecords.length === 0
      ? ""
      : `<div class="rp-alert rp-alert-warning" role="status"><span>${escapeHtml(m.leftOut)}${escapeHtml(
          report.ignoredRecords
            .slice(0, 5)
            .map(
              (r) =>
                `${r.kind} ${r.id} (${r.node}): ${m.recordProblem(r.reason)}`,
            )
            .join("; "),
        )}${report.ignoredRecords.length > 5 ? escapeHtml(m.andMore(report.ignoredRecords.length - 5)) : ""}.</span></div>`;

  // 1. Pending decisions (never folds). The longest wait comes first.
  const decisions = [...report.pendingDecisions].sort(
    (a, b) => (b.waitedSeconds ?? -1) - (a.waitedSeconds ?? -1),
  );
  const pendingHtml =
    decisions.length === 0
      ? `<p class="rp-empty rp-empty-ok">${icon("check")}<span>${escapeHtml(m.pendingEmpty)}</span></p>`
      : foldRows(
          decisions.map((d) => decisionRow(d, m, m.lang)),
          LIST_LIMIT,
          m,
        );

  // 2. KGIs (never folds)
  const proposedHtml =
    report.proposedKgis.length === 0
      ? ""
      : `<div class="rp-proposed-box">
      <p class="rp-note"><strong>${escapeHtml(m.proposedTitle)}</strong> ${escapeHtml(m.proposedHint)}</p>
      <div class="rp-list">${report.proposedKgis
        .map(
          (k) =>
            `<div class="rp-list-item"><span>${escapeHtml(k.name)} (${escapeHtml(k.node)})</span><span class="rp-badge">${escapeHtml(m.proposed)}</span></div>`,
        )
        .join("")}</div></div>`;

  const kgisHtml = `${
    report.kgis.length === 0
      ? `<div class="rp-empty-guide">
          <p class="rp-empty-title">${escapeHtml(m.kgiEmpty)}</p>
          <p class="rp-note">${escapeHtml(canSetKgi ? m.kgiEmptyHint : m.kgiEmptyNoRight)}</p>
          ${canSetKgi && kgiNodeReady ? drawerButton(m.createFirstKgi, "/forms/kgi", " rp-btn-primary") : ""}
        </div>`
      : `<div class="rp-grid rp-grid-kgi">${report.kgis.map((k) => renderKgiCard(k, viewer, nameOf, m)).join("")}</div>`
  }${proposedHtml}`;

  // 3. Certified KPIs
  const certifiedKpisHtml =
    report.certifiedKpis.length === 0
      ? `<p class="rp-empty">${escapeHtml(m.certifiedEmpty)}</p>`
      : `<div class="rp-grid">${report.certifiedKpis.map((k) => renderKpiCard(k, viewer, requesterOf, m)).join("")}</div>`;

  // 4. Stopped or failed work
  const stoppedHtml =
    report.stoppedWork.length === 0
      ? `<p class="rp-empty">${escapeHtml(m.stoppedEmpty)}</p>`
      : foldRows(
          report.stoppedWork.map((s) =>
            stoppedRow(s, duties, viewer, tz, m, locale),
          ),
          LIST_LIMIT,
          m,
        );

  // 5. Duty finished Tasks. The dashboard opens no Task list for an app
  // (#1658), so the rows carry no jump.
  const dutyRows = [...report.dutyFinishedTasks].sort(
    (a, b) => b.finishedCount - a.finishedCount,
  );
  const finishedTotal = dutyRows.reduce((sum, r) => sum + r.finishedCount, 0);
  const dutyTable = (
    rows: string,
  ) => `<div class="rp-table-wrap"><table class="rp-table">
      <thead><tr><th scope="col">${escapeHtml(m.colDuty)}</th><th scope="col">${escapeHtml(m.colNode)}</th><th scope="col" class="rp-num">${escapeHtml(m.colFinished)}</th>${hasPrevious ? `<th scope="col" class="rp-num">${escapeHtml(m.colChange)}</th>` : ""}<th scope="col"><span class="rp-sr-only">${escapeHtml(m.viewHistory)}</span></th></tr></thead>
      <tbody>${rows}</tbody></table></div>`;
  const dutyTasksHtml =
    dutyRows.length === 0
      ? `<p class="rp-empty">${escapeHtml(m.dutyTasksEmpty)}</p>`
      : foldRows(
          dutyRows.map(
            (row) => `<tr>
            <th scope="row">${escapeHtml(row.dutyName)}</th>
            <td>${escapeHtml(row.node)}</td>
            <td class="tabular rp-num">${escapeHtml(formatCount(row.finishedCount, locale))}</td>
            ${hasPrevious ? `<td class="tabular rp-num">${escapeHtml(deltaCell(row.delta, locale))}</td>` : ""}
            <td class="rp-num">${openDuty(
              m,
              duties.find((d) => d.id === row.dutyId),
              viewer,
              m.viewHistory,
            )}</td>
          </tr>`,
          ),
          TABLE_LIMIT,
          m,
          dutyTable,
        );

  const hasTasks = report.dutyFinishedTasks.some((d) => d.finishedCount > 0);
  // 6. Goal judgments. What is not met comes first; what is met folds.
  const goalCount = (j: string) =>
    report.goalJudgments.filter((g) => g.judgment === j).length;
  const goalRow = (g: (typeof report.goalJudgments)[number]) => {
    const [tone, label] =
      g.judgment === "met"
        ? (["ok", m.goalMet] as const)
        : g.judgment === "impossible"
          ? (["bad", m.goalImpossible] as const)
          : (["warn", m.goalNotYet] as const);
    return `<div class="rp-list-item">
            <div class="rp-item-main">
              <strong>${escapeHtml(g.title)}</strong>
              <div class="rp-card-meta">${status(tone, label)}<span>${escapeHtml(g.node)}</span></div>
            </div>
            <div class="rp-item-action">${g.cardId ? openCard(m, g.cardId, g.node) : ""}</div>
          </div>`;
  };
  const goalsOpen = report.goalJudgments.filter((g) => g.judgment !== "met");
  goalsOpen.sort(
    (a, b) =>
      Number(b.judgment === "impossible") - Number(a.judgment === "impossible"),
  );
  const goalsMet = report.goalJudgments.filter((g) => g.judgment === "met");
  const goalsHtml =
    report.goalJudgments.length === 0
      ? `<p class="rp-empty">${escapeHtml(report.goalJudgmentsReported || !hasTasks ? m.goalsEmpty : m.goalsUnavailable)}</p>`
      : `<p class="rp-goal-summary tabular">${status("ok", `${m.goalMet} ${goalCount("met")}`)}${status("warn", `${m.goalNotYet} ${goalCount("not_yet_met")}`)}${status("bad", `${m.goalImpossible} ${goalCount("impossible")}`)}</p>
        ${goalsOpen.length > 0 ? foldRows(goalsOpen.map(goalRow), LIST_LIMIT, m) : ""}
        ${goalsMet.length > 0 ? `<details class="rp-more"><summary>${escapeHtml(m.goalMetList(goalsMet.length))}</summary><div class="rp-list">${goalsMet.map(goalRow).join("")}</div></details>` : ""}`;

  // 7. Spend against Budget
  const currency = report.spend.currency;
  const budgetUse = (b: (typeof report.spend.budgets)[number]) => {
    const limit = b.hardLimit ?? b.softLimit;
    if (limit === null || limit <= 0) return "";
    const max = Math.max(limit, b.spent);
    const at = (n: number) => Math.round((n / max) * 1000) / 10;
    const softMark =
      b.softLimit !== null && b.hardLimit !== null
        ? `<rect class="rp-meter-halo" x="${Math.max(0, Math.min(98.4, at(b.softLimit) - 0.4))}" y="0" width="1.6" height="10"/><rect class="rp-meter-expected" x="${Math.min(99.2, at(b.softLimit))}" y="0" width="0.8" height="10"/>`
        : "";
    const cls =
      b.status === "hard_limit"
        ? " is-over"
        : b.status === "soft_limit"
          ? " is-warn"
          : " is-under";
    return `<svg class="rp-meter" viewBox="0 0 100 10" preserveAspectRatio="none" aria-hidden="true" focusable="false"><rect class="rp-meter-track" x="0" y="2" width="100" height="6"/><rect class="rp-meter-fill${cls}" x="0" y="2" width="${at(b.spent)}" height="6"/>${softMark}</svg>`;
  };
  const budgetsHtml =
    report.spend.budgets.length === 0
      ? `<p class="rp-note">${escapeHtml(m.budgetsEmpty)}</p>`
      : `<div class="rp-table-wrap"><table class="rp-table rp-table-budget">
      <thead><tr><th scope="col">${escapeHtml(m.colBudget)}</th><th scope="col">${escapeHtml(m.colScope)}</th><th scope="col">${escapeHtml(m.colWindow)}</th><th scope="col">${escapeHtml(m.colUse)}</th><th scope="col">${escapeHtml(m.colStatus)}</th></tr></thead>
      <tbody>${report.spend.budgets
        .map((b) => {
          const state =
            b.status === "hard_limit"
              ? status("bad", m.budgetHard)
              : b.status === "soft_limit"
                ? status("warn", m.budgetSoft)
                : status("ok", m.budgetOk);
          const limits = [
            b.softLimit === null
              ? null
              : m.softAt(formatCount(b.softLimit, locale)),
            b.hardLimit === null
              ? null
              : m.hardAt(formatCount(b.hardLimit, locale)),
          ].filter((x) => x !== null);
          return `<tr>
            <th scope="row">${escapeHtml(b.label)}</th>
            <td>${escapeHtml(m.budgetScopes[b.scope] ?? b.scope)}</td>
            <td>${escapeHtml(m.budgetWindows[b.period] ?? b.period)}</td>
            <td class="tabular rp-use"><span>${escapeHtml(formatCount(b.spent, locale))} ${escapeHtml(currency)}</span>${budgetUse(b)}<span class="rp-note">${escapeHtml(limits.length > 0 ? limits.join(" · ") : m.noLimit)}</span></td>
            <td>${state}</td>
          </tr>`;
        })
        .join("")}</tbody></table></div>`;

  const topSpend = Math.max(0, ...report.spend.topDuties.map((d) => d.spend));
  const topDutiesHtml =
    report.spend.topDuties.length === 0
      ? `<p class="rp-note">${escapeHtml(m.topDutiesEmpty)}</p>`
      : `<div class="rp-table-wrap"><table class="rp-table">
      <thead><tr><th scope="col">${escapeHtml(m.topDuties)}</th><th scope="col">${escapeHtml(m.colNode)}</th><th scope="col">${escapeHtml(m.colSpend)}</th>${hasPrevious ? `<th scope="col" class="rp-num">${escapeHtml(m.colChange)}</th>` : ""}</tr></thead>
      <tbody>${report.spend.topDuties
        .map(
          (d) => `<tr>
            <th scope="row">${escapeHtml(d.dutyName)}</th>
            <td>${escapeHtml(d.node)}</td>
            <td class="tabular rp-use"><span>${escapeHtml(formatCount(d.spend, locale))} ${escapeHtml(currency)}</span><svg class="rp-meter rp-meter-thin" viewBox="0 0 100 10" preserveAspectRatio="none" aria-hidden="true" focusable="false"><rect class="rp-meter-fill is-under" x="0" y="3" width="${topSpend > 0 ? Math.round((d.spend / topSpend) * 1000) / 10 : 0}" height="4"/></svg></td>
            ${hasPrevious ? `<td class="tabular rp-num">${escapeHtml(deltaCell(d.delta, locale))}</td>` : ""}
          </tr>`,
        )
        .join("")}</tbody></table></div>`;

  const spendChange = deltaPhrase(report.spend.delta, m, locale, currency);
  const spendTotal = `${formatCount(report.spend.periodTotal, locale)} ${currency}`;
  const spendHtml = `<div class="rp-metric-row tabular">
      <span class="rp-metric-value">${escapeHtml(formatCount(report.spend.periodTotal, locale))} <small>${escapeHtml(currency)}</small></span>
      <span class="rp-metric-target">${escapeHtml(m.spendSince(formatInTimeZone(report.spend.periodStart, tz, locale)))}${spendChange ? ` · ${escapeHtml(spendChange)}` : ""}</span>
    </div>
    ${report.spend.unpricedCalls > 0 ? `<p class="rp-note rp-note-warn">${icon("alert")}<span>${escapeHtml(m.unpriced(report.spend.unpricedCalls))}</span></p>` : ""}
    ${budgetsHtml}
    ${topDutiesHtml}`;
  const spendEmpty =
    report.spend.periodTotal === 0 &&
    report.spend.budgets.length === 0 &&
    report.spend.topDuties.length === 0;

  // 8. Uncertified KPIs (always folded at first)
  const uncertifiedKpisHtml =
    report.uncertifiedKpis.length === 0
      ? `<p class="rp-empty">${escapeHtml(m.uncertifiedEmpty)}</p>`
      : `<div class="rp-grid">${report.uncertifiedKpis.map((k) => renderKpiCard(k, viewer, requesterOf, m)).join("")}</div>`;

  // 9. Duties without KGI. Its requester or its Node's administrators may
  // tie one to a KGI; nobody else is offered the form.
  const hasOpenKgi = report.kgis.some((k) => k.lifecycle !== "ended");
  const canDeclare = (dutyId: string, node: string) =>
    hasOpenKgi &&
    (viewer.isTenantAdmin ||
      viewer.administeredNodes.includes(node) ||
      requesterOf(dutyId) === viewer.subject);
  const unlinkedDutiesHtml =
    report.dutiesWithoutKgi.length === 0
      ? `<p class="rp-empty">${escapeHtml(m.noKgiEmpty)}</p>`
      : foldRows(
          report.dutiesWithoutKgi.map(
            (d) => `<div class="rp-list-item">
            <div class="rp-item-main">
              <strong>${escapeHtml(d.dutyName)}</strong>
              <div class="rp-card-meta"><span>${escapeHtml(d.node)}</span><span>${escapeHtml(m.noKgiReasons[d.reason] ?? d.reason)}</span></div>
            </div>
            <div class="rp-item-action">${canDeclare(d.dutyId, d.node) ? drawerButton(m.declareKpi, `/forms/kpi?duty_id=${encodeURIComponent(d.dutyId)}`) : ""}</div>
          </div>`,
          ),
          LIST_LIMIT,
          m,
        );

  // The three answers, as counts of what the sections below hold.
  const waits = decisions.flatMap((d) =>
    d.waitedSeconds === null ? [] : [d.waitedSeconds],
  );
  const activeKgis = report.kgis.filter((k) => k.lifecycle !== "ended");
  const offCourse = activeKgis.filter((k) => needsAttention(k, m)).length;
  const stoppedKinds = [...new Set(report.stoppedWork.map((s) => s.kind))].map(
    (kind) =>
      `${m.stoppedKinds[kind] ?? kind} ${report.stoppedWork.filter((s) => s.kind === kind).length}`,
  );
  const glanceHtml = `<nav class="rp-glance" aria-label="${escapeHtml(m.glanceLabel)}">
    ${glanceTile(
      "#section-pending",
      decisions.length > 0 ? "warn" : "ok",
      formatCount(decisions.length, locale),
      m.glanceWaiting,
      decisions.length === 0
        ? m.glanceWaitingNone
        : waits.length > 0
          ? m.glanceLongest(formatDuration(Math.max(...waits), m.lang))
          : m.waitingUnknown,
    )}
    ${glanceTile(
      "#section-kgis",
      activeKgis.length === 0 ? "muted" : offCourse > 0 ? "warn" : "ok",
      activeKgis.length === 0 ? "—" : formatCount(offCourse, locale),
      m.glanceKgi,
      activeKgis.length === 0
        ? m.glanceKgiNone
        : offCourse === 0
          ? m.glanceKgiAllOk(activeKgis.length)
          : m.glanceKgiOf(activeKgis.length),
    )}
    ${glanceTile(
      "#section-stopped",
      report.stoppedWork.length > 0 ? "warn" : "ok",
      formatCount(report.stoppedWork.length, locale),
      m.glanceStopped,
      report.stoppedWork.length === 0
        ? m.glanceStoppedNone
        : stoppedKinds.slice(0, 2).join(" · ") +
            (stoppedKinds.length > 2 ? " …" : ""),
    )}
  </nav>`;

  const manageItems = [
    ...(canSetKgi
      ? [drawerButton(m.newKgi, "/forms/kgi", " rp-menu-item")]
      : []),
    drawerButton(m.newKpi, "/forms/kpi", " rp-menu-item"),
    drawerButton(m.recordValue, "/forms/measurement", " rp-menu-item"),
  ];

  return `<div class="rp-root" lang="${m.lang}">
    <header class="rp-header">
      <div class="rp-header-meta">
        <h1 class="rp-title">${escapeHtml(m.title)}</h1>
        <span class="rp-tenant">${escapeHtml(viewer.tenantName)}</span>
        <span class="rp-subtitle">${escapeHtml(m.builtAt(formatInTimeZone(report.generatedAt, tz, locale)))} · ${escapeHtml(report.previousReportAt ? m.changesSince(formatInTimeZone(report.previousReportAt, tz, locale)) : m.firstReport)}</span>
      </div>
      <div class="rp-header-actions">
        <button type="button" class="rp-btn rp-btn-sm" hx-get="/view" hx-target="#app-content" hx-swap="innerHTML" data-busy-label="${escapeHtml(m.refreshing)}">${icon("refresh")}<span>${escapeHtml(m.refresh)}</span></button>
        <button type="button" class="rp-btn rp-btn-sm" hx-get="/forms/follow" hx-target="#drawer-slot">${icon("bell")}<span>${escapeHtml(m.notify)}</span></button>
        <details class="rp-menu"><summary class="rp-btn rp-btn-sm">${escapeHtml(m.manage)}<span class="rp-caret-down" aria-hidden="true"></span></summary><div class="rp-menu-list">${manageItems.join("")}</div></details>
      </div>
    </header>
    ${bannerHtml}
    ${warningsHtml}
    ${ignoredHtml}
    ${glanceHtml}
    <span class="rp-anchor" id="section-pending"></span>
    <section class="rp-section" data-section-id="pending_decisions">
      <div class="rp-section-header">
        <h2 class="rp-section-title">${escapeHtml(m.secPending)}</h2>
        <span class="rp-badge tabular">${escapeHtml(formatCount(report.pendingDecisions.length, locale))}</span>
      </div>
      <div class="rp-section-body">${pendingHtml}</div>
    </section>
    <span class="rp-anchor" id="section-kgis"></span>
    <section class="rp-section" data-section-id="kgis">
      <div class="rp-section-header">
        <h2 class="rp-section-title">${escapeHtml(m.secKgis)}</h2>
        <span class="rp-badge tabular">${escapeHtml(formatCount(report.kgis.length, locale))}</span>
      </div>
      <div class="rp-section-body">${kgisHtml}</div>
    </section>
    ${foldSection("certified_kpis", m.secCertified, formatCount(report.certifiedKpis.length, locale), certifiedKpisHtml, report.certifiedKpis.length === 0, true, m)}
    <span class="rp-anchor" id="section-stopped"></span>
    ${foldSection("stopped_work", m.secStopped, formatCount(report.stoppedWork.length, locale), stoppedHtml, report.stoppedWork.length === 0, true, m)}
    ${foldSection("duty_finished_tasks", m.secDutyTasks, m.finishedTotal(formatCount(finishedTotal, locale)), dutyTasksHtml, dutyRows.length === 0, true, m)}
    ${foldSection("goal_judgments", m.secGoals, formatCount(report.goalJudgments.length, locale), goalsHtml, report.goalJudgments.length === 0, true, m)}
    ${foldSection("spend", m.secSpend, spendTotal, spendHtml, spendEmpty, true, m)}
    ${foldSection("uncertified_kpis", m.secUncertified, formatCount(report.uncertifiedKpis.length, locale), uncertifiedKpisHtml, report.uncertifiedKpis.length === 0, false, m)}
    ${foldSection("duties_without_kgi", m.secNoKgi, formatCount(report.dutiesWithoutKgi.length, locale), unlinkedDutiesHtml, report.dutiesWithoutKgi.length === 0, true, m)}
    <details class="rp-about">
      <summary>${icon("info")}<span>${escapeHtml(m.about)}</span></summary>
      <ul>
        <li>${escapeHtml(m.aboutNoModel)}</li>
        <li>${escapeHtml(m.aboutChange)}</li>
        <li>${escapeHtml(m.aboutTz(tz))}</li>
        <li>${escapeHtml(m.aboutRetention(report.settings.measurement_retention_months))}</li>
      </ul>
    </details>
  </div>`;
}

function renderDrawerShell(
  title: string,
  bodyHtml: string,
  m: Messages,
): string {
  return `<div class="rp-drawer-backdrop" data-drawer-close="backdrop">
    <aside class="rp-drawer" role="dialog" aria-modal="true" aria-labelledby="rp-drawer-title" lang="${m.lang}" tabindex="-1">
      <div class="rp-drawer-header">
        <h2 class="rp-title" id="rp-drawer-title">${escapeHtml(title)}</h2>
        <button type="button" class="rp-btn rp-btn-ghost rp-btn-sm" data-drawer-close="true">${escapeHtml(m.close)}</button>
      </div>
      ${bodyHtml}
    </aside>
  </div>`;
}

function options(
  entries: ReadonlyArray<readonly [string, string]>,
  selected: string | null = null,
): string {
  return entries
    .map(
      ([value, label]) =>
        `<option value="${escapeHtml(value)}"${value === selected ? " selected" : ""}>${escapeHtml(label)}</option>`,
    )
    .join("");
}

/** `showWhen` names a field and the values for which this one applies. */
function field(
  label: string,
  control: string,
  hint = "",
  showWhen: readonly [string, string] | null = null,
): string {
  const show = showWhen
    ? ` data-show-field="${escapeHtml(showWhen[0])}" data-show-values="${escapeHtml(showWhen[1])}"`
    : "";
  return `<label class="rp-field"${show}><span class="rp-label">${escapeHtml(label)}</span>${control}${hint ? `<span class="rp-hint">${escapeHtml(hint)}</span>` : ""}</label>`;
}

function group(title: string, inner: string): string {
  return `<fieldset class="rp-group"><legend>${escapeHtml(title)}</legend>${inner}</fieldset>`;
}

function radios(
  name: string,
  title: string,
  entries: ReadonlyArray<readonly [string, string]>,
  selected: string,
): string {
  return `<fieldset class="rp-field rp-radios"><legend class="rp-label">${escapeHtml(title)}</legend>${entries
    .map(
      ([value, label]) =>
        `<label class="rp-checkbox-row"><input type="radio" name="${name}" value="${escapeHtml(value)}"${value === selected ? " checked" : ""} /><span>${escapeHtml(label)}</span></label>`,
    )
    .join("")}</fieldset>`;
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

function unitField(m: Messages, unit: string): string {
  return field(
    m.fUnit,
    `<input class="rp-input" name="unit" value="${escapeHtml(unit)}" placeholder="${escapeHtml(m.fUnitPh)}" required />`,
  );
}

function directionField(m: Messages, direction: string): string {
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

function countingFields(m: Messages, current: MeaningDefaults): string {
  return `<div class="rp-field-row">${field(
    m.fPeriod,
    `<select class="rp-select" name="period">${options(
      PERIODS.map((p) => [p, m.periodOpts[p] ?? p] as const),
      current.period,
    )}</select>`,
  )}${field(
    m.fAggregation,
    `<select class="rp-select" name="aggregation">${options(
      AGGREGATIONS.map((a) => [a, m.aggOpts[a] ?? a] as const),
      current.aggregation,
    )}</select>`,
  )}</div>`;
}

function measurementFields(
  m: Messages,
  kind: "kgi" | "kpi",
  current: {
    measurementMethod: string;
    scriptToolVersion?: string | null;
    marketplaceVersion?: string | null;
  },
): string {
  const methods = METHOD_ORDER.filter(
    // No number a model wrote counts for a KGI (d10).
    (method) => kind === "kpi" || method !== "self_reported",
  );
  return [
    field(
      m.fMethod,
      `<select class="rp-select" name="measurement_method">${options(
        methods.map((method) => [method, m.methods[method]] as const),
        current.measurementMethod,
      )}</select>`,
    ),
    field(
      m.fScript,
      `<input class="rp-input rp-mono" name="script_tool_version" value="${escapeHtml(current.scriptToolVersion ?? BUNDLED_MEASUREMENT_TOOL)}" />`,
      "",
      ["measurement_method", "certified_script,aidash_records"],
    ),
    field(
      m.fMarketplace,
      `<input class="rp-input rp-mono" name="marketplace_version" value="${escapeHtml(current.marketplaceVersion ?? "")}" />`,
      "",
      ["measurement_method", "marketplace_measurement"],
    ),
  ].join("");
}

const NEW_MEANING: MeaningDefaults = {
  unit: "tasks",
  direction: "higher_is_better",
  period: "month",
  aggregation: "sum",
};
const NEW_MEASUREMENT = { measurementMethod: "certified_script" };

function targetField(m: Messages, value: number | null | undefined): string {
  return field(
    m.fTarget,
    `<input class="rp-input" name="target" type="number" step="any" value="${escapeHtml(value ?? "")}" required />`,
  );
}

function paceField(m: Messages, value: number): string {
  return field(
    m.fPace,
    `<input class="rp-input" name="pace_threshold" type="number" step="0.01" min="0.01" max="1" value="${escapeHtml(value)}" />`,
    m.fPaceHint,
  );
}

/** A successor is chosen by name where the people are known, and typed otherwise. */
function successorField(
  m: Messages,
  label: string,
  people: readonly PersonInfo[],
  self: string | null,
  current: string,
): string {
  const members = people.filter((p) => p.kind === "member" && p.id !== self);
  if (members.length === 0) {
    return field(
      label,
      `<input class="rp-input" name="successor_id" value="${escapeHtml(current)}" />`,
      m.successorHint,
    );
  }
  return field(
    label,
    `<select class="rp-select" name="successor_id">${options(
      [
        ["", m.successorNone],
        ...(current && !members.some((p) => p.id === current)
          ? [[current, current] as const]
          : []),
        ...members.map((p) => [p.id, p.displayName] as const),
      ],
      current,
    )}</select>`,
    m.successorHint,
  );
}

function formActions(m: Messages, submit: string): string {
  return `<div class="rp-form-actions"><button type="submit" class="rp-btn rp-btn-primary">${escapeHtml(submit)}</button><button type="button" class="rp-btn rp-btn-ghost" data-drawer-close="true">${escapeHtml(m.cancel)}</button></div>`;
}

function carryOverField(m: Messages, canCertify: boolean): string {
  return canCertify
    ? `<label class="rp-checkbox-row" data-show-field="measurement_method" data-show-values="marketplace_measurement"><input type="checkbox" name="carry_over" value="true" /><span>${escapeHtml(m.carryOver)}</span></label>`
    : "";
}

export function renderKgiCreateDrawer(
  { viewer, report, kpis, people }: LoadedReport,
  settings: ReportsPlacementSettings,
): string {
  const m = messages(viewer.locale);
  const tenantCount = countForLimit("tenant_kgi", "tenant", report.kgis, kpis);
  const nodes = viewer.isTenantAdmin
    ? viewer.readableNodes
    : viewer.administeredNodes;
  const tenantAllowed = viewer.isTenantAdmin && viewer.defaultNode !== null;
  if (nodes.length === 0) {
    return renderDrawerShell(
      m.kgiCreateTitle,
      `<p class="rp-hint">${escapeHtml(m.kgiNoRight)}</p>`,
      m,
    );
  }
  return renderDrawerShell(
    m.kgiCreateTitle,
    `<form class="rp-form" hx-post="/kgis" hx-target="#app-content" hx-swap="innerHTML">
      <p class="rp-hint">${escapeHtml(m.limitsHint(tenantCount, settings.limits.tenant_kgi, settings.limits.node_kgi))}</p>
      ${viewer.isTenantAdmin && viewer.defaultNode === null ? `<p class="rp-hint">${escapeHtml(m.tenantOutside)}</p>` : ""}
      ${group(
        m.grpWhat,
        `${field(m.fName, `<input class="rp-input" name="name" placeholder="${escapeHtml(m.fNamePh)}" required />`)}
        <div class="rp-field-row">${targetField(m, null)}${unitField(m, NEW_MEANING.unit)}</div>
        ${directionField(m, NEW_MEANING.direction)}
        <div class="rp-field-row">${field(
          m.fScope,
          `<select class="rp-select" name="scope">${options([
            ["node", m.scopeNode],
            ...(tenantAllowed
              ? [
                  [
                    "tenant",
                    m.scopeTenant(viewer.defaultNode as string),
                  ] as const,
                ]
              : []),
          ])}</select>`,
        )}${field(m.fNode, `<select class="rp-select" name="node">${options(nodes.map((n) => [n, n] as const))}</select>`, "", ["scope", "node"])}</div>`,
      )}
      ${group(
        m.grpHow,
        `${countingFields(m, NEW_MEANING)}
        ${field(m.fDeadline, `<input class="rp-input" name="deadline" placeholder="2026-12-31T23:59:59Z" />`, m.fDeadlineHint, ["period", "cumulative"])}`,
      )}
      ${group(m.grpMeasure, measurementFields(m, "kgi", NEW_MEASUREMENT))}
      <details class="rp-group rp-advanced"><summary>${escapeHtml(m.grpAdvanced)}</summary>
        ${field(m.fTimeZone, `<input class="rp-input" name="time_zone" value="${escapeHtml(effectiveTimeZone(viewer))}" />`)}
        ${paceField(m, settings.default_follow_rules.default_pace_threshold_ratio)}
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
): string {
  const m = messages(locale);
  return renderDrawerShell(
    m.kgiEditTitle(kgi.data.name),
    `<form class="rp-form" hx-post="/kgis/${encodeURIComponent(kgi.id)}/edit" hx-target="#app-content" hx-swap="innerHTML">
      <input type="hidden" name="expected_version" value="${escapeHtml(kgi.version)}" />
      ${group(
        m.grpWhat,
        `${targetField(m, kgi.data.target)}
        ${paceField(m, kgi.data.paceThreshold ?? defaultThreshold)}
        ${successorField(m, m.fSuccessorEdit, people, kgi.data.ownerId ?? null, kgi.data.successorId ?? "")}`,
      )}
      ${group(
        m.grpMeasure,
        `<p class="rp-hint rp-hint-warn">${escapeHtml(m.kgiEditHint)}</p>
        ${measurementFields(m, "kgi", kgi.data)}
        ${carryOverField(m, true)}`,
      )}
      ${formActions(m, m.saveChanges)}
    </form>`,
    m,
  );
}

/** The KGIs a KPI on `node` may serve: its own Node's, or a Tenant KGI. */
export function servableKgis(
  kgis: readonly EvaluatedKgi[],
  node: string | null,
): EvaluatedKgi[] {
  return kgis.filter(
    (k) =>
      k.lifecycle !== "ended" &&
      (node === null || k.scope === "tenant" || k.node === node),
  );
}

export function renderKpiCreateDrawer(
  { report, duties, viewer }: LoadedReport,
  settings: ReportsPlacementSettings,
  dutyId: string | null = null,
): string {
  const m = messages(viewer.locale);
  return renderDrawerShell(
    m.kpiCreateTitle,
    `<form class="rp-form" hx-post="/kpis" hx-target="#app-content" hx-swap="innerHTML">
      <p class="rp-hint">${escapeHtml(m.kpiCreateHint(settings.limits.duty_kpi))}</p>
      ${group(
        m.grpWhat,
        `${field(
          m.fDuty,
          `<select class="rp-select" name="duty_id" required>${options(
            duties
              .filter((d) => !d.reportFollowId)
              .map((d) => [d.id, `${d.name} (${d.node})`] as const),
            dutyId,
          )}</select>`,
        )}
        ${field(
          m.fServedKgi,
          `<select class="rp-select" name="kgi_id" required>${options(
            servableKgis(report.kgis, null).map(
              (k) =>
                [
                  k.id,
                  `${k.name} (${k.scope === "tenant" ? "Tenant" : k.node})`,
                ] as const,
            ),
          )}</select>`,
        )}
        ${field(m.fName, `<input class="rp-input" name="name" required />`)}
        <div class="rp-field-row">${targetField(m, null)}${unitField(m, NEW_MEANING.unit)}</div>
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
): string {
  const m = messages(viewer.locale);
  const served = servableKgis(report.kgis, kpi.node);
  return renderDrawerShell(
    m.kpiEditTitle(kpi.data.name),
    `<form class="rp-form" hx-post="/kpis/${encodeURIComponent(kpi.id)}/edit" hx-target="#app-content" hx-swap="innerHTML">
      <input type="hidden" name="expected_version" value="${escapeHtml(kpi.version)}" />
      <p class="rp-hint rp-hint-warn">${escapeHtml(m.kpiEditHint)}</p>
      ${group(
        m.grpWhat,
        `<div class="rp-field-row">${targetField(m, kpi.data.target)}${unitField(m, kpi.data.unit)}</div>
        ${directionField(m, kpi.data.direction)}
        ${field(
          m.fServedKgi,
          `<select class="rp-select" name="kgi_id">${options(
            [
              // The current KGI may have ended or left the view; keeping it is no change.
              ...(served.some((k) => k.id === kpi.data.kgiId)
                ? []
                : [[kpi.data.kgiId, m.currentKgiGone] as const]),
              ...served.map((k) => [k.id, `${k.name} (${k.node})`] as const),
            ],
            kpi.data.kgiId,
          )}</select>`,
        )}`,
      )}
      ${group(m.grpHow, countingFields(m, kpi.data))}
      ${group(
        m.grpMeasure,
        `${measurementFields(m, "kpi", kpi.data)}
        ${carryOverField(m, viewer.isTenantAdmin || viewer.administeredNodes.includes(kpi.node))}`,
      )}
      ${formActions(m, m.saveKpi)}
    </form>`,
    m,
  );
}

export function renderMeasurementDrawer({
  report,
  viewer,
}: LoadedReport): string {
  const m = messages(viewer.locale);
  const entry = (kind: string, k: EvaluatedKgi | EvaluatedKpi) =>
    [
      `${k.node}|${k.id}`,
      m.indicatorEntry(kind, k.name, k.unit, k.node),
    ] as const;
  return renderDrawerShell(
    m.measurementTitle,
    `<form class="rp-form" hx-post="/measurements" hx-target="#app-content" hx-swap="innerHTML">
      <p class="rp-hint">${escapeHtml(m.manualHint)}</p>
      ${field(
        m.fIndicator,
        `<select class="rp-select" name="indicator_ref" required>${options([
          ...report.kgis
            .filter((k) => k.lifecycle !== "ended")
            .map((k) => entry("KGI", k)),
          ...[...report.certifiedKpis, ...report.uncertifiedKpis].map((k) =>
            entry("KPI", k),
          ),
        ])}</select>`,
      )}
      ${field(m.fValue, `<input class="rp-input" name="value" type="number" step="any" required />`)}
      ${formActions(m, m.writeMeasurement)}
    </form>`,
    m,
  );
}

/** One of the viewer's follows, with the Record it is stored in. */
export interface OwnFollow {
  record: RecordEntry<Record<string, unknown>>;
  data: FollowData;
}

/**
 * The template parameters of a follow's Report Duty (d15-d18), or why it cannot
 * have one. Triggers and interval travel with it, so the person confirms them.
 */
export function followDutyParams(
  follow: OwnFollow,
  source: FollowSource,
  locale = "en",
): { params: Record<string, string> } | { problem: string } {
  const { data, record } = follow;
  const ids = followedDuties(data, source).map((d) => d.id);
  const chunks: string[] = [];
  for (let at = 0; at < ids.length; at += DUTY_IDS_PER_PARAM) {
    chunks.push(ids.slice(at, at + DUTY_IDS_PER_PARAM).join(","));
  }
  if (chunks.length > MAX_DUTY_ID_PARAMS) {
    return {
      problem: messages(locale).tooManyDuties(
        ids.length,
        MAX_DUTY_ID_PARAMS * DUTY_IDS_PER_PARAM,
      ),
    };
  }
  return {
    params: {
      node: record.node,
      follow_id: record.id,
      name: data.name,
      scope: data.mode,
      topic: `${FOLLOW_TOPIC_PREFIX}${record.id}`,
      trigger: "duty_completed",
      batching: data.batchMinutes === null ? "every_time" : "delayed_event",
      ...(data.batchMinutes === null
        ? {}
        : { batch_minutes: String(data.batchMinutes) }),
      daily_check_seconds: String(DAILY_CHECK_SECONDS),
      ...Object.fromEntries(
        chunks.map((chunk, i) => [
          i === 0 ? "trigger_duty_ids" : `trigger_duty_ids_${i + 1}`,
          chunk,
        ]),
      ),
    },
  };
}

export function renderFollowDutyButton(
  follow: OwnFollow,
  source: FollowSource,
  locale = "en",
): string {
  const result = followDutyParams(follow, source, locale);
  return "problem" in result
    ? `<span class="rp-note">${escapeHtml(result.problem)}</span>`
    : openButton(
        messages(locale).createReportDuty,
        "duty_template",
        "reports.follow",
        result.params,
        " rp-btn-primary",
      );
}

function describeFollow({ data }: OwnFollow, m: Messages): string {
  const scope =
    data.mode === "all_followed"
      ? m.followScopeAll
      : m.followCounts(
          data.nodeIds.length,
          data.dutyIds.length,
          data.kgiIds.length,
        );
  return `${scope} · ${data.batchMinutes === null ? m.everyCompletion : m.everyMinutes(data.batchMinutes)}`;
}

function checkboxes(
  name: string,
  title: string,
  entries: ReadonlyArray<readonly [string, string]>,
  chosen: readonly string[],
): string {
  if (entries.length === 0) return "";
  return `<fieldset class="rp-field rp-checks" data-show-field="mode" data-show-values="selected"><legend class="rp-label">${escapeHtml(title)}</legend>${entries
    .map(
      ([value, label]) =>
        `<label class="rp-checkbox-row"><input type="checkbox" name="${name}" value="${escapeHtml(value)}"${chosen.includes(value) ? " checked" : ""} /><span>${escapeHtml(label)}</span></label>`,
    )
    .join("")}</fieldset>`;
}

function followForm(
  loaded: LoadedReport,
  settings: ReportsPlacementSettings,
  editing: OwnFollow | null,
  m: Messages,
): string {
  const { viewer, report, duties } = loaded;
  const current = editing?.data;
  const batch =
    current?.batchMinutes ??
    settings.default_follow_rules.default_batch_minutes;
  const action = editing
    ? `/follows/${encodeURIComponent(editing.record.id)}/edit`
    : "/follows";
  return `<form class="rp-form" hx-post="${escapeHtml(action)}" hx-target="#app-content" hx-swap="innerHTML">
      ${editing ? `<input type="hidden" name="expected_version" value="${escapeHtml(editing.record.version)}" />` : ""}
      ${field(m.fFollowName, `<input class="rp-input" name="name" maxlength="80" value="${escapeHtml(current?.name ?? m.followDefaultName)}" required />`)}
      ${radios(
        "mode",
        m.fFollowScope,
        [
          ["all_followed", m.followAll],
          ["selected", m.followSelected],
        ],
        current?.mode ?? "all_followed",
      )}
      <p class="rp-hint" data-show-field="mode" data-show-values="all_followed">${escapeHtml(m.followAllHint)}</p>
      ${checkboxes(
        "node_ids",
        m.fNodes,
        viewer.readableNodes.map((n) => [n, n] as const),
        current?.nodeIds ?? [],
      )}
      ${checkboxes(
        "duty_ids",
        m.fDuties,
        duties
          .filter((d) => !d.reportFollowId)
          .map((d) => [d.id, `${d.name} (${d.node})`] as const),
        current?.dutyIds ?? [],
      )}
      ${checkboxes(
        "kgi_ids",
        m.fKgis,
        report.kgis.map((k) => [k.id, `${k.name} (${k.node})`] as const),
        current?.kgiIds ?? [],
      )}
      ${field(
        m.fBatch(MIN_BATCH_MINUTES, MAX_BATCH_MINUTES),
        `<input class="rp-input" name="batch_minutes" type="number" min="${MIN_BATCH_MINUTES}" max="${MAX_BATCH_MINUTES}" value="${escapeHtml(batch)}" />`,
      )}
      <label class="rp-checkbox-row">
        <input type="checkbox" name="every_time" value="true"${current && current.batchMinutes === null ? " checked" : ""} />
        <span>${escapeHtml(m.fEveryTime)}</span>
      </label>
      <p class="rp-hint">${escapeHtml(m.followPaceHint)}</p>
      ${formActions(m, editing ? m.saveFollow : m.addFollow)}
    </form>`;
}

export function renderFollowDrawer(
  loaded: LoadedReport,
  settings: ReportsPlacementSettings,
  follows: readonly OwnFollow[],
  editing: OwnFollow | null,
  problem: string | null,
): string {
  const locale = loaded.viewer.locale;
  const m = messages(locale);
  if (problem) {
    return renderDrawerShell(
      m.followTitle,
      `<p class="rp-hint">${escapeHtml(problem)}</p>`,
      m,
    );
  }
  if (editing) {
    return renderDrawerShell(
      m.followEditTitle(editing.data.name),
      followForm(loaded, settings, editing, m),
      m,
    );
  }
  const dutyOf = (id: string) =>
    loaded.duties.find((d) => d.reportFollowId === id);
  const list = follows
    .map((f) => {
      const id = encodeURIComponent(f.record.id);
      const duty = dutyOf(f.record.id);
      return `<div class="rp-list-item" data-follow-id="${escapeHtml(f.record.id)}">
        <div class="rp-item-main">
          <strong>${escapeHtml(f.data.name)}</strong>
          <div class="rp-card-meta"><span>${escapeHtml(describeFollow(f, m))}</span>${duty ? status("ok", m.reportDuty(duty.name)) : status("warn", m.noReportDuty)}</div>
        </div>
        <div class="rp-header-actions">
          ${duty ? "" : renderFollowDutyButton(f, loaded, locale)}
          <button type="button" class="rp-btn rp-btn-sm" hx-get="/forms/follow/${id}" hx-target="#drawer-slot">${escapeHtml(m.edit)}</button>
          ${postButton(m.followEnd, `/follows/${id}/end`, f.record.version)}
        </div>
      </div>`;
    })
    .join("");
  return renderDrawerShell(
    m.followTitle,
    `<p class="rp-hint">${escapeHtml(m.followHint(loaded.viewer.defaultNode ?? ""))}</p>
    ${follows.length === 0 ? "" : `<h3 class="rp-drawer-subtitle">${escapeHtml(m.followYours)}</h3><div class="rp-list">${list}</div>`}
    <h3 class="rp-drawer-subtitle">${escapeHtml(m.followNew)}</h3>
    ${followForm(loaded, settings, null, m)}`,
    m,
  );
}

/**
 * What an administrator has to do before Reports can use a Node (F1). The
 * Nodes the reader may set up share one guide; the others get one quiet line.
 */
export function renderCollectionsBanner(
  collections: readonly CollectionStatus[],
  viewer: ViewerContext,
): string {
  const m = messages(viewer.locale);
  const administers = (node: string) =>
    viewer.isTenantAdmin || viewer.administeredNodes.includes(node);
  const needed = neededCollections(collections, viewer.defaultNode);
  const banners: string[] = [];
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
      `<section class="rp-setup" aria-labelledby="rp-setup-title">
        <h2 class="rp-setup-title" id="rp-setup-title">${escapeHtml(m.setupTitle)}</h2>
        <ol class="rp-steps">
          <li class="is-current"><div><strong>${escapeHtml(m.setupStep1)}</strong><span class="rp-note">${escapeHtml(m.setupStep1Hint)}${leavesOutNotices ? escapeHtml(m.notSetUpNotices) : ""}</span></div>
            <div class="rp-header-actions">${own
              .map(
                (node) =>
                  `<button type="button" class="rp-btn rp-btn-sm rp-btn-primary" hx-post="/collections/setup" hx-vals="${escapeHtml(JSON.stringify({ node }))}" hx-target="#app-content" hx-swap="innerHTML">${escapeHtml(m.setupNode(node))}</button>`,
              )
              .join("")}</div></li>
          <li><div><strong>${escapeHtml(m.setupStep2)}</strong><span class="rp-note">${escapeHtml(m.setupStep2Hint)}</span></div></li>
          <li><div><strong>${escapeHtml(m.setupStep3)}</strong><span class="rp-note">${escapeHtml(m.setupStep3Hint)}</span></div></li>
        </ol>
      </section>`,
    );
  }
  for (const node of others) {
    banners.push(
      `<div class="rp-alert rp-alert-info" role="status"><span class="rp-alert-text">${icon("info")}<span>${escapeHtml(m.notSetUp(node))}${escapeHtml(m.askAdmin)}</span></span></div>`,
    );
  }
  for (const c of needed.filter((c) => c.state === "foreign")) {
    banners.push(
      `<div class="rp-alert rp-alert-warning" role="status"><span class="rp-alert-text">${icon("alert")}<span>${escapeHtml(m.foreign(c.node, c.kind, c.id ?? ""))}</span></span>${
        administers(c.node)
          ? ` <details class="rp-confirm rp-confirm-inline"><summary class="rp-btn rp-btn-sm">${escapeHtml(m.adopt)}</summary><p class="rp-note">${escapeHtml(m.adoptConfirm)}${c.kind === "measurement" ? escapeHtml(m.adoptConfirmMeasurement) : ""}</p><button type="button" class="rp-btn rp-btn-sm rp-btn-primary" hx-post="/collections/adopt" hx-vals="${escapeHtml(JSON.stringify({ node: c.node, kind: c.kind, collection_id: c.id }))}" hx-target="#app-content" hx-swap="innerHTML">${escapeHtml(m.adopt)}</button></details>`
          : ""
      }</div>`,
    );
  }
  return banners.join("");
}

/** The Collections a Node needs: follows live only in the default Node. */
export function neededCollections(
  collections: readonly CollectionStatus[],
  defaultNode: string | null,
): CollectionStatus[] {
  return collections.filter(
    (c) => c.kind !== "follow" || c.node === defaultNode,
  );
}

export function renderRetentionDriftBanner(
  drifted: readonly CollectionStatus[],
  desiredDays: number,
  locale = "en",
): string {
  if (drifted.length === 0) return "";
  const m = messages(locale);
  const summary = drifted
    .map(
      (c) =>
        `${c.node} (${c.retentionDays === null ? m.unset : `${c.retentionDays} d`} → ${desiredDays} d)`,
    )
    .join(", ");
  return `<div class="rp-alert rp-alert-warning" role="status"><span class="rp-alert-text">${icon("alert")}<span>${escapeHtml(m.retentionDrift(summary))}</span></span> <button type="button" class="rp-btn rp-btn-sm rp-btn-primary" hx-post="/retention/sync" hx-target="#app-content" hx-swap="innerHTML">${escapeHtml(m.retentionApply(desiredDays))}</button></div>`;
}
