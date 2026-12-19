import { expect, test, type Page } from "@playwright/test";
import { installBearerDashboard } from "./auth-fixture";
import { defaultNode, emptyOrgChart, tenantSubject } from "./registry-fixture";

/**
 * Mocked Playwright E2E spec for the built-in Reports app (#1868).
 *
 * Covers Verification scenarios V1-V5 without a real backend, following the
 * `registry-fixture.ts` and `tenant-apps.spec.ts` conventions.
 *
 * Stage 3 integration note: register `"reports-app.spec.ts"` in
 * `web/playwright.ui.config.ts` once the Tenant App host (#1658) and built-in
 * Reports app (`apps/builtin/reports`) are wired into the dashboard build.
 */

const REPORTS_ORIGIN = "https://plc-reports.aidashusercontent.app";
const DEFAULT_NODE_ADDRESS = `aidash://node/${defaultNode.name}`;
const ENG_NODE = {
  ...defaultNode,
  name: "node-eng",
  label: "Engineering",
  default: false,
  address: "aidash://node/node-eng",
};
const DEFAULT_NODE_FIXTURE = { ...defaultNode, address: DEFAULT_NODE_ADDRESS };
const SANDBOX_VALUE =
  "allow-scripts allow-same-origin allow-forms allow-popups allow-downloads";
const FIXED_NOW_ISO = "2026-12-16T12:00:00Z";
const PACE_EPSILON = 1e-9;
const REPORT_SECTION_ORDER = [
  "pending_decisions",
  "kgis",
  "certified_kpis",
  "stopped_work",
  "duty_finished_tasks",
  "goal_judgments",
  "spend",
  "uncertified_kpis",
  "duties_without_kgi",
] as const;

type Direction = "higher_is_better" | "lower_is_better";
type IndicatorPeriod = "week" | "month" | "quarter" | "cumulative";
type IndicatorAggregation = "sum" | "count" | "latest" | "average";
type MeasurementMethod =
  | "aidash_records"
  | "marketplace_measurement"
  | "certified_script"
  | "manual_entry"
  | "self_reported";
type WriterKind = "person" | "script_tool" | "model" | "agent" | "unknown";

interface MockPerson {
  id: string;
  displayName: string;
  kind: "member" | "agent";
  isTenantAdmin: boolean;
  nodeRoles: Record<string, string>;
  timeZone: string;
  locale: string;
  readableNodes: string[];
  left?: boolean;
}

interface MockKgi {
  id: string;
  node: string;
  version: number;
  scope: "tenant" | "node";
  name: string;
  unit: string;
  direction: Direction;
  target: number;
  period: IndicatorPeriod;
  deadline: string | null;
  aggregation: IndicatorAggregation;
  timeZone: string;
  measurementMethod: MeasurementMethod;
  ownerId: string;
  successorId: string | null;
  paceThreshold: number;
  status: "active" | "ended";
  createdBy: string;
  createdAt: string;
  updatedAt: string;
}

interface MockKpi {
  id: string;
  node: string;
  version: number;
  name: string;
  unit: string;
  direction: Direction;
  target: number;
  period: IndicatorPeriod;
  aggregation: IndicatorAggregation;
  timeZone: string;
  measurementMethod: MeasurementMethod;
  scriptToolVersion: string | null;
  marketplaceVersion: string | null;
  kgiId: string;
  dutyId: string;
  createdBy: string;
  createdAt: string;
  updatedAt: string;
}

interface MockMeasurement {
  id: string;
  node: string;
  indicatorId: string;
  value: number | null;
  unit: string;
  status: "ok" | "failed";
  error?: string | null;
  measuredAt: string;
  createdBy: string;
  writerKind?: WriterKind;
  runId?: string | null;
  scriptToolVersion?: string | null;
}

interface MockCertificationSnapshot {
  unit: string;
  direction: Direction;
  period: IndicatorPeriod;
  aggregation: IndicatorAggregation;
  kgiId: string;
  measurementMethod: MeasurementMethod;
  scriptToolVersion: string | null;
  marketplaceVersion: string | null;
}

interface MockCertification {
  id: string;
  node: string;
  kpiId: string;
  certifiedVersion: number;
  certifiedBy: string;
  certifiedAt: string;
  snapshot: MockCertificationSnapshot;
}

interface MockFollow {
  id: string;
  node: string;
  subject: string;
  mode: "all_followed" | "selected";
  kgiIds: string[];
  nodeIds: string[];
  dutyIds: string[];
  batchMinutes: number;
  everyTime: boolean;
}

interface MockDuty {
  id: string;
  name: string;
  node: string;
  requesterId: string;
  finishedTasksCount: number;
  previousFinishedTasksCount: number;
  spend: number;
  previousSpend: number;
  stoppedReason?:
    | "requester_left"
    | "hard_limit"
    | "repeated_trigger_failure"
    | null;
}

interface MockKanbanCard {
  thread_id: string;
  number: number;
  title: string;
  column: "planning" | "your_turn" | "doing" | "stuck" | "ended";
  ending: string | null;
  conducted: boolean;
  participant_count: number;
  why: string;
  requester: string;
  open_questions: number;
  open_approvals: number;
  tasks_by_status: Record<string, number>;
  last_changed_at: string;
  closed_at: string | null;
  node: string;
  stuckReason?: string;
}

interface BellNotice {
  id: string;
  channel: "bell";
  title: string;
  body: string;
  link: string;
}

interface CompactSnapshot {
  kgis: Array<{ id: string; name: string; current: number | null }>;
}

interface ReportsMutationRecord {
  method: string;
  path: string;
  node: string;
  collection: string;
  payload: Record<string, unknown>;
}

interface ReportsFixtureState {
  viewer: MockPerson;
  people: MockPerson[];
  kgis: MockKgi[];
  kpis: MockKpi[];
  measurements: MockMeasurement[];
  certifications: MockCertification[];
  follows: MockFollow[];
  duties: MockDuty[];
  cards: MockKanbanCard[];
  mutations: ReportsMutationRecord[];
  bellNotices: BellNotice[];
  mailDeliveries: Array<Record<string, unknown>>;
  lastSnapshot: CompactSnapshot | null;
}

const ALICE_ADMIN: MockPerson = {
  id: "alice",
  displayName: "Alice Admin",
  kind: "member",
  isTenantAdmin: true,
  nodeRoles: { [defaultNode.name]: "admin", [ENG_NODE.name]: "admin" },
  timeZone: "Asia/Tokyo",
  locale: "en-US",
  readableNodes: [defaultNode.name, ENG_NODE.name],
};

const BOB_NODE_ADMIN: MockPerson = {
  id: "bob",
  displayName: "Bob Eng Admin",
  kind: "member",
  isTenantAdmin: false,
  nodeRoles: { [defaultNode.name]: "member", [ENG_NODE.name]: "admin" },
  timeZone: "Asia/Tokyo",
  locale: "en-US",
  readableNodes: [defaultNode.name, ENG_NODE.name],
};

const CAROL_MEMBER: MockPerson = {
  id: "carol",
  displayName: "Carol Member",
  kind: "member",
  isTenantAdmin: false,
  nodeRoles: { [defaultNode.name]: "member" },
  timeZone: "UTC",
  locale: "en-US",
  readableNodes: [defaultNode.name],
};

const DANA_LEFT: MockPerson = {
  id: "dana",
  displayName: "Dana Left",
  kind: "member",
  isTenantAdmin: false,
  nodeRoles: { [ENG_NODE.name]: "admin" },
  timeZone: "UTC",
  locale: "en-US",
  readableNodes: [defaultNode.name, ENG_NODE.name],
  left: true,
};

const AGENT_WORKER: MockPerson = {
  id: "agent-1",
  displayName: "Worker Agent",
  kind: "agent",
  isTenantAdmin: false,
  nodeRoles: {},
  timeZone: "UTC",
  locale: "en-US",
  readableNodes: [],
};

