import assert from "node:assert/strict";
import { test } from "node:test";
import {
  countKinds,
  hasNewerVersion,
  shownMessages,
} from "../../src/tasks/board-model.ts";
import {
  composeMessage,
  showMentions,
  unpostedRequest,
} from "../../src/tasks/conversation-model.ts";
import {
  detail,
  firstRun,
  goal,
  message,
  uuid,
} from "../../tests/workspace-data.ts";

test("the Board is a part of the conversation, in the same order", () => {
  const said = message();
  const defect = message({ id: uuid(101), board_kind: "judge_defect" });
  const plan = message({ id: uuid(102), board_kind: "announcement" });
  const found = message({ id: uuid(103), board_kind: "finding" });
  const more = message({ id: uuid(104), board_kind: "finding" });
  const all = [said, defect, plan, found, more];
  assert.deepEqual(shownMessages(all, "all"), all);
  assert.deepEqual(shownMessages(all, "board"), [defect, plan, found, more]);
  assert.deepEqual(shownMessages(all, "finding"), [found, more]);
  assert.deepEqual(shownMessages(all, "question"), []);
  // Kinds nobody used offer nothing to look at; the others keep one order.
  assert.deepEqual(countKinds(all), [
    { kind: "announcement", count: 1 },
    { kind: "finding", count: 2 },
    { kind: "judge_defect", count: 1 },
  ]);
  assert.deepEqual(countKinds([said]), []);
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
