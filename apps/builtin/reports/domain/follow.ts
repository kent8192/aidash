/**
 * What one Report Duty follows, and how two firings are compared (#1868 d15-d19).
 *
 * Each Report Duty has a follow Record of its own, so a person may hold several
 * with different scopes. The Duty and the Record find each other through the
 * Duty's topic Trigger, `reports.follow.<Record id>`.
 *
 * Pure except for hashing: no I/O, no clock, no model.
 */

import { fieldAuthors } from "./history.ts";
import { messages } from "./i18n.ts";
import type { Seal } from "./seal.ts";
import type {
  DefaultFollowRules,
  DutyItem,
  EvaluatedKgi,
  FullReport,
  RecordEntry,
  TaskItem,
} from "./logic.ts";

export const FOLLOW_RECORD_KIND = "aidash.reports.follow";
export const FOLLOW_TOPIC_PREFIX = "reports.follow.";
export const MIN_BATCH_MINUTES = 1;
export const MAX_BATCH_MINUTES = 10_080;

export interface FollowData {
  recordKind: typeof FOLLOW_RECORD_KIND;
  subject: string;
  name: string;
  mode: "all_followed" | "selected";
  /** What was chosen; stored sealed, for it names other Nodes and their items. */
  kgiIds: string[];
  nodeIds: string[];
  dutyIds: string[];
  /** Which defaults "everything followed" means, fixed when it was chosen. */
  rules: Pick<
    DefaultFollowRules,
    "tenant_kgis" | "administered_node_kgis" | "requested_duties"
  >;
  /** Null notifies on every Duty completion. */
  batchMinutes: number | null;
  timeZone: string;
  /** The dashboard page a notice opens. */
  link: string;
  /** The Placement of that page, whose settings the Router reads each time. */
  placementId: string;
  status: "active" | "ended";
  /** Set when what was chosen can no longer be opened: it must be chosen again. */
  unreadable?: true;
  router?: RouterState;
}

/** What the Router remembers between firings. */
export interface RouterState {
  /** `<item>:<state>` hashes, only to keep them short. */
  seen: string[];
  comparedAt: string;
  /**
   * The interval that gathers completions. It is saved before its Delayed Event
   * is asked for, so of several firings at once one decides when it ends.
   */
  batch: { deliverAt: string; asked: boolean } | null;
  lastPaceOn: string | null;
  /**
   * The key of a notice that perhaps rang nowhere yet. A firing that finds it
   * sends the notice again under this key, and Aidash rings once per key. Not
   * even a count is kept: the follower may have lost what it was about.
   */
  pending: string | null;
  /** The Duty bound to this Follow's Router state and notice keys. */
  dutyId?: string | null;
  /** The Duty that saved `pending` and therefore owns its notice identity. */
  pendingDutyId?: string | null;
}

const FOLLOW_FIELDS = [
  "recordKind",
  "subject",
  "name",
  "mode",
  "selection",
  "rules",
  "batchMinutes",
  "timeZone",
  "link",
  "placementId",
  "status",
] as const;

function isTextList(value: unknown): value is string[] {
  return (
    Array.isArray(value) && value.every((item) => typeof item === "string")
  );
}

function isBatch(value: unknown): value is RouterState["batch"] {
  if (value === null) return true;
  const { deliverAt, asked } = value as Record<string, unknown>;
  return typeof deliverAt === "string" && typeof asked === "boolean";
}

function parseRouterState(value: unknown): RouterState | null {
  if (typeof value !== "object" || value === null) return null;
  const state = value as Record<string, unknown>;
  const {
    batch = null,
    lastPaceOn = null,
    pending = null,
    dutyId = null,
    pendingDutyId = null,
  } = state;
  if (
    !isTextList(state.seen) ||
    typeof state.comparedAt !== "string" ||
    !isBatch(batch) ||
    !(lastPaceOn === null || typeof lastPaceOn === "string") ||
    !(pending === null || typeof pending === "string") ||
    !(dutyId === null || typeof dutyId === "string") ||
    !(pendingDutyId === null || typeof pendingDutyId === "string")
  ) {
    return null;
  }
  return {
    seen: state.seen,
    comparedAt: state.comparedAt,
    batch,
    lastPaceOn,
    pending,
    ...(dutyId !== null ? { dutyId } : {}),
    ...(pendingDutyId !== null ? { pendingDutyId } : {}),
  };
}

