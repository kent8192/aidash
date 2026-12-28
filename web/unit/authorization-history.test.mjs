import assert from "node:assert/strict";
import test from "node:test";
import { historyEntry } from "../src/authorization-history.ts";

const counts = {
  decision_sequence: 17,
  evaluations: 0,
  reuses: 359,
  total_evaluations: 1,
  total_reuses: 359,
  complete: false,
};

test("an increment on a new page identifies the original check and never adds a refusal", () => {
  const kind = "auxiliary_increment";
  for (const complete of [false, true]) {
    assert.deepEqual(
      historyEntry({
        kind,
        counts: { ...counts, complete, reuses: complete ? 0 : 359 },
      }),
      { kind, parent: 17, evaluations: 1, reuses: 359, complete },
    );
  }
});

test("malformed or unknown updates cannot become refusals or exact counts", () => {
  for (const invalid of [
    null,
    {},
    { ...counts, complete: "false" },
    { ...counts, total_reuses: -1 },
    { ...counts, total_evaluations: 0 },
  ]) {
    assert.deepEqual(
      historyEntry({ kind: "auxiliary_increment", counts: invalid }),
      { kind: "unknown" },
    );
  }
  assert.deepEqual(
    historyEntry({ kind: "future", decision: { allowed: false } }),
    { kind: "unknown" },
  );
});
