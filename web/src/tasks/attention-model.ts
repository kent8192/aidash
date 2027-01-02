import type {
  Approval,
  CompletionCandidate,
  Judgment,
  Message,
  TaskDetail,
} from "../api/types.ts";
import { decisionOf, openApprovals } from "../approvals/model.ts";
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
);

/** What the cards are made from; `undefined` is what is not read yet. */
export type Reads = {
  approvals: Approval[] | undefined;
  candidates: CompletionCandidate[] | undefined;
  judgments: Judgment[] | undefined;
  messages: Message[] | undefined;
};
/** The reads that say something about this Task as it stands. */
export const neededReads = (
  task: TaskDetail,
  candidates: CompletionCandidate[] | undefined,
): Record<keyof Reads, boolean> => {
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
};

/** Everything the Task waits for a person to settle, the oldest first. */
export const cardsOf = (task: TaskDetail, reads: Reads): Card[] => {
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
};
/** The card that the person came for. */
export const cardNamed = (
  cards: readonly Card[],
  id: string | undefined,
): Card | undefined => {
  return id === undefined
    ? undefined
    : cards.find(({ ids }) => ids.includes(id));
};
