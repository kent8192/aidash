import assert from "node:assert/strict";
import { test } from "node:test";
import {
  cardNamed,
  cardsOf,
  neededReads,
  tightestCap,
} from "../../src/tasks/attention-model.ts";
import {
  allowance,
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
  thirdRun,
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
      run({
        id: secondRun,
        phase: "waiting_for_operation",
        wait_reason: "budget",
        last_progress_at: minutes(-7),
      }),
      run({
        id: thirdRun,
        phase: "waiting_for_operation",
        wait_reason: "budget",
        last_progress_at: minutes(-3),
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
    "budget",
    "judge_question",
    "decision",
    "decision",
  ]);
  const [question, budget, judge] = cards;
  assert.equal(question.asked, asked);
  assert.deepEqual(budget.runs, [secondRun, thirdRun]);
  assert.equal(budget.since, minutes(-7));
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
    runs: [
      run({ phase: "waiting_for_operation", wait_reason: "budget" }),
      run({ id: secondRun }),
    ],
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
  assert.equal(named(firstRun), "budget");
  assert.equal(named(secondRun), undefined);
  assert.equal(named(undefined), undefined);
  // The Task's own id names a card about the Task as a whole.
  assert.ok(["budget", "paused"].includes(named(taskId)));
});

test("a card keeps its key while it is about the same thing", () => {
  const parked = (...ids) =>
    detail({
      runs: ids.map((id) =>
        run({ id, phase: "waiting_for_operation", wait_reason: "budget" }),
      ),
    });
  const [one] = cardsOf(parked(firstRun), quiet);
  const [two] = cardsOf(parked(firstRun, secondRun), quiet);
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

test("the Budget that stops a Task is the one with the least left", () => {
  const cap = (limit, spent) =>
    allowance({
      limit_nanocredits: limit,
      spent_nanocredits: spent,
      reserved_nanocredits: 0,
      judge_headroom_nanocredits: 0,
    });
  const task = cap(5_000, 1_000);
  const workspace = cap(9_000, 8_000);
  assert.deepEqual(tightestCap({ task, workspace, tenant: cap(null, 1) }), {
    scope: "workspace",
    limit: 9_000,
    left: 1_000,
  });
  // Raising the closest of equal limits is the smallest change.
  assert.equal(
    tightestCap({ tenant: cap(100, 100), task: cap(50, 50) }).scope,
    "task",
  );
  assert.equal(tightestCap({ task: cap(null, 5) }), null);
  assert.equal(tightestCap({}), null);
});
