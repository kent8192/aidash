import assert from "node:assert/strict";
import test from "node:test";
import {
  canRecompactRun,
  resumableRun,
} from "../src/collaboration/thread-model.ts";

const paused = (semantic_reason) => ({
  phase: "READY",
  control: "PAUSED",
  recovery: { semantic_reason },
});

test("a Run whose only way on is a follow-up Task cannot be resumed (#127)", () => {
  for (const reason of [
    "invalidated",
    "context_budget",
    "durable_memory_budget",
    "embedding_model_not_found",
  ]) {
    assert.equal(resumableRun(paused(reason)), false, reason);
  }
});

test("a Run whose cause offers a retry of its unchanged Binding can be resumed", () => {
  for (const reason of [
    "pending",
    "unavailable",
    "stale",
    "retries_exhausted",
    "authority",
    "configuration",
    "allowance",
    "provider_contract",
  ]) {
    assert.equal(resumableRun(paused(reason)), true, reason);
  }
  assert.equal(resumableRun({ phase: "READY", control: "PAUSED" }), true);
});

test("summary allowance exhaustion disables ordinary and bulk Resume while preserving legacy summary_unavailable (#1634)", () => {
  const pauseId = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
  for (const scope of ["until_accepted", "run"]) {
    assert.equal(
      resumableRun({
        phase: "READY",
        control: "PAUSED",
        recovery: {
          context_reason: "summary_allowance_exhausted",
          summary_exhaustion: {
            pause_id: pauseId,
            scope,
            used: 8,
            limit: 8,
            last_reduction_tokens: 1200,
            needed_tokens: 450,
          },
        },
      }),
      false,
      scope,
    );
  }
  assert.equal(
    resumableRun({
      phase: "READY",
      control: "PAUSED",
      recovery: { context_reason: "summary_unavailable" },
    }),
    true,
  );
  assert.equal(
    canRecompactRun({
      phase: "READY",
      control: "PAUSED",
      recovery: {
        context_reason: "summary_allowance_exhausted",
        summary_exhaustion: {
          pause_id: pauseId,
          scope: "until_accepted",
          used: 8,
          limit: 8,
          last_reduction_tokens: 1200,
          needed_tokens: 450,
        },
      },
    }),
    true,
  );
  assert.equal(
    canRecompactRun({
      phase: "READY",
      control: "PAUSED",
      recovery: {
        context_reason: "summary_allowance_exhausted",
        summary_exhaustion: {
          pause_id: pauseId,
          scope: "run",
          used: 4,
          limit: 4,
          last_reduction_tokens: null,
          needed_tokens: 450,
        },
      },
    }),
    false,
  );
  assert.equal(
    canRecompactRun({
      phase: "READY",
      control: "PAUSED",
      recovery: {
        semantic_reason: "invalidated",
        context_reason: "summary_allowance_exhausted",
        summary_exhaustion: {
          pause_id: pauseId,
          scope: "until_accepted",
          used: 8,
          limit: 8,
          last_reduction_tokens: null,
          needed_tokens: 450,
        },
      },
    }),
    false,
  );
});
