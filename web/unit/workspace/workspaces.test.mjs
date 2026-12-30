import assert from "node:assert/strict";
import { test } from "node:test";
import {
  answersFor,
  awaitsJoin,
  historyDisclosure,
  mayDelete,
  orderWorkspaces,
  picksPeople,
  placeOf,
  startingWorkspace,
} from "../../src/workspaces/model.ts";
import {
  member,
  owner,
  personalId,
  personalTenant,
  sharedTenant,
  tenantAs,
  uuid,
  workspaceAs,
} from "../../tests/workspace-data.ts";

const mine = workspaceAs("owner", {
  id: personalId,
  tenant_id: personalTenant,
  tenant_kind: "personal",
  label: "Me",
});
const research = workspaceAs("owner");
const closed = workspaceAs("owner", {
  id: uuid(14),
  label: "Atlas",
  access_mode: "restricted",
  is_member: false,
});

test("a visit starts where the last one ended, while that is still open", () => {
  const other = workspaceAs("owner", { id: uuid(12), label: "Alpha" });
  const open = [research, other];
  assert.equal(startingWorkspace(open, research.id), research);
  assert.equal(startingWorkspace(open, uuid(99), research.id), research);
  assert.equal(startingWorkspace(open, null), other);
  // Work never starts in a Workspace that this person has not joined.
  assert.equal(startingWorkspace([closed, research], closed.id), research);
  assert.equal(startingWorkspace([closed], closed.id), null);
  assert.deepEqual(orderWorkspaces([closed, research, other]), [
    other,
    research,
    closed,
  ]);
});

test("a Restricted Workspace waits for an administrator to join it", () => {
  assert.equal(awaitsJoin(closed), true);
  assert.equal(awaitsJoin(research), false);
  assert.equal(picksPeople(closed), true);
  assert.equal(picksPeople(research), false);
  // Nobody else can ever be in a Personal Tenant, whatever its mode says.
  assert.equal(picksPeople({ ...mine, access_mode: "restricted" }), false);
});

test("the Requester or an administrator decides, once they are inside", () => {
  assert.equal(answersFor(member, workspaceAs("member"), member), true);
  assert.equal(answersFor(owner, workspaceAs("member"), member), false);
  assert.equal(answersFor(null, workspaceAs("member"), member), false);
  assert.equal(answersFor(member, workspaceAs("admin"), owner), true);
  assert.equal(answersFor(owner, closed, owner), false);
});

test("the last Workspace of a Tenant cannot be deleted", () => {
  assert.equal(mayDelete(research, [research, mine]), false);
  assert.equal(mayDelete(research, [research, closed]), true);
  const theirs = workspaceAs("member");
  assert.equal(mayDelete(theirs, [theirs, closed]), false);
});

test("an address opens its place, and never another in its stead", () => {
  const personal = tenantAs("owner", { id: personalTenant, kind: "personal" });
  const lab = tenantAs("owner");
  const places = { tenants: [lab, personal], workspaces: [research, mine] };
  const nothing = { tenant: null, workspace: () => null };
  assert.deepEqual(placeOf(places, { ws: research.id }, nothing), {
    tenant: lab,
    workspace: research,
  });
  assert.equal(placeOf(places, { ws: uuid(99) }, nothing), null);
  assert.equal(placeOf(places, { tenant: uuid(99) }, nothing), null);
  // The screens of a Tenant keep the Workspace that was open in it.
  const second = workspaceAs("owner", { id: uuid(12), label: "Zeta" });
  const more = { ...places, workspaces: [second, research, mine] };
  const last = {
    tenant: sharedTenant,
    workspace: (tenant) => (tenant === sharedTenant ? second.id : null),
  };
  assert.equal(placeOf(more, { tenant: sharedTenant }, last).workspace, second);
  // The Inbox belongs to no place: the last one stays, or else one's own.
  assert.equal(placeOf(more, {}, last).tenant, lab);
  assert.equal(placeOf(more, {}, nothing).tenant, personal);
  assert.equal(placeOf({ tenants: [], workspaces: [] }, {}, last), null);
  // A Tenant without a joined Workspace still has its own screens.
  assert.deepEqual(
    placeOf({ tenants: [lab], workspaces: [closed] }, {}, nothing),
    { tenant: lab, workspace: null },
  );
});

test("an invitation has nothing to send until the disclosure is confirmed", () => {
  assert.equal(historyDisclosure(false), null);
  assert.deepEqual(historyDisclosure(true), {
    history_disclosure_accepted: true,
  });
});
