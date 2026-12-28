/**
 * The Report Duty's Router (#1868 d15-d18).
 *
 * On each firing it reads the follower's Report with the follower's own
 * authority, compares it with the previous firing, and rings their bell only
 * when something they follow changed. It asks no model and starts no Task: its
 * answer to the Duty is always `drop` or `act`.
 */

import type { AppApi } from "../api/client.ts";
import { managedCollection, readCollections } from "../api/collections.ts";
import {
  CONTEXT_QUERY,
  type RawContext,
  type RawDuty,
  readKind,
} from "../api/kinds.ts";
import { readSettingsOf } from "../api/placement.ts";
import { loadReport, readOwnRecords, requireSeal } from "../api/report.ts";
import {
  compareItems,
  FOLLOW_TOPIC_PREFIX,
  type FollowData,
  followedItems,
  followedKgis,
  initialRouterState,
  openFollow,
  type RouterState,
  storedState,
} from "../domain/follow.ts";
import type { Seal } from "../domain/seal.ts";
import { AppApiError } from "../lib/app_api.ts";
import { type Messages, messages } from "../domain/i18n.ts";
import { accumulates, DEFAULT_PLACEMENT_SETTINGS } from "../domain/logic.ts";

const MAX_LISTED_CHANGES = 6;
const MAX_RACES = 5;
const MAX_TITLE_CHARS = 120;
const MAX_BODY_CHARS = 900;

/** What a Duty hands its Router (`router_stdin` in `duties/scripts.rs`). */
export interface RouterInput {
  event: unknown;
  trigger: { id: string; kind: string };
  open_tasks: Array<{ task_id: string; title: string }>;
}

/** The two answers of `RouterAction` that start no Agent. */
export interface RouterAction {
  action: "act" | "drop";
}

const DROP: RouterAction = { action: "drop" };
const ACT: RouterAction = { action: "act" };

export function parseRouterInput(text: string): RouterInput {
  const input = JSON.parse(text) as Partial<RouterInput> | null;
  if (
    typeof input?.trigger?.id !== "string" ||
    typeof input.trigger.kind !== "string"
  ) {
    throw new Error("The Router's input names no trigger.");
  }
  return {
    event: input.event ?? null,
    trigger: input.trigger,
    open_tasks: input.open_tasks ?? [],
  };
}

function dateIn(timeZone: string, now: Date): string {
  const options = {
    year: "numeric",
    month: "2-digit",
    day: "2-digit",
  } as const;
  try {
    return new Intl.DateTimeFormat("en-CA", { ...options, timeZone }).format(
      now,
    );
  } catch {
    return new Intl.DateTimeFormat("en-CA", {
      ...options,
      timeZone: "UTC",
    }).format(now);
  }
}

function clip(text: string, limit: number): string {
  // The server refuses control characters in a title.
  const clean = [...text.replace(/\p{Cc}+/gu, " ").trim()];
  return clean.length <= limit
    ? clean.join("")
    : `${clean.slice(0, limit - 1).join("")}…`;
}

/** The stored follow of this Duty, with what is needed to write it back. */
interface StoredFollow {
  id: string;
  node: string;
  collectionId: string;
  version: number;
  data: FollowData;
  seal: Seal;
}

