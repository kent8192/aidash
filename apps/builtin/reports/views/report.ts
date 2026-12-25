/**
 * The Report page (#1868). Deterministic: same input, same page.
 *
 * The page answers three questions before anything else: what waits for the
 * reader, whether the KGIs are on course, and what stopped. The nine sections
 * of decision 2 follow in their order; maintenance sits behind menus.
 */

import type { CollectionStatus } from "../api/collections.ts";
import type { LoadedReport } from "../api/report.ts";
import {
  formatCount,
  type Lang,
  type Messages,
  messages,
} from "../domain/i18n.ts";
import type {
  DecisionItem,
  DutyItem,
  StoppedWorkItem,
  ViewerContext,
} from "../domain/logic.ts";
import { effectiveTimeZone } from "../domain/viewer.ts";
import { html, SafeHtml } from "../lib/html.ts";
import {
  drawerButton,
  foldRows,
  foldSection,
  glanceTile,
  icon,
  LIST_LIMIT,
  NOTHING,
  openButton,
  openCard,
  openDuty,
  renderAlertBanner,
  status,
} from "./components.ts";
import {
  deltaCell,
  deltaPhrase,
  formatDuration,
  formatInTimeZone,
} from "./format.ts";
import { needsAttention, renderKgiCard, renderKpiCard } from "./indicators.ts";

/** A wait this long is marked as long. */
const LONG_WAIT_SECONDS = 86_400;

const TABLE_LIMIT = 8;

