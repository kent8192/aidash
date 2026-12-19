/**
 * Pure domain and aggregation engine for the built-in Reports app (#1868).
 *
 * Strictly zero side effects and zero model calls: runs identically in the
 * App Server, the bundled `report-router` Script tool, and `deno test`.
 */

export const REPORT_SECTION_ORDER = [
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

export type ReportSectionId = (typeof REPORT_SECTION_ORDER)[number];

export const COLLECTIONS = {
  kgi: "kgi",
  kpi: "kpi",
  measurement: "measurement",
  certification: "certification",
  follow: "follow",
} as const;

export type Direction = "higher_is_better" | "lower_is_better";
export type IndicatorPeriod = "week" | "month" | "quarter" | "cumulative";
export type IndicatorAggregation = "sum" | "count" | "latest" | "average";
export type MeasurementMethod =
  | "aidash_records"
  | "marketplace_measurement"
  | "certified_script"
  | "manual_entry"
  | "self_reported";

export type WriterKind =
  | "person"
  | "script_tool"
  | "model"
  | "agent"
  | "unknown";

export interface RecordProvenance {
  writerKind?: WriterKind;
  writerId?: string;
  runId?: string | null;
  scriptToolVersion?: string | null;
}

export interface RecordEntry<T> {
  id: string;
  node: string;
  version: number;
  data: T;
  createdBy: string;
  createdAt: string;
  updatedBy: string;
  updatedAt: string;
  provenance?: RecordProvenance;
}

export interface IndicatorLimits {
  tenant_kgi: number;
  node_kgi: number;
  duty_kpi: number;
}

export interface DefaultFollowRules {
  tenant_kgis: boolean;
  administered_node_kgis: boolean;
  requested_duties: boolean;
  default_batch_minutes: number;
  default_pace_threshold_ratio: number;
}

export interface ReportsPlacementSettings {
  limits: IndicatorLimits;
  measurement_retention_months: number;
  default_follow_rules: DefaultFollowRules;
}

export const DEFAULT_PLACEMENT_SETTINGS: ReportsPlacementSettings = {
  limits: {
    tenant_kgi: 3,
    node_kgi: 3,
    duty_kpi: 3,
  },
  measurement_retention_months: 13,
  default_follow_rules: {
    tenant_kgis: true,
    administered_node_kgis: true,
    requested_duties: true,
    default_batch_minutes: 60,
    default_pace_threshold_ratio: 0.2,
  },
};

export interface PersonInfo {
  id: string;
  displayName: string;
  kind: "member" | "agent";
  isTenantAdmin: boolean;
  nodeRoles: Record<string, string>;
  left?: boolean;
}

export interface KgiData {
  scope: "tenant" | "node";
  name: string;
  unit: string;
  direction: Direction;
  target: number | null;
  period: IndicatorPeriod;
  deadline?: string | null;
  aggregation: IndicatorAggregation;
  timeZone: string;
  measurementMethod: MeasurementMethod;
  scriptToolVersion?: string | null;
  marketplaceVersion?: string | null;
  marketplaceCarryOver?: boolean;
  successorId?: string | null;
  ownerId?: string | null;
  paceThreshold?: number;
  status?: "active" | "ended";
  endedAt?: string | null;
  endedBy?: string | null;
}

export interface KpiData {
  name: string;
  unit: string;
  direction: Direction;
  target: number | null;
  period: IndicatorPeriod;
  deadline?: string | null;
  aggregation: IndicatorAggregation;
  timeZone: string;
  measurementMethod: MeasurementMethod;
  scriptToolVersion?: string | null;
  marketplaceVersion?: string | null;
  marketplaceCarryOver?: boolean;
  successorId?: string | null;
  ownerId?: string | null;
  kgiId: string;
  dutyId: string;
  status?: "active" | "ended";
}

export interface MeasurementData {
  indicatorId: string;
  value: number | null;
  unit?: string;
  status?: "ok" | "failed";
  error?: string | null;
  measuredAt: string;
  sourceKind?: string;
  scriptToolVersion?: string | null;
}

export interface KgiCertificationSnapshot {
  unit: string;
  direction: Direction;
  period: IndicatorPeriod;
  aggregation: IndicatorAggregation;
  measurementMethod: MeasurementMethod;
  scriptToolVersion?: string | null;
  marketplaceVersion?: string | null;
}

export interface CertificationSnapshot extends KgiCertificationSnapshot {
  kgiId: string;
}

export interface CertificationData {
  targetKind?: "kpi" | "kgi";
  kpiId?: string;
  kgiId?: string;
  certifiedVersion: number;
  certifiedBy: string;
  certifiedAt: string;
  certifierRole?: "tenant_admin" | "node_admin";
  snapshot: CertificationSnapshot | KgiCertificationSnapshot;
}

export interface FollowData {
  subject: string;
  mode: "all_followed" | "selected";
  kgiIds: string[];
  nodeIds: string[];
  dutyIds: string[];
  batchMinutes?: number;
  everyTime?: boolean;
}

export interface DecisionItem {
  id: string;
  kind: string;
  title?: string;
  cardId?: string | null;
  node: string;
  waitedSeconds: number;
  link?: string | null;
}

export interface TaskItem {
  id: string;
  title: string;
  node: string;
  cardId?: string | null;
  dutyId?: string | null;
  status: string;
  column: string;
  goalJudgment?: "met" | "not_yet_met" | "impossible" | null;
  assignedAgent?: string | null;
  deadline?: string | null;
  completedAt?: string | null;
  stuck?: boolean;
  stuckReason?: string | null;
}

export interface DutyItem {
  id: string;
  name: string;
  node: string;
  requesterId: string;
  enabled: boolean;
  stoppedReason?:
    | "requester_left"
    | "hard_limit"
    | "repeated_trigger_failure"
    | null;
  finishedTasksCount: number;
  previousFinishedTasksCount?: number;
  spend?: number;
  previousSpend?: number;
}

export interface BudgetStanding {
  scope: "tenant" | "node" | "duty" | "self";
  label: string;
  node?: string | null;
  dutyId?: string | null;
  spent: number;
  limit: number | null;
  softLimit?: number | null;
  hardLimit?: number | null;
  standing?: "under" | "soft" | "hard";
}

export interface SpendSummary {
  periodTotal: number;
  currency: string;
  budgets: BudgetStanding[];
}

export interface ViewerContext {
  subject: string;
  displayName: string;
  timeZone: string;
  locale: string;
  tenantName: string;
  tenantDefaultTimeZone: string;
  defaultNode: string;
  readableNodes: string[];
  isTenantAdmin: boolean;
  administeredNodes: string[];
}

export interface PaceEvaluation {
  status: "on_track" | "behind_pace" | "over_pace" | "not_applicable";
  expected: number | null;
  elapsedShare: number | null;
  deltaRatio: number | null;
  threshold: number;
  reason?: string;
}

export interface CertificationEvaluation {
  state: "certified" | "uncertified" | "invalidated";
  label: string;
  certifiedVersion: number | null;
  reason: string | null;
  certifierLeft: boolean;
  certifiedBy: string | null;
  certifiedAt: string | null;
}

export interface MeasurementAggregation {
  currentValue: number | null;
  sampleCount: number;
  excludedModelCount: number;
  selfReportedCount: number;
  lastGoodValue: number | null;
  lastGoodAt: string | null;
  latestFailedAt: string | null;
  latestFailedError: string | null;
}

export interface EvaluatedKgi {
  id: string;
  node: string;
  version: number;
  scope: "tenant" | "node";
  name: string;
  unit: string;
  direction: Direction;
  target: number | null;
  period: IndicatorPeriod;
  deadline: string | null;
  aggregation: IndicatorAggregation;
  timeZone: string;
  measurementMethod: MeasurementMethod;
  authorized: boolean;
  authorityLabel: "authorized" | "proposed";
  lifecycle: "active" | "taken_over" | "awaiting_takeover" | "ended";
  effectiveOwnerId: string;
  previousOwnerId: string | null;
  successorId: string | null;
  measurementStopped: boolean;
  currentValue: number | null;
  previousValue: number | null;
  delta: number | null;
  pace: PaceEvaluation;
  certification: CertificationEvaluation;
  excludedModelCount: number;
  lastGoodValue: number | null;
  lastGoodAt: string | null;
  latestFailedAt: string | null;
  latestFailedError: string | null;
  updatedAt: string;
}

export interface EvaluatedKpi {
  id: string;
  node: string;
  version: number;
  name: string;
  unit: string;
  direction: Direction;
  target: number | null;
  period: IndicatorPeriod;
  aggregation: IndicatorAggregation;
  timeZone: string;
  measurementMethod: MeasurementMethod;
  kgiId: string;
  kgiName: string | null;
  kgiEnded: boolean;
  dutyId: string;
  dutyName: string | null;
  currentValue: number | null;
  previousValue: number | null;
  delta: number | null;
  selfReported: boolean;
  selfReportedCount: number;
  certification: CertificationEvaluation;
  lastGoodValue: number | null;
  lastGoodAt: string | null;
  latestFailedAt: string | null;
  latestFailedError: string | null;
  updatedAt: string;
}

export interface LimitWarning {
  scope: "tenant_kgi" | "node_kgi" | "duty_kpi";
  targetId: string;
  currentCount: number;
  limit: number;
  excess: number;
  message: string;
}

export interface StoppedWorkItem {
  id: string;
  kind: "stuck_task" | "stopped_duty" | "failed_measurement" | "hard_limit";
  title: string;
  node: string;
  reason: string;
  cardId?: string | null;
  indicatorId?: string | null;
  lastGoodValue?: number | null;
  lastGoodAt?: string | null;
}

export interface DutyFinishedRow {
  dutyId: string;
  dutyName: string;
  node: string;
  finishedCount: number;
  previousFinishedCount: number | null;
  delta: number | null;
  tasksPath: string;
}

export interface GoalJudgmentRow {
  taskId: string;
  title: string;
  node: string;
  cardId: string | null;
  judgment: "met" | "not_yet_met" | "impossible";
}

export interface DutySpendRow {
  dutyId: string;
  dutyName: string;
  node: string;
  spend: number;
  previousSpend: number | null;
  delta: number | null;
}

export interface BudgetStatusRow {
  scope: "tenant" | "node" | "duty" | "self";
  label: string;
  spent: number;
  limit: number | null;
  softLimit: number | null;
  hardLimit: number | null;
  status: "ok" | "soft_limit" | "hard_limit";
}

export interface DutyWithoutKgiRow {
  dutyId: string;
  dutyName: string;
  node: string;
  reason: "no_kpi" | "kgi_ended" | "kgi_proposed_or_missing";
}

export interface ReportSectionMeta {
  id: ReportSectionId;
  title: string;
  foldable: boolean;
  defaultOpen: boolean;
}

export const REPORT_SECTIONS_META: readonly ReportSectionMeta[] = [
  {
    id: "pending_decisions",
    title: "Pending decisions",
    foldable: false,
    defaultOpen: true,
  },
  { id: "kgis", title: "KGIs", foldable: false, defaultOpen: true },
  {
    id: "certified_kpis",
    title: "Certified KPIs",
    foldable: true,
    defaultOpen: true,
  },
  {
    id: "stopped_work",
    title: "Stopped or failed work",
    foldable: true,
    defaultOpen: true,
  },
  {
    id: "duty_finished_tasks",
    title: "Duty finished Tasks",
    foldable: true,
    defaultOpen: true,
  },
  {
    id: "goal_judgments",
    title: "Goal judgments",
    foldable: true,
    defaultOpen: true,
  },
  {
    id: "spend",
    title: "Spend against Budget",
    foldable: true,
    defaultOpen: true,
  },
  {
    id: "uncertified_kpis",
    title: "Uncertified KPIs",
    foldable: true,
    defaultOpen: false,
  },
  {
    id: "duties_without_kgi",
    title: "Duties serving no KGI",
    foldable: true,
    defaultOpen: true,
  },
] as const;

export interface CompactKgiSnapshot {
  id: string;
  node: string;
  name: string;
  current: number | null;
  target: number | null;
  pace_status: PaceEvaluation["status"];
  lifecycle: EvaluatedKgi["lifecycle"];
  last_failed_at: string | null;
}

export interface CompactKpiSnapshot {
  id: string;
  node: string;
  kgi_id: string;
  duty_id: string;
  name: string;
  current: number | null;
  certification_state: CertificationEvaluation["state"];
  kgi_ended: boolean;
  last_failed_at: string | null;
}

export interface CompactReportSnapshot {
  pending_decisions: Array<{ id: string; kind: string; node: string }>;
  kgis: CompactKgiSnapshot[];
  kpis: CompactKpiSnapshot[];
  stopped_work: Array<{
    id: string;
    kind: string;
    node: string;
    reason: string;
  }>;
  duty_finished_tasks: Array<{
    duty_id: string;
    node: string;
    finished_count: number;
  }>;
  goal_judgments: Array<{ task_id: string; node: string; judgment: string }>;
  spend_total: number;
  budget_statuses: Array<{ label: string; status: string; spent: number }>;
}

export interface FullReport {
  generatedAt: string;
  viewer: ViewerContext;
  settings: ReportsPlacementSettings;
  sectionOrder: readonly ReportSectionId[];
  pendingDecisions: DecisionItem[];
  kgis: EvaluatedKgi[];
  proposedKgis: EvaluatedKgi[];
  certifiedKpis: EvaluatedKpi[];
  uncertifiedKpis: EvaluatedKpi[];
  stoppedWork: StoppedWorkItem[];
  dutyFinishedTasks: DutyFinishedRow[];
  goalJudgments: GoalJudgmentRow[];
  spend: {
    periodTotal: number;
    currency: string;
    budgets: BudgetStatusRow[];
    topDuties: DutySpendRow[];
  };
  dutiesWithoutKgi: DutyWithoutKgiRow[];
  limitWarnings: LimitWarning[];
  compactSnapshot: CompactReportSnapshot;
  usesModel: false;
}

export interface ReportInputs {
  viewer: ViewerContext;
  settings?: Partial<ReportsPlacementSettings>;
  now: Date;
  people: PersonInfo[];
  kgis: RecordEntry<KgiData>[];
  kgiVersions?: Record<string, Array<{ version: number; data: KgiData }>>;
  kpis: RecordEntry<KpiData>[];
  kpiVersions?: Record<string, Array<{ version: number; data: KpiData }>>;
  measurements: RecordEntry<MeasurementData>[];
  certifications: RecordEntry<CertificationData>[];
  decisions: DecisionItem[];
  tasks: TaskItem[];
  duties: DutyItem[];
  spend: SpendSummary;
  previousSnapshot?: CompactReportSnapshot | null;
}

const PACE_EPSILON = 1e-9;

export function normalizeSettings(
  raw?: Partial<ReportsPlacementSettings> | null,
): ReportsPlacementSettings {
  const clampInt = (
    value: unknown,
    fallback: number,
    min: number,
    max: number,
  ): number => {
    if (typeof value !== "number" || !Number.isFinite(value)) return fallback;
    const rounded = Math.trunc(value);
    return Math.min(max, Math.max(min, rounded));
  };
  const clampNum = (
    value: unknown,
    fallback: number,
    min: number,
    max: number,
  ): number => {
    if (typeof value !== "number" || !Number.isFinite(value)) return fallback;
    return Math.min(max, Math.max(min, value));
  };

  const rawLimits = raw?.limits;
  const rawFollow = raw?.default_follow_rules;

  return {
    limits: {
      tenant_kgi: clampInt(
        rawLimits?.tenant_kgi,
        DEFAULT_PLACEMENT_SETTINGS.limits.tenant_kgi,
        1,
        10,
      ),
      node_kgi: clampInt(
        rawLimits?.node_kgi,
        DEFAULT_PLACEMENT_SETTINGS.limits.node_kgi,
        1,
        10,
      ),
      duty_kpi: clampInt(
        rawLimits?.duty_kpi,
        DEFAULT_PLACEMENT_SETTINGS.limits.duty_kpi,
        1,
        10,
      ),
    },
    measurement_retention_months: clampInt(
      raw?.measurement_retention_months,
      DEFAULT_PLACEMENT_SETTINGS.measurement_retention_months,
      1,
      60,
    ),
    default_follow_rules: {
      tenant_kgis:
        typeof rawFollow?.tenant_kgis === "boolean"
          ? rawFollow.tenant_kgis
          : DEFAULT_PLACEMENT_SETTINGS.default_follow_rules.tenant_kgis,
      administered_node_kgis:
        typeof rawFollow?.administered_node_kgis === "boolean"
          ? rawFollow.administered_node_kgis
          : DEFAULT_PLACEMENT_SETTINGS.default_follow_rules
              .administered_node_kgis,
      requested_duties:
        typeof rawFollow?.requested_duties === "boolean"
          ? rawFollow.requested_duties
          : DEFAULT_PLACEMENT_SETTINGS.default_follow_rules.requested_duties,
      default_batch_minutes: clampInt(
        rawFollow?.default_batch_minutes,
        DEFAULT_PLACEMENT_SETTINGS.default_follow_rules.default_batch_minutes,
        1,
        10_080,
      ),
      default_pace_threshold_ratio: clampNum(
        rawFollow?.default_pace_threshold_ratio,
        DEFAULT_PLACEMENT_SETTINGS.default_follow_rules
          .default_pace_threshold_ratio,
        0.01,
        1,
      ),
    },
  };
}

export function retentionMonthsToDays(months: number): number {
  const clamped = Math.min(60, Math.max(1, Math.trunc(months)));
  return Math.round((clamped * 365) / 12);
}

function isNodeAdmin(person: PersonInfo | undefined, node: string): boolean {
  if (!person || person.kind !== "member") return false;
  const role = (person.nodeRoles[node] ?? "").toLowerCase();
  return role === "admin" || role === "administrator" || role === "node_admin";
}

function isTenantAdmin(person: PersonInfo | undefined): boolean {
  return Boolean(person && person.kind === "member" && person.isTenantAdmin);
}

export function classifyMeasurementWriter(
  record: RecordEntry<MeasurementData>,
  peopleById: ReadonlyMap<string, PersonInfo>,
): WriterKind {
  const prov = record.provenance;
  // Explicitly model/agent-tagged provenance can never masquerade as a script tool.
  if (prov?.writerKind === "model" || prov?.writerKind === "agent") {
    return "model";
  }
  if (prov?.writerKind === "unknown") {
    return "unknown";
  }
  const scriptVersion = prov?.scriptToolVersion?.trim() || "";
  if (scriptVersion.length > 0 || prov?.writerKind === "script_tool") {
    return "script_tool";
  }
  // A Run output without a Script tool version is model-written (#1868 d10).
  if (prov?.runId && prov.runId.trim().length > 0) {
    return "model";
  }
  const writerId = (prov?.writerId || record.createdBy || "").trim();
  const writer = peopleById.get(writerId);
  if (writer?.kind === "agent") {
    return "model";
  }
  if (prov?.writerKind === "person" || writer?.kind === "member") {
    return "person";
  }
  return "unknown";
}

export function isAuthorizedKgiSetter(
  record: RecordEntry<KgiData>,
  defaultNode: string,
  peopleById: ReadonlyMap<string, PersonInfo>,
): boolean {
  const prov = record.provenance;
  if (
    prov?.writerKind === "model" ||
    prov?.writerKind === "agent" ||
    prov?.writerKind === "script_tool" ||
    prov?.writerKind === "unknown" ||
    (prov?.runId && prov.runId.trim().length > 0)
  ) {
    return false;
  }
  const writerId = (prov?.writerId || record.createdBy || "").trim();
  const writer = peopleById.get(writerId);
  if (record.data.scope === "tenant") {
    return record.node === defaultNode && isTenantAdmin(writer);
  }
  return isNodeAdmin(writer, record.node) || isTenantAdmin(writer);
}

export function canViewerDecideKgiTakeover(
  kgi: { node: string; scope: "tenant" | "node" },
  viewer: ViewerContext,
): boolean {
  if (viewer.isTenantAdmin) return true;
  if (kgi.scope === "node" && viewer.administeredNodes.includes(kgi.node)) {
    return true;
  }
  return false;
}

function normalizeTimeZone(raw?: string | null): string {
  const tz = raw?.trim() || "UTC";
  try {
    new Intl.DateTimeFormat("en-US", { timeZone: tz }).format(new Date(0));
    return tz;
  } catch {
    return "UTC";
  }
}

function getZonedDateParts(
  date: Date,
  timeZone: string,
): {
  year: number;
  month: number; // 1..12
  day: number; // 1..31
  dayOfWeek: number; // 0=Sun..6=Sat
} {
  const parts = new Intl.DateTimeFormat("en-US", {
    timeZone,
    year: "numeric",
    month: "2-digit",
    day: "2-digit",
    weekday: "short",
  }).formatToParts(date);
  const map: Record<string, string> = {};
  for (const part of parts) {
    if (part.type !== "literal") map[part.type] = part.value;
  }
  const weekdayMap: Record<string, number> = {
    Sun: 0,
    Mon: 1,
    Tue: 2,
    Wed: 3,
    Thu: 4,
    Fri: 5,
    Sat: 6,
  };
  return {
    year: Number(map.year),
    month: Number(map.month),
    day: Number(map.day),
    dayOfWeek: weekdayMap[map.weekday] ?? 0,
  };
}

function isLeapYear(year: number): boolean {
  return (year % 4 === 0 && year % 100 !== 0) || year % 400 === 0;
}

function daysInMonth(year: number, month: number): number {
  switch (month) {
    case 2:
      return isLeapYear(year) ? 29 : 28;
    case 4:
    case 6:
    case 9:
    case 11:
      return 30;
    default:
      return 31;
  }
}

function shiftCalendarDate(
  year: number,
  month: number,
  day: number,
  deltaDays: number,
): { year: number; month: number; day: number } {
  let y = year;
  let m = month;
  let d = day + deltaDays;
  while (d > daysInMonth(y, m)) {
    d -= daysInMonth(y, m);
    m += 1;
    if (m > 12) {
      m = 1;
      y += 1;
    }
  }
  while (d < 1) {
    m -= 1;
    if (m < 1) {
      m = 12;
      y -= 1;
    }
    d += daysInMonth(y, m);
  }
  return { year: y, month: m, day: d };
}

function shiftCalendarMonth(
  year: number,
  month: number,
  deltaMonths: number,
): { year: number; month: number } {
  const zeroBased = year * 12 + (month - 1) + deltaMonths;
  const nextYear = Math.floor(zeroBased / 12);
  const nextMonth = zeroBased - nextYear * 12 + 1;
  return { year: nextYear, month: nextMonth };
}

function parseGmtOffsetMinutes(timeZone: string, instant: Date): number {
  const parts = new Intl.DateTimeFormat("en-US", {
    timeZone,
    timeZoneName: "longOffset",
  }).formatToParts(instant);
  const tzPart = parts.find((p) => p.type === "timeZoneName")?.value ?? "GMT";
  if (tzPart === "GMT" || tzPart === "UTC") return 0;
  const match = /^GMT([+-])(\d{1,2}):(\d{2})$/.exec(tzPart);
  if (!match) return 0;
  const sign = match[1] === "-" ? -1 : 1;
  return sign * (Number(match[2]) * 60 + Number(match[3]));
}

function zonedMidnightToUtc(
  year: number,
  month: number,
  day: number,
  timeZone: string,
): Date {
  const pad2 = (n: number) => String(n).padStart(2, "0");
  const isoAsUtc = `${String(year).padStart(4, "0")}-${pad2(month)}-${pad2(day)}T00:00:00.000Z`;
  const naiveMs = Date.parse(isoAsUtc);
  // Two-pass offset lookup converges across DST transitions.
  const offset1 = parseGmtOffsetMinutes(timeZone, new Date(naiveMs));
  let candidateMs = naiveMs - offset1 * 60_000;
  const offset2 = parseGmtOffsetMinutes(timeZone, new Date(candidateMs));
  if (offset2 !== offset1) {
    candidateMs = naiveMs - offset2 * 60_000;
  }
  return new Date(candidateMs);
}

function compareIsoTimestamps(a: string, b: string): number {
  const ta = Date.parse(a);
  const tb = Date.parse(b);
  const aValid = !Number.isNaN(ta);
  const bValid = !Number.isNaN(tb);
  if (aValid && bValid) {
    if (ta !== tb) return ta - tb;
    return a.localeCompare(b);
  }
  if (aValid) return 1;
  if (bValid) return -1;
  return a.localeCompare(b);
}

export function resolvePeriodBounds(
  period: IndicatorPeriod,
  now: Date,
  deadline?: string | null,
  createdAt?: string | null,
  timeZone = "UTC",
): { start: Date | null; end: Date | null } {
  const tz = normalizeTimeZone(timeZone);
  const parts = getZonedDateParts(now, tz);

  switch (period) {
    case "week": {
      const diffFromMonday = (parts.dayOfWeek + 6) % 7;
      const startDate = shiftCalendarDate(
        parts.year,
        parts.month,
        parts.day,
        -diffFromMonday,
      );
      const endDate = shiftCalendarDate(
        startDate.year,
        startDate.month,
        startDate.day,
        7,
      );
      return {
        start: zonedMidnightToUtc(
          startDate.year,
          startDate.month,
          startDate.day,
          tz,
        ),
        end: zonedMidnightToUtc(endDate.year, endDate.month, endDate.day, tz),
      };
    }
    case "month": {
      const endYm = shiftCalendarMonth(parts.year, parts.month, 1);
      return {
        start: zonedMidnightToUtc(parts.year, parts.month, 1, tz),
        end: zonedMidnightToUtc(endYm.year, endYm.month, 1, tz),
      };
    }
    case "quarter": {
      const quarterStartMonth = Math.floor((parts.month - 1) / 3) * 3 + 1;
      const endYm = shiftCalendarMonth(parts.year, quarterStartMonth, 3);
      return {
        start: zonedMidnightToUtc(parts.year, quarterStartMonth, 1, tz),
        end: zonedMidnightToUtc(endYm.year, endYm.month, 1, tz),
      };
    }
    case "cumulative": {
      if (!deadline) {
        return { start: null, end: null };
      }
      const parsedEnd = new Date(deadline);
      if (Number.isNaN(parsedEnd.getTime())) {
        return { start: null, end: null };
      }
      const parsedStart = createdAt ? new Date(createdAt) : null;
      const start =
        parsedStart && !Number.isNaN(parsedStart.getTime())
          ? parsedStart
          : zonedMidnightToUtc(parts.year, parts.month, 1, tz);
      return { start, end: parsedEnd };
    }
  }
}

export function evaluatePace(params: {
  target: number | null;
  current: number | null;
  direction: Direction;
  period: IndicatorPeriod;
  aggregation: IndicatorAggregation;
  deadline?: string | null;
  createdAt?: string | null;
  timeZone?: string;
  now: Date;
  threshold?: number;
  lifecycle?: EvaluatedKgi["lifecycle"];
}): PaceEvaluation {
  const threshold =
    typeof params.threshold === "number" &&
    Number.isFinite(params.threshold) &&
    params.threshold > 0
      ? params.threshold
      : 0.2;

  if (
    params.lifecycle === "ended" ||
    params.lifecycle === "awaiting_takeover"
  ) {
    return {
      status: "not_applicable",
      expected: null,
      elapsedShare: null,
      deltaRatio: null,
      threshold,
      reason: params.lifecycle === "ended" ? "KGI ended" : "awaiting takeover",
    };
  }
  if (params.target === null || params.current === null) {
    return {
      status: "not_applicable",
      expected: null,
      elapsedShare: null,
      deltaRatio: null,
      threshold,
      reason: "missing value or target",
    };
  }
  if (params.period === "cumulative" && !params.deadline) {
    return {
      status: "not_applicable",
      expected: null,
      elapsedShare: null,
      deltaRatio: null,
      threshold,
      reason: "cumulative without deadline",
    };
  }

  // Latest-value KGIs compare directly against target (no elapsed-share scaling).
  if (params.aggregation === "latest") {
    if (params.target === 0) {
      const worse =
        params.direction === "higher_is_better"
          ? params.current < 0
          : params.current > 0;
      return {
        status: worse
          ? params.direction === "higher_is_better"
            ? "behind_pace"
            : "over_pace"
          : "on_track",
        expected: 0,
        elapsedShare: null,
        deltaRatio: worse ? 1 : 0,
        threshold,
      };
    }
    const denom = Math.abs(params.target);
    if (params.direction === "higher_is_better") {
      const behindRatio = (params.target - params.current) / denom;
      return {
        status:
          behindRatio + PACE_EPSILON >= threshold ? "behind_pace" : "on_track",
        expected: params.target,
        elapsedShare: null,
        deltaRatio: roundMetric(behindRatio),
        threshold,
      };
    } else {
      const overRatio = (params.current - params.target) / denom;
      return {
        status:
          overRatio + PACE_EPSILON >= threshold ? "over_pace" : "on_track",
        expected: params.target,
        elapsedShare: null,
        deltaRatio: roundMetric(overRatio),
        threshold,
      };
    }
  }

  const bounds = resolvePeriodBounds(
    params.period,
    params.now,
    params.deadline,
    params.createdAt,
    params.timeZone ?? "UTC",
  );
  if (
    !bounds.start ||
    !bounds.end ||
    bounds.end.getTime() <= bounds.start.getTime()
  ) {
    return {
      status: "not_applicable",
      expected: null,
      elapsedShare: null,
      deltaRatio: null,
      threshold,
      reason: "invalid period window",
    };
  }

  const rawShare =
    (params.now.getTime() - bounds.start.getTime()) /
    (bounds.end.getTime() - bounds.start.getTime());
  const elapsedShare = Math.min(1, Math.max(0, rawShare));
  const expected = params.target * elapsedShare;

  if (expected === 0) {
    const worse =
      params.direction === "lower_is_better" ? params.current > 0 : false;
    return {
      status: worse ? "over_pace" : "on_track",
      expected: 0,
      elapsedShare: roundMetric(elapsedShare),
      deltaRatio: worse ? 1 : 0,
      threshold,
    };
  }

  const denom = Math.abs(expected);
  if (params.direction === "higher_is_better") {
    const behindRatio = (expected - params.current) / denom;
    return {
      status:
        behindRatio + PACE_EPSILON >= threshold ? "behind_pace" : "on_track",
      expected: roundMetric(expected),
      elapsedShare: roundMetric(elapsedShare),
      deltaRatio: roundMetric(behindRatio),
      threshold,
    };
  } else {
    const overRatio = (params.current - expected) / denom;
    return {
      status: overRatio + PACE_EPSILON >= threshold ? "over_pace" : "on_track",
      expected: roundMetric(expected),
      elapsedShare: roundMetric(elapsedShare),
      deltaRatio: roundMetric(overRatio),
      threshold,
    };
  }
}

export function roundMetric(value: number): number {
  return Math.round(value * 10_000) / 10_000;
}

export function aggregateMeasurements(params: {
  indicatorId: string;
  indicatorKind: "kgi" | "kpi";
  aggregation: IndicatorAggregation;
  period: IndicatorPeriod;
  deadline?: string | null;
  createdAt?: string | null;
  timeZone?: string;
  now: Date;
  measurements: RecordEntry<MeasurementData>[];
  peopleById: ReadonlyMap<string, PersonInfo>;
}): MeasurementAggregation {
  const bounds = resolvePeriodBounds(
    params.period,
    params.now,
    params.deadline,
    params.createdAt,
    params.timeZone ?? "UTC",
  );
  const matching = params.measurements
    .filter((m) => m.data.indicatorId === params.indicatorId)
    .sort((a, b) => compareIsoTimestamps(a.data.measuredAt, b.data.measuredAt));

  let excludedModelCount = 0;
  let selfReportedCount = 0;
  let latestFailedAt: string | null = null;
  let latestFailedError: string | null = null;
  const goodValues: Array<{ value: number; measuredAt: string }> = [];
  let lastGoodValue: number | null = null;
  let lastGoodAt: string | null = null;

  for (const entry of matching) {
    const writerKind = classifyMeasurementWriter(entry, params.peopleById);
    const inPeriod =
      !bounds.start ||
      !bounds.end ||
      (() => {
        const ts = Date.parse(entry.data.measuredAt);
        if (Number.isNaN(ts)) return false;
        const startMs = bounds.start!.getTime();
        const endMs = bounds.end!.getTime();
        return params.period === "cumulative"
          ? ts >= startMs && ts <= endMs
          : ts >= startMs && ts < endMs;
      })();

    if (entry.data.status === "failed") {
      if (
        params.indicatorKind === "kgi" &&
        writerKind !== "person" &&
        writerKind !== "script_tool"
      ) {
        continue;
      }
      const entryTs = Date.parse(entry.data.measuredAt);
      const latestTs = latestFailedAt ? Date.parse(latestFailedAt) : NaN;
      const isNewer =
        !latestFailedAt ||
        (!Number.isNaN(entryTs) &&
          (Number.isNaN(latestTs) || entryTs >= latestTs)) ||
        (Number.isNaN(entryTs) &&
          Number.isNaN(latestTs) &&
          entry.data.measuredAt >= latestFailedAt);
      if (isNewer) {
        latestFailedAt = entry.data.measuredAt;
        latestFailedError = entry.data.error ?? "measurement failed";
      }
      continue;
    }

    if (writerKind === "model") {
      if (params.indicatorKind === "kgi") {
        excludedModelCount += 1;
        continue;
      }
      selfReportedCount += 1;
    } else if (writerKind === "unknown") {
      if (params.indicatorKind === "kgi") {
        excludedModelCount += 1;
        continue;
      }
      selfReportedCount += 1;
    }

    if (
      typeof entry.data.value === "number" &&
      Number.isFinite(entry.data.value)
    ) {
      lastGoodValue = entry.data.value;
      lastGoodAt = entry.data.measuredAt;
      if (inPeriod) {
        goodValues.push({
          value: entry.data.value,
          measuredAt: entry.data.measuredAt,
        });
      }
    }
  }

  let currentValue: number | null = null;
  if (goodValues.length > 0) {
    switch (params.aggregation) {
      case "sum":
        currentValue = roundMetric(
          goodValues.reduce((acc, item) => acc + item.value, 0),
        );
        break;
      case "count":
        currentValue = goodValues.length;
        break;
      case "latest":
        currentValue = roundMetric(goodValues[goodValues.length - 1].value);
        break;
      case "average":
        currentValue = roundMetric(
          goodValues.reduce((acc, item) => acc + item.value, 0) /
            goodValues.length,
        );
        break;
    }
  }

  return {
    currentValue,
    sampleCount: goodValues.length,
    excludedModelCount,
    selfReportedCount,
    lastGoodValue,
    lastGoodAt,
    latestFailedAt,
    latestFailedError,
  };
}

function buildSnapshotFromKpi(data: KpiData): CertificationSnapshot {
  return {
    unit: data.unit,
    direction: data.direction,
    period: data.period,
    aggregation: data.aggregation,
    kgiId: data.kgiId,
    measurementMethod: data.measurementMethod,
    scriptToolVersion: data.scriptToolVersion ?? null,
    marketplaceVersion: data.marketplaceVersion ?? null,
  };
}

function buildSnapshotFromKgi(data: KgiData): KgiCertificationSnapshot {
  return {
    unit: data.unit,
    direction: data.direction,
    period: data.period,
    aggregation: data.aggregation,
    measurementMethod: data.measurementMethod,
    scriptToolVersion: data.scriptToolVersion ?? null,
    marketplaceVersion: data.marketplaceVersion ?? null,
  };
}

function isValidCertifier(
  cert: RecordEntry<CertificationData>,
  targetNode: string,
  requireTenantAdmin: boolean,
  peopleById: ReadonlyMap<string, PersonInfo>,
): boolean {
  const prov = cert.provenance;
  if (
    prov?.writerKind === "model" ||
    prov?.writerKind === "agent" ||
    prov?.writerKind === "script_tool" ||
    prov?.writerKind === "unknown" ||
    (prov?.runId && prov.runId.trim().length > 0)
  ) {
    return false;
  }
  const writerId = (prov?.writerId || cert.createdBy || "").trim();
  const person = peopleById.get(writerId);
  // Fail closed when writer is absent from peopleById; never trust certifierRole (#1868 d9).
  if (!person) {
    return false;
  }
  // Certifier leaving keeps the Certification valid when they held admin authority (#1868 d9, d20).
  if (requireTenantAdmin) {
    return isTenantAdmin(person);
  }
  return isTenantAdmin(person) || isNodeAdmin(person, targetNode);
}

export function evaluateKgiCertification(params: {
  kgi: RecordEntry<KgiData>;
  kgiVersions?: Array<{ version: number; data: KgiData }>;
  certifications: RecordEntry<CertificationData>[];
  peopleById: ReadonlyMap<string, PersonInfo>;
}): CertificationEvaluation {
  const requireTenantAdmin = params.kgi.data.scope === "tenant";
  const candidates = params.certifications
    .filter(
      (c) => c.data.targetKind === "kgi" && c.data.kgiId === params.kgi.id,
    )
    .filter((c) =>
      isValidCertifier(
        c,
        params.kgi.node,
        requireTenantAdmin,
        params.peopleById,
      ),
    )
    .sort((a, b) => {
      if (a.data.certifiedVersion !== b.data.certifiedVersion) {
        return b.data.certifiedVersion - a.data.certifiedVersion;
      }
      return compareIsoTimestamps(b.data.certifiedAt, a.data.certifiedAt);
    });

  if (candidates.length === 0) {
    // Choosing a Marketplace measurement certifies the KGI's measurement (#1868 d13).
    if (params.kgi.data.measurementMethod === "marketplace_measurement") {
      const ownerId = params.kgi.data.ownerId || params.kgi.createdBy;
      const owner = params.peopleById.get(ownerId);
      return {
        state: "certified",
        label: "certified (marketplace measurement)",
        certifiedVersion: params.kgi.version,
        reason: null,
        certifierLeft: Boolean(owner?.left),
        certifiedBy: ownerId,
        certifiedAt: params.kgi.createdAt,
      };
    }
    return {
      state: "uncertified",
      label: "uncertified",
      certifiedVersion: null,
      reason: null,
      certifierLeft: false,
      certifiedBy: null,
      certifiedAt: null,
    };
  }

  const cert = candidates[0];
  const certifierId = (
    cert.provenance?.writerId ||
    cert.createdBy ||
    ""
  ).trim();
  const certifier = params.peopleById.get(certifierId);
  const certifierLeft = Boolean(certifier?.left);

  const versionMatch = params.kgiVersions?.find(
    (v) => v.version === cert.data.certifiedVersion,
  );
  const baseline: KgiCertificationSnapshot = versionMatch
    ? buildSnapshotFromKgi(versionMatch.data)
    : cert.data.snapshot;
  const current = params.kgi.data;

  const meaningChanges: string[] = [];
  if (baseline.unit !== current.unit) meaningChanges.push("unit");
  if (baseline.direction !== current.direction) {
    meaningChanges.push("direction");
  }
  if (baseline.period !== current.period) meaningChanges.push("period");
  if (baseline.aggregation !== current.aggregation) {
    meaningChanges.push("aggregation");
  }

  const measurementChanges: string[] = [];
  if (baseline.measurementMethod !== current.measurementMethod) {
    measurementChanges.push("measurement method");
  }
  if (
    (baseline.scriptToolVersion ?? null) !== (current.scriptToolVersion ?? null)
  ) {
    measurementChanges.push("script version");
  }
  if (
    (baseline.marketplaceVersion ?? null) !==
      (current.marketplaceVersion ?? null) &&
    !current.marketplaceCarryOver
  ) {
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
      label: `certification lapsed (was v${cert.data.certifiedVersion})`,
      certifiedVersion: cert.data.certifiedVersion,
      reason: parts.join("; "),
      certifierLeft,
      certifiedBy: certifierId,
      certifiedAt: cert.data.certifiedAt,
    };
  }

  return {
    state: "certified",
    label: `certified (v${cert.data.certifiedVersion})`,
    certifiedVersion: cert.data.certifiedVersion,
    reason: null,
    certifierLeft,
    certifiedBy: certifierId,
    certifiedAt: cert.data.certifiedAt,
  };
}

