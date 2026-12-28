import assert from "node:assert/strict";
import test from "node:test";
import {
  canManuallyRecompact,
  contextPauseReason,
  exhaustedSummary,
} from "../src/collaboration/context-recovery-model.ts";

const exhaustion = (over = {}) => ({
  pause_id: "11111111-1111-4111-8111-111111111111",
  scope: "until_accepted",
  used: 8,
  limit: 8,
  last_reduction_tokens: 12340,
  needed_tokens: 4500,
  ...over,
});

test("exhaustion details and manual recompaction apply only to paused default exhaustion", () => {
  const defaultState = {
    context_reason: "summary_allowance_exhausted",
    summary_exhaustion: exhaustion(),
  };
  assert.deepEqual(exhaustedSummary(defaultState, "PAUSED"), exhaustion());
  assert.equal(
    canManuallyRecompact(exhaustedSummary(defaultState, "PAUSED")),
    true,
  );
  // A stale response for an active or cancelled Run offers no exhaustion or action.
  assert.equal(exhaustedSummary(defaultState, "ACTIVE"), undefined);
  assert.equal(
    canManuallyRecompact(exhaustedSummary(defaultState, "ACTIVE")),
    false,
  );

  const explicitState = {
    context_reason: "summary_allowance_exhausted",
    summary_exhaustion: exhaustion({ scope: "run", used: 3, limit: 3 }),
  };
  assert.deepEqual(
    exhaustedSummary(explicitState, "PAUSED"),
    exhaustion({ scope: "run", used: 3, limit: 3 }),
  );
  assert.equal(
    canManuallyRecompact(exhaustedSummary(explicitState, "PAUSED")),
    false,
  );

  // Legacy summary_unavailable never exposes exhaustion or manual recompaction.
  const unavailableState = {
    context_reason: "summary_unavailable",
    summary_exhaustion: exhaustion(),
  };
  assert.equal(exhaustedSummary(unavailableState, "PAUSED"), undefined);
  assert.equal(
    contextPauseReason(unavailableState, "PAUSED"),
    "summary_unavailable",
  );
});
