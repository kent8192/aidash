/**
 * Built-in Reports App Server (#1868).
 *
 * Implements the web-standard `export default { fetch(request) }` contract.
 * Placement settings are always read live from `POST /api/app`
 * (`placementSettings`), never from query parameters or browser bridge messages
 * (#1658 decision 37). All rendering is deterministic and model-free.
 */

import {
  buildReport,
  canViewerDecideKgiTakeover,
  checkLimitForCreate,
  COLLECTIONS,
  computePreviousPeriodSnapshot,
  defaultFollowTargets,
  type CertificationData,
  type CompactReportSnapshot,
  type DecisionItem,
  type Direction,
  type DutyItem,
  type EvaluatedKgi,
  type EvaluatedKpi,
  type FollowData,
  type FullReport,
  type IndicatorAggregation,
  type IndicatorPeriod,
  type KgiData,
  type KpiData,
  type MeasurementData,
  type MeasurementMethod,
  normalizeSettings,
  type PersonInfo,
  type RecordEntry,
  type ReportsPlacementSettings,
  retentionMonthsToDays,
  type SpendSummary,
  type TaskItem,
  type ViewerContext,
} from "./logic.ts";

const DEFAULT_API_URL = "http://api.aidash.internal/";
const VIEWER_TOKEN_HEADER = "x-aidash-viewer-token";
const VALID_DIRECTIONS = new Set<Direction>([
  "higher_is_better",
  "lower_is_better",
]);
const VALID_PERIODS = new Set<IndicatorPeriod>([
  "week",
  "month",
  "quarter",
  "cumulative",
]);
const VALID_AGGREGATIONS = new Set<IndicatorAggregation>([
  "sum",
  "count",
  "latest",
  "average",
]);
const VALID_METHODS = new Set<MeasurementMethod>([
  "aidash_records",
  "marketplace_measurement",
  "certified_script",
  "manual_entry",
  "self_reported",
]);

const PLACEMENT_SETTINGS_QUERY = `
  query PlacementSettings {
    placementSettings {
      placementId
      node
      name
      settings
    }
  }
`;

const REPORTS_DATA_QUERY = `
  query ReportsContext {
    settings {
      viewer {
        subject
        displayName
        timeZone
        locale
      }
      tenant {
        name
        label
        defaultTimeZone
      }
      nodes {
        name
        label
        isDefault
        defaultTimeZone
      }
      budgets {
        id
        scopeKind
        scopeRef
        period
        softLimitNanocredits
        hardLimitNanocredits
        standing
      }
    }
    people {
      members {
        subject
        displayName
        avatarUrl
        nodeRoles
        isTenantAdministrator
      }
      agents {
        node
        id
        version
        name
        description
      }
    }
    decisions(limit: 200, offset: 0) {
      items {
        id
        kind
        node
        cardThreadId
        cardNumber
        waitingSince
        waitingSeconds
        link
      }
      total
      limit
      offset
    }
    tasks(limit: 200, offset: 0) {
      items {
        id
        threadId
        node
        threadTitle
        cardNumber
        parentId
        title
        status
        kanbanColumn
        assignedAgent
        createdBy
        startedByDuty
        deadline
        createdAt
        updatedAt
      }
      total
      limit
      offset
    }
    duties(limit: 200, offset: 0) {
      items {
        id
        node
        threadId
        name
        enabled
        halt
        requester
        triggers {
          id
          kind
          fromNode
          node
          topic
          collectionName
          whileBusy
          schedule
          timeZone
          everySeconds
        }
        firings {
          id
          triggerId
          source
          occurredAt
          outcome
          taskId
          runId
        }
      }
      total
      limit
      offset
    }
    spend(limit: 200, offset: 0) {
      items {
        id
        scopeKind
        scopeRef
        period
        softLimitNanocredits
        hardLimitNanocredits
        spentNanocredits
        unpricedCalls
        standing
        windowStart
        nextReset
      }
      total
      limit
      offset
    }
  }
`;

const RECORDS_QUERY = `
  query CollectionRecords(
    $node: String!
    $collectionName: String
    $limit: Int
    $offset: Int
  ) {
    records(
      node: $node
      collectionName: $collectionName
      limit: $limit
      offset: $offset
    ) {
      records {
        id
        collectionId
        version
        data
        createdBy
        createdAt
        updatedBy
        updatedAt
        deletedAt
      }
      total
      limit
      offset
    }
  }
`;

const RECORD_VERSIONS_QUERY = `
  query RecordVersions(
    $node: String!
    $collectionName: String
    $recordId: ID!
    $limit: Int
    $offset: Int
  ) {
    recordVersions(
      node: $node
      collectionName: $collectionName
      recordId: $recordId
      limit: $limit
      offset: $offset
    ) {
      version
      provenance {
        changedBy
        changedAt
        runId
        appVersionId
        scriptToolVersion
        causeEventId
      }
    }
  }
`;

const INSERT_RECORD_MUTATION = `
  mutation InsertRecord($node: String!, $collectionName: String, $data: JSON!) {
    insertRecord(node: $node, collectionName: $collectionName, data: $data) {
      record {
        id
        collectionId
        version
        data
        createdBy
        createdAt
        updatedBy
        updatedAt
      }
      version
      changedFields
    }
  }
`;

const UPDATE_RECORD_MUTATION = `
  mutation UpdateRecord(
    $node: String!
    $collectionName: String
    $id: ID!
    $expectedVersion: Int!
    $patch: JSON!
  ) {
    updateRecord(
      node: $node
      collectionName: $collectionName
      id: $id
      expectedVersion: $expectedVersion
      patch: $patch
    ) {
      record {
        id
        collectionId
        version
        data
        createdBy
        createdAt
        updatedBy
        updatedAt
      }
      version
      changedFields
    }
  }
`;

const COLLECTION_META_QUERY = `
  query CollectionMeta($node: String!, $name: String) {
    collection(node: $node, name: $name) {
      id
      name
      retentionDays
    }
  }
`;

const UPDATE_COLLECTION_RETENTION_MUTATION = `
  mutation UpdateCollectionRetention(
    $node: String!
    $name: String
    $retentionDays: Int
  ) {
    updateCollectionRetention(
      node: $node
      name: $name
      retentionDays: $retentionDays
    ) {
      id
      name
      retentionDays
    }
  }
`;

interface GraphQLErrorItem {
  message: string;
  extensions?: {
    code?: string;
    details?: unknown;
  };
}

interface GraphQLPayload<T> {
  data?: T;
  errors?: GraphQLErrorItem[];
}

interface RawProvenance {
  changedBy?: string | null;
  changedAt?: string | null;
  runId?: string | null;
  appVersionId?: string | null;
  scriptToolVersion?: string | null;
  causeEventId?: string | null;
}

interface RawRecordVersionItem {
  version: number;
  provenance?: RawProvenance | null;
}

interface RawRecordItem {
  id: string;
  collectionId?: string;
  version: number;
  data: Record<string, unknown>;
  createdBy: string;
  createdAt: string;
  updatedBy: string;
  updatedAt: string;
  deletedAt?: string | null;
}

interface PlacementEnvelope {
  placementId?: string | null;
  node: string | null;
  name?: string;
  settings: ReportsPlacementSettings;
}

interface RawSettingsBudget {
  id: string;
  scopeKind: string;
  scopeRef: string;
  period: string;
  softLimitNanocredits?: number | null;
  hardLimitNanocredits?: number | null;
  standing: string;
}

interface RawPeopleMember {
  subject: string;
  displayName?: string | null;
  avatarUrl?: string | null;
  nodeRoles?: unknown;
  isTenantAdministrator?: boolean;
}

interface RawPeopleAgent {
  node: string;
  id: string;
  version: string;
  name?: unknown;
  description?: unknown;
}

interface RawPeopleResponse {
  members?: RawPeopleMember[];
  agents?: RawPeopleAgent[];
}

interface RawDecisionItem {
  id: string;
  kind: string;
  node?: string | null;
  cardThreadId?: string | null;
  cardNumber?: number | null;
  waitingSince: string;
  waitingSeconds: number;
  link?: string | null;
}

interface RawTaskItem {
  id: string;
  threadId: string;
  node: string;
  threadTitle: string;
  cardNumber?: number | null;
  parentId?: string | null;
  title: string;
  status: string;
  kanbanColumn?: string | null;
  assignedAgent?: string | null;
  createdBy: string;
  startedByDuty?: string | null;
  deadline?: string | null;
  createdAt: string;
  updatedAt: string;
}

interface RawDutyTriggerItem {
  id?: string | null;
  kind: string;
  fromNode?: string | null;
  node?: string | null;
  topic?: string | null;
  collectionName?: string | null;
  whileBusy?: string | null;
  schedule?: string | null;
  timeZone?: string | null;
  everySeconds?: number | null;
}

interface RawDutyFiringItem {
  id: string;
  triggerId: string;
  source: string;
  occurredAt: string;
  outcome: string;
  taskId?: string | null;
  runId?: string | null;
}

interface RawDutyItem {
  id: string;
  node: string;
  threadId: string;
  name: string;
  enabled: boolean;
  halt?: string | null;
  requester: string;
  triggers?: RawDutyTriggerItem[];
  firings?: RawDutyFiringItem[];
}

interface RawBudgetStandingItem {
  id: string;
  scopeKind: string;
  scopeRef: string;
  period: string;
  softLimitNanocredits?: number | null;
  hardLimitNanocredits?: number | null;
  spentNanocredits: number;
  unpricedCalls?: number;
  standing: string;
  windowStart: string;
  nextReset?: string | null;
}

interface TypedPageResponse<T> {
  items?: T[];
  total?: number;
  limit?: number;
  offset?: number;
}

interface ReportsDataResponse {
  settings: {
    viewer: {
      subject: string;
      displayName?: string | null;
      timeZone?: string | null;
      locale?: string | null;
    };
    tenant: {
      name: string;
      label?: string | null;
      defaultTimeZone?: string | null;
    };
    nodes: Array<{
      name: string;
      label?: string | null;
      isDefault?: boolean;
      defaultTimeZone?: string | null;
    }>;
    budgets?: RawSettingsBudget[];
  };
  people?: RawPeopleResponse;
  decisions?: TypedPageResponse<RawDecisionItem>;
  tasks?: TypedPageResponse<RawTaskItem>;
  duties?: TypedPageResponse<RawDutyItem>;
  spend?: TypedPageResponse<RawBudgetStandingItem>;
}

interface DriftedRetentionNode {
  node: string;
  currentDays: number | null;
  desiredDays: number;
}

interface CollectionMeta {
  id: string;
  name: string;
  retentionDays: number | null;
}

