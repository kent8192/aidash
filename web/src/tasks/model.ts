import { linkOptions } from "@tanstack/react-router";
import type {
  Agent,
  CompletionCandidate,
  GoalRevision,
  Judgment,
  MonitoringRunLink,
  NewTask,
  RunWaitDetail,
  RunWaitReason,
  Task,
  TaskDetail,
  TaskRun,
  TaskStatus,
  Workspace,
} from "../api/types.ts";
import type { StatusTone } from "../ui.tsx";
import { answersFor } from "../workspaces/model.ts";

export const DEFAULT_PARTICIPANTS = 3;
/** How far a Task scales out while nobody says otherwise. */
export const DEFAULT_CONCURRENCY = 8;
/** Runs of one Task that may work at the same time, at the most. */
export const MAX_PARTICIPANTS = 1024;
export const DEFAULT_JUDGMENT_ATTEMPTS = 5;
export const MAX_JUDGMENT_ATTEMPTS = 100;
export const DEFAULT_REVIEW_ROUNDS = 3;
export const TITLE_MAX = 200;
export const MESSAGE_MAX = 32_000;

/** What is said in the Task, and what its Runs do. */
export const taskViews = ["conversation", "activity"] as const;
export type TaskView = (typeof taskViews)[number];
type TaskSearch = {
  view?: Exclude<TaskView, "conversation">;
  /** What the person came to settle, by the id that the Inbox gives it. */
  card?: string;
  message?: string;
  /** The Run whose execution history is open beside the Activity. */
  run?: string;
};
export const taskSearch = (search: Record<string, unknown>): TaskSearch => {
  const { view, card, run, message } = search;
  const named = (value: unknown) => typeof value === "string" && value !== "";
  return {
    ...(view === "activity" && { view }),
    ...(view !== "activity" && named(message) && { message: String(message) }),
    ...(named(card) && { card: String(card) }),
    ...(view === "activity" && named(run) && { run: String(run) }),
  };
};
/** The Task with the execution history of one Run open beside its Activity. */
export const historyOf = (
  ws: string,
  { task_id, run_id }: Pick<MonitoringRunLink, "task_id" | "run_id">,
) => {
  return linkOptions({
    to: "/w/$ws/tasks/$task",
    params: { ws, task: task_id },
    search: { view: "activity", run: run_id },
  });
};
/** Marks every answer to something that the Task waits for. */
export const answerKey = (task: string) => ["answer", task] as const;

export const taskTone: Record<TaskStatus, StatusTone> = {
  active: "brand",
  waiting_for_human: "warning",
  completed: "success",
  stopped: "neutral",
  failed: "danger",
};
/** Whether anything can still change on the Task by itself or by a person. */
export const isOpen = (task: Pick<Task, "status">): boolean => {
  return task.status === "active" || task.status === "waiting_for_human";
};
export const taskFilters = ["open", "waiting", "closed", "all"] as const;
export type TaskFilter = (typeof taskFilters)[number];
/**
 * The Tasks that match, the last one to change first. A Task waits for a person
 * as a whole, or while it works on, for the `decisions` about its calls.
 */
export const filterTasks = (
  tasks: Task[],
  filter: TaskFilter,
  query: string,
  decisions: ReadonlyMap<string, number> = new Map(),
): Task[] => {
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
};

/** The form's values as a request; what it does not say gets its default. */
export const newTask = (
  form: FormData,
  picked: {
    input_file_ids: string[];
    agents: Pick<Agent, "id" | "version">[];
  },
): NewTask => {
  const value = (name: string) => String(form.get(name) ?? "").trim();
  const title = value("title");
  const { input_file_ids } = picked;
  const case_keys = [
    ...new Set(
      value("case_keys")
        .split(",")
        .map((k) => k.trim())
        .filter(Boolean),
    ),
  ];
  const agents = picked.agents.map(({ id, version }) => ({
    agent_id: id,
    agent_version: version,
  }));
  return {
    request: value("request"),
    initial_participants: Number(value("participants")) || DEFAULT_PARTICIPANTS,
    max_concurrency: Number(value("concurrency")) || DEFAULT_CONCURRENCY,
    max_judgment_attempts:
      Number(value("judgment_attempts")) || DEFAULT_JUDGMENT_ATTEMPTS,
    ...(title && { title }),
    ...(value("base_image") && {
      base_image: value("base_image") as NonNullable<NewTask["base_image"]>,
    }),
    ...(agents.length > 0 && { agents }),
    ...(input_file_ids.length > 0 && { input_file_ids }),
    ...(case_keys.length > 0 && { case_keys }),
  };
};