export function evaluateCertification(params: {
  kpi: RecordEntry<KpiData>;
  kpiVersions?: Array<{ version: number; data: KpiData }>;
  certifications: RecordEntry<CertificationData>[];
  peopleById: ReadonlyMap<string, PersonInfo>;
}): CertificationEvaluation {
  const candidates = params.certifications
    .filter(
      (c) =>
        (c.data.targetKind ?? "kpi") === "kpi" &&
        c.data.kpiId === params.kpi.id,
    )
    .filter((c) =>
      isValidCertifier(c, params.kpi.node, false, params.peopleById),
    )
    .sort((a, b) => {
      if (a.data.certifiedVersion !== b.data.certifiedVersion) {
        return b.data.certifiedVersion - a.data.certifiedVersion;
      }
      return compareIsoTimestamps(b.data.certifiedAt, a.data.certifiedAt);
    });

  if (candidates.length === 0) {
    return {
      state: "uncertified",
      label: "uncertified (agent-proposed)",
      certifiedVersion: null,
      reason: null,
      certifierLeft: false,
      certifiedBy: null,
      certifiedAt: null,
    };
  }

  const cert = candidates[0];
  const certifierId = (
    cert.provenance?.writerId ||
    cert.createdBy ||
    ""
  ).trim();
  const certifier = params.peopleById.get(certifierId);
  const certifierLeft = Boolean(certifier?.left);

  const versionMatch = params.kpiVersions?.find(
    (v) => v.version === cert.data.certifiedVersion,
  );
  const baseline: CertificationSnapshot = versionMatch
    ? buildSnapshotFromKpi(versionMatch.data)
    : (cert.data.snapshot as CertificationSnapshot);
  const current = params.kpi.data;

  const meaningChanges: string[] = [];
  if (baseline.unit !== current.unit) meaningChanges.push("unit");
  if (baseline.direction !== current.direction)
    meaningChanges.push("direction");
  if (baseline.period !== current.period) meaningChanges.push("period");
  if (baseline.aggregation !== current.aggregation) {
    meaningChanges.push("aggregation");
  }
  if (baseline.kgiId !== current.kgiId) meaningChanges.push("served KGI");

  const measurementChanges: string[] = [];
  if (baseline.measurementMethod !== current.measurementMethod) {
    measurementChanges.push("measurement method");
  }
  if (
    (baseline.scriptToolVersion ?? null) !== (current.scriptToolVersion ?? null)
  ) {
    measurementChanges.push("script version");
  }
  if (
    (baseline.marketplaceVersion ?? null) !==
      (current.marketplaceVersion ?? null) &&
    !current.marketplaceCarryOver
  ) {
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
      label: `certification lapsed (was v${cert.data.certifiedVersion})`,
      certifiedVersion: cert.data.certifiedVersion,
      reason: parts.join("; "),
      certifierLeft,
      certifiedBy: certifierId,
      certifiedAt: cert.data.certifiedAt,
    };
  }

  return {
    state: "certified",
    label: `certified (v${cert.data.certifiedVersion})`,
    certifiedVersion: cert.data.certifiedVersion,
    reason: null,
    certifierLeft,
    certifiedBy: certifierId,
    certifiedAt: cert.data.certifiedAt,
  };
}

