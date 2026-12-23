import { test } from "node:test";
import assert from "node:assert/strict";
import { driveAnswer, switchAnswer } from "../src/embedding-retry-model.ts";

const pending = { id: "search", version: "2.0.0" };
const settings = { pending, revision: 9 };
const retry = {
  attempt: "d565758a-0b8b-40c0-b627-103169cbb9ab",
  target: "search@2.0.0",
  source: "drive",
  ordinal: 39,
  cost_micros: null,
};

test("neither estimate can authorize a retry", () => {
  assert.equal(
    driveAnswer({ id: "request", estimated_micros: 13000000 }, "approve"),
    null,
  );
  assert.equal(
    switchAnswer({ settings, estimate: { drive_files: 100 } }, "approve"),
    null,
  );
  assert.equal(
    switchAnswer(
      { settings: { ...settings, pending: null }, retry },
      "approve",
    ),
    null,
  );
  assert.equal(
    switchAnswer(
      { settings, retry: { ...retry, target: "other@2.0.0" } },
      "decline",
    ),
    null,
  );
});

test("Drive answers bind the publication and attempt without sending private input details", () => {
  const request = { id: "request", path: "private/alice/report.txt", retry };
  assert.deepEqual(driveAnswer(request, "approve"), {
    action: "decide_index_retry",
    id: request.id,
    retry: { attempt: retry.attempt, decision: "approve" },
  });
  assert.equal(
    driveAnswer(
      { ...request, retry: { ...retry, source: "thread" } },
      "approve",
    ),
    null,
  );
});

test("switch decisions bind both kinds of input to the displayed generation", () => {
  for (const source of ["thread", "drive"]) {
    for (const decision of ["approve", "decline"]) {
      const view = { settings, retry: { ...retry, source } };
      assert.deepEqual(switchAnswer(view, decision), {
        embedding: pending,
        expected_revision: 9,
        retry: { attempt: retry.attempt, decision },
      });
    }
  }
});