/** `data` as its Record holds it; what others may not learn is sealed. */
export async function storedFollow(
  follow: FollowData,
  seal: Seal,
): Promise<Record<string, unknown>> {
  const { kgiIds, nodeIds, dutyIds, router, ...rest } = follow;
  const open: Record<string, unknown> = { ...rest };
  delete open.unreadable;
  return {
    ...open,
    selection: await seal.close("selection", { kgiIds, nodeIds, dutyIds }),
    ...(router ? await storedState(router, seal) : {}),
  };
}

/** The patch that saves what the Router remembers. */
export async function storedState(
  router: RouterState,
  seal: Seal,
): Promise<{ router: string }> {
  return { router: await seal.close("router", router) };
}

/**
 * The follow in `record`, or null unless `subject` wrote every part of it
 * themselves. A `subject` field alone proves nothing: anyone who may write to
 * the default Node can put a name there.
 */
export async function openFollow(
  record: RecordEntry<Record<string, unknown>>,
  subject: string,
  seal: Seal,
): Promise<FollowData | null> {
  const data = record.data;
  const batchMinutes = data.batchMinutes ?? null;
  if (
    data.recordKind !== FOLLOW_RECORD_KIND ||
    data.subject !== subject ||
    typeof data.name !== "string" ||
    (data.mode !== "all_followed" && data.mode !== "selected") ||
    typeof data.rules !== "object" ||
    data.rules === null ||
    !(
      batchMinutes === null ||
      (Number.isInteger(batchMinutes) &&
        (batchMinutes as number) >= MIN_BATCH_MINUTES &&
        (batchMinutes as number) <= MAX_BATCH_MINUTES)
    ) ||
    typeof data.timeZone !== "string" ||
    typeof data.link !== "string" ||
    typeof data.placementId !== "string" ||
    (data.status !== "active" && data.status !== "ended")
  ) {
    return null;
  }
  const written = fieldAuthors(record.versions, FOLLOW_FIELDS).every(
    (author) => author.kind === "person" && author.id === subject,
  );
  if (!written) return null;
  const [stateAuthor] = fieldAuthors(record.versions, ["router"]);
  const trusted =
    stateAuthor.id === subject &&
    (stateAuthor.kind === "script_tool" || stateAuthor.kind === "person");
  const { router: storedRouter, selection, ...rest } = data;
  const router = trusted
    ? parseRouterState(await seal.open("router", storedRouter))
    : null;
  const chosen = ((await seal.open("selection", selection)) ?? {}) as Record<
    string,
    unknown
  >;
  const readable =
    isTextList(chosen.kgiIds) &&
    isTextList(chosen.nodeIds) &&
    isTextList(chosen.dutyIds);
  return {
    ...(rest as unknown as FollowData),
    kgiIds: readable ? (chosen.kgiIds as string[]) : [],
    nodeIds: readable ? (chosen.nodeIds as string[]) : [],
    dutyIds: readable ? (chosen.dutyIds as string[]) : [],
    ...(readable ? {} : { unreadable: true as const }),
    batchMinutes: batchMinutes as number | null,
    ...(router ? { router } : {}),
  };
}

export interface FollowedItem {
  key: string;
  state: string;
  label: string;
}

/** A Report with the Duties and Tasks its rows came from. */
export interface FollowSource {
  /** Whose language the items are worded in. */
  viewer: { locale: string };
  report: FullReport;
  duties: readonly DutyItem[];
  tasks: readonly TaskItem[];
}

interface Scope {
  all: boolean;
  kgi(kgi: { id: string; node: string; scope: "tenant" | "node" }): boolean;
  duty(id: string | null | undefined): boolean;
  node(node: string | null): boolean;
}

