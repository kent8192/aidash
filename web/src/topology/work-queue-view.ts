import type {
  DeliveryView,
  FollowUpState,
  ManifestEntry,
  QueueItemHistoryEntry,
  QueueItemStatus,
  WorkQueueSummary,
} from "./api.ts";
import { backFor, type LoadBalancing, type Topology } from "./document.ts";

export type DeliveryCounts = {
  total: number;
  undecided: number;
  on_hold: number;
  accepted: number;
  rejected: number;
};

export function summarizeItemDeliveries(
  deliveries?: readonly DeliveryView[],
): DeliveryCounts {
  const counts: DeliveryCounts = {
    total: 0,
    undecided: 0,
    on_hold: 0,
    accepted: 0,
    rejected: 0,
  };
  if (!deliveries?.length) return counts;
  for (const delivery of deliveries) {
    counts.total += 1;
    switch (delivery.state) {
      case "undecided":
        counts.undecided += 1;
        break;
      case "on_hold":
        counts.on_hold += 1;
        break;
      case "accepted":
        counts.accepted += 1;
        break;
      case "rejected":
        counts.rejected += 1;
        break;
    }
  }
  return counts;
}

export function summarizeDeliveries(
  items?: readonly ManifestEntry[],
): DeliveryCounts {
  const counts: DeliveryCounts = {
    total: 0,
    undecided: 0,
    on_hold: 0,
    accepted: 0,
    rejected: 0,
  };
  if (!items?.length) return counts;
  for (const item of items) {
    const itemCounts = summarizeItemDeliveries(item.deliveries);
    counts.total += itemCounts.total;
    counts.undecided += itemCounts.undecided;
    counts.on_hold += itemCounts.on_hold;
    counts.accepted += itemCounts.accepted;
    counts.rejected += itemCounts.rejected;
  }
  return counts;
}

export function deliveryCountLabels(
  counts: DeliveryCounts,
  t: (key: string) => string,
): string[] {
  if (counts.total === 0) return [];
  const parts = [
    `${t("wqDeliveries")} ${counts.total}`,
    `${t("wqAccepted")} ${counts.accepted}`,
    `${t("wqOnHold")} ${counts.on_hold}`,
    `${t("wqRejected")} ${counts.rejected}`,
  ];
  if (counts.undecided > 0) {
    parts.push(`${t("wqUndecided")} ${counts.undecided}`);
  }
  return parts;
}

export type ItemJudgmentState =
  | {
      status: "held";
      holdEvent: QueueItemHistoryEntry;
    }
  | {
      status: "resumed";
      holdEvent?: QueueItemHistoryEntry;
      resumedEvent: QueueItemHistoryEntry;
    };

const TERMINAL_STATUSES: ReadonlySet<QueueItemStatus> = new Set([
  "completed",
  "failed",
  "fold_conflict",
  "cancelled",
]);

const TERMINAL_HISTORY_OPS = new Set([
  "complete",
  "completed",
  "fail",
  "failed",
  "cancel",
  "cancelled",
  "fold_conflict",
]);

export function isTerminalQueueItemStatus(status: QueueItemStatus): boolean {
  return TERMINAL_STATUSES.has(status);
}

export function itemJudgmentState(
  item: Pick<ManifestEntry, "status" | "history">,
): ItemJudgmentState | null {
  const history = sortedItemHistory(item.history);
  if (!history.length) return null;
  let lastHold: QueueItemHistoryEntry | undefined;
  let lastResumed: QueueItemHistoryEntry | undefined;
  let held = false;
  for (const entry of history) {
    if (entry.operation === "judgment_hold") {
      lastHold = entry;
      lastResumed = undefined;
      held = true;
    } else if (entry.operation === "judgment_resumed") {
      lastResumed = entry;
      held = false;
    } else if (TERMINAL_HISTORY_OPS.has(entry.operation)) {
      held = false;
    }
  }
  if (held && !isTerminalQueueItemStatus(item.status) && lastHold) {
    return { status: "held", holdEvent: lastHold };
  }
  if (lastResumed) {
    return {
      status: "resumed",
      holdEvent: lastHold,
      resumedEvent: lastResumed,
    };
  }
  return null;
}

