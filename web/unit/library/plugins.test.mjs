import assert from "node:assert/strict";
import { test } from "node:test";
import {
  declaredComponents,
  isPinnedGithubUrl,
  mayEnable,
  pluginSearch,
  trialOf,
  verdictOf,
} from "../../src/plugins/model.ts";
import { digest, minutes, plugin, uuid } from "../../tests/workspace-data.ts";

const check = (given = {}) => ({
  digest: digest("e"),
  findings: [],
  problems: [],
  checked_at: minutes(-1),
  ...given,
});
const skipped = {
  component: { skill: "cite" },
  outcome: "skipped",
  reason: "invalid_skill",
  detail: "SKILL.md has no description.",
};

test("a skipped part the workflow needs fails the test", () => {
  assert.equal(verdictOf(plugin()), "untested");
  assert.equal(verdictOf(plugin({ last_check: check() })), "passed");
  const problems = [
    { problem: "skipped", ...skipped, outcome: undefined },
    { problem: "missing", component: { server: "search" } },
    { problem: "untried", server: "search" },
    { problem: "no_tool", server: "search", tool: "find" },
    { problem: "call_failed", server: "search", tool: "find", cause: "500" },
  ];
  for (const problem of problems)
    assert.equal(
      verdictOf(plugin({ last_check: check({ problems: [problem] }) })),
      "failed",
      problem.problem,
    );
  // A part that nothing here needs may be skipped without failing it.
  assert.equal(
    verdictOf(plugin({ last_check: check({ findings: [skipped] }) })),
    "passed",
  );
});

test("a test of another copy says nothing about this one", () => {
  const other = check({ digest: digest("f") });
  assert.equal(verdictOf(plugin({ last_check: other })), "untested");
});

test("without a passing test, a person confirms that they know", () => {
  const failed = check({
    problems: [{ problem: "untried", server: "search" }],
  });
  for (const last_check of [null, failed]) {
    assert.equal(mayEnable(plugin({ last_check }), false), false);
    assert.equal(mayEnable(plugin({ last_check }), true), true);
  }
  assert.equal(mayEnable(plugin({ last_check: check() }), false), true);
});

test("the test offers every declared part, the skipped ones included", () => {
  const ignored = {
    component: "manifest",
    outcome: "ignored",
    reason: "unknown_field",
    detail: "hooks",
  };
  assert.deepEqual(
    declaredComponents(plugin({ package: { findings: [skipped, ignored] } })),
    [{ skill: "read-a-book" }, { server: "search" }, { skill: "cite" }],
  );
});

test("a trial calls only tools of servers the workflow needs", () => {
  const drafts = [
    { server: "search", tool: " find ", arguments: '{"query":"cats"}' },
    { server: "search", tool: " ", arguments: "{}" },
    { server: "other", tool: "write", arguments: "{}" },
  ];
  const needed = [{ skill: "read-a-book" }, { server: "search" }];
  assert.deepEqual(trialOf(needed, drafts), {
    components: needed,
    calls: [{ server: "search", tool: "find", arguments: { query: "cats" } }],
  });
  assert.deepEqual(trialOf([{ skill: "read-a-book" }], drafts).calls, []);
  // Arguments that are no JSON hold the test back, if the call is part of it.
  const typing = [...drafts, { ...drafts[0], arguments: '{"query":' }];
  assert.equal(trialOf(needed, typing), undefined);
  assert.deepEqual(trialOf([{ skill: "read-a-book" }], typing).calls, []);
});

test("an address names an Artifact by its exact version, or not at all", () => {
  const search = {
    workspace: uuid(11),
    task: uuid(20),
    artifact: uuid(500),
    version: 2,
  };
  assert.deepEqual(pluginSearch({ ...search, other: "x" }), search);
  assert.deepEqual(pluginSearch({ ...search, version: "2" }), {});
  assert.deepEqual(pluginSearch({ ...search, version: 1.5 }), {});
  // The Registry belongs to the Tenant, so the Workspace has to be named.
  for (const part of ["workspace", "task", "artifact"])
    assert.deepEqual(pluginSearch({ ...search, [part]: undefined }), {}, part);
});

test("a GitHub source names a commit and stays inside its directory", () => {
  const base = `https://github.com/owner/repo/tree/${"a1".repeat(20)}`;
  for (const url of [base, `${base}/plugins/book-skills`])
    assert.equal(isPinnedGithubUrl(url), true, url);
  for (const url of [
    "https://github.com/owner/repo/tree/main",
    "https://github.com/owner/repo",
    `${base.replace("https", "http")}`,
    `${base}/../other`,
    `${base}/`,
    `${base}?raw=1`,
    base.toUpperCase(),
    base.replace("github.com", "github.com.example.test"),
  ])
    assert.equal(isPinnedGithubUrl(url), false, url);
});
