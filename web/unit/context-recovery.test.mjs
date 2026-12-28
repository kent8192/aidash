import assert from "node:assert/strict";
import test from "node:test";
import {
  canManuallyRecompact,
  contextFailureMessage,
  contextPauseReason,
  contextRetryFacts,
  exhaustedSummary,
  formatSummaryExhaustionFacts,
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

test("diagnostics distinguish default exhaustion, explicit exhaustion, and summary_unavailable", () => {
  const defaultMsg = contextFailureMessage(
    "summary_allowance_exhausted",
    "until_accepted",
    "en-US",
  );
  const explicitMsg = contextFailureMessage(
    "summary_allowance_exhausted",
    "run",
    "en-US",
  );
  const unavailableMsg = contextFailureMessage(
    "summary_unavailable",
    undefined,
    "en-US",
  );
  assert.match(defaultMsg, /until the next accepted inference/i);
  assert.match(defaultMsg, /can authorize one more call/i);
  assert.match(explicitMsg, /explicit lifetime/i);
  assert.match(explicitMsg, /cannot be extended/i);
  assert.match(unavailableMsg, /unavailable or not approved/i);
  assert.match(unavailableMsg, /ordinary Resume/i);
});

test("summary exhaustion facts report scope, usage, limit, last savings, and needed reduction", () => {
  const facts = formatSummaryExhaustionFacts(exhaustion(), "en-US");
  assert.deepEqual(facts, [
    ["Scope", "Until next accepted inference (default)", false],
    ["Summary calls used", "8", true],
    ["Summary call limit", "8", true],
    ["Last summary saved", "12,340 tokens", true],
    ["Required reduction", "4,500 tokens", true],
  ]);

  const noPreviousFacts = formatSummaryExhaustionFacts(
    exhaustion({
      scope: "run",
      used: 3,
      limit: 3,
      last_reduction_tokens: null,
    }),
    "ja-JP",
  );
  assert.deepEqual(noPreviousFacts, [
    ["適用範囲", "Run 通算（明示設定）", false],
    ["要約の使用回数", "3", true],
    ["要約の上限回数", "3", true],
    ["前回要約の削減量", "記録なし", false],
    ["追加で必要な削減量", "4,500 トークン", true],
  ]);
});

test("zero retries reports the original attempt only while the Intervention is open", () => {
  const paused = {
    context_reason: "context_retry_exhausted",
    context_retry_intervention: {
      resolver: "authorized_resume",
      rejection_class: "broker_request_body_too_large",
      attempts_used: 1,
      retry_limit: 0,
    },
  };
  assert.deepEqual(contextRetryFacts(paused, "PAUSED", "en-US"), [
    ["Rejection", "broker_request_body_too_large", true],
    ["Attempts including first request", "1", true],
    ["Retry limit", "0", true],
  ]);
  assert.deepEqual(contextRetryFacts(paused, "ACTIVE", "en-US"), []);
  assert.match(
    contextFailureMessage(paused.context_reason, undefined, "ja-JP"),
    /再試行/,
  );
  assert.match(
    contextFailureMessage("model_context_window_exceeded", undefined, "en-US"),
    /while generating/,
  );
  assert.match(
    contextFailureMessage("context_unreducible", undefined, "en-US"),
    /rejected the minimum/,
  );
});
