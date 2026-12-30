import assert from "node:assert/strict";
import { test } from "node:test";
import {
  cardNamed,
  cardsOf,
  neededReads,
} from "../../src/tasks/attention-model.ts";
import {
  candidate,
  consent,
  detail,
  firstRun,
  judgment,
  message,
  minutes,
  operation,
  run,
  secondRun,
  taskId,
  uuid,
} from "../../tests/workspace-data.ts";

/** Everything is read, and nothing waits. */
const quiet = { approvals: [], candidates: [], judgments: [], messages: [] };
const kinds = (cards) => cards.map(({ kind }) => kind);

const held = candidate({ id: uuid(320), status: "needs_human_decision" });
const verdict = {
  verdict: "needs_human_decision",
  question: "Which year?",
  reason: "The Goal names none.",
};
const asking = judgment({
  id: uuid(420),
  candidate_id: held.id,
  verdict,
  settled_at: minutes(-6),
});

test("a Task that works on its own shows no card", () => {
  assert.deepEqual(cardsOf(detail(), quiet), []);
});

test("every kind of thing that waits has a card, the oldest first", () => {
  const waiting = detail({
    runs: [
      run({
        phase: "waiting_for_human",
        wait_reason: "human_question",
      }),
    ],
  });
  const asked = message({
    id: uuid(120),
    board_kind: "question",
    created_at: minutes(-9),
  });
  const cards = cardsOf(waiting, {
    approvals: [consent(), operation()],
    candidates: [held],
    judgments: [asking],
    messages: [asked],
  });
  assert.deepEqual(kinds(cards), [
    "run_question",
    "judge_question",
    "decision",
    "decision",
  ]);
  const [question, judge] = cards;
  assert.equal(question.asked, asked);
  assert.equal(judge.asked.question, "Which year?");
});

test("only the newest question that a waiting Run asked still counts", () => {
  const waiting = detail({
    runs: [run({ phase: "waiting_for_human", wait_reason: "human_question" })],
  });
  const at = (id, given) =>
    message({ id: uuid(id), board_kind: "question", ...given });
  const messages = [
    at(121),
    at(122, { body: "And which year?" }),
    // A peer's question to its peers holds nobody up.
    at(123, { from: secondRun }),
    message({ id: uuid(124) }),
  ];
  const cards = cardsOf(waiting, { ...quiet, messages });
  assert.deepEqual(
    cards.map(({ asked }) => asked.id),
    [uuid(122)],
  );
  assert.deepEqual(cardsOf(detail(), { ...quiet, messages }), []);
});

test("a decision belongs to its own Task", () => {
  const elsewhere = consent({ task_id: uuid(21) });
  assert.deepEqual(cardsOf(detail(), { ...quiet, approvals: [elsewhere] }), []);
});

test("after the Task ended, only what became of a sent call still matters", () => {
  const ended = detail({ status: "completed" });
  const unknown = operation();
  const reads = {
    ...quiet,
    approvals: [consent(), unknown],
    candidates: [held],
    judgments: [asking],
  };
  const cards = cardsOf(ended, reads);
  assert.deepEqual(
    cards.map(({ approval }) => approval),
    [unknown],
  );
});

test("a paused Task says which limit is used up, and nothing before it knows", () => {
  const paused = (given) => detail({ status: "waiting_for_human", ...given });
  const [card] = cardsOf(paused(), quiet);
  assert.deepEqual(
    [card.kind, card.used],
    ["paused", { judgments: false, reviews: false }],
  );
  // The judge's question can be the reason, so the verdicts are read first.
  assert.deepEqual(
    cardsOf(paused(), { ...quiet, candidates: [held], judgments: undefined }),
    [],
  );
  assert.deepEqual(cardsOf(paused(), { ...quiet, candidates: undefined }), []);
  // With a question there, the Task waits for its answer and nothing else...
  const asked = { ...quiet, candidates: [held], judgments: [asking] };
  assert.deepEqual(kinds(cardsOf(paused(), asked)), ["judge_question"]);
  // ...unless a limit would stop it again right after.
  const spent = paused({ started_judgment_attempts: 5 });
  assert.deepEqual(kinds(cardsOf(spent, asked)), ["judge_question", "paused"]);
});

test("an Inbox item finds its card by any id it may carry", () => {
  const approval = consent();
  const waiting = detail({
    status: "waiting_for_human",
    started_judgment_attempts: 5,
    runs: [run()],
  });
  const cards = cardsOf(waiting, {
    ...quiet,
    approvals: [approval],
    candidates: [held],
    judgments: [asking],
  });
  const named = (id) => cardNamed(cards, id)?.kind;
  assert.equal(named(approval.id), "decision");
  assert.equal(named(approval.operation_id), "decision");
  assert.equal(named(asking.id), "judge_question");
  assert.equal(named(held.id), "judge_question");
  assert.equal(named(firstRun), undefined);
  assert.equal(named(undefined), undefined);
  // The Task's own id names a card about the Task as a whole.
  assert.equal(named(taskId), "paused");
});

test("a card keeps its key while it is about the same thing", () => {
  const paused = (given) => detail({ status: "waiting_for_human", ...given });
  const [one] = cardsOf(paused({ started_judgment_attempts: 5 }), quiet);
  const [two] = cardsOf(
    paused({ started_judgment_attempts: 5, updated_at: minutes(0) }),
    quiet,
  );
  assert.equal(one.key, two.key);
});

test("only what can say something is read", () => {
  assert.deepEqual(neededReads(detail(), []), {
    approvals: true,
    candidates: true,
    judgments: false,
    messages: false,
  });
  assert.equal(neededReads(detail(), [held]).judgments, true);
  const waiting = detail({
    runs: [run({ phase: "waiting_for_human", wait_reason: "human_question" })],
  });
  assert.equal(neededReads(waiting, []).messages, true);
  assert.deepEqual(neededReads(detail({ status: "stopped" }), [held]), {
    approvals: true,
    candidates: false,
    judgments: false,
    messages: false,
  });
});
