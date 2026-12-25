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
  kgiIds: string[];
  nodeIds: string[];
  dutyIds: string[];
  /** Which defaults "everything followed" means, fixed when it was chosen. */
  rules: Pick<
    DefaultFollowRules,
    | "tenant_kgis"
    | "administered_node_kgis"
    | "requested_duties"
    // The Router cannot read the Placement, so the page keeps this one current.
    | "default_pace_threshold_ratio"
  >;
  /** Null notifies on every Duty completion. */
  batchMinutes: number | null;
  timeZone: string;
  /** The dashboard page a notice opens. */
  link: string;
  status: "active" | "ended";
  router?: RouterState;
}

/** What the Router remembers between firings. */
export interface RouterState {
  /**
   * `<item>:<state>` hashes. The default Node's readers can read this Record,
   * so it holds neither names nor values, and each hash is keyed with an ID that
   * only the item's own Node shows: a value cannot be guessed from its hash.
   */
  seen: string[];
  comparedAt: string;
  batchDeliverAt: string | null;
  lastPaceOn: string | null;
  /**
   * Changes compared but perhaps not told yet. A firing that finds them sends
   * their notice again under the same key, and Aidash rings once per key.
   */
  pending: { count: number; key: string } | null;
}

const FOLLOW_FIELDS = [
  "recordKind",
  "subject",
  "name",
  "mode",
  "kgiIds",
  "nodeIds",
  "dutyIds",
  "rules",
  "batchMinutes",
  "timeZone",
  "link",
  "status",
] as const;

function isTextList(value: unknown): value is string[] {
  return (
    Array.isArray(value) && value.every((item) => typeof item === "string")
  );
}

function isPending(value: unknown): value is RouterState["pending"] {
  if (value === null) return true;
  const { count, key } = value as Record<string, unknown>;
  return Number.isInteger(count) && typeof key === "string";
}

/** Reads stored state. A merge patch drops nulls, so absent means null here. */
function parseRouterState(value: unknown): RouterState | null {
  if (typeof value !== "object" || value === null) return null;
  const state = value as Record<string, unknown>;
  const { batchDeliverAt = null, lastPaceOn = null, pending = null } = state;
  if (
    !isTextList(state.seen) ||
    typeof state.comparedAt !== "string" ||
    !(batchDeliverAt === null || typeof batchDeliverAt === "string") ||
    !(lastPaceOn === null || typeof lastPaceOn === "string") ||
    !isPending(pending)
  ) {
    return null;
  }
  return {
    seen: state.seen,
    comparedAt: state.comparedAt,
    batchDeliverAt,
    lastPaceOn,
    pending,
  };
}

/**
 * The follow in `record`, or null unless `subject` wrote every part of it
 * themselves. A `subject` field alone proves nothing: anyone who may write to
 * the default Node can put a name there.
 */
export function ownFollow(
  record: RecordEntry<Record<string, unknown>>,
  subject: string,
): FollowData | null {
  const data = record.data;
  const batchMinutes = data.batchMinutes ?? null;
  if (
    data.recordKind !== FOLLOW_RECORD_KIND ||
    data.subject !== subject ||
    typeof data.name !== "string" ||
    (data.mode !== "all_followed" && data.mode !== "selected") ||
    !isTextList(data.kgiIds) ||
    !isTextList(data.nodeIds) ||
    !isTextList(data.dutyIds) ||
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
  const { router: stored, ...rest } = data;
  const router = trusted ? parseRouterState(stored) : null;
  return {
    ...(rest as unknown as FollowData),
    batchMinutes: batchMinutes as number | null,
    ...(router ? { router } : {}),
  };
}

export interface FollowedItem {
  /** Known only to the readers of the item's Node; see `RouterState.seen`. */
  salt: string;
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
  collections: ReadonlyArray<{
    node: string;
    kind: string;
    state: string;
    id: string | null;
  }>;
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
  const items: Array<Omit<FollowedItem, "salt"> & { node: string | null }> = [];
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
      node: decision.node,
      key: `decision:${decision.cardId ?? decision.id}`,
      state: "pending",
      label: m.noticeWaiting(
        decision.title ?? m.decisionKinds[decision.kind] ?? m.decisionOther,
      ),
    });
  }
  for (const kgi of report.kgis.filter(scope.kgi)) {
    items.push({
      node: kgi.node,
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
      node: kpi.node,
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
      node: stop.node,
      key: `stopped:${stop.id}`,
      state: stop.dutyStop ?? "stopped",
      label: `${m.stoppedKinds[stop.kind]}: ${stop.title}`,
    });
  }
  const heard = new Set(followedDuties(follow, source).map((d) => d.id));
  for (const row of report.dutyFinishedTasks) {
    if (!heard.has(row.dutyId)) continue;
    items.push({
      node: row.node,
      key: `duty:${row.dutyId}`,
      state: String(row.finishedCount),
      label: m.noticeFinished(row.dutyName, row.finishedCount),
    });
  }
  for (const goal of report.goalJudgments) {
    if (!scope.node(goal.node) && !scope.duty(goal.dutyId)) continue;
    items.push({
      node: goal.node,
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
      node: budget.node,
      key: `budget:${budget.ref}`,
      state: budget.status,
      label: `Budget ${budget.label}: ${budgetWord[budget.status]}`,
    });
  }
  return items.flatMap(({ node, ...item }): FollowedItem[] => {
    // A Tenant-wide item's key already ends in an ID others cannot know.
    if (node === null) return [{ ...item, salt: "" }];
    const own = source.collections.find(
      (c) => c.node === node && c.kind === "kgi" && c.state === "managed",
    );
    // Without that ID nothing is remembered, so nothing can be compared.
    return own?.id ? [{ ...item, salt: own.id }] : [];
  });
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
  /** How many items the previous firing saw and this one does not. */
  gone: number;
}

/** Compares `items` with what the previous firing saw. */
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
    const key = await shortHash(`${item.salt}\n${item.key}`);
    const state = await shortHash(`${item.salt}\n${item.key}\n${item.state}`);
    seen.push(`${key}:${state}`);
    if (previous && before.get(key) !== state) changed.push(item.label);
    before.delete(key);
  }
  return { seen: seen.sort(), changed, gone: previous ? before.size : 0 };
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
    batchDeliverAt: null,
    lastPaceOn: null,
    pending: null,
  };
}

/** One of the viewer's follows, with the Record it is stored in. */
export interface OwnFollow {
  record: RecordEntry<Record<string, unknown>>;
  data: FollowData;
}