function escapeHtml(value: unknown): string {
  return String(value ?? "")
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

function formatInZone(
  iso: string | null | undefined,
  timeZone: string,
  locale: string,
): string {
  if (!iso) return "—";
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return iso;
  return new Intl.DateTimeFormat(locale || "en-US", {
    dateStyle: "medium",
    timeStyle: "short",
    timeZone: timeZone || "UTC",
  }).format(date);
}

function classifyWriter(
  entry: MockMeasurement,
  peopleById: ReadonlyMap<string, MockPerson>,
): WriterKind {
  if (entry.writerKind === "model" || entry.writerKind === "agent") {
    return "model";
  }
  if (entry.scriptToolVersion?.trim() || entry.writerKind === "script_tool") {
    return "script_tool";
  }
  if (entry.runId?.trim()) {
    return "model";
  }
  const writer = peopleById.get(entry.createdBy);
  if (writer?.kind === "agent") return "model";
  if (entry.writerKind === "person" || writer?.kind === "member") {
    return "person";
  }
  return "unknown";
}

function aggregateForIndicator(
  indicatorId: string,
  kind: "kgi" | "kpi",
  measurements: readonly MockMeasurement[],
  peopleById: ReadonlyMap<string, MockPerson>,
) {
  const matching = measurements
    .filter((m) => m.indicatorId === indicatorId)
    .sort((a, b) => a.measuredAt.localeCompare(b.measuredAt));

  let total = 0;
  let count = 0;
  let excludedModelCount = 0;
  let selfReportedCount = 0;
  let lastGoodValue: number | null = null;
  let lastGoodAt: string | null = null;
  let latestFailedAt: string | null = null;
  let latestFailedError: string | null = null;

  for (const m of matching) {
    const writerKind = classifyWriter(m, peopleById);
    if (m.status === "failed") {
      if (
        kind === "kgi" &&
        writerKind !== "person" &&
        writerKind !== "script_tool"
      ) {
        continue;
      }
      if (!latestFailedAt || m.measuredAt >= latestFailedAt) {
        latestFailedAt = m.measuredAt;
        latestFailedError = m.error ?? "measurement failed";
      }
      continue;
    }
    if (writerKind === "model" || writerKind === "unknown") {
      if (kind === "kgi") {
        if (writerKind === "model") excludedModelCount += 1;
        continue;
      }
      if (writerKind === "model") selfReportedCount += 1;
    }
    if (typeof m.value === "number" && Number.isFinite(m.value)) {
      total += m.value;
      count += 1;
      lastGoodValue = m.value;
      lastGoodAt = m.measuredAt;
    }
  }

  return {
    currentValue: count > 0 ? total : null,
    excludedModelCount,
    selfReportedCount,
    lastGoodValue,
    lastGoodAt,
    latestFailedAt,
    latestFailedError,
  };
}

function evaluateMonthlyPace(
  target: number,
  current: number | null,
  direction: Direction,
  threshold: number,
): {
  status: "on_track" | "behind_pace" | "over_pace" | "not_applicable";
  pct: number;
} {
  if (current === null || !Number.isFinite(target)) {
    return { status: "not_applicable", pct: 0 };
  }
  const now = new Date(FIXED_NOW_ISO);
  const start = Date.UTC(now.getUTCFullYear(), now.getUTCMonth(), 1);
  const end = Date.UTC(now.getUTCFullYear(), now.getUTCMonth() + 1, 1);
  const elapsedShare = (now.getTime() - start) / (end - start);
  const expected = target * elapsedShare;
  if (expected === 0) return { status: "on_track", pct: 0 };
  if (direction === "higher_is_better") {
    const ratio = (expected - current) / Math.abs(expected);
    return {
      status: ratio + PACE_EPSILON >= threshold ? "behind_pace" : "on_track",
      pct: Math.round(ratio * 100),
    };
  }
  const ratio = (current - expected) / Math.abs(expected);
  return {
    status: ratio + PACE_EPSILON >= threshold ? "over_pace" : "on_track",
    pct: Math.round(ratio * 100),
  };
}

function evaluateKpiCertification(
  kpi: MockKpi,
  certifications: readonly MockCertification[],
): {
  state: "certified" | "uncertified" | "invalidated";
  label: string;
  reason: string | null;
} {
  const matching = certifications
    .filter((c) => c.kpiId === kpi.id)
    .sort((a, b) => b.certifiedVersion - a.certifiedVersion);
  if (matching.length === 0) {
    return {
      state: "uncertified",
      label: "uncertified (agent-proposed)",
      reason: null,
    };
  }
  const cert = matching[0];
  const base = cert.snapshot;
  const meaningChanges: string[] = [];
  if (base.unit !== kpi.unit) meaningChanges.push("unit");
  if (base.direction !== kpi.direction) meaningChanges.push("direction");
  if (base.period !== kpi.period) meaningChanges.push("period");
  if (base.aggregation !== kpi.aggregation) meaningChanges.push("aggregation");
  if (base.kgiId !== kpi.kgiId) meaningChanges.push("served KGI");

  const measurementChanges: string[] = [];
  if (base.measurementMethod !== kpi.measurementMethod) {
    measurementChanges.push("measurement method");
  }
  if ((base.scriptToolVersion ?? null) !== (kpi.scriptToolVersion ?? null)) {
    measurementChanges.push("script version");
  }
  if ((base.marketplaceVersion ?? null) !== (kpi.marketplaceVersion ?? null)) {
    measurementChanges.push("marketplace version");
  }

  if (meaningChanges.length > 0 || measurementChanges.length > 0) {
    const parts: string[] = [];
    if (meaningChanges.length > 0) {
      parts.push(`meaning changed (${meaningChanges.join(", ")})`);
    }
    if (measurementChanges.length > 0) {
      parts.push(`measurement changed (${measurementChanges.join(", ")})`);
    }
    return {
      state: "invalidated",
      label: `certification lapsed (was v${cert.certifiedVersion})`,
      reason: parts.join("; "),
    };
  }

  return {
    state: "certified",
    label: `certified (v${cert.certifiedVersion})`,
    reason: null,
  };
}

function buildSnapshot(state: ReportsFixtureState): CompactSnapshot {
  const peopleById = new Map(state.people.map((p) => [p.id, p]));
  const readable = new Set(state.viewer.readableNodes);
  return {
    kgis: state.kgis
      .filter((k) => readable.has(k.node))
      .map((k) => ({
        id: k.id,
        name: k.name,
        current: aggregateForIndicator(
          k.id,
          "kgi",
          state.measurements.filter((m) => readable.has(m.node)),
          peopleById,
        ).currentValue,
      }))
      .sort((a, b) => a.id.localeCompare(b.id)),
  };
}

function runReportRouter(
  state: ReportsFixtureState,
  link = `/nodes/${defaultNode.name}/apps/plc-reports`,
) {
  const current = buildSnapshot(state);
  const previous = state.lastSnapshot;
  const changes: string[] = [];
  if (previous) {
    const prevById = new Map(previous.kgis.map((k) => [k.id, k]));
    for (const kgi of current.kgis) {
      const old = prevById.get(kgi.id);
      if (!old) {
        changes.push(`KGI ${kgi.name} added`);
      } else if (old.current !== kgi.current) {
        changes.push(
          `KGI ${kgi.name} updated (${old.current ?? "none"} -> ${kgi.current ?? "none"})`,
        );
      }
    }
  }
  state.lastSnapshot = current;

  if (changes.length === 0) {
    return {
      should_notify: false,
      notifications: [] as BellNotice[],
      changes: [] as string[],
      summary: "No changes in followed items.",
      uses_model: false as const,
    };
  }
  const notice: BellNotice = {
    id: `notice-${state.bellNotices.length + 1}`,
    channel: "bell",
    title: `Report updated (${changes.length} ${changes.length === 1 ? "change" : "changes"})`,
    body: changes.join("; "),
    link,
  };
  state.bellNotices.push(notice);
  return {
    should_notify: true,
    notifications: [notice],
    changes,
    summary: notice.body,
    uses_model: false as const,
  };
}

function renderReportsFragment(
  state: ReportsFixtureState,
  banner = "",
): string {
  const viewer = state.viewer;
  const peopleById = new Map(state.people.map((p) => [p.id, p]));
  const readable = new Set(viewer.readableNodes);
  const tz = viewer.timeZone || "UTC";

  const visibleKgis = state.kgis.filter((k) => readable.has(k.node));
  const visibleKpis = state.kpis.filter((k) => readable.has(k.node));
  const visibleMeas = state.measurements.filter((m) => readable.has(m.node));
  const visibleDuties = state.duties.filter((d) => readable.has(d.node));
  const visibleCards = state.cards.filter((c) => readable.has(c.node));

  const yourTurnDecisions = visibleCards
    .filter((c) => c.column === "your_turn")
    .map((c) => ({
      id: `card-decision:${c.thread_id}`,
      kind: "human_request",
      title: `T-${c.number} ${c.title}`,
      cardId: c.thread_id,
      node: c.node,
    }));

  const takeoverDecisions = visibleKgis
    .filter((k) => {
      const owner = peopleById.get(k.ownerId);
      if (!owner?.left || k.successorId || k.status === "ended") return false;
      return (
        viewer.isTenantAdmin ||
        (k.scope === "node" &&
          (viewer.nodeRoles[k.node] ?? "").toLowerCase() === "admin")
      );
    })
    .map((k) => ({
      id: `kgi-takeover:${k.id}`,
      kind: "kgi_takeover",
      title: `KGI awaiting takeover: ${k.name}`,
      cardId: null as string | null,
      node: k.node,
    }));

  const pendingDecisions = [...yourTurnDecisions, ...takeoverDecisions];

  const kgiCardsHtml = visibleKgis
    .map((k) => {
      const agg = aggregateForIndicator(k.id, "kgi", visibleMeas, peopleById);
      const pace = evaluateMonthlyPace(
        k.target,
        agg.currentValue,
        k.direction,
        k.paceThreshold,
      );
      const pct =
        agg.currentValue !== null && k.target > 0
          ? Math.min(
              100,
              Math.max(0, Math.round((agg.currentValue / k.target) * 100)),
            )
          : 0;
      const paceBadge =
        pace.status === "behind_pace"
          ? `<span class="rp-badge rp-badge-warning">behind pace ${pace.pct}%</span>`
          : pace.status === "over_pace"
            ? `<span class="rp-badge rp-badge-warning">over pace ${pace.pct}%</span>`
            : pace.status === "on_track"
              ? `<span class="rp-badge rp-badge-success">on track</span>`
              : `<span class="rp-badge">pace n/a</span>`;
      const excludedBadge =
        agg.excludedModelCount > 0
          ? `<span class="rp-badge">${agg.excludedModelCount} model ${agg.excludedModelCount === 1 ? "value" : "values"} excluded</span>`
          : "";
      const failedNote = agg.latestFailedAt
        ? `<p class="rp-note">Measurement failed at ${escapeHtml(formatInZone(agg.latestFailedAt, tz, viewer.locale))}: ${escapeHtml(agg.latestFailedError)}. Last good: ${escapeHtml(agg.lastGoodValue ?? "—")} (${escapeHtml(formatInZone(agg.lastGoodAt, tz, viewer.locale))}).</p>`
        : "";
      return `<article id="kgi-${escapeHtml(k.id)}" class="rp-card" data-kgi-id="${escapeHtml(k.id)}">
        <div class="rp-card-header">
          <h3>${escapeHtml(k.name)}</h3>
          <div class="rp-card-meta">
            <span class="rp-badge">${escapeHtml(k.scope === "tenant" ? "Tenant KGI" : `Node: ${k.node}`)}</span>
            ${paceBadge}
            ${excludedBadge}
          </div>
        </div>
        <div class="rp-metric-row">
          <span class="rp-metric-value">${escapeHtml(agg.currentValue ?? "—")} <small>${escapeHtml(k.unit)}</small></span>
          <span class="rp-metric-target">target ${escapeHtml(k.target)}</span>
        </div>
        <div class="rp-progress-track"><div class="rp-progress-fill" data-progress="${pct}" style="width:${pct}%"></div></div>
        <div class="rp-card-meta"><span>TZ: ${escapeHtml(tz)}</span><span>v${k.version}</span></div>
        ${failedNote}
      </article>`;
    })
    .join("");

  const evaluatedKpis = visibleKpis.map((kpi) => {
    const agg = aggregateForIndicator(kpi.id, "kpi", visibleMeas, peopleById);
    const certification = evaluateKpiCertification(kpi, state.certifications);
    const selfReported =
      agg.selfReportedCount > 0 || kpi.measurementMethod === "self_reported";
    return { kpi, agg, certification, selfReported };
  });

  const renderKpi = (item: (typeof evaluatedKpis)[number]) => {
    const { kpi, agg, certification, selfReported } = item;
    const canCertify =
      viewer.isTenantAdmin ||
      (viewer.nodeRoles[kpi.node] ?? "").toLowerCase() === "admin";
    return `<article id="kpi-${escapeHtml(kpi.id)}" class="rp-card" data-kpi-id="${escapeHtml(kpi.id)}">
      <div class="rp-card-header">
        <h3>${escapeHtml(kpi.name)}</h3>
        <div class="rp-card-meta">
          <span class="rp-badge">${escapeHtml(certification.label)}</span>
          ${selfReported ? `<span class="rp-badge rp-badge-warning">self-reported</span>` : ""}
        </div>
      </div>
      <div class="rp-metric-row">
        <span class="rp-metric-value">${escapeHtml(agg.currentValue ?? "—")} <small>${escapeHtml(kpi.unit)}</small></span>
        <span class="rp-metric-target">target ${escapeHtml(kpi.target)}</span>
      </div>
      ${certification.reason ? `<p class="rp-note">${escapeHtml(certification.reason)}</p>` : ""}
      <div class="rp-card-actions">
        <button type="button" data-action="edit-kpi" data-kpi-id="${escapeHtml(kpi.id)}">Edit</button>
        ${canCertify ? `<button type="button" data-action="certify-kpi" data-kpi-id="${escapeHtml(kpi.id)}">Certify v${kpi.version}</button>` : ""}
      </div>
    </article>`;
  };

  const certifiedKpis = evaluatedKpis.filter(
    (item) => item.certification.state === "certified",
  );
  const uncertifiedKpis = evaluatedKpis.filter(
    (item) => item.certification.state !== "certified",
  );

  const stoppedWork = [
    ...visibleCards
      .filter((c) => c.column === "stuck")
      .map((c) => ({
        id: `stuck-task:${c.thread_id}`,
        kind: "stuck_task",
        title: `T-${c.number} ${c.title}`,
        reason: c.stuckReason ?? "stuck on Kanban",
        node: c.node,
        cardId: c.thread_id,
      })),
    ...visibleDuties
      .filter((d) => d.stoppedReason)
      .map((d) => ({
        id: `stopped-duty:${d.id}`,
        kind: "stopped_duty",
        title: `Stopped Duty: ${d.name}`,
        reason: d.stoppedReason ?? "stopped",
        node: d.node,
        cardId: null as string | null,
      })),
  ];

  const bannerHtml = banner
    ? `<div class="rp-alert" role="alert">${escapeHtml(banner)}</div>`
    : "";

  return `<div class="rp-root">
    <header class="rp-header">
      <h1>Reports</h1>
      <span class="rp-badge">TZ: ${escapeHtml(tz)}</span>
      <span class="rp-subtitle">Generated ${escapeHtml(formatInZone(FIXED_NOW_ISO, tz, viewer.locale))} · no model</span>
      <div class="rp-header-actions">
        <button type="button" data-open-form="kgi">New KGI</button>
        <button type="button" data-open-form="kpi">New KPI</button>
        <button type="button" data-open-form="measurement">Record measurement</button>
        <button type="button" data-open-form="follow">Follow settings</button>
        <button type="button" data-open-target="duty_template" data-open-id="reports.follow" data-open-node="${escapeHtml(defaultNode.name)}" data-open-scope="all_followed" data-open-batch-minutes="60">Open Report Duty</button>
      </div>
    </header>
    ${bannerHtml}
    <section class="rp-section" data-section-id="pending_decisions">
      <h2>Pending decisions</h2>
      <span data-count="pending_decisions">${pendingDecisions.length}</span>
      <div>${pendingDecisions
        .map(
          (
            d,
          ) => `<div data-decision-id="${escapeHtml(d.id)}" data-card-id="${escapeHtml(d.cardId ?? "")}">
            <strong>${escapeHtml(d.title)}</strong>
            <span>${escapeHtml(d.kind)}</span>
            ${d.cardId ? `<button type="button" data-open-target="card" data-open-id="${escapeHtml(d.cardId)}" data-open-node="${escapeHtml(d.node)}">Open Card</button>` : ""}
          </div>`,
        )
        .join("")}</div>
    </section>
    <section class="rp-section" data-section-id="kgis">
      <h2>KGIs</h2>
      <span data-count="kgis">${visibleKgis.length}</span>
      <div>${kgiCardsHtml}</div>
    </section>
    <details class="rp-section" data-section-id="certified_kpis" open>
      <summary><h2>Certified KPIs</h2><span data-count="certified_kpis">${certifiedKpis.length}</span></summary>
      <div>${certifiedKpis.map(renderKpi).join("")}</div>
    </details>
    <details class="rp-section" data-section-id="stopped_work" open>
      <summary><h2>Stopped or failed work</h2><span data-count="stopped_work">${stoppedWork.length}</span></summary>
      <div>${stoppedWork
        .map(
          (
            s,
          ) => `<div data-stopped-id="${escapeHtml(s.id)}" data-card-id="${escapeHtml(s.cardId ?? "")}">
            <strong>${escapeHtml(s.title)}</strong>
            <span>${escapeHtml(s.reason)}</span>
            ${s.cardId ? `<button type="button" data-open-target="card" data-open-id="${escapeHtml(s.cardId)}" data-open-node="${escapeHtml(s.node)}">Open Card</button>` : ""}
          </div>`,
        )
        .join("")}</div>
    </details>
    <details class="rp-section" data-section-id="duty_finished_tasks" open>
      <summary><h2>Duty finished Tasks</h2><span data-count="duty_finished_tasks">${visibleDuties.length}</span></summary>
      <div>${visibleDuties.map((d) => `<div>${escapeHtml(d.name)}: ${d.finishedTasksCount}</div>`).join("")}</div>
    </details>
    <details class="rp-section" data-section-id="goal_judgments" open>
      <summary><h2>Goal judgments</h2></summary>
      <p>No Goal judgments recorded in view.</p>
    </details>
    <details class="rp-section" data-section-id="spend" open>
      <summary><h2>Spend against Budget</h2></summary>
      <p>0 USD</p>
    </details>
    <details class="rp-section" data-section-id="uncertified_kpis">
      <summary><h2>Uncertified KPIs</h2><span data-count="uncertified_kpis">${uncertifiedKpis.length}</span></summary>
      <div>${uncertifiedKpis.map(renderKpi).join("")}</div>
    </details>
    <details class="rp-section" data-section-id="duties_without_kgi" open>
      <summary><h2>Duties serving no KGI</h2></summary>
      <div>${visibleDuties
        .filter((d) => !visibleKpis.some((k) => k.dutyId === d.id))
        .map((d) => `<div>${escapeHtml(d.name)}</div>`)
        .join("")}</div>
    </details>
  </div>`;
}

function renderKgiForm(state: ReportsFixtureState): string {
  const viewer = state.viewer;
  const nodeOptions = viewer.readableNodes
    .map((n) => `<option value="${escapeHtml(n)}">${escapeHtml(n)}</option>`)
    .join("");
  return `<aside role="dialog" aria-label="New KGI">
    <form data-submit-path="/kgis">
      <label>Scope <select name="scope">
        <option value="node">Node KGI</option>
        ${viewer.isTenantAdmin ? `<option value="tenant">Tenant KGI (default Node: ${escapeHtml(defaultNode.name)})</option>` : ""}
      </select></label>
      <label>Node <select name="node">${nodeOptions}</select></label>
      <label>Name <input name="name" required /></label>
      <label>Unit <input name="unit" value="tasks" required /></label>
      <label>Direction <select name="direction">
        <option value="higher_is_better">Higher is better</option>
        <option value="lower_is_better">Lower is better</option>
      </select></label>
      <label>Target <input name="target" type="number" step="any" required /></label>
      <label>Period <select name="period">
        <option value="month">Month</option>
        <option value="week">Week</option>
        <option value="quarter">Quarter</option>
        <option value="cumulative">Cumulative</option>
      </select></label>
      <label>Aggregation <select name="aggregation">
        <option value="sum">Sum</option>
        <option value="count">Count</option>
        <option value="latest">Latest</option>
        <option value="average">Average</option>
      </select></label>
      <label>Measurement method <select name="measurement_method">
        <option value="certified_script">Certified Script tool</option>
        <option value="marketplace_measurement">Marketplace measurement</option>
        <option value="aidash_records">Aidash records</option>
        <option value="manual_entry">Manual entry</option>
      </select></label>
      <label>Time zone <input name="time_zone" value="${escapeHtml(viewer.timeZone)}" /></label>
      <button type="submit">Create KGI</button>
    </form>
  </aside>`;
}

function renderMeasurementForm(state: ReportsFixtureState): string {
  const readable = new Set(state.viewer.readableNodes);
  const options = state.kgis
    .filter((k) => readable.has(k.node) && k.status !== "ended")
    .map(
      (k) =>
        `<option value="${escapeHtml(k.node)}|${escapeHtml(k.id)}">KGI: ${escapeHtml(k.name)} (${escapeHtml(k.node)})</option>`,
    )
    .join("");
  return `<aside role="dialog" aria-label="Record manual measurement">
    <form data-submit-path="/measurements">
      <label>Indicator <select name="indicator_ref">${options}</select></label>
      <label>Value <input name="value" type="number" step="any" required /></label>
      <label>Unit <input name="unit" value="prs" /></label>
      <button type="submit">Write measurement</button>
    </form>
  </aside>`;
}

function renderKpiEditForm(kpi: MockKpi): string {
  return `<aside role="dialog" aria-label="Edit KPI: ${escapeHtml(kpi.name)}">
    <form data-submit-path="/kpis/${escapeHtml(kpi.id)}/edit">
      <label>Target <input name="target" type="number" step="any" value="${escapeHtml(kpi.target)}" /></label>
      <label>Unit <input name="unit" value="${escapeHtml(kpi.unit)}" /></label>
      <label>Measurement method <select name="measurement_method">
        <option value="certified_script"${kpi.measurementMethod === "certified_script" ? " selected" : ""}>certified_script</option>
        <option value="marketplace_measurement"${kpi.measurementMethod === "marketplace_measurement" ? " selected" : ""}>marketplace_measurement</option>
        <option value="aidash_records"${kpi.measurementMethod === "aidash_records" ? " selected" : ""}>aidash_records</option>
        <option value="manual_entry"${kpi.measurementMethod === "manual_entry" ? " selected" : ""}>manual_entry</option>
        <option value="self_reported"${kpi.measurementMethod === "self_reported" ? " selected" : ""}>self_reported</option>
      </select></label>
      <button type="submit">Save KPI</button>
    </form>
  </aside>`;
}

function renderFollowForm(state: ReportsFixtureState): string {
  const existing = state.follows.find((f) => f.subject === state.viewer.id);
  const mode = existing?.mode ?? "all_followed";
  const batchMinutes = existing?.batchMinutes ?? 60;
  return `<aside role="dialog" aria-label="Follow settings & Report Duty">
    <form data-submit-path="/follows">
      <p>Report Duties live in the Tenant's default Node (${escapeHtml(defaultNode.name)}) and deliver bell-only notices without a model.</p>
      <label>Scope mode <select name="mode">
        <option value="all_followed"${mode === "all_followed" ? " selected" : ""}>Everything followed</option>
        <option value="selected"${mode === "selected" ? " selected" : ""}>Selected items only</option>
      </select></label>
      <label>Batch interval (minutes) <input name="batch_minutes" type="number" value="${batchMinutes}" /></label>
      <button type="submit">Save follow Record</button>
      <button type="button" data-open-target="duty_template" data-open-id="reports.follow" data-open-node="${escapeHtml(defaultNode.name)}" data-open-scope="${escapeHtml(mode)}" data-open-batch-minutes="${batchMinutes}">Create Report Duty from template</button>
    </form>
  </aside>`;
}

function renderReportsDocument(state: ReportsFixtureState): string {
  return `<!doctype html>
<html lang="${escapeHtml(state.viewer.locale)}" data-theme="dark">
  <head><meta charset="utf-8" /><title>Reports</title></head>
  <body>
    <main id="app-content">${renderReportsFragment(state)}</main>
    <div id="drawer-slot"></div>
    <script>
      async function swap(path, targetId, options) {
        const res = await fetch(path, options);
        const html = await res.text();
        document.getElementById(targetId).innerHTML = html;
      }
      document.addEventListener("click", (event) => {
        const formBtn = event.target.closest("[data-open-form]");
        if (formBtn) {
          void swap("/forms/" + formBtn.getAttribute("data-open-form"), "drawer-slot");
          return;
        }
        const editBtn = event.target.closest('[data-action="edit-kpi"]');
        if (editBtn) {
          void swap("/forms/kpi/" + encodeURIComponent(editBtn.getAttribute("data-kpi-id")), "drawer-slot");
          return;
        }
        const certBtn = event.target.closest('[data-action="certify-kpi"]');
        if (certBtn) {
          void swap("/kpis/" + encodeURIComponent(certBtn.getAttribute("data-kpi-id")) + "/certify", "app-content", { method: "POST" });
          return;
        }
        const openBtn = event.target.closest("[data-open-target]");
        if (openBtn && window.parent && window.parent !== window) {
          const payload = {
            type: "aidash:open",
            target: openBtn.getAttribute("data-open-target"),
            id: openBtn.getAttribute("data-open-id"),
            params: {},
          };
          const node = openBtn.getAttribute("data-open-node");
          if (node) payload.params.node = node;
          const scope = openBtn.getAttribute("data-open-scope");
          if (scope) payload.params.scope = scope;
          const batchMinutes = openBtn.getAttribute("data-open-batch-minutes");
          if (batchMinutes) payload.params.batch_minutes = batchMinutes;
          const origin = document.referrer ? new URL(document.referrer).origin : "*";
          window.parent.postMessage(payload, origin);
        }
      });
      document.addEventListener("submit", async (event) => {
        const form = event.target.closest("form[data-submit-path]");
        if (!form) return;
        event.preventDefault();
        const body = new URLSearchParams(new FormData(form)).toString();
        await swap(form.getAttribute("data-submit-path"), "app-content", {
          method: "POST",
          headers: { "content-type": "application/x-www-form-urlencoded" },
          body,
        });
        document.getElementById("drawer-slot").innerHTML = "";
      });
    </script>
  </body>
</html>`;
}

function buildKanbanResponse(state: ReportsFixtureState, node: string) {
  const cards = state.cards.filter((c) => c.node === node);
  const column = (name: MockKanbanCard["column"]) => ({
    cards: cards.filter((c) => c.column === name),
    next_cursor: null,
  });
  return {
    duty_stacks: {},
    planning: column("planning"),
    your_turn: column("your_turn"),
    doing: column("doing"),
    stuck: column("stuck"),
    ended: column("ended"),
  };
}

function makeReportsPlacement(node: string) {
  return {
    id: "plc-reports",
    app_id: "aidash.reports",
    app_name: { en: "Reports", ja: "レポート" },
    source: "builtin",
    scope: "tenant",
    node: null,
    allowed_nodes: [],
    name: "Reports",
    origin: REPORTS_ORIGIN,
    settings: {
      limits: { tenant_kgi: 3, node_kgi: 3, duty_kpi: 3 },
      measurement_retention_months: 13,
      default_follow_rules: {
        tenant_kgis: true,
        administered_node_kgis: true,
        requested_duties: true,
        default_batch_minutes: 60,
        default_pace_threshold_ratio: 0.2,
      },
    },
    viewer_restriction: null,
    pinned: true,
    serving_version: "1.0.0",
    pod_status: "running",
    last_opened_at: FIXED_NOW_ISO,
    updated_at: FIXED_NOW_ISO,
    revision: 1,
    active_node: node,
  };
}

function createBaseState(viewer: MockPerson): ReportsFixtureState {
  return {
    viewer,
    people: [
      ALICE_ADMIN,
      BOB_NODE_ADMIN,
      CAROL_MEMBER,
      DANA_LEFT,
      AGENT_WORKER,
    ],
    kgis: [],
    kpis: [],
    measurements: [],
    certifications: [],
    follows: [],
    duties: [],
    cards: [],
    mutations: [],
    bellNotices: [],
    mailDeliveries: [],
    lastSnapshot: null,
  };
}

async function mockReportsDashboard(page: Page, state: ReportsFixtureState) {
  const access = { ...tenantSubject, subject: state.viewer.id };
  const visibleNodes = [DEFAULT_NODE_FIXTURE, ENG_NODE].filter((n) =>
    state.viewer.readableNodes.includes(n.name),
  );
  const reportsPlacement = makeReportsPlacement(defaultNode.name);

  await installBearerDashboard(page, "fixture", {
    tenant: "acme",
    name: state.viewer.id,
  });
  await page.addInitScript(
    ({ locale, timeZone }) => {
      localStorage.setItem("aidash-locale", locale);
      localStorage.setItem("aidash-timezone", timeZone);
    },
    { locale: state.viewer.locale, timeZone: state.viewer.timeZone },
  );

  await page.route(`${REPORTS_ORIGIN}/**`, async (route) => {
    const request = route.request();
    const url = new URL(request.url());
    const pathname = url.pathname;
    const method = request.method().toUpperCase();

    if (
      method === "GET" &&
      (pathname === "/_aidash/ticket" || pathname === "/")
    ) {
      return route.fulfill({
        status: 200,
        contentType: "text/html",
        body: renderReportsDocument(state),
      });
    }
    if (method === "GET" && pathname === "/forms/kgi") {
      return route.fulfill({
        status: 200,
        contentType: "text/html",
        body: renderKgiForm(state),
      });
    }
    if (method === "GET" && pathname === "/forms/measurement") {
      return route.fulfill({
        status: 200,
        contentType: "text/html",
        body: renderMeasurementForm(state),
      });
    }
    if (method === "GET" && pathname === "/forms/follow") {
      return route.fulfill({
        status: 200,
        contentType: "text/html",
        body: renderFollowForm(state),
      });
    }
    const kpiFormMatch = /^\/forms\/kpi\/([^/]+)$/.exec(pathname);
    if (method === "GET" && kpiFormMatch) {
      const kpi = state.kpis.find(
        (k) => k.id === decodeURIComponent(kpiFormMatch[1]),
      );
      if (!kpi) return route.fulfill({ status: 404, body: "KPI not found" });
      return route.fulfill({
        status: 200,
        contentType: "text/html",
        body: renderKpiEditForm(kpi),
      });
    }

    if (method === "POST" && pathname === "/kgis") {
      const params = new URLSearchParams(request.postData() ?? "");
      const scope = params.get("scope") === "tenant" ? "tenant" : "node";
      const targetNode =
        scope === "tenant"
          ? defaultNode.name
          : (params.get("node") ?? defaultNode.name);
      if (scope === "tenant" && !state.viewer.isTenantAdmin) {
        return route.fulfill({
          status: 403,
          contentType: "text/html",
          body: renderReportsFragment(
            state,
            "Only Tenant Administrators may set Tenant KGIs.",
          ),
        });
      }
      const created: MockKgi = {
        id: `kgi-${state.kgis.length + 1}`,
        node: targetNode,
        version: 1,
        scope,
        name: params.get("name") ?? "Untitled KGI",
        unit: params.get("unit") ?? "tasks",
        direction: (params.get("direction") as Direction) ?? "higher_is_better",
        target: Number(params.get("target") ?? "0"),
        period: (params.get("period") as IndicatorPeriod) ?? "month",
        deadline: null,
        aggregation:
          (params.get("aggregation") as IndicatorAggregation) ?? "sum",
        timeZone: params.get("time_zone") ?? state.viewer.timeZone,
        measurementMethod:
          (params.get("measurement_method") as MeasurementMethod) ??
          "certified_script",
        ownerId: state.viewer.id,
        successorId: null,
        paceThreshold: 0.2,
        status: "active",
        createdBy: state.viewer.id,
        createdAt: "2026-12-01T00:00:00Z",
        updatedAt: FIXED_NOW_ISO,
      };
      state.kgis.push(created);
      state.mutations.push({
        method,
        path: pathname,
        node: targetNode,
        collection: "kgi",
        payload: { ...created },
      });
      return route.fulfill({
        status: 200,
        contentType: "text/html",
        body: renderReportsFragment(state, `Created KGI "${created.name}".`),
      });
    }

    if (method === "POST" && pathname === "/measurements") {
      const params = new URLSearchParams(request.postData() ?? "");
      const [node, indicatorId] = (params.get("indicator_ref") ?? "").split(
        "|",
      );
      const value = Number(params.get("value") ?? "0");
      const entry: MockMeasurement = {
        id: `meas-${state.measurements.length + 1}`,
        node,
        indicatorId,
        value,
        unit: params.get("unit") ?? "prs",
        status: "ok",
        measuredAt: "2026-12-16T03:00:00Z",
        createdBy: state.viewer.id,
        writerKind: "person",
        runId: null,
        scriptToolVersion: null,
      };
      state.measurements.push(entry);
      state.mutations.push({
        method,
        path: pathname,
        node,
        collection: "measurement",
        payload: { ...entry },
      });
      return route.fulfill({
        status: 200,
        contentType: "text/html",
        body: renderReportsFragment(
          state,
          `Recorded manual measurement (${value}).`,
        ),
      });
    }

    const certifyMatch = /^\/kpis\/([^/]+)\/certify$/.exec(pathname);
    if (method === "POST" && certifyMatch) {
      const kpi = state.kpis.find(
        (k) => k.id === decodeURIComponent(certifyMatch[1]),
      );
      if (!kpi) return route.fulfill({ status: 404, body: "KPI not found" });
      const cert: MockCertification = {
        id: `cert-${state.certifications.length + 1}`,
        node: kpi.node,
        kpiId: kpi.id,
        certifiedVersion: kpi.version,
        certifiedBy: state.viewer.id,
        certifiedAt: FIXED_NOW_ISO,
        snapshot: {
          unit: kpi.unit,
          direction: kpi.direction,
          period: kpi.period,
          aggregation: kpi.aggregation,
          kgiId: kpi.kgiId,
          measurementMethod: kpi.measurementMethod,
          scriptToolVersion: kpi.scriptToolVersion,
          marketplaceVersion: kpi.marketplaceVersion,
        },
      };
      state.certifications.push(cert);
      state.mutations.push({
        method,
        path: pathname,
        node: kpi.node,
        collection: "certification",
        payload: { ...cert },
      });
      return route.fulfill({
        status: 200,
        contentType: "text/html",
        body: renderReportsFragment(
          state,
          `Certified KPI "${kpi.name}" at v${kpi.version}.`,
        ),
      });
    }

    const kpiEditMatch = /^\/kpis\/([^/]+)\/edit$/.exec(pathname);
    if (method === "POST" && kpiEditMatch) {
      const kpi = state.kpis.find(
        (k) => k.id === decodeURIComponent(kpiEditMatch[1]),
      );
      if (!kpi) return route.fulfill({ status: 404, body: "KPI not found" });
      const params = new URLSearchParams(request.postData() ?? "");
      const targetRaw = params.get("target");
      if (targetRaw !== null && targetRaw !== "")
        kpi.target = Number(targetRaw);
      const unitRaw = params.get("unit");
      if (unitRaw) kpi.unit = unitRaw;
      const methodRaw = params.get(
        "measurement_method",
      ) as MeasurementMethod | null;
      if (methodRaw) {
        kpi.measurementMethod = methodRaw;
      }
      kpi.version += 1;
      kpi.updatedAt = FIXED_NOW_ISO;
      state.mutations.push({
        method,
        path: pathname,
        node: kpi.node,
        collection: "kpi",
        payload: { ...kpi },
      });
      return route.fulfill({
        status: 200,
        contentType: "text/html",
        body: renderReportsFragment(state, `Updated KPI "${kpi.name}".`),
      });
    }

    if (method === "POST" && pathname === "/follows") {
      const params = new URLSearchParams(request.postData() ?? "");
      const follow: MockFollow = {
        id: `follow-${state.follows.length + 1}`,
        node: defaultNode.name,
        subject: state.viewer.id,
        mode: params.get("mode") === "selected" ? "selected" : "all_followed",
        kgiIds: state.kgis.map((k) => k.id),
        nodeIds: [defaultNode.name],
        dutyIds: state.duties
          .filter((d) => d.requesterId === state.viewer.id)
          .map((d) => d.id),
        batchMinutes: Number(params.get("batch_minutes") ?? "60"),
        everyTime: false,
      };
      state.follows = [
        ...state.follows.filter((f) => f.subject !== state.viewer.id),
        follow,
      ];
      state.mutations.push({
        method,
        path: pathname,
        node: defaultNode.name,
        collection: "follow",
        payload: { ...follow },
      });
      return route.fulfill({
        status: 200,
        contentType: "text/html",
        body: renderReportsFragment(
          state,
          `Saved follow preferences in default Node "${defaultNode.name}".`,
        ),
      });
    }

    return route.fulfill({ status: 404, body: "Not found" });
  });

  await page.route("**/api/**", async (route) => {
    const request = route.request();
    const url = new URL(request.url());
    const pathname = url.pathname;
    const method = request.method().toUpperCase();

    if (pathname === "/api/events/stream") return route.abort();
    if (pathname === "/api/session") {
      return route.fulfill({
        json: { access, node_id: DEFAULT_NODE_ADDRESS },
      });
    }
    if (pathname === "/api/tenants/acme/nodes") {
      return route.fulfill({ json: visibleNodes });
    }
    if (pathname === "/api/state") {
      return route.fulfill({
        json: {
          access,
          node: { id: DEFAULT_NODE_ADDRESS },
          deployment: {
            id: DEFAULT_NODE_ADDRESS,
            endpoint: "http://localhost",
            protocol_version: "0.1",
            key: null,
          },
          registry: [],
          threads: [],
          tasks: [],
          artifacts: [],
          events: state.bellNotices.map((notice, index) => ({
            id: `report-notice-evt-${index + 1}`,
            sequence: 100 + index,
            kind: "task.completed",
            thread_id: `report-thread-${index + 1}`,
            node: defaultNode.name,
            created_at: FIXED_NOW_ISO,
            data: {
              task: {
                id: `report-task-${index + 1}`,
                thread_id: `report-thread-${index + 1}`,
                title: `${notice.title}: ${notice.body}`,
                status: "COMPLETED",
                started_by_duty: "duty-report-follow",
                revision: 1,
                link: notice.link,
              },
            },
          })),
          runs: [],
          conversations: [],
          next_cursors: {
            threads: null,
            tasks: null,
            runs: null,
            artifacts: null,
            human_requests: null,
            conversations: null,
          },
          human_requests: [],
          installations: [],
        },
      });
    }
    if (pathname.endsWith("/org-chart")) {
      return route.fulfill({ json: emptyOrgChart });
    }
    if (pathname === "/api/duties/notices") {
      return route.fulfill({ json: { stopped: [], scheduled_tasks: [] } });
    }
    const kanbanMatch = /^\/api\/nodes\/([^/]+)\/kanban$/.exec(pathname);
    if (kanbanMatch) {
      return route.fulfill({
        json: buildKanbanResponse(state, decodeURIComponent(kanbanMatch[1])),
      });
    }
    if (pathname === "/api/tenant-apps" && method === "GET") {
      return route.fulfill({
        json: [
          {
            id: "aidash.reports",
            source: "builtin",
            name: { en: "Reports", ja: "レポート" },
            description: {
              en: "Built-in model-free Reports app.",
            },
            versions: [
              {
                id: "aidash.reports",
                version: "1.0.0",
                source: "builtin",
                name: { en: "Reports", ja: "レポート" },
                description: { en: "Initial built-in release." },
                declared_effects: [
                  "records:read",
                  "records:write",
                  "aidash:tasks",
                  "aidash:runs",
                  "aidash:people",
                  "aidash:duties",
                  "aidash:decisions",
                  "aidash:spend",
                  "aidash:settings",
                  "notify",
                ],
                bundled_tools: [
                  {
                    name: "report-router",
                    runtime: "typescript",
                    declared_effects: ["records:read", "notify"],
                  },
                  {
                    name: "measure-throughput",
                    runtime: "python",
                    declared_effects: [
                      "records:read",
                      "records:write",
                      "aidash:tasks",
                    ],
                  },
                ],
                settings_schema: { type: "object" },
                approved: true,
                withdrawn: false,
                created_at: "2026-12-19T00:00:00Z",
              },
            ],
            serving: {
              app_id: "aidash.reports",
              version: "1.0.0",
              pod_status: "running",
              always_on: false,
            },
            placements: [reportsPlacement],
          },
        ],
      });
    }
    if (pathname === "/api/app-placements" && method === "GET") {
      return route.fulfill({ json: [reportsPlacement] });
    }
    if (pathname === "/api/app-placements/warm" && method === "POST") {
      return route.fulfill({ status: 204 });
    }
    if (
      pathname === "/api/app-placements/plc-reports/ticket" &&
      method === "POST"
    ) {
      return route.fulfill({
        json: {
          url: `${REPORTS_ORIGIN}/_aidash/ticket?t=one-time`,
          origin: REPORTS_ORIGIN,
          expires_at: "2026-12-19T09:00:00Z",
          pod_status: "running",
        },
      });
    }

    return route.fulfill({ json: [] });
  });
}

test("V1: Tenant and Node Admins create KGIs, record measurements, and see progress and pace in viewer.timeZone", async ({
  page,
}) => {
  const adminState = createBaseState(ALICE_ADMIN);
  await mockReportsDashboard(page, adminState);
  await page.goto(`/nodes/${defaultNode.name}/apps/plc-reports`);

  const iframe = page.locator('iframe[title="Reports"]');
  await expect(iframe).toBeVisible();
  await expect(iframe).toHaveAttribute("sandbox", SANDBOX_VALUE);
  expect((await iframe.getAttribute("sandbox")) ?? "").not.toContain(
    "allow-top-navigation",
  );

  const frame = page.frameLocator('iframe[title="Reports"]');
  await expect(frame.getByRole("heading", { name: "Reports" })).toBeVisible();
  await expect(frame.locator(".rp-subtitle")).toContainText("no model");
  await expect(frame.locator(".rp-header")).toContainText("TZ: Asia/Tokyo");

  // Verify exact 9-section order and default fold states (#1868 decision 2).
  const sectionIds = await frame
    .locator("[data-section-id]")
    .evaluateAll((els) => els.map((el) => el.getAttribute("data-section-id")));
  expect(sectionIds).toEqual([...REPORT_SECTION_ORDER]);
  await expect(
    frame.locator('section[data-section-id="pending_decisions"]'),
  ).toHaveCount(1);
  await expect(frame.locator('section[data-section-id="kgis"]')).toHaveCount(1);
  expect(
    await frame
      .locator('details[data-section-id="uncertified_kpis"]')
      .getAttribute("open"),
  ).toBeNull();

  // Tenant Admin creates a Tenant KGI stored in the Tenant's default Node.
  await frame.getByRole("button", { name: "New KGI" }).click();
  const dialog = frame.getByRole("dialog", { name: "New KGI" });
  await dialog.locator('select[name="scope"]').selectOption("tenant");
  await dialog.locator('input[name="name"]').fill("Shipped PRs");
  await dialog.locator('input[name="unit"]').fill("prs");
  await dialog.locator('input[name="target"]').fill("100");
  await dialog.getByRole("button", { name: "Create KGI" }).click();

  await expect(frame.locator('[data-kgi-id="kgi-1"]')).toContainText(
    "Shipped PRs",
  );
  expect(adminState.mutations[0]).toMatchObject({
    node: defaultNode.name,
    collection: "kgi",
  });

  // Measurement Duty runs Script tool (`40 prs` at mid-month -> expected 50 -> behind pace 20%).
  adminState.measurements.push({
    id: "meas-script-1",
    node: defaultNode.name,
    indicatorId: "kgi-1",
    value: 40,
    unit: "prs",
    status: "ok",
    measuredAt: "2026-12-16T03:00:00Z",
    createdBy: ALICE_ADMIN.id,
    writerKind: "script_tool",
    runId: "run-meas-1",
    scriptToolVersion: "aidash.reports.measure-throughput@1.0.0",
  });
  // Record a failed measurement so timestamp formatting in Asia/Tokyo is visible.
  adminState.measurements.push({
    id: "meas-script-fail",
    node: defaultNode.name,
    indicatorId: "kgi-1",
    value: null,
    unit: "prs",
    status: "failed",
    error: "upstream timeout",
    measuredAt: "2026-12-16T03:00:00Z",
    createdBy: ALICE_ADMIN.id,
    writerKind: "script_tool",
    runId: "run-meas-2",
    scriptToolVersion: "aidash.reports.measure-throughput@1.0.0",
  });

  await page.reload();
  const kgiCard = frame.locator('[data-kgi-id="kgi-1"]');
  await expect(kgiCard).toContainText("40 prs");
  await expect(kgiCard).toContainText("behind pace 20%");
  await expect(kgiCard.locator(".rp-progress-fill")).toHaveAttribute(
    "data-progress",
    "40",
  );
  // 2026-12-16T03:00:00Z rendered in Asia/Tokyo (UTC+9) must show 12:00 PM, not 3:00 AM.
  await expect(kgiCard).toContainText("12:00 PM");
  await expect(kgiCard).toContainText("Last good: 40");

  // Manual entry raises total to 55 prs -> pace switches to on track.
  await frame.getByRole("button", { name: "Record measurement" }).click();
  const measDialog = frame.getByRole("dialog", {
    name: "Record manual measurement",
  });
  await measDialog.locator('input[name="value"]').fill("15");
  await measDialog.getByRole("button", { name: "Write measurement" }).click();
  await expect(kgiCard).toContainText("55 prs");
  await expect(kgiCard).toContainText("on track");
  await expect(kgiCard.locator(".rp-progress-fill")).toHaveAttribute(
    "data-progress",
    "55",
  );

  // Node Admin creates a Node KGI scoped to node-eng and cannot choose Tenant KGI scope.
  const bobState = createBaseState(BOB_NODE_ADMIN);
  await page.unrouteAll({ behavior: "ignoreErrors" });
  await mockReportsDashboard(page, bobState);
  await page.goto(`/nodes/${ENG_NODE.name}/apps/plc-reports`);
  await frame.getByRole("button", { name: "New KGI" }).click();
  const bobDialog = frame.getByRole("dialog", { name: "New KGI" });
  await expect(
    bobDialog.locator('select[name="scope"] option[value="tenant"]'),
  ).toHaveCount(0);
  await bobDialog.locator('select[name="node"]').selectOption(ENG_NODE.name);
  await bobDialog.locator('input[name="name"]').fill("Eng Throughput");
  await bobDialog.locator('input[name="target"]').fill("50");
  await bobDialog.getByRole("button", { name: "Create KGI" }).click();
  await expect(frame.locator('[data-kgi-id="kgi-1"]')).toContainText(
    "Eng Throughput",
  );
  expect(bobState.mutations[0]).toMatchObject({
    node: ENG_NODE.name,
    collection: "kgi",
  });
});

test("V2: Agent KPI proposal starts uncertified (folded), survives target-only edit after Certification, and lapses on unit or measurement change", async ({
  page,
}) => {
  const state = createBaseState(BOB_NODE_ADMIN);
  state.kgis.push({
    id: "kgi-eng",
    node: ENG_NODE.name,
    version: 1,
    scope: "node",
    name: "Eng Throughput",
    unit: "prs",
    direction: "higher_is_better",
    target: 100,
    period: "month",
    deadline: null,
    aggregation: "sum",
    timeZone: "Asia/Tokyo",
    measurementMethod: "certified_script",
    ownerId: BOB_NODE_ADMIN.id,
    successorId: null,
    paceThreshold: 0.2,
    status: "active",
    createdBy: BOB_NODE_ADMIN.id,
    createdAt: "2026-12-01T00:00:00Z",
    updatedAt: "2026-12-01T00:00:00Z",
  });
  state.kpis.push({
    id: "kpi-agent-1",
    node: ENG_NODE.name,
    version: 1,
    name: "PR Review Velocity",
    unit: "prs",
    direction: "higher_is_better",
    target: 20,
    period: "month",
    aggregation: "sum",
    timeZone: "Asia/Tokyo",
    measurementMethod: "certified_script",
    scriptToolVersion: "aidash.reports.measure-throughput@1.0.0",
    marketplaceVersion: null,
    kgiId: "kgi-eng",
    dutyId: "duty-review",
    createdBy: AGENT_WORKER.id,
    createdAt: "2026-12-02T00:00:00Z",
    updatedAt: "2026-12-02T00:00:00Z",
  });

  await mockReportsDashboard(page, state);
  await page.goto(`/nodes/${ENG_NODE.name}/apps/plc-reports`);
  const frame = page.frameLocator('iframe[title="Reports"]');

  const uncertifiedSection = frame.locator(
    'details[data-section-id="uncertified_kpis"]',
  );
  const certifiedSection = frame.locator(
    'details[data-section-id="certified_kpis"]',
  );

  // Starts folded by default with "uncertified (agent-proposed)" badge.
  expect(await uncertifiedSection.getAttribute("open")).toBeNull();
  await uncertifiedSection.locator("summary").click();
  await expect(uncertifiedSection).toContainText("PR Review Velocity");
  await expect(uncertifiedSection).toContainText(
    "uncertified (agent-proposed)",
  );

  // Node Admin certifies v1 -> moves to certified_kpis.
  await uncertifiedSection.getByRole("button", { name: "Certify v1" }).click();
  await expect(certifiedSection).toContainText("PR Review Velocity");
  await expect(certifiedSection).toContainText("certified (v1)");
  expect(state.certifications).toHaveLength(1);
  expect(state.certifications[0]).toMatchObject({
    node: ENG_NODE.name,
    kpiId: "kpi-agent-1",
    certifiedVersion: 1,
  });

  // Target-only edit keeps Certification intact.
  await certifiedSection.getByRole("button", { name: "Edit" }).click();
  const targetDialog = frame.getByRole("dialog", {
    name: "Edit KPI: PR Review Velocity",
  });
  await targetDialog.locator('input[name="target"]').fill("35");
  await targetDialog.getByRole("button", { name: "Save KPI" }).click();
  await expect(certifiedSection).toContainText("certified (v1)");
  await expect(certifiedSection).toContainText("target 35");

  // Unit change invalidates Certification and moves KPI back to uncertified_kpis.
  await certifiedSection.getByRole("button", { name: "Edit" }).click();
  const unitDialog = frame.getByRole("dialog", {
    name: "Edit KPI: PR Review Velocity",
  });
  await unitDialog.locator('input[name="unit"]').fill("hours");
  await unitDialog.getByRole("button", { name: "Save KPI" }).click();
  await uncertifiedSection.locator("summary").click();
  await expect(uncertifiedSection).toContainText(
    "certification lapsed (was v1)",
  );
  await expect(uncertifiedSection).toContainText("meaning changed (unit)");

  // Re-certify at v3, then change measurement method -> lapses again.
  await uncertifiedSection.getByRole("button", { name: "Certify v3" }).click();
  await expect(certifiedSection).toContainText("certified (v3)");
  await certifiedSection.getByRole("button", { name: "Edit" }).click();
  const methodDialog = frame.getByRole("dialog", {
    name: "Edit KPI: PR Review Velocity",
  });
  await methodDialog
    .locator('select[name="measurement_method"]')
    .selectOption("manual_entry");
  await methodDialog.getByRole("button", { name: "Save KPI" }).click();
  await expect(uncertifiedSection).toContainText(
    "certification lapsed (was v3)",
  );
  await expect(uncertifiedSection).toContainText(
    "measurement changed (measurement method)",
  );
});

test("V3: Report Duty template targets the Tenant's default Node and emits bell-only notices strictly on change", async ({
  page,
}) => {
  const state = createBaseState(ALICE_ADMIN);
  state.kgis.push({
    id: "kgi-tenant",
    node: defaultNode.name,
    version: 1,
    scope: "tenant",
    name: "Shipped PRs",
    unit: "prs",
    direction: "higher_is_better",
    target: 100,
    period: "month",
    deadline: null,
    aggregation: "sum",
    timeZone: "Asia/Tokyo",
    measurementMethod: "certified_script",
    ownerId: ALICE_ADMIN.id,
    successorId: null,
    paceThreshold: 0.2,
    status: "active",
    createdBy: ALICE_ADMIN.id,
    createdAt: "2026-12-01T00:00:00Z",
    updatedAt: "2026-12-01T00:00:00Z",
  });
  state.measurements.push({
    id: "m-1",
    node: defaultNode.name,
    indicatorId: "kgi-tenant",
    value: 40,
    unit: "prs",
    status: "ok",
    measuredAt: "2026-12-10T03:00:00Z",
    createdBy: ALICE_ADMIN.id,
    writerKind: "script_tool",
    scriptToolVersion: "aidash.reports.measure-throughput@1.0.0",
  });

  const bridgeMessages: Array<Record<string, unknown>> = [];
  await page.exposeFunction(
    "recordBridgeMessage",
    (payload: Record<string, unknown>) => {
      bridgeMessages.push(payload);
    },
  );
  await page.addInitScript(() => {
    window.addEventListener("message", (event) => {
      if (event.data && event.data.type === "aidash:open") {
        void (
          window as unknown as {
            recordBridgeMessage: (p: Record<string, unknown>) => Promise<void>;
          }
        ).recordBridgeMessage(event.data as Record<string, unknown>);
      }
    });
  });

  await mockReportsDashboard(page, state);
  // Open from a NON-default Node to prove Report Duty prefill targets Tenant's default Node.
  await page.goto(`/nodes/${ENG_NODE.name}/apps/plc-reports`);
  const frame = page.frameLocator('iframe[title="Reports"]');

  await frame.getByRole("button", { name: "Follow settings" }).click();
  const followDialog = frame.getByRole("dialog", {
    name: "Follow settings & Report Duty",
  });
  await followDialog.locator('input[name="batch_minutes"]').fill("45");
  await followDialog
    .getByRole("button", { name: "Save follow Record" })
    .click();
  expect(state.mutations[0]).toMatchObject({
    node: defaultNode.name,
    collection: "follow",
  });

  // Trigger Report Duty template prefill and verify it targets the Tenant's default Node.
  await frame.getByRole("button", { name: "Follow settings" }).click();
  await frame
    .getByRole("button", { name: "Create Report Duty from template" })
    .click();
  await expect.poll(() => bridgeMessages.length).toBeGreaterThan(0);
  expect(bridgeMessages[bridgeMessages.length - 1]).toEqual({
    type: "aidash:open",
    target: "duty_template",
    id: "reports.follow",
    params: {
      node: defaultNode.name,
      scope: "all_followed",
      batch_minutes: "45",
    },
  });

  // Initial snapshot baseline + unchanged re-run emit zero notices (no bell, no mail).
  const baselineRun = runReportRouter(state);
  expect(baselineRun.should_notify).toBe(false);
  expect(baselineRun.notifications).toEqual([]);
  const unchangedRun = runReportRouter(state);
  expect(unchangedRun.should_notify).toBe(false);
  expect(unchangedRun.notifications).toEqual([]);
  expect(state.bellNotices).toHaveLength(0);
  expect(state.mailDeliveries).toHaveLength(0);

  // Re-read state on window focus (#664) — unchanged re-run must keep the bell quiet.
  await page.evaluate(() => window.dispatchEvent(new Event("focus")));
  const bell = page.getByRole("button", { name: "Notifications", exact: true });
  await expect(bell.locator(".bg-brand-mark")).toHaveCount(0);

  // Changing the followed KGI emits exactly one bell-only notice linking to the Reports app.
  state.measurements.push({
    id: "m-2",
    node: defaultNode.name,
    indicatorId: "kgi-tenant",
    value: 15,
    unit: "prs",
    status: "ok",
    measuredAt: "2026-12-16T03:00:00Z",
    createdBy: ALICE_ADMIN.id,
    writerKind: "script_tool",
    scriptToolVersion: "aidash.reports.measure-throughput@1.0.0",
  });
  const changedRun = runReportRouter(state);
  expect(changedRun.should_notify).toBe(true);
  expect(changedRun.uses_model).toBe(false);
  expect(changedRun.notifications).toHaveLength(1);
  expect(changedRun.notifications[0]).toMatchObject({
    channel: "bell",
    title: "Report updated (1 change)",
    body: "KGI Shipped PRs updated (40 -> 55)",
    link: `/nodes/${defaultNode.name}/apps/plc-reports`,
  });
  expect(state.mailDeliveries).toHaveLength(0);

  await page.evaluate(() => window.dispatchEvent(new Event("focus")));
  await expect(bell.locator(".bg-brand-mark")).toBeVisible();
  await bell.click();
  const center = page.locator(".intent-notifications");
  await expect(center).toContainText("KGI Shipped PRs updated (40 -> 55)");
});

test("V4: second user sees only readable rows and model-written values are marked self-reported and excluded from KGI totals", async ({
  page,
}) => {
  const adminState = createBaseState(ALICE_ADMIN);
  adminState.kgis.push(
    {
      id: "kgi-tenant",
      node: defaultNode.name,
      version: 1,
      scope: "tenant",
      name: "Tenant Revenue",
      unit: "units",
      direction: "higher_is_better",
      target: 100,
      period: "month",
      deadline: null,
      aggregation: "sum",
      timeZone: "UTC",
      measurementMethod: "certified_script",
      ownerId: ALICE_ADMIN.id,
      successorId: null,
      paceThreshold: 0.2,
      status: "active",
      createdBy: ALICE_ADMIN.id,
      createdAt: "2026-12-01T00:00:00Z",
      updatedAt: "2026-12-01T00:00:00Z",
    },
    {
      id: "kgi-eng-orphan",
      node: ENG_NODE.name,
      version: 1,
      scope: "node",
      name: "Restricted Eng KGI",
      unit: "tasks",
      direction: "higher_is_better",
      target: 50,
      period: "month",
      deadline: null,
      aggregation: "sum",
      timeZone: "UTC",
      measurementMethod: "certified_script",
      ownerId: DANA_LEFT.id,
      successorId: null,
      paceThreshold: 0.2,
      status: "active",
      createdBy: DANA_LEFT.id,
      createdAt: "2026-12-01T00:00:00Z",
      updatedAt: "2026-12-01T00:00:00Z",
    },
  );
  adminState.kpis.push({
    id: "kpi-tenant-self",
    node: defaultNode.name,
    version: 1,
    name: "Tenant Intake Rate",
    unit: "units",
    direction: "higher_is_better",
    target: 20,
    period: "month",
    aggregation: "sum",
    timeZone: "UTC",
    measurementMethod: "certified_script",
    scriptToolVersion: null,
    marketplaceVersion: null,
    kgiId: "kgi-tenant",
    dutyId: "duty-intake",
    createdBy: AGENT_WORKER.id,
    createdAt: "2026-12-01T00:00:00Z",
    updatedAt: "2026-12-01T00:00:00Z",
  });
  adminState.measurements.push(
    {
      id: "m-script",
      node: defaultNode.name,
      indicatorId: "kgi-tenant",
      value: 30,
      unit: "units",
      status: "ok",
      measuredAt: "2026-12-10T03:00:00Z",
      createdBy: ALICE_ADMIN.id,
      writerKind: "script_tool",
      runId: "run-meas-1",
      scriptToolVersion: "aidash.reports.measure-throughput@1.0.0",
    },
    {
      id: "m-person",
      node: defaultNode.name,
      indicatorId: "kgi-tenant",
      value: 15,
      unit: "units",
      status: "ok",
      measuredAt: "2026-12-11T03:00:00Z",
      createdBy: ALICE_ADMIN.id,
      writerKind: "person",
      runId: null,
      scriptToolVersion: null,
    },
    {
      id: "m-model-kgi",
      node: defaultNode.name,
      indicatorId: "kgi-tenant",
      value: 999,
      unit: "units",
      status: "ok",
      measuredAt: "2026-12-12T03:00:00Z",
      createdBy: AGENT_WORKER.id,
      writerKind: "model",
      runId: "run-llm-1",
      scriptToolVersion: null,
    },
    {
      id: "m-unattributed-run",
      node: defaultNode.name,
      indicatorId: "kgi-tenant",
      value: 500,
      unit: "units",
      status: "ok",
      measuredAt: "2026-12-13T03:00:00Z",
      createdBy: ALICE_ADMIN.id,
      runId: "run-unattributed",
      scriptToolVersion: null,
    },
    {
      id: "m-model-kpi",
      node: defaultNode.name,
      indicatorId: "kpi-tenant-self",
      value: 12,
      unit: "units",
      status: "ok",
      measuredAt: "2026-12-14T03:00:00Z",
      createdBy: AGENT_WORKER.id,
      writerKind: "model",
      runId: "run-llm-2",
      scriptToolVersion: null,
    },
  );
  adminState.duties.push(
    {
      id: "duty-intake",
      name: "Default Intake Duty",
      node: defaultNode.name,
      requesterId: ALICE_ADMIN.id,
      finishedTasksCount: 4,
      previousFinishedTasksCount: 2,
      spend: 20,
      previousSpend: 10,
    },
    {
      id: "duty-eng-private",
      name: "Restricted Eng Duty",
      node: ENG_NODE.name,
      requesterId: DANA_LEFT.id,
      finishedTasksCount: 9,
      previousFinishedTasksCount: 5,
      spend: 80,
      previousSpend: 40,
      stoppedReason: "requester_left",
    },
  );

  // Admin sees both default-node and node-eng rows plus the KGI takeover decision.
  await mockReportsDashboard(page, adminState);
  await page.goto(`/nodes/${defaultNode.name}/apps/plc-reports`);
  const frame = page.frameLocator('iframe[title="Reports"]');
  await expect(frame.locator('[data-count="kgis"]')).toHaveText("2");
  await expect(frame.locator('[data-kgi-id="kgi-eng-orphan"]')).toBeVisible();
  await expect(
    frame.locator('[data-section-id="pending_decisions"]'),
  ).toContainText("KGI awaiting takeover: Restricted Eng KGI");

  // KGI total counts script (30) + person (15) = 45; ignores 999 and 500 model/run values.
  const tenantKgi = frame.locator('[data-kgi-id="kgi-tenant"]');
  await expect(tenantKgi).toContainText("45 units");
  await expect(tenantKgi).not.toContainText("1044");
  await expect(tenantKgi).not.toContainText("1544");
  await expect(tenantKgi).toContainText("2 model values excluded");

  // Model-written KPI value displays with "self-reported" badge without moving KGI total.
  await frame
    .locator('details[data-section-id="uncertified_kpis"] summary')
    .click();
  const kpiCard = frame.locator('article[data-kpi-id="kpi-tenant-self"]');
  await expect(kpiCard).toContainText("12 units");
  await expect(kpiCard).toContainText("self-reported");

  // Second user (carol) can read only default-node: sees fewer KGIs, zero takeover decisions, zero eng Duties.
  const carolState: ReportsFixtureState = {
    ...adminState,
    viewer: CAROL_MEMBER,
  };
  await page.unrouteAll({ behavior: "ignoreErrors" });
  await mockReportsDashboard(page, carolState);
  await page.goto(`/nodes/${defaultNode.name}/apps/plc-reports`);
  await expect(frame.locator('[data-count="kgis"]')).toHaveText("1");
  await expect(frame.locator('[data-kgi-id="kgi-tenant"]')).toBeVisible();
  await expect(frame.locator('[data-kgi-id="kgi-eng-orphan"]')).toHaveCount(0);
  await expect(
    frame.locator('[data-section-id="pending_decisions"]'),
  ).not.toContainText("KGI awaiting takeover");
  await expect(
    frame.locator('[data-section-id="stopped_work"]'),
  ).not.toContainText("Restricted Eng Duty");
});

test("V5: Pending decisions matches Kanban your_turn and stopped work matches stuck", async ({
  page,
}) => {
  const state = createBaseState(ALICE_ADMIN);
  state.cards.push(
    {
      thread_id: "thread-101",
      number: 101,
      title: "Approve release",
      column: "your_turn",
      ending: null,
      conducted: false,
      participant_count: 2,
      why: "Approval requested",
      requester: "Alice",
      open_questions: 0,
      open_approvals: 1,
      tasks_by_status: { WAITING_APPROVAL: 1 },
      last_changed_at: "2026-12-16T09:00:00Z",
      closed_at: null,
      node: defaultNode.name,
    },
    {
      thread_id: "thread-102",
      number: 102,
      title: "Answer schema question",
      column: "your_turn",
      ending: null,
      conducted: false,
      participant_count: 2,
      why: "Question waiting",
      requester: "Alice",
      open_questions: 1,
      open_approvals: 0,
      tasks_by_status: { WAITING_USER: 1 },
      last_changed_at: "2026-12-16T09:30:00Z",
      closed_at: null,
      node: defaultNode.name,
    },
    {
      thread_id: "thread-201",
      number: 201,
      title: "Fix flaking runner",
      column: "stuck",
      ending: null,
      conducted: false,
      participant_count: 1,
      why: "Runner stalled",
      requester: "Alice",
      open_questions: 0,
      open_approvals: 0,
      tasks_by_status: { RUNNING: 1 },
      last_changed_at: "2026-12-16T08:00:00Z",
      closed_at: null,
      node: defaultNode.name,
      stuckReason: "waiting on runner",
    },
    {
      thread_id: "thread-301",
      number: 301,
      title: "Background indexing",
      column: "doing",
      ending: null,
      conducted: false,
      participant_count: 1,
      why: "In progress",
      requester: "Alice",
      open_questions: 0,
      open_approvals: 0,
      tasks_by_status: { RUNNING: 1 },
      last_changed_at: "2026-12-16T10:00:00Z",
      closed_at: null,
      node: defaultNode.name,
    },
  );

  await mockReportsDashboard(page, state);
  await page.goto("/kanban");
  const yourTurnRegion = page.getByRole("region", {
    name: "Your turn",
    exact: true,
  });
  const stuckRegion = page.getByRole("region", { name: "Stuck", exact: true });
  await expect(yourTurnRegion).toContainText("T-101");
  await expect(yourTurnRegion).toContainText("Approve release");
  await expect(yourTurnRegion).toContainText("T-102");
  await expect(yourTurnRegion).toContainText("Answer schema question");
  await expect(yourTurnRegion).not.toContainText("T-301");
  await expect(stuckRegion).toContainText("T-201");
  await expect(stuckRegion).toContainText("Fix flaking runner");
  await expect(stuckRegion).not.toContainText("T-301");

  const kanbanData = (await page.evaluate(
    (nodeName) =>
      fetch(`/api/nodes/${nodeName}/kanban`).then((response) =>
        response.json(),
      ),
    defaultNode.name,
  )) as {
    your_turn: { cards: Array<{ thread_id: string }> };
    stuck: { cards: Array<{ thread_id: string }> };
  };
  const expectedYourTurnIds = kanbanData.your_turn.cards
    .map((c) => c.thread_id)
    .sort();
  const expectedStuckIds = kanbanData.stuck.cards
    .map((c) => c.thread_id)
    .sort();

  await page.goto(`/nodes/${defaultNode.name}/apps/plc-reports`);
  const frame = page.frameLocator('iframe[title="Reports"]');
  const pendingSection = frame.locator(
    'section[data-section-id="pending_decisions"]',
  );
  const stoppedSection = frame.locator(
    'details[data-section-id="stopped_work"]',
  );
  await expect(pendingSection).toBeVisible();
  await expect(pendingSection.locator("[data-card-id]").first()).toBeVisible();
  await expect(stoppedSection.locator("[data-card-id]").first()).toBeAttached();

  const reportPendingCardIds = await pendingSection
    .locator("[data-card-id]")
    .evaluateAll((els) =>
      els
        .map((el) => el.getAttribute("data-card-id") ?? "")
        .filter(Boolean)
        .sort(),
    );
  const reportStoppedCardIds = await stoppedSection
    .locator("[data-card-id]")
    .evaluateAll((els) =>
      els
        .map((el) => el.getAttribute("data-card-id") ?? "")
        .filter(Boolean)
        .sort(),
    );

  expect(reportPendingCardIds).toEqual(expectedYourTurnIds);
  expect(reportStoppedCardIds).toEqual(expectedStuckIds);
  await expect(pendingSection).not.toContainText("Background indexing");
  await expect(stoppedSection).not.toContainText("Background indexing");
  // Report links pending/stopped items back to their Cards and never lists raw tool calls.
  await expect(
    pendingSection.locator(
      'button[data-open-target="card"][data-open-id="thread-101"]',
    ),
  ).toBeVisible();
  await expect(
    stoppedSection.locator(
      'button[data-open-target="card"][data-open-id="thread-201"]',
    ),
  ).toBeVisible();
  await expect(frame.locator(".rp-root")).not.toContainText("tool_call");
});