function decisionRow(d: DecisionItem, m: Messages, lang: Lang): SafeHtml {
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
      ? html`<a
          class="rp-btn rp-btn-sm rp-btn-strong"
          href="#kgi-${d.id.replace("kgi-takeover:", "")}"
          >${m.viewKgi}</a
        >`
      : d.kind === "catalog_approval"
        ? openButton(
            m.openRequest,
            "catalog_request",
            d.id,
            d.node ? { node: d.node } : {},
            " rp-btn-strong",
          )
        : "";
  return html`<div class="rp-list-item rp-decision">
    <div class="rp-item-main">
      <strong>${subject || kind}</strong>
      <div class="rp-card-meta">
        ${subject ? html`<span>${kind}</span>` : ""}
        <span>${d.node === null ? m.tenantWide : m.node(d.node)}</span>
      </div>
    </div>
    <span class="rp-wait tabular${long ? " is-long" : ""}"
      >${icon("clock")}<span>${wait}</span></span
    >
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
): SafeHtml {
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
      ? html`<a
            class="rp-btn rp-btn-sm"
            href="#${s.kgiId ? "kgi" : "kpi"}-${indicator}"
            >${m.viewIndicator}</a
          >${drawerButton(m.recordValue, "/forms/measurement")}`
      : openDuty(m, duty, viewer);
  return html`<div class="rp-list-item rp-stopped">
    <div class="rp-item-main">
      <strong>${s.title}</strong>
      <div class="rp-card-meta">
        ${status(s.kind === "hard_limit" ? "bad" : "warn", kind)}
        <span>${s.node ?? m.tenantWide}</span>
        <span>${reason}${lastGood}</span>
      </div>
      ${next ? html`<p class="rp-note">${next}</p>` : ""}
    </div>
    <div class="rp-item-action">${action}</div>
  </div>`;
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
  banner: SafeHtml = NOTHING,
): SafeHtml {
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
  const warningsHtml = report.limitWarnings.map((w) =>
    renderAlertBanner(m.limitWarning(w), "warning"),
  );
  const ignoredHtml =
    report.ignoredRecords.length === 0
      ? ""
      : html`<div class="rp-alert rp-alert-warning" role="status">
          <span
            >${m.leftOut}${report.ignoredRecords
              .slice(0, 5)
              .map(
                (r) =>
                  `${r.kind} ${r.id} (${r.node}): ${m.recordProblem(r.reason)}`,
              )
              .join("; ")}${report.ignoredRecords.length > 5
              ? m.andMore(report.ignoredRecords.length - 5)
              : ""}.</span
          >
        </div>`;

  // 1. Pending decisions (never folds). The longest wait comes first.
  const decisions = [...report.pendingDecisions].sort(
    (a, b) => (b.waitedSeconds ?? -1) - (a.waitedSeconds ?? -1),
  );
  const pendingHtml =
    decisions.length === 0
      ? html`<p class="rp-empty rp-empty-ok">
          ${icon("check")}<span>${m.pendingEmpty}</span>
        </p>`
      : foldRows(
          decisions.map((d) => decisionRow(d, m, m.lang)),
          LIST_LIMIT,
          m,
        );

  // 2. KGIs (never folds)
  const proposedHtml =
    report.proposedKgis.length === 0
      ? ""
      : html`<div class="rp-proposed-box">
          <p class="rp-note">
            <strong>${m.proposedTitle}</strong> ${m.proposedHint}
          </p>
          <div class="rp-list">
            ${report.proposedKgis.map(
              (k) =>
                html`<div class="rp-list-item">
                  <span>${k.name} (${k.node})</span
                  ><span class="rp-badge">${m.proposed}</span>
                </div>`,
            )}
          </div>
        </div>`;

  const kgisHtml = html`${report.kgis.length === 0
    ? html`<div class="rp-empty-guide">
        <p class="rp-empty-title">${m.kgiEmpty}</p>
        <p class="rp-note">${canSetKgi ? m.kgiEmptyHint : m.kgiEmptyNoRight}</p>
        ${canSetKgi && kgiNodeReady
          ? drawerButton(m.createFirstKgi, "/forms/kgi", " rp-btn-primary")
          : ""}
      </div>`
    : html`<div class="rp-grid rp-grid-kgi">
        ${report.kgis.map((k) => renderKgiCard(k, viewer, nameOf, m))}
      </div>`}${proposedHtml}`;

  // 3. Certified KPIs
  const certifiedKpisHtml =
    report.certifiedKpis.length === 0
      ? html`<p class="rp-empty">${m.certifiedEmpty}</p>`
      : html`<div class="rp-grid">
          ${report.certifiedKpis.map((k) =>
            renderKpiCard(k, viewer, requesterOf, m),
          )}
        </div>`;

  // 4. Stopped or failed work
  const stoppedHtml =
    report.stoppedWork.length === 0
      ? html`<p class="rp-empty">${m.stoppedEmpty}</p>`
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
  const dutyTable = (rows: readonly SafeHtml[]) =>
    html`<div class="rp-table-wrap">
      <table class="rp-table">
        <thead>
          <tr>
            <th scope="col">${m.colDuty}</th>
            <th scope="col">${m.colNode}</th>
            <th scope="col" class="rp-num">${m.colFinished}</th>
            ${hasPrevious
              ? html`<th scope="col" class="rp-num">${m.colChange}</th>`
              : ""}
            <th scope="col">
              <span class="rp-sr-only">${m.viewHistory}</span>
            </th>
          </tr>
        </thead>
        <tbody>
          ${rows}
        </tbody>
      </table>
    </div>`;
  const dutyTasksHtml =
    dutyRows.length === 0
      ? html`<p class="rp-empty">${m.dutyTasksEmpty}</p>`
      : foldRows(
          dutyRows.map(
            (row) =>
              html`<tr>
                <th scope="row">${row.dutyName}</th>
                <td>${row.node}</td>
                <td class="tabular rp-num">
                  ${formatCount(row.finishedCount, locale)}
                </td>
                ${hasPrevious
                  ? html`<td class="tabular rp-num">
                      ${deltaCell(row.delta, locale)}
                    </td>`
                  : ""}
                <td class="rp-num">
                  ${openDuty(
                    m,
                    duties.find((d) => d.id === row.dutyId),
                    viewer,
                    m.viewHistory,
                  )}
                </td>
              </tr>`,
          ),
          TABLE_LIMIT,
          m,
          dutyTable,
        );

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
    return html`<div class="rp-list-item">
      <div class="rp-item-main">
        <strong>${g.title}</strong>
        <div class="rp-card-meta">
          ${status(tone, label)}<span>${g.node}</span>
        </div>
      </div>
      <div class="rp-item-action">
        ${g.cardId ? openCard(m, g.cardId, g.node) : ""}
      </div>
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
      ? html`<p class="rp-empty">${m.goalsEmpty}</p>`
      : html`<p class="rp-goal-summary tabular">
            ${status("ok", `${m.goalMet} ${goalCount("met")}`)}${status(
              "warn",
              `${m.goalNotYet} ${goalCount("not_yet_met")}`,
            )}${status("bad", `${m.goalImpossible} ${goalCount("impossible")}`)}
          </p>
          ${goalsOpen.length > 0
            ? foldRows(goalsOpen.map(goalRow), LIST_LIMIT, m)
            : ""}
          ${goalsMet.length > 0
            ? html`<details class="rp-more">
                <summary>${m.goalMetList(goalsMet.length)}</summary>
                <div class="rp-list">${goalsMet.map(goalRow)}</div>
              </details>`
            : ""}`;

  // 7. Spend against Budget
  const currency = report.spend.currency;
  const budgetUse = (b: (typeof report.spend.budgets)[number]) => {
    const limit = b.hardLimit ?? b.softLimit;
    if (limit === null || limit <= 0) return "";
    const max = Math.max(limit, b.spent);
    const at = (n: number) => Math.round((n / max) * 1000) / 10;
    const softMark =
      b.softLimit !== null && b.hardLimit !== null
        ? html`<rect
              class="rp-meter-halo"
              x="${Math.max(0, Math.min(98.4, at(b.softLimit) - 0.4))}"
              y="0"
              width="1.6"
              height="10"
            /><rect
              class="rp-meter-expected"
              x="${Math.min(99.2, at(b.softLimit))}"
              y="0"
              width="0.8"
              height="10"
            />`
        : "";
    const cls =
      b.status === "hard_limit"
        ? " is-over"
        : b.status === "soft_limit"
          ? " is-warn"
          : " is-under";
    return html`<svg
      class="rp-meter"
      viewBox="0 0 100 10"
      preserveAspectRatio="none"
      aria-hidden="true"
      focusable="false"
    >
      <rect class="rp-meter-track" x="0" y="2" width="100" height="6" />
      <rect
        class="rp-meter-fill${cls}"
        x="0"
        y="2"
        width="${at(b.spent)}"
        height="6"
      />
      ${softMark}
    </svg>`;
  };
  const budgetsHtml =
    report.spend.budgets.length === 0
      ? html`<p class="rp-note">${m.budgetsEmpty}</p>`
      : html`<div class="rp-table-wrap">
          <table class="rp-table rp-table-budget">
            <thead>
              <tr>
                <th scope="col">${m.colBudget}</th>
                <th scope="col">${m.colScope}</th>
                <th scope="col">${m.colWindow}</th>
                <th scope="col">${m.colUse}</th>
                <th scope="col">${m.colStatus}</th>
              </tr>
            </thead>
            <tbody>
              ${report.spend.budgets.map((b) => {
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
                return html`<tr>
                  <th scope="row">${b.label}</th>
                  <td>${m.budgetScopes[b.scope] ?? b.scope}</td>
                  <td>${m.budgetWindows[b.period] ?? b.period}</td>
                  <td class="tabular rp-use">
                    <span>${formatCount(b.spent, locale)} ${currency}</span
                    >${budgetUse(b)}<span class="rp-note"
                      >${limits.length > 0
                        ? limits.join(" · ")
                        : m.noLimit}</span
                    >
                  </td>
                  <td>${state}</td>
                </tr>`;
              })}
            </tbody>
          </table>
        </div>`;

  const topSpend = Math.max(0, ...report.spend.topDuties.map((d) => d.spend));
  const topDutiesHtml =
    report.spend.topDuties.length === 0
      ? html`<p class="rp-note">${m.topDutiesEmpty}</p>`
      : html`<div class="rp-table-wrap">
          <table class="rp-table">
            <thead>
              <tr>
                <th scope="col">${m.topDuties}</th>
                <th scope="col">${m.colNode}</th>
                <th scope="col">${m.colSpend}</th>
                ${hasPrevious
                  ? html`<th scope="col" class="rp-num">${m.colChange}</th>`
                  : ""}
              </tr>
            </thead>
            <tbody>
              ${report.spend.topDuties.map(
                (d) =>
                  html`<tr>
                    <th scope="row">${d.dutyName}</th>
                    <td>${d.node}</td>
                    <td class="tabular rp-use">
                      <span>${formatCount(d.spend, locale)} ${currency}</span
                      ><svg
                        class="rp-meter rp-meter-thin"
                        viewBox="0 0 100 10"
                        preserveAspectRatio="none"
                        aria-hidden="true"
                        focusable="false"
                      >
                        <rect
                          class="rp-meter-fill is-under"
                          x="0"
                          y="3"
                          width="${topSpend > 0
                            ? Math.round((d.spend / topSpend) * 1000) / 10
                            : 0}"
                          height="4"
                        />
                      </svg>
                    </td>
                    ${hasPrevious
                      ? html`<td class="tabular rp-num">
                          ${deltaCell(d.delta, locale)}
                        </td>`
                      : ""}
                  </tr>`,
              )}
            </tbody>
          </table>
        </div>`;

  const spendChange = deltaPhrase(report.spend.delta, m, locale, currency);
  const spendTotal = `${formatCount(report.spend.periodTotal, locale)} ${currency}`;
  const spendHtml = html`<div class="rp-metric-row tabular">
      <span class="rp-metric-value"
        >${formatCount(report.spend.periodTotal, locale)}
        <small>${currency}</small></span
      >
      <span class="rp-metric-target"
        >${m.spendSince(
          formatInTimeZone(report.spend.periodStart, tz, locale),
        )}${spendChange ? ` · ${spendChange}` : ""}</span
      >
    </div>
    ${report.spend.unpricedCalls > 0
      ? html`<p class="rp-note rp-note-warn">
          ${icon("alert")}<span>${m.unpriced(report.spend.unpricedCalls)}</span>
        </p>`
      : ""}
    ${budgetsHtml} ${topDutiesHtml}`;
  const spendEmpty =
    report.spend.periodTotal === 0 &&
    report.spend.budgets.length === 0 &&
    report.spend.topDuties.length === 0;

  // 8. Uncertified KPIs (always folded at first)
  const uncertifiedKpisHtml =
    report.uncertifiedKpis.length === 0
      ? html`<p class="rp-empty">${m.uncertifiedEmpty}</p>`
      : html`<div class="rp-grid">
          ${report.uncertifiedKpis.map((k) =>
            renderKpiCard(k, viewer, requesterOf, m),
          )}
        </div>`;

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
      ? html`<p class="rp-empty">${m.noKgiEmpty}</p>`
      : foldRows(
          report.dutiesWithoutKgi.map(
            (d) =>
              html`<div class="rp-list-item">
                <div class="rp-item-main">
                  <strong>${d.dutyName}</strong>
                  <div class="rp-card-meta">
                    <span>${d.node}</span
                    ><span>${m.noKgiReasons[d.reason] ?? d.reason}</span>
                  </div>
                </div>
                <div class="rp-item-action">
                  ${canDeclare(d.dutyId, d.node)
                    ? drawerButton(
                        m.declareKpi,
                        `/forms/kpi?duty_id=${encodeURIComponent(d.dutyId)}`,
                      )
                    : ""}
                </div>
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
  const glanceHtml = html`<nav class="rp-glance" aria-label="${m.glanceLabel}">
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

  return html`<div class="rp-root" lang="${m.lang}">
    <header class="rp-header">
      <div class="rp-header-meta">
        <h1 class="rp-title">${m.title}</h1>
        <span class="rp-tenant">${viewer.tenantName}</span>
        <span class="rp-subtitle"
          >${m.builtAt(formatInTimeZone(report.generatedAt, tz, locale))} ·
          ${report.previousReportAt
            ? m.changesSince(
                formatInTimeZone(report.previousReportAt, tz, locale),
              )
            : m.firstReport}</span
        >
      </div>
      <div class="rp-header-actions">
        <button
          type="button"
          class="rp-btn rp-btn-sm"
          hx-get="/view"
          hx-target="#app-content"
          hx-swap="innerHTML"
          data-busy-label="${m.refreshing}"
        >
          ${icon("refresh")}<span>${m.refresh}</span>
        </button>
        <button
          type="button"
          class="rp-btn rp-btn-sm"
          hx-get="/forms/follow"
          hx-target="#drawer-slot"
        >
          ${icon("bell")}<span>${m.notify}</span>
        </button>
        <details class="rp-menu">
          <summary class="rp-btn rp-btn-sm">
            ${m.manage}<span class="rp-caret-down" aria-hidden="true"></span>
          </summary>
          <div class="rp-menu-list">${manageItems}</div>
        </details>
      </div>
    </header>
    ${banner} ${warningsHtml} ${ignoredHtml} ${glanceHtml}
    <span class="rp-anchor" id="section-pending"></span>
    <section class="rp-section" data-section-id="pending_decisions">
      <div class="rp-section-header">
        <h2 class="rp-section-title">${m.secPending}</h2>
        <span class="rp-badge tabular"
          >${formatCount(report.pendingDecisions.length, locale)}</span
        >
      </div>
      <div class="rp-section-body">${pendingHtml}</div>
    </section>
    <span class="rp-anchor" id="section-kgis"></span>
    <section class="rp-section" data-section-id="kgis">
      <div class="rp-section-header">
        <h2 class="rp-section-title">${m.secKgis}</h2>
        <span class="rp-badge tabular"
          >${formatCount(report.kgis.length, locale)}</span
        >
      </div>
      <div class="rp-section-body">${kgisHtml}</div>
    </section>
    ${foldSection(
      "certified_kpis",
      m.secCertified,
      formatCount(report.certifiedKpis.length, locale),
      certifiedKpisHtml,
      report.certifiedKpis.length === 0,
      true,
      m,
    )}
    <span class="rp-anchor" id="section-stopped"></span>
    ${foldSection(
      "stopped_work",
      m.secStopped,
      formatCount(report.stoppedWork.length, locale),
      stoppedHtml,
      report.stoppedWork.length === 0,
      true,
      m,
    )}
    ${foldSection(
      "duty_finished_tasks",
      m.secDutyTasks,
      m.finishedTotal(formatCount(finishedTotal, locale)),
      dutyTasksHtml,
      dutyRows.length === 0,
      true,
      m,
    )}
    ${foldSection(
      "goal_judgments",
      m.secGoals,
      formatCount(report.goalJudgments.length, locale),
      goalsHtml,
      report.goalJudgments.length === 0,
      true,
      m,
    )}
    ${foldSection(
      "spend",
      m.secSpend,
      spendTotal,
      spendHtml,
      spendEmpty,
      true,
      m,
    )}
    ${foldSection(
      "uncertified_kpis",
      m.secUncertified,
      formatCount(report.uncertifiedKpis.length, locale),
      uncertifiedKpisHtml,
      report.uncertifiedKpis.length === 0,
      false,
      m,
    )}
    ${foldSection(
      "duties_without_kgi",
      m.secNoKgi,
      formatCount(report.dutiesWithoutKgi.length, locale),
      unlinkedDutiesHtml,
      report.dutiesWithoutKgi.length === 0,
      true,
      m,
    )}
    <details class="rp-about">
      <summary>${icon("info")}<span>${m.about}</span></summary>
      <ul>
        <li>${m.aboutNoModel}</li>
        <li>${m.aboutChange}</li>
        <li>${m.aboutTz(tz)}</li>
        <li>
          ${m.aboutRetention(report.settings.measurement_retention_months)}
        </li>
      </ul>
    </details>
  </div>`;
}