async function findFollow(
  client: AppApi,
  trigger: RouterInput["trigger"],
): Promise<{
  follow: StoredFollow | null;
  dutyId: string;
  topicTriggerId: string;
  locale: string;
}> {
  const [{ me, settings }, duties] = await Promise.all([
    client.graphql<RawContext>(CONTEXT_QUERY),
    readKind<RawDuty>(client, "duties"),
  ]);
  // A Watcher's events carry the Duty's own id as their trigger.
  const duty = duties.find(
    (d) => d.id === trigger.id || d.triggers.some((t) => t.id === trigger.id),
  );
  if (!duty) throw new Error("The Duty of this trigger is not in view.");
  const { subject } = settings.viewer;
  if (duty.requester !== subject) {
    throw new Error("A Report Duty acts only for its own requester.");
  }
  const topics = duty.triggers.filter((t) =>
    t.topic?.startsWith(FOLLOW_TOPIC_PREFIX),
  );
  if (topics.length !== 1 || !topics[0].id || !topics[0].topic) {
    throw new Error(
      `A Report Duty needs exactly one "${FOLLOW_TOPIC_PREFIX}<follow>" topic Trigger.`,
    );
  }
  const followTopic = topics[0].topic;
  // Notice idempotency keys on the server are scoped per Duty (`duty:{id}`),
  // so two Duties of the same person must not share one Follow Record.
  const sharing = duties.filter(
    (d) =>
      d.requester === subject &&
      d.triggers.some((t) => t.topic === followTopic),
  );
  if (sharing.length !== 1) {
    throw new Error(
      "A follow must be bound to exactly one Report Duty of its requester.",
    );
  }
  const followId = followTopic.slice(FOLLOW_TOPIC_PREFIX.length);
  const node = settings.nodes.find((n) => n.isDefault)?.name ?? null;
  const collection = managedCollection(
    node ? await readCollections(client, [node]) : [],
    node,
    "follow",
  );
  const record = (await readOwnRecords(client, collection, subject)).find(
    (r) => r.id === followId,
  );
  const seal = await requireSeal(me.appKey);
  const data = record ? await openFollow(record, subject, seal) : null;
  return {
    dutyId: duty.id,
    topicTriggerId: topics[0].id,
    locale: settings.viewer.locale || "en",
    follow:
      record && data && collection
        ? {
            id: record.id,
            node: record.node,
            collectionId: collection.id,
            version: record.version,
            data,
            seal,
          }
        : null,
  };
}

/** Writes the Router's state; returns false when another firing was faster. */
async function saveState(
  client: AppApi,
  follow: StoredFollow,
  router: RouterState,
): Promise<boolean> {
  try {
    const { updateRecord } = await client.graphql<{
      updateRecord: { version: number };
    }>(
      `mutation Reports_saveState($node: String!, $collection: ID, $id: ID!, $expected: Int!, $patch: JSON!) {
        updateRecord(node: $node, collectionId: $collection, id: $id, expectedVersion: $expected, patch: $patch) {
          version
        }
      }`,
      {
        node: follow.node,
        collection: follow.collectionId,
        id: follow.id,
        expected: follow.version,
        patch: await storedState(router, follow.seal),
      },
    );
    follow.version = updateRecord.version;
    follow.data.router = router;
    return true;
  } catch (err) {
    if (err instanceof AppApiError && err.status === 409) return false;
    throw err;
  }
}

/** The Report as the follow's page shows it, with that page's settings of now. */
async function loadFollowed(client: AppApi, data: FollowData, now: Date) {
  const settings = await readSettingsOf(client, data.placementId);
  return loadReport(client, {
    now,
    settings: settings ?? DEFAULT_PLACEMENT_SETTINGS,
  });
}

/** Rings the follower's bell, once per `key` however often it is sent. */
async function ring(
  client: AppApi,
  { data }: StoredFollow,
  key: string,
  { title, body }: { title: string; body: string },
): Promise<void> {
  await client.graphql(
    `mutation Reports_notify($title: String!, $body: String!, $link: String, $key: String) {
      notify(title: $title, body: $body, link: $link, idempotencyKey: $key) { id }
    }`,
    {
      title: clip(title, MAX_TITLE_CHARS),
      body: clip(body, MAX_BODY_CHARS),
      link: data.link,
      key,
    },
  );
}

/**
 * What changed, as this firing read it with the follower's rights of now. The
 * number is that of the changes named here.
 */
function news(name: string, lines: readonly string[], m: Messages) {
  const shown = lines.slice(0, MAX_LISTED_CHANGES);
  if (lines.length > shown.length) {
    shown.push(m.noticeMore(lines.length - shown.length));
  }
  return { title: m.noticeTitle(name, lines.length), body: shown.join("; ") };
}

/**
 * A notice an earlier firing could not send. The follower's rights may have
 * changed since, so it tells no more than that there was one.
 */
