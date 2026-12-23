import type { Run } from "../types";
import {
  canManuallyRecompact,
  exhaustedSummary,
} from "./context-recovery-model.ts";

export type LocatedRun = { run: Run; node: string };
export const terminalRun = (run: Run) =>
  ["COMPLETED", "FAILED", "CANCELLED"].includes(run.phase);

const nonResumableSemanticReasons = [
  "invalidated",
  "context_budget",
  "durable_memory_budget",
  "embedding_model_not_found",
];

const hasResumableBaseState = (
  run: Pick<Run, "recovery" | "state_error" | "phase" | "state">,
) =>
  !nonResumableSemanticReasons.includes(run.recovery?.semantic_reason ?? "") &&
  (!run.state_error ||
    (run.phase === "WAITING" &&
      run.state?.phase === "WAITING" &&
      run.state.data.reason === "failure_delivery"));

export const resumableRun = (
  run: Pick<Run, "recovery" | "state_error" | "phase" | "state">,
) =>
  hasResumableBaseState(run) &&
  run.recovery?.context_reason !== "summary_allowance_exhausted";

export const canRecompactRun = (
  run: Pick<Run, "control" | "recovery" | "state_error" | "phase" | "state">,
) =>
  run.control === "PAUSED" &&
  hasResumableBaseState(run) &&
  canManuallyRecompact(exhaustedSummary(run.recovery, run.control));
/**
 * Whether a person can abandon the task: a failed, blocked or cancelled one,
 * or an open one nobody has started. The server judges "started" under the
 * task's lock, so a Run or handover the page cannot see yet is still refused.
 */
export const abandonable = (
  task: { status: string },
  taskExecutions: readonly unknown[],
) =>
  ["FAILED", "BLOCKED", "CANCELLED"].includes(task.status) ||
  (task.status === "OPEN" && taskExecutions.length === 0);
export function channelAgents(runs: LocatedRun[]) {
  const agents = new Map<string, LocatedRun>();
  for (const item of [...runs].sort((a, b) =>
    b.run.updated_at.localeCompare(a.run.updated_at),
  )) {
    const key = JSON.stringify([
      item.node,
      item.run.agent_id,
      item.run.agent_version,
    ]);
    const previous = agents.get(key);
    if (!previous || (terminalRun(previous.run) && !terminalRun(item.run)))
      agents.set(key, item);
  }
  return [...agents.values()];
}
