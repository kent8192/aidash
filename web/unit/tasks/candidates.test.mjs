import assert from "node:assert/strict";
import { test } from "node:test";
import {
  candidateLanes,
  isOutdated,
  judgmentsOf,
  openQuestion,
  replacementOf,
} from "../../src/tasks/candidates-model.ts";
import {
  candidate,
  firstRun,
  judgment,
  minutes,
  secondRun,
  thirdRun,
  uuid,
} from "../../tests/workspace-data.ts";

const judged = candidate({ id: uuid(310), created_at: minutes(-30) });

test("only its submitter replaces a candidate that is being judged", () => {
  const replaced = { ...judged, status: "superseded" };
  const peers = candidate({
    id: uuid(311),
    submitter_run_id: secondRun,
    status: "queued",
    created_at: minutes(-25),
  });
  const own = candidate({ id: uuid(312), created_at: minutes(-20) });
  const later = candidate({ id: uuid(313), created_at: minutes(-10) });
  // The peer submitted first, and still did not take the place.
  assert.equal(replacementOf(replaced, [replaced, peers]), null);
  assert.equal(replacementOf(replaced, [later, peers, own, replaced]), own);
  assert.equal(replacementOf(judged, [judged, own]), null);
  // A submission against another Goal revision replaces nothing here.
  assert.equal(
    replacementOf(replaced, [replaced, { ...own, goal_revision: 2 }]),
    null,
  );
});

test("peers' candidates wait in order and leave the judgment alone", () => {
  const second = candidate({
    id: uuid(321),
    submitter_run_id: thirdRun,
    status: "queued",
    created_at: minutes(-5),
  });
  const first = candidate({
    id: uuid(320),
    submitter_run_id: secondRun,
    status: "queued",
    created_at: minutes(-15),
  });
  const lanes = candidateLanes([second, judged, first], 1);
  assert.equal(lanes.active, judged);
  assert.deepEqual(lanes.queue, [first, second]);
  assert.deepEqual(lanes.settled, []);
});

test("a new Goal revision takes older submissions out of judgment", () => {
  const queued = candidate({ id: uuid(330), status: "queued" });
  const fresh = candidate({ id: uuid(331), goal_revision: 2 });
  const lanes = candidateLanes([judged, queued, fresh], 2);
  assert.equal(lanes.active, fresh);
  assert.deepEqual(lanes.queue, []);
  assert.deepEqual(lanes.settled, [queued, judged]);
  assert.equal(isOutdated(judged, 2), true);
  assert.equal(isOutdated(fresh, 2), false);
});

test("the judge's open question comes from its last adopted verdict", () => {
  const held = candidate({ status: "needs_human_decision" });
  const asked = judgment({
    number: 2,
    verdict: {
      verdict: "needs_human_decision",
      question: "Which year counts?",
      reason: "The Goal names none.",
    },
  });
  const discarded = judgment({
    id: uuid(401),
    number: 3,
    state: "discarded",
    verdict: { verdict: "needs_human_decision", question: "Old?", reason: "" },
  });
  const other = judgment({ id: uuid(402), candidate_id: uuid(399) });
  assert.deepEqual(judgmentsOf(held, [asked, other, discarded]), [
    discarded,
    asked,
  ]);
  assert.deepEqual(openQuestion([held], [asked, discarded]), {
    candidate_id: held.id,
    judgment_id: asked.id,
    asked_at: asked.settled_at,
    question: "Which year counts?",
    reason: "The Goal names none.",
  });
  assert.equal(openQuestion([judged], [asked]), null);
  assert.equal(held.submitter_run_id, firstRun);
});
