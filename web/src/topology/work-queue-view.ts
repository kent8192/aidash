import type {
  ManifestEntry,
  QueueItemHistoryEntry,
  WorkQueueSummary,
} from "./api.ts";
import { backFor, type LoadBalancing, type Topology } from "./document.ts";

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
