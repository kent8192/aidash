/**
 * Pure domain and aggregation engine for the built-in Reports app (#1868).
 *
 * Strictly zero side effects and zero model calls: runs identically in the
 * App Server, the bundled `report-router` Script tool, and `deno test`.
 */

import {
  type Author,
  fieldAuthor,
  fieldAuthors,
  historyAt,
  type RecordVersionRow,
  versionsAfter,
  type WriterKind,
} from "./history.ts";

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

/** The Collections Reports keeps, by the name each has in a Node. */
export const COLLECTION_KINDS = [
  "kgi",
  "kpi",
  "measurement",
  "certification",
  "follow",
] as const;

export type CollectionKind = (typeof COLLECTION_KINDS)[number];

export type Direction = "higher_is_better" | "lower_is_better";
export type IndicatorPeriod = "week" | "month" | "quarter" | "cumulative";
export type IndicatorAggregation = "sum" | "count" | "latest" | "average";
export type MeasurementMethod =
  | "aidash_records"
  | "marketplace_measurement"
  | "certified_script"
  | "manual_entry"
  | "self_reported";

export const DIRECTIONS: readonly Direction[] = [
  "higher_is_better",
  "lower_is_better",
];
export const PERIODS: readonly IndicatorPeriod[] = [
  "week",
  "month",
  "quarter",
  "cumulative",
];
export const AGGREGATIONS: readonly IndicatorAggregation[] = [
  "sum",
  "count",
  "latest",
  "average",
];
export const MEASUREMENT_METHODS: readonly MeasurementMethod[] = [
  "aidash_records",
  "marketplace_measurement",
  "certified_script",
  "manual_entry",
  "self_reported",
];

/** A Record with the data and writers of one and the same version. */
export interface RecordEntry<T> {
  id: string;
  node: string;
  version: number;
  data: T;
  createdAt: string;
  updatedAt: string;
  /** Newest first; `versions[0]` is the version `data` comes from. */
  versions: RecordVersionRow[];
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
}

export interface IndicatorData {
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
  status?: "active" | "ended";
}

export interface KgiData extends IndicatorData {
  scope: "tenant" | "node";
  paceThreshold?: number;
  endedAt?: string | null;
  endedBy?: string | null;
}

export interface KpiData extends IndicatorData {
  kgiId: string;
  dutyId: string;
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

export interface CertificationData {
  targetKind: "kpi" | "kgi";
  kpiId?: string;
  kgiId?: string;
  certifiedVersion: number;
  certifiedAt: string;
}

export interface DecisionItem {
  id: string;
  kind: string;
  title?: string;
  cardId?: string | null;
  node: string | null;
  /** Null when the source gives the Card's column but no waiting time. */
  waitedSeconds: number | null;
  link?: string | null;
}

export type GoalJudgment = "met" | "not_yet_met" | "impossible";

export interface TaskItem {
  id: string;
  title: string;
  node: string;
  cardId: string;
  cardTitle: string;
  dutyId: string | null;
  status: string;
  /** The Kanban column of the Task's Card; empty when the Task has no Card. */
  column: string;
  /** The latest judgment of its Goal; null while nothing judged it. */
  goalJudgment: GoalJudgment | null;
  /** When a completed Task's last Run ended; null when that is not known. */
  completedAt: string | null;
}

export type DutyStop =
  | "requester_left"
  | "hard_limit"
  | "repeated_trigger_failure";

export interface DutyItem {
  id: string;
  name: string;
  node: string;
  requesterId: string;
  enabled: boolean;
  stoppedReason: DutyStop | null;
  /** The follow a Report Duty compares; null for every other Duty. */
  reportFollowId: string | null;
}

export interface BudgetStanding {
  scope: "tenant" | "node" | "duty" | "self";
  /** The id of what the Budget covers, with its window. */
  ref: string;
  label: string;
  node: string | null;
  period: string;
  spent: number;
  softLimit: number | null;
  hardLimit: number | null;
  standing: "under" | "soft" | "hard";
}

/** What one Run cost, attributed to the Duty its request came from. */
export interface SpendEntry {
  dutyId: string | null;
  amount: number;
  /** When the Run ended, or null while it is still open. */
  endedAt: string | null;
  unpricedCalls: number;
}

export interface SpendInput {
  currency: string;
  entries: SpendEntry[];
  budgets: BudgetStanding[];
}

export interface ViewerContext {
  subject: string;
  displayName: string;
  timeZone: string;
  locale: string;
  tenantName: string;
  tenantDefaultTimeZone: string;
  /** Null when the Tenant's default Node is outside this view. */
  defaultNode: string | null;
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
  /** Why pace is not judged. */
  reason?: PaceReason;
}

export type PaceReason =
  | "ended"
  | "awaiting_takeover"
  | "no_value"
  | "no_deadline"
  | "invalid_period"
  | "proposed";

/** What an indicator's Certification no longer covers, or never did. */
export type CertificationReason =
  | { code: "authority_unknown" }
  | { code: "history_gone"; version: number }
  | { code: "changed"; meaning: string[]; measurement: string[] }
  | { code: "no_marketplace_version" }
  | { code: "marketplace_not_measured"; pin: string };

export interface CertificationEvaluation {
  state: "certified" | "uncertified" | "invalidated";
  certifiedVersion: number | null;
  /** The Marketplace measurement whose choice is the Certification. */
  marketplaceVersion: string | null;
  reason: CertificationReason | null;
  certifierLeft: boolean;
  certifiedBy: string | null;
  certifiedAt: string | null;
}

export interface MeasurementAggregation {
  currentValue: number | null;
  sampleCount: number;
  excludedModelCount: number;
  /** Values of Script tools this indicator had not named. */
  excludedToolCount: number;
  selfReportedCount: number;
  lastGoodValue: number | null;
  lastGoodAt: string | null;
  /** Set only while the newest measurement is a failure. */
  latestFailedAt: string | null;
  latestFailedError: string | null;
}

interface EvaluatedIndicator {
  id: string;
  node: string;
  version: number;
  name: string;
  unit: string;
  direction: Direction;
  target: number | null;
  period: IndicatorPeriod;
  deadline: string | null;
  aggregation: IndicatorAggregation;
  timeZone: string;
  measurementMethod: MeasurementMethod;
  scriptToolVersion: string | null;
  marketplaceVersion: string | null;
  currentValue: number | null;
  previousValue: number | null;
  delta: number | null;
  certification: CertificationEvaluation;
  lastGoodValue: number | null;
  lastGoodAt: string | null;
  latestFailedAt: string | null;
  latestFailedError: string | null;
}

export type KgiLifecycle =
  | "active"
  | "taken_over"
  | "awaiting_takeover"
  | "ended";

export interface EvaluatedKgi extends EvaluatedIndicator {
  scope: "tenant" | "node";
  authorized: boolean;
  lifecycle: KgiLifecycle;
  effectiveOwnerId: string;
  previousOwnerId: string | null;
  successorId: string | null;
  measurementStopped: boolean;
  pace: PaceEvaluation;
  excludedModelCount: number;
  excludedToolCount: number;
}

export interface EvaluatedKpi extends EvaluatedIndicator {
  kgiId: string;
  kgiName: string | null;
  kgiEnded: boolean;
  dutyId: string;
  dutyName: string;
  selfReported: boolean;
  /** A model declared it (d8), so a person has yet to look at it. */
  agentProposed: boolean;
}

export interface LimitWarning {
  scope: "tenant_kgi" | "node_kgi" | "duty_kpi";
  targetId: string;
  currentCount: number;
  limit: number;
  /** The Node or Duty the limit is about; null for the Tenant. */
  name: string | null;
}

/** Why a Record is not what it claims to be. */
export type RecordProblem =
  | {
      code: "missing" | "unknown" | "not_number" | "not_time" | "not_text";
      field: string;
    }
  | { code: "duty_outside_node"; name: string };

/** A Record the Report leaves out, and why. */
export interface IgnoredRecord {
  kind: CollectionKind;
  id: string;
  node: string;
  reason: RecordProblem;
}

export interface StoppedWorkItem {
  id: string;
  kind: "stuck_task" | "stopped_duty" | "failed_measurement" | "hard_limit";
  /** The name of the Card, Duty, indicator or Budget. */
  title: string;
  node: string | null;
  /** Why the Duty stopped. */
  dutyStop?: DutyStop;
  /** What the failed measurement reported. */
  error?: string | null;
  spent?: { amount: number; hardLimit: number | null; currency: string };
  cardId?: string;
  dutyId?: string;
  kgiId?: string;
  indicatorId?: string;
  lastGoodValue?: number | null;
  lastGoodAt?: string | null;
}

export interface DutyFinishedRow {
  dutyId: string;
  dutyName: string;
  node: string;
  finishedCount: number;
  delta: number | null;
}

export interface GoalJudgmentRow {
  taskId: string;
  title: string;
  node: string;
  cardId: string;
  dutyId: string | null;
  judgment: GoalJudgment;
}

export interface DutySpendRow {
  dutyId: string;
  dutyName: string;
  node: string;
  spend: number;
  delta: number | null;
}

export interface BudgetStatusRow extends BudgetStanding {
  status: "ok" | "soft_limit" | "hard_limit";
}

export interface DutyWithoutKgiRow {
  dutyId: string;
  dutyName: string;
  node: string;
  reason: "no_kpi" | "kgi_ended" | "kgi_proposed_or_missing";
}

export interface FullReport {
  generatedAt: string;
  /** When the viewer opened the Report before this one; null the first time. */
  previousReportAt: string | null;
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
    periodStart: string;
    periodTotal: number;
    delta: number | null;
    unpricedCalls: number;
    currency: string;
    budgets: BudgetStatusRow[];
    topDuties: DutySpendRow[];
  };
  dutiesWithoutKgi: DutyWithoutKgiRow[];
  limitWarnings: LimitWarning[];
  ignoredRecords: IgnoredRecord[];
}