function scopeOf(follow: FollowData, source: FollowSource): Scope {
  const { viewer } = source.report;
  const dutyById = new Map(source.duties.map((d) => [d.id, d]));
  if (follow.mode === "all_followed") {
    return {
      all: true,
      kgi: (k) =>
        k.scope === "tenant"
          ? follow.rules.tenant_kgis
          : follow.rules.administered_node_kgis &&
            viewer.administeredNodes.includes(k.node),
      duty: (id) =>
        follow.rules.requested_duties &&
        id !== null &&
        id !== undefined &&
        dutyById.get(id)?.requesterId === viewer.subject,
      node: () => false,
    };
  }
  const nodes = new Set(follow.nodeIds);
  const kgis = new Set(follow.kgiIds);
  const duties = new Set(follow.dutyIds);
  return {
    all: false,
    kgi: (k) => kgis.has(k.id) || nodes.has(k.node),
    duty: (id) => {
      if (id === null || id === undefined) return false;
      const node = dutyById.get(id)?.node;
      return duties.has(id) || (node !== undefined && nodes.has(node));
    },
    node: (node) => node !== null && nodes.has(node),
  };
}

export function followedKgis(
  follow: FollowData,
  source: FollowSource,
): EvaluatedKgi[] {
  return source.report.kgis.filter(scopeOf(follow, source).kgi);
}

/** The Duties whose Task completions this follow listens to. */
export function followedDuties(
  follow: FollowData,
  source: FollowSource,
): DutyItem[] {
  const scope = scopeOf(follow, source);
  // A Report Duty that waited on Report Duties would answer itself.
  return source.duties.filter((d) => !d.reportFollowId && scope.duty(d.id));
}

function show(value: number | null): string {
  return value === null ? "—" : String(value);
}

/**
 * Everything the follower follows, each with the state whose change is news.
 * Pace is left out: it moves with the clock, and the daily check tells it.
 */
