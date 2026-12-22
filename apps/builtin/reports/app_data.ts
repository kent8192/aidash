/**
 * Everything Reports reads from the App API (#1868 d1).
 *
 * The App Server and the bundled Report Router share this module, so a notice
 * is always about the same Report the person sees. Each read carries the
 * caller's own token: Aidash decides what is in view, and this module never
 * widens it, stops at a first page, or pairs data with another version's writer.
 */

import { fieldAuthors, type RecordVersionRow } from "./history.ts";
import {
  administeredNodesOf,
  buildReport,
  type BudgetStanding,
  type CertificationData,
  COLLECTION_KINDS,
  type CollectionKind,
  type DecisionItem,
  type DutyItem,
  type DutyStop,
  finalKgi,
  type FullReport,
  type GoalJudgment,
  type IgnoredRecord,
  type KgiData,
  type KpiData,
  type MeasurementData,
  measurementsInPeriods,
  measurementWriter,
  monthStart,
  type PersonInfo,
  recordProblem,
  type RecordEntry,
  type ReportsPlacementSettings,
  type SpendEntry,
  type TaskItem,
  type ViewerContext,
} from "./logic.ts";
import { FOLLOW_TOPIC_PREFIX } from "./follow.ts";

const PAGE_SIZE = 1000;
const VERSION_PAGE = 100;
const BATCH_SIZE = 25;
const PAGING_ATTEMPTS = 3;
const NANOCREDITS_PER_CREDIT = 1e9;

/** Marks the Collections Reports may read and write. */
export const MARKER_RECORD_KIND = "aidash.reports.collection";
/** When a person last opened their Report. */
export const OPENED_RECORD_KIND = "aidash.reports.opened";

export class AppApiError extends Error {
  readonly code: string;
  readonly status: number;

  constructor(message: string, code: string, status: number) {
    super(message);
    this.code = code;
    this.status = status;
  }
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
    case "CONFLICT":
      return 409;
    case "INVALID":
    case "LIMIT_EXCEEDED":
      return 422;
    default:
      return 502;
  }
}

export interface AppApiClient {
  graphql<T>(query: string, variables?: Record<string, unknown>): Promise<T>;
}

export function createAppApiClient(options: {
  apiUrl: string;
  token: string;
  fetch: typeof globalThis.fetch;
}): AppApiClient {
  const endpoint = `${options.apiUrl.replace(/\/+$/, "")}/api/app`;
  const redact = (message: string) =>
    options.token ? message.replaceAll(options.token, "[redacted]") : message;
  return {
    async graphql<T>(
      query: string,
      variables: Record<string, unknown> = {},
    ): Promise<T> {
      let response: Response;
      try {
        response = await options.fetch(endpoint, {
          method: "POST",
          headers: {
            "content-type": "application/json",
            authorization: `Bearer ${options.token}`,
          },
          body: JSON.stringify({ query, variables }),
        });
      } catch (err) {
        throw new AppApiError(
          `App API unreachable: ${redact(err instanceof Error ? err.message : String(err))}`,
          "UPSTREAM",
          502,
        );
      }
      if (!response.ok) {
        const refused = response.status === 401 || response.status === 403;
        throw new AppApiError(
          `App API returned HTTP ${response.status}.`,
          response.status === 401
            ? "UNAUTHORIZED"
            : refused
              ? "FORBIDDEN"
              : "UPSTREAM",
          refused ? response.status : 502,
        );
      }
      let payload: {
        data?: T;
        errors?: Array<{ message: string; extensions?: { code?: string } }>;
      };
      try {
        payload = await response.json();
      } catch {
        throw new AppApiError("Invalid JSON from App API.", "UPSTREAM", 502);
      }
      if (payload.errors && payload.errors.length > 0) {
        const code = payload.errors[0].extensions?.code || "INTERNAL";
        throw new AppApiError(
          redact(payload.errors.map((e) => e.message).join("; ")),
          code,
          statusForErrorCode(code),
        );
      }
      if (!payload.data) {
        throw new AppApiError("Empty GraphQL data payload.", "UPSTREAM", 502);
      }
      return payload.data;
    },
  };
}

interface Page<T> {
  items: T[];
  total: number;
}

/**
 * Reads every page. The list may change between two pages, so the pages only
 * count once they add up to the total the last one names; otherwise the whole
 * read starts again, and after a few attempts fails rather than fall short.
 */