export interface ReportInputs {
  viewer: ViewerContext;
  settings?: Partial<ReportsPlacementSettings>;
  now: Date;
  previousReportAt: string | null;
  people: PersonInfo[];
  kgis: RecordEntry<KgiData>[];
  kpis: RecordEntry<KpiData>[];
  measurements: RecordEntry<MeasurementData>[];
  /** Those that counted in the previous Report and were deleted or made
   * unusable since. */
  goneMeasurements?: RecordEntry<MeasurementData>[];
  certifications: RecordEntry<CertificationData>[];
  ignoredRecords?: IgnoredRecord[];
  decisions: DecisionItem[];
  tasks: TaskItem[];
  duties: DutyItem[];
  spend: SpendInput;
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

function isText(value: unknown): value is string {
  return typeof value === "string" && value.trim().length > 0;
}

function isOptionalText(value: unknown): boolean {
  return value === undefined || value === null || typeof value === "string";
}

function isTimestamp(value: unknown): value is string {
  return typeof value === "string" && !Number.isNaN(Date.parse(value));
}

function problem(
  code: Exclude<RecordProblem["code"], "duty_outside_node">,
  field: string,
): RecordProblem {
  return { code, field };
}

/** What is wrong with the fields a KGI and a KPI share, or null. */
function indicatorProblem(data: Record<string, unknown>): RecordProblem | null {
  if (!isText(data.name)) return problem("missing", "name");
  if (!isText(data.unit)) return problem("missing", "unit");
  if (!DIRECTIONS.includes(data.direction as Direction)) {
    return problem("unknown", "direction");
  }
  if (!PERIODS.includes(data.period as IndicatorPeriod)) {
    return problem("unknown", "period");
  }
  if (!AGGREGATIONS.includes(data.aggregation as IndicatorAggregation)) {
    return problem("unknown", "aggregation");
  }
  if (
    !MEASUREMENT_METHODS.includes(data.measurementMethod as MeasurementMethod)
  ) {
    return problem("unknown", "measurementMethod");
  }
  if (
    data.target !== null &&
    data.target !== undefined &&
    (typeof data.target !== "number" || !Number.isFinite(data.target))
  ) {
    return problem("not_number", "target");
  }
  if (
    data.deadline !== null &&
    data.deadline !== undefined &&
    !isTimestamp(data.deadline)
  ) {
    return problem("not_time", "deadline");
  }
  if (
    data.status !== undefined &&
    data.status !== "active" &&
    data.status !== "ended"
  ) {
    return problem("unknown", "status");
  }
  for (const key of [
    "timeZone",
    "scriptToolVersion",
    "marketplaceVersion",
    "successorId",
    "ownerId",
  ]) {
    if (!isOptionalText(data[key])) return problem("not_text", key);
  }
  return null;
}

/** Marks the Collections Reports may read and write. */
export const MARKER_RECORD_KIND = "aidash.reports.collection";

/**
 * Guards one indicator's measurements: each measurement changes it at the
 * version read before counting, so of two at once only one is written.
 */
export const MEASURING_RECORD_KIND = "aidash.reports.measuring";

/** Whether a Record, as it stood with `data`, is one Reports keeps for itself. */
export function isInternal(data: Record<string, unknown>): boolean {
  return (
    data.recordKind === MARKER_RECORD_KIND ||
    data.recordKind === MEASURING_RECORD_KIND
  );
}

/** Whether `data`, of now or of an earlier version, is a measurement to count. */
export function isMeasurement(data: Record<string, unknown>): boolean {
  return !isInternal(data) && recordProblem("measurement", data) === null;
}

/**
 * Whether a Record is plainly no former measurement: it holds what Reports
 * itself writes and nothing of a measurement. Its long history stays unread.
 */
export function neverMeasured(data: Record<string, unknown>): boolean {
  return (
    isInternal(data) &&
    (isText(data.measures) || isText(data.collectionId)) &&
    ["indicatorId", "measuredAt", "value", "status"].every(
      (field) => data[field] === undefined,
    )
  );
}

/** What keeps `data` from being a Record of `kind`, or null when it is one. */
export function recordProblem(
  kind: "kgi" | "kpi" | "measurement" | "certification",
  data: Record<string, unknown>,
): RecordProblem | null {
  switch (kind) {
    case "kgi":
      if (data.scope !== "tenant" && data.scope !== "node") {
        return problem("unknown", "scope");
      }
      return indicatorProblem(data);
    case "kpi":
      if (!isText(data.kgiId)) return problem("missing", "kgiId");
      if (!isText(data.dutyId)) return problem("missing", "dutyId");
      return indicatorProblem(data);
    case "measurement":
      if (!isText(data.indicatorId)) return problem("missing", "indicatorId");
      if (!isTimestamp(data.measuredAt))
        return problem("not_time", "measuredAt");
      if (
        data.status !== undefined &&
        data.status !== "ok" &&
        data.status !== "failed"
      ) {
        return problem("unknown", "status");
      }
      if (
        data.status !== "failed" &&
        (typeof data.value !== "number" || !Number.isFinite(data.value))
      ) {
        return problem("not_number", "value");
      }
      return isOptionalText(data.error) ? null : problem("not_text", "error");
    case "certification":
      if (data.targetKind !== "kgi" && data.targetKind !== "kpi") {
        return problem("unknown", "targetKind");
      }
      if (!isText(data.targetKind === "kgi" ? data.kgiId : data.kpiId)) {
        return problem("missing", `${data.targetKind}Id`);
      }
      if (
        !Number.isInteger(data.certifiedVersion) ||
        (data.certifiedVersion as number) < 1
      ) {
        return problem("missing", "certifiedVersion");
      }
      return isTimestamp(data.certifiedAt)
        ? null
        : problem("not_time", "certifiedAt");
  }
}

function isAdminRole(role: string | undefined): boolean {
  return ["admin", "administrator", "node_admin"].includes(
    (role ?? "").toLowerCase(),
  );
}

export function administeredNodesOf(person: PersonInfo | undefined): string[] {
  if (person?.kind !== "member") return [];
  return Object.keys(person.nodeRoles).filter((node) =>
    isAdminRole(person.nodeRoles[node]),
  );
}

function isNodeAdmin(person: PersonInfo | undefined, node: string): boolean {
  return person?.kind === "member" && isAdminRole(person.nodeRoles[node]);
}

function isTenantAdmin(person: PersonInfo | undefined): boolean {
  return person?.kind === "member" && person.isTenantAdmin;
}

/**
 * Whether `id` can no longer reach `node`: they left the Tenant, or hold no
 * role on the Node. The people list only names members with a role on a Node
 * the viewer reads, so asking per Node gives every viewer the same answer.
 */
export function hasLeftNode(
  id: string,
  node: string,
  peopleById: ReadonlyMap<string, PersonInfo>,
): boolean {
  const person = peopleById.get(id);
  return person?.kind !== "member" || !person.nodeRoles[node];
}

/**
 * Whether `author` had the authority for a write on `node`. The Reports app
 * checks it before it writes, so a write through the app proves it for good.
 * Any other write proves it only while the person still holds the role.
 */
function hadAuthority(
  author: Author,
  node: string,
  tenantAdminOnly: boolean,
  peopleById: ReadonlyMap<string, PersonInfo>,
): boolean {
  if (author.kind !== "person") return false;
  const person = peopleById.get(author.id);
  if (person?.kind === "agent") return false;
  if (author.viaReports || isTenantAdmin(person)) return true;
  return !tenantAdminOnly && isNodeAdmin(person, node);
}

const KGI_FIELDS = [
  "scope",
  "name",
  "unit",
  "direction",
  "target",
  "period",
  "deadline",
  "aggregation",
  "timeZone",
  "measurementMethod",
  "scriptToolVersion",
  "marketplaceVersion",
  "successorId",
  "ownerId",
  "paceThreshold",
  "status",
] as const;

/** Whether every field of the KGI was set by someone who may set it (d7). */
export function isAuthorizedKgi(
  record: RecordEntry<KgiData>,
  defaultNode: string | null,
  peopleById: ReadonlyMap<string, PersonInfo>,
): boolean {
  const tenant = record.data.scope === "tenant";
  if (tenant && record.node !== defaultNode) return false;
  return fieldAuthors(record.versions, KGI_FIELDS).every((author) =>
    hadAuthority(author, record.node, tenant, peopleById),
  );
}

/**
 * A KGI as it was when it was ended, or the Record itself when it never was.
 * Ending is final (d21), so no later version changes or reopens it.
 */
export function finalKgi(
  record: RecordEntry<KgiData>,
  defaultNode: string | null,
  peopleById: ReadonlyMap<string, PersonInfo>,
): RecordEntry<KgiData> {
  for (let i = record.versions.length - 1; i >= 0; i -= 1) {
    const row = record.versions[i];
    if (row.data.status !== "ended" || recordProblem("kgi", row.data)) continue;
    const ended: RecordEntry<KgiData> = {
      ...record,
      version: row.version,
      data: row.data as unknown as KgiData,
      updatedAt: row.changedAt,
      versions: record.versions.slice(i),
    };
    if (isAuthorizedKgi(ended, defaultNode, peopleById)) return ended;
  }
  return record;
}

const MEASUREMENT_FIELDS = [
  "indicatorId",
  "value",
  "status",
  "measuredAt",
] as const;

/** Who wrote the number and tied it to its indicator (d10). */
export function measurementWriter(
  record: RecordEntry<MeasurementData>,
  peopleById: ReadonlyMap<string, PersonInfo>,
): WriterKind {
  const authors = fieldAuthors(record.versions, MEASUREMENT_FIELDS);
  if (authors.some((author) => author.kind === "unknown")) return "unknown";
  if (
    record.data.sourceKind === "model" ||
    authors.some(
      (author) =>
        author.kind === "model" ||
        (author.kind === "person" &&
          peopleById.get(author.id)?.kind === "agent"),
    )
  ) {
    return "model";
  }
  return fieldAuthor(record.versions, "value").kind;
}

/** Whether the indicator, as it stood at `at`, said that `tool` measures it. */
function namedTool(
  versions: readonly RecordVersionRow[],
  kind: "kgi" | "kpi",
  tool: string | null,
  at: string,
): boolean {
  const start = versions.findIndex(
    (row) => Date.parse(row.changedAt) <= Date.parse(at),
  );
  if (tool === null || start < 0) return false;
  const known = versions.slice(start);
  return (["scriptToolVersion", "marketplaceVersion"] as const).some(
    (field) =>
      known[0].data[field] === tool &&
      (kind === "kpi" || fieldAuthor(known, field).viaReports),
  );
}

/**
 * Whether a value counts: every part of it was written by a person, or by a
 * Script tool that the indicator named at the time (d10, d13). Any other tool
 * could be a model passing its own number through a script. A KGI's tools are
 * named through Reports, which checks authority; a KPI is anyone's proposal,
 * and naming another tool lapses its Certification.
 */
export function countsFor(
  indicator: { versions: readonly RecordVersionRow[] },
  kind: "kgi" | "kpi",
  measurement: RecordEntry<MeasurementData>,
  peopleById: ReadonlyMap<string, PersonInfo>,
): boolean {
  const writer = measurementWriter(measurement, peopleById);
  if (writer !== "script_tool" && writer !== "person") return false;
  return fieldAuthors(measurement.versions, MEASUREMENT_FIELDS).every(
    (author) =>
      author.kind === "person" ||
      namedTool(
        indicator.versions,
        kind,
        author.scriptToolVersion,
        author.changedAt,
      ),
  );
}

export function canAdministerKgi(
  kgi: { node: string; scope: "tenant" | "node" },
  viewer: ViewerContext,
): boolean {
  return (
    viewer.isTenantAdmin ||
    (kgi.scope === "node" && viewer.administeredNodes.includes(kgi.node))
  );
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

/** Whether values add up over the period, so that a share of them is expected by now. */
export function accumulates(aggregation: IndicatorAggregation): boolean {
  return aggregation === "sum" || aggregation === "count";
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
  lifecycle?: KgiLifecycle;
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
      reason: params.lifecycle,
    };
  }
  if (params.target === null || params.current === null) {
    return {
      status: "not_applicable",
      expected: null,
      elapsedShare: null,
      deltaRatio: null,
      threshold,
      reason: "no_value",
    };
  }
  if (params.period === "cumulative" && !params.deadline) {
    return {
      status: "not_applicable",
      expected: null,
      elapsedShare: null,
      deltaRatio: null,
      threshold,
      reason: "no_deadline",
    };
  }