export function followedItems(
  follow: FollowData,
  source: FollowSource,
): FollowedItem[] {
  const m = messages(source.viewer.locale);
  const goalWord = {
    met: m.goalMet,
    not_yet_met: m.goalNotYet,
    impossible: m.goalImpossible,
  };
  const budgetWord = {
    ok: m.budgetOk,
    soft_limit: m.budgetSoft,
    hard_limit: m.budgetHard,
  };
  const { report } = source;
  const scope = scopeOf(follow, source);
  const items: FollowedItem[] = [];
  const kgiById = new Map(report.kgis.map((k) => [k.id, k]));
  const followsKgi = (id: string | undefined) => {
    const kgi = id === undefined ? undefined : kgiById.get(id);
    return kgi !== undefined && scope.kgi(kgi);
  };
  const dutyOfCard = new Map<string, string | null>();
  for (const task of source.tasks) {
    if (task.dutyId || !dutyOfCard.has(task.cardId)) {
      dutyOfCard.set(task.cardId, task.dutyId);
    }
  }

  for (const decision of report.pendingDecisions) {
    const takeover = decision.id.startsWith("kgi-takeover:")
      ? decision.id.slice("kgi-takeover:".length)
      : undefined;
    const followed =
      scope.all ||
      scope.node(decision.node) ||
      followsKgi(takeover) ||
      scope.duty(decision.cardId ? dutyOfCard.get(decision.cardId) : null);
    if (!followed) continue;
    items.push({
      key: `decision:${decision.cardId ?? decision.id}`,
      state: "pending",
      label: m.noticeWaiting(
        decision.title ?? m.decisionKinds[decision.kind] ?? m.decisionOther,
      ),
    });
  }
  for (const kgi of report.kgis.filter(scope.kgi)) {
    items.push({
      key: `kgi:${kgi.id}`,
      state: JSON.stringify([
        kgi.currentValue,
        kgi.target,
        kgi.lifecycle,
        kgi.latestFailedAt !== null,
        kgi.certification.state,
      ]),
      label: `KGI ${kgi.name}: ${show(kgi.currentValue)} ${kgi.unit}`,
    });
  }
  for (const kpi of [...report.certifiedKpis, ...report.uncertifiedKpis]) {
    if (
      !scope.node(kpi.node) &&
      !scope.duty(kpi.dutyId) &&
      !followsKgi(kpi.kgiId)
    ) {
      continue;
    }
    items.push({
      key: `kpi:${kpi.id}`,
      state: JSON.stringify([
        kpi.currentValue,
        kpi.target,
        kpi.kgiEnded,
        kpi.latestFailedAt !== null,
        kpi.certification.state,
      ]),
      label: `KPI ${kpi.name}: ${show(kpi.currentValue)} ${kpi.unit}`,
    });
  }
  for (const stop of report.stoppedWork) {
    // A failed measurement is already part of its indicator's state.
    if (stop.kind === "failed_measurement") continue;
    if (
      !scope.node(stop.node) &&
      !scope.duty(stop.dutyId) &&
      !(scope.all && stop.kind === "hard_limit")
    ) {
      continue;
    }
    items.push({
      key: `stopped:${stop.id}`,
      state: stop.dutyStop ?? "stopped",
      label: `${m.stoppedKinds[stop.kind]}: ${stop.title}`,
    });
  }
  const heard = new Set(followedDuties(follow, source).map((d) => d.id));
  for (const row of report.dutyFinishedTasks) {
    if (!heard.has(row.dutyId)) continue;
    items.push({
      key: `duty:${row.dutyId}`,
      state: String(row.finishedCount),
      label: m.noticeFinished(row.dutyName, row.finishedCount),
    });
  }
  for (const goal of report.goalJudgments) {
    if (!scope.node(goal.node) && !scope.duty(goal.dutyId)) continue;
    items.push({
      key: `goal:${goal.taskId}`,
      state: goal.judgment,
      label: `${goal.title}: ${goalWord[goal.judgment]}`,
    });
  }
  for (const budget of report.spend.budgets) {
    const followed =
      scope.all ||
      (budget.scope === "node" && scope.node(budget.node)) ||
      (budget.scope === "duty" && scope.duty(budget.ref.split("/")[0]));
    if (!followed) continue;
    items.push({
      key: `budget:${budget.ref}`,
      state: budget.status,
      label: `Budget ${budget.label}: ${budgetWord[budget.status]}`,
    });
  }
  return items;
}

async function shortHash(text: string): Promise<string> {
  const digest = await crypto.subtle.digest(
    "SHA-256",
    new TextEncoder().encode(text),
  );
  return [...new Uint8Array(digest).slice(0, 8)]
    .map((byte) => byte.toString(16).padStart(2, "0"))
    .join("");
}

export interface Comparison {
  seen: string[];
  /** Labels of items that are new or whose state changed. */
  changed: string[];
}

/**
 * Compares `items` with what the previous firing saw. What is missing now is
 * never told, not even as a number: the follower may have lost the right to it.
 */
export async function compareItems(
  previous: readonly string[] | null,
  items: readonly FollowedItem[],
): Promise<Comparison> {
  const before = new Map(
    (previous ?? []).map((entry): [string, string] => {
      const at = entry.indexOf(":");
      return [entry.slice(0, at), entry.slice(at + 1)];
    }),
  );
  const seen: string[] = [];
  const changed: string[] = [];
  for (const item of items) {
    const key = await shortHash(item.key);
    const state = await shortHash(`${item.key}\n${item.state}`);
    seen.push(`${key}:${state}`);
    if (previous && before.get(key) !== state) changed.push(item.label);
  }
  return { seen: seen.sort(), changed };
}

export async function initialRouterState(
  follow: FollowData,
  source: FollowSource,
  now: Date,
): Promise<RouterState> {
  const { seen } = await compareItems(null, followedItems(follow, source));
  return {
    seen,
    comparedAt: now.toISOString(),
    batch: null,
    lastPaceOn: null,
    pending: null,
  };
}

/** One of the viewer's follows, with the Record it is stored in. */
export interface OwnFollow {
  record: RecordEntry<Record<string, unknown>>;
  data: FollowData;
}
