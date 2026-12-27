import { test } from "node:test";
import assert from "node:assert/strict";
import {
  approvalRequest,
  approvalState,
  earlierAgentGroups,
  requestedGroups,
  restrictionLabel,
  restrictionRequest,
  withdrawalAgentLabels,
  withdrawalHasNoImpact,
} from "../src/catalog-approval-model.ts";

const version = (id, kind, config = {}, state = {}) => ({
  entry: { id, version: state.version ?? "1.0.0", kind, config },
  needs_approval: state.needs_approval ?? true,
  approval: state.approval ?? null,
  history: [],
  subject: state.subject ?? null,
});
const ref = (id, version = "1.0.0") => ({ id, version });

test("each version shows whether its Tenant approved it", () => {
  assert.equal(
    approvalState(version("tool", "tool", {}, { needs_approval: false })),
    "builtin",
  );
  assert.equal(approvalState(version("tool", "tool")), "unapproved");
  assert.equal(
    approvalState(
      version("tool", "tool", {}, { approval: { enabled: true, revision: 1 } }),
    ),
    "approved",
  );
  assert.equal(
    approvalState(
      version(
        "tool",
        "tool",
        {},
        { approval: { enabled: false, revision: 2 } },
      ),
    ),
    "withdrawn",
  );
});

test("a new agent version starts from the latest approved earlier version's groups", () => {
  const agent = (number, groups, enabled = true) =>
    version(
      "writer",
      "agent",
      {},
      {
        version: number,
        approval: { enabled, revision: 1 },
        subject: groups && { id: `writer@${number}`, groups, enabled: true },
      },
    );
  const versions = [
    agent("1.2.0", ["members"]),
    agent("1.10.0", ["reviewers"]),
    agent("1.11.0", ["withdrawn"], false),
    agent("2.0.0", ["later"]),
    version(
      "other",
      "agent",
      {},
      {
        version: "1.0.0",
        approval: { enabled: true, revision: 1 },
        subject: { id: "other", groups: ["other"], enabled: true },
      },
    ),
  ];
  const target = version("writer", "agent", {}, { version: "1.12.0" });
  assert.deepEqual(earlierAgentGroups(target, versions), ["reviewers"]);
  assert.equal(
    earlierAgentGroups(
      version("writer", "agent", {}, { version: "1.0.0" }),
      versions,
    ),
    undefined,
  );
});

test("an approval names groups only when they differ from the default", () => {
  const assignable = ["members", "reviewers"];
  assert.equal(requestedGroups(["members"], assignable), undefined);
  assert.deepEqual(requestedGroups(["reviewers", "members"], assignable), [
    "members",
    "reviewers",
  ]);
  assert.deepEqual(requestedGroups([], assignable), []);
  assert.equal(requestedGroups([], ["reviewers"]), undefined);
});

test("an approval fences on the version's current approval revision", () => {
  assert.deepEqual(approvalRequest(version("tool", "tool"), true), {
    entry: ref("tool"),
    enabled: true,
    expected_revision: 0,
  });
  assert.deepEqual(
    approvalRequest(
      version(
        "agent",
        "agent",
        {},
        { approval: { enabled: true, revision: 4 } },
      ),
      false,
      ["members"],
    ),
    {
      entry: ref("agent"),
      enabled: false,
      expected_revision: 4,
      groups: ["members"],
    },
  );
});

test("warning acknowledgment belongs to the enabled exact version only", () => {
  const shell = {
    ...version("provider.openrouter.shell", "tool"),
    provider_warning: "Containers are not deleted by Aidash",
  };
  assert.equal(
    approvalRequest(shell, true).provider_warning_acknowledged,
    undefined,
  );
  assert.equal(
    approvalRequest(shell, true, undefined, undefined, true)
      .provider_warning_acknowledged,
    true,
  );
  assert.equal(
    approvalRequest(shell, false, undefined, undefined, true)
      .provider_warning_acknowledged,
    undefined,
  );
  assert.equal(
    approvalRequest(
      version("ordinary", "tool"),
      true,
      undefined,
      undefined,
      true,
    ).provider_warning_acknowledged,
    undefined,
  );
});

test("a restriction names subjects and groups, or clears them", () => {
  assert.equal(restrictionRequest(undefined), undefined);
  assert.deepEqual(restrictionRequest(null), { subjects: [], groups: [] });
  assert.deepEqual(
    restrictionRequest({
      subjects: ["writer@1", "alice"],
      groups: ["members"],
    }),
    { subjects: ["alice", "writer@1"], groups: ["members"] },
  );
  assert.equal(restrictionLabel(null), "");
  assert.equal(
    restrictionLabel({ subjects: ["alice"], groups: ["members"] }),
    "alice, members",
  );
});

test("an approval carries a named restriction and omits an absent one", () => {
  const target = version(
    "tool",
    "tool",
    {},
    { approval: { enabled: true, revision: 2 } },
  );
  assert.deepEqual(
    approvalRequest(target, true, undefined, {
      subjects: ["alice"],
      groups: [],
    }),
    {
      entry: ref("tool"),
      enabled: true,
      expected_revision: 2,
      restriction: { subjects: ["alice"], groups: [] },
    },
  );
  assert.equal(
    approvalRequest(target, true, undefined, undefined).restriction,
    undefined,
  );
  assert.deepEqual(approvalRequest(target, true, undefined, null).restriction, {
    subjects: [],
    groups: [],
  });
});

test("a withdrawal with no dependent Agent and no Run stops nothing", () => {
  const nothing = { agents: [], running_runs: 0 };
  assert.equal(withdrawalHasNoImpact(nothing), true);
  assert.equal(
    withdrawalHasNoImpact({ ...nothing, agents: [ref("a")] }),
    false,
  );
  assert.equal(withdrawalHasNoImpact({ ...nothing, running_runs: 2 }), false);
});

test("a withdrawal lists the Agents it stops in a stable order", () => {
  assert.deepEqual(
    withdrawalAgentLabels({
      agents: [ref("b", "2.0.0"), ref("a")],
      running_runs: 1,
    }),
    ["a@1.0.0", "b@2.0.0"],
  );
});