export function latestEvidenceCheck(
  item: Pick<ManifestEntry, "history">,
): QueueItemHistoryEntry | undefined {
  const history = sortedItemHistory(item.history);
  for (let idx = history.length - 1; idx >= 0; idx -= 1) {
    if (history[idx].operation === "evidence_checked") {
      return history[idx];
    }
  }
  return undefined;
}

export function countJudgmentHolds(
  items: readonly Pick<ManifestEntry, "status" | "history">[],
): number {
  let count = 0;
  for (const item of items) {
    if (itemJudgmentState(item)?.status === "held") count += 1;
  }
  return count;
}

export function formatWaveLabel(
  wave: string,
  waveName?: string | null,
): string {
  const trimmed = waveName?.trim();
  return trimmed && trimmed !== wave ? `${trimmed} (${wave})` : wave;
}

export function itemJoinParticipants(doc: Topology): string[] {
  const incoming = new Map<string, Set<string>>();
  for (const thread of doc.threads) {
    for (const pair of thread.pass) {
      if (backFor(thread, pair)) continue;
      const [from, to] = pair;
      if (from === to) continue;
      const senders = incoming.get(to) ?? new Set<string>();
      senders.add(from);
      incoming.set(to, senders);
    }
  }
  return doc.participants
    .map((member) => member.id)
    .filter((id) => (incoming.get(id)?.size ?? 0) >= 2);
}

export function sortedItemHistory(
  history?: readonly QueueItemHistoryEntry[],
): QueueItemHistoryEntry[] {
  if (!history?.length) return [];
  return [...history].sort((a, b) => a.seq - b.seq);
}

/**
 * Whether the queue waits out an outage. `waiting_outage` counts every waiting
 * item, also one that waits for a sign-in, an API key or a person's decision.
 */
export function waitsOutOutage(summary?: WorkQueueSummary): boolean {
  if (!summary) return false;
  return (
    !!summary.outage_hold ||
    !!summary.profile_holds?.some((hold) => hold.kind === "allowance_outage") ||
    summary.items.some((item) => item.status === "waiting_outage")
  );
}

export function resolveSelectedQueue(
  selectedQueue: string,
  doc: Topology,
  workQueues: readonly WorkQueueSummary[],
): { summary?: WorkQueueSummary; config?: LoadBalancing } | null {
  if (!selectedQueue) return null;
  const summary = workQueues.find((q) => q.queue === selectedQueue);
  const config = doc.load_balancing?.find((lb) => lb.queue === selectedQueue);
  if (!summary && !config) return null;
  return { summary, config };
}

export function resolveSelectedItem(
  selectedItemId: string,
  summary?: WorkQueueSummary,
): ManifestEntry | undefined {
  if (!selectedItemId || !summary) return undefined;
  return summary.items.find((item) => item.item_id === selectedItemId);
}

// Older clients can display the server's plain-English wait reason verbatim.
export function queueWaitReason(
  t: (key: string) => string,
  reason: string,
): string {
  return reason ===
    "Waiting for Task Pod placement while the Scratch Space is busy. Retrying automatically."
    ? t("wqPlacementWait")
    : reason;
}

export function countFollowUps(
  items?: readonly Pick<ManifestEntry, "follow_ups">[],
): number {
  if (!items?.length) return 0;
  let count = 0;
  for (const item of items) {
    count += item.follow_ups?.length ?? 0;
  }
  return count;
}

export function formatFollowUpState(
  state: FollowUpState,
  t: (key: string) => string,
): string {
  if (typeof state === "string") {
    return translateItemLabel(t, "wqFollowUpState_", state);
  }
  return translateItemLabel(t, "wqFollowUpClosed_", state.closed);
}

export function translateItemLabel(
  t: (key: string) => string,
  prefix: string,
  value: string,
): string {
  const prefixedKey = prefix + value;
  const prefixed = t(prefixedKey);
  if (prefixed !== prefixedKey) return prefixed;
  const direct = t(value);
  return direct !== value ? direct : value;
}
