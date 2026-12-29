import type {
  CompletionCandidate,
  GoalRevision,
  NewTask,
  Task,
  TaskDetail,
  TaskRun,
  TaskStatus,
  Workspace,
} from "../api/types.ts";
import { parseCredits } from "../format.ts";
import type { StatusTone } from "../ui.tsx";
import type { JudgeQuestion } from "./candidates-model.ts";

export const DEFAULT_PARTICIPANTS = 3;
/** Runs of one Task that may work at the same time, at the most. */
export const MAX_PARTICIPANTS = 64;
export const DEFAULT_JUDGMENT_ATTEMPTS = 5;
export const MAX_JUDGMENT_ATTEMPTS = 100;
export const DEFAULT_REVIEW_ROUNDS = 3;
export const TITLE_MAX = 200;
export const MESSAGE_MAX = 32_000;

/** The conversation comes first; the rest are other views of the Task. */
export const taskViews = [
  "conversation",
  "board",
  "candidates",
  "artifacts",
  "runs",
] as const;
export type TaskView = (typeof taskViews)[number];

export const taskTone: Record<TaskStatus, StatusTone> = {
  active: "brand",
  waiting_for_human: "warning",
  completed: "success",
  stopped: "neutral",
  failed: "danger",
};
/** Whether anything can still change on the Task by itself or by a person. */
export function isOpen(task: Pick<Task, "status">): boolean {
  return task.status === "active" || task.status === "waiting_for_human";
}
export const taskFilters = ["open", "waiting", "closed", "all"] as const;
export type TaskFilter = (typeof taskFilters)[number];
/**
 * The Tasks that match, the last one to change first. A Task waits for a person
 * as a whole, or while it works on, for the `decisions` about its calls.
 */
export function filterTasks(
  tasks: Task[],
  filter: TaskFilter,
  query: string,
  decisions: ReadonlyMap<string, number> = new Map(),
): Task[] {
  const text = query.trim().toLowerCase();
  return tasks
    .filter(
      (task) =>
        (filter === "all" ||
          (filter === "waiting"
            ? task.status === "waiting_for_human" ||
              (isOpen(task) && decisions.has(task.id))
            : isOpen(task) === (filter === "open"))) &&
        task.title.toLowerCase().includes(text),
    )
    .sort((left, right) => right.updated_at.localeCompare(left.updated_at));
}

/** The form's values as a request; what was left empty is left out. */
export function newTask(form: FormData, input_file_ids: string[]): NewTask {
  const value = (name: string) => String(form.get(name) ?? "").trim();
  const title = value("title");
  const limit = parseCredits(value("limit"));
  return {
    request: value("request"),
    initial_participants: Number(value("participants")),
    max_judgment_attempts: Number(value("judgment_attempts")),
    ...(title && { title }),
    ...(limit !== null && { budget_limit_nanocredits: limit }),
    ...(input_file_ids.length > 0 && { input_file_ids }),
  };
}

/** Only the Requester's explicit approval makes a new Goal revision. */
export function mayReviseGoal(task: Task, identity: string): boolean {
  return isOpen(task) && task.requester_identity_id === identity;
}
/** The Requester and the Owner stop a Task, or say how a waiting one goes on. */
export function mayDecide(
  task: Task,
  workspace: Workspace,
  identity: string,
): boolean {
  return (
    isOpen(task) &&
    [task.requester_identity_id, workspace.owner_identity_id].includes(identity)
  );
}
export function currentGoal(task: TaskDetail): GoalRevision | null {
  return (
    task.goals.find((goal) => goal.revision === task.current_goal_revision) ??
    null
  );
}
/** The accepted candidate the Task adopted; nothing else is its result. */
export function deliverableOf(
  task: Task,
  candidates: CompletionCandidate[],
): CompletionCandidate | null {
  return (
    candidates.find(
      (candidate) => candidate.id === task.deliverable_candidate_id,
    ) ?? null
  );
}

export type ScratchState = "fresh" | "checkpointed" | "gap";
/**
 * A resumed Run restores its own newest verified checkpoint. Steps after that
 * checkpoint are gone, and the Run is told so.
 */
export function scratchState(run: TaskRun): ScratchState {
  if (run.scratch_gap_detected) return "gap";
  return run.scratch_checkpoint_id ? "checkpointed" : "fresh";
}
export const runTone: Record<TaskRun["phase"], StatusTone> = {
  ready: "neutral",
  running: "brand",
  waiting_for_human: "warning",
  waiting_for_operation: "warning",
  retired: "neutral",
  completed: "success",
  stopped: "neutral",
  failed: "danger",
};
export function isWorking(run: Pick<TaskRun, "phase">): boolean {
  return !["retired", "completed", "stopped", "failed"].includes(run.phase);
}

/** Numbers the Runs that would otherwise share a name: `Agent 1`, `Agent 2`. */
export function runNames(
  runs: TaskRun[],
  nameOf: (run: TaskRun) => string,
): ReadonlyMap<string, string> {
  const total = new Map<string, number>();
  for (const name of runs.map(nameOf))
    total.set(name, (total.get(name) ?? 0) + 1);
  const seen = new Map<string, number>();
  return new Map(
    runs.map((run) => {
      const name = nameOf(run);
      const number = (seen.get(name) ?? 0) + 1;
      seen.set(name, number);
      return [run.id, (total.get(name) ?? 0) > 1 ? `${name} ${number}` : name];
    }),
  );
}

/** Why a Task waits for a person, the most specific reasons first. */
type Attention =
  | { kind: "approvals"; count: number }
  | ({ kind: "judge_question" } & JudgeQuestion)
  /** The Task as a whole waits, perhaps because it used up a limit. */
  | ({ kind: "paused" } & UsedLimits);
export type UsedLimits = {
  /** No judgment can start any more, so no submission can finish the Task. */
  judgments: boolean;
  /** Every participant left, and no fresh ones start to look again. */
  reviews: boolean;
};
export function usedLimits(task: Task): UsedLimits {
  return {
    judgments: task.started_judgment_attempts >= task.max_judgment_attempts,
    reviews:
      task.all_retired_review_rounds >= task.max_all_retired_review_rounds,
  };
}
export function attentionOf(
  task: Task,
  waits: {
    approvals: number;
    /** `undefined` until the judge's verdicts are read. */
    question: JudgeQuestion | null | undefined;
  },
): Attention[] {
  if (!isOpen(task)) return [];
  const reasons: Attention[] = [];
  if (waits.approvals)
    reasons.push({ kind: "approvals", count: waits.approvals });
  if (waits.question)
    reasons.push({ kind: "judge_question", ...waits.question });
  if (task.status !== "waiting_for_human") return reasons;
  const used = usedLimits(task);
  if (used.judgments || used.reviews || waits.question === null)
    reasons.push({ kind: "paused", ...used });
  return reasons;
}
