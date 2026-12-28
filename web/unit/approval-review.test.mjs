import { test } from "node:test";
import assert from "node:assert/strict";
import {
  defaultSelection,
  itemKey,
  needsAction,
  needsAgents,
  requestChanged,
  readApprovalRequests,
  requestForRoot,
  reviewSubmission,
} from "../src/approval-review-model.ts";

const item = (id, status, can_approve = true, extra = {}) => ({
  reference: { id, version: "1.0.0" },
  consumers: [],
  kind: "model",
  name: { en: id },
  description: { en: `${id} description` },
  digest: `sha256:${id}`,
  status,
  approved: status === "approved",
  can_approve,
  expected_revision: 2,
  restriction: null,
  proposed_restriction: { subjects: [`agent@1`], groups: [] },
  widen: false,
  installation: null,
  ...extra,
});
const review = (items, overrides = {}) => ({
  node: "default-node",
  root: { id: "agent", version: "1.0.0" },
  items,
  hidden: 0,
  closure_digest: "sha256:closure",
  ready: false,
  ...overrides,
});

test("only actionable items are selected by default", () => {
  const value = review([
    item("root", "approved"),
    item("model", "approvable"),
    item("tool", "needs_other_approver", false),
    item("copy", "needs_marketplace_activation", true, {
      installation: {
        installation: "pkg",
        revision: 1,
        digest: "digest",
        expected_activation_revision: 0,
        active_revision: null,
      },
    }),
    item("widen", "approved", true, { widen: true }),
    item("missing", "missing", false, { digest: null }),
  ]);
  assert.deepEqual(defaultSelection(value), [
    "model@1.0.0",
    "copy@1.0.0",
    "widen@1.0.0",
  ]);
  assert.equal(needsAction(value.items[4]), true);
  assert.equal(needsAction(value.items[2]), false);
});

test("a submission carries local approvals and activations in one body", () => {
  const copy = item("copy", "needs_marketplace_activation", true, {
    installation: {
      installation: "pkg",
      revision: 3,
      digest: "revision-digest",
      expected_activation_revision: 7,
      active_revision: null,
    },
  });
  const value = review([item("model", "approvable"), copy]);
  const body = reviewSubmission(
    value,
    ["model@1.0.0", "copy@1.0.0"],
    {},
    "request-id",
  );
  assert.equal(body.request, "request-id");
  assert.deepEqual(body.items, [
    {
      reference: { id: "model", version: "1.0.0" },
      digest: "sha256:model",
      expected_revision: 2,
      restriction: { subjects: ["agent@1"], groups: [] },
    },
  ]);
  assert.deepEqual(body.installations, [
    {
      installation: "pkg",
      revision: 3,
      digest: "revision-digest",
      expected_activation_revision: 7,
      restriction: { subjects: ["agent@1"], groups: [] },
    },
  ]);
});

test("the request for a root prefers the open one and detects a changed closure", () => {
  const requests = [
    {
      id: "old",
      state: "withdrawn",
      root: { id: "agent", version: "1.0.0" },
      closure_digest: "old",
    },
    {
      id: "open",
      state: "open",
      root: { id: "agent", version: "1.0.0" },
      closure_digest: "sha256:closure",
    },
  ];
  const open = requestForRoot(requests, { id: "agent", version: "1.0.0" });
  assert.equal(open.id, "open");
  assert.equal(requestChanged(open, review([])), false);
  assert.equal(
    requestChanged(open, review([], { closure_digest: "sha256:changed" })),
    true,
  );
});

test("an explicit Unrestricted edit clears the restriction", () => {
  const approved = item("model", "approved", true, {
    restriction: { subjects: ["alice"], groups: [] },
  });
  const body = reviewSubmission(review([approved]), [itemKey(approved)], {
    [itemKey(approved)]: null,
  });
  assert.deepEqual(body.items[0].restriction, { subjects: [], groups: [] });
  const untouched = reviewSubmission(
    review([item("other", "approvable")]),
    ["other@1.0.0"],
    {},
  );
  assert.deepEqual(untouched.items[0].restriction, {
    subjects: ["agent@1"],
    groups: [],
  });
});

test("approval review reads past a full page and an empty continuation", async () => {
  const target = { id: "target" };
  const first = Array.from({ length: 100 }, (_, id) => ({ id }));
  const pages = new Map([
    [0, { requests: first, next_offset: 100 }],
    [100, { requests: [], next_offset: 200 }],
    [200, { requests: [target], next_offset: null }],
  ]);
  const result = await readApprovalRequests(async (offset) =>
    pages.get(offset),
  );
  assert.deepEqual(result.requests, [...first, target]);
});

test("approval review refuses a repeated offset without rereading its page", async () => {
  const offsets = [];
  await assert.rejects(
    readApprovalRequests(async (offset) => {
      offsets.push(offset);
      if (offsets.length > 2) throw new Error("repeated page was fetched");
      return { requests: [], next_offset: 100 };
    }),
    /Approval request pagination did not advance/,
  );
  assert.deepEqual(offsets, [0, 100]);
});

test("an app is submitted with the Agents its approver chose", () => {
  const app = {
    effects: ["records:read"],
    tools: [],
    agents: [
      { id: "pay", purpose: "Pays", agent: "payer" },
      { id: "sum", purpose: "Sums up", kept: "writer" },
      { id: "check", purpose: "Checks" },
    ],
  };
  const value = review([item("invoices", "approvable", true, { app })]);
  const [reviewed] = value.items;
  assert.equal(needsAgents(reviewed, {}), true);
  assert.equal(
    needsAgents(reviewed, { "invoices@1.0.0": { check: "" } }),
    true,
  );
  const chosen = { "invoices@1.0.0": { check: "checker" } };
  assert.equal(needsAgents(reviewed, chosen), false);
  const body = reviewSubmission(
    value,
    ["invoices@1.0.0"],
    {},
    undefined,
    {},
    chosen,
  );
  assert.deepEqual(body.items[0].agents, { check: "checker" });
  assert.equal(needsAgents(item("model", "approvable"), {}), false);
});
