/** Aidash's own data, by kind, and the people in view. */

import type { PersonInfo } from "../domain/logic.ts";
import { AppApiError } from "../lib/app_api.ts";
import {
  type AppApi,
  isPlainObject,
  type Page,
  PAGE_SIZE,
  readAll,
} from "./client.ts";

const SORT_BY_ID = `[{ field: "id", valueType: TEXT, direction: ASC }]`;

/** Query text and row fields of each Aidash data kind Reports reads. */
const KIND_FIELDS = {
  decisions:
    "id kind node cardThreadId cardNumber waitingSince waitingSeconds link",
  tasks:
    "id threadId node threadTitle cardNumber parentId title status kanbanColumn startedByDuty runsScript goalJudgment completedAt",
  duties:
    "id node name enabled halt requester triggers { id kind topic everySeconds }",
  runs: "id taskId endedAt costNanocredits unpricedCalls",
  spend:
    "id scopeKind scopeRef period softLimitNanocredits hardLimitNanocredits spentNanocredits standing",
} as const;

type AidashKind = keyof typeof KIND_FIELDS;

const REPORT_KINDS_QUERY = `query Reports_kinds($limit: Int, $runsFilter: JSON) {
  decisions(limit: $limit, offset: 0, sort: ${SORT_BY_ID}) { items { ${KIND_FIELDS.decisions} } total }
  tasks(limit: $limit, offset: 0, sort: ${SORT_BY_ID}) { items { ${KIND_FIELDS.tasks} } total }
  duties(limit: $limit, offset: 0, sort: ${SORT_BY_ID}) { items { ${KIND_FIELDS.duties} } total }
  spend(limit: $limit, offset: 0, sort: ${SORT_BY_ID}) { items { ${KIND_FIELDS.spend} } total }
  runs(limit: $limit, offset: 0, filter: $runsFilter, sort: ${SORT_BY_ID}) { items { ${KIND_FIELDS.runs} } total }
}`;

function completePage<T extends { id: string }>(page: Page<T>): T[] | null {
  if (page.items.length < page.total) return null;
  const unique = new Map(page.items.map((item) => [item.id, item]));
  return unique.size === page.total ? [...unique.values()] : null;
}

/** Reads every Aidash kind a Report needs in one query, paging any longer one. */
export async function readReportKinds(
  client: AppApi,
  runsFilter: Record<string, unknown>,
): Promise<{
  decisions: RawDecision[];
  tasks: RawTask[];
  duties: RawDuty[];
  spend: RawBudget[];
  runs: RawRun[];
}> {
  const first = await client.graphql<{
    decisions: Page<RawDecision>;
    tasks: Page<RawTask>;
    duties: Page<RawDuty>;
    spend: Page<RawBudget>;
    runs: Page<RawRun>;
  }>(REPORT_KINDS_QUERY, { limit: PAGE_SIZE, runsFilter });
  const finish = <T extends { id: string }>(
    kind: AidashKind,
    page: Page<T>,
    filter: Record<string, unknown> | null = null,
  ): Promise<T[]> => {
    const done = completePage(page);
    return done ? Promise.resolve(done) : readKind<T>(client, kind, filter);
  };
  const [decisions, tasks, duties, spend, runs] = await Promise.all([
    finish("decisions", first.decisions),
    finish("tasks", first.tasks),
    finish("duties", first.duties),
    finish("spend", first.spend),
    finish("runs", first.runs, runsFilter),
  ]);
  return { decisions, tasks, duties, spend, runs };
}

export function readKind<T extends { id: string }>(
  client: AppApi,
  kind: AidashKind,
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
export async function readPeople(
  client: AppApi,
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

export const CONTEXT_QUERY = `query Reports_context {
  me { appKey }
  settings {
    viewer { subject displayName timeZone locale }
    tenant { name label defaultTimeZone }
    nodes { name isDefault }
  }
}`;

export interface RawContext {
  /** This person's key for what the app seals; see `domain/seal.ts`. */
  me: { appKey: string | null };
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

export interface RawDecision {
  id: string;
  kind: string;
  node: string | null;
  cardThreadId: string | null;
  cardNumber: number | null;
  waitingSeconds: number;
  link: string | null;
}

export interface RawTask {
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
  /** Only a script ran, such as this app's own measurement: no finished work. */
  runsScript: boolean;
  goalJudgment: string | null;
  completedAt: string | null;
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

export interface RawRun {
  id: string;
  taskId: string;
  endedAt: string | null;
  costNanocredits: number;
  unpricedCalls: number;
}

export interface RawBudget {
  id: string;
  scopeKind: string;
  scopeRef: string;
  period: string;
  softLimitNanocredits: number | null;
  hardLimitNanocredits: number | null;
  spentNanocredits: number;
  standing: string;
}

/**
 * Whether the person reads every Task of the Tenant. Aidash answers a read of
 * all of them completely or not at all, and does not say what is hidden.
 */
export async function readsEveryTask(client: AppApi): Promise<boolean> {
  try {
    await client.graphql(
      "query Reports_reads_every_task { tasks(coverage: COMPLETE, limit: 1) { total } }",
    );
    return true;
  } catch (err) {
    if (err instanceof AppApiError && err.code === "UNPROCESSABLE")
      return false;
    throw err;
  }
}
