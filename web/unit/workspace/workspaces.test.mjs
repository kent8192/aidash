import assert from "node:assert/strict";
import { test } from "node:test";
import {
  historyDisclosure,
  isOwner,
  managesPeople,
  offersPlanConnection,
  orderWorkspaces,
  startingWorkspace,
  usableModels,
} from "../../src/workspaces/model.ts";
import {
  member,
  model,
  owner,
  personalId,
  uuid,
  workspace,
} from "../../tests/workspace-data.ts";

const personal = workspace({ id: personalId, kind: "personal", label: "Me" });
const shared = workspace();

test("a visit starts where the last one ended, while that is still open", () => {
  const other = workspace({ id: uuid(12), label: "Alpha" });
  const open = [shared, other, personal];
  assert.equal(startingWorkspace(open, shared.id), shared);
  assert.equal(startingWorkspace(open, null), personal);
  // Someone who was removed from it starts in their own Workspace instead.
  assert.equal(startingWorkspace([other, personal], shared.id), personal);
  assert.equal(startingWorkspace([], shared.id), null);
  assert.deepEqual(orderWorkspaces(open), [personal, other, shared]);
});

test("an invitation has nothing to send until the disclosure is confirmed", () => {
  assert.equal(historyDisclosure(false), null);
  assert.deepEqual(historyDisclosure(true), {
    history_disclosure_accepted: true,
  });
});

test("only the Owner manages people, and only where others can join", () => {
  assert.equal(managesPeople(shared, owner), true);
  assert.equal(managesPeople(shared, member), false);
  assert.equal(managesPeople(personal, owner), false);
  assert.equal(isOwner(personal, owner), true);
});

test("a Shared Workspace never falls back to a person's ChatGPT Plan", () => {
  const plan = model({ id: uuid(46), source: { kind: "chatgpt_plan" } });
  const paid = model();
  assert.deepEqual(usableModels(shared, [plan, paid]), [paid]);
  assert.deepEqual(usableModels(shared, [plan]), []);
  assert.deepEqual(usableModels(personal, [plan, paid]), [plan, paid]);
  assert.equal(offersPlanConnection(personal, owner), true);
  assert.equal(offersPlanConnection(shared, owner), false);
  assert.equal(offersPlanConnection(personal, member), false);
});
