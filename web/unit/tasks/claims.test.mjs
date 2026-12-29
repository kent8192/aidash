import assert from "node:assert/strict";
import { test } from "node:test";
import {
  claimClock,
  HARD_CAP_MS,
  heldClaims,
  LEASE_MS,
  nextInLine,
} from "../../src/tasks/claims-model.ts";
import {
  claim,
  firstRun,
  minutes,
  NOW,
  secondRun,
  thirdRun,
  uuid,
} from "../../tests/workspace-data.ts";

const minute = 60_000;

test("a lease lasts five minutes and is free at the instant it ends", () => {
  assert.equal(LEASE_MS, 5 * minute);
  assert.deepEqual(claimClock(claim(), NOW), {
    held: true,
    leaseLeft: LEASE_MS,
    capLeft: HARD_CAP_MS,
    finalLease: false,
  });
  assert.equal(claimClock(claim(), NOW + LEASE_MS - 1).held, true);
  assert.deepEqual(claimClock(claim(), NOW + LEASE_MS), {
    held: false,
    leaseLeft: 0,
    capLeft: 0,
    finalLease: false,
  });
});

test("progress renews the lease, but never past 30 minutes", () => {
  assert.equal(HARD_CAP_MS, 30 * minute);
  const renewed = claim({ expires_at: minutes(29) });
  assert.equal(claimClock(renewed, NOW + 24 * minute).finalLease, false);
  // A renewal at minute 27 would run to 32 without the cap.
  const last = claim({ expires_at: minutes(32) });
  const clock = claimClock(last, NOW + 27 * minute);
  assert.equal(clock.leaseLeft, 3 * minute);
  assert.equal(clock.capLeft, 3 * minute);
  assert.equal(clock.finalLease, true);
  assert.equal(claimClock(last, NOW + 30 * minute).held, false);
});

test("a device whose clock is slow never shows more than the rules allow", () => {
  const clock = claimClock(claim(), NOW - 60 * minute);
  assert.equal(clock.leaseLeft, LEASE_MS);
  assert.equal(clock.capLeft, HARD_CAP_MS);
});

test("a released claim is free before its lease ends", () => {
  const released = claim({ released_at: minutes(1) });
  assert.equal(claimClock(released, NOW + minute).held, false);
});

test("a waiting peer goes before the former holder", () => {
  const queue = claim({ waiting_run_ids: [secondRun, thirdRun, firstRun] });
  assert.equal(nextInLine(queue), secondRun);
  assert.equal(nextInLine(claim()), null);
});

test("only held claims are listed, the next to lapse first", () => {
  const soon = claim({ id: uuid(201), expires_at: minutes(2) });
  const later = claim({ id: uuid(202), expires_at: minutes(4) });
  const lapsed = claim({ id: uuid(203), expires_at: minutes(-1) });
  assert.deepEqual(heldClaims([later, lapsed, soon], NOW), [soon, later]);
});
