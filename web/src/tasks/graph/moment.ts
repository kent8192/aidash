import type {
  CandidateStatus,
  GoalRevision,
  RunPhase,
  RunWaitReason,
} from "../../api/types.ts";
import type {
  CandidateNode,
  ClaimNode,
  ConsentNode,
  Grant,
  QuestionNode,
  RunNode,
  Story,
} from "./story.ts";
import { last, type Turn } from "./turns.ts";

/** What a Run does at some moment after it joined. */
export type RunMoment =
  /** Its model works. */
  | { state: "thinking"; turn: Turn }
  /** A tool works for it. */
  | { state: "acting"; tool: string }
  | { state: "waiting"; reason: RunWaitReason }
  /** It was warned that nothing new came from it. */
  | { state: "stalled" }
  | { state: "between" }
  | { state: "ended"; phase: RunPhase };

const covers = (
  span: { from: number; until: number | null },
  at: number,
): boolean => span.from <= at && (span.until === null || at < span.until);

export function runAt(node: RunNode, at: number): RunMoment {
  const { run, ended, turns, steps, waits } = node;
  if (ended !== null && at >= ended)
    return { state: "ended", phase: run.phase };
  const turn = turnAt(node, at);
  if (turn) return { state: "thinking", turn };
  const wait = waits.find((entry) => covers(entry, at));
  if (wait) return { state: "waiting", reason: wait.reason };
  const tool = last(
    steps,
    (step) => step.kind === "tool_call" && covers(step, at),
  );
  if (tool) return { state: "acting", tool: tool.label };
  const warned = run.stall_warned_at && Date.parse(run.stall_warned_at);
  // Until its model was asked again.
  if (
    warned &&
    at >= warned &&
    !turns.some(({ from }) => from > warned && from <= at)
  )
    return { state: "stalled" };
  return { state: "between" };
}
/** The call or turn in which the model works; the innermost one of several. */
export function turnAt({ turns }: RunNode, at: number): Turn | undefined {
  return last(turns, (turn) => covers(turn, at));
}

export type ClaimMoment = {
  state: "held" | "released" | "lapsed";
  grant: Grant;
};
export function claimAt({ grants }: ClaimNode, at: number): ClaimMoment {
  const grant = last(grants, ({ from }) => from <= at) ?? grants[0];
  if (at < grant.until) return { state: "held", grant };
  return { state: grant.released ? "released" : "lapsed", grant };
}

export function candidateAt(
  { judgments, replaced }: CandidateNode,
  at: number,
): CandidateStatus {
  if (replaced !== null && at >= replaced) return "superseded";
  const judgment = last(
    judgments,
    ({ started_at }) => Date.parse(started_at) <= at,
  );
  if (!judgment) return "queued";
  const { settled_at, state, verdict } = judgment;
  if (!settled_at || at < Date.parse(settled_at)) return "pending_judgment";
  // The Goal or the submission had moved on when the verdict came.
  if (state === "discarded") return "superseded";
  return verdict?.verdict ?? "queued";
}

/** Whether a question or a consent still waits for somebody. */
export function isPending(
  { settled }: QuestionNode | ConsentNode,
  at: number,
): boolean {
  return settled === null || at < settled;
}

/** What the Task as a whole is doing, in one word. */
export type TaskMoment =
  | "working"
  | "judging"
  | "waiting"
  | "quiet"
  | "completed"
  | "stopped"
  | "failed";
type Totals = {
  /** Runs that take part, and those whose model works right now. */
  present: number;
  thinking: number;
};
export function presentAt({ runs }: Story, at: number): Totals {
  let present = 0;
  let thinking = 0;
  for (const node of runs) {
    if (node.born > at || (node.ended !== null && node.ended <= at)) continue;
    present += 1;
    if (turnAt(node, at)) thinking += 1;
  }
  return { present, thinking };
}
export function taskAt(story: Story, at: number): TaskMoment {
  const { task, closed, nodes } = story;
  if (closed !== null && at >= closed)
    return task.status === "completed" || task.status === "stopped"
      ? task.status
      : "failed";
  let waiting = false;
  for (const node of nodes) {
    if (node.born > at) break;
    if (
      node.kind === "candidate" &&
      candidateAt(node, at) === "pending_judgment" &&
      node.judgments.length > 0
    )
      return "judging";
    if (node.kind === "question" || node.kind === "consent")
      waiting ||= isPending(node, at);
  }
  if (presentAt(story, at).thinking > 0) return "working";
  return waiting ? "waiting" : "quiet";
}

/** The Goal in force. */
export function goalAt({ task }: Story, at: number): GoalRevision | null {
  const goals = [...task.goals].sort((a, b) => a.revision - b.revision);
  return (
    last(goals, ({ created_at }) => Date.parse(created_at) <= at) ??
    goals[0] ??
    null
  );
}
