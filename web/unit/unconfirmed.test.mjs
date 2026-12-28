import { test } from "node:test";
import assert from "node:assert/strict";
import { unconfirmedFor } from "../src/unconfirmed.ts";

const entry = (node, kind, thread_id, count) => ({
  node: `aidash://local/${node}`,
  kind,
  thread_id,
  count,
});

test("a list counts only its kind in the Threads in view", () => {
  const entries = [
    entry("b", "task", "w1", 2),
    entry("b", "message", "w1", 5),
    entry("b", "task", "w2", 7),
  ];
  assert.deepEqual(unconfirmedFor(entries, ["task"], ["w1"]), [
    { node: "aidash://local/b", count: 2 },
  ]);
  assert.deepEqual(unconfirmedFor(entries, ["task"], ["w1", "w2"]), [
    { node: "aidash://local/b", count: 9 },
  ]);
  assert.deepEqual(unconfirmedFor(entries, ["task", "message"], ["w1"]), [
    { node: "aidash://local/b", count: 7 },
  ]);
});