interface LoadedState {
  placement: PlacementEnvelope;
  viewer: ViewerContext;
  people: PersonInfo[];
  kgis: RecordEntry<KgiData>[];
  kpis: RecordEntry<KpiData>[];
  measurements: RecordEntry<MeasurementData>[];
  certifications: RecordEntry<CertificationData>[];
  follows: RecordEntry<FollowData>[];
  decisions: DecisionItem[];
  tasks: TaskItem[];
  duties: DutyItem[];
  spend: SpendSummary;
  previousSnapshot: CompactReportSnapshot | null;
  driftedRetentionNodes: DriftedRetentionNode[];
  report: FullReport;
}

class AppApiError extends Error {
  readonly code: string;
  readonly status: number;

  constructor(message: string, code: string, status: number) {
    super(message);
    this.code = code;
    this.status = status;
  }
}

export interface HandlerOptions {
  apiUrl?: string;
  fetch?: typeof globalThis.fetch;
  now?: () => Date;
}

function resolveDefaultApiUrl(): string {
  try {
    const env = Deno.env.get("AIDASH_API_URL");
    if (env && env.trim().length > 0) {
      return env.endsWith("/") ? env : `${env}/`;
    }
  } catch {
    // Hardened App Pod launches Deno without --allow-env; fall back to fixed host.
  }
  return DEFAULT_API_URL;
}

function normalizeBaseUrl(raw: string): string {
  return raw.endsWith("/") ? raw : `${raw}/`;
}