export async function readAll<T>(
  what: string,
  idOf: (item: T) => string,
  fetchPage: (limit: number, offset: number) => Promise<Page<T>>,
): Promise<T[]> {
  for (let attempt = 0; attempt < PAGING_ATTEMPTS; attempt += 1) {
    const found = new Map<string, T>();
    let offset = 0;
    while (true) {
      const page = await fetchPage(PAGE_SIZE, offset);
      for (const item of page.items) found.set(idOf(item), item);
      offset += page.items.length;
      if (offset >= page.total) {
        if (found.size === page.total) return [...found.values()];
        break;
      }
      if (page.items.length === 0) break;
    }
  }
  throw new AppApiError(
    `The list of ${what} kept changing while it was read. Try again.`,
    "UPSTREAM",
    502,
  );
}

const SORT_BY_ID = `[{ field: "id", valueType: TEXT, direction: ASC }]`;

/** Query text and row fields of each Aidash data kind Reports reads. */
const KIND_FIELDS = {
  decisions:
    "id kind node cardThreadId cardNumber waitingSince waitingSeconds link",
  tasks:
    "id threadId node threadTitle cardNumber parentId title status kanbanColumn startedByDuty",
  duties:
    "id node name enabled halt requester triggers { id kind topic everySeconds }",
  runs: "id taskId endedAt costNanocredits unpricedCalls",
  spend:
    "id scopeKind scopeRef period softLimitNanocredits hardLimitNanocredits spentNanocredits standing",
} as const;

export function readKind<T extends { id: string }>(
  client: AppApiClient,
  kind: keyof typeof KIND_FIELDS,
  filter: Record<string, unknown> | null = null,
): Promise<T[]> {
  const query = `query Reports_${kind}($limit: Int, $offset: Int, $filter: JSON) {
    ${kind}(limit: $limit, offset: $offset, filter: $filter, sort: ${SORT_BY_ID}) {
      items { ${KIND_FIELDS[kind]} }
      total
    }
  }`;
  return readAll<T>(
    kind,
    (item) => item.id,
    async (limit, offset) =>
      (
        await client.graphql<Record<string, Page<T>>>(query, {
          limit,
          offset,
          filter,
        })
      )[kind],
  );
}

interface RawMember {
  subject: string;
  displayName: string | null;
  nodeRoles: unknown;
  isTenantAdministrator: boolean;
}

interface RawAgent {
  node: string;
  id: string;
  version: string;
  name: unknown;
}

const PEOPLE_QUERY = `query Reports_people($limit: Int, $offset: Int) {
  people(limit: $limit, offset: $offset) {
    members { subject displayName nodeRoles isTenantAdministrator }
    agents { node id version name }
  }
}`;

