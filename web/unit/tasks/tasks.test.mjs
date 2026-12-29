import assert from "node:assert/strict";
import { test } from "node:test";
import {
  attentionOf,
  currentGoal,
  DEFAULT_PARTICIPANTS,
  deliverableOf,
  filterTasks,
  isWorking,
  mayDecide,
  mayReviseGoal,
  newTask,
  runNames,
  scratchState,
} from "../../src/tasks/model.ts";
import {
  candidate,
  detail,
  firstRun,
  goal,
  member,
  minutes,
  owner,
  run,
  secondRun,
  task,
  thirdRun,
  uuid,
  workspace,
} from "../../tests/workspace-data.ts";

const form = (values) => {
  const data = new FormData();
  for (const [name, value] of Object.entries(values)) data.set(name, value);
  return data;
};

test("a new Task asks for three peers and leaves out what was left empty", () => {
  assert.equal(DEFAULT_PARTICIPANTS, 3);
  const plain = {
    request: "  Compare the papers. ",
    title: " ",
    participants: "3",
    limit: "",
    judgment_attempts: "5",
  };
  assert.deepEqual(newTask(form(plain), []), {
    request: "Compare the papers.",
    initial_participants: 3,
    max_judgment_attempts: 5,
  });
  assert.deepEqual(
    newTask(form({ ...plain, title: "Papers", limit: "2.5" }), [uuid(600)]),
    {
      request: "Compare the papers.",
      title: "Papers",
      initial_participants: 3,
      max_judgment_attempts: 5,
      budget_limit_nanocredits: 2_500_000_000,
      input_file_ids: [uuid(600)],
    },
  );
});

test("only the Requester revises the Goal; the Owner may decide on the Task", () => {
  const theirs = task({ requester_identity_id: member });
  assert.equal(mayReviseGoal(theirs, member), true);
  assert.equal(mayReviseGoal(theirs, owner), false);
  assert.equal(mayDecide(theirs, workspace(), member), true);
  assert.equal(mayDecide(theirs, workspace(), owner), true);
  assert.equal(mayDecide(theirs, workspace(), uuid(3)), false);
  const done = task({ status: "completed" });
  assert.equal(mayReviseGoal(done, owner), false);
  assert.equal(mayDecide(done, workspace(), owner), false);
});

test("the current Goal and the Deliverable are the ones the Task names", () => {
  const second = goal({ revision: 2, text: "Compare four papers." });
  const revised = detail({ current_goal_revision: 2, goals: [goal(), second] });
  assert.equal(currentGoal(revised), second);
  assert.equal(currentGoal(detail({ current_goal_revision: 3 })), null);

  const accepted = candidate({ status: "accepted" });
  const other = candidate({ id: uuid(301) });
  const adopted = task({ deliverable_candidate_id: accepted.id });
  assert.equal(deliverableOf(adopted, [other, accepted]), accepted);
  // An accepted-looking candidate is no result until the Task adopts it.
  assert.equal(deliverableOf(task(), [accepted]), null);
});

test("Tasks are found by status and title, the last change first", () => {
  const all = [
    task({ id: uuid(21), title: "Alpha", updated_at: minutes(-30) }),
    task({
      id: uuid(22),
      title: "Beta alpha",
      status: "waiting_for_human",
      updated_at: minutes(-10),
    }),
    task({ id: uuid(23), title: "Gamma", status: "completed" }),
  ];
  const found = (filter, query = "", decisions = new Map()) =>
    filterTasks(all, filter, query, decisions).map((entry) => entry.title);
  assert.deepEqual(found("open"), ["Beta alpha", "Alpha"]);
  assert.deepEqual(found("waiting"), ["Beta alpha"]);
  // A call that waits for consent needs a person while its Task works on.
  const decisions = new Map([
    [uuid(21), 1],
    [uuid(23), 1],
  ]);
  assert.deepEqual(found("waiting", "", decisions), ["Beta alpha", "Alpha"]);
  assert.deepEqual(found("closed"), ["Gamma"]);
  assert.deepEqual(found("all", " ALPHA "), ["Beta alpha", "Alpha"]);
});

test("a gap after the last checkpoint is never shown as saved", () => {
  assert.equal(scratchState(run()), "fresh");
  const saved = { scratch_checkpoint_id: uuid(35) };
  assert.equal(scratchState(run(saved)), "checkpointed");
  assert.equal(
    scratchState(run({ ...saved, scratch_gap_detected: true })),
    "gap",
  );
  assert.equal(isWorking(run({ phase: "waiting_for_operation" })), true);
  assert.equal(isWorking(run({ phase: "retired" })), false);
});

test("Runs of one Agent are told apart by a number", () => {
  const runs = [firstRun, secondRun, thirdRun].map((id) => run({ id }));
  const names = runNames(runs, ({ id }) =>
    id === thirdRun ? "Critic" : "Reader",
  );
  assert.deepEqual([...names.values()], ["Reader 1", "Reader 2", "Critic"]);
});

test("a waiting Task says what it waits for", () => {
  const nothing = { approvals: 0, question: null };
  const question = {
    candidate_id: uuid(300),
    question: "Which year?",
    reason: "The Goal names none.",
  };
  const paused = { kind: "paused", judgments: false, reviews: false };
  const waiting = task({ status: "waiting_for_human" });
  assert.deepEqual(attentionOf(task(), nothing), []);
  assert.deepEqual(attentionOf(waiting, nothing), [paused]);
  // Before the verdicts are read, nobody knows what it waits for.
  assert.deepEqual(
    attentionOf(waiting, { approvals: 0, question: undefined }),
    [],
  );
  // Consent can be due while the peers still work on something else, and so
  // can an answer while the judge takes up another submission.
  assert.deepEqual(attentionOf(task(), { approvals: 2, question }), [
    { kind: "approvals", count: 2 },
    { kind: "judge_question", ...question },
  ]);
  assert.deepEqual(attentionOf(waiting, { approvals: 0, question }), [
    { kind: "judge_question", ...question },
  ]);
  assert.deepEqual(
    attentionOf(
      {
        ...waiting,
        started_judgment_attempts: 5,
        all_retired_review_rounds: 3,
      },
      { approvals: 0, question },
    ),
    [
      { kind: "judge_question", ...question },
      { ...paused, judgments: true, reviews: true },
    ],
  );
  assert.deepEqual(
    attentionOf(task({ status: "stopped" }), { approvals: 1, question }),
    [],
  );
});
