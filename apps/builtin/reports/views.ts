/**
 * HTML of the Reports app (#1868). Deterministic: same input, same page.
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
import {
  AGGREGATIONS,
  canAdministerKgi,
  countForLimit,
  type EvaluatedKgi,
  type EvaluatedKpi,
  type KgiData,
  type KpiData,
  MEASUREMENT_METHODS,
  PERIODS,
  type RecordEntry,
  type ReportsPlacementSettings,
  retentionMonthsToDays,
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

function formatNumber(value: number | null | undefined): string {
  if (value === null || value === undefined || !Number.isFinite(value)) {
    return "—";
  }
  return String(value);
}

function formatDelta(delta: number | null | undefined): string {
  if (delta === null || delta === undefined || !Number.isFinite(delta)) {
    return "—";
  }
  if (delta > 0) return `+${delta}`;
  return String(delta);
}

function formatDuration(seconds: number | null): string {
  if (seconds === null) return "for an unknown time";
  if (!Number.isFinite(seconds) || seconds < 0) return "0m";
  if (seconds < 60) return `${Math.floor(seconds)}s`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes}m`;
  const hours = Math.floor(minutes / 60);
  if (hours < 48) return `${hours}h`;
  return `${Math.floor(hours / 24)}d`;
}

function progressPercent(value: number | null, target: number | null): number {
  if (value === null || target === null || target <= 0) return 0;
  return Math.min(100, Math.max(0, Math.round((value / target) * 100)));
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
  return `<div class="rp-alert${toneClass}" role="alert"><span>${escapeHtml(message)}</span></div>`;
}

/** Attributes of a button that asks the dashboard to open something. */
function openAttributes(
  target: "card" | "duty_template" | "link",
  id: string,
  params: Record<string, string> = {},
): string {
  return `data-open-target="${target}" data-open-id="${escapeHtml(id)}" data-open-params="${escapeHtml(JSON.stringify(params))}"`;
}

function openButton(
  label: string,
  target: "card" | "duty_template" | "link",
  id: string,
  params: Record<string, string> = {},
  extraClass = "",
): string {
  return `<button type="button" class="rp-btn rp-btn-sm${extraClass}" ${openAttributes(target, id, params)}>${escapeHtml(label)}</button>`;
}

function openCard(cardId: string, node: string | null): string {
  return openButton("Open Card", "card", cardId, node ? { node } : {});
}