function untold(name: string, m: Messages) {
  return { title: m.noticeUntoldTitle(name), body: m.noticeUntold };
}

export async function routeReport(
  input: RouterInput,
  client: AppApi,
  now: Date,
): Promise<RouterAction> {
  for (let race = 0; race < MAX_RACES; race += 1) {
    const action = await routeOnce(input, client, now);
    if (action) return action;
  }
  throw new Error("The follow kept changing while it was compared.");
}

/** Null when the follow changed meanwhile: nothing is decided then. */
async function routeOnce(
  input: RouterInput,
  client: AppApi,
  now: Date,
): Promise<RouterAction | null> {
  const { follow, dutyId, topicTriggerId, locale } = await findFollow(
    client,
    input.trigger,
  );
  // An ended follow, or one its owner did not write, tells nobody anything.
  if (!follow || follow.data.status === "ended") return DROP;

  const { data } = follow;
  if (data.unreadable) {
    throw new Error(
      "What this follow tells can no longer be read. Open Reports and save it again.",
    );
  }
  const before = data.router;
  const batch = before?.batch ?? null;
  // A completion after the interval's end does the late Delayed Event's work:
  // another interval would only put the notice off.
  const overdue =
    batch !== null && Date.parse(batch.deliverAt) <= now.getTime();
  const delayed = input.trigger.id === topicTriggerId;
  // An event speaks for its own interval only. Once that was told, a repeat has
  // nothing to do but ring for a notice that failed.
  if (delayed && (!batch || endOf(input.event) !== batch.deliverAt)) {
    return await retryNotice(client, follow, dutyId, messages(locale));
  }
  const delivery = delayed || overdue;
  const daily = input.trigger.kind === "watcher";

  if (!delivery && !daily && data.batchMinutes !== null) {
    return await gather(client, follow, dutyId, data.batchMinutes, now);
  }

  const loaded = await loadFollowed(client, data, now);
  const m = messages(loaded.viewer.locale);
  const pending = before?.pending ?? null;
  const pendingDuty = before?.pendingDutyId ?? before?.dutyId ?? null;
  // A removed predecessor Duty used a different `duty:{id}` notice key on the
  // server, so re-sending its pending key here could ring a second bell.
  const foreignPending =
    pending !== null && pendingDuty !== null && pendingDuty !== dutyId;
  if (pending && !foreignPending) {
    await ring(client, follow, pending, untold(data.name, m));
  }
  // Keep a pending completion batch's baseline untouched when the daily
  // Watcher fires early; completions are compared only when the batch is due.
  const holdBatch = daily && batch !== null && !delivery;
  const compared = holdBatch
    ? { seen: before?.seen ?? [], changed: [] }
    : await compareItems(before?.seen ?? null, followedItems(data, loaded));

  const today = dateIn(data.timeZone, now);
  const behind =
    daily && before?.lastPaceOn !== today
      ? followedKgis(data, loaded).filter(
          // A value that could not be brought up to date says nothing of today.
          (k) =>
            k.latestFailedAt === null &&
            (k.pace.status === "behind_pace" || k.pace.status === "over_pace"),
        )
      : [];

  const lines = [
    ...behind.map((k) =>
      m.noticePace(
        k.name,
        Math.round((k.pace.deltaRatio ?? 0) * 100),
        k.pace.status === "over_pace",
        !accumulates(k.aggregation),
      ),
    ),
    ...compared.changed,
  ];
  const nextBatch = delivery ? null : batch;
  const quiet = lines.length === 0;
  // Save the updated baseline even when nothing is announced (for example,
  // when a cleared Duty halt disappears) so a recurring condition notifies.
  const seenChanged = before === null || !sameSeen(before.seen, compared.seen);
  if (
    quiet &&
    before &&
    !seenChanged &&
    !pending &&
    !foreignPending &&
    nextBatch === batch
  ) {
    return DROP;
  }

  // The new comparison is saved before the bell rings: two firings at once
  // tell a change once, and a failed notice stays pending for the next one.
  // The version this save makes is made only once, so it can name the notice.
  const notice = `${follow.id}:${follow.version + 1}`;
  const saved = await saveState(client, follow, {
    seen: compared.seen,
    comparedAt: holdBatch
      ? (before?.comparedAt ?? now.toISOString())
      : now.toISOString(),
    batch: nextBatch,
    lastPaceOn: behind.length > 0 ? today : (before?.lastPaceOn ?? null),
    pending: quiet ? null : notice,
    dutyId,
    pendingDutyId: quiet ? null : dutyId,
  });
  if (!saved) return null;
  if (quiet) return pending && !foreignPending ? ACT : DROP;

  await ring(client, follow, notice, news(data.name, lines, m));
  // Should this fail, the next firing repeats the notice under its key.
  await saveState(client, follow, {
    ...(data.router as RouterState),
    pending: null,
    dutyId,
    pendingDutyId: null,
  });
  return ACT;
}

