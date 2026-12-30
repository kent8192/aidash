import assert from "node:assert/strict";
import { test } from "node:test";
import { formatNames } from "../../src/format.ts";
import { readInvitation } from "../../src/tenants/invitation-link.ts";
import {
  administers,
  assignsRoles,
  hasOtherPlaces,
  isAboveParent,
  isLastOwner,
  isOnePlace,
  managesPeople,
  mayRemove,
  orderTenants,
  tenantAllowance,
  usableModels,
} from "../../src/tenants/model.ts";
import {
  administrator,
  member,
  model,
  owner,
  person,
  personalTenant,
  tenantAs,
  uuid,
  workspaceAs,
} from "../../tests/workspace-data.ts";

const personal = tenantAs("owner", {
  id: personalTenant,
  kind: "personal",
  label: "Aki",
});
const [aki, mio, ren] = [
  person(),
  person({ identity_id: administrator, role: "admin", display_name: "Mio" }),
  person({ identity_id: member, role: "member", display_name: "Ren" }),
];

test("Owners and Administrators keep a Shared Tenant; its Members use it", () => {
  assert.deepEqual(["owner", "admin", "member"].map(administers), [
    true,
    true,
    false,
  ]);
  assert.equal(managesPeople(tenantAs("admin")), true);
  assert.equal(managesPeople(tenantAs("member")), false);
  assert.equal(managesPeople(personal), false);
  // Who is an Administrator stays the Owners' decision.
  assert.equal(assignsRoles(tenantAs("owner")), true);
  assert.equal(assignsRoles(tenantAs("admin")), false);
  assert.equal(assignsRoles(personal), false);
});

test("who may end a membership, and that a Tenant keeps an Owner", () => {
  const all = [aki, mio, ren];
  const removable = (role, identity) =>
    all
      .filter((one) => mayRemove(tenantAs(role), one, all, identity))
      .map(({ display_name }) => display_name);
  assert.deepEqual(removable("owner", owner), ["Mio", "Ren"]);
  // An Administrator removes Members, and may leave like anyone else.
  assert.deepEqual(removable("admin", administrator), ["Mio", "Ren"]);
  assert.deepEqual(removable("admin", uuid(4)), ["Ren"]);
  assert.deepEqual(removable("member", member), ["Ren"]);

  assert.equal(isLastOwner(aki, all), true);
  const second = person({ identity_id: uuid(4), role: "owner" });
  assert.equal(isLastOwner(aki, [...all, second]), false);
  assert.equal(
    mayRemove(tenantAs("owner"), aki, [...all, second], owner),
    true,
  );
  assert.equal(mayRemove(personal, aki, [aki], owner), false);
});

test("someone alone in one Workspace is shown no other place", () => {
  const mine = workspaceAs("owner", { tenant_kind: "personal" });
  const more = workspaceAs("owner", { id: uuid(12), tenant_kind: "personal" });
  assert.equal(isOnePlace("personal", [mine]), true);
  assert.equal(isOnePlace("personal", [mine, more]), false);
  assert.equal(isOnePlace("shared", [workspaceAs("owner")]), false);
  assert.equal(hasOtherPlaces([personal], [mine]), false);
  assert.equal(hasOtherPlaces([personal], [mine, more]), true);
  assert.equal(hasOtherPlaces([tenantAs("member")], []), true);
  assert.equal(hasOtherPlaces([personal, tenantAs("owner")], [mine]), true);
});

test("a Shared Tenant never falls back to a person's ChatGPT Plan", () => {
  const plan = model({ id: uuid(46), source: { kind: "chatgpt_plan" } });
  const paid = model();
  assert.deepEqual(usableModels("shared", [plan, paid]), [paid]);
  assert.deepEqual(usableModels("shared", [plan]), []);
  assert.deepEqual(usableModels("personal", [plan, paid]), [plan, paid]);
});

test("one's own Tenant comes first, then the Shared ones by name", () => {
  const [beta, alpha] = ["Beta", "Alpha"].map((label, at) =>
    tenantAs("member", { id: uuid(70 + at), label }),
  );
  assert.deepEqual(orderTenants([beta, personal, alpha]), [
    personal,
    alpha,
    beta,
  ]);
});

test("a limit above the one around it can never be reached", () => {
  assert.equal(isAboveParent(6, 5), true);
  assert.equal(isAboveParent(5, 5), false);
  assert.equal(isAboveParent(6, null), false);
  assert.equal(isAboveParent(null, 5), false);
  assert.deepEqual(
    tenantAllowance({
      month: "2026-12",
      budget_nanocredits: 9,
      settled_nanocredits: 4,
      reserved_nanocredits: 1,
    }),
    {
      limit_nanocredits: 9,
      spent_nanocredits: 4,
      reserved_nanocredits: 1,
      judge_headroom_nanocredits: 0,
    },
  );
});

test("a pasted invitation is read, or says which server it is for", () => {
  const here = "https://aidash.example.test";
  const read = (text) => readInvitation(text, here);
  assert.deepEqual(read(` ${here}/invitations/a%2Fb \n`), {
    kind: "here",
    token: "a/b",
  });
  assert.deepEqual(read("https://other.example.test/invitations/abc/"), {
    kind: "elsewhere",
    origin: "https://other.example.test",
  });
  for (const text of [
    "",
    "abc",
    `${here}/invitations/`,
    `${here}/invitations/abc/accept`,
    `${here}/w/abc`,
    "javascript:alert(1)//invitations/abc",
    "aidash://aidash.example.test/invitations/abc",
  ])
    assert.deepEqual(read(text), { kind: "none" }, text);
});

test("a list of names stays short and reads like a sentence", () => {
  const list = (names, locale = "en-US") =>
    formatNames(names, locale, (count) =>
      locale === "ja-JP" ? `他 ${count} 名` : `${count} more`,
    );
  assert.equal(list(["Aki"]), "Aki");
  assert.equal(list(["Aki", "Mio", "Ren"]), "Aki, Mio, and Ren");
  assert.equal(list(["A", "B", "C", "D", "E"]), "A, B, C, and 2 more");
  assert.equal(list(["A", "B", "C", "D"], "ja-JP"), "A、B、C、他 1 名");
});