/** A write names the version its button showed, so nobody acts unseen. */
function postButton(
  label: string,
  path: string,
  version: number,
  primary = false,
): string {
  return `<button type="button" class="rp-btn rp-btn-sm${primary ? " rp-btn-primary" : ""}" hx-post="${escapeHtml(path)}" hx-vals="${escapeHtml(JSON.stringify({ expected_version: version }))}" hx-target="#app-content" hx-swap="innerHTML">${escapeHtml(label)}</button>`;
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

function renderPaceBadge(kgi: EvaluatedKgi): string {
  if (kgi.pace.status === "behind_pace") {
    const pct =
      kgi.pace.deltaRatio !== null
        ? ` ${Math.round(kgi.pace.deltaRatio * 100)}%`
        : "";
    return `<span class="rp-badge rp-badge-warning">behind pace${escapeHtml(pct)}</span>`;
  }
  if (kgi.pace.status === "over_pace") {
    const pct =
      kgi.pace.deltaRatio !== null
        ? ` ${Math.round(kgi.pace.deltaRatio * 100)}%`
        : "";
    return `<span class="rp-badge rp-badge-warning">over pace${escapeHtml(pct)}</span>`;
  }
  if (kgi.pace.status === "on_track") {
    return `<span class="rp-badge rp-badge-success">on track</span>`;
  }
  return `<span class="rp-badge">${escapeHtml(kgi.pace.reason || "pace n/a")}</span>`;
}

function renderKgiCard(
  kgi: EvaluatedKgi,
  viewer: ViewerContext,
  nameOf: (id: string) => string,
): string {
  const tz = kgi.timeZone || effectiveTimeZone(viewer);
  const pct = progressPercent(kgi.currentValue, kgi.target);
  const fillClass =
    kgi.pace.status === "behind_pace" || kgi.pace.status === "over_pace"
      ? " is-behind"
      : kgi.lifecycle === "ended"
        ? " is-danger"
        : "";
  const badges: string[] = [
    `<span class="rp-badge rp-badge-brand">${escapeHtml(kgi.scope === "tenant" ? "Tenant KGI" : `Node: ${kgi.node}`)}</span>`,
    renderPaceBadge(kgi),
  ];
  if (kgi.lifecycle === "ended") {
    badges.push(`<span class="rp-badge rp-badge-danger">ended</span>`);
  } else if (kgi.lifecycle === "awaiting_takeover") {
    badges.push(
      `<span class="rp-badge rp-badge-warning">awaiting takeover</span>`,
    );
  } else if (kgi.lifecycle === "taken_over") {
    badges.push(
      `<span class="rp-badge">taken over by ${escapeHtml(nameOf(kgi.effectiveOwnerId))}</span>`,
    );
  }
  if (kgi.certification.state === "certified") {
    badges.push(
      `<span class="rp-badge rp-badge-success">${escapeHtml(kgi.certification.label)}</span>`,
    );
    if (kgi.certification.certifierLeft) {
      badges.push(`<span class="rp-badge">certifier left (kept)</span>`);
    }
  } else if (kgi.certification.state === "invalidated") {
    badges.push(
      `<span class="rp-badge rp-badge-warning">${escapeHtml(kgi.certification.label)}</span>`,
    );
  } else {
    badges.push(
      `<span class="rp-badge">${escapeHtml(kgi.certification.label)}</span>`,
    );
  }
  if (kgi.excludedModelCount > 0) {
    badges.push(
      `<span class="rp-badge">${escapeHtml(`${kgi.excludedModelCount} model value${kgi.excludedModelCount === 1 ? "" : "s"} excluded`)}</span>`,
    );
  }
  if (kgi.excludedToolCount > 0) {
    badges.push(
      `<span class="rp-badge">${escapeHtml(`${kgi.excludedToolCount} value${kgi.excludedToolCount === 1 ? "" : "s"} from other Script tools excluded`)}</span>`,
    );
  }

  const certReason = kgi.certification.reason
    ? `<p class="rp-note">${escapeHtml(kgi.certification.reason)}</p>`
    : "";
  const failedNote = kgi.latestFailedAt
    ? `<p class="rp-note">Measurement failed at ${escapeHtml(formatInTimeZone(kgi.latestFailedAt, tz, viewer.locale))}: ${escapeHtml(kgi.latestFailedError || "failed")}. Last good: ${escapeHtml(formatNumber(kgi.lastGoodValue))} (${escapeHtml(formatInTimeZone(kgi.lastGoodAt, tz, viewer.locale))}).</p>`
    : "";

  const canDecide = canAdministerKgi(kgi, viewer);
  const actions: string[] = [];
  if (kgi.lifecycle === "ended") {
    actions.push(
      `<span class="rp-note">Ended KGIs are never deleted or reopened.</span>`,
    );
  } else {
    const path = `/kgis/${encodeURIComponent(kgi.id)}`;
    const duty = measurementDutyParams("kgi", kgi, viewer.subject);
    // A KGI's measurement Duty acts for its setter, who has to confirm it.
    if (
      duty &&
      !kgi.measurementStopped &&
      kgi.effectiveOwnerId === viewer.subject
    ) {
      actions.push(
        openButton(
          "Measurement Duty",
          "duty_template",
          "reports.measurement",
          duty,
        ),
      );
    }
    if (canDecide) {
      actions.push(
        `<button type="button" class="rp-btn rp-btn-sm" hx-get="/forms/kgi/${encodeURIComponent(kgi.id)}" hx-target="#drawer-slot">Edit</button>`,
        postButton(
          `Certify v${kgi.version}`,
          `${path}/certify`,
          kgi.version,
          true,
        ),
        postButton("End KGI", `${path}/end`, kgi.version),
      );
      if (kgi.lifecycle === "awaiting_takeover") {
        actions.push(
          postButton("Take over", `${path}/takeover`, kgi.version, true),
        );
      }
    }
  }

  return `<article id="kgi-${escapeHtml(kgi.id)}" class="rp-card">
    <div class="rp-card-header">
      <h3 class="rp-card-title">${escapeHtml(kgi.name)}</h3>
      <div class="rp-card-meta">${badges.join("")}</div>
    </div>
    <div class="rp-metric-row tabular">
      <span class="rp-metric-value">${escapeHtml(formatNumber(kgi.currentValue))} <small>${escapeHtml(kgi.unit)}</small></span>
      <span class="rp-metric-target">target ${escapeHtml(formatNumber(kgi.target))} · Δ ${escapeHtml(formatDelta(kgi.delta))}</span>
    </div>
    <div class="rp-progress-track"><div class="rp-progress-fill${fillClass}" style="width:${pct}%"></div></div>
    <div class="rp-card-meta">
      <span>${escapeHtml(kgi.aggregation)} / ${escapeHtml(kgi.period)}${kgi.deadline ? ` (due ${escapeHtml(formatInTimeZone(kgi.deadline, tz, viewer.locale))})` : ""}</span>
      <span>TZ: ${escapeHtml(tz)}</span>
      <span>v${escapeHtml(kgi.version)}</span>
    </div>
    ${certReason}
    ${failedNote}
    <div class="rp-card-actions">${actions.join("")}</div>
  </article>`;
}

function renderKpiCard(
  kpi: EvaluatedKpi,
  viewer: ViewerContext,
  requesterOf: (dutyId: string) => string | null,
): string {
  const tz = kpi.timeZone || effectiveTimeZone(viewer);
  const badges: string[] = [];
  if (kpi.certification.state === "certified") {
    badges.push(
      `<span class="rp-badge rp-badge-success">${escapeHtml(kpi.certification.label)}</span>`,
    );
    if (kpi.certification.certifierLeft) {
      badges.push(`<span class="rp-badge">certifier left (kept)</span>`);
    }
  } else if (kpi.certification.state === "invalidated") {
    badges.push(
      `<span class="rp-badge rp-badge-warning">${escapeHtml(kpi.certification.label)}</span>`,
    );
  } else {
    badges.push(
      `<span class="rp-badge">${escapeHtml(kpi.certification.label)}</span>`,
    );
  }

  if (kpi.selfReported) {
    badges.push(`<span class="rp-badge rp-badge-warning">self-reported</span>`);
  }
  if (kpi.kgiEnded) {
    badges.push(`<span class="rp-badge rp-badge-danger">KGI ended</span>`);
  }

  const certReason = kpi.certification.reason
    ? `<p class="rp-note">${escapeHtml(kpi.certification.reason)}</p>`
    : "";
  const failedNote = kpi.latestFailedAt
    ? `<p class="rp-note">Measurement failed at ${escapeHtml(formatInTimeZone(kpi.latestFailedAt, tz, viewer.locale))}: ${escapeHtml(kpi.latestFailedError || "failed")}. Last good: ${escapeHtml(formatNumber(kpi.lastGoodValue))} (${escapeHtml(formatInTimeZone(kpi.lastGoodAt, tz, viewer.locale))}).</p>`
    : "";

  const canCertify =
    viewer.isTenantAdmin || viewer.administeredNodes.includes(kpi.node);
  // A KPI's measurement Duty acts for the requester of the measured Duty (d12).
  const duty =
    !kpi.kgiEnded && requesterOf(kpi.dutyId) === viewer.subject
      ? measurementDutyParams("kpi", kpi, viewer.subject)
      : null;

  return `<article id="kpi-${escapeHtml(kpi.id)}" class="rp-card">
    <div class="rp-card-header">
      <h3 class="rp-card-title">${escapeHtml(kpi.name)}</h3>
      <div class="rp-card-meta">${badges.join("")}</div>
    </div>
    <div class="rp-metric-row tabular">
      <span class="rp-metric-value">${escapeHtml(formatNumber(kpi.currentValue))} <small>${escapeHtml(kpi.unit)}</small></span>
      <span class="rp-metric-target">target ${escapeHtml(formatNumber(kpi.target))} · Δ ${escapeHtml(formatDelta(kpi.delta))}</span>
    </div>
    <div class="rp-card-meta">
      <span>KGI: ${escapeHtml(kpi.kgiName || kpi.kgiId)}</span>
      <span>Duty: ${escapeHtml(kpi.dutyName || kpi.dutyId)}</span>
      <span>v${escapeHtml(kpi.version)}</span>
    </div>
    ${certReason}
    ${failedNote}
    <div class="rp-card-actions">
      <button type="button" class="rp-btn rp-btn-sm" hx-get="/forms/kpi/${encodeURIComponent(kpi.id)}" hx-target="#drawer-slot">Edit</button>
      ${duty ? openButton("Measurement Duty", "duty_template", "reports.measurement", duty) : ""}
      ${canCertify ? postButton(`Certify v${kpi.version}`, `/kpis/${encodeURIComponent(kpi.id)}/certify`, kpi.version, true) : ""}
    </div>
  </article>`;
}

/**
 * Pure HTML renderer for the exact 9 Report sections in #1868 decision 2 order.
 */
export function renderReportHtml(
  {
    report,
    people,
    duties,
  }: Pick<LoadedReport, "report" | "people" | "duties">,
  bannerHtml = "",
): string {
  const viewer = report.viewer;
  const nameOf = (id: string) =>
    people.find((p) => p.id === id)?.displayName ?? id;
  const requesterOf = (id: string) =>
    duties.find((d) => d.id === id)?.requesterId ?? null;
  const tz = effectiveTimeZone(viewer);
  const warningsHtml = report.limitWarnings
    .map((w) => renderAlertBanner(w.message, "warning"))
    .join("");

  const ignoredHtml =
    report.ignoredRecords.length === 0
      ? ""
      : `<div class="rp-alert rp-alert-warning" role="alert"><span>Left out of this Report: ${escapeHtml(
          report.ignoredRecords
            .slice(0, 5)
            .map((r) => `${r.kind} ${r.id} (${r.node}): ${r.reason}`)
            .join("; "),
        )}${report.ignoredRecords.length > 5 ? ` and ${report.ignoredRecords.length - 5} more` : ""}.</span></div>`;

  // 1. Pending decisions (never folds)
  const pendingHtml =
    report.pendingDecisions.length === 0
      ? `<p class="rp-empty">Nothing waiting on your decision right now.</p>`
      : `<div class="rp-list">${report.pendingDecisions
          .map((d) => {
            const openBtn = d.cardId
              ? openCard(d.cardId, d.node)
              : d.link
                ? openButton("Open", "link", d.link)
                : d.kind === "kgi_takeover"
                  ? `<a class="rp-btn rp-btn-sm" href="#kgi-${escapeHtml(d.id.replace("kgi-takeover:", ""))}">View KGI</a>`
                  : "";
            return `<div class="rp-list-item">
            <div>
              <strong>${escapeHtml(d.title || d.kind)}</strong>
              <div class="rp-card-meta">
                <span>${escapeHtml(d.kind)}</span>
                <span>${d.node === null ? "Tenant" : `Node: ${escapeHtml(d.node)}`}</span>
                <span class="tabular">waiting ${escapeHtml(formatDuration(d.waitedSeconds))}</span>
              </div>
            </div>
            <div>${openBtn}</div>
          </div>`;
          })
          .join("")}</div>`;

  // 2. KGIs (never folds)
  const proposedHtml =
    report.proposedKgis.length === 0
      ? ""
      : `<div class="rp-proposed-box">
      <p class="rp-note"><strong>Proposed KGIs</strong> (written by non-administrators; count for nothing in totals or pace checks):</p>
      <div class="rp-list">${report.proposedKgis
        .map(
          (k) =>
            `<div class="rp-list-item"><span>${escapeHtml(k.name)} (${escapeHtml(k.node)})</span><span class="rp-badge">proposed</span></div>`,
        )
        .join("")}</div></div>`;

  const kgisHtml = `${
    report.kgis.length === 0
      ? `<p class="rp-empty">No authorized KGIs in view.</p>`
      : `<div class="rp-grid">${report.kgis.map((k) => renderKgiCard(k, viewer, nameOf)).join("")}</div>`
  }${proposedHtml}`;

  // 3. Certified KPIs (foldable, open by default)
  const certifiedKpisHtml =
    report.certifiedKpis.length === 0
      ? `<p class="rp-empty">No certified KPIs in view.</p>`
      : `<div class="rp-grid">${report.certifiedKpis.map((k) => renderKpiCard(k, viewer, requesterOf)).join("")}</div>`;

  // 4. Stopped or failed work (foldable, open by default)
  const stoppedHtml =
    report.stoppedWork.length === 0
      ? `<p class="rp-empty">No stopped Duties, stuck Tasks, Hard Limits, or failed measurements.</p>`
      : `<div class="rp-list">${report.stoppedWork
          .map((s) => {
            const badgeClass =
              s.kind === "hard_limit" ? "rp-badge-danger" : "rp-badge-warning";
            const action = s.cardId ? openCard(s.cardId, s.node) : "";
            const lastGood = s.lastGoodAt
              ? ` · last good ${escapeHtml(formatNumber(s.lastGoodValue))} (${escapeHtml(formatInTimeZone(s.lastGoodAt, tz, viewer.locale))})`
              : "";
            return `<div class="rp-list-item">
            <div>
              <strong>${escapeHtml(s.title)}</strong>
              <div class="rp-card-meta">
                <span class="rp-badge ${badgeClass}">${escapeHtml(s.kind)}</span>
                <span>${escapeHtml(s.node ?? "Tenant")}</span>
                <span>${escapeHtml(s.reason)}${lastGood}</span>
              </div>
            </div>
            <div>${action}</div>
          </div>`;
          })
          .join("")}</div>`;

  // 5. Duty finished Tasks (foldable, open by default)
  const dutyTasksHtml =
    report.dutyFinishedTasks.length === 0
      ? `<p class="rp-empty">No Duties in view.</p>`
      : `<div class="rp-table-wrap"><table class="rp-table">
      <thead><tr><th>Duty</th><th>Node</th><th>Finished</th><th>Change</th><th>Tasks</th></tr></thead>
      <tbody>${report.dutyFinishedTasks
        .map(
          (row) => `<tr>
            <td>${escapeHtml(row.dutyName)}</td>
            <td>${escapeHtml(row.node)}</td>
            <td class="tabular">${escapeHtml(row.finishedCount)}</td>
            <td class="tabular">${escapeHtml(formatDelta(row.delta))}</td>
            <td>${openButton("View list", "link", row.tasksPath)}</td>
          </tr>`,
        )
        .join("")}</tbody></table></div>`;

  const hasTasks = report.dutyFinishedTasks.some((d) => d.finishedCount > 0);
  // 6. Goal judgments (foldable, open by default)
  const goalsHtml =
    report.goalJudgments.length === 0
      ? `<p class="rp-empty">${report.goalJudgmentsReported || !hasTasks ? "No Goal judgments recorded in view." : "Aidash does not report Goal judgments to apps yet, so none are shown."}</p>`
      : `<div class="rp-list">${report.goalJudgments
          .map((g) => {
            const badgeClass =
              g.judgment === "met"
                ? "rp-badge-success"
                : g.judgment === "impossible"
                  ? "rp-badge-danger"
                  : "rp-badge-warning";
            const label =
              g.judgment === "not_yet_met" ? "not yet met" : g.judgment;
            return `<div class="rp-list-item">
            <div>
              <strong>${escapeHtml(g.title)}</strong>
              <div class="rp-card-meta"><span>${escapeHtml(g.node)}</span></div>
            </div>
            <div class="rp-header-actions">
              <span class="rp-badge ${badgeClass}">${escapeHtml(label)}</span>
              ${g.cardId ? openCard(g.cardId, g.node) : ""}
            </div>
          </div>`;
          })
          .join("")}</div>`;

  // 7. Spend against Budget (foldable, open by default)
  const budgetsHtml =
    report.spend.budgets.length === 0
      ? `<p class="rp-note">No Budget standings in view.</p>`
      : `<div class="rp-table-wrap"><table class="rp-table">
      <thead><tr><th>Scope</th><th>Budget</th><th>Window</th><th>Spent</th><th>Soft</th><th>Hard</th><th>Status</th></tr></thead>
      <tbody>${report.spend.budgets
        .map((b) => {
          const statusClass =
            b.status === "hard_limit"
              ? "rp-badge-danger"
              : b.status === "soft_limit"
                ? "rp-badge-warning"
                : "rp-badge-success";
          const statusText =
            b.status === "hard_limit"
              ? "Hard Limit"
              : b.status === "soft_limit"
                ? "Soft Limit"
                : "ok";
          return `<tr>
            <td>${escapeHtml(b.scope)}</td>
            <td>${escapeHtml(b.label)}</td>
            <td>${escapeHtml(b.period)}</td>
            <td class="tabular">${escapeHtml(b.spent)} ${escapeHtml(report.spend.currency)}</td>
            <td class="tabular">${escapeHtml(formatNumber(b.softLimit))}</td>
            <td class="tabular">${escapeHtml(formatNumber(b.hardLimit))}</td>
            <td><span class="rp-badge ${statusClass}">${escapeHtml(statusText)}</span></td>
          </tr>`;
        })
        .join("")}</tbody></table></div>`;

  const topDutiesHtml =
    report.spend.topDuties.length === 0
      ? `<p class="rp-note">No Duty spend data recorded.</p>`
      : `<div class="rp-table-wrap"><table class="rp-table">
      <thead><tr><th>Top 5 Duties</th><th>Node</th><th>Spend</th><th>Change</th></tr></thead>
      <tbody>${report.spend.topDuties
        .map(
          (d) => `<tr>
            <td>${escapeHtml(d.dutyName)}</td>
            <td>${escapeHtml(d.node)}</td>
            <td class="tabular">${escapeHtml(d.spend)} ${escapeHtml(report.spend.currency)}</td>
            <td class="tabular">${escapeHtml(formatDelta(d.delta))}</td>
          </tr>`,
        )
        .join("")}</tbody></table></div>`;

  const spendHtml = `<div class="rp-metric-row tabular">
      <span class="rp-metric-value">${escapeHtml(report.spend.periodTotal)} <small>${escapeHtml(report.spend.currency)}</small></span>
      <span class="rp-metric-target">since ${escapeHtml(formatInTimeZone(report.spend.periodStart, tz, viewer.locale))} · Δ ${escapeHtml(formatDelta(report.spend.delta))}</span>
    </div>
    ${report.spend.unpricedCalls > 0 ? `<p class="rp-note">${escapeHtml(report.spend.unpricedCalls)} model calls have no price and are not in this total.</p>` : ""}
    ${budgetsHtml}
    ${topDutiesHtml}`;

  // 8. Uncertified KPIs (foldable, FOLDED by default!)
  const uncertifiedKpisHtml =
    report.uncertifiedKpis.length === 0
      ? `<p class="rp-empty">No uncertified or lapsed KPIs.</p>`
      : `<div class="rp-grid">${report.uncertifiedKpis.map((k) => renderKpiCard(k, viewer, requesterOf)).join("")}</div>`;

  // 9. Duties without KGI (foldable, open by default)
  const unlinkedDutiesHtml =
    report.dutiesWithoutKgi.length === 0
      ? `<p class="rp-empty">Every visible Duty serves an active KGI.</p>`
      : `<div class="rp-list">${report.dutiesWithoutKgi
          .map((d) => {
            const reasonLabel =
              d.reason === "kgi_ended"
                ? "linked KGI ended — relink needed"
                : d.reason === "kgi_proposed_or_missing"
                  ? "linked KGI is proposed or outside view"
                  : "no KPI declared";
            return `<div class="rp-list-item">
            <div>
              <strong>${escapeHtml(d.dutyName)}</strong>
              <div class="rp-card-meta"><span>${escapeHtml(d.node)}</span><span>${escapeHtml(reasonLabel)}</span></div>
            </div>
            <span class="rp-badge rp-badge-warning">serving no KGI</span>
          </div>`;
          })
          .join("")}</div>`;

  return `<div class="rp-root">
    <header class="rp-header">
      <div class="rp-header-meta">
        <h1 class="rp-title">Reports</h1>
        <span class="rp-badge rp-badge-brand">${escapeHtml(viewer.tenantName)}</span>
        <span class="rp-badge">TZ: ${escapeHtml(tz)}</span>
        <span class="rp-badge">Retention: ${escapeHtml(report.settings.measurement_retention_months)} mo (${escapeHtml(retentionMonthsToDays(report.settings.measurement_retention_months))} d)</span>
        <span class="rp-subtitle">Generated ${escapeHtml(formatInTimeZone(report.generatedAt, tz, viewer.locale))} · ${report.previousReportAt ? `changes since ${escapeHtml(formatInTimeZone(report.previousReportAt, tz, viewer.locale))}` : "no earlier Report to compare with"} · no model</span>
      </div>
      <div class="rp-header-actions">
        <button type="button" class="rp-btn rp-btn-sm" hx-get="/forms/kgi" hx-target="#drawer-slot">New KGI</button>
        <button type="button" class="rp-btn rp-btn-sm" hx-get="/forms/kpi" hx-target="#drawer-slot">New KPI</button>
        <button type="button" class="rp-btn rp-btn-sm" hx-get="/forms/measurement" hx-target="#drawer-slot">Record measurement</button>
        <button type="button" class="rp-btn rp-btn-sm rp-btn-primary" hx-get="/forms/follow" hx-target="#drawer-slot">Follow</button>
      </div>
    </header>
    ${bannerHtml}
    ${warningsHtml}
    ${ignoredHtml}
    <section class="rp-section" data-section-id="pending_decisions">
      <div class="rp-section-header">
        <h2 class="rp-section-title">Pending decisions</h2>
        <span class="rp-badge tabular">${escapeHtml(report.pendingDecisions.length)}</span>
      </div>
      <div class="rp-section-body">${pendingHtml}</div>
    </section>
    <section class="rp-section" data-section-id="kgis">
      <div class="rp-section-header">
        <h2 class="rp-section-title">KGIs</h2>
        <span class="rp-badge tabular">${escapeHtml(report.kgis.length)}</span>
      </div>
      <div class="rp-section-body">${kgisHtml}</div>
    </section>
    <details class="rp-section" data-section-id="certified_kpis" open>
      <summary class="rp-section-header">
        <h2 class="rp-section-title"><span class="rp-caret"></span>Certified KPIs</h2>
        <span class="rp-badge tabular">${escapeHtml(report.certifiedKpis.length)}</span>
      </summary>
      <div class="rp-section-body">${certifiedKpisHtml}</div>
    </details>
    <details class="rp-section" data-section-id="stopped_work" open>
      <summary class="rp-section-header">
        <h2 class="rp-section-title"><span class="rp-caret"></span>Stopped or failed work</h2>
        <span class="rp-badge tabular">${escapeHtml(report.stoppedWork.length)}</span>
      </summary>
      <div class="rp-section-body">${stoppedHtml}</div>
    </details>
    <details class="rp-section" data-section-id="duty_finished_tasks" open>
      <summary class="rp-section-header">
        <h2 class="rp-section-title"><span class="rp-caret"></span>Duty finished Tasks</h2>
        <span class="rp-badge tabular">${escapeHtml(report.dutyFinishedTasks.length)}</span>
      </summary>
      <div class="rp-section-body">${dutyTasksHtml}</div>
    </details>
    <details class="rp-section" data-section-id="goal_judgments" open>
      <summary class="rp-section-header">
        <h2 class="rp-section-title"><span class="rp-caret"></span>Goal judgments</h2>
        <span class="rp-badge tabular">${escapeHtml(report.goalJudgments.length)}</span>
      </summary>
      <div class="rp-section-body">${goalsHtml}</div>
    </details>
    <details class="rp-section" data-section-id="spend" open>
      <summary class="rp-section-header">
        <h2 class="rp-section-title"><span class="rp-caret"></span>Spend against Budget</h2>
        <span class="rp-badge tabular">${escapeHtml(report.spend.periodTotal)} ${escapeHtml(report.spend.currency)}</span>
      </summary>
      <div class="rp-section-body">${spendHtml}</div>
    </details>
    <details class="rp-section" data-section-id="uncertified_kpis">
      <summary class="rp-section-header">
        <h2 class="rp-section-title"><span class="rp-caret"></span>Uncertified KPIs</h2>
        <span class="rp-badge tabular">${escapeHtml(report.uncertifiedKpis.length)}</span>
      </summary>
      <div class="rp-section-body">${uncertifiedKpisHtml}</div>
    </details>
    <details class="rp-section" data-section-id="duties_without_kgi" open>
      <summary class="rp-section-header">
        <h2 class="rp-section-title"><span class="rp-caret"></span>Duties serving no KGI</h2>
        <span class="rp-badge tabular">${escapeHtml(report.dutiesWithoutKgi.length)}</span>
      </summary>
      <div class="rp-section-body">${unlinkedDutiesHtml}</div>
    </details>
  </div>`;
}

function renderDrawerShell(title: string, bodyHtml: string): string {
  return `<div class="rp-drawer-backdrop">
    <aside class="rp-drawer" role="dialog" aria-label="${escapeHtml(title)}">
      <div class="rp-drawer-header">
        <h2 class="rp-title">${escapeHtml(title)}</h2>
        <button type="button" class="rp-btn rp-btn-ghost rp-btn-sm" data-drawer-close="true">Close</button>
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

function field(label: string, control: string): string {
  return `<label class="rp-field"><span class="rp-label">${escapeHtml(label)}</span>${control}</label>`;
}

const DIRECTION_OPTIONS = [
  ["higher_is_better", "Higher is better"],
  ["lower_is_better", "Lower is better"],
] as const;
const METHOD_LABELS: Record<string, string> = {
  certified_script: "Certified Script tool",
  marketplace_measurement: "Marketplace measurement",
  aidash_records: "Aidash records",
  manual_entry: "Manual entry",
  self_reported: "Self-reported (model)",
};
const METHOD_ORDER = [
  "certified_script",
  "marketplace_measurement",
  "aidash_records",
  "manual_entry",
  "self_reported",
] as const satisfies typeof MEASUREMENT_METHODS;

function sentence(text: string): string {
  return text.charAt(0).toUpperCase() + text.slice(1);
}

interface MeaningDefaults {
  unit: string;
  direction: string;
  period: string;
  aggregation: string;
}

function meaningFields(current: MeaningDefaults): string {
  return [
    field(
      "Unit",
      `<input class="rp-input" name="unit" value="${escapeHtml(current.unit)}" required />`,
    ),
    field(
      "Direction",
      `<select class="rp-select" name="direction">${options(DIRECTION_OPTIONS, current.direction)}</select>`,
    ),
    field(
      "Period",
      `<select class="rp-select" name="period">${options(
        PERIODS.map((p) => [p, sentence(p)] as const),
        current.period,
      )}</select>`,
    ),
    field(
      "Aggregation",
      `<select class="rp-select" name="aggregation">${options(
        AGGREGATIONS.map((a) => [a, sentence(a)] as const),
        current.aggregation,
      )}</select>`,
    ),
  ].join("");
}

function measurementFields(
  kind: "kgi" | "kpi",
  current: {
    measurementMethod: string;
    scriptToolVersion?: string | null;
    marketplaceVersion?: string | null;
  },
): string {
  const methods = METHOD_ORDER.filter(
    // No number a model wrote counts for a KGI (d10).
    (m) => kind === "kpi" || m !== "self_reported",
  );
  return [
    field(
      "Measurement method",
      `<select class="rp-select" name="measurement_method">${options(
        methods.map((m) => [m, METHOD_LABELS[m]] as const),
        current.measurementMethod,
      )}</select>`,
    ),
    field(
      "Script tool (id@version)",
      `<input class="rp-input" name="script_tool_version" value="${escapeHtml(current.scriptToolVersion ?? BUNDLED_MEASUREMENT_TOOL)}" />`,
    ),
    field(
      "Marketplace measurement (id@version)",
      `<input class="rp-input" name="marketplace_version" value="${escapeHtml(current.marketplaceVersion ?? "")}" />`,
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

function targetField(value: number | null | undefined): string {
  return field(
    "Target",
    `<input class="rp-input" name="target" type="number" step="any" value="${escapeHtml(value ?? "")}" required />`,
  );
}

function carryOverField(canCertify: boolean): string {
  return canCertify
    ? `<label class="rp-checkbox-row"><input type="checkbox" name="carry_over" value="true" /><span>Keep the Certification across this Marketplace version change (Version Carry-over)</span></label>`
    : "";
}

export function renderKgiCreateDrawer(
  { viewer, report, kpis }: LoadedReport,
  settings: ReportsPlacementSettings,
): string {
  const tenantCount = countForLimit("tenant_kgi", "tenant", report.kgis, kpis);
  const nodes = viewer.isTenantAdmin
    ? viewer.readableNodes
    : viewer.administeredNodes;
  const tenantAllowed = viewer.isTenantAdmin && viewer.defaultNode !== null;
  if (nodes.length === 0) {
    return renderDrawerShell(
      "New KGI",
      `<p class="rp-hint">KGIs are set by a Node's administrators, or by Tenant Administrators.</p>`,
    );
  }
  return renderDrawerShell(
    "New KGI",
    `<form class="rp-form" hx-post="/kgis" hx-target="#app-content" hx-swap="innerHTML">
      <p class="rp-hint">Tenant KGIs: ${escapeHtml(tenantCount)}/${escapeHtml(settings.limits.tenant_kgi)} · Node limit: ${escapeHtml(settings.limits.node_kgi)}</p>
      ${viewer.isTenantAdmin && viewer.defaultNode === null ? `<p class="rp-hint">Tenant KGIs live in the Tenant's default Node, which is outside this view.</p>` : ""}
      ${field(
        "Scope",
        `<select class="rp-select" name="scope">${options([
          ["node", "Node KGI"],
          ...(tenantAllowed
            ? [
                [
                  "tenant",
                  `Tenant KGI (default Node: ${viewer.defaultNode})`,
                ] as const,
              ]
            : []),
        ])}</select>`,
      )}
      ${field("Node", `<select class="rp-select" name="node">${options(nodes.map((n) => [n, n] as const))}</select>`)}
      ${field("Name", `<input class="rp-input" name="name" required />`)}
      ${meaningFields(NEW_MEANING)}
      ${targetField(null)}
      ${measurementFields("kgi", NEW_MEASUREMENT)}
      ${field("Time zone", `<input class="rp-input" name="time_zone" value="${escapeHtml(effectiveTimeZone(viewer))}" />`)}
      ${field("Pace threshold ratio", `<input class="rp-input" name="pace_threshold" type="number" step="0.01" min="0.01" max="1" value="${escapeHtml(settings.default_follow_rules.default_pace_threshold_ratio)}" />`)}
      ${field("Deadline (optional, ISO-8601)", `<input class="rp-input" name="deadline" placeholder="2026-12-31T23:59:59Z" />`)}
      ${field("Named successor ID (optional)", `<input class="rp-input" name="successor_id" />`)}
      <div class="rp-form-actions"><button type="submit" class="rp-btn rp-btn-primary">Create KGI</button></div>
    </form>`,
  );
}

export function renderKgiEditDrawer(
  kgi: RecordEntry<KgiData>,
  defaultThreshold: number,
): string {
  return renderDrawerShell(
    `Edit KGI: ${kgi.data.name}`,
    `<form class="rp-form" hx-post="/kgis/${encodeURIComponent(kgi.id)}/edit" hx-target="#app-content" hx-swap="innerHTML">
      <input type="hidden" name="expected_version" value="${escapeHtml(kgi.version)}" />
      <p class="rp-hint">A change to how the KGI is measured lapses its Certification for good.</p>
      ${targetField(kgi.data.target)}
      ${field("Pace threshold ratio", `<input class="rp-input" name="pace_threshold" type="number" step="0.01" min="0.01" max="1" value="${escapeHtml(kgi.data.paceThreshold ?? defaultThreshold)}" />`)}
      ${field("Named successor ID", `<input class="rp-input" name="successor_id" value="${escapeHtml(kgi.data.successorId ?? "")}" />`)}
      ${measurementFields("kgi", kgi.data)}
      ${carryOverField(true)}
      <div class="rp-form-actions"><button type="submit" class="rp-btn rp-btn-primary">Save changes</button></div>
    </form>`,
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
  { report, duties }: LoadedReport,
  settings: ReportsPlacementSettings,
): string {
  return renderDrawerShell(
    "New KPI",
    `<form class="rp-form" hx-post="/kpis" hx-target="#app-content" hx-swap="innerHTML">
      <p class="rp-hint">Duty KPI limit: ${escapeHtml(settings.limits.duty_kpi)} per Duty. The KPI lives in its Duty's Node and serves a KGI of that Node or a Tenant KGI. New KPIs appear uncertified until certified by a Node or Tenant Administrator.</p>
      ${field(
        "Duty",
        `<select class="rp-select" name="duty_id" required>${options(
          duties
            .filter((d) => !d.reportFollowId)
            .map((d) => [d.id, `${d.name} (${d.node})`] as const),
        )}</select>`,
      )}
      ${field(
        "Served KGI",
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
      ${field("Name", `<input class="rp-input" name="name" required />`)}
      ${meaningFields(NEW_MEANING)}
      ${targetField(null)}
      ${measurementFields("kpi", NEW_MEASUREMENT)}
      <div class="rp-form-actions"><button type="submit" class="rp-btn rp-btn-primary">Create KPI</button></div>
    </form>`,
  );
}

export function renderKpiEditDrawer(
  { report, viewer }: LoadedReport,
  kpi: RecordEntry<KpiData>,
): string {
  const served = servableKgis(report.kgis, kpi.node);
  return renderDrawerShell(
    `Edit KPI: ${kpi.data.name}`,
    `<form class="rp-form" hx-post="/kpis/${encodeURIComponent(kpi.id)}/edit" hx-target="#app-content" hx-swap="innerHTML">
      <input type="hidden" name="expected_version" value="${escapeHtml(kpi.version)}" />
      <p class="rp-hint">Target-only edits preserve Certification. Changing unit, direction, period, aggregation, served KGI, or measurement method lapses Certification for good.</p>
      ${targetField(kpi.data.target)}
      ${meaningFields(kpi.data)}
      ${field(
        "Served KGI",
        `<select class="rp-select" name="kgi_id">${options(
          [
            // The current KGI may have ended or left the view; keeping it is no change.
            ...(served.some((k) => k.id === kpi.data.kgiId)
              ? []
              : [
                  [
                    kpi.data.kgiId,
                    "Current KGI (ended or out of view)",
                  ] as const,
                ]),
            ...served.map((k) => [k.id, `${k.name} (${k.node})`] as const),
          ],
          kpi.data.kgiId,
        )}</select>`,
      )}
      ${measurementFields("kpi", kpi.data)}
      ${carryOverField(viewer.isTenantAdmin || viewer.administeredNodes.includes(kpi.node))}
      <div class="rp-form-actions"><button type="submit" class="rp-btn rp-btn-primary">Save KPI</button></div>
    </form>`,
  );
}

export function renderMeasurementDrawer({ report }: LoadedReport): string {
  const entry = (kind: string, k: EvaluatedKgi | EvaluatedKpi) =>
    [
      `${k.node}|${k.id}`,
      `${kind}: ${k.name} in ${k.unit} (${k.node})`,
    ] as const;
  return renderDrawerShell(
    "Record manual measurement",
    `<form class="rp-form" hx-post="/measurements" hx-target="#app-content" hx-swap="innerHTML">
      ${field(
        "Indicator",
        `<select class="rp-select" name="indicator_ref" required>${options([
          ...report.kgis
            .filter((k) => k.lifecycle !== "ended")
            .map((k) => entry("KGI", k)),
          ...[...report.certifiedKpis, ...report.uncertifiedKpis].map((k) =>
            entry("KPI", k),
          ),
        ])}</select>`,
      )}
      ${field("Value, in the indicator's unit", `<input class="rp-input" name="value" type="number" step="any" required />`)}
      <div class="rp-form-actions"><button type="submit" class="rp-btn rp-btn-primary">Write measurement</button></div>
    </form>`,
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
): { params: Record<string, string> } | { problem: string } {
  const { data, record } = follow;
  const ids = followedDuties(data, source).map((d) => d.id);
  const chunks: string[] = [];
  for (let at = 0; at < ids.length; at += DUTY_IDS_PER_PARAM) {
    chunks.push(ids.slice(at, at + DUTY_IDS_PER_PARAM).join(","));
  }
  if (chunks.length > MAX_DUTY_ID_PARAMS) {
    return {
      problem: `This follow covers ${ids.length} Duties; one Report Duty can listen to ${MAX_DUTY_ID_PARAMS * DUTY_IDS_PER_PARAM}. Select fewer.`,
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
): string {
  const result = followDutyParams(follow, source);
  return "problem" in result
    ? `<span class="rp-note">${escapeHtml(result.problem)}</span>`
    : openButton(
        "Create Report Duty",
        "duty_template",
        "reports.follow",
        result.params,
        " rp-btn-primary",
      );
}

function describeFollow({ data }: OwnFollow): string {
  const scope =
    data.mode === "all_followed"
      ? "everything followed"
      : [
          [data.nodeIds.length, "Nodes"],
          [data.dutyIds.length, "Duties"],
          [data.kgiIds.length, "KGIs"],
        ]
          .filter(([count]) => (count as number) > 0)
          .map(([count, noun]) => `${count} ${noun}`)
          .join(", ");
  return `${scope} · ${data.batchMinutes === null ? "every completion" : `every ${data.batchMinutes} min`}`;
}

function checkboxes(
  name: string,
  title: string,
  entries: ReadonlyArray<readonly [string, string]>,
  chosen: readonly string[],
): string {
  if (entries.length === 0) return "";
  return `<fieldset class="rp-field"><legend class="rp-label">${escapeHtml(title)}</legend>${entries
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
      ${field("Name", `<input class="rp-input" name="name" maxlength="80" value="${escapeHtml(current?.name ?? "My Report")}" required />`)}
      ${field(
        "Scope",
        `<select class="rp-select" name="mode">${options(
          [
            ["all_followed", "Everything followed"],
            ["selected", "Only what is selected below"],
          ],
          current?.mode,
        )}</select>`,
      )}
      ${checkboxes(
        "node_ids",
        "Nodes",
        viewer.readableNodes.map((n) => [n, n] as const),
        current?.nodeIds ?? [],
      )}
      ${checkboxes(
        "duty_ids",
        "Duties",
        duties
          .filter((d) => !d.reportFollowId)
          .map((d) => [d.id, `${d.name} (${d.node})`] as const),
        current?.dutyIds ?? [],
      )}
      ${checkboxes(
        "kgi_ids",
        "KGIs",
        report.kgis.map((k) => [k.id, `${k.name} (${k.node})`] as const),
        current?.kgiIds ?? [],
      )}
      ${field(
        `Gather Duty completions for (minutes, ${MIN_BATCH_MINUTES}–${MAX_BATCH_MINUTES})`,
        `<input class="rp-input" name="batch_minutes" type="number" min="${MIN_BATCH_MINUTES}" max="${MAX_BATCH_MINUTES}" value="${escapeHtml(batch)}" />`,
      )}
      <label class="rp-checkbox-row">
        <input type="checkbox" name="every_time" value="true"${current && current.batchMinutes === null ? " checked" : ""} />
        <span>Tell me on every Duty completion instead</span>
      </label>
      <div class="rp-form-actions">
        <button type="submit" class="rp-btn rp-btn-primary">${editing ? "Save follow" : "Add follow"}</button>
      </div>
    </form>`;
}

export function renderFollowDrawer(
  loaded: LoadedReport,
  settings: ReportsPlacementSettings,
  follows: readonly OwnFollow[],
  editing: OwnFollow | null,
  problem: string | null,
): string {
  if (problem) {
    return renderDrawerShell(
      "Follow Reports",
      `<p class="rp-hint">${escapeHtml(problem)}</p>`,
    );
  }
  if (editing) {
    return renderDrawerShell(
      `Edit follow: ${editing.data.name}`,
      followForm(loaded, settings, editing),
    );
  }
  const dutyOf = (id: string) =>
    loaded.duties.find((d) => d.reportFollowId === id);
  const list = follows
    .map((f) => {
      const id = encodeURIComponent(f.record.id);
      const duty = dutyOf(f.record.id);
      return `<div class="rp-list-item" data-follow-id="${escapeHtml(f.record.id)}">
        <div>
          <strong>${escapeHtml(f.data.name)}</strong>
          <div class="rp-card-meta"><span>${escapeHtml(describeFollow(f))}</span><span>${duty ? `Report Duty: ${escapeHtml(duty.name)}` : "no Report Duty yet"}</span></div>
        </div>
        <div class="rp-header-actions">
          ${duty ? "" : renderFollowDutyButton(f, loaded)}
          <button type="button" class="rp-btn rp-btn-sm" hx-get="/forms/follow/${id}" hx-target="#drawer-slot">Edit</button>
          ${postButton("End", `/follows/${id}/end`, f.record.version)}
        </div>
      </div>`;
    })
    .join("");
  return renderDrawerShell(
    "Follow Reports",
    `<p class="rp-hint">A follow is kept in the Tenant's default Node (${escapeHtml(loaded.viewer.defaultNode)}). Its Report Duty rings only your bell, and uses no model.</p>
    ${follows.length === 0 ? "" : `<div class="rp-list">${list}</div>`}
    ${followForm(loaded, settings, null)}`,
  );
}

/** What an administrator has to do before Reports can use a Node (F1). */
export function renderCollectionsBanner(
  collections: readonly CollectionStatus[],
  viewer: ViewerContext,
): string {
  const administers = (node: string) =>
    viewer.isTenantAdmin || viewer.administeredNodes.includes(node);
  const needed = neededCollections(collections, viewer.defaultNode);
  const banners: string[] = [];
  for (const node of new Set(needed.map((c) => c.node))) {
    const own = needed.filter((c) => c.node === node);
    const missing = own.filter((c) => c.state === "missing");
    const foreign = own.filter((c) => c.state === "foreign");
    const names = (list: readonly CollectionStatus[]) =>
      escapeHtml(list.map((c) => c.kind).join(", "));
    if (missing.length > 0) {
      banners.push(
        `<div class="rp-alert rp-alert-warning" role="alert"><span>Reports is not set up in ${escapeHtml(node)} (${names(missing)}).${missing.some((c) => c.kind === "kgi") ? " Notices leave out its Duties until it is." : ""}${administers(node) ? "" : " Ask an administrator of the Node to set it up."}</span>${
          administers(node)
            ? ` <button type="button" class="rp-btn rp-btn-sm rp-btn-primary" hx-post="/collections/setup" hx-vals="${escapeHtml(JSON.stringify({ node }))}" hx-target="#app-content" hx-swap="innerHTML">Set up</button>`
            : ""
        }</div>`,
      );
    }
    for (const c of foreign) {
      banners.push(
        `<div class="rp-alert rp-alert-warning" role="alert"><span>${escapeHtml(node)} has a Collection named "${escapeHtml(c.kind)}" that is not Reports' own (${escapeHtml(c.id)}). Reports neither reads nor changes it.</span>${
          administers(node)
            ? ` <button type="button" class="rp-btn rp-btn-sm" hx-post="/collections/adopt" hx-vals="${escapeHtml(JSON.stringify({ node, kind: c.kind, collection_id: c.id }))}" hx-confirm="${escapeHtml(`Let Reports use this Collection?${c.kind === "measurement" ? " Reports will set its retention and expire old measurements in it." : ""}`)}" hx-target="#app-content" hx-swap="innerHTML">Use it for Reports</button>`
            : ""
        }</div>`,
      );
    }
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
): string {
  if (drifted.length === 0) return "";
  const summary = drifted
    .map(
      (c) =>
        `${c.node} (${c.retentionDays === null ? "unset" : `${c.retentionDays} d`} → ${desiredDays} d)`,
    )
    .join(", ");
  return `<div class="rp-alert rp-alert-warning" role="alert"><span>Measurement retention differs from Placement settings on: ${escapeHtml(summary)}.</span> <button type="button" class="rp-btn rp-btn-sm rp-btn-primary" hx-post="/retention/sync" hx-target="#app-content" hx-swap="innerHTML">Apply retention (${escapeHtml(desiredDays)} d)</button></div>`;
}