export function checkLimitForCreate(params: {
  kind: "tenant_kgi" | "node_kgi" | "duty_kpi";
  targetId: string;
  limits: IndicatorLimits;
  existingKgis: RecordEntry<KgiData>[];
  existingKpis: RecordEntry<KpiData>[];
  defaultNode: string;
  peopleById: ReadonlyMap<string, PersonInfo>;
}): {
  allowed: boolean;
  currentCount: number;
  limit: number;
  message?: string;
} {
  let currentCount = 0;
  let limit = 3;
  let label = "";

  if (params.kind === "tenant_kgi") {
    limit = params.limits.tenant_kgi;
    label = "Tenant KGIs";
    currentCount = params.existingKgis.filter(
      (k) =>
        k.data.scope === "tenant" &&
        k.data.status !== "ended" &&
        isAuthorizedKgiSetter(k, params.defaultNode, params.peopleById),
    ).length;
  } else if (params.kind === "node_kgi") {
    limit = params.limits.node_kgi;
    label = `Node KGIs in ${params.targetId}`;
    currentCount = params.existingKgis.filter(
      (k) =>
        k.data.scope === "node" &&
        k.node === params.targetId &&
        k.data.status !== "ended" &&
        isAuthorizedKgiSetter(k, params.defaultNode, params.peopleById),
    ).length;
  } else {
    limit = params.limits.duty_kpi;
    label = `KPIs for Duty ${params.targetId}`;
    currentCount = params.existingKpis.filter(
      (k) => k.data.dutyId === params.targetId && k.data.status !== "ended",
    ).length;
  }

  if (currentCount >= limit) {
    return {
      allowed: false,
      currentCount,
      limit,
      message: `Limit reached for ${label} (${currentCount}/${limit}). End an existing indicator or raise the limit in Reports Placement settings.`,
    };
  }
  return { allowed: true, currentCount, limit };
}