/** People come without a total, so a short page is the only end there is. */
async function readPeople(
  client: AppApiClient,
  locale: string,
): Promise<PersonInfo[]> {
  const people = new Map<string, PersonInfo>();
  for (let offset = 0; ; offset += PAGE_SIZE) {
    const { people: page } = await client.graphql<{
      people: { members: RawMember[]; agents: RawAgent[] };
    }>(PEOPLE_QUERY, { limit: PAGE_SIZE, offset });
    for (const agent of page.agents) {
      if (people.has(agent.id)) continue;
      people.set(agent.id, {
        id: agent.id,
        displayName: localizedText(agent.name, locale, agent.id),
        kind: "agent",
        isTenantAdmin: false,
        nodeRoles: {},
      });
    }
    for (const member of page.members) {
      people.set(member.subject, {
        id: member.subject,
        displayName: member.displayName?.trim() || member.subject,
        kind: "member",
        isTenantAdmin: member.isTenantAdministrator === true,
        nodeRoles: parseNodeRoles(member.nodeRoles),
      });
    }
    if (page.members.length < PAGE_SIZE && page.agents.length < PAGE_SIZE) {
      return [...people.values()];
    }
  }
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function parseNodeRoles(raw: unknown): Record<string, string> {
  if (!isPlainObject(raw)) return {};
  return Object.fromEntries(
    Object.entries(raw).filter(
      (entry): entry is [string, string] =>
        typeof entry[1] === "string" && entry[1].trim() !== "",
    ),
  );
}

function localizedText(
  value: unknown,
  locale: string,
  fallback: string,
): string {
  if (typeof value === "string" && value.trim()) return value.trim();
  if (isPlainObject(value)) {
    for (const key of [locale, locale.split("-")[0], "en"]) {
      const text = value[key];
      if (typeof text === "string" && text.trim()) return text.trim();
    }
    const any = Object.values(value).find(
      (text) => typeof text === "string" && text.trim(),
    );
    if (typeof any === "string") return any.trim();
  }
  return fallback;
}

/** Runs one aliased query per batch of `items`; `alias` names each field. */
async function inBatches<I, R>(
  client: AppApiClient,
  name: string,
  items: readonly I[],
  field: (index: number) => {
    args: string;
    body: string;
    variables: (item: I) => Record<string, unknown>;
    types: Record<string, string>;
  },
): Promise<R[]> {
  const results: R[] = [];
  for (let start = 0; start < items.length; start += BATCH_SIZE) {
    const batch = items.slice(start, start + BATCH_SIZE);
    const declarations: string[] = [];
    const fields: string[] = [];
    const variables: Record<string, unknown> = {};
    batch.forEach((item, i) => {
      const spec = field(i);
      for (const [key, type] of Object.entries(spec.types)) {
        declarations.push(`$${key}${i}: ${type}`);
      }
      for (const [key, value] of Object.entries(spec.variables(item))) {
        variables[`${key}${i}`] = value;
      }
      fields.push(`f${i}: ${spec.args} { ${spec.body} }`);
    });
    const data = await client.graphql<Record<string, R>>(
      `query ${name}(${declarations.join(", ")}) { ${fields.join("\n")} }`,
      variables,
    );
    batch.forEach((_, i) => results.push(data[`f${i}`]));
  }
  return results;
}

interface RawVersion {
  version: number;
  changeKind: string;
  data: unknown;
  changedFields: string[];
  provenance: {
    changedBy: string | null;
    changedAt: string;
    runId: string | null;
    appVersionId: string | null;
    scriptToolVersion: string | null;
  } | null;
}

function toVersionRow(raw: RawVersion): RecordVersionRow {
  return {
    version: raw.version,
    changeKind: raw.changeKind.toLowerCase() as RecordVersionRow["changeKind"],
    data: isPlainObject(raw.data) ? raw.data : {},
    changedFields: raw.changedFields ?? [],
    changedBy: raw.provenance?.changedBy ?? null,
    changedAt: raw.provenance?.changedAt ?? "",
    runId: raw.provenance?.runId ?? null,
    appVersionId: raw.provenance?.appVersionId ?? null,
    scriptToolVersion: raw.provenance?.scriptToolVersion ?? null,
  };
}

interface RecordRef {
  node: string;
  collectionId: string;
  id: string;
}

/** The kept history of each Record, newest first, in bounded requests. */
async function readHistories(
  client: AppApiClient,
  refs: readonly RecordRef[],
): Promise<Map<string, RecordVersionRow[]>> {
  const histories = new Map<string, RecordVersionRow[]>();
  let open = refs.map((ref) => ({ ref, offset: 0 }));
  while (open.length > 0) {
    const pages = await inBatches<(typeof open)[number], RawVersion[]>(
      client,
      "Reports_recordVersions",
      open,
      (i) => ({
        args: `recordVersions(node: $node${i}, collectionId: $collection${i}, recordId: $record${i}, limit: ${VERSION_PAGE}, offset: $offset${i})`,
        body: "version changeKind data changedFields provenance { changedBy changedAt runId appVersionId scriptToolVersion }",
        types: {
          node: "String!",
          collection: "ID",
          record: "ID!",
          offset: "Int",
        },
        variables: ({ ref, offset }) => ({
          node: ref.node,
          collection: ref.collectionId,
          record: ref.id,
          offset,
        }),
      }),
    );
    const next: typeof open = [];
    pages.forEach((page, i) => {
      const { ref, offset } = open[i];
      const rows = histories.get(ref.id) ?? [];
      // A write between two pages shifts them by one; keep each version once.
      const known = new Set(rows.map((row) => row.version));
      rows.push(
        ...page.filter((row) => !known.has(row.version)).map(toVersionRow),
      );
      histories.set(ref.id, rows);
      if (page.length === VERSION_PAGE) {
        next.push({ ref, offset: offset + VERSION_PAGE });
      }
    });
    open = next;
  }
  return histories;
}

export interface RawRecord {
  id: string;
  version: number;
  data: Record<string, unknown>;
  createdAt: string;
  updatedAt: string;
}

export function readRecords(
  client: AppApiClient,
  node: string,
  collectionId: string,
  filter: Record<string, unknown> | null = null,
): Promise<RawRecord[]> {
  return readAll<RawRecord>(
    "Records",
    (record) => record.id,
    async (limit, offset) => {
      const { records } = await client.graphql<{
        records: { records: RawRecord[]; total: number };
      }>(
        `query Reports_records($node: String!, $collection: ID, $filter: JSON, $limit: Int, $offset: Int) {
          records(node: $node, collectionId: $collection, filter: $filter, limit: $limit, offset: $offset) {
            records { id version data createdAt updatedAt }
            total
          }
        }`,
        { node, collection: collectionId, filter, limit, offset },
      );
      return { items: records.records, total: records.total };
    },
  );
}

/**
 * Joins Records with their histories. Data and writers both come from the
 * history's newest version: the Record itself may have been read one write
 * earlier. A Record whose newest version is missing or a deletion is dropped.
 */
export async function withHistories(
  client: AppApiClient,
  node: string,
  collectionId: string,
  records: readonly RawRecord[],
): Promise<RecordEntry<Record<string, unknown>>[]> {
  const histories = await readHistories(
    client,
    records.map((record) => ({ node, collectionId, id: record.id })),
  );
  return records.flatMap((record) => {
    const versions = histories.get(record.id) ?? [];
    const [latest] = versions;
    if (
      !latest ||
      latest.version < record.version ||
      latest.changeKind === "deleted"
    ) {
      return [];
    }
    return [
      {
        id: record.id,
        node,
        version: latest.version,
        data: latest.data,
        createdAt: record.createdAt,
        updatedAt: latest.changedAt || record.updatedAt,
        versions,
      },
    ];
  });
}

function textEquals(field: string, value: string): Record<string, unknown> {
  return {
    condition: { field, value_type: "text", op: "exact", value },
  };
}

export interface CollectionStatus {
  node: string;
  kind: CollectionKind;
  /**
   * `managed`: Reports made this Collection or an administrator adopted it.
   * `foreign`: a Collection of that name exists, and is none of Reports' business.
   */
  state: "managed" | "foreign" | "missing";
  id: string | null;
  retentionDays: number | null;
  /** The marker Record, whose version guards admission against the limits. */
  marker: { id: string; version: number } | null;
}

interface RawCollection {
  id: string;
  name: string;
  retentionDays: number | null;
}

/**
 * Finds the Collections Reports may touch. A name is not enough: `measurement`
 * may be anyone's. A Collection counts only when it holds a marker Record that
 * names its own ID and was written through the Reports app.
 */
export async function readCollections(
  client: AppApiClient,
  nodes: readonly string[],
): Promise<CollectionStatus[]> {
  const listed = await inBatches<string, RawCollection[]>(
    client,
    "Reports_collections",
    nodes,
    (i) => ({
      args: `collections(node: $node${i})`,
      body: "id name retentionDays",
      types: { node: "String!" },
      variables: (node) => ({ node }),
    }),
  );
  const statuses = nodes.flatMap((node, i) =>
    COLLECTION_KINDS.map((kind): CollectionStatus => {
      const found = listed[i].find((c) => c.name === kind);
      return {
        node,
        kind,
        state: found ? "foreign" : "missing",
        id: found?.id ?? null,
        retentionDays: found?.retentionDays ?? null,
        marker: null,
      };
    }),
  );
  await Promise.all(
    statuses.map(async (status) => {
      if (!status.id) return;
      const markers = await withHistories(
        client,
        status.node,
        status.id,
        await readRecords(
          client,
          status.node,
          status.id,
          textEquals("recordKind", MARKER_RECORD_KIND),
        ),
      );
      const own = markers
        .filter(
          (marker) =>
            marker.data.collectionId === status.id &&
            marker.data.collectionKind === status.kind &&
            fieldAuthors(marker.versions, [
              "recordKind",
              "collectionKind",
              "collectionId",
            ]).every((author) => author.viaReports),
        )
        .sort((a, b) => a.id.localeCompare(b.id))[0];
      if (own) {
        status.state = "managed";
        status.marker = { id: own.id, version: own.version };
      }
    }),
  );
  return statuses;
}

export function managedCollection(
  collections: readonly CollectionStatus[],
  node: string | null,
  kind: CollectionKind,
): (CollectionStatus & { id: string }) | null {
  const found = collections.find(
    (c) => c.node === node && c.kind === kind && c.state === "managed",
  );
  return found?.id ? { ...found, id: found.id } : null;
}

export const CONTEXT_QUERY = `query Reports_context {
  settings {
    viewer { subject displayName timeZone locale }
    tenant { name label defaultTimeZone }
    nodes { name isDefault }
  }
}`;

export interface RawContext {
  settings: {
    viewer: {
      subject: string;
      displayName: string | null;
      timeZone: string | null;
      locale: string | null;
    };
    tenant: {
      name: string;
      label: string | null;
      defaultTimeZone: string | null;
    };
    nodes: Array<{ name: string; isDefault: boolean }>;
  };
}

interface RawDecision {
  id: string;
  kind: string;
  node: string | null;
  cardThreadId: string | null;
  cardNumber: number | null;
  waitingSeconds: number;
  link: string | null;
}

interface RawTask {
  id: string;
  threadId: string;
  node: string;
  threadTitle: string;
  cardNumber: number | null;
  parentId: string | null;
  title: string;
  status: string;
  kanbanColumn: string | null;
  startedByDuty: string | null;
  /**
   * The seam for the Goal judgment reader (#2075): add `goalJudgment` to
   * `KIND_FIELDS.tasks` once the App API serves it, and the section fills.
   */
  goalJudgment?: string | null;
}

export interface RawDuty {
  id: string;
  node: string;
  name: string;
  enabled: boolean;
  halt: string | null;
  requester: string;
  triggers: Array<{
    id: string | null;
    kind: string;
    topic: string | null;
    everySeconds: number | null;
  }>;
}

interface RawRun {
  id: string;
  taskId: string;
  endedAt: string | null;
  costNanocredits: number;
  unpricedCalls: number;
}

interface RawBudget {
  id: string;
  scopeKind: string;
  scopeRef: string;
  period: string;
  softLimitNanocredits: number | null;
  hardLimitNanocredits: number | null;
  spentNanocredits: number;
  standing: string;
}

const DUTY_STOPS: Record<string, DutyStop> = {
  requester_left: "requester_left",
  hard_limit: "hard_limit",
  failures: "repeated_trigger_failure",
};

/** The follow a Report Duty compares, by its own topic Trigger. */
export function followIdOf(duty: Pick<RawDuty, "triggers">): string | null {
  const topic = duty.triggers.find((t) =>
    t.topic?.startsWith(FOLLOW_TOPIC_PREFIX),
  )?.topic;
  return topic?.slice(FOLLOW_TOPIC_PREFIX.length) || null;
}

function toGoalJudgment(
  raw: string | null | undefined,
): GoalJudgment | null | undefined {
  if (raw === undefined) return undefined;
  const value = raw?.toLowerCase();
  return value === "met" || value === "not_yet_met" || value === "impossible"
    ? value
    : null;
}

function credits(nanocredits: number | null): number | null {
  return nanocredits === null ? null : nanocredits / NANOCREDITS_PER_CREDIT;
}

/** The Duty whose request a Task belongs to, through its parents. */
function dutyOfTask(
  taskId: string,
  tasks: ReadonlyMap<string, RawTask>,
): string | null {
  const visited = new Set<string>();
  let current = tasks.get(taskId);
  while (current && !visited.has(current.id)) {
    if (current.startedByDuty) return current.startedByDuty;
    visited.add(current.id);
    current = current.parentId ? tasks.get(current.parentId) : undefined;
  }
  return null;
}

/** The Records of the follow Collection that name `subject`. */
export async function readOwnRecords(
  client: AppApiClient,
  collection: { node: string; id: string } | null,
  subject: string,
): Promise<RecordEntry<Record<string, unknown>>[]> {
  if (!collection) return [];
  return withHistories(
    client,
    collection.node,
    collection.id,
    await readRecords(
      client,
      collection.node,
      collection.id,
      textEquals("subject", subject),
    ),
  );
}

export interface OpenedRecord {
  id: string;
  version: number;
  openedAt: string;
  previousOpenedAt: string | null;
}

/** The viewer's own opening times, if Reports itself wrote them. */
function ownOpened(
  entries: readonly RecordEntry<Record<string, unknown>>[],
  subject: string,
): OpenedRecord | null {
  for (const entry of entries) {
    const { data } = entry;
    if (
      data.subject !== subject ||
      typeof data.openedAt !== "string" ||
      !fieldAuthors(entry.versions, [
        "recordKind",
        "subject",
        "openedAt",
        "previousOpenedAt",
      ]).every((author) => author.viaReports && author.id === subject)
    ) {
      continue;
    }
    return {
      id: entry.id,
      version: entry.version,
      openedAt: data.openedAt,
      previousOpenedAt:
        typeof data.previousOpenedAt === "string"
          ? data.previousOpenedAt
          : null,
    };
  }
  return null;
}

export interface LoadedReport {
  viewer: ViewerContext;
  people: PersonInfo[];
  collections: CollectionStatus[];
  kgis: RecordEntry<KgiData>[];
  kpis: RecordEntry<KpiData>[];
  duties: DutyItem[];
  tasks: TaskItem[];
  /** The viewer's follow Records, not yet checked for who wrote them. */
  follows: RecordEntry<Record<string, unknown>>[];
  opened: OpenedRecord | null;
  report: FullReport;
}

export interface LoadOptions {
  now: Date;
  settings: ReportsPlacementSettings;
  /** Compare with when this Report was opened last, not the time before. */
  opening?: boolean;
}

export async function loadReport(
  client: AppApiClient,
  { now, settings, opening = false }: LoadOptions,
): Promise<LoadedReport> {
  const { settings: context } = await client.graphql<RawContext>(CONTEXT_QUERY);
  const locale = context.viewer.locale || "en";
  const subject = context.viewer.subject;
  const readableNodes = context.nodes.map((n) => n.name);
  // Null, never another Node: a default Node out of view stays out of view.
  const defaultNode = context.nodes.find((n) => n.isDefault)?.name ?? null;
  const tenantZone = context.tenant.defaultTimeZone || "UTC";

  // Markers come before the Records they guard: see `admit` in server.ts.
  const [people, collections] = await Promise.all([
    readPeople(client, locale),
    readCollections(client, readableNodes),
  ]);
  const self = people.find((p) => p.id === subject);
  const viewer: ViewerContext = {
    subject,
    displayName: context.viewer.displayName?.trim() || subject,
    timeZone: context.viewer.timeZone || tenantZone,
    locale,
    tenantName: context.tenant.label?.trim() || context.tenant.name,
    tenantDefaultTimeZone: tenantZone,
    defaultNode,
    readableNodes,
    isTenantAdmin: self?.isTenantAdmin ?? false,
    administeredNodes: administeredNodesOf(self).filter((n) =>
      readableNodes.includes(n),
    ),
  };

  const mine = await readOwnRecords(
    client,
    managedCollection(collections, defaultNode, "follow"),
    subject,
  );
  const opened = ownOpened(
    mine.filter((r) => r.data.recordKind === OPENED_RECORD_KIND),
    subject,
  );
  const previousReportAt = opened
    ? opening
      ? opened.openedAt
      : opened.previousOpenedAt
    : null;
  const previous = previousReportAt ? new Date(previousReportAt) : null;
  const runsSince = new Date(
    Math.min(
      monthStart(now, viewer.timeZone).getTime(),
      previous ? monthStart(previous, viewer.timeZone).getTime() : Infinity,
    ),
  );

  const [decisions, tasks, duties, budgets, runs, records] = await Promise.all([
    readKind<RawDecision>(client, "decisions"),
    readKind<RawTask>(client, "tasks"),
    readKind<RawDuty>(client, "duties"),
    readKind<RawBudget>(client, "spend"),
    readKind<RawRun>(client, "runs", {
      or: [
        {
          condition: {
            field: "endedAt",
            value_type: "datetime",
            op: "gte",
            value: runsSince.toISOString(),
          },
        },
        { condition: { field: "endedAt", op: "isnull" } },
      ],
    }),
    readIndicatorRecords(client, collections, {
      now,
      previous,
      viewer,
      people,
    }),
  ]);

  const rawTasks = new Map(tasks.map((t) => [t.id, t]));
  const lastRunEnd = new Map<string, string>();
  for (const run of runs) {
    const seen = lastRunEnd.get(run.taskId);
    if (run.endedAt && (!seen || Date.parse(run.endedAt) > Date.parse(seen))) {
      lastRunEnd.set(run.taskId, run.endedAt);
    }
  }
  const taskItems = tasks.map((t): TaskItem => {
    const goalJudgment = toGoalJudgment(t.goalJudgment);
    return {
      id: t.id,
      title: t.title,
      node: t.node,
      cardId: t.threadId,
      cardTitle:
        t.cardNumber === null
          ? t.threadTitle
          : `#${t.cardNumber} ${t.threadTitle}`,
      dutyId: t.startedByDuty,
      status: t.status,
      column: t.kanbanColumn ?? "",
      completedAt: lastRunEnd.get(t.id) ?? null,
      ...(goalJudgment === undefined ? {} : { goalJudgment }),
    };
  });
  const dutyItems = duties.map(
    (d): DutyItem => ({
      id: d.id,
      name: d.name,
      node: d.node,
      requesterId: d.requester,
      enabled: d.enabled,
      stoppedReason: d.halt ? (DUTY_STOPS[d.halt] ?? null) : null,
      reportFollowId: followIdOf(d),
    }),
  );

  const report = buildReport({
    viewer,
    settings,
    now,
    previousReportAt,
    people,
    ...records,
    decisions: decisions.map(
      (d): DecisionItem => ({
        id: d.id,
        kind: d.kind,
        title: d.cardNumber === null ? undefined : `${d.kind} #${d.cardNumber}`,
        cardId: d.cardThreadId,
        node: d.node,
        waitedSeconds: d.waitingSeconds,
        link: d.link,
      }),
    ),
    tasks: taskItems,
    duties: dutyItems,
    spend: {
      currency: "USD",
      entries: runs.map(
        (run): SpendEntry => ({
          dutyId: dutyOfTask(run.taskId, rawTasks),
          amount: run.costNanocredits / NANOCREDITS_PER_CREDIT,
          endedAt: run.endedAt,
          unpricedCalls: run.unpricedCalls,
        }),
      ),
      budgets: budgets.map((b) => toBudget(b, viewer, dutyItems, people)),
    },
  });

  return {
    viewer,
    people,
    collections,
    kgis: records.kgis,
    kpis: records.kpis,
    duties: dutyItems,
    tasks: taskItems,
    follows: mine.filter((r) => r.data.recordKind !== OPENED_RECORD_KIND),
    opened,
    report,
  };
}

function toBudget(
  raw: RawBudget,
  viewer: ViewerContext,
  duties: readonly DutyItem[],
  people: readonly PersonInfo[],
): BudgetStanding {
  const duty = duties.find((d) => d.id === raw.scopeRef);
  const [scope, label, node]: [BudgetStanding["scope"], string, string | null] =
    raw.scopeKind === "tenant"
      ? ["tenant", viewer.tenantName, null]
      : raw.scopeKind === "node"
        ? ["node", raw.scopeRef, raw.scopeRef]
        : raw.scopeKind === "duty"
          ? ["duty", duty?.name ?? raw.scopeRef, duty?.node ?? null]
          : [
              "self",
              people.find((p) => p.id === raw.scopeRef)?.displayName ??
                raw.scopeRef,
              null,
            ];
  return {
    scope,
    ref: `${raw.scopeRef}/${raw.id}`,
    label,
    node,
    period: raw.period,
    spent: raw.spentNanocredits / NANOCREDITS_PER_CREDIT,
    softLimit: credits(raw.softLimitNanocredits),
    hardLimit: credits(raw.hardLimitNanocredits),
    standing:
      raw.standing === "hard" || raw.standing === "soft"
        ? raw.standing
        : "under",
  };
}

interface IndicatorRecords {
  kgis: RecordEntry<KgiData>[];
  kpis: RecordEntry<KpiData>[];
  measurements: RecordEntry<MeasurementData>[];
  certifications: RecordEntry<CertificationData>[];
  ignoredRecords: IgnoredRecord[];
}

async function readIndicatorRecords(
  client: AppApiClient,
  collections: readonly CollectionStatus[],
  scope: {
    now: Date;
    previous: Date | null;
    viewer: ViewerContext;
    people: readonly PersonInfo[];
  },
): Promise<IndicatorRecords> {
  const result: IndicatorRecords = {
    kgis: [],
    kpis: [],
    measurements: [],
    certifications: [],
    ignoredRecords: [],
  };
  const peopleById = new Map(scope.people.map((p) => [p.id, p]));

  /** Keeps what is a Record of `kind`, and says what was left out. */
  function valid<T extends { id: string; data: Record<string, unknown> }>(
    kind: "kgi" | "kpi" | "measurement" | "certification",
    node: string,
    records: readonly T[],
  ): T[] {
    return records.filter((record) => {
      if (record.data.recordKind === MARKER_RECORD_KIND) return false;
      const reason = recordProblem(kind, record.data);
      if (reason) {
        result.ignoredRecords.push({ kind, id: record.id, node, reason });
      }
      return reason === null;
    });
  }

  await Promise.all(
    scope.viewer.readableNodes.map(async (node) => {
      async function load<T>(
        kind: "kgi" | "kpi" | "certification",
      ): Promise<RecordEntry<T>[]> {
        const collection = managedCollection(collections, node, kind);
        if (!collection) return [];
        const records = await withHistories(
          client,
          node,
          collection.id,
          await readRecords(client, node, collection.id),
        );
        return valid(kind, node, records) as unknown as RecordEntry<T>[];
      }
      const measured = managedCollection(collections, node, "measurement");
      const [kgis, kpis, certifications, rawMeasurements] = await Promise.all([
        load<KgiData>("kgi"),
        load<KpiData>("kpi"),
        load<CertificationData>("certification"),
        measured ? readRecords(client, node, measured.id) : [],
      ]);
      result.kgis.push(...kgis);
      result.kpis.push(...kpis);
      result.certifications.push(...certifications);
      if (!measured) return;

      const indicators = [
        ...kgis.map((k) => finalKgi(k, scope.viewer.defaultNode, peopleById)),
        ...kpis,
      ];
      result.measurements.push(
        ...(await readMeasurements(
          client,
          node,
          measured.id,
          valid("measurement", node, rawMeasurements),
          indicators,
          scope,
          peopleById,
        )),
      );
    }),
  );
  return result;
}

/**
 * Measurements with their histories, for the Records a Report can use: those in
 * the periods it shows, and before them as many as it takes to find each
 * indicator's last good value. Thirteen months of values stay unread.
 */
async function readMeasurements(
  client: AppApiClient,
  node: string,
  collectionId: string,
  records: readonly RawRecord[],
  indicators: readonly (RecordEntry<KgiData> | RecordEntry<KpiData>)[],
  scope: { now: Date; previous: Date | null; viewer: ViewerContext },
  peopleById: ReadonlyMap<string, PersonInfo>,
): Promise<RecordEntry<MeasurementData>[]> {
  const loaded = new Map<string, RecordEntry<MeasurementData>>();
  const tried = new Set<string>();
  const load = async (ids: ReadonlySet<string>) => {
    const missing = records.filter((r) => ids.has(r.id) && !tried.has(r.id));
    for (const record of missing) tried.add(record.id);
    for (const entry of await withHistories(
      client,
      node,
      collectionId,
      missing,
    )) {
      if (recordProblem("measurement", entry.data)) continue;
      loaded.set(entry.id, entry as unknown as RecordEntry<MeasurementData>);
    }
  };
  const unverified = records.map(
    (record) =>
      ({
        ...record,
        node,
        versions: [],
      }) as unknown as RecordEntry<MeasurementData>,
  );
  const moments = scope.previous ? [scope.now, scope.previous] : [scope.now];
  await load(
    new Set(
      indicators.flatMap((indicator) =>
        measurementsInPeriods(
          indicator,
          unverified,
          scope.viewer.tenantDefaultTimeZone,
          moments,
        ).map((m) => m.id),
      ),
    ),
  );

  const byIndicator = new Map<string, RecordEntry<MeasurementData>[]>();
  for (const record of unverified) {
    const list = byIndicator.get(record.data.indicatorId) ?? [];
    list.push(record);
    byIndicator.set(record.data.indicatorId, list);
  }
  for (const indicator of indicators) {
    const newestFirst = (byIndicator.get(indicator.id) ?? []).sort(
      (a, b) => Date.parse(b.data.measuredAt) - Date.parse(a.data.measuredAt),
    );
    const kgi = "scope" in indicator.data;
    const isGood = (id: string) => {
      const entry = loaded.get(id);
      if (!entry || entry.data.status === "failed") return false;
      const writer = measurementWriter(entry, peopleById);
      return !kgi || writer === "person" || writer === "script_tool";
    };
    for (let start = 0; start < newestFirst.length; start += BATCH_SIZE) {
      const step = newestFirst.slice(start, start + BATCH_SIZE);
      await load(new Set(step.map((m) => m.id)));
      if (step.some((m) => isGood(m.id))) break;
    }
  }
  return [...loaded.values()];
}
