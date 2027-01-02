import type {
  CandidateStatus,
  GoalRevision,
  RunPhase,
  RunWaitDetail,
  RunWaitReason,
} from "../../api/types.ts";
import { finerWait } from "../model.ts";
import type {
  ArtifactNode,
  CandidateNode,
  ClaimNode,
  ConsentNode,
  Grant,
  QuestionNode,
  RunNode,
  Story,
  StoryNode,
} from "./story.ts";
import { isAction, last, type Step, type Turn } from "./turns.ts";

/** What a Run does at some moment after it joined, and since when. */
export type RunMoment =
  /** Its model works; in a turn of an Agent, or for one reply. */
  | { state: "thinking"; kind: Turn["kind"]; since: number }
  /** A tool works for it, in the middle of a turn or after a call. */
  | { state: "acting"; step: Step; since: number }
  | {
      state: "waiting";
      reason: RunWaitReason | RunWaitDetail;
      since: number;
    }
  /** It was warned that nothing new came from it. */
  | { state: "stalled"; since: number }
  | { state: "between" }
  | { state: "ended"; phase: RunPhase };

const covers = (
  span: { from: number; until: number | null },
  at: number,
): boolean => span.from <= at && (span.until === null || at < span.until);

export const runAt = (node: RunNode, at: number): RunMoment => {
  const { run, ended, turns, steps, waits, now } = node;
  if (ended !== null && at >= ended)
    return { state: "ended", phase: run.phase };
  const peer = waits.find((wait) => wait.reason === "peer" && covers(wait, at));
  if (peer) return { state: "waiting", reason: "peer", since: peer.from };
  const tool = last(steps, (step) => isAction(step) && covers(step, at));
  const acting = tool && {
    state: "acting" as const,
    step: tool,
    since: tool.from,
  };
  // The server only says what holds the Run up now, not what once did.
  const detail = now !== null && at >= now ? run.wait_detail : null;
  const turn = turnAt(node, at);
  if (turn)
    // A turn goes on while its tools work, so the tool says more.
    return (
      acting ?? {
        state: "thinking",
        kind: detail === "model_reply" ? "call" : turn.kind,
        since: turn.from,
      }
    );
  // Between turns, a call that needs a person's consent only waits for it.
  const wait = waits.find((entry) => covers(entry, at));
  if (wait)
    return {
      state: "waiting",
      reason: finerWait(wait.reason, detail),
      since: wait.from,
    };
  if (acting) return acting;
  if (detail) {
    const since = Math.max(node.born, Date.parse(run.last_progress_at));
    return detail === "model_reply"
      ? { state: "thinking", kind: "call", since }
      : { state: "waiting", reason: detail, since };
  }
  const warned = run.stall_warned_at && Date.parse(run.stall_warned_at);
  // Until its model was asked again.
  if (
    warned &&
    at >= warned &&
    !turns.some(({ from }) => from > warned && from <= at)
  )
    return { state: "stalled", since: warned };
  return { state: "between" };
};
/** Whether its model or a tool works for it right now. */
export const isBusyAt = (node: RunNode, at: number): boolean => {
  const { state } = runAt(node, at);
  return state === "thinking" || state === "acting";
};
/** The call or turn in which the model works; the innermost one of several. */
export const turnAt = ({ turns }: RunNode, at: number): Turn | undefined => {
  return last(turns, (turn) => covers(turn, at));
};

export type ClaimMoment = {
  state: "held" | "released" | "lapsed";
  grant: Grant;
};
export const claimAt = ({ grants }: ClaimNode, at: number): ClaimMoment => {
  const grant = last(grants, ({ from }) => from <= at) ?? grants[0];
  if (at < grant.until) return { state: "held", grant };
  return { state: grant.released ? "released" : "lapsed", grant };
};

export const candidateAt = (
  { judgments, replaced }: CandidateNode,
  at: number,
): CandidateStatus => {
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
};

/** Whether a question or a consent still waits for somebody. */
export const isPending = (
  { settled }: QuestionNode | ConsentNode,
  at: number,
): boolean => {
  return settled === null || at < settled;
};

/** The Artifacts that were there by then, the one updated last first. */
export const newestArtifacts = (
  nodes: readonly StoryNode[],
  at: number,
): ArtifactNode[] => {
  const updated = ({ versions }: ArtifactNode) =>
    Math.max(
      ...versions
        .map(({ created_at }) => Date.parse(created_at))
        .filter((time) => time <= at),
    );
  return joinedBy(
    nodes.filter((node) => node.kind === "artifact"),
    at,
  ).sort((left, right) => updated(right) - updated(left));
};

/** Those of some nodes that had entered the story by then. */
export const joinedBy = <Node extends { born: number }>(
  nodes: readonly Node[],
  at: number,
): Node[] => {
  return nodes.filter(({ born }) => born <= at);
};

/** The claims that somebody holds at that moment; none that comes later. */
export const heldAt = (
  nodes: readonly StoryNode[],
  at: number,
): ClaimNode[] => {
  return joinedBy(nodes, at).filter(
    (node): node is ClaimNode =>
      node.kind === "claim" && claimAt(node, at).state === "held",
  );
};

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
  /** Runs that take part, and those whose model or tool works right now. */
  present: number;
  busy: number;
};
export const presentAt = (
  { runs }: Pick<Story, "runs">,
  at: number,
): Totals => {
  let present = 0;
  let busy = 0;
  for (const node of runs) {
    if (node.born > at || (node.ended !== null && node.ended <= at)) continue;
    present += 1;
    if (isBusyAt(node, at)) busy += 1;
  }
  return { present, busy };
};
export const taskAt = (story: Story, at: number): TaskMoment => {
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
  if (presentAt(story, at).busy > 0) return "working";
  return waiting ||
    story.runs.some((node) =>
      node.waits.some((wait) => wait.reason === "peer" && covers(wait, at)),
    )
    ? "waiting"
    : "quiet";
};

/** The Goal in force. */
export const goalAt = ({ task }: Story, at: number): GoalRevision | null => {
  const goals = [...task.goals].sort((a, b) => a.revision - b.revision);
  return (
    last(goals, ({ created_at }) => Date.parse(created_at) <= at) ??
    goals[0] ??
    null
  );
};