export function collectLimitWarnings(params: {
  limits: IndicatorLimits;
  kgis: EvaluatedKgi[];
  kpis: RecordEntry<KpiData>[];
}): LimitWarning[] {
  const warnings: LimitWarning[] = [];

  const activeTenantKgis = params.kgis.filter(
    (k) => k.scope === "tenant" && k.authorized && k.lifecycle !== "ended",
  ).length;
  if (activeTenantKgis > params.limits.tenant_kgi) {
    warnings.push({
      scope: "tenant_kgi",
      targetId: "tenant",
      currentCount: activeTenantKgis,
      limit: params.limits.tenant_kgi,
      excess: activeTenantKgis - params.limits.tenant_kgi,
      message: `Tenant KGIs exceed limit (${activeTenantKgis}/${params.limits.tenant_kgi}). Existing records are kept; extra records may have been written via record_write or before the limit was lowered.`,
    });
  }

  const nodeCounts = new Map<string, number>();
  for (const kgi of params.kgis) {
    if (kgi.scope === "node" && kgi.authorized && kgi.lifecycle !== "ended") {
      nodeCounts.set(kgi.node, (nodeCounts.get(kgi.node) ?? 0) + 1);
    }
  }
  for (const [nodeId, count] of nodeCounts) {
    if (count > params.limits.node_kgi) {
      warnings.push({
        scope: "node_kgi",
        targetId: nodeId,
        currentCount: count,
        limit: params.limits.node_kgi,
        excess: count - params.limits.node_kgi,
        message: `Node ${nodeId} KGIs exceed limit (${count}/${params.limits.node_kgi}). Existing records are kept.`,
      });
    }
  }

  const dutyCounts = new Map<string, number>();
  for (const kpi of params.kpis) {
    if (kpi.data.status !== "ended") {
      dutyCounts.set(
        kpi.data.dutyId,
        (dutyCounts.get(kpi.data.dutyId) ?? 0) + 1,
      );
    }
  }
  for (const [dutyId, count] of dutyCounts) {
    if (count > params.limits.duty_kpi) {
      warnings.push({
        scope: "duty_kpi",
        targetId: dutyId,
        currentCount: count,
        limit: params.limits.duty_kpi,
        excess: count - params.limits.duty_kpi,
        message: `Duty ${dutyId} KPIs exceed limit (${count}/${params.limits.duty_kpi}). Existing records are kept.`,
      });
    }
  }

  return warnings;
}

