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
  topic: "task.completed",
  poll_script: uuid(1100),
  poll_connection: uuid(41),
  participants: "2",
  limit: "1.5",
};

test("a trigger takes only the fields it needs", () => {
  const triggers = {
    cron: {
      trigger_kind: "schedule",
      trigger_config: {
        kind: "cron",
        expression: "0 9 * * 1",
        time_zone: "Asia/Tokyo",
      },
    },
    interval: {
      trigger_kind: "schedule",
      trigger_config: { kind: "interval", every_seconds: 7200 },
    },
    webhook: { trigger_kind: "webhook", trigger_config: {} },
    workspace_event: {
      trigger_kind: "workspace_event",
      trigger_config: { topic: "task.completed" },
    },
    poll: { trigger_kind: "poll", trigger_config: { every_seconds: 7200 } },
  };
  const input = { year: 2026 };
  for (const [choice, trigger] of Object.entries(triggers)) {
    // Only a poll runs a Script to look for events, and it reads a Connection.
    const polls = choice === "poll";
    assert.deepEqual(newDuty(form({ ...common, trigger: choice }), input), {
      title: "Weekly list",
      goal: "List the new papers.",
      input,
      trigger,
      connection_id: polls ? uuid(41) : null,
      poll_script_tool_id: polls ? uuid(1100) : null,
      filter_script_tool_id: null,
      coalesce_by_key: false,
      initial_participants: 2,
      budget_limit_nanocredits: 1_500_000_000,
    });
  }
  assert.deepEqual(Object.keys(triggers).filter(bringsEvents), [
    "webhook",
    "workspace_event",
    "poll",
  ]);
});

test("a filter, a limit and coalescing are set only when chosen", () => {
  const chosen = newDuty(
    form({
      ...common,
      trigger: "webhook",
      filter_script: uuid(1101),
      coalesce_by_key: "on",
      limit: "",
    }),
    {},
  );
  assert.equal(chosen.filter_script_tool_id, uuid(1101));
  assert.equal(chosen.coalesce_by_key, true);
  assert.equal(chosen.budget_limit_nanocredits, null);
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
  const left = duty({
    requester_identity_id: null,
    status: "stopped",
    stop_reason: "requester_left",
  });
  for (const identity of [owner, member]) {
    const actions = dutyActions(left, workspace(), identity);
    assert.equal(actions.takeOver, true);
    assert.equal(actions.enable, false);
  }
  const mine = { ...left, requester_identity_id: owner };
  const actions = dutyActions(mine, workspace(), owner);
  assert.equal(actions.takeOver, false);
  assert.equal(actions.enable, true);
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

test("an advance consent ends at the instant it names, or when taken back", () => {
  const consent = advanceConsent({ expires_at: minutes(10) });
  assert.equal(isLapsed(consent, NOW + 10 * 60_000 - 1), false);
  assert.equal(isLapsed(consent, NOW + 10 * 60_000), true);
  assert.equal(isLapsed({ ...consent, revoked_at: minutes(-1) }, NOW), true);
});

test("a time goes into its field in the person's own zone", () => {
  const time = new Date(2026, 11, 30, 9, 5).getTime();
  assert.equal(localInput(time), "2026-12-30T09:05");
  assert.equal(new Date(localInput(time)).getTime(), time);
});
