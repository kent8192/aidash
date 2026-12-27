import { test } from "node:test";
import assert from "node:assert/strict";
import {
  resolveLocation,
  parseQuery,
  stringifyQuery,
  chooseChannel,
  taskProgress,
  senderLabel,
  visibleSettingsSections,
} from "../src/collaboration/model.ts";
const threads = [
  { id: "one", title: "First" },
  { id: "two", title: "Second" },
];
const tasks = [
  { id: "t1", thread_id: "one", status: "RUNNING" },
  { id: "t2", thread_id: "two", status: "COMPLETED" },
];
test("the root route opens collaboration", () => {
  assert.equal(resolveLocation("/").section, "collaboration");
});
test("management deep links resolve under settings", () => {
  const r = resolveLocation("/agents");
  assert.equal(r.section, "settings");
  assert.equal(r.settings, "agents");
  assert.equal(r.legacy, true);
});
test("undocumented views open their existing contextual owner", () => {
  const migrations = [
    ["workingFiles", "files", "node", "/collaboration?view=files"],
    ["generation", "generation", "node", "/creator?view=generation"],
    ["authorization", "authorization", "node", "/trust?view=authorization"],
    [
      "semantic",
      "semantic",
      "registry",
      "/settings?view=registry&focus=semantic",
    ],
    ["transactions", "progress", "node", "/collaboration?view=progress"],
  ];
  for (const [view, integration, settings, canonical] of migrations) {
    const [owner, query] = canonical.split("?");
    const next = resolveLocation(owner, `?${query}&channel=one`);
    assert.equal(next.legacy, false);
    assert.equal(next.integration, integration);
    assert.equal(next.channel, "one");
    for (const path of [
      `/${view}?channel=one`,
      `/settings?view=${view}&channel=one`,
    ]) {
      const [pathname, search] = path.split("?");
      const resolved = resolveLocation(pathname, `?${search}`);
      assert.equal(resolved.section, owner.slice(1));
      assert.equal(resolved.integration, integration);
      assert.equal(resolved.settings, settings);
      assert.equal(resolved.channel, "one");
      assert.equal(resolved.legacy, true);
    }
  }
  assert.deepEqual(visibleSettingsSections, [
    "node",
    "nodes",
    "agents",
    "registry",
    "deployment",
    "providerCredentials",
    "planConnections",
    "marketplace",
    "approvals",
    "schedules",
    "siteSignins",
    "apps",
  ]);
});
test("legacy conversation and threads routes lead to collaboration", () => {
  for (const route of [
    "/overview",
    "/tasks",
    "/threads",
    "/conversations",
    "/events",
  ]) {
    assert.equal(resolveLocation(route).section, "collaboration");
  }
});
test("legacy mesh opens the Kanban", () =>
  assert.equal(resolveLocation("/mesh").section, "kanban"));
test("router query round trip keeps JSON shaped agent keys as plain strings", () => {
  const focus = JSON.stringify([
    "entity",
    "aidash://home",
    "agent",
    'review/"[special]:/agent',
    "1.0.0",
  ]);
  const search = stringifyQuery({ channel: "one", focus });
  assert.equal(new URLSearchParams(search).get("focus"), focus);
  assert.deepEqual(parseQuery(search), { channel: "one", focus });
  const resolved = resolveLocation("/creator", search);
  assert.equal(resolved.focus, focus);
  assert.equal(resolved.channel, "one");
});
test("unrecognized settings section cannot become an arbitrary route", () =>
  assert.equal(
    resolveLocation("/settings", "?view=not-real").settings,
    "node",
  ));
test("explicit inaccessible channel does not silently fall back", () =>
  assert.equal(chooseChannel(threads, "private"), undefined));
test("empty channel selection can choose first available channel", () =>
  assert.equal(chooseChannel(threads, "")?.id, "one"));
test("task progress counts work but does not declare goal completion", () =>
  assert.deepEqual(taskProgress(tasks, "one"), {
    total: 1,
    completed: 0,
    active: 1,
    attention: 0,
  }));
test("versioned agent IDs and scoped humans get distinct sender labels", () => {
  assert.deepEqual(senderLabel("aidash://home/agents/a@1"), {
    kind: "agent",
    name: "a@1",
  });
  assert.deepEqual(senderLabel("alice"), { kind: "human", name: "alice" });
});
test("a human display identifier containing an agents path is not an agent identity", () => {
  assert.deepEqual(senderLabel("alice/agents/not-an-agent"), {
    kind: "human",
    name: "alice/agents/not-an-agent",
  });
});

test("Card badges omit sensitive details while opened outcomes show host evidence and only authorized spend", async () => {
  const { bundleForTest } = await import("./bundle-for-test.mjs");
  const { fileURLToPath } = await import("node:url");
  const { render } = await bundleForTest(import.meta.url, {
    jsx: "automatic",
    stdin: {
      loader: "tsx",
      resolveDir: fileURLToPath(new URL(".", import.meta.url)),
      contents: `
 import {renderToStaticMarkup} from "react-dom/server";
 import {LocaleContext} from "../src/ui";
 import {CardOutcome,OutcomeBadges} from "../src/collaboration/card-outcome";
 export function render(item,tile){
  return renderToStaticMarkup(<LocaleContext.Provider value="en-US">{tile?<OutcomeBadges card={item}/>:<CardOutcome outcome={item}/>}</LocaleContext.Provider>);
 }`,
    },
  });
  const outcome = {
    card_number: 42,
    root_task_revision: 7,
    root_task_id: "root",
    goal: "Balance receipts",
    changed_file_count: 1,
    fold_status: "pending_review",
    your_turn_reason: "completion_review",
    file_deltas: {
      added: 1,
      modified: 0,
      deleted: 0,
      top_paths: [{ drive: "Reports", kind: "added", path: "private.csv" }],
    },
    evidence: { passed: 1, failed: 0, pending: 0, details: ["Totals match"] },
    goal_verdict: {
      verdict: "met",
      judge_model: "private-model",
      distinct_judge_family: true,
    },
    prior_space_base_version_id: "prior-version",
    completion_review_enabled: true,
  };
  const tile = render(outcome, true);
  for (const label of [
    "Changed files 1",
    "Fold awaiting review",
    "Completion Review",
    "Different model family",
  ])
    assert.ok(tile.includes(label), label);
  assert.doesNotMatch(
    tile,
    /private|Balance receipts|Totals match|credits|prior-version/,
  );
  assert.doesNotMatch(render(outcome, false), /Flow spend|credits/);
  const authorized = {
    ...outcome,
    flow_spend_nanocredits: 0,
    budget_limit_nanocredits: 2500000000,
  };
  assert.match(render(authorized, true), /0\.00 \/ 2\.50 credits/);
  const detail = render(authorized, false);
  for (const label of [
    "T-42",
    "Root Task revision 7",
    "Balance receipts",
    "private.csv",
    "Totals match",
    "private-model",
    "0.00 / 2.50 credits",
    "prior-version",
  ])
    assert.ok(detail.includes(label), label);
});