export function defaultFollowTargets(
  viewer: ViewerContext,
  kgis: EvaluatedKgi[],
  duties: DutyItem[],
  rules: DefaultFollowRules,
): { kgiIds: string[]; dutyIds: string[] } {
  const kgiIds: string[] = [];
  for (const kgi of kgis) {
    if (!kgi.authorized || kgi.lifecycle === "ended") continue;
    if (rules.tenant_kgis && kgi.scope === "tenant") {
      kgiIds.push(kgi.id);
    } else if (
      rules.administered_node_kgis &&
      kgi.scope === "node" &&
      viewer.administeredNodes.includes(kgi.node)
    ) {
      kgiIds.push(kgi.id);
    }
  }
  const dutyIds = rules.requested_duties
    ? duties.filter((d) => d.requesterId === viewer.subject).map((d) => d.id)
    : [];
  return { kgiIds, dutyIds };
}

export function computePreviousPeriodSnapshot(params: {
  viewer: ViewerContext;
  now: Date;
  people: PersonInfo[];
  kgis: RecordEntry<KgiData>[];
  kpis: RecordEntry<KpiData>[];
  measurements: RecordEntry<MeasurementData>[];
}): CompactReportSnapshot | null {
  const readableSet = new Set(params.viewer.readableNodes);
  readableSet.add(params.viewer.defaultNode);
  const peopleById = new Map(params.people.map((p) => [p.id, p]));
  const measurements = params.measurements.filter((m) =>
    readableSet.has(m.node),
  );

  const prevKgis: CompactKgiSnapshot[] = [];
  for (const record of params.kgis) {
    if (!readableSet.has(record.node)) continue;
    if (record.data.period === "cumulative") continue;
    if (!isAuthorizedKgiSetter(record, params.viewer.defaultNode, peopleById)) {
      continue;
    }
    const tz =
      record.data.timeZone || params.viewer.tenantDefaultTimeZone || "UTC";
    const currentBounds = resolvePeriodBounds(
      record.data.period,
      params.now,
      record.data.deadline,
      record.createdAt,
      tz,
    );
    if (!currentBounds.start) continue;
    const prevNow = new Date(currentBounds.start.getTime() - 1);
    const agg = aggregateMeasurements({
      indicatorId: record.id,
      indicatorKind: "kgi",
      aggregation: record.data.aggregation,
      period: record.data.period,
      deadline: record.data.deadline,
      createdAt: record.createdAt,
      timeZone: tz,
      now: prevNow,
      measurements,
      peopleById,
    });
    if (agg.sampleCount === 0) continue;
    prevKgis.push({
      id: record.id,
      node: record.node,
      name: record.data.name,
      current: agg.currentValue,
      target: record.data.target,
      pace_status: "not_applicable",
      lifecycle: record.data.status === "ended" ? "ended" : "active",
      last_failed_at: agg.latestFailedAt,
    });
  }

  const prevKpis: CompactKpiSnapshot[] = [];
  for (const record of params.kpis) {
    if (!readableSet.has(record.node)) continue;
    if (record.data.period === "cumulative") continue;
    const tz =
      record.data.timeZone || params.viewer.tenantDefaultTimeZone || "UTC";
    const currentBounds = resolvePeriodBounds(
      record.data.period,
      params.now,
      record.data.deadline,
      record.createdAt,
      tz,
    );
    if (!currentBounds.start) continue;
    const prevNow = new Date(currentBounds.start.getTime() - 1);
    const agg = aggregateMeasurements({
      indicatorId: record.id,
      indicatorKind: "kpi",
      aggregation: record.data.aggregation,
      period: record.data.period,
      deadline: record.data.deadline,
      createdAt: record.createdAt,
      timeZone: tz,
      now: prevNow,
      measurements,
      peopleById,
    });
    if (agg.sampleCount === 0) continue;
    prevKpis.push({
      id: record.id,
      node: record.node,
      kgi_id: record.data.kgiId,
      duty_id: record.data.dutyId,
      name: record.data.name,
      current: agg.currentValue,
      certification_state: "uncertified",
      kgi_ended: false,
      last_failed_at: agg.latestFailedAt,
    });
  }

  if (prevKgis.length === 0 && prevKpis.length === 0) {
    return null;
  }

  return {
    pending_decisions: [],
    kgis: prevKgis,
    kpis: prevKpis,
    stopped_work: [],
    duty_finished_tasks: [],
    goal_judgments: [],
    spend_total: 0,
    budget_statuses: [],
  };
}