  // A latest value and an average do not add up over the period, so they compare
  // directly against the target (no elapsed-share scaling).
  if (!accumulates(params.aggregation)) {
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
      reason: "invalid_period",
    };
  }

  const rawShare =
    (params.now.getTime() - bounds.start.getTime()) /
    (bounds.end.getTime() - bounds.start.getTime());
  const elapsedShare = Math.min(1, Math.max(0, rawShare));
  const expected = params.target * elapsedShare;

  if (expected === 0) {
    const behind = params.direction === "higher_is_better";
    const worse = behind ? params.current < 0 : params.current > 0;
    return {
      status: worse ? (behind ? "behind_pace" : "over_pace") : "on_track",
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

interface IndicatorRef {
  id: string;
  node: string;
  createdAt: string;
  data: IndicatorData;
  versions: readonly RecordVersionRow[];
}

function indicatorTimeZone(data: IndicatorData, fallback: string): string {
  return data.timeZone?.trim() || fallback;
}

function inPeriod(
  indicator: IndicatorRef,
  timeZone: string,
  now: Date,
  measuredAt: string,
): boolean {
  const bounds = resolvePeriodBounds(
    indicator.data.period,
    now,
    indicator.data.deadline,
    indicator.createdAt,
    timeZone,
  );
  if (!bounds.start || !bounds.end) return true;
  const at = Date.parse(measuredAt);
  return (
    at >= bounds.start.getTime() &&
    (indicator.data.period === "cumulative"
      ? at <= bounds.end.getTime()
      : at < bounds.end.getTime())
  );
}

/** A measurement belongs to an indicator only inside that indicator's Node. */
function measures(
  measurement: RecordEntry<MeasurementData>,
  indicator: { id: string; node: string },
): boolean {
  return (
    measurement.node === indicator.node &&
    measurement.data.indicatorId === indicator.id
  );
}

/** The indicator's measurements in the period of `now`, or of `previous`. */
export function measurementsInPeriods(
  indicator: IndicatorRef,
  measurements: readonly RecordEntry<MeasurementData>[],
  fallbackTimeZone: string,
  moments: readonly Date[],
): RecordEntry<MeasurementData>[] {
  const timeZone = indicatorTimeZone(indicator.data, fallbackTimeZone);
  return measurements.filter(
    (m) =>
      measures(m, indicator) &&
      moments.some((now) =>
        inPeriod(indicator, timeZone, now, m.data.measuredAt),
      ),
  );
}

export function aggregateMeasurements(params: {
  indicator: IndicatorRef;
  kind: "kgi" | "kpi";
  timeZone: string;
  now: Date;
  measurements: readonly RecordEntry<MeasurementData>[];
  peopleById: ReadonlyMap<string, PersonInfo>;
}): MeasurementAggregation {
  const { indicator, kind, timeZone, now, peopleById } = params;
  const result: MeasurementAggregation = {
    currentValue: null,
    sampleCount: 0,
    excludedModelCount: 0,
    excludedToolCount: 0,
    selfReportedCount: 0,
    lastGoodValue: null,
    lastGoodAt: null,
    latestFailedAt: null,
    latestFailedError: null,
  };
  const matching = params.measurements
    .filter(
      (m) =>
        measures(m, indicator) &&
        Date.parse(m.data.measuredAt) <= now.getTime(),
    )
    .sort(
      (a, b) =>
        compareIsoTimestamps(a.data.measuredAt, b.data.measuredAt) ||
        a.id.localeCompare(b.id),
    );

  const values: number[] = [];
  for (const entry of matching) {
    const trusted = countsFor(indicator, kind, entry, peopleById);
    if (entry.data.status === "failed") {
      if (kind === "kgi" && !trusted) continue;
      result.latestFailedAt = entry.data.measuredAt;
      result.latestFailedError = entry.data.error || "measurement failed";
      continue;
    }
    if (typeof entry.data.value !== "number") continue;
    if (!trusted) {
      if (kind === "kgi") {
        const writer = measurementWriter(entry, peopleById);
        if (writer === "model" || writer === "unknown") {
          result.excludedModelCount += 1;
        } else {
          result.excludedToolCount += 1;
        }
        continue;
      }
      result.selfReportedCount += 1;
    }
    result.lastGoodValue = entry.data.value;
    result.lastGoodAt = entry.data.measuredAt;
    // A later success ends the failure.
    result.latestFailedAt = null;
    result.latestFailedError = null;
    if (inPeriod(indicator, timeZone, now, entry.data.measuredAt)) {
      values.push(entry.data.value);
    }
  }

  result.sampleCount = values.length;
  if (values.length > 0) {
    const sum = values.reduce((total, value) => total + value, 0);
    switch (indicator.data.aggregation) {
      case "sum":
        result.currentValue = roundMetric(sum);
        break;
      case "count":
        result.currentValue = values.length;
        break;
      case "latest":
        result.currentValue = roundMetric(values[values.length - 1]);
        break;
      case "average":
        result.currentValue = roundMetric(sum / values.length);
        break;
    }
  }
  return result;
}

const MEANING_FIELDS = [
  "unit",
  "direction",
  "period",
  "aggregation",
  "kgiId",
] as const;

function uncertified(
  reason: CertificationReason | null = null,
): CertificationEvaluation {
  return {
    state: "uncertified",
    certifiedVersion: null,
    marketplaceVersion: null,
    reason,
    certifierLeft: false,
    certifiedBy: null,
    certifiedAt: null,
  };
}

/**
 * What the newest valid Certification says about an indicator (d9).
 *
 * It names a Record Version. The label lapses for good once any later version
 * changes the meaning or the measurement: changing it back does not revive it,
 * and what the Certification itself claims it certified is never consulted.
 */
export function evaluateCertification(params: {
  kind: "kgi" | "kpi";
  target: RecordEntry<KgiData> | RecordEntry<KpiData>;
  certifications: readonly RecordEntry<CertificationData>[];
  measurements: readonly RecordEntry<MeasurementData>[];
  peopleById: ReadonlyMap<string, PersonInfo>;
}): CertificationEvaluation {
  const { kind, target, peopleById } = params;
  const tenantAdminOnly =
    kind === "kgi" && (target.data as KgiData).scope === "tenant";
  const idField = kind === "kgi" ? "kgiId" : "kpiId";

  const naming = params.certifications.filter(
    (c) =>
      c.node === target.node &&
      c.data.targetKind === kind &&
      c.data[idField] === target.id &&
      c.data.certifiedVersion <= target.version,
  );
  const [newest] = naming
    .filter((c) =>
      fieldAuthors(c.versions, [
        "targetKind",
        idField,
        "certifiedVersion",
      ]).every((author) =>
        hadAuthority(author, target.node, tenantAdminOnly, peopleById),
      ),
    )
    .sort(
      (a, b) =>
        b.data.certifiedVersion - a.data.certifiedVersion ||
        compareIsoTimestamps(b.createdAt, a.createdAt),
    );

  const marketplace =
    kind === "kgi"
      ? marketplaceCertification(
          target as RecordEntry<KgiData>,
          params.measurements,
          tenantAdminOnly,
          peopleById,
        )
      : null;

  const useMarketplace =
    marketplace !== null &&
    marketplace.certifiedVersion !== null &&
    (!newest ||
      marketplace.certifiedVersion > newest.data.certifiedVersion ||
      (marketplace.certifiedVersion === newest.data.certifiedVersion &&
        compareIsoTimestamps(marketplace.certifiedAt ?? "", newest.createdAt) >
          0));

  if (!newest && !useMarketplace) {
    if (marketplace) return marketplace;
    return uncertified(
      naming.length > 0 ? { code: "authority_unknown" } : null,
    );
  }

  const certifiedVersion = useMarketplace
    ? (marketplace.certifiedVersion as number)
    : newest.data.certifiedVersion;
  const baseline = historyAt(target.versions, certifiedVersion)?.[0];
  const later = versionsAfter(target.versions, certifiedVersion);
  if (!baseline || !later) {
    return uncertified({ code: "history_gone", version: certifiedVersion });
  }

  const certifierId = useMarketplace
    ? (marketplace.certifiedBy as string)
    : fieldAuthor(newest.versions, "certifiedVersion").id;
  const common = {
    certifiedVersion,
    marketplaceVersion: useMarketplace ? marketplace.marketplaceVersion : null,
    certifierLeft: hasLeftNode(certifierId, target.node, peopleById),
    certifiedBy: certifierId,
    certifiedAt: useMarketplace
      ? (marketplace.certifiedAt as string)
      : newest.data.certifiedAt,
  };

  const meaning = new Set<string>();
  const measurement = new Set<string>();
  let marketplaceVersion = baseline.data.marketplaceVersion ?? null;
  for (const row of later) {
    for (const field of MEANING_FIELDS) {
      if ((row.data[field] ?? null) !== (baseline.data[field] ?? null)) {
        meaning.add(field);
      }
    }
    for (const field of ["measurementMethod", "scriptToolVersion"]) {
      if ((row.data[field] ?? null) !== (baseline.data[field] ?? null)) {
        measurement.add(field);
      }
    }
    const next = row.data.marketplaceVersion ?? null;
    if (next !== marketplaceVersion) {
      // Version Carry-over is an administrator's word, not any writer's.
      const history = historyAt(target.versions, row.version) ?? [];
      const carried =
        row.data.marketplaceCarryOver === true &&
        fieldAuthors(history, [
          "marketplaceVersion",
          "marketplaceCarryOver",
        ]).every((author) =>
          hadAuthority(author, target.node, tenantAdminOnly, peopleById),
        );
      if (!carried) measurement.add("marketplaceVersion");
      marketplaceVersion = next;
    }
  }

  return meaning.size + measurement.size > 0
    ? {
        ...common,
        state: "invalidated",
        reason: {
          code: "changed",
          meaning: [...meaning],
          measurement: [...measurement],
        },
      }
    : { ...common, state: "certified", reason: null };
}

/**
 * Choosing a Marketplace measurement certifies the KGI's measurement (d13).
 * The method's name proves nothing: the pinned version must have been chosen
 * with authority, and that same version must have written a measurement here.
 */
function marketplaceCertification(
  kgi: RecordEntry<KgiData>,
  measurements: readonly RecordEntry<MeasurementData>[],
  tenantAdminOnly: boolean,
  peopleById: ReadonlyMap<string, PersonInfo>,
): CertificationEvaluation | null {
  if (kgi.data.measurementMethod !== "marketplace_measurement") return null;
  const pinned = kgi.data.marketplaceVersion?.trim();
  if (!pinned) {
    return uncertified({ code: "no_marketplace_version" });
  }
  const chosen = fieldAuthor(kgi.versions, "marketplaceVersion");
  if (!hadAuthority(chosen, kgi.node, tenantAdminOnly, peopleById)) return null;
  const ran = measurements.some((m) => {
    if (!measures(m, kgi)) return false;
    const value = fieldAuthor(m.versions, "value");
    return value.kind === "script_tool" && value.scriptToolVersion === pinned;
  });
  if (!ran) {
    return uncertified({ code: "marketplace_not_measured", pin: pinned });
  }
  return {
    state: "certified",
    certifiedVersion: chosen.version,
    marketplaceVersion: pinned,
    reason: null,
    certifierLeft: hasLeftNode(chosen.id, kgi.node, peopleById),
    certifiedBy: chosen.id,
    certifiedAt: chosen.changedAt,
  };
}

export type LimitScope = LimitWarning["scope"];

/** Counts what a limit covers: authorized KGIs and KPIs not yet ended. */
export function countForLimit(
  scope: LimitScope,
  targetId: string,
  kgis: readonly EvaluatedKgi[],
  kpis: readonly RecordEntry<KpiData>[],
): number {
  switch (scope) {
    case "tenant_kgi":
      return kgis.filter((k) => k.scope === "tenant" && k.lifecycle !== "ended")
        .length;
    case "node_kgi":
      return kgis.filter(
        (k) =>
          k.scope === "node" && k.node === targetId && k.lifecycle !== "ended",
      ).length;
    case "duty_kpi":
      return kpis.filter(
        (k) => k.data.dutyId === targetId && k.data.status !== "ended",
      ).length;
  }
}

function collectLimitWarnings(
  limits: IndicatorLimits,
  kgis: readonly EvaluatedKgi[],
  kpis: readonly RecordEntry<KpiData>[],
  dutyName: (id: string) => string,
): LimitWarning[] {
  const checks: Array<[LimitScope, string, string | null]> = [
    ["tenant_kgi", "tenant", null],
    ...[...new Set(kgis.map((k) => k.node))].map(
      (node): [LimitScope, string, string] => ["node_kgi", node, node],
    ),
    ...[...new Set(kpis.map((k) => k.data.dutyId))].map(
      (id): [LimitScope, string, string] => ["duty_kpi", id, dutyName(id)],
    ),
  ];
  return checks.flatMap(([scope, targetId, name]) => {
    const limit = limits[scope];
    const currentCount = countForLimit(scope, targetId, kgis, kpis);
    return currentCount > limit
      ? [
          {
            scope,
            targetId,
            currentCount,
            limit,
            name,
          },
        ]
      : [];
  });
}

function round2(value: number): number {
  return Math.round(value * 1e6) / 1e6;
}

/** Spend from the start of `at`'s month in the viewer's zone up to `at`. */
function spendUpTo(
  entries: readonly SpendEntry[],
  at: Date,
  timeZone: string,
  includeOpen: boolean,
): {
  total: number;
  byDuty: Map<string, number>;
  unpriced: number;
  hasOpen: boolean;
  openDuties: Set<string>;
} {
  const start = monthStart(at, timeZone).getTime();
  const byDuty = new Map<string, number>();
  const openDuties = new Set<string>();
  let hasOpen = false;
  let total = 0;
  let unpriced = 0;
  for (const entry of entries) {
    if (entry.endedAt === null) {
      if (!includeOpen) {
        if (entry.amount !== 0) {
          hasOpen = true;
          if (entry.dutyId !== null) openDuties.add(entry.dutyId);
        }
        continue;
      }
    } else {
      const ended = Date.parse(entry.endedAt);
      if (ended < start || ended > at.getTime()) continue;
    }
    total += entry.amount;
    unpriced += entry.unpricedCalls;
    if (entry.dutyId !== null) {
      byDuty.set(entry.dutyId, (byDuty.get(entry.dutyId) ?? 0) + entry.amount);
    }
  }
  return { total, byDuty, unpriced, hasOpen, openDuties };
}

export function monthStart(at: Date, timeZone: string): Date {
  return resolvePeriodBounds("month", at, null, null, timeZone).start as Date;
}

function difference(now: number | null, before: number | null): number | null {
  return now === null || before === null ? null : roundMetric(now - before);
}

/**
 * One row per Card: a Card that waits for the viewer for two reasons is still
 * one item of the Kanban's "your turn" column.
 */
function pendingCards(
  decisions: readonly DecisionItem[],
  tasks: readonly TaskItem[],
): DecisionItem[] {
  const byCard = new Map<string, DecisionItem>();
  const others: DecisionItem[] = [];
  for (const decision of decisions) {
    if (!decision.cardId) {
      others.push(decision);
      continue;
    }
    const seen = byCard.get(decision.cardId);
    if (!seen) {
      byCard.set(decision.cardId, { ...decision });
      continue;
    }
    if (!seen.kind.split(", ").includes(decision.kind)) {
      seen.kind = `${seen.kind}, ${decision.kind}`;
    }
    seen.waitedSeconds = Math.max(
      seen.waitedSeconds ?? 0,
      decision.waitedSeconds ?? 0,
    );
  }
  for (const task of tasks) {
    const seen = byCard.get(task.cardId);
    if (seen) {
      seen.title = task.cardTitle;
    } else if (task.column === "your_turn") {
      byCard.set(task.cardId, {
        id: `card:${task.cardId}`,
        kind: "your_turn",
        title: task.cardTitle,
        cardId: task.cardId,
        node: task.node,
        waitedSeconds: null,
        link: null,
      });
    }
  }
  return [...byCard.values(), ...others].sort(
    (a, b) =>
      (b.waitedSeconds ?? 0) - (a.waitedSeconds ?? 0) ||
      a.id.localeCompare(b.id),
  );
}

/** Aidash keeps a deleted Record this long, then nothing tells that it was. */
const DELETED_RECORD_DAYS = 30;

/**
 * `record` as it stood at `moment`: null when it was not written yet or was
 * deleted, and "unknown" when Aidash no longer keeps its version of then.
 */
function asOf<T>(
  record: RecordEntry<T>,
  moment: Date,
): RecordEntry<T> | "unknown" | null {
  const by = (at: string) => Date.parse(at) <= moment.getTime();
  if (!by(record.createdAt)) return null;
  const versions = record.versions.filter((v) => by(v.changedAt));
  if (versions.length === 0) return "unknown";
  const [latest] = versions;
  if (latest.changeKind === "deleted") return null;
  return {
    ...record,
    version: latest.version,
    data: latest.data as T,
    updatedAt: latest.changedAt,
    versions,
  };
}

/** What makes two values of one indicator comparable. */
const COMPARABLE_FIELDS = [
  "unit",
  "direction",
  "period",
  "aggregation",
  "timeZone",
  "deadline",
] as const;

/**
 * What the Report of `previousAt` showed for `indicator`, or null when that is
 * not known or meant something else: a number made up from today's definition or
 * today's values would show a change that never was.
 */
function previousValueOf(
  indicator: RecordEntry<KgiData> | RecordEntry<KpiData>,
  previousAt: Date,
  measurements: readonly RecordEntry<MeasurementData>[],
  aggregate: (
    indicator: RecordEntry<KgiData | KpiData>,
    measurements: readonly RecordEntry<MeasurementData>[],
  ) => number | null,
): number | null {
  const then = asOf<KgiData | KpiData>(indicator, previousAt);
  if (
    then === null ||
    then === "unknown" ||
    COMPARABLE_FIELDS.some(
      (field) => (then.data[field] ?? null) !== (indicator.data[field] ?? null),
    )
  ) {
    return null;
  }
  const known: RecordEntry<MeasurementData>[] = [];
  for (const measurement of measurements) {
    const concerns = [
      measurement.data,
      ...measurement.versions.map((v) => v.data),
    ].some((data) => data.indicatorId === indicator.id);
    if (!concerns) continue;
    const at = asOf(measurement, previousAt);
    if (at === null) continue;
    if (at === "unknown") return null;
    if (!isMeasurement({ ...at.data })) continue;
    // Its first versions are gone, and with them who wrote the number.
    const oldest = at.versions[at.versions.length - 1];
    if (
      oldest.changeKind !== "inserted" &&
      fieldAuthors(at.versions, MEASUREMENT_FIELDS).some(
        (author) => author.kind === "unknown",
      )
    ) {
      return null;
    }
    known.push(at);
  }
  return aggregate(then, known);
}

export function buildReport(input: ReportInputs): FullReport {
  const { viewer, now } = input;
  const settings = normalizeSettings(input.settings);
  const defaultThreshold =
    settings.default_follow_rules.default_pace_threshold_ratio;
  const readable = new Set(viewer.readableNodes);
  const inView = (item: { node: string }) => readable.has(item.node);
  const peopleById = new Map(input.people.map((p) => [p.id, p]));
  const previousAt =
    input.previousReportAt && !Number.isNaN(Date.parse(input.previousReportAt))
      ? new Date(input.previousReportAt)
      : null;

  const ignoredRecords = [...(input.ignoredRecords ?? [])];
  const measurements = input.measurements.filter(inView);
  const measuredThen = [
    ...measurements,
    ...(input.goneMeasurements ?? []).filter(inView),
  ];
  // What was deleted since an older Report may be gone without a trace.
  const comparedAt =
    previousAt &&
    now.getTime() - previousAt.getTime() < DELETED_RECORD_DAYS * 86_400_000
      ? previousAt
      : null;
  const certifications = input.certifications.filter(inView);
  const duties = input.duties.filter(inView);
  const tasks = input.tasks.filter(inView);
  const dutyById = new Map(duties.map((d) => [d.id, d]));
  const dutyName = (id: string) => dutyById.get(id)?.name ?? id;
  const stoppedWork: StoppedWorkItem[] = [];

  function measureIndicator(
    kind: "kgi" | "kpi",
    record: RecordEntry<KgiData> | RecordEntry<KpiData>,
  ) {
    const timeZone = indicatorTimeZone(
      record.data,
      viewer.tenantDefaultTimeZone,
    );
    const at = (
      moment: Date,
      indicator: RecordEntry<KgiData | KpiData>,
      known: readonly RecordEntry<MeasurementData>[],
    ) =>
      aggregateMeasurements({
        indicator,
        kind,
        timeZone,
        now: moment,
        measurements: known,
        peopleById,
      });
    const current = at(now, record, measurements);
    const previousValue =
      comparedAt &&
      previousValueOf(
        record,
        comparedAt,
        measuredThen,
        (then, known) => at(comparedAt, then, known).currentValue,
      );
    return {
      timeZone,
      current,
      previousValue,
      base: {
        id: record.id,
        node: record.node,
        version: record.version,
        name: record.data.name,
        unit: record.data.unit,
        direction: record.data.direction,
        target: record.data.target ?? null,
        period: record.data.period,
        deadline: record.data.deadline ?? null,
        aggregation: record.data.aggregation,
        timeZone,
        measurementMethod: record.data.measurementMethod,
        scriptToolVersion: record.data.scriptToolVersion ?? null,
        marketplaceVersion: record.data.marketplaceVersion ?? null,
      },
    };
  }

  const kgis: EvaluatedKgi[] = [];
  const proposedKgis: EvaluatedKgi[] = [];
  const takeovers: DecisionItem[] = [];

  for (const stored of input.kgis.filter(inView)) {
    const record = finalKgi(stored, viewer.defaultNode, peopleById);
    const { timeZone, current, previousValue, base } = measureIndicator(
      "kgi",
      record,
    );
    const ownerId =
      record.data.ownerId || fieldAuthor(record.versions, "name").id;
    const successorId = record.data.successorId || null;

    if (!isAuthorizedKgi(record, viewer.defaultNode, peopleById)) {
      proposedKgis.push({
        ...base,
        scope: record.data.scope,
        authorized: false,
        lifecycle: "active",
        effectiveOwnerId: ownerId,
        previousOwnerId: null,
        successorId,
        measurementStopped: true,
        currentValue: null,
        previousValue: null,
        delta: null,
        pace: {
          status: "not_applicable",
          expected: null,
          elapsedShare: null,
          deltaRatio: null,
          threshold: defaultThreshold,
          reason: "proposed",
        },
        certification: uncertified(),
        excludedModelCount: 0,
        excludedToolCount: 0,
        lastGoodValue: null,
        lastGoodAt: null,
        latestFailedAt: null,
        latestFailedError: null,
      });
      continue;
    }

    let lifecycle: KgiLifecycle = "active";
    let effectiveOwnerId = ownerId;
    let previousOwnerId: string | null = null;
    if (record.data.status === "ended") {
      lifecycle = "ended";
    } else if (hasLeftNode(ownerId, record.node, peopleById)) {
      if (successorId && !hasLeftNode(successorId, record.node, peopleById)) {
        lifecycle = "taken_over";
        effectiveOwnerId = successorId;
        previousOwnerId = ownerId;
      } else {
        lifecycle = "awaiting_takeover";
      }
    }

    const kgi: EvaluatedKgi = {
      ...base,
      scope: record.data.scope,
      authorized: true,
      lifecycle,
      effectiveOwnerId,
      previousOwnerId,
      successorId,
      measurementStopped:
        lifecycle === "ended" || lifecycle === "awaiting_takeover",
      currentValue: current.currentValue,
      previousValue,
      delta: difference(current.currentValue, previousValue),
      pace: evaluatePace({
        target: record.data.target ?? null,
        current: current.currentValue,
        direction: record.data.direction,
        period: record.data.period,
        aggregation: record.data.aggregation,
        deadline: record.data.deadline,
        createdAt: record.createdAt,
        timeZone,
        now,
        threshold: record.data.paceThreshold ?? defaultThreshold,
        lifecycle,
      }),
      certification: evaluateCertification({
        kind: "kgi",
        target: record,
        certifications,
        measurements,
        peopleById,
      }),
      excludedModelCount: current.excludedModelCount,
      excludedToolCount: current.excludedToolCount,
      lastGoodValue: current.lastGoodValue,
      lastGoodAt: current.lastGoodAt,
      latestFailedAt: current.latestFailedAt,
      latestFailedError: current.latestFailedError,
    };
    kgis.push(kgi);

    if (lifecycle === "awaiting_takeover" && canAdministerKgi(kgi, viewer)) {
      takeovers.push({
        id: `kgi-takeover:${kgi.id}`,
        kind: "kgi_takeover",
        title: kgi.name,
        node: kgi.node,
        // Aidash records no departure time, so none is claimed.
        waitedSeconds: null,
        link: null,
      });
    }
    if (kgi.latestFailedAt && lifecycle !== "ended") {
      stoppedWork.push({
        id: `failed-measurement:${kgi.id}`,
        kind: "failed_measurement",
        title: kgi.name,
        node: kgi.node,
        error: kgi.latestFailedError,
        indicatorId: kgi.id,
        kgiId: kgi.id,
        lastGoodValue: kgi.lastGoodValue,
        lastGoodAt: kgi.lastGoodAt,
      });
    }
  }

  const kgiById = new Map(kgis.map((k) => [k.id, k]));
  /** The KGI a KPI serves: one of its own Node, or a Tenant KGI. */
  const servedKgi = (record: RecordEntry<KpiData>) => {
    const kgi = kgiById.get(record.data.kgiId);
    return kgi && (kgi.node === record.node || kgi.scope === "tenant")
      ? kgi
      : undefined;
  };

  const kpiRecords = input.kpis.filter(inView).filter((record) => {
    if (dutyById.get(record.data.dutyId)?.node === record.node) return true;
    ignoredRecords.push({
      kind: "kpi",
      id: record.id,
      node: record.node,
      reason: { code: "duty_outside_node", name: record.data.name },
    });
    return false;
  });

  const certifiedKpis: EvaluatedKpi[] = [];
  const uncertifiedKpis: EvaluatedKpi[] = [];
  const servingDuties = new Set<string>();

  for (const record of kpiRecords) {
    const parent = servedKgi(record);
    const kgiEnded = parent?.lifecycle === "ended";
    if (parent && !kgiEnded && record.data.status !== "ended") {
      servingDuties.add(record.data.dutyId);
    }
    const { current, previousValue, base } = measureIndicator("kpi", record);
    const kpi: EvaluatedKpi = {
      ...base,
      kgiId: record.data.kgiId,
      kgiName: parent?.name ?? null,
      kgiEnded,
      dutyId: record.data.dutyId,
      dutyName: dutyName(record.data.dutyId),
      currentValue: current.currentValue,
      previousValue,
      delta: difference(current.currentValue, previousValue),
      selfReported:
        current.selfReportedCount > 0 ||
        record.data.measurementMethod === "self_reported",
      agentProposed: fieldAuthor(record.versions, "name").kind === "model",
      certification: evaluateCertification({
        kind: "kpi",
        target: record,
        certifications,
        measurements,
        peopleById,
      }),
      lastGoodValue: current.lastGoodValue,
      lastGoodAt: current.lastGoodAt,
      latestFailedAt: current.latestFailedAt,
      latestFailedError: current.latestFailedError,
    };
    (kpi.certification.state === "certified"
      ? certifiedKpis
      : uncertifiedKpis
    ).push(kpi);
    if (kpi.latestFailedAt && record.data.status !== "ended") {
      stoppedWork.push({
        id: `failed-measurement:${kpi.id}`,
        kind: "failed_measurement",
        title: kpi.name,
        node: kpi.node,
        error: kpi.latestFailedError,
        indicatorId: kpi.id,
        kgiId: kpi.kgiId,
        dutyId: kpi.dutyId,
        lastGoodValue: kpi.lastGoodValue,
        lastGoodAt: kpi.lastGoodAt,
      });
    }
  }

  for (const task of tasks) {
    if (task.column !== "stuck") continue;
    stoppedWork.push({
      id: `stuck:${task.cardId}`,
      kind: "stuck_task",
      title: task.cardTitle,
      node: task.node,
      cardId: task.cardId,
      dutyId: task.dutyId ?? undefined,
    });
  }
  for (const duty of duties) {
    if (!duty.stoppedReason) continue;
    stoppedWork.push({
      id: `stopped-duty:${duty.id}`,
      kind: "stopped_duty",
      title: duty.name,
      node: duty.node,
      dutyStop: duty.stoppedReason,
      dutyId: duty.id,
    });
  }

  const currency = input.spend.currency;
  const budgets = input.spend.budgets.map((b): BudgetStatusRow => {
    if (b.standing === "hard") {
      stoppedWork.push({
        id: `hard-limit:${b.ref}`,
        kind: "hard_limit",
        title: b.label,
        node: b.node,
        spent: { amount: b.spent, hardLimit: b.hardLimit, currency },
      });
    }
    return {
      ...b,
      status:
        b.standing === "hard"
          ? "hard_limit"
          : b.standing === "soft"
            ? "soft_limit"
            : "ok",
    };
  });

  const spendNow = spendUpTo(input.spend.entries, now, viewer.timeZone, true);
  const spendBefore = previousAt
    ? spendUpTo(input.spend.entries, previousAt, viewer.timeZone, false)
    : null;
  const topDuties = [...spendNow.byDuty]
    .flatMap(([dutyId, spend]): DutySpendRow[] => {
      const duty = dutyById.get(dutyId);
      if (!duty) return [];
      return [
        {
          dutyId,
          dutyName: duty.name,
          node: duty.node,
          spend: round2(spend),
          delta:
            spendBefore && !spendBefore.openDuties.has(dutyId)
              ? round2(spend - (spendBefore.byDuty.get(dutyId) ?? 0))
              : null,
        },
      ];
    })
    .sort((a, b) => b.spend - a.spend || a.dutyName.localeCompare(b.dutyName))
    .slice(0, 5);

  const finished = tasks.filter(
    (t) => t.dutyId !== null && t.status.toLowerCase() === "completed",
  );
  const dutyFinishedTasks = duties.map((duty): DutyFinishedRow => {
    const own = finished.filter((t) => t.dutyId === duty.id);
    return {
      dutyId: duty.id,
      dutyName: duty.name,
      node: duty.node,
      finishedCount: own.length,
      delta: previousAt
        ? own.filter(
            (t) =>
              t.completedAt !== null &&
              Date.parse(t.completedAt) > previousAt.getTime(),
          ).length
        : null,
    };
  });

  const dutiesWithoutKgi = duties
    .filter((duty) => !servingDuties.has(duty.id))
    .map((duty): DutyWithoutKgiRow => {
      const own = kpiRecords.filter((k) => k.data.dutyId === duty.id);
      return {
        dutyId: duty.id,
        dutyName: duty.name,
        node: duty.node,
        reason:
          own.length === 0
            ? "no_kpi"
            : own.some((k) => servedKgi(k)?.lifecycle === "ended")
              ? "kgi_ended"
              : "kgi_proposed_or_missing",
      };
    });

  return {
    generatedAt: now.toISOString(),
    previousReportAt: previousAt?.toISOString() ?? null,
    viewer,
    settings,
    sectionOrder: REPORT_SECTION_ORDER,
    pendingDecisions: [
      ...pendingCards(
        // A decision without a Node belongs to the Tenant, not to a Node.
        input.decisions.filter((d) => d.node === null || readable.has(d.node)),
        tasks,
      ),
      ...takeovers,
    ],
    kgis,
    proposedKgis,
    certifiedKpis,
    uncertifiedKpis,
    stoppedWork,
    dutyFinishedTasks,
    goalJudgments: tasks.flatMap((t): GoalJudgmentRow[] =>
      t.goalJudgment
        ? [
            {
              taskId: t.id,
              title: t.title,
              node: t.node,
              cardId: t.cardId,
              dutyId: t.dutyId,
              judgment: t.goalJudgment,
            },
          ]
        : [],
    ),
    spend: {
      periodStart: monthStart(now, viewer.timeZone).toISOString(),
      periodTotal: round2(spendNow.total),
      delta:
        spendBefore && !spendBefore.hasOpen
          ? round2(spendNow.total - spendBefore.total)
          : null,
      unpricedCalls: spendNow.unpriced,
      currency,
      budgets,
      topDuties,
    },
    dutiesWithoutKgi,
    limitWarnings: collectLimitWarnings(
      settings.limits,
      kgis,
      kpiRecords,
      dutyName,
    ),
    ignoredRecords,
  };
}
