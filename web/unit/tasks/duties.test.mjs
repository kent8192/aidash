import assert from "node:assert/strict";
import { test } from "node:test";
import {
  ADVANCE_CONSENT_MAX_MS,
  bringsEvents,
  dutyActions,
  isLapsed,
  localInput,
  newDuty,
  unboundedFields,
} from "../../src/duties/model.ts";
import {
  advanceConsent,
  connection,
  duty,
  member,
  minutes,
  NOW,
  owner,
  uuid,
  workspace,
} from "../../tests/workspace-data.ts";

const form = (values) => {
  const data = new FormData();
  for (const [name, value] of Object.entries(values))
    for (const entry of [value].flat()) data.append(name, entry);
  return data;
};
const common = {
  title: " Weekly list ",
  goal: "List the new papers.",
  expression: "0 9 * * 1",
  time_zone: "Asia/Tokyo",
  every: "2",
  unit: "3600",
  event: "task.completed",
  poll_script: uuid(1100),
  poll_connection: "",
  participants: "2",
  limit: "1.5",
};

test("a trigger takes only the fields it needs", () => {
  const triggers = {
    cron: {
      kind: "cron",
      expression: "0 9 * * 1",
      time_zone: "Asia/Tokyo",
    },
    interval: { kind: "interval", every_seconds: 7200 },
    webhook: { kind: "webhook" },
    workspace_event: { kind: "workspace_event", event: "task.completed" },
    poll: {
      kind: "poll",
      script_id: uuid(1100),
      connection_id: null,
      every_seconds: 7200,
    },
  };
  const input = { year: 2026 };
  for (const [kind, trigger] of Object.entries(triggers))
    assert.deepEqual(newDuty(form({ ...common, trigger: kind }), input), {
      title: "Weekly list",
      goal: "List the new papers.",
      input,
      trigger,
      filter_script_id: null,
      initial_participants: 2,
      task_budget_limit_nanocredits: 1_500_000_000,
      coalesce_by_key: false,
    });
  assert.deepEqual(Object.keys(triggers).filter(bringsEvents), [
    "webhook",
    "workspace_event",
    "poll",
  ]);
});

test("a filter, a polled Connection and coalescing are set only when chosen", () => {
  const chosen = newDuty(
    form({
      ...common,
      trigger: "poll",
      filter_script: uuid(1101),
      poll_connection: uuid(41),
      coalesce_by_key: "on",
      limit: "",
    }),
    {},
  );
  assert.equal(chosen.filter_script_id, uuid(1101));
  assert.equal(chosen.trigger.connection_id, uuid(41));
  assert.equal(chosen.coalesce_by_key, true);
  assert.equal(chosen.task_budget_limit_nanocredits, null);
});

test("the Requester enables a Duty and the Owner can stop it", () => {
  const theirs = { requester_identity_id: member };
  const actions = (given, identity) =>
    dutyActions(duty({ ...theirs, ...given }), workspace(), identity);
  assert.deepEqual(actions({ status: "draft" }, member), {
    enable: true,
    stop: false,
    takeOver: false,
    consentInAdvance: false,
  });
  // The Owner cannot start it in the Requester's name.
  assert.equal(actions({ status: "draft" }, owner).enable, false);
  assert.equal(actions({ status: "enabled" }, owner).stop, true);
  assert.equal(actions({ status: "enabled" }, member).stop, true);
  assert.equal(actions({ status: "enabled" }, uuid(3)).stop, false);
  assert.equal(actions({ status: "stopped" }, member).enable, true);
});

test("after its Requester left, a Duty waits for someone to take it over", () => {
  // Whether it ran or was only a draft when that person left.
  for (const status of ["stopped", "draft"]) {
    const left = duty({ requester_identity_id: null, status });
    for (const identity of [owner, member]) {
      const actions = dutyActions(left, workspace(), identity);
      assert.equal(actions.takeOver, true);
      assert.equal(actions.enable, false);
    }
    const mine = { ...left, requester_identity_id: owner };
    const actions = dutyActions(mine, workspace(), owner);
    assert.equal(actions.takeOver, false);
    assert.equal(actions.enable, true);
  }
});

test("only the Owner consents in advance, and only within bounds", () => {
  const consents = (identity) =>
    dutyActions(duty(), workspace(), identity).consentInAdvance;
  assert.equal(consents(owner), true);
  assert.equal(consents(member), false);

  const bounded = advanceConsent();
  const unbounded = (given, over = connection()) =>
    unboundedFields({ ...bounded, ...given }, over, NOW);
  assert.deepEqual(unbounded({}), []);
  assert.deepEqual(unbounded({ target: " " }), ["target"]);
  assert.deepEqual(unbounded({ target: "example/*" }), ["target"]);
  assert.deepEqual(unbounded({ destination: "*" }), ["destination"]);
  assert.deepEqual(unbounded({ operation: "repos.delete" }), ["operation"]);
  assert.deepEqual(unbounded({ expires_at: minutes(0) }), ["expires_at"]);
  assert.deepEqual(unbounded({ expires_at: "" }), ["expires_at"]);
  const year = (extra) =>
    new Date(NOW + ADVANCE_CONSENT_MAX_MS + extra).toISOString();
  assert.deepEqual(unbounded({ expires_at: year(0) }), []);
  assert.deepEqual(unbounded({ expires_at: year(1) }), ["expires_at"]);
  assert.deepEqual(unboundedFields(bounded, undefined, NOW), [
    "connection_id",
    "destination",
    "operation",
  ]);
  assert.deepEqual(unbounded({}, connection({ id: uuid(41) })), [
    "connection_id",
  ]);
});

test("an advance consent lapses at the instant it names", () => {
  const consent = advanceConsent({ expires_at: minutes(10) });
  assert.equal(isLapsed(consent, NOW + 10 * 60_000 - 1), false);
  assert.equal(isLapsed(consent, NOW + 10 * 60_000), true);
});

test("a time goes into its field in the person's own zone", () => {
  const time = new Date(2026, 11, 30, 9, 5).getTime();
  assert.equal(localInput(time), "2026-12-30T09:05");
  assert.equal(new Date(localInput(time)).getTime(), time);
});