/** Rings for the notice an earlier firing could not send, if there is one. */
async function retryNotice(
  client: AppApi,
  follow: StoredFollow,
  dutyId: string,
  m: Messages,
): Promise<RouterAction | null> {
  const state = follow.data.router;
  if (!state?.pending) return DROP;
  const pendingDuty = state.pendingDutyId ?? state.dutyId ?? null;
  const foreignPending = pendingDuty !== null && pendingDuty !== dutyId;
  if (!foreignPending) {
    await ring(client, follow, state.pending, untold(follow.data.name, m));
  }
  const saved = await saveState(client, follow, {
    ...state,
    pending: null,
    dutyId,
    pendingDutyId: null,
  });
  if (!saved) return null;
  return foreignPending ? DROP : ACT;
}

/** Order-independent equality for stored `<item>:<state>` hash lists. */
function sameSeen(a: readonly string[], b: readonly string[]): boolean {
  if (a.length !== b.length) return false;
  const right = new Set(b);
  return a.every((entry) => right.has(entry));
}

/** The end of the interval a Delayed Event was asked for. */
function endOf(event: unknown): unknown {
  return typeof event === "object" && event !== null && "deliver_at" in event
    ? event.deliver_at
    : null;
}

/**
 * Gathers Duty completions: the first one opens an interval and asks for a
 * Delayed Event at its end, and those that follow wait for it.
 *
 * The interval is saved first, so only one firing sets its end. Whoever finds
 * one not asked for yet asks again under the same keys: Aidash sends it once.
 */
async function gather(
  client: AppApi,
  follow: StoredFollow,
  dutyId: string,
  minutes: number,
  now: Date,
): Promise<RouterAction | null> {
  const before = follow.data.router;
  if (before?.batch?.asked) return DROP;
  let batch = before?.batch ?? null;
  if (!batch) {
    const end = new Date(now.getTime() + minutes * 60_000);
    batch = { deliverAt: end.toISOString(), asked: false };
    // Without an earlier firing there is nothing to compare with yet, so the
    // Report as it stands becomes what the delivery compares with.
    const state =
      before ??
      (await initialRouterState(
        follow.data,
        await loadFollowed(client, follow.data, now),
        now,
      ));
    if (!(await saveState(client, follow, { ...state, batch, dutyId }))) {
      return null;
    }
  }
  const key = `reports-batch-${follow.id}-${batch.deliverAt}`;
  await client.graphql(
    `mutation Reports_openBatch($node: String!, $topic: String!, $payload: JSON!, $key: String, $deliverAt: String) {
      emitEvent(node: $node, topic: $topic, payload: $payload, key: $key, idempotencyKey: $key, deliverAt: $deliverAt) { eventId }
    }`,
    {
      node: follow.node,
      topic: `${FOLLOW_TOPIC_PREFIX}${follow.id}`,
      payload: { follow_id: follow.id, deliver_at: batch.deliverAt },
      key,
      deliverAt: batch.deliverAt,
    },
  );
  // Should this fail, the next completion asks again and changes nothing.
  await saveState(client, follow, {
    ...(follow.data.router as RouterState),
    batch: { ...batch, asked: true },
    dutyId,
  });
  return ACT;
}
