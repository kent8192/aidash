// A cursor page can start with an increment. Each event carries its own
// running totals, so no previous page or client-side summation is needed.
type HistoryEntry =
  | { kind: "decision"; allowed: boolean }
  | {
      kind: "auxiliary_denial" | "auxiliary_increment";
      parent: number;
      evaluations: number;
      reuses: number;
      complete: boolean;
    }
  | { kind: "unknown" };

function count(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
}

export function historyEntry(record: Record<string, unknown>): HistoryEntry {
  const { kind, counts, decision } = record;
  if (kind === "auxiliary_denial" || kind === "auxiliary_increment") {
    if (
      counts &&
      typeof counts === "object" &&
      "decision_sequence" in counts &&
      count(counts.decision_sequence) &&
      counts.decision_sequence > 0 &&
      "total_evaluations" in counts &&
      count(counts.total_evaluations) &&
      counts.total_evaluations > 0 &&
      "total_reuses" in counts &&
      count(counts.total_reuses) &&
      "complete" in counts &&
      typeof counts.complete === "boolean"
    ) {
      return {
        kind,
        parent: counts.decision_sequence,
        evaluations: counts.total_evaluations,
        reuses: counts.total_reuses,
        complete: counts.complete,
      };
    }
    return { kind: "unknown" };
  }
  if (
    kind === undefined &&
    counts === undefined &&
    decision &&
    typeof decision === "object" &&
    "allowed" in decision &&
    typeof decision.allowed === "boolean"
  ) {
    return { kind: "decision", allowed: decision.allowed };
  }
  return { kind: "unknown" };
}
