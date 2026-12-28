import { test } from "node:test";
import assert from "node:assert/strict";
import {
  approvalRequest,
  earlierAgentGroups,
} from "../src/catalog-approval-model.ts";

const version = (id, kind, config = {}, state = {}) => ({
  entry: { id, version: state.version ?? "1.0.0", kind, config },
  needs_approval: state.needs_approval ?? true,
  approval: state.approval ?? null,
  history: [],
  subject: state.subject ?? null,
});
const ref = (id, version = "1.0.0") => ({ id, version });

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
