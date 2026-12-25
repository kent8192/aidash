/** Reads everything one Report is about, and builds it. */

import {
  FOLLOW_TOPIC_PREFIX,
  openFollow,
  type OwnFollow,
} from "../domain/follow.ts";
import { fieldAuthors } from "../domain/history.ts";
import {
  administeredNodesOf,
  type BudgetStanding,
  buildReport,
  type DecisionItem,
  type DutyItem,
  type DutyStop,
  type FullReport,
  type GoalJudgment,
  type KgiData,
  type KpiData,
  monthStart,
  type PersonInfo,
  type RecordEntry,
  type ReportsPlacementSettings,
  type SpendEntry,
  type TaskItem,
  type ViewerContext,
} from "../domain/logic.ts";
import { type Seal, sealOf } from "../domain/seal.ts";
import type { AppApi } from "./client.ts";
import {
  type CollectionStatus,
  managedCollection,
  readCollections,
} from "./collections.ts";
import { readIndicatorRecords } from "./indicators.ts";
import {
  CONTEXT_QUERY,
  type RawBudget,
  type RawContext,
  type RawDecision,
  type RawDuty,
  type RawRun,
  type RawTask,
  readKind,
  readPeople,
} from "./kinds.ts";
import { readRecords, textEquals, withHistories } from "./records.ts";

const NANOCREDITS_PER_CREDIT = 1e9;

/** When a person last opened their Report. */
export const OPENED_RECORD_KIND = "aidash.reports.opened";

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

const GOAL_JUDGMENTS: Record<string, GoalJudgment> = {
  met: "met",
  not_yet: "not_yet_met",
  impossible: "impossible",
};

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
  client: AppApi,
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

/** What this person's own Records are sealed with. */
export function requireSeal(appKey: string | null): Promise<Seal> {
  if (!appKey) throw new Error("Aidash gave this app no key for this person.");
  return sealOf(appKey);
}

export interface LoadedReport {
  viewer: ViewerContext;
  people: PersonInfo[];
  collections: CollectionStatus[];
  kgis: RecordEntry<KgiData>[];
  kpis: RecordEntry<KpiData>[];
  duties: DutyItem[];
  tasks: TaskItem[];
  /** The viewer's own follows, ended ones included. */
  follows: OwnFollow[];
  seal: Seal;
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
  client: AppApi,
  { now, settings, opening = false }: LoadOptions,
): Promise<LoadedReport> {
  const { me, settings: context } =
    await client.graphql<RawContext>(CONTEXT_QUERY);
  const seal = await requireSeal(me.appKey);
  const locale = context.viewer.locale || "en";
  const subject = context.viewer.subject;
  const readableNodes = context.nodes.map((n) => n.name);
  // Null, never another Node: a default Node out of view stays out of view.
  const defaultNode = context.nodes.find((n) => n.isDefault)?.name ?? null;
  const tenantZone = context.tenant.defaultTimeZone || "UTC";

  // Markers come before the Records they guard: see `admit` in routes/request.ts.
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
  const taskItems = tasks
    .filter((t) => !t.runsScript)
    .map(
      (t): TaskItem => ({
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
        completedAt: t.completedAt,
        goalJudgment: GOAL_JUDGMENTS[t.goalJudgment ?? ""] ?? null,
      }),
    );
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
    follows: (
      await Promise.all(
        mine.map(async (record) => {
          const data = await openFollow(record, subject, seal);
          return data ? [{ record, data }] : [];
        }),
      )
    ).flat(),
    seal,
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