export function buildReport(input: ReportInputs): FullReport {
  const settings = normalizeSettings(input.settings);
  const readableSet = new Set(input.viewer.readableNodes);
  readableSet.add(input.viewer.defaultNode);

  const peopleById = new Map<string, PersonInfo>();
  for (const person of input.people) {
    peopleById.set(person.id, person);
  }

  const prevKgiValues = new Map<string, number | null>();
  for (const k of input.previousSnapshot?.kgis ?? []) {
    prevKgiValues.set(k.id, k.current);
  }
  const prevKpiValues = new Map<string, number | null>();
  for (const k of input.previousSnapshot?.kpis ?? []) {
    prevKpiValues.set(k.id, k.current);
  }
  const prevDutyCounts = new Map<string, number>();
  for (const d of input.previousSnapshot?.duty_finished_tasks ?? []) {
    prevDutyCounts.set(d.duty_id, d.finished_count);
  }

  const kgiRecords = input.kgis.filter((k) => readableSet.has(k.node));
  const kpiRecords = input.kpis.filter((k) => readableSet.has(k.node));
  const measurementRecords = input.measurements.filter((m) =>
    readableSet.has(m.node),
  );
  const certRecords = input.certifications.filter((c) =>
    readableSet.has(c.node),
  );
  const dutiesInView = input.duties.filter((d) => readableSet.has(d.node));
  const tasksInView = input.tasks.filter((t) => readableSet.has(t.node));
  const dutyById = new Map(dutiesInView.map((d) => [d.id, d]));

  const evaluatedKgis: EvaluatedKgi[] = [];
  const proposedKgis: EvaluatedKgi[] = [];
  const kgiTakeoverDecisions: DecisionItem[] = [];
  const stoppedWork: StoppedWorkItem[] = [];

  for (const record of kgiRecords) {
    const authorized = isAuthorizedKgiSetter(
      record,
      input.viewer.defaultNode,
      peopleById,
    );
    const ownerId = record.data.ownerId || record.createdBy;
    const owner = peopleById.get(ownerId);
    const successorId = record.data.successorId ?? null;
    const successor = successorId ? peopleById.get(successorId) : undefined;

    let lifecycle: EvaluatedKgi["lifecycle"] = "active";
    let effectiveOwnerId = ownerId;
    let previousOwnerId: string | null = null;
    let measurementStopped = false;

    if (record.data.status === "ended") {
      lifecycle = "ended";
      measurementStopped = true;
    } else if (owner?.left) {
      if (successorId && successor && !successor.left) {
        lifecycle = "taken_over";
        effectiveOwnerId = successorId;
        previousOwnerId = ownerId;
      } else {
        lifecycle = "awaiting_takeover";
        measurementStopped = true;
      }
    }

    const kgiTimeZone =
      record.data.timeZone || input.viewer.tenantDefaultTimeZone || "UTC";
    const agg = authorized
      ? aggregateMeasurements({
          indicatorId: record.id,
          indicatorKind: "kgi",
          aggregation: record.data.aggregation,
          period: record.data.period,
          deadline: record.data.deadline,
          createdAt: record.createdAt,
          timeZone: kgiTimeZone,
          now: input.now,
          measurements: measurementRecords,
          peopleById,
        })
      : {
          currentValue: null,
          sampleCount: 0,
          excludedModelCount: 0,
          selfReportedCount: 0,
          lastGoodValue: null,
          lastGoodAt: null,
          latestFailedAt: null,
          latestFailedError: null,
        };

    const previousValue = prevKgiValues.has(record.id)
      ? (prevKgiValues.get(record.id) ?? null)
      : null;
    const delta =
      agg.currentValue !== null && previousValue !== null
        ? roundMetric(agg.currentValue - previousValue)
        : null;

    const pace = authorized
      ? evaluatePace({
          target: record.data.target,
          current: agg.currentValue,
          direction: record.data.direction,
          period: record.data.period,
          aggregation: record.data.aggregation,
          deadline: record.data.deadline,
          createdAt: record.createdAt,
          timeZone: kgiTimeZone,
          now: input.now,
          threshold:
            record.data.paceThreshold ??
            settings.default_follow_rules.default_pace_threshold_ratio,
          lifecycle,
        })
      : {
          status: "not_applicable" as const,
          expected: null,
          elapsedShare: null,
          deltaRatio: null,
          threshold: settings.default_follow_rules.default_pace_threshold_ratio,
          reason: "proposed KGI",
        };

    const certification: CertificationEvaluation = authorized
      ? evaluateKgiCertification({
          kgi: record,
          kgiVersions: input.kgiVersions?.[record.id],
          certifications: certRecords,
          peopleById,
        })
      : {
          state: "uncertified",
          label: "uncertified",
          certifiedVersion: null,
          reason: null,
          certifierLeft: false,
          certifiedBy: null,
          certifiedAt: null,
        };

    const evaluated: EvaluatedKgi = {
      id: record.id,
      node: record.node,
      version: record.version,
      scope: record.data.scope,
      name: record.data.name,
      unit: record.data.unit,
      direction: record.data.direction,
      target: record.data.target,
      period: record.data.period,
      deadline: record.data.deadline ?? null,
      aggregation: record.data.aggregation,
      timeZone: kgiTimeZone,
      measurementMethod: record.data.measurementMethod,
      authorized,
      authorityLabel: authorized ? "authorized" : "proposed",
      lifecycle,
      effectiveOwnerId,
      previousOwnerId,
      successorId,
      measurementStopped,
      currentValue: agg.currentValue,
      previousValue,
      delta,
      pace,
      certification,
      excludedModelCount: agg.excludedModelCount,
      lastGoodValue: agg.lastGoodValue,
      lastGoodAt: agg.lastGoodAt,
      latestFailedAt: agg.latestFailedAt,
      latestFailedError: agg.latestFailedError,
      updatedAt: record.updatedAt,
    };

    if (authorized) {
      evaluatedKgis.push(evaluated);
      if (
        lifecycle === "awaiting_takeover" &&
        canViewerDecideKgiTakeover(evaluated, input.viewer)
      ) {
        kgiTakeoverDecisions.push({
          id: `kgi-takeover:${evaluated.id}`,
          kind: "kgi_takeover",
          title: `KGI awaiting takeover: ${evaluated.name}`,
          node: evaluated.node,
          waitedSeconds: Math.max(
            0,
            Math.floor(
              (input.now.getTime() - Date.parse(record.updatedAt)) / 1000,
            ) || 0,
          ),
          link: `#kgi-${evaluated.id}`,
        });
      }
      if (agg.latestFailedAt) {
        stoppedWork.push({
          id: `failed-measurement:${evaluated.id}`,
          kind: "failed_measurement",
          title: `Failed measurement on KGI: ${evaluated.name}`,
          node: evaluated.node,
          reason: agg.latestFailedError ?? "measurement failed",
          indicatorId: evaluated.id,
          lastGoodValue: agg.lastGoodValue,
          lastGoodAt: agg.lastGoodAt,
        });
      }
    } else {
      proposedKgis.push(evaluated);
    }
  }

  const kgiById = new Map(evaluatedKgis.map((k) => [k.id, k]));

  const certifiedKpis: EvaluatedKpi[] = [];
  const uncertifiedKpis: EvaluatedKpi[] = [];
  const dutiesWithActiveKgi = new Set<string>();

  for (const record of kpiRecords) {
    const parentKgi = kgiById.get(record.data.kgiId);
    const kgiEnded = parentKgi?.lifecycle === "ended";
    if (parentKgi && parentKgi.authorized && !kgiEnded) {
      dutiesWithActiveKgi.add(record.data.dutyId);
    }

    const kpiTimeZone =
      record.data.timeZone || input.viewer.tenantDefaultTimeZone || "UTC";
    const agg = aggregateMeasurements({
      indicatorId: record.id,
      indicatorKind: "kpi",
      aggregation: record.data.aggregation,
      period: record.data.period,
      deadline: record.data.deadline,
      createdAt: record.createdAt,
      timeZone: kpiTimeZone,
      now: input.now,
      measurements: measurementRecords,
      peopleById,
    });
    const certification = evaluateCertification({
      kpi: record,
      kpiVersions: input.kpiVersions?.[record.id],
      certifications: certRecords,
      peopleById,
    });
    const previousValue = prevKpiValues.has(record.id)
      ? (prevKpiValues.get(record.id) ?? null)
      : null;
    const delta =
      agg.currentValue !== null && previousValue !== null
        ? roundMetric(agg.currentValue - previousValue)
        : null;

    const evaluated: EvaluatedKpi = {
      id: record.id,
      node: record.node,
      version: record.version,
      name: record.data.name,
      unit: record.data.unit,
      direction: record.data.direction,
      target: record.data.target,
      period: record.data.period,
      aggregation: record.data.aggregation,
      timeZone:
        record.data.timeZone || input.viewer.tenantDefaultTimeZone || "UTC",
      measurementMethod: record.data.measurementMethod,
      kgiId: record.data.kgiId,
      kgiName: parentKgi?.name ?? null,
      kgiEnded,
      dutyId: record.data.dutyId,
      dutyName: dutyById.get(record.data.dutyId)?.name ?? null,
      currentValue: agg.currentValue,
      previousValue,
      delta,
      selfReported:
        agg.selfReportedCount > 0 ||
        record.data.measurementMethod === "self_reported",
      selfReportedCount: agg.selfReportedCount,
      certification,
      lastGoodValue: agg.lastGoodValue,
      lastGoodAt: agg.lastGoodAt,
      latestFailedAt: agg.latestFailedAt,
      latestFailedError: agg.latestFailedError,
      updatedAt: record.updatedAt,
    };

    if (certification.state === "certified") {
      certifiedKpis.push(evaluated);
    } else {
      uncertifiedKpis.push(evaluated);
    }

    if (agg.latestFailedAt) {
      stoppedWork.push({
        id: `failed-measurement:${evaluated.id}`,
        kind: "failed_measurement",
        title: `Failed measurement on KPI: ${evaluated.name}`,
        node: evaluated.node,
        reason: agg.latestFailedError ?? "measurement failed",
        indicatorId: evaluated.id,
        lastGoodValue: agg.lastGoodValue,
        lastGoodAt: agg.lastGoodAt,
      });
    }
  }

  // Stuck Tasks matching Kanban "stuck"
  for (const task of tasksInView) {
    if (task.stuck || task.column.toLowerCase() === "stuck") {
      stoppedWork.push({
        id: `stuck-task:${task.id}`,
        kind: "stuck_task",
        title: task.title,
        node: task.node,
        reason: task.stuckReason || "stuck on Kanban",
        cardId: task.cardId ?? task.id,
      });
    }
  }

  // Stopped Duties
  for (const duty of dutiesInView) {
    if (duty.stoppedReason) {
      const reasonLabel =
        duty.stoppedReason === "requester_left"
          ? "requester left"
          : duty.stoppedReason === "hard_limit"
            ? "Hard Limit reached"
            : "repeated time-trigger failure";
      stoppedWork.push({
        id: `stopped-duty:${duty.id}`,
        kind: "stopped_duty",
        title: `Stopped Duty: ${duty.name}`,
        node: duty.node,
        reason: reasonLabel,
      });
    }
  }

  // Spend, Budget standings, Hard/Soft limits, Top 5 Duties
  const budgets: BudgetStatusRow[] = input.spend.budgets.map((b) => {
    const soft = b.softLimit ?? null;
    const hard = b.hardLimit ?? b.limit ?? null;
    let status: BudgetStatusRow["status"] = "ok";
    if (
      b.standing === "hard" ||
      (b.standing === undefined && hard !== null && b.spent >= hard)
    ) {
      status = "hard_limit";
      stoppedWork.push({
        id: `hard-limit:${b.scope}:${b.label}`,
        kind: "hard_limit",
        title: `Hard Limit reached: ${b.label}`,
        node: b.node ?? input.viewer.defaultNode,
        reason:
          hard !== null
            ? `Spent ${b.spent} / ${hard} ${input.spend.currency}`
            : `Spent ${b.spent} ${input.spend.currency} (Hard Limit reached)`,
      });
    } else if (
      b.standing === "soft" ||
      (b.standing === undefined && soft !== null && b.spent >= soft)
    ) {
      status = "soft_limit";
    }
    return {
      scope: b.scope,
      label: b.label,
      spent: roundMetric(b.spent),
      limit: b.limit,
      softLimit: soft,
      hardLimit: hard,
      status,
    };
  });

  const topDuties: DutySpendRow[] = dutiesInView
    .filter((d) => typeof d.spend === "number" && Number.isFinite(d.spend))
    .map((d) => {
      const spend = roundMetric(d.spend ?? 0);
      const prev =
        typeof d.previousSpend === "number" && Number.isFinite(d.previousSpend)
          ? roundMetric(d.previousSpend)
          : null;
      return {
        dutyId: d.id,
        dutyName: d.name,
        node: d.node,
        spend,
        previousSpend: prev,
        delta: prev !== null ? roundMetric(spend - prev) : null,
      };
    })
    .sort((a, b) => b.spend - a.spend || a.dutyName.localeCompare(b.dutyName))
    .slice(0, 5);

  const pendingDecisions = [
    ...input.decisions.filter((d) => readableSet.has(d.node)),
    ...kgiTakeoverDecisions,
  ];

  const dutyFinishedTasks: DutyFinishedRow[] = dutiesInView.map((duty) => {
    const prev =
      typeof duty.previousFinishedTasksCount === "number"
        ? duty.previousFinishedTasksCount
        : (prevDutyCounts.get(duty.id) ?? null);
    return {
      dutyId: duty.id,
      dutyName: duty.name,
      node: duty.node,
      finishedCount: duty.finishedTasksCount,
      previousFinishedCount: prev,
      delta: prev !== null ? duty.finishedTasksCount - prev : null,
      tasksPath: `/collaboration?node=${encodeURIComponent(duty.node)}&duty=${encodeURIComponent(duty.id)}`,
    };
  });

  const goalJudgments: GoalJudgmentRow[] = tasksInView
    .filter(
      (
        t,
      ): t is TaskItem & {
        goalJudgment: NonNullable<TaskItem["goalJudgment"]>;
      } =>
        t.goalJudgment === "met" ||
        t.goalJudgment === "not_yet_met" ||
        t.goalJudgment === "impossible",
    )
    .map((t) => ({
      taskId: t.id,
      title: t.title,
      node: t.node,
      cardId: t.cardId ?? t.id,
      judgment: t.goalJudgment,
    }));

  const dutiesWithoutKgi: DutyWithoutKgiRow[] = [];
  for (const duty of dutiesInView) {
    if (dutiesWithActiveKgi.has(duty.id)) continue;
    const dutyKpis = kpiRecords.filter((k) => k.data.dutyId === duty.id);
    let reason: DutyWithoutKgiRow["reason"] = "no_kpi";
    if (dutyKpis.length > 0) {
      const anyEnded = dutyKpis.some(
        (k) => kgiById.get(k.data.kgiId)?.lifecycle === "ended",
      );
      reason = anyEnded ? "kgi_ended" : "kgi_proposed_or_missing";
    }
    dutiesWithoutKgi.push({
      dutyId: duty.id,
      dutyName: duty.name,
      node: duty.node,
      reason,
    });
  }

  const limitWarnings = collectLimitWarnings({
    limits: settings.limits,
    kgis: evaluatedKgis,
    kpis: kpiRecords,
  });

  const allKpis = [...certifiedKpis, ...uncertifiedKpis];
  const compactSnapshot: CompactReportSnapshot = {
    pending_decisions: pendingDecisions
      .map((d) => ({ id: d.id, kind: d.kind, node: d.node }))
      .sort((a, b) => a.id.localeCompare(b.id)),
    kgis: evaluatedKgis
      .map((k) => ({
        id: k.id,
        node: k.node,
        name: k.name,
        current: k.currentValue,
        target: k.target,
        pace_status: k.pace.status,
        lifecycle: k.lifecycle,
        last_failed_at: k.latestFailedAt,
      }))
      .sort((a, b) => a.id.localeCompare(b.id)),
    kpis: allKpis
      .map((k) => ({
        id: k.id,
        node: k.node,
        kgi_id: k.kgiId,
        duty_id: k.dutyId,
        name: k.name,
        current: k.currentValue,
        certification_state: k.certification.state,
        kgi_ended: k.kgiEnded,
        last_failed_at: k.latestFailedAt,
      }))
      .sort((a, b) => a.id.localeCompare(b.id)),
    stopped_work: stoppedWork
      .map((s) => ({ id: s.id, kind: s.kind, node: s.node, reason: s.reason }))
      .sort((a, b) => a.id.localeCompare(b.id)),
    duty_finished_tasks: dutyFinishedTasks
      .map((d) => ({
        duty_id: d.dutyId,
        node: d.node,
        finished_count: d.finishedCount,
      }))
      .sort((a, b) => a.duty_id.localeCompare(b.duty_id)),
    goal_judgments: goalJudgments
      .map((g) => ({
        task_id: g.taskId,
        node: g.node,
        judgment: g.judgment,
      }))
      .sort((a, b) => a.task_id.localeCompare(b.task_id)),
    spend_total: roundMetric(input.spend.periodTotal),
    budget_statuses: budgets
      .map((b) => ({ label: b.label, status: b.status, spent: b.spent }))
      .sort((a, b) => a.label.localeCompare(b.label)),
  };

  return {
    generatedAt: input.now.toISOString(),
    viewer: input.viewer,
    settings,
    sectionOrder: REPORT_SECTION_ORDER,
    pendingDecisions,
    kgis: evaluatedKgis,
    proposedKgis,
    certifiedKpis,
    uncertifiedKpis,
    stoppedWork,
    dutyFinishedTasks,
    goalJudgments,
    spend: {
      periodTotal: roundMetric(input.spend.periodTotal),
      currency: input.spend.currency,
      budgets,
      topDuties,
    },
    dutiesWithoutKgi,
    limitWarnings,
    compactSnapshot,
    usesModel: false,
  };
}