/** Only the Requester's explicit approval makes a new Goal revision. */
export const mayReviseGoal = (task: Task, identity: string): boolean => {
  return isOpen(task) && task.requester_identity_id === identity;
};
/** Whether this person may stop a Task, or say how a waiting one goes on. */
export const mayDecide = (
  task: Task,
  workspace: Workspace,
  identity: string,
): boolean => {
  return (
    isOpen(task) && answersFor(task.requester_identity_id, workspace, identity)
  );
};
export const currentGoal = (task: TaskDetail): GoalRevision | null => {
  return (
    task.goals.find((goal) => goal.revision === task.current_goal_revision) ??
    null
  );
};
/**
 * What holds a Run up, as exactly as the server knows. A question, a consent
 * and the Budget say enough by themselves.
 */
export const finerWait = (
  reason: RunWaitReason,
  detail: RunWaitDetail | null,
): RunWaitReason | RunWaitDetail => {
  return reason === "external_operation" && detail ? detail : reason;
};
/** The same for a Run as it stands now; `null` while nothing holds it up. */
export const waitOf = ({
  wait_reason,
  wait_detail,
}: Pick<TaskRun, "wait_reason" | "wait_detail">):
  | RunWaitReason
  | RunWaitDetail
  | null => {
  return wait_reason ? finerWait(wait_reason, wait_detail) : wait_detail;
};
/** The accepted candidate the Task adopted; nothing else is its result. */
export const deliverableOf = (
  task: Task,
  candidates: CompletionCandidate[],
): CompletionCandidate | null => {
  return (
    candidates.find(
      (candidate) => candidate.id === task.deliverable_candidate_id,
    ) ?? null
  );
};

/**
 * When the Task ended; `null` while it is open. The Task itself does not say,
 * and may still be updated later, so the judgment that completed it counts.
 */
export const endedAt = (
  task: Pick<Task, "status" | "deliverable_candidate_id" | "updated_at">,
  judgments: readonly Judgment[],
): string | null => {
  if (isOpen(task)) return null;
  const accepted = judgments.find(
    ({ candidate_id, verdict }) =>
      candidate_id === task.deliverable_candidate_id &&
      verdict?.verdict === "accepted",
  );
  return accepted?.settled_at ?? task.updated_at;
};

export type ScratchState = "fresh" | "checkpointed" | "gap";
/**
 * A resumed Run restores its own newest verified checkpoint. Steps after that
 * checkpoint are gone, and the Run is told so.
 */
export const scratchState = (run: TaskRun): ScratchState => {
  if (run.scratch_gap_detected) return "gap";
  return run.scratch_checkpoint_id ? "checkpointed" : "fresh";
};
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
export const isWorking = (run: Pick<TaskRun, "phase">): boolean => {
  return !["retired", "completed", "stopped", "failed"].includes(run.phase);
};

/** Where a Run stands in its life, in the order that it gets there. */
export const runColumns = ["ready", "running", "waiting", "ended"] as const;
export type RunColumn = (typeof runColumns)[number];
const columnOf: Record<TaskRun["phase"], RunColumn> = {
  ready: "ready",
  running: "running",
  waiting_for_human: "waiting",
  waiting_for_operation: "waiting",
  completed: "ended",
  retired: "ended",
  stopped: "ended",
  failed: "ended",
};
const newestProgress = (left: TaskRun, right: TaskRun) =>
  right.last_progress_at.localeCompare(left.last_progress_at);
/** Every Run in its column, the last one to get on first. */
export const runBoard = (runs: TaskRun[]): Record<RunColumn, TaskRun[]> => {
  const board: Record<RunColumn, TaskRun[]> = {
    ready: [],
    running: [],
    waiting: [],
    ended: [],
  };
  for (const run of [...runs].sort(newestProgress))
    board[columnOf[run.phase]].push(run);
  return board;
};

/** The participants at work, the last one to get on first, and not too many. */
export const latestWorkers = (runs: TaskRun[], most = 8): TaskRun[] => {
  return runs
    .filter((run) => run.role_kind === "participant" && isWorking(run))
    .sort(newestProgress)
    .slice(0, most);
};

/** Numbers the Runs that would otherwise share a name: `Agent 1`, `Agent 2`. */
export const runNames = (
  runs: TaskRun[],
  nameOf: (run: TaskRun) => string,
): ReadonlyMap<string, string> => {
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
};

export type UsedLimits = {
  /** No judgment can start any more, so no submission can finish the Task. */
  judgments: boolean;
  /** Every participant left, and no fresh ones start to look again. */
  reviews: boolean;
};
export const usedLimits = (task: Task): UsedLimits => {
  return {
    judgments: task.started_judgment_attempts >= task.max_judgment_attempts,
    reviews:
      task.all_retired_review_rounds >= task.max_all_retired_review_rounds,
  };
};
