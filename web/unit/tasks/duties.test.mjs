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
  workspaceAs,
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
  agent: "a",
  "version-a": "1",
  "count-a": "2",
  concurrency: "64",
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
      roster: [
        {
          agent: { agent_id: "a", agent_version: "1" },
          count: 2,
          auto_update: false,
        },
      ],
      initial_participants: 2,
      max_concurrency: 64,
    });
  }
  assert.deepEqual(Object.keys(triggers).filter(bringsEvents), [
    "webhook",
    "workspace_event",
    "poll",
  ]);
});

test("a filter and coalescing are set only when chosen", () => {
  const chosen = newDuty(
    form({
      ...common,
      trigger: "webhook",
      filter_script: uuid(1101),
      coalesce_by_key: "on",
    }),
    {},
  );
  assert.equal(chosen.filter_script_tool_id, uuid(1101));
  assert.equal(chosen.coalesce_by_key, true);
});

test("the Requester enables a Duty and administrators can stop it", () => {
  const theirs = (status) => duty({ requester_identity_id: member, status });
  const forMember = (status, identity = member) =>
    dutyActions(theirs(status), workspaceAs("member"), identity);
  assert.deepEqual(forMember("draft"), {
    enable: true,
    stop: false,
    takeOver: false,
    consentInAdvance: false,
  });
  assert.equal(forMember("stopped").enable, true);
  assert.equal(forMember("enabled").stop, true);
  assert.equal(forMember("enabled", uuid(4)).stop, false);
  for (const role of ["owner", "admin"]) {
    const actions = (status) =>
      dutyActions(theirs(status), workspaceAs(role), owner);
    // Nobody starts it in the Requester's name.
    assert.equal(actions("draft").enable, false, role);
    assert.equal(actions("enabled").stop, true, role);
  }
});

test("after its Requester left, a Duty waits for someone to take it over", () => {
  const left = duty({
    requester_identity_id: null,
    status: "stopped",
    stop_reason: "requester_left",
  });
  for (const role of ["owner", "admin", "member"]) {
    const actions = dutyActions(left, workspaceAs(role), member);
    assert.equal(actions.takeOver, true, role);
    assert.equal(actions.enable, false, role);
  }
  const mine = { ...left, requester_identity_id: member };
  const actions = dutyActions(mine, workspaceAs("member"), member);
  assert.equal(actions.takeOver, false);
  assert.equal(actions.enable, true);
});

test("only administrators consent in advance, and only within bounds", () => {
  const consents = (role) =>
    dutyActions(duty(), workspaceAs(role), owner).consentInAdvance;
  assert.equal(consents("owner"), true);
  assert.equal(consents("admin"), true);
  assert.equal(consents("member"), false);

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
