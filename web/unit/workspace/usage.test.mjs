import assert from "node:assert/strict";
import { test } from "node:test";
import { leftFor, orderAttempts, shareOf } from "../../src/usage/model.ts";
import {
  allowance,
  attempt,
  minutes,
  uuid,
} from "../../tests/workspace-data.ts";

const credits = (amount) => amount * 1_000_000_000;

test("the Goal judge's headroom is out of reach for ordinary work", () => {
  // 10 credits: 2 spent, 1 reserved and 1 kept back for judgments.
  assert.equal(leftFor(allowance(), "work"), credits(6));
  assert.equal(leftFor(allowance(), "dreaming"), credits(6));
  assert.equal(leftFor(allowance(), "judgment"), credits(7));
  const spent = allowance({ spent_nanocredits: credits(8) });
  assert.equal(leftFor(spent, "work"), 0);
  assert.equal(leftFor(spent, "judgment"), credits(1));
  assert.equal(leftFor(allowance({ limit_nanocredits: null }), "work"), null);
});

test("a reservation counts until its call settles", () => {
  const before = allowance({ reserved_nanocredits: credits(3) });
  const settled = allowance({
    reserved_nanocredits: 0,
    spent_nanocredits: credits(2.5),
  });
  assert.equal(leftFor(before, "work"), credits(4));
  assert.equal(leftFor(settled, "work"), credits(6.5));
});

test("a bar shows a share between nothing and everything", () => {
  assert.equal(shareOf(credits(5), credits(10)), 0.5);
  assert.equal(shareOf(credits(12), credits(10)), 1);
  assert.equal(shareOf(credits(1), 0), 0);
});

test("calls whose cost is still unknown come first", () => {
  const unsettled = { actual_nanocredits: null, settled_at: null };
  const sent = attempt({
    ...unsettled,
    attempt_id: uuid(1301),
    state: "dispatched",
    created_at: minutes(-40),
  });
  // Its answer was lost, so its reservation still counts.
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
