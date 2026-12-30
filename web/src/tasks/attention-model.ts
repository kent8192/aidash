import type {
  Allowance,
  Approval,
  CompletionCandidate,
  Judgment,
  Message,
  TaskDetail,
} from "../api/types.ts";
import { decisionOf, openApprovals } from "../approvals/model.ts";
import { leftFor } from "../usage/model.ts";
import { openQuestion, type JudgeQuestion } from "./candidates-model.ts";
import { isOpen, usedLimits, type UsedLimits } from "./model.ts";

/** One thing that goes on only when a person settles it. */
export type Card = {
  /** The same for as long as it is about the same thing. */
  key: string;
  /** Every id by which the Inbox can name it. */
  ids: readonly string[];
  since: string;
} & (
  | { kind: "decision"; approval: Approval }
  | { kind: "judge_question"; asked: JudgeQuestion }
  /** What one Run asked. It waits, while the others go on. */
  | { kind: "run_question"; asked: Message }
  /** The Task as a whole waits, perhaps because it used up a limit. */
  | { kind: "paused"; used: UsedLimits }
  /** One of the Budgets has no room for the next call of these Runs. */
  | { kind: "budget"; runs: readonly string[] }
);

/** What the cards are made from; `undefined` is what is not read yet. */
export type Reads = {
  approvals: Approval[] | undefined;
  candidates: CompletionCandidate[] | undefined;
  judgments: Judgment[] | undefined;
  messages: Message[] | undefined;
};
/** The reads that say something about this Task as it stands. */
export function neededReads(
  task: TaskDetail,
  candidates: CompletionCandidate[] | undefined,
): Record<keyof Reads, boolean> {
  const open = isOpen(task);
  return {
    approvals: true,
    candidates: open,
    judgments:
      open &&
      !!candidates?.some(({ status }) => status === "needs_human_decision"),
    messages:
      open &&
      task.runs.some(({ wait_reason }) => wait_reason === "human_question"),
  };
}

/** Everything the Task waits for a person to settle, the oldest first. */
export function cardsOf(task: TaskDetail, reads: Reads): Card[] {
  const open = isOpen(task);
  const cards: Card[] = openApprovals(reads.approvals ?? [])
    .filter(
      (approval) =>
        approval.task_id === task.id &&
        // Nothing leaves any more once the Task has ended, but what became of
        // a call that left still matters.
        (open || decisionOf(approval) === "outcome"),
    )
    .map((approval) => ({
      kind: "decision",
      key: `decision:${approval.id}`,
      ids: [approval.id, approval.operation_id],
      since: approval.created_at,
      approval,
    }));
  if (!open) return cards;

  const asked = openQuestion(reads.candidates ?? [], reads.judgments ?? []);
  if (asked)
    cards.push({
      kind: "judge_question",
      key: `judge:${asked.judgment_id}`,
      ids: [asked.judgment_id, asked.candidate_id],
      since: asked.asked_at,
      asked,
    });
  for (const run of task.runs) {
    if (run.wait_reason !== "human_question") continue;
    const question = reads.messages
      ?.filter(
        (message) =>
          message.board_kind === "question" &&
          message.author_kind === "run" &&
          message.author_id === run.id,
      )
      .at(-1);
    if (question)
      cards.push({
        kind: "run_question",
        key: `question:${question.id}`,
        ids: [question.id, run.id],
        since: question.created_at,
        asked: question,
      });
  }
  const parked = task.runs.filter(
    ({ wait_reason }) => wait_reason === "budget",
  );
  if (parked.length > 0) {
    const runs = parked.map(({ id }) => id);
    cards.push({
      kind: "budget",
      key: "budget",
      ids: [task.id, ...runs],
      since: parked
        .map(({ last_progress_at }) => last_progress_at)
        .reduce((first, time) => (time < first ? time : first)),
      runs,
    });
  }
  if (task.status === "waiting_for_human") {
    const used = usedLimits(task);
    const needed = neededReads(task, reads.candidates);
    const unread = (Object.keys(needed) as (keyof Reads)[]).some(
      (name) => needed[name] && reads[name] === undefined,
    );
    // Without a limit that is used up, any of the other cards is the reason.
    if (used.judgments || used.reviews || (cards.length === 0 && !unread))
      cards.push({
        kind: "paused",
        key: "paused",
        ids: [task.id],
        since: task.updated_at,
        used,
      });
  }
  return cards.sort((left, right) => left.since.localeCompare(right.since));
}
/** The card that the person came for. */
export function cardNamed(
  cards: readonly Card[],
  id: string | undefined,
): Card | undefined {
  return id === undefined
    ? undefined
    : cards.find(({ ids }) => ids.includes(id));
}

const scopes = ["task", "workspace", "tenant"] as const;
/** One of the limits that every call of a Task has to fit under. */
export type Cap = {
  scope: (typeof scopes)[number];
  limit: number;
  left: number;
};
/**
 * The limit that stops the Task: the one that leaves the least, and of equal
 * ones the closest to the Task. A stopped call can be bigger than what is
 * left, so something may be left of it.
 */
export function tightestCap(
  allowances: Partial<Record<Cap["scope"], Allowance>>,
): Cap | null {
  let tightest: Cap | null = null;
  for (const scope of scopes) {
    const allowance = allowances[scope];
    const limit = allowance?.limit_nanocredits ?? null;
    const left = allowance ? leftFor(allowance, "work") : null;
    if (limit === null || left === null) continue;
    if (!tightest || left < tightest.left) tightest = { scope, limit, left };
  }
  return tightest;
}