export interface RouterScope {
  mode: "all_followed" | "selected";
  kgi_ids?: string[];
  node_ids?: string[];
  duty_ids?: string[];
}

export interface SnapshotChange {
  kind:
    | "pending_decision"
    | "kgi"
    | "kpi"
    | "stopped_work"
    | "duty_finished_tasks"
    | "goal_judgment"
    | "spend"
    | "budget";
  id: string;
  summary: string;
}

export interface PaceAlert {
  kgi_id: string;
  name: string;
  pace_status: "behind_pace" | "over_pace";
  summary: string;
}

export interface SnapshotDiffResult {
  should_notify: boolean;
  changes: SnapshotChange[];
  pace_alerts: PaceAlert[];
  summary: string;
}

function scopeMatches(
  scope: RouterScope,
  item: { node?: string; kgiId?: string; dutyId?: string },
): boolean {
  if (scope.mode === "all_followed") {
    return true;
  }
  const nodes = new Set(scope.node_ids ?? []);
  const kgis = new Set(scope.kgi_ids ?? []);
  const duties = new Set(scope.duty_ids ?? []);
  if (item.kgiId && kgis.has(item.kgiId)) return true;
  if (item.dutyId && duties.has(item.dutyId)) return true;
  if (item.node && nodes.has(item.node)) return true;
  return false;
}

