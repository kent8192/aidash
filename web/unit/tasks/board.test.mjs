import assert from "node:assert/strict";
import { test } from "node:test";
import { hasNewerVersion, projectBoard } from "../../src/tasks/board-model.ts";
import {
  composeMessage,
  showMentions,
  unpostedRequest,
} from "../../src/tasks/conversation-model.ts";
import {
  boardEntry,
  detail,
  firstRun,
  goal,
  message,
  minutes,
  uuid,
} from "../../tests/workspace-data.ts";

test("the Board shows the conversation's entries in lanes, newest first", () => {
  const older = boardEntry("finding", { id: uuid(101) });
  const newer = boardEntry("finding", {
    id: uuid(102),
    created_at: minutes(-2),
  });
  const plan = boardEntry("announcement", { id: uuid(103) });
  const lanes = new Map(
    projectBoard([older, plan, newer]).map(({ kind, entries }) => [
      kind,
      entries,
    ]),
  );
  assert.deepEqual(lanes.get("finding"), [newer, older]);
  assert.deepEqual(lanes.get("announcement"), [plan]);
  // Every kind keeps its place, so an empty lane says nothing was posted.
  assert.deepEqual(
    [...lanes.keys()],
    [
      "announcement",
      "claim",
      "progress",
      "finding",
      "handover",
      "question",
      "candidate_submitted",
      "judge_defect",
      "goal_revised",
    ],
  );
  assert.equal([...lanes.values()].flat().length, 3);
});

test("a newer Artifact version is a hint; the entry keeps its own", () => {
  const cited = { artifact_id: uuid(500), version: 1, name: "comparison.md" };
  assert.equal(hasNewerVersion({ ...cited, newest_version: 2 }), true);
  assert.equal(hasNewerVersion({ ...cited, newest_version: 1 }), false);
});

test("a person reaches all Runs, one Run, or the author of a Message", () => {
  const send = (audience) => composeMessage("  Check table 2. ", audience);
  assert.deepEqual(send({ to: "everyone" }), {
    body: "Check table 2.",
    board_kind: "announcement",
  });
  assert.deepEqual(send({ to: "question" }), {
    body: "Check table 2.",
    board_kind: "question",
  });
  assert.deepEqual(send({ to: "run", run: firstRun }), {
    body: `@${firstRun} Check table 2.`,
  });
  assert.deepEqual(send({ to: "author", message: uuid(100) }), {
    body: "Check table 2.",
    reply_to_id: uuid(100),
  });
});

test("mentions read as names, and an unknown one stays as written", () => {
  const nameOf = (id) => (id === firstRun ? "Reader 1" : null);
  assert.equal(
    showMentions(`@${firstRun.toUpperCase()} and @${uuid(9)}`, nameOf),
    `@Reader 1 and @${uuid(9)}`,
  );
});

test("the first request is shown once, posted or not", () => {
  const first = goal();
  const posted = message({
    board_kind: "goal_revised",
    created_at: first.created_at,
  });
  assert.equal(unpostedRequest(detail({ goals: [first] }), []), first);
  assert.equal(unpostedRequest(detail({ goals: [first] }), [posted]), null);
});
