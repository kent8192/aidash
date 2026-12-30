import assert from "node:assert/strict";
import { test } from "node:test";
import {
  currentGoal,
  DEFAULT_CONCURRENCY,
  DEFAULT_PARTICIPANTS,
  deliverableOf,
  filterTasks,
  isWorking,
  latestWorkers,
  MAX_PARTICIPANTS,
  mayDecide,
  mayReviseGoal,
  newTask,
  runBoard,
  runColumns,
  runNames,
  scratchState,
  taskSearch,
  usedLimits,
  waitOf,
} from "../../src/tasks/model.ts";
import {
  agent,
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
  workspaceAs,
} from "../../tests/workspace-data.ts";

const form = (values) => {
  const data = new FormData();
  for (const [name, value] of Object.entries(values)) data.set(name, value);
  return data;
};

const nothing = { input_file_ids: [], agents: [] };

test("a request alone starts three peers that can become eight", () => {
  assert.equal(DEFAULT_PARTICIPANTS, 3);
  assert.equal(DEFAULT_CONCURRENCY, 8);
  assert.equal(MAX_PARTICIPANTS, 1024);
  // The inline composer sends the text; the server picks the Agents.
  assert.deepEqual(
    newTask(form({ request: "  Compare the papers. " }), nothing),
    {
      request: "Compare the papers.",
      initial_participants: 3,
      max_concurrency: 8,
      max_judgment_attempts: 5,
    },
  );
});

test("a Task takes its scale, limits, files and Agents from the form", () => {
  const filled = form({
    request: "Compare the papers.",
    title: " Papers ",
    participants: "300",
    concurrency: "1024",
    judgment_attempts: "9",
    limit: "2.5",
  });
  const picked = {
    input_file_ids: [uuid(600)],
    agents: [agent({ version: "4" })],
  };
  assert.deepEqual(newTask(filled, picked), {
    request: "Compare the papers.",
    title: "Papers",
    initial_participants: 300,
    max_concurrency: 1024,
    max_judgment_attempts: 9,
    agents: [{ agent_id: agent().id, agent_version: "4" }],
    budget_limit_nanocredits: 2_500_000_000,
    input_file_ids: [uuid(600)],
  });
});

test("only the Requester revises the Goal; administrators decide as well", () => {
  const theirs = task({ requester_identity_id: member });
  assert.equal(mayReviseGoal(theirs, member), true);
  assert.equal(mayReviseGoal(theirs, owner), false);
  assert.equal(mayDecide(theirs, workspaceAs("member"), member), true);
  assert.equal(mayDecide(theirs, workspaceAs("member"), uuid(4)), false);
  assert.equal(mayDecide(theirs, workspaceAs("owner"), owner), true);
  assert.equal(mayDecide(theirs, workspaceAs("admin"), uuid(3)), true);
  const done = task({ status: "completed" });
  assert.equal(mayReviseGoal(done, owner), false);
  assert.equal(mayDecide(done, workspaceAs("owner"), owner), false);
});

test("the address of a Task names its view and what the person came for", () => {
  assert.deepEqual(taskSearch({ view: "activity", card: uuid(700) }), {
    view: "activity",
    card: uuid(700),
  });
  // Only the Activity has a place for the history of a Run.
  const opened = { view: "activity", run: firstRun };
  assert.deepEqual(taskSearch(opened), opened);
  assert.deepEqual(taskSearch({ run: firstRun }), {});
  assert.deepEqual(taskSearch({ ...opened, run: 7 }), { view: "activity" });
  // The conversation is what the bare address shows; old views are gone.
  for (const view of ["conversation", "board", "graph", "runs", 1, undefined])
    assert.deepEqual(taskSearch({ view, card: "" }), {}, String(view));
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

test("the participants at work are listed by who got on last, up to a limit", () => {
  const at = (id, offset, given) =>
    run({ id: uuid(id), last_progress_at: minutes(offset), ...given });
  const runs = [
    at(61, -9),
    at(62, -1),
    at(63, 0, { phase: "retired" }),
    at(64, 0, { role_kind: "goal_judge" }),
    at(65, -4, { phase: "waiting_for_human" }),
  ];
  const ids = (most) => latestWorkers(runs, most).map(({ id }) => id);
  assert.deepEqual(ids(), [uuid(62), uuid(65), uuid(61)]);
  assert.deepEqual(ids(2), [uuid(62), uuid(65)]);
});

test("a limit is used up when nothing of it is left", () => {
  assert.deepEqual(usedLimits(task()), { judgments: false, reviews: false });
  assert.deepEqual(
    usedLimits(
      task({ started_judgment_attempts: 5, all_retired_review_rounds: 2 }),
    ),
    { judgments: true, reviews: false },
  );
  assert.equal(
    usedLimits(task({ all_retired_review_rounds: 3 })).reviews,
    true,
  );
});

test("the board puts each Run in one column, the latest progress first", () => {
  const phases = [
    "ready",
    "running",
    "waiting_for_human",
    "waiting_for_operation",
    "completed",
    "retired",
    "stopped",
    "failed",
  ];
  const runs = phases.flatMap((phase, index) => [
    run({
      id: `${phase} old`,
      phase,
      last_progress_at: minutes(-60 - index),
    }),
    run({ id: `${phase} new`, phase, last_progress_at: minutes(index - 20) }),
  ]);
  const order = runs.map(({ id }) => id);
  const board = runBoard(runs);
  assert.deepEqual(Object.keys(board), [...runColumns]);
  const ids = (column) => board[column].map(({ id }) => id);
  assert.deepEqual(ids("ready"), ["ready new", "ready old"]);
  assert.deepEqual(ids("running"), ["running new", "running old"]);
  assert.deepEqual(ids("waiting"), [
    "waiting_for_operation new",
    "waiting_for_human new",
    "waiting_for_human old",
    "waiting_for_operation old",
  ]);
  assert.deepEqual(ids("ended"), [
    "failed new",
    "stopped new",
    "retired new",
    "completed new",
    "completed old",
    "retired old",
    "stopped old",
    "failed old",
  ]);
  // The records of the Task stay as they were.
  assert.deepEqual(
    runs.map(({ id }) => id),
    order,
  );
  assert.deepEqual(runBoard([]), {
    ready: [],
    running: [],
    waiting: [],
    ended: [],
  });
});

test("a wait is told as exactly as the server knows it", () => {
  const wait = (wait_reason, wait_detail = null) =>
    waitOf({ wait_reason, wait_detail });
  assert.equal(wait(null), null);
  assert.equal(wait(null, "worker_slot"), "worker_slot");
  assert.equal(wait(null, "model_reply"), "model_reply");
  assert.equal(wait("external_operation"), "external_operation");
  assert.equal(wait("external_operation", "retry_backoff"), "retry_backoff");
  // What a person has to settle is never hidden behind something else.
  for (const reason of ["human_question", "consent", "budget"])
    assert.equal(wait(reason, "model_reply"), reason);
});
