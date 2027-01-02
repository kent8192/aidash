import assert from "node:assert/strict";
import { test } from "node:test";
import {
  attemptCost,
  orderAttempts,
  spendingLine,
} from "../../src/usage/model.ts";
import {
  attempt,
  minutes,
  spending,
  uuid,
} from "../../tests/workspace-data.ts";

const credits = (amount) => amount * 1_000_000_000;

test("a call shows what it cost, or why no amount is known", () => {
  const cost = (payment, state, actual_nanocredits, locale = "en-US") =>
    attemptCost(attempt({ payment, state, actual_nanocredits }), locale);
  assert.equal(cost("metered", "completed", 12_000_000), "0.012");
  assert.equal(cost("metered", "completed", 0), "0.00");
  assert.equal(cost("metered", "completed", null), "Unknown");
  assert.equal(cost("metered", "completed", null, "ja-JP"), "不明");
  // A subscription is no price of zero.
  for (const state of ["completed", "unknown"]) {
    assert.equal(cost("included", state, null), "Included in plan");
    assert.equal(cost("included", state, null, "ja-JP"), "契約内");
  }
  // Its requests have a cost each, so the turn must not repeat it.
  assert.equal(cost("per_request", "completed", null), "—");
  // The provider may have charged for a call whose answer was lost.
  assert.equal(cost("metered", "unknown", null), "Unknown");
  assert.equal(cost("metered", "unknown", null, "ja-JP"), "不明");
  // Nobody can tell yet what a call in flight costs.
  for (const payment of ["metered", "included", "per_request"]) {
    assert.equal(cost(payment, "dispatched", null), "—");
    assert.equal(cost(payment, "rejected", 0), "0.00");
  }
});

test("a sum names the calls that it has no amount for", () => {
  const line = (given, locale = "en-US") =>
    spendingLine(spending({ spent_nanocredits: 0, ...given }), locale);
  const mixed = {
    spent_nanocredits: credits(1.25),
    included_calls: 3,
    unknown_cost_calls: 1,
  };
  assert.equal(
    line(mixed),
    "1.25 credits · Included in plan: 3 calls · Unknown: 1 call",
  );
  assert.equal(
    line(mixed, "ja-JP"),
    "1.25 クレジット · 契約内: 3 件 · 不明: 1 件",
  );
  // Work that a subscription covers did not cost "0.00 credits".
  assert.equal(line({ included_calls: 2 }), "Included in plan: 2 calls");
  assert.equal(line({ unknown_cost_calls: 2 }, "ja-JP"), "不明: 2 件");
  assert.equal(line({}), "0.00 credits");
});

test("calls that no receipt has settled come first", () => {
  const unsettled = { actual_nanocredits: null, settled_at: null };
  const sent = attempt({
    ...unsettled,
    attempt_id: uuid(1301),
    state: "dispatched",
    created_at: minutes(-40),
  });
  // Its answer was lost, but a late receipt may still settle it.
  const lost = attempt({
    ...unsettled,
    attempt_id: uuid(1304),
    state: "unknown",
    created_at: minutes(-50),
  });
  const older = attempt({ attempt_id: uuid(1302), created_at: minutes(-30) });
  const newer = attempt({ attempt_id: uuid(1303), created_at: minutes(-5) });
  assert.deepEqual(orderAttempts([older, lost, sent, newer]), [
    sent,
    lost,
    newer,
    older,
  ]);
});