export function diffSnapshots(
  prev: CompactReportSnapshot | null | undefined,
  curr: CompactReportSnapshot,
  scope: RouterScope,
  options?: { checkPace?: boolean },
): SnapshotDiffResult {
  const changes: SnapshotChange[] = [];
  const paceAlerts: PaceAlert[] = [];

  const checkPace = Boolean(options?.checkPace);
  const kgiFilter =
    scope.mode === "all_followed" && (scope.kgi_ids?.length ?? 0) > 0
      ? new Set(scope.kgi_ids)
      : null;

  const isKgiInScope = (k: CompactKgiSnapshot): boolean => {
    if (scope.mode === "selected") {
      return scopeMatches(scope, { node: k.node, kgiId: k.id });
    }
    return kgiFilter === null || kgiFilter.has(k.id);
  };

  if (prev) {
    // Pending decisions
    const prevDec = new Set(
      prev.pending_decisions
        .filter((d) => scopeMatches(scope, { node: d.node }))
        .map((d) => `${d.id}:${d.kind}`),
    );
    const currDec = new Set(
      curr.pending_decisions
        .filter((d) => scopeMatches(scope, { node: d.node }))
        .map((d) => `${d.id}:${d.kind}`),
    );
    for (const d of curr.pending_decisions) {
      if (!scopeMatches(scope, { node: d.node })) continue;
      if (!prevDec.has(`${d.id}:${d.kind}`)) {
        changes.push({
          kind: "pending_decision",
          id: d.id,
          summary: `New pending decision (${d.kind}) in ${d.node}`,
        });
      }
    }
    for (const d of prev.pending_decisions) {
      if (!scopeMatches(scope, { node: d.node })) continue;
      if (!currDec.has(`${d.id}:${d.kind}`)) {
        changes.push({
          kind: "pending_decision",
          id: d.id,
          summary: `Pending decision resolved (${d.kind}) in ${d.node}`,
        });
      }
    }

    // KGIs
    const prevKgis = new Map(
      prev.kgis.filter(isKgiInScope).map((k) => [k.id, k]),
    );
    const currKgis = new Map(
      curr.kgis.filter(isKgiInScope).map((k) => [k.id, k]),
    );
    for (const [id, k] of currKgis) {
      const old = prevKgis.get(id);
      if (!old) {
        changes.push({
          kind: "kgi",
          id,
          summary: `KGI ${k.name} added`,
        });
        continue;
      }
      if (old.current !== k.current) {
        changes.push({
          kind: "kgi",
          id,
          summary: `KGI ${k.name} updated (${old.current ?? "none"} -> ${k.current ?? "none"})`,
        });
      } else if (old.lifecycle !== k.lifecycle) {
        changes.push({
          kind: "kgi",
          id,
          summary: `KGI ${k.name} status changed (${old.lifecycle} -> ${k.lifecycle})`,
        });
      } else if (old.pace_status !== k.pace_status) {
        changes.push({
          kind: "kgi",
          id,
          summary: `KGI ${k.name} pace changed (${old.pace_status} -> ${k.pace_status})`,
        });
      } else if (old.last_failed_at !== k.last_failed_at) {
        changes.push({
          kind: "kgi",
          id,
          summary: `KGI ${k.name} measurement failure changed`,
        });
      } else if (old.target !== k.target) {
        changes.push({
          kind: "kgi",
          id,
          summary: `KGI ${k.name} target updated (${old.target ?? "none"} -> ${k.target ?? "none"})`,
        });
      }
    }

    // KPIs
    const prevKpis = new Map(
      prev.kpis
        .filter((k) =>
          scopeMatches(scope, {
            node: k.node,
            kgiId: k.kgi_id,
            dutyId: k.duty_id,
          }),
        )
        .map((k) => [k.id, k]),
    );
    for (const k of curr.kpis) {
      if (
        !scopeMatches(scope, {
          node: k.node,
          kgiId: k.kgi_id,
          dutyId: k.duty_id,
        })
      ) {
        continue;
      }
      const old = prevKpis.get(k.id);
      if (!old) {
        changes.push({
          kind: "kpi",
          id: k.id,
          summary: `KPI ${k.name} added`,
        });
        continue;
      }
      if (old.current !== k.current) {
        changes.push({
          kind: "kpi",
          id: k.id,
          summary: `KPI ${k.name} updated (${old.current ?? "none"} -> ${k.current ?? "none"})`,
        });
      } else if (old.certification_state !== k.certification_state) {
        changes.push({
          kind: "kpi",
          id: k.id,
          summary: `KPI ${k.name} certification changed (${old.certification_state} -> ${k.certification_state})`,
        });
      } else if (old.kgi_ended !== k.kgi_ended) {
        changes.push({
          kind: "kpi",
          id: k.id,
          summary: `KPI ${k.name} parent KGI ended`,
        });
      } else if (old.last_failed_at !== k.last_failed_at) {
        changes.push({
          kind: "kpi",
          id: k.id,
          summary: `KPI ${k.name} measurement failure changed`,
        });
      }
    }

    // Stopped work
    const prevStopped = new Set(
      prev.stopped_work
        .filter((s) => scopeMatches(scope, { node: s.node }))
        .map((s) => `${s.id}:${s.reason}`),
    );
    for (const s of curr.stopped_work) {
      if (!scopeMatches(scope, { node: s.node })) continue;
      if (!prevStopped.has(`${s.id}:${s.reason}`)) {
        changes.push({
          kind: "stopped_work",
          id: s.id,
          summary: `Stopped work: ${s.kind} (${s.reason})`,
        });
      }
    }

    // Duty finished Tasks
    const prevDuty = new Map(
      prev.duty_finished_tasks
        .filter((d) => scopeMatches(scope, { node: d.node, dutyId: d.duty_id }))
        .map((d) => [d.duty_id, d]),
    );
    for (const d of curr.duty_finished_tasks) {
      if (!scopeMatches(scope, { node: d.node, dutyId: d.duty_id })) continue;
      const old = prevDuty.get(d.duty_id);
      if (old && old.finished_count !== d.finished_count) {
        changes.push({
          kind: "duty_finished_tasks",
          id: d.duty_id,
          summary: `Duty ${d.duty_id} finished Tasks (${old.finished_count} -> ${d.finished_count})`,
        });
      }
    }

    // Goal judgments
    const prevGoals = new Map(
      prev.goal_judgments
        .filter((g) => scopeMatches(scope, { node: g.node }))
        .map((g) => [g.task_id, g.judgment]),
    );
    for (const g of curr.goal_judgments) {
      if (!scopeMatches(scope, { node: g.node })) continue;
      const old = prevGoals.get(g.task_id);
      if (old !== g.judgment) {
        changes.push({
          kind: "goal_judgment",
          id: g.task_id,
          summary: `Goal judgment for ${g.task_id}: ${old ?? "none"} -> ${g.judgment}`,
        });
      }
    }

    // Spend & budgets (included when following all)
    if (scope.mode === "all_followed") {
      if (prev.spend_total !== curr.spend_total) {
        changes.push({
          kind: "spend",
          id: "period_total",
          summary: `Spend total updated (${prev.spend_total} -> ${curr.spend_total})`,
        });
      }
      const prevBudgets = new Map(
        prev.budget_statuses.map((b) => [b.label, b]),
      );
      for (const b of curr.budget_statuses) {
        const old = prevBudgets.get(b.label);
        if (!old || old.status !== b.status) {
          changes.push({
            kind: "budget",
            id: b.label,
            summary: `Budget ${b.label} status: ${old?.status ?? "none"} -> ${b.status}`,
          });
        }
      }
    }
  }

  // Daily pace alerts (#1868 d17)
  if (checkPace) {
    for (const k of curr.kgis) {
      if (!isKgiInScope(k)) continue;
      if (k.lifecycle === "ended" || k.lifecycle === "awaiting_takeover") {
        continue;
      }
      if (k.pace_status === "behind_pace" || k.pace_status === "over_pace") {
        const label =
          k.pace_status === "over_pace" ? "over pace" : "behind pace";
        paceAlerts.push({
          kgi_id: k.id,
          name: k.name,
          pace_status: k.pace_status,
          summary: `KGI ${k.name} is ${label}`,
        });
      }
    }
  }

  const shouldNotify = changes.length > 0 || paceAlerts.length > 0;
  const parts = [
    ...changes.map((c) => c.summary),
    ...paceAlerts.map((p) => p.summary),
  ];
  const summary = shouldNotify
    ? parts.slice(0, 4).join("; ") +
      (parts.length > 4 ? `; +${parts.length - 4} more` : "")
    : "No changes in followed items.";

  return {
    should_notify: shouldNotify,
    changes,
    pace_alerts: paceAlerts,
    summary,
  };
}
