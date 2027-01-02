import assert from "node:assert/strict";
import { test } from "node:test";
import {
  changesSince,
  closedApprovals,
  consentResponse,
  decisionOf,
  decisionsByTask,
  isUnsettled,
  mayRespond,
  openApprovals,
  operationResponse,
  proposedCalls,
} from "../../src/approvals/model.ts";
import {
  call,
  consent,
  digest,
  member,
  minutes,
  operation,
  owner,
  task,
  uuid,
  workspaceAs,
} from "../../tests/workspace-data.ts";

test("consent covers one exact call, so any change voids the answer", () => {
  const read = consent();
  assert.deepEqual(changesSince(read, consent()), []);
  const changes = {
    connection_id: uuid(41),
    destination: "uploads.github.com",
    operation: "issues.comment",
    target: "example/other",
    arguments_sha256: digest("f"),
  };
  for (const [field, value] of Object.entries(changes))
    assert.deepEqual(
      changesSince(read, consent({ call: call({ [field]: value }) })),
      [field],
    );
  // The answer carries the call the person read, for the server to compare.
  assert.deepEqual(consentResponse(read, "approve"), {
    kind: "consent",
    decision: "approve",
    call: read.call,
  });
});

test("consent that was given, refused or voided asks nothing again", () => {
  assert.equal(decisionOf(consent()), "consent");
  for (const status of ["approved", "denied", "invalidated"])
    assert.equal(decisionOf(consent({ status })), null);
});

test("the Requester or an administrator in the Workspace answers", () => {
  const theirs = task({ requester_identity_id: member });
  assert.equal(mayRespond(theirs, workspaceAs("member"), member), true);
  assert.equal(mayRespond(theirs, workspaceAs("member"), uuid(4)), false);
  assert.equal(mayRespond(undefined, workspaceAs("member"), member), false);
  for (const role of ["owner", "admin"]) {
    assert.equal(mayRespond(theirs, workspaceAs(role), owner), true, role);
    // Knowing that a Restricted Workspace exists is not being in it.
    const outside = workspaceAs(role, { is_member: false });
    assert.equal(mayRespond(theirs, outside, owner), false, role);
  }
});

test("a call whose outcome is unknown takes evidence or a stop, no resend", () => {
  const unknown = operation();
  assert.equal(isUnsettled(unknown), true);
  assert.equal(decisionOf(unknown), "outcome");
  assert.deepEqual(
    operationResponse(unknown, {
      resolution: "attach_receipt",
      reference: "https://github.com/example/papers/issues/7",
    }),
    {
      kind: "operation",
      operation_id: unknown.operation_id,
      resolution: "attach_receipt",
      reference: "https://github.com/example/papers/issues/7",
    },
  );
  assert.deepEqual(operationResponse(unknown, { resolution: "stop" }), {
    kind: "operation",
    operation_id: unknown.operation_id,
    resolution: "stop",
  });
});

test("evidence still settles an outcome whose dependent work was stopped", () => {
  const stopped = operation({ dependent_work_stopped_at: minutes(-1) });
  assert.equal(decisionOf(stopped), null);
  assert.equal(isUnsettled(stopped), true);
  for (const state of [
    "succeeded",
    "failed_after_send",
    "definitely_not_sent",
    "stopped",
  ])
    assert.equal(isUnsettled(operation({ state })), false, state);
});

test("two different calls for one action wait until a person picks one", () => {
  const second = call({ arguments_sha256: digest("f") });
  const conflict = operation({
    state: "payload_conflict",
    conflicting: { call: second, arguments: { title: "Paper 3" } },
  });
  assert.equal(decisionOf(conflict), "pick");
  assert.deepEqual(proposedCalls(conflict), [conflict.call, second]);
  assert.deepEqual(
    operationResponse(conflict, { resolution: "pick_call", call: second }),
    {
      kind: "operation",
      operation_id: conflict.operation_id,
      resolution: "pick_call",
      call: second,
    },
  );
  const moved = operation({
    state: "payload_conflict",
    conflicting: { call: call({ target: "example/x" }), arguments: {} },
  });
  assert.deepEqual(changesSince(conflict, moved), [
    "target",
    "arguments_sha256",
  ]);
});

test("what waits longest comes first; what is settled, newest first", () => {
  const older = consent({ created_at: minutes(-9) });
  const newer = operation({ created_at: minutes(-3) });
  const done = consent({ status: "approved", created_at: minutes(-8) });
  const last = operation({ state: "succeeded", created_at: minutes(-2) });
  const all = [done, newer, last, older];
  assert.deepEqual(openApprovals(all), [older, newer]);
  assert.deepEqual(closedApprovals(all), [last, done]);
  const elsewhere = consent({ task_id: uuid(21) });
  assert.deepEqual(
    [...decisionsByTask([...all, elsewhere])],
    [
      [older.task_id, 2],
      [uuid(21), 1],
    ],
  );
});