export function escapeHtml(value: unknown): string {
  const str = value === null || value === undefined ? "" : String(value);
  return str
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

function sanitizeMessage(message: string, viewerToken: string): string {
  if (!viewerToken) return message;
  return message.replaceAll(viewerToken, "[redacted]");
}

function htmlResponse(
  body: string,
  status = 200,
  extraHeaders?: Record<string, string>,
): Response {
  const headers = new Headers({
    "content-type": "text/html; charset=utf-8",
    "cache-control": "private, no-store",
    "x-content-type-options": "nosniff",
  });
  if (extraHeaders) {
    for (const [k, v] of Object.entries(extraHeaders)) {
      headers.set(k, v);
    }
  }
  return new Response(body, { status, headers });
}

function statusForErrorCode(code: string): number {
  switch (code) {
    case "UNAUTHORIZED":
      return 401;
    case "FORBIDDEN":
      return 403;
    case "NOT_FOUND":
      return 404;
    case "VERSION_CONFLICT":
      return 409;
    case "INVALID":
    case "LIMIT_EXCEEDED":
      return 422;
    default:
      return 502;
  }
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

function effectiveTimeZone(viewer: ViewerContext): string {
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

function formatDuration(seconds: number): string {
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

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

const NANOCREDITS_PER_CREDIT = 1e9;

function parseNodeRoles(raw: unknown): Record<string, string> {
  let value = raw;
  if (typeof value === "string") {
    try {
      value = JSON.parse(value);
    } catch {
      return {};
    }
  }
  if (!isPlainObject(value)) return {};
  const roles: Record<string, string> = {};
  for (const [node, role] of Object.entries(value)) {
    if (typeof role === "string" && role.trim()) {
      roles[node] = role.trim();
    }
  }
  return roles;
}

function extractLocalizedText(
  value: unknown,
  locale: string,
  fallback: string,
): string {
  if (typeof value === "string" && value.trim()) {
    return value.trim();
  }
  if (isPlainObject(value)) {
    const baseLocale = locale.split("-")[0];
    const candidates = [locale, baseLocale, "en"];
    for (const key of candidates) {
      if (!key) continue;
      const entry = value[key];
      if (typeof entry === "string" && entry.trim()) {
        return entry.trim();
      }
    }
    for (const entry of Object.values(value)) {
      if (typeof entry === "string" && entry.trim()) {
        return entry.trim();
      }
    }
  }
  return fallback;
}

function nanocreditsToCredits(raw: number | null | undefined): number {
  if (typeof raw !== "number" || !Number.isFinite(raw)) return 0;
  return raw / NANOCREDITS_PER_CREDIT;
}

function optionalNanocreditsToCredits(
  raw: number | null | undefined,
): number | null {
  if (typeof raw !== "number" || !Number.isFinite(raw)) return null;
  return raw / NANOCREDITS_PER_CREDIT;
}

function mapStanding(raw: string): "under" | "soft" | "hard" {
  if (raw === "hard") return "hard";
  if (raw === "soft") return "soft";
  return "under";
}

function mapDutyHalt(
  halt: string | null | undefined,
): DutyItem["stoppedReason"] {
  if (halt === "requester_left") return "requester_left";
  if (halt === "hard_limit") return "hard_limit";
  if (halt === "failures") return "repeated_trigger_failure";
  return null;
}

function adaptPeople(
  raw: RawPeopleResponse | undefined,
  locale: string,
): PersonInfo[] {
  const people: PersonInfo[] = [];
  const seen = new Set<string>();
  for (const member of raw?.members ?? []) {
    if (!member.subject || seen.has(member.subject)) continue;
    seen.add(member.subject);
    people.push({
      id: member.subject,
      displayName: member.displayName?.trim() || member.subject,
      kind: "member",
      isTenantAdmin: Boolean(member.isTenantAdministrator),
      nodeRoles: parseNodeRoles(member.nodeRoles),
      left: false,
    });
  }
  for (const agent of raw?.agents ?? []) {
    if (!agent.id || seen.has(agent.id)) continue;
    seen.add(agent.id);
    people.push({
      id: agent.id,
      displayName: extractLocalizedText(agent.name, locale, agent.id),
      kind: "agent",
      isTenantAdmin: false,
      nodeRoles: {},
    });
  }
  return people;
}

function adaptDecisions(
  items: RawDecisionItem[],
  defaultNode: string,
): DecisionItem[] {
  return items.map((item) => ({
    id: item.id,
    kind: item.kind,
    title:
      typeof item.cardNumber === "number"
        ? `${item.kind} #${item.cardNumber}`
        : undefined,
    cardId: item.cardThreadId ?? null,
    node: item.node?.trim() || defaultNode,
    waitedSeconds: Number.isFinite(item.waitingSeconds)
      ? item.waitingSeconds
      : 0,
    link: item.link ?? null,
  }));
}

function adaptTasks(items: RawTaskItem[]): TaskItem[] {
  return items.map((item) => {
    const column = item.kanbanColumn ?? "";
    return {
      id: item.id,
      title: item.title,
      node: item.node,
      cardId: item.threadId,
      dutyId: item.startedByDuty ?? null,
      status: item.status,
      column,
      goalJudgment: null,
      assignedAgent: item.assignedAgent ?? null,
      deadline: item.deadline ?? null,
      completedAt:
        item.status.toUpperCase() === "COMPLETED" ? item.updatedAt : null,
      stuck: column.toLowerCase() === "stuck",
      stuckReason: null,
    };
  });
}

function adaptDuties(
  items: RawDutyItem[],
  rawTasks: RawTaskItem[],
  spendItems: RawBudgetStandingItem[],
): DutyItem[] {
  const finishedByDuty = new Map<string, number>();
  for (const task of rawTasks) {
    if (task.startedByDuty && task.status.toUpperCase() === "COMPLETED") {
      finishedByDuty.set(
        task.startedByDuty,
        (finishedByDuty.get(task.startedByDuty) ?? 0) + 1,
      );
    }
  }
  const spendByDuty = new Map<string, number>();
  for (const budget of spendItems) {
    if (budget.scopeKind !== "duty") continue;
    const credits = nanocreditsToCredits(budget.spentNanocredits);
    const prev = spendByDuty.get(budget.scopeRef);
    spendByDuty.set(
      budget.scopeRef,
      prev === undefined ? credits : Math.max(prev, credits),
    );
  }
  return items.map((item) => ({
    id: item.id,
    name: item.name,
    node: item.node,
    requesterId: item.requester,
    enabled: Boolean(item.enabled),
    stoppedReason: mapDutyHalt(item.halt),
    finishedTasksCount: finishedByDuty.get(item.id) ?? 0,
    spend: spendByDuty.get(item.id),
  }));
}

function computePeriodTotal(items: RawBudgetStandingItem[]): number {
  for (const tier of ["tenant", "node", "duty", "person"] as const) {
    const maxByRef = new Map<string, number>();
    for (const item of items) {
      if (item.scopeKind !== tier) continue;
      const credits = nanocreditsToCredits(item.spentNanocredits);
      const prev = maxByRef.get(item.scopeRef);
      maxByRef.set(
        item.scopeRef,
        prev === undefined ? credits : Math.max(prev, credits),
      );
    }
    if (maxByRef.size > 0) {
      let total = 0;
      for (const v of maxByRef.values()) total += v;
      return total;
    }
  }
  return 0;
}

function adaptSpend(
  items: RawBudgetStandingItem[],
  tenantLabel: string,
  duties: DutyItem[],
  people: PersonInfo[],
): SpendSummary {
  const dutyById = new Map(duties.map((d) => [d.id, d]));
  const personById = new Map(people.map((p) => [p.id, p]));
  return {
    periodTotal: computePeriodTotal(items),
    currency: "USD",
    budgets: items.map((item) => {
      const scope =
        item.scopeKind === "tenant"
          ? "tenant"
          : item.scopeKind === "node"
            ? "node"
            : item.scopeKind === "duty"
              ? "duty"
              : "self";
      const softLimit = optionalNanocreditsToCredits(item.softLimitNanocredits);
      const hardLimit = optionalNanocreditsToCredits(item.hardLimitNanocredits);
      const label =
        scope === "tenant"
          ? tenantLabel || item.scopeRef
          : scope === "duty"
            ? (dutyById.get(item.scopeRef)?.name ?? item.scopeRef)
            : scope === "self"
              ? (personById.get(item.scopeRef)?.displayName ?? item.scopeRef)
              : item.scopeRef;
      const node =
        scope === "node"
          ? item.scopeRef
          : scope === "duty"
            ? (dutyById.get(item.scopeRef)?.node ?? null)
            : null;
      return {
        scope,
        label,
        node,
        dutyId: scope === "duty" ? item.scopeRef : null,
        spent: nanocreditsToCredits(item.spentNanocredits),
        limit: hardLimit ?? softLimit,
        softLimit,
        hardLimit,
        standing: mapStanding(item.standing),
      };
    }),
  };
}

function toRecordEntry<T>(
  node: string,
  raw: RawRecordItem,
  latestProvenance?: RawProvenance | null,
  provenanceQueried = false,
): RecordEntry<T> {
  const dataObj = isPlainObject(raw.data) ? raw.data : {};
  const hasServerProvenance =
    latestProvenance !== undefined && latestProvenance !== null;
  const serverChangedBy =
    typeof latestProvenance?.changedBy === "string" &&
    latestProvenance.changedBy.trim()
      ? latestProvenance.changedBy.trim()
      : null;
  const serverRunId =
    typeof latestProvenance?.runId === "string" && latestProvenance.runId.trim()
      ? latestProvenance.runId.trim()
      : null;
  const serverScriptVersion =
    typeof latestProvenance?.scriptToolVersion === "string" &&
    latestProvenance.scriptToolVersion.trim()
      ? latestProvenance.scriptToolVersion.trim()
      : null;

  const dataClaimsModel =
    dataObj.source_kind === "model" || dataObj.sourceKind === "model";

  // Never trust data.source_kind / data.script_tool_version to upgrade provenance.
  let writerKind: "script_tool" | "model" | "unknown" | undefined;
  if (hasServerProvenance) {
    if (serverRunId && !serverScriptVersion) {
      writerKind = "model";
    } else if (dataClaimsModel) {
      writerKind = "model";
    } else if (serverScriptVersion) {
      writerKind = "script_tool";
    } else {
      writerKind = undefined;
    }
  } else if (provenanceQueried) {
    // Fail closed when recordVersions lacks provenance (#1868 d8, d9, d10).
    writerKind = dataClaimsModel ? "model" : "unknown";
  } else {
    writerKind = dataClaimsModel ? "model" : undefined;
  }

  return {
    id: raw.id,
    node,
    version: raw.version,
    data: dataObj as unknown as T,
    createdBy: raw.createdBy,
    createdAt: raw.createdAt,
    updatedBy: raw.updatedBy,
    updatedAt: raw.updatedAt,
    provenance: {
      writerKind,
      writerId: hasServerProvenance
        ? (serverChangedBy ?? raw.createdBy)
        : raw.createdBy,
      runId: hasServerProvenance ? serverRunId : null,
      scriptToolVersion: hasServerProvenance ? serverScriptVersion : null,
    },
  };
}

function renderAlertBanner(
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

function renderKgiCard(kgi: EvaluatedKgi, viewer: ViewerContext): string {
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
      `<span class="rp-badge">taken over by ${escapeHtml(kgi.effectiveOwnerId)}</span>`,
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

  const certReason = kgi.certification.reason
    ? `<p class="rp-note">${escapeHtml(kgi.certification.reason)}</p>`
    : "";
  const failedNote = kgi.latestFailedAt
    ? `<p class="rp-note">Measurement failed at ${escapeHtml(formatInTimeZone(kgi.latestFailedAt, tz, viewer.locale))}: ${escapeHtml(kgi.latestFailedError || "failed")}. Last good: ${escapeHtml(formatNumber(kgi.lastGoodValue))} (${escapeHtml(formatInTimeZone(kgi.lastGoodAt, tz, viewer.locale))}).</p>`
    : "";

  const canTakeover =
    kgi.lifecycle === "awaiting_takeover" &&
    canViewerDecideKgiTakeover(kgi, viewer);
  const canCertify =
    kgi.scope === "tenant"
      ? viewer.isTenantAdmin
      : viewer.isTenantAdmin || viewer.administeredNodes.includes(kgi.node);

  const actions: string[] = [];
  if (kgi.lifecycle !== "ended") {
    actions.push(
      `<button type="button" class="rp-btn rp-btn-sm" hx-get="/forms/kgi/${encodeURIComponent(kgi.id)}" hx-target="#drawer-slot">Edit</button>`,
      `<button type="button" class="rp-btn rp-btn-sm" data-open-target="duty_template" data-open-id="reports.measurement" data-open-node="${escapeHtml(kgi.node)}" data-open-indicator="${escapeHtml(kgi.id)}">Measurement Duty</button>`,
      ...(canCertify
        ? [
            `<button type="button" class="rp-btn rp-btn-sm rp-btn-primary" hx-post="/kgis/${encodeURIComponent(kgi.id)}/certify" hx-target="#app-content" hx-swap="innerHTML">Certify v${escapeHtml(kgi.version)}</button>`,
          ]
        : []),
      `<button type="button" class="rp-btn rp-btn-sm" hx-post="/kgis/${encodeURIComponent(kgi.id)}/end" hx-target="#app-content" hx-swap="innerHTML">End KGI</button>`,
    );
    if (canTakeover) {
      actions.push(
        `<button type="button" class="rp-btn rp-btn-sm rp-btn-primary" hx-post="/kgis/${encodeURIComponent(kgi.id)}/takeover" hx-target="#app-content" hx-swap="innerHTML">Take over</button>`,
      );
    }
  } else {
    actions.push(
      `<span class="rp-note">Ended KGIs are never deleted or reopened.</span>`,
    );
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

function renderKpiCard(kpi: EvaluatedKpi, viewer: ViewerContext): string {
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
      ${canCertify ? `<button type="button" class="rp-btn rp-btn-sm rp-btn-primary" hx-post="/kpis/${encodeURIComponent(kpi.id)}/certify" hx-target="#app-content" hx-swap="innerHTML">Certify v${escapeHtml(kpi.version)}</button>` : ""}
    </div>
  </article>`;
}

/**
 * Pure HTML renderer for the exact 9 Report sections in #1868 decision 2 order.
 */
export function renderReportHtml(report: FullReport, bannerHtml = ""): string {
  const viewer = report.viewer;
  const tz = effectiveTimeZone(viewer);
  const warningsHtml = report.limitWarnings
    .map((w) => renderAlertBanner(w.message, "warning"))
    .join("");

  // 1. Pending decisions (never folds)
  const pendingHtml =
    report.pendingDecisions.length === 0
      ? `<p class="rp-empty">Nothing waiting on your decision right now.</p>`
      : `<div class="rp-list">${report.pendingDecisions
          .map((d) => {
            const openBtn = d.cardId
              ? `<button type="button" class="rp-btn rp-btn-sm" data-open-target="card" data-open-id="${escapeHtml(d.cardId)}" data-open-node="${escapeHtml(d.node)}">Open Card</button>`
              : d.kind === "kgi_takeover"
                ? `<a class="rp-btn rp-btn-sm" href="#kgi-${escapeHtml(d.id.replace("kgi-takeover:", ""))}">View KGI</a>`
                : "";
            return `<div class="rp-list-item">
            <div>
              <strong>${escapeHtml(d.title || d.kind)}</strong>
              <div class="rp-card-meta">
                <span>${escapeHtml(d.kind)}</span>
                <span>Node: ${escapeHtml(d.node)}</span>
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
      : `<div class="rp-grid">${report.kgis.map((k) => renderKgiCard(k, viewer)).join("")}</div>`
  }${proposedHtml}`;

  // 3. Certified KPIs (foldable, open by default)
  const certifiedKpisHtml =
    report.certifiedKpis.length === 0
      ? `<p class="rp-empty">No certified KPIs in view.</p>`
      : `<div class="rp-grid">${report.certifiedKpis.map((k) => renderKpiCard(k, viewer)).join("")}</div>`;

  // 4. Stopped or failed work (foldable, open by default)
  const stoppedHtml =
    report.stoppedWork.length === 0
      ? `<p class="rp-empty">No stopped Duties, stuck Tasks, Hard Limits, or failed measurements.</p>`
      : `<div class="rp-list">${report.stoppedWork
          .map((s) => {
            const badgeClass =
              s.kind === "hard_limit" ? "rp-badge-danger" : "rp-badge-warning";
            const action = s.cardId
              ? `<button type="button" class="rp-btn rp-btn-sm" data-open-target="card" data-open-id="${escapeHtml(s.cardId)}" data-open-node="${escapeHtml(s.node)}">Open Card</button>`
              : "";
            const lastGood = s.lastGoodAt
              ? ` · last good ${escapeHtml(formatNumber(s.lastGoodValue))} (${escapeHtml(formatInTimeZone(s.lastGoodAt, tz, viewer.locale))})`
              : "";
            return `<div class="rp-list-item">
            <div>
              <strong>${escapeHtml(s.title)}</strong>
              <div class="rp-card-meta">
                <span class="rp-badge ${badgeClass}">${escapeHtml(s.kind)}</span>
                <span>${escapeHtml(s.node)}</span>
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
            <td><a class="rp-btn rp-btn-sm" href="${escapeHtml(row.tasksPath)}">View list</a></td>
          </tr>`,
        )
        .join("")}</tbody></table></div>`;

  // 6. Goal judgments (foldable, open by default)
  const goalsHtml =
    report.goalJudgments.length === 0
      ? `<p class="rp-empty">No Goal judgments recorded in view.</p>`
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
              ${g.cardId ? `<button type="button" class="rp-btn rp-btn-sm" data-open-target="card" data-open-id="${escapeHtml(g.cardId)}" data-open-node="${escapeHtml(g.node)}">Open Card</button>` : ""}
            </div>
          </div>`;
          })
          .join("")}</div>`;

  // 7. Spend against Budget (foldable, open by default)
  const budgetsHtml =
    report.spend.budgets.length === 0
      ? `<p class="rp-note">No Budget standings in view.</p>`
      : `<div class="rp-table-wrap"><table class="rp-table">
      <thead><tr><th>Scope</th><th>Budget</th><th>Spent</th><th>Soft</th><th>Hard</th><th>Status</th></tr></thead>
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
      <span class="rp-metric-target">period total</span>
    </div>
    ${budgetsHtml}
    ${topDutiesHtml}`;

  // 8. Uncertified KPIs (foldable, FOLDED by default!)
  const uncertifiedKpisHtml =
    report.uncertifiedKpis.length === 0
      ? `<p class="rp-empty">No uncertified or lapsed KPIs.</p>`
      : `<div class="rp-grid">${report.uncertifiedKpis.map((k) => renderKpiCard(k, viewer)).join("")}</div>`;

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
        <span class="rp-subtitle">Generated ${escapeHtml(formatInTimeZone(report.generatedAt, tz, viewer.locale))} · no model</span>
      </div>
      <div class="rp-header-actions">
        <button type="button" class="rp-btn rp-btn-sm" hx-get="/forms/kgi" hx-target="#drawer-slot">New KGI</button>
        <button type="button" class="rp-btn rp-btn-sm" hx-get="/forms/kpi" hx-target="#drawer-slot">New KPI</button>
        <button type="button" class="rp-btn rp-btn-sm" hx-get="/forms/measurement" hx-target="#drawer-slot">Record measurement</button>
        <button type="button" class="rp-btn rp-btn-sm" hx-get="/forms/follow" hx-target="#drawer-slot">Follow settings</button>
        <button type="button" class="rp-btn rp-btn-sm rp-btn-primary" data-open-target="duty_template" data-open-id="reports.follow" data-open-node="${escapeHtml(viewer.defaultNode)}" data-open-batch-minutes="${escapeHtml(report.settings.default_follow_rules.default_batch_minutes)}">Open Report Duty</button>
      </div>
    </header>
    ${bannerHtml}
    ${warningsHtml}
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

function renderKgiCreateDrawer(state: LoadedState): string {
  const { viewer, placement, kgis, people } = state;
  const peopleById = new Map(people.map((p) => [p.id, p]));
  const tenantLimit = checkLimitForCreate({
    kind: "tenant_kgi",
    targetId: viewer.defaultNode,
    limits: placement.settings.limits,
    existingKgis: kgis,
    existingKpis: state.kpis,
    defaultNode: viewer.defaultNode,
    peopleById,
  });
  const nodeOptions = viewer.readableNodes
    .map((n) => `<option value="${escapeHtml(n)}">${escapeHtml(n)}</option>`)
    .join("");
  return renderDrawerShell(
    "New KGI",
    `<form class="rp-form" hx-post="/kgis" hx-target="#app-content" hx-swap="innerHTML">
      <p class="rp-hint">Tenant KGIs: ${escapeHtml(tenantLimit.currentCount)}/${escapeHtml(tenantLimit.limit)} · Node limit: ${escapeHtml(placement.settings.limits.node_kgi)}</p>
      <label class="rp-field"><span class="rp-label">Scope</span>
        <select class="rp-select" name="scope">
          <option value="node">Node KGI</option>
          ${viewer.isTenantAdmin ? `<option value="tenant">Tenant KGI (default Node: ${escapeHtml(viewer.defaultNode)})</option>` : ""}
        </select>
      </label>
      <label class="rp-field"><span class="rp-label">Node</span><select class="rp-select" name="node">${nodeOptions}</select></label>
      <label class="rp-field"><span class="rp-label">Name</span><input class="rp-input" name="name" required /></label>
      <label class="rp-field"><span class="rp-label">Unit</span><input class="rp-input" name="unit" value="tasks" required /></label>
      <label class="rp-field"><span class="rp-label">Direction</span>
        <select class="rp-select" name="direction"><option value="higher_is_better">Higher is better</option><option value="lower_is_better">Lower is better</option></select>
      </label>
      <label class="rp-field"><span class="rp-label">Target</span><input class="rp-input" name="target" type="number" step="any" required /></label>
      <label class="rp-field"><span class="rp-label">Period</span>
        <select class="rp-select" name="period"><option value="month">Month</option><option value="week">Week</option><option value="quarter">Quarter</option><option value="cumulative">Cumulative</option></select>
      </label>
      <label class="rp-field"><span class="rp-label">Aggregation</span>
        <select class="rp-select" name="aggregation"><option value="sum">Sum</option><option value="count">Count</option><option value="latest">Latest</option><option value="average">Average</option></select>
      </label>
      <label class="rp-field"><span class="rp-label">Measurement method</span>
        <select class="rp-select" name="measurement_method">
          <option value="certified_script">Certified Script tool</option>
          <option value="marketplace_measurement">Marketplace measurement</option>
          <option value="aidash_records">Aidash records</option>
          <option value="manual_entry">Manual entry</option>
        </select>
      </label>
      <label class="rp-field"><span class="rp-label">Time zone</span><input class="rp-input" name="time_zone" value="${escapeHtml(effectiveTimeZone(viewer))}" /></label>
      <label class="rp-field"><span class="rp-label">Pace threshold ratio (default 0.2)</span><input class="rp-input" name="pace_threshold" type="number" step="0.01" min="0.01" max="1" value="0.2" /></label>
      <label class="rp-field"><span class="rp-label">Deadline (optional, ISO-8601)</span><input class="rp-input" name="deadline" placeholder="2026-12-31T23:59:59Z" /></label>
      <label class="rp-field"><span class="rp-label">Named successor ID (optional)</span><input class="rp-input" name="successor_id" /></label>
      <div class="rp-form-actions"><button type="submit" class="rp-btn rp-btn-primary">Create KGI</button></div>
    </form>`,
  );
}

function renderKgiEditDrawer(kgi: RecordEntry<KgiData>): string {
  return renderDrawerShell(
    `Edit KGI: ${kgi.data.name}`,
    `<form class="rp-form" hx-post="/kgis/${encodeURIComponent(kgi.id)}/edit" hx-target="#app-content" hx-swap="innerHTML">
      <input type="hidden" name="expected_version" value="${escapeHtml(kgi.version)}" />
      <label class="rp-field"><span class="rp-label">Target</span><input class="rp-input" name="target" type="number" step="any" value="${escapeHtml(kgi.data.target ?? "")}" /></label>
      <label class="rp-field"><span class="rp-label">Pace threshold ratio</span><input class="rp-input" name="pace_threshold" type="number" step="0.01" min="0.01" max="1" value="${escapeHtml(kgi.data.paceThreshold ?? 0.2)}" /></label>
      <label class="rp-field"><span class="rp-label">Named successor ID</span><input class="rp-input" name="successor_id" value="${escapeHtml(kgi.data.successorId ?? "")}" /></label>
      <div class="rp-form-actions"><button type="submit" class="rp-btn rp-btn-primary">Save changes</button></div>
    </form>`,
  );
}

function renderKpiCreateDrawer(state: LoadedState): string {
  const kgiOpts = state.report.kgis
    .filter((k) => k.lifecycle !== "ended")
    .map(
      (k) =>
        `<option value="${escapeHtml(k.id)}">${escapeHtml(k.name)} (${escapeHtml(k.node)})</option>`,
    )
    .join("");
  const dutyOpts = state.duties
    .map(
      (d) =>
        `<option value="${escapeHtml(d.id)}">${escapeHtml(d.name)} (${escapeHtml(d.node)})</option>`,
    )
    .join("");
  const nodeOpts = state.viewer.readableNodes
    .map((n) => `<option value="${escapeHtml(n)}">${escapeHtml(n)}</option>`)
    .join("");
  return renderDrawerShell(
    "New KPI",
    `<form class="rp-form" hx-post="/kpis" hx-target="#app-content" hx-swap="innerHTML">
      <p class="rp-hint">Duty KPI limit: ${escapeHtml(state.placement.settings.limits.duty_kpi)} per Duty. New KPIs appear uncertified until certified by a Node or Tenant Administrator.</p>
      <label class="rp-field"><span class="rp-label">Node</span><select class="rp-select" name="node">${nodeOpts}</select></label>
      <label class="rp-field"><span class="rp-label">Served KGI</span><select class="rp-select" name="kgi_id" required>${kgiOpts}</select></label>
      <label class="rp-field"><span class="rp-label">Duty</span><select class="rp-select" name="duty_id" required>${dutyOpts}</select></label>
      <label class="rp-field"><span class="rp-label">Name</span><input class="rp-input" name="name" required /></label>
      <label class="rp-field"><span class="rp-label">Unit</span><input class="rp-input" name="unit" value="tasks" required /></label>
      <label class="rp-field"><span class="rp-label">Direction</span><select class="rp-select" name="direction"><option value="higher_is_better">Higher is better</option><option value="lower_is_better">Lower is better</option></select></label>
      <label class="rp-field"><span class="rp-label">Target</span><input class="rp-input" name="target" type="number" step="any" required /></label>
      <label class="rp-field"><span class="rp-label">Period</span><select class="rp-select" name="period"><option value="month">Month</option><option value="week">Week</option><option value="quarter">Quarter</option><option value="cumulative">Cumulative</option></select></label>
      <label class="rp-field"><span class="rp-label">Aggregation</span><select class="rp-select" name="aggregation"><option value="sum">Sum</option><option value="count">Count</option><option value="latest">Latest</option><option value="average">Average</option></select></label>
      <label class="rp-field"><span class="rp-label">Measurement method</span>
        <select class="rp-select" name="measurement_method">
          <option value="certified_script">Certified Script tool</option>
          <option value="marketplace_measurement">Marketplace measurement</option>
          <option value="aidash_records">Aidash records</option>
          <option value="manual_entry">Manual entry</option>
          <option value="self_reported">Self-reported (model)</option>
        </select>
      </label>
      <div class="rp-form-actions"><button type="submit" class="rp-btn rp-btn-primary">Create KPI</button></div>
    </form>`,
  );
}

function renderKpiEditDrawer(kpi: RecordEntry<KpiData>): string {
  return renderDrawerShell(
    `Edit KPI: ${kpi.data.name}`,
    `<form class="rp-form" hx-post="/kpis/${encodeURIComponent(kpi.id)}/edit" hx-target="#app-content" hx-swap="innerHTML">
      <input type="hidden" name="expected_version" value="${escapeHtml(kpi.version)}" />
      <p class="rp-hint">Target-only edits preserve Certification. Changing unit, direction, period, aggregation, served KGI, or measurement method lapses Certification.</p>
      <label class="rp-field"><span class="rp-label">Target</span><input class="rp-input" name="target" type="number" step="any" value="${escapeHtml(kpi.data.target ?? "")}" /></label>
      <label class="rp-field"><span class="rp-label">Unit</span><input class="rp-input" name="unit" value="${escapeHtml(kpi.data.unit)}" /></label>
      <label class="rp-field"><span class="rp-label">Direction</span>
        <select class="rp-select" name="direction">
          <option value="higher_is_better"${kpi.data.direction === "higher_is_better" ? " selected" : ""}>Higher is better</option>
          <option value="lower_is_better"${kpi.data.direction === "lower_is_better" ? " selected" : ""}>Lower is better</option>
        </select>
      </label>
      <label class="rp-field"><span class="rp-label">Period</span>
        <select class="rp-select" name="period">
          ${[...VALID_PERIODS]
            .map(
              (p) =>
                `<option value="${escapeHtml(p)}"${kpi.data.period === p ? " selected" : ""}>${escapeHtml(p)}</option>`,
            )
            .join("")}
        </select>
      </label>
      <label class="rp-field"><span class="rp-label">Aggregation</span>
        <select class="rp-select" name="aggregation">
          ${[...VALID_AGGREGATIONS]
            .map(
              (a) =>
                `<option value="${escapeHtml(a)}"${kpi.data.aggregation === a ? " selected" : ""}>${escapeHtml(a)}</option>`,
            )
            .join("")}
        </select>
      </label>
      <label class="rp-field"><span class="rp-label">Served KGI ID</span><input class="rp-input" name="kgi_id" value="${escapeHtml(kpi.data.kgiId)}" /></label>
      <label class="rp-field"><span class="rp-label">Measurement method</span>
        <select class="rp-select" name="measurement_method">
          ${[...VALID_METHODS]
            .map(
              (m) =>
                `<option value="${escapeHtml(m)}"${kpi.data.measurementMethod === m ? " selected" : ""}>${escapeHtml(m)}</option>`,
            )
            .join("")}
        </select>
      </label>
      <label class="rp-field"><span class="rp-label">Script tool version</span><input class="rp-input" name="script_tool_version" value="${escapeHtml(kpi.data.scriptToolVersion ?? "")}" /></label>
      <label class="rp-field"><span class="rp-label">Marketplace version</span><input class="rp-input" name="marketplace_version" value="${escapeHtml(kpi.data.marketplaceVersion ?? "")}" /></label>
      <div class="rp-form-actions"><button type="submit" class="rp-btn rp-btn-primary">Save KPI</button></div>
    </form>`,
  );
}

function renderMeasurementDrawer(state: LoadedState): string {
  const options = [
    ...state.report.kgis
      .filter((k) => k.lifecycle !== "ended")
      .map(
        (k) =>
          `<option value="${escapeHtml(k.node)}|${escapeHtml(k.id)}">KGI: ${escapeHtml(k.name)} (${escapeHtml(k.node)})</option>`,
      ),
    ...state.report.certifiedKpis.map(
      (k) =>
        `<option value="${escapeHtml(k.node)}|${escapeHtml(k.id)}">KPI: ${escapeHtml(k.name)} (${escapeHtml(k.node)})</option>`,
    ),
    ...state.report.uncertifiedKpis.map(
      (k) =>
        `<option value="${escapeHtml(k.node)}|${escapeHtml(k.id)}">KPI: ${escapeHtml(k.name)} (${escapeHtml(k.node)})</option>`,
    ),
  ].join("");
  return renderDrawerShell(
    "Record manual measurement",
    `<form class="rp-form" hx-post="/measurements" hx-target="#app-content" hx-swap="innerHTML">
      <label class="rp-field"><span class="rp-label">Indicator</span><select class="rp-select" name="indicator_ref" required>${options}</select></label>
      <label class="rp-field"><span class="rp-label">Value</span><input class="rp-input" name="value" type="number" step="any" required /></label>
      <label class="rp-field"><span class="rp-label">Unit</span><input class="rp-input" name="unit" value="tasks" /></label>
      <div class="rp-form-actions"><button type="submit" class="rp-btn rp-btn-primary">Write measurement</button></div>
    </form>`,
  );
}

function renderFollowDrawer(state: LoadedState): string {
  const defaults = defaultFollowTargets(
    state.viewer,
    state.report.kgis,
    state.duties,
    state.placement.settings.default_follow_rules,
  );
  const existing = state.follows.find(
    (f) => f.data.subject === state.viewer.subject,
  );
  const mode = existing?.data.mode ?? "all_followed";
  const batchMinutes =
    existing?.data.batchMinutes ??
    state.placement.settings.default_follow_rules.default_batch_minutes;
  return renderDrawerShell(
    "Follow settings & Report Duty",
    `<form class="rp-form" hx-post="/follows" hx-target="#app-content" hx-swap="innerHTML">
      <p class="rp-hint">Report Duties live in the Tenant's default Node (${escapeHtml(state.viewer.defaultNode)}) and deliver bell-only notices without a model.</p>
      <label class="rp-field"><span class="rp-label">Scope mode</span>
        <select class="rp-select" name="mode">
          <option value="all_followed"${mode === "all_followed" ? " selected" : ""}>Everything followed (${escapeHtml(defaults.kgiIds.length)} KGIs, ${escapeHtml(defaults.dutyIds.length)} Duties)</option>
          <option value="selected"${mode === "selected" ? " selected" : ""}>Selected items only</option>
        </select>
      </label>
      <label class="rp-field"><span class="rp-label">Batch interval (minutes, 1–10080)</span>
        <input class="rp-input" name="batch_minutes" type="number" min="1" max="10080" value="${escapeHtml(batchMinutes)}" />
      </label>
      <label class="rp-checkbox-row">
        <input type="checkbox" name="every_time" value="true"${existing?.data.everyTime ? " checked" : ""} />
        <span>Notify on every Duty completion (disable batching)</span>
      </label>
      <div class="rp-form-actions">
        <button type="submit" class="rp-btn">Save follow Record</button>
        <button type="button" class="rp-btn rp-btn-primary" data-open-target="duty_template" data-open-id="reports.follow" data-open-node="${escapeHtml(state.viewer.defaultNode)}" data-open-scope="${escapeHtml(mode)}" data-open-batch-minutes="${escapeHtml(batchMinutes)}">Create Report Duty from template</button>
      </div>
    </form>`,
  );
}

function renderRetentionDriftBanner(nodes: DriftedRetentionNode[]): string {
  if (nodes.length === 0) return "";
  const desiredDays = nodes[0].desiredDays;
  const summary = nodes
    .map(
      (n) =>
        `${n.node} (${n.currentDays === null ? "unset" : `${n.currentDays} d`} → ${n.desiredDays} d)`,
    )
    .join(", ");
  return `<div class="rp-alert rp-alert-warning" role="alert"><span>Measurement retention differs from Placement settings on: ${escapeHtml(summary)}.</span> <button type="button" class="rp-btn rp-btn-sm rp-btn-primary" hx-post="/retention/sync" hx-target="#app-content" hx-swap="innerHTML">Apply retention (${escapeHtml(desiredDays)} d)</button></div>`;
}

function parseFiniteNumber(
  raw: FormDataEntryValue | null,
  label: string,
): number {
  const text = typeof raw === "string" ? raw.trim() : "";
  if (!text) throw new AppApiError(`${label} is required.`, "INVALID", 422);
  const num = Number(text);
  if (!Number.isFinite(num)) {
    throw new AppApiError(`${label} must be a valid number.`, "INVALID", 422);
  }
  return num;
}

function parseOptionalNumber(raw: FormDataEntryValue | null): number | null {
  const text = typeof raw === "string" ? raw.trim() : "";
  if (!text) return null;
  const num = Number(text);
  return Number.isFinite(num) ? num : null;
}

export function createHandler(
  options?: HandlerOptions,
): (request: Request) => Promise<Response> {
  const apiUrl = normalizeBaseUrl(options?.apiUrl ?? resolveDefaultApiUrl());
  const fetchFn = options?.fetch ?? globalThis.fetch;
  const nowFn = options?.now ?? (() => new Date());

  async function graphql<T>(
    viewerToken: string,
    query: string,
    variables?: Record<string, unknown>,
  ): Promise<T> {
    let response: Response;
    try {
      response = await fetchFn(`${apiUrl}api/app`, {
        method: "POST",
        headers: {
          "content-type": "application/json",
          authorization: `Bearer ${viewerToken}`,
        },
        body: JSON.stringify({ query, variables: variables ?? {} }),
      });
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      throw new AppApiError(
        `App API unreachable: ${sanitizeMessage(msg, viewerToken)}`,
        "UPSTREAM",
        502,
      );
    }

    if (!response.ok) {
      throw new AppApiError(
        `App API returned HTTP ${response.status}.`,
        response.status === 401
          ? "UNAUTHORIZED"
          : response.status === 403
            ? "FORBIDDEN"
            : "UPSTREAM",
        response.status === 401 || response.status === 403
          ? response.status
          : 502,
      );
    }

    let payload: GraphQLPayload<T>;
    try {
      payload = (await response.json()) as GraphQLPayload<T>;
    } catch {
      throw new AppApiError("Invalid JSON from App API.", "UPSTREAM", 502);
    }

    if (payload.errors && payload.errors.length > 0) {
      const first = payload.errors[0];
      const code = first.extensions?.code || "INTERNAL";
      const message = sanitizeMessage(
        payload.errors.map((e) => e.message).join("; "),
        viewerToken,
      );
      throw new AppApiError(message, code, statusForErrorCode(code));
    }
    if (!payload.data) {
      throw new AppApiError("Empty GraphQL data payload.", "UPSTREAM", 502);
    }
    return payload.data;
  }

  async function fetchPlacement(
    viewerToken: string,
  ): Promise<PlacementEnvelope> {
    const data = await graphql<{
      placementSettings?: {
        placementId?: string | null;
        node?: string | null;
        name?: string;
        settings?: unknown;
      } | null;
    }>(viewerToken, PLACEMENT_SETTINGS_QUERY);
    const raw = data.placementSettings;
    if (!raw || !isPlainObject(raw)) {
      throw new AppApiError(
        "Placement settings missing from App API.",
        "INVALID",
        502,
      );
    }
    let parsedSettings: unknown = raw.settings;
    if (typeof parsedSettings === "string") {
      try {
        parsedSettings = JSON.parse(parsedSettings);
      } catch {
        parsedSettings = {};
      }
    }
    return {
      placementId: raw.placementId ?? null,
      node:
        typeof raw.node === "string" && raw.node.trim()
          ? raw.node.trim()
          : null,
      name: raw.name,
      settings: normalizeSettings(
        isPlainObject(parsedSettings)
          ? (parsedSettings as Partial<ReportsPlacementSettings>)
          : undefined,
      ),
    };
  }

  async function fetchLatestProvenance(
    viewerToken: string,
    node: string,
    collectionName: string,
    recordId: string,
  ): Promise<RawProvenance | undefined> {
    try {
      const data = await graphql<{
        recordVersions?: RawRecordVersionItem[];
      }>(viewerToken, RECORD_VERSIONS_QUERY, {
        node,
        collectionName,
        recordId,
        limit: 1,
        offset: 0,
      });
      if (
        !Array.isArray(data.recordVersions) ||
        data.recordVersions.length === 0
      ) {
        return undefined;
      }
      return data.recordVersions[0]?.provenance ?? undefined;
    } catch (err) {
      if (err instanceof AppApiError && err.code === "NOT_FOUND") {
        return undefined;
      }
      throw err;
    }
  }

  async function fetchCollectionMeta(
    viewerToken: string,
    node: string,
    name: string,
  ): Promise<CollectionMeta | null> {
    try {
      const data = await graphql<{
        collection?: CollectionMeta | null;
      }>(viewerToken, COLLECTION_META_QUERY, { node, name });
      if (!data.collection || !isPlainObject(data.collection)) {
        return null;
      }
      return data.collection;
    } catch (err) {
      if (err instanceof AppApiError && err.code === "NOT_FOUND") {
        return null;
      }
      throw err;
    }
  }

  async function syncMeasurementRetention(
    viewerToken: string,
    viewer: ViewerContext,
    settings: ReportsPlacementSettings,
    nodesOverride?: string[],
  ): Promise<{ desiredDays: number; updatedNodes: string[] }> {
    const desiredDays = retentionMonthsToDays(
      settings.measurement_retention_months,
    );
    const candidates = nodesOverride ?? viewer.readableNodes;
    const updatedNodes: string[] = [];
    for (const node of candidates) {
      if (!viewer.readableNodes.includes(node)) continue;
      if (!viewer.isTenantAdmin && !viewer.administeredNodes.includes(node)) {
        continue;
      }
      const meta = await fetchCollectionMeta(
        viewerToken,
        node,
        COLLECTIONS.measurement,
      );
      if (!meta || meta.retentionDays === desiredDays) {
        continue;
      }
      await graphql(viewerToken, UPDATE_COLLECTION_RETENTION_MUTATION, {
        node,
        name: COLLECTIONS.measurement,
        retentionDays: desiredDays,
      });
      updatedNodes.push(node);
    }
    return { desiredDays, updatedNodes };
  }

  async function fetchCollectionRecords<T>(
    viewerToken: string,
    node: string,
    collectionName: string,
  ): Promise<RecordEntry<T>[]> {
    const pageLimit = 200;
    try {
      const liveRecords: RawRecordItem[] = [];
      let offset = 0;
      let fetched = 0;
      while (true) {
        const data = await graphql<{
          records: {
            records?: RawRecordItem[];
            total?: number;
            limit?: number;
            offset?: number;
          };
        }>(viewerToken, RECORDS_QUERY, {
          node,
          collectionName,
          limit: pageLimit,
          offset,
        });
        const page = data.records?.records ?? [];
        if (page.length === 0) break;
        fetched += page.length;
        for (const r of page) {
          if (!r.deletedAt) liveRecords.push(r);
        }
        const total =
          typeof data.records?.total === "number" &&
          Number.isFinite(data.records.total)
            ? data.records.total
            : NaN;
        if (Number.isFinite(total) && fetched >= total) break;
        if (!Number.isFinite(total) && page.length < pageLimit) break;
        offset += page.length;
      }

      if (
        collectionName === COLLECTIONS.kgi ||
        collectionName === COLLECTIONS.measurement ||
        collectionName === COLLECTIONS.certification
      ) {
        const provenances = await Promise.all(
          liveRecords.map((r) =>
            fetchLatestProvenance(viewerToken, node, collectionName, r.id),
          ),
        );
        return liveRecords.map((r, i) =>
          toRecordEntry<T>(node, r, provenances[i], true),
        );
      }
      return liveRecords.map((r) =>
        toRecordEntry<T>(node, r, undefined, false),
      );
    } catch (err) {
      if (err instanceof AppApiError && err.code === "NOT_FOUND") {
        return [];
      }
      throw err;
    }
  }

  async function loadState(viewerToken: string): Promise<LoadedState> {
    const placement = await fetchPlacement(viewerToken);
    const ctx = await graphql<ReportsDataResponse>(
      viewerToken,
      REPORTS_DATA_QUERY,
    );
    const locale = ctx.settings.viewer.locale || "en";
    const people = adaptPeople(ctx.people, locale);
    const selfPerson = people.find((p) => p.id === ctx.settings.viewer.subject);
    const administeredNodes = Object.entries(selfPerson?.nodeRoles ?? {})
      .filter(([, role]) => {
        const lower = role.toLowerCase();
        return (
          lower === "admin" ||
          lower === "administrator" ||
          lower === "node_admin"
        );
      })
      .map(([node]) => node);

    const settingsNodes = ctx.settings.nodes ?? [];
    const defaultNode =
      settingsNodes.find((n) => n.isDefault)?.name ||
      placement.node ||
      settingsNodes[0]?.name ||
      "";
    const readableNodeSet = new Set<string>(settingsNodes.map((n) => n.name));
    if (defaultNode) readableNodeSet.add(defaultNode);
    const readableNodes = [...readableNodeSet];

    const tenantName =
      ctx.settings.tenant.label?.trim() || ctx.settings.tenant.name;
    const viewer: ViewerContext = {
      subject: ctx.settings.viewer.subject,
      displayName:
        ctx.settings.viewer.displayName?.trim() || ctx.settings.viewer.subject,
      timeZone:
        ctx.settings.viewer.timeZone ||
        ctx.settings.tenant.defaultTimeZone ||
        "UTC",
      locale,
      tenantName,
      tenantDefaultTimeZone: ctx.settings.tenant.defaultTimeZone || "UTC",
      defaultNode,
      readableNodes,
      isTenantAdmin: Boolean(selfPerson?.isTenantAdmin),
      administeredNodes,
    };

    const rawDecisions = ctx.decisions?.items ?? [];
    const rawTasks = ctx.tasks?.items ?? [];
    const rawDuties = ctx.duties?.items ?? [];
    const rawSpendItems = ctx.spend?.items ?? [];

    const decisions = adaptDecisions(rawDecisions, defaultNode);
    const tasks = adaptTasks(rawTasks);
    const duties = adaptDuties(rawDuties, rawTasks, rawSpendItems);
    const spend = adaptSpend(rawSpendItems, tenantName, duties, people);

    const kgis: RecordEntry<KgiData>[] = [];
    const kpis: RecordEntry<KpiData>[] = [];
    const measurements: RecordEntry<MeasurementData>[] = [];
    const certifications: RecordEntry<CertificationData>[] = [];

    for (const node of readableNodes) {
      const [nKgis, nKpis, nMeas, nCerts] = await Promise.all([
        fetchCollectionRecords<KgiData>(viewerToken, node, COLLECTIONS.kgi),
        fetchCollectionRecords<KpiData>(viewerToken, node, COLLECTIONS.kpi),
        fetchCollectionRecords<MeasurementData>(
          viewerToken,
          node,
          COLLECTIONS.measurement,
        ),
        fetchCollectionRecords<CertificationData>(
          viewerToken,
          node,
          COLLECTIONS.certification,
        ),
      ]);
      kgis.push(...nKgis);
      kpis.push(...nKpis);
      measurements.push(...nMeas);
      certifications.push(...nCerts);
    }

    const follows = viewer.defaultNode
      ? await fetchCollectionRecords<FollowData>(
          viewerToken,
          viewer.defaultNode,
          COLLECTIONS.follow,
        )
      : [];

    const desiredDays = retentionMonthsToDays(
      placement.settings.measurement_retention_months,
    );
    const adminNodes = readableNodes.filter(
      (n) => viewer.isTenantAdmin || viewer.administeredNodes.includes(n),
    );
    const driftedRetentionNodes: DriftedRetentionNode[] = [];
    for (const node of adminNodes) {
      const meta = await fetchCollectionMeta(
        viewerToken,
        node,
        COLLECTIONS.measurement,
      );
      if (meta && meta.retentionDays !== desiredDays) {
        driftedRetentionNodes.push({
          node,
          currentDays: meta.retentionDays ?? null,
          desiredDays,
        });
      }
    }

    const now = nowFn();
    const previousSnapshot = computePreviousPeriodSnapshot({
      viewer,
      now,
      people,
      kgis,
      kpis,
      measurements,
    });

    const report = buildReport({
      viewer,
      settings: placement.settings,
      now,
      people,
      kgis,
      kpis,
      measurements,
      certifications,
      decisions,
      tasks,
      duties,
      spend,
      previousSnapshot,
    });

    return {
      placement,
      viewer,
      people,
      kgis,
      kpis,
      measurements,
      certifications,
      follows,
      decisions,
      tasks,
      duties,
      spend,
      previousSnapshot,
      driftedRetentionNodes,
      report,
    };
  }

  return async function fetch(request: Request): Promise<Response> {
    const viewerToken = request.headers.get(VIEWER_TOKEN_HEADER)?.trim() || "";
    if (!viewerToken) {
      return htmlResponse(
        renderAlertBanner("Missing viewer session token."),
        401,
      );
    }

    const url = new URL(request.url);
    const pathname = url.pathname;
    const method = request.method.toUpperCase();

    try {
      const state = await loadState(viewerToken);

      if (method === "GET" && (pathname === "/" || pathname === "/view")) {
        return htmlResponse(
          renderReportHtml(
            state.report,
            renderRetentionDriftBanner(state.driftedRetentionNodes),
          ),
        );
      }

      if (method === "GET" && pathname === "/forms/kgi") {
        return htmlResponse(renderKgiCreateDrawer(state));
      }
      if (method === "GET" && pathname === "/forms/kpi") {
        return htmlResponse(renderKpiCreateDrawer(state));
      }
      if (method === "GET" && pathname === "/forms/measurement") {
        return htmlResponse(renderMeasurementDrawer(state));
      }
      if (method === "GET" && pathname === "/forms/follow") {
        return htmlResponse(renderFollowDrawer(state));
      }
      if (method === "GET" && pathname === "/duty-template/reports.follow") {
        return htmlResponse(renderFollowDrawer(state));
      }

      const kgiFormMatch = /^\/forms\/kgi\/([^/]+)$/.exec(pathname);
      if (method === "GET" && kgiFormMatch) {
        const id = decodeURIComponent(kgiFormMatch[1]);
        const target = state.kgis.find((k) => k.id === id);
        if (!target) {
          return htmlResponse(renderAlertBanner("KGI not found."), 404);
        }
        return htmlResponse(renderKgiEditDrawer(target));
      }

      const kpiFormMatch = /^\/forms\/kpi\/([^/]+)$/.exec(pathname);
      if (method === "GET" && kpiFormMatch) {
        const id = decodeURIComponent(kpiFormMatch[1]);
        const target = state.kpis.find((k) => k.id === id);
        if (!target) {
          return htmlResponse(renderAlertBanner("KPI not found."), 404);
        }
        return htmlResponse(renderKpiEditDrawer(target));
      }

      if (method === "POST" && pathname === "/retention/sync") {
        if (
          !state.viewer.isTenantAdmin &&
          state.viewer.administeredNodes.length === 0
        ) {
          throw new AppApiError(
            "Only Tenant Administrators or Node Administrators may update measurement retention.",
            "FORBIDDEN",
            403,
          );
        }
        const { desiredDays, updatedNodes } = await syncMeasurementRetention(
          viewerToken,
          state.viewer,
          state.placement.settings,
        );
        const refreshed = await loadState(viewerToken);
        const msg =
          updatedNodes.length > 0
            ? `Updated measurement retention to ${desiredDays} days on: ${updatedNodes.join(", ")}.`
            : `Measurement retention is already set to ${desiredDays} days on all administered Nodes.`;
        return htmlResponse(
          renderReportHtml(
            refreshed.report,
            renderRetentionDriftBanner(refreshed.driftedRetentionNodes) +
              renderAlertBanner(msg, "success"),
          ),
        );
      }

      if (method === "POST" && pathname === "/kgis") {
        const form = await request.formData();
        const scope = form.get("scope") === "tenant" ? "tenant" : "node";
        const requestedNode =
          String(form.get("node") ?? "").trim() || state.viewer.defaultNode;
        const targetNode =
          scope === "tenant" ? state.viewer.defaultNode : requestedNode;
        if (!state.viewer.readableNodes.includes(targetNode)) {
          throw new AppApiError(
            "Node is outside your readable view.",
            "FORBIDDEN",
            403,
          );
        }
        if (scope === "tenant" && !state.viewer.isTenantAdmin) {
          throw new AppApiError(
            "Only Tenant Administrators may set Tenant KGIs.",
            "FORBIDDEN",
            403,
          );
        }
        if (
          scope === "node" &&
          !state.viewer.isTenantAdmin &&
          !state.viewer.administeredNodes.includes(targetNode)
        ) {
          throw new AppApiError(
            `Only administrators of ${targetNode} may set its Node KGIs.`,
            "FORBIDDEN",
            403,
          );
        }
        const peopleById = new Map(state.people.map((p) => [p.id, p]));
        const limitCheck = checkLimitForCreate({
          kind: scope === "tenant" ? "tenant_kgi" : "node_kgi",
          targetId: targetNode,
          limits: state.placement.settings.limits,
          existingKgis: state.kgis,
          existingKpis: state.kpis,
          defaultNode: state.viewer.defaultNode,
          peopleById,
        });
        if (!limitCheck.allowed) {
          return htmlResponse(
            renderReportHtml(
              state.report,
              renderAlertBanner(limitCheck.message || "KGI limit reached."),
            ),
            422,
          );
        }
        const name = String(form.get("name") ?? "").trim();
        const unit = String(form.get("unit") ?? "").trim() || "tasks";
        if (!name) {
          throw new AppApiError("KGI name is required.", "INVALID", 422);
        }
        const direction = String(
          form.get("direction") ?? "higher_is_better",
        ) as Direction;
        const period = String(form.get("period") ?? "month") as IndicatorPeriod;
        const aggregation = String(
          form.get("aggregation") ?? "sum",
        ) as IndicatorAggregation;
        const measurementMethod = String(
          form.get("measurement_method") ?? "certified_script",
        ) as MeasurementMethod;
        if (
          !VALID_DIRECTIONS.has(direction) ||
          !VALID_PERIODS.has(period) ||
          !VALID_AGGREGATIONS.has(aggregation) ||
          !VALID_METHODS.has(measurementMethod)
        ) {
          throw new AppApiError("Invalid KGI configuration.", "INVALID", 422);
        }
        const data: KgiData = {
          scope,
          name,
          unit,
          direction,
          target: parseFiniteNumber(form.get("target"), "Target"),
          period,
          deadline: String(form.get("deadline") ?? "").trim() || null,
          aggregation,
          timeZone:
            String(form.get("time_zone") ?? "").trim() ||
            effectiveTimeZone(state.viewer),
          measurementMethod,
          successorId: String(form.get("successor_id") ?? "").trim() || null,
          ownerId: state.viewer.subject,
          paceThreshold: parseOptionalNumber(form.get("pace_threshold")) ?? 0.2,
          status: "active",
        };
        await graphql(viewerToken, INSERT_RECORD_MUTATION, {
          node: targetNode,
          collectionName: COLLECTIONS.kgi,
          data,
        });
        if (state.driftedRetentionNodes.length > 0) {
          await syncMeasurementRetention(
            viewerToken,
            state.viewer,
            state.placement.settings,
            state.driftedRetentionNodes.map((n) => n.node),
          );
        }
        const refreshed = await loadState(viewerToken);
        return htmlResponse(
          renderReportHtml(
            refreshed.report,
            renderAlertBanner(`Created KGI "${name}".`, "success"),
          ),
        );
      }

      const kgiEditMatch = /^\/kgis\/([^/]+)\/edit$/.exec(pathname);
      if (method === "POST" && kgiEditMatch) {
        const id = decodeURIComponent(kgiEditMatch[1]);
        const target = state.kgis.find((k) => k.id === id);
        if (!target) {
          return htmlResponse(renderAlertBanner("KGI not found."), 404);
        }
        if (
          target.data.scope === "tenant"
            ? !state.viewer.isTenantAdmin
            : !state.viewer.isTenantAdmin &&
              !state.viewer.administeredNodes.includes(target.node)
        ) {
          throw new AppApiError(
            "Not authorized to edit this KGI.",
            "FORBIDDEN",
            403,
          );
        }
        if (target.data.status === "ended") {
          return htmlResponse(
            renderReportHtml(
              state.report,
              renderAlertBanner("Ended KGIs cannot be edited or reopened."),
            ),
            422,
          );
        }
        const form = await request.formData();
        const expectedVersion = Number(
          form.get("expected_version") ?? target.version,
        );
        const patch: Record<string, unknown> = {};
        const targetVal = parseOptionalNumber(form.get("target"));
        if (targetVal !== null) patch.target = targetVal;
        const thresholdVal = parseOptionalNumber(form.get("pace_threshold"));
        if (thresholdVal !== null && thresholdVal > 0 && thresholdVal <= 1) {
          patch.paceThreshold = thresholdVal;
        }
        const successorRaw = form.get("successor_id");
        if (typeof successorRaw === "string") {
          patch.successorId = successorRaw.trim() || null;
        }
        await graphql(viewerToken, UPDATE_RECORD_MUTATION, {
          node: target.node,
          collectionName: COLLECTIONS.kgi,
          id: target.id,
          expectedVersion,
          patch,
        });
        const refreshed = await loadState(viewerToken);
        return htmlResponse(
          renderReportHtml(
            refreshed.report,
            renderAlertBanner(`Updated KGI "${target.data.name}".`, "success"),
          ),
        );
      }

      const kgiEndMatch = /^\/kgis\/([^/]+)\/end$/.exec(pathname);
      if (method === "POST" && kgiEndMatch) {
        const id = decodeURIComponent(kgiEndMatch[1]);
        const target = state.kgis.find((k) => k.id === id);
        if (!target) {
          return htmlResponse(renderAlertBanner("KGI not found."), 404);
        }
        if (
          target.data.scope === "tenant"
            ? !state.viewer.isTenantAdmin
            : !state.viewer.isTenantAdmin &&
              !state.viewer.administeredNodes.includes(target.node)
        ) {
          throw new AppApiError(
            "Not authorized to end this KGI.",
            "FORBIDDEN",
            403,
          );
        }
        if (target.data.status === "ended") {
          return htmlResponse(
            renderReportHtml(
              state.report,
              renderAlertBanner("KGI is already ended.", "warning"),
            ),
            422,
          );
        }
        await graphql(viewerToken, UPDATE_RECORD_MUTATION, {
          node: target.node,
          collectionName: COLLECTIONS.kgi,
          id: target.id,
          expectedVersion: target.version,
          patch: {
            status: "ended",
            endedAt: nowFn().toISOString(),
            endedBy: state.viewer.subject,
          },
        });
        const refreshed = await loadState(viewerToken);
        return htmlResponse(
          renderReportHtml(
            refreshed.report,
            renderAlertBanner(
              `Ended KGI "${target.data.name}". Linked KPIs now show "KGI ended".`,
              "success",
            ),
          ),
        );
      }

      const kgiTakeoverMatch = /^\/kgis\/([^/]+)\/takeover$/.exec(pathname);
      if (method === "POST" && kgiTakeoverMatch) {
        const id = decodeURIComponent(kgiTakeoverMatch[1]);
        const target = state.kgis.find((k) => k.id === id);
        if (!target) {
          return htmlResponse(renderAlertBanner("KGI not found."), 404);
        }
        if (
          !canViewerDecideKgiTakeover(
            { node: target.node, scope: target.data.scope },
            state.viewer,
          )
        ) {
          throw new AppApiError(
            "Not authorized to take over this KGI.",
            "FORBIDDEN",
            403,
          );
        }
        await graphql(viewerToken, UPDATE_RECORD_MUTATION, {
          node: target.node,
          collectionName: COLLECTIONS.kgi,
          id: target.id,
          expectedVersion: target.version,
          patch: { ownerId: state.viewer.subject },
        });
        const refreshed = await loadState(viewerToken);
        return htmlResponse(
          renderReportHtml(
            refreshed.report,
            renderAlertBanner(
              `Took over KGI "${target.data.name}".`,
              "success",
            ),
          ),
        );
      }

      const kgiCertifyMatch = /^\/kgis\/([^/]+)\/certify$/.exec(pathname);
      if (method === "POST" && kgiCertifyMatch) {
        const id = decodeURIComponent(kgiCertifyMatch[1]);
        const target = state.kgis.find((k) => k.id === id);
        if (!target) {
          return htmlResponse(renderAlertBanner("KGI not found."), 404);
        }
        const canCertify =
          target.data.scope === "tenant"
            ? state.viewer.isTenantAdmin
            : state.viewer.isTenantAdmin ||
              state.viewer.administeredNodes.includes(target.node);
        if (!canCertify) {
          throw new AppApiError(
            "Only Tenant Administrators (or the Node's Administrators for Node KGIs) may certify KGI measurements.",
            "FORBIDDEN",
            403,
          );
        }
        const cert: CertificationData = {
          targetKind: "kgi",
          kgiId: target.id,
          certifiedVersion: target.version,
          certifiedBy: state.viewer.subject,
          certifiedAt: nowFn().toISOString(),
          certifierRole: state.viewer.isTenantAdmin
            ? "tenant_admin"
            : "node_admin",
          snapshot: {
            unit: target.data.unit,
            direction: target.data.direction,
            period: target.data.period,
            aggregation: target.data.aggregation,
            measurementMethod: target.data.measurementMethod,
            scriptToolVersion: target.data.scriptToolVersion ?? null,
            marketplaceVersion: target.data.marketplaceVersion ?? null,
          },
        };
        await graphql(viewerToken, INSERT_RECORD_MUTATION, {
          node: target.node,
          collectionName: COLLECTIONS.certification,
          data: cert,
        });
        const refreshed = await loadState(viewerToken);
        return htmlResponse(
          renderReportHtml(
            refreshed.report,
            renderAlertBanner(
              `Certified KGI "${target.data.name}" measurement at v${target.version}.`,
              "success",
            ),
          ),
        );
      }

      if (method === "POST" && pathname === "/kpis") {
        const form = await request.formData();
        const dutyId = String(form.get("duty_id") ?? "").trim();
        const kgiId = String(form.get("kgi_id") ?? "").trim();
        const node =
          String(form.get("node") ?? "").trim() || state.viewer.defaultNode;
        if (!state.viewer.readableNodes.includes(node)) {
          throw new AppApiError(
            "Node is outside your readable view.",
            "FORBIDDEN",
            403,
          );
        }
        const name = String(form.get("name") ?? "").trim();
        if (!dutyId || !kgiId || !name) {
          throw new AppApiError(
            "Name, KGI, and Duty are required.",
            "INVALID",
            422,
          );
        }
        const peopleById = new Map(state.people.map((p) => [p.id, p]));
        const limitCheck = checkLimitForCreate({
          kind: "duty_kpi",
          targetId: dutyId,
          limits: state.placement.settings.limits,
          existingKgis: state.kgis,
          existingKpis: state.kpis,
          defaultNode: state.viewer.defaultNode,
          peopleById,
        });
        if (!limitCheck.allowed) {
          return htmlResponse(
            renderReportHtml(
              state.report,
              renderAlertBanner(
                limitCheck.message || "Duty KPI limit reached.",
              ),
            ),
            422,
          );
        }
        const data: KpiData = {
          name,
          unit: String(form.get("unit") ?? "").trim() || "tasks",
          direction: String(
            form.get("direction") ?? "higher_is_better",
          ) as Direction,
          target: parseFiniteNumber(form.get("target"), "Target"),
          period: String(form.get("period") ?? "month") as IndicatorPeriod,
          aggregation: String(
            form.get("aggregation") ?? "sum",
          ) as IndicatorAggregation,
          timeZone: effectiveTimeZone(state.viewer),
          measurementMethod: String(
            form.get("measurement_method") ?? "certified_script",
          ) as MeasurementMethod,
          kgiId,
          dutyId,
          status: "active",
        };
        await graphql(viewerToken, INSERT_RECORD_MUTATION, {
          node,
          collectionName: COLLECTIONS.kpi,
          data,
        });
        const refreshed = await loadState(viewerToken);
        return htmlResponse(
          renderReportHtml(
            refreshed.report,
            renderAlertBanner(
              `Created KPI "${name}" (uncertified until reviewed).`,
              "success",
            ),
          ),
        );
      }

      const kpiEditMatch = /^\/kpis\/([^/]+)\/edit$/.exec(pathname);
      if (method === "POST" && kpiEditMatch) {
        const id = decodeURIComponent(kpiEditMatch[1]);
        const target = state.kpis.find((k) => k.id === id);
        if (!target) {
          return htmlResponse(renderAlertBanner("KPI not found."), 404);
        }
        const form = await request.formData();
        const expectedVersion = Number(
          form.get("expected_version") ?? target.version,
        );
        const patch: Record<string, unknown> = {};
        const targetVal = parseOptionalNumber(form.get("target"));
        if (targetVal !== null) patch.target = targetVal;
        const unitRaw = String(form.get("unit") ?? "").trim();
        if (unitRaw) patch.unit = unitRaw;
        const directionRaw = String(form.get("direction") ?? "").trim();
        if (VALID_DIRECTIONS.has(directionRaw as Direction)) {
          patch.direction = directionRaw;
        }
        const periodRaw = String(form.get("period") ?? "").trim();
        if (VALID_PERIODS.has(periodRaw as IndicatorPeriod)) {
          patch.period = periodRaw;
        }
        const aggRaw = String(form.get("aggregation") ?? "").trim();
        if (VALID_AGGREGATIONS.has(aggRaw as IndicatorAggregation)) {
          patch.aggregation = aggRaw;
        }
        const kgiRaw = String(form.get("kgi_id") ?? "").trim();
        if (kgiRaw) patch.kgiId = kgiRaw;
        const methodRaw = String(form.get("measurement_method") ?? "").trim();
        if (VALID_METHODS.has(methodRaw as MeasurementMethod)) {
          patch.measurementMethod = methodRaw;
        }
        const scriptRaw = form.get("script_tool_version");
        if (typeof scriptRaw === "string") {
          patch.scriptToolVersion = scriptRaw.trim() || null;
        }
        const marketRaw = form.get("marketplace_version");
        if (typeof marketRaw === "string") {
          patch.marketplaceVersion = marketRaw.trim() || null;
        }
        await graphql(viewerToken, UPDATE_RECORD_MUTATION, {
          node: target.node,
          collectionName: COLLECTIONS.kpi,
          id: target.id,
          expectedVersion,
          patch,
        });
        const refreshed = await loadState(viewerToken);
        return htmlResponse(
          renderReportHtml(
            refreshed.report,
            renderAlertBanner(`Updated KPI "${target.data.name}".`, "success"),
          ),
        );
      }

      const kpiCertifyMatch = /^\/kpis\/([^/]+)\/certify$/.exec(pathname);
      if (method === "POST" && kpiCertifyMatch) {
        const id = decodeURIComponent(kpiCertifyMatch[1]);
        const target = state.kpis.find((k) => k.id === id);
        if (!target) {
          return htmlResponse(renderAlertBanner("KPI not found."), 404);
        }
        const canCertify =
          state.viewer.isTenantAdmin ||
          state.viewer.administeredNodes.includes(target.node);
        if (!canCertify) {
          throw new AppApiError(
            "Only Tenant Administrators or the Duty's Node Administrators may certify KPIs.",
            "FORBIDDEN",
            403,
          );
        }
        const cert: CertificationData = {
          targetKind: "kpi",
          kpiId: target.id,
          certifiedVersion: target.version,
          certifiedBy: state.viewer.subject,
          certifiedAt: nowFn().toISOString(),
          certifierRole: state.viewer.isTenantAdmin
            ? "tenant_admin"
            : "node_admin",
          snapshot: {
            unit: target.data.unit,
            direction: target.data.direction,
            period: target.data.period,
            aggregation: target.data.aggregation,
            kgiId: target.data.kgiId,
            measurementMethod: target.data.measurementMethod,
            scriptToolVersion: target.data.scriptToolVersion ?? null,
            marketplaceVersion: target.data.marketplaceVersion ?? null,
          },
        };
        await graphql(viewerToken, INSERT_RECORD_MUTATION, {
          node: target.node,
          collectionName: COLLECTIONS.certification,
          data: cert,
        });
        const refreshed = await loadState(viewerToken);
        return htmlResponse(
          renderReportHtml(
            refreshed.report,
            renderAlertBanner(
              `Certified KPI "${target.data.name}" at v${target.version}.`,
              "success",
            ),
          ),
        );
      }

      if (method === "POST" && pathname === "/measurements") {
        const form = await request.formData();
        const rawRef = String(form.get("indicator_ref") ?? "");
        const sep = rawRef.indexOf("|");
        if (sep <= 0) {
          throw new AppApiError("Select an indicator.", "INVALID", 422);
        }
        const node = rawRef.slice(0, sep).trim();
        const indicatorId = rawRef.slice(sep + 1).trim();
        if (!node || !indicatorId) {
          throw new AppApiError("Select an indicator.", "INVALID", 422);
        }
        if (!state.viewer.readableNodes.includes(node)) {
          throw new AppApiError(
            "Node is outside your readable view.",
            "FORBIDDEN",
            403,
          );
        }
        const value = parseFiniteNumber(form.get("value"), "Value");
        const data: MeasurementData = {
          indicatorId,
          value,
          unit: String(form.get("unit") ?? "").trim() || "tasks",
          status: "ok",
          measuredAt: nowFn().toISOString(),
          sourceKind: "manual",
        };
        await graphql(viewerToken, INSERT_RECORD_MUTATION, {
          node,
          collectionName: COLLECTIONS.measurement,
          data,
        });
        await syncMeasurementRetention(
          viewerToken,
          state.viewer,
          state.placement.settings,
          [
            ...new Set([
              node,
              ...state.driftedRetentionNodes.map((n) => n.node),
            ]),
          ],
        );
        const refreshed = await loadState(viewerToken);
        return htmlResponse(
          renderReportHtml(
            refreshed.report,
            renderAlertBanner(
              `Recorded manual measurement (${value}).`,
              "success",
            ),
          ),
        );
      }

      if (method === "POST" && pathname === "/follows") {
        const form = await request.formData();
        const mode =
          form.get("mode") === "selected" ? "selected" : "all_followed";
        const batchRaw = parseOptionalNumber(form.get("batch_minutes"));
        const batchMinutes =
          batchRaw !== null
            ? Math.min(10_080, Math.max(1, Math.trunc(batchRaw)))
            : state.placement.settings.default_follow_rules
                .default_batch_minutes;
        const everyTime = form.get("every_time") === "true";
        const defaults = defaultFollowTargets(
          state.viewer,
          state.report.kgis,
          state.duties,
          state.placement.settings.default_follow_rules,
        );
        const existing = state.follows.find(
          (f) => f.data.subject === state.viewer.subject,
        );
        const payload: FollowData = {
          subject: state.viewer.subject,
          mode,
          kgiIds: defaults.kgiIds,
          nodeIds: state.viewer.administeredNodes,
          dutyIds: defaults.dutyIds,
          batchMinutes,
          everyTime,
        };
        if (existing) {
          await graphql(viewerToken, UPDATE_RECORD_MUTATION, {
            node: state.viewer.defaultNode,
            collectionName: COLLECTIONS.follow,
            id: existing.id,
            expectedVersion: existing.version,
            patch: payload,
          });
        } else {
          await graphql(viewerToken, INSERT_RECORD_MUTATION, {
            node: state.viewer.defaultNode,
            collectionName: COLLECTIONS.follow,
            data: payload,
          });
        }
        const refreshed = await loadState(viewerToken);
        return htmlResponse(
          renderReportHtml(
            refreshed.report,
            renderAlertBanner(
              `Saved follow preferences in default Node "${state.viewer.defaultNode}".`,
              "success",
            ),
          ),
        );
      }

      return htmlResponse(renderAlertBanner("Not found."), 404);
    } catch (err) {
      if (err instanceof AppApiError) {
        return htmlResponse(renderAlertBanner(err.message), err.status);
      }
      const msg = err instanceof Error ? err.message : String(err);
      return htmlResponse(
        renderAlertBanner(sanitizeMessage(msg, viewerToken)),
        500,
      );
    }
  };
}

export default {
  fetch: createHandler(),
};
