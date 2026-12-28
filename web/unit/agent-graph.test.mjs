import { test } from "node:test";
import assert from "node:assert/strict";
import { buildAgentGraph, entityKey } from "../src/agent-graph/model.ts";

const ref = (id, version = "1.0.0") => ({ id, version });
const entry = (kind, id, config = {}, version = "1.0.0") => ({
  kind,
  id,
  version,
  name: { en: id },
  config,
});
const model = entry("model", "model");
const tool = entry("tool", "search");
const skill = entry("skill", "research");
const cluster = entry("cluster", "team", { coordinator: ref("other") });
const other = entry("agent", "other", { model: ref("model") });
const agent = entry("agent", "agent", {
  model: ref("model"),
  tools: [ref("search")],
  skills: [ref("research")],
  instructions: "Mentioning other does not create an edge",
  knowledge_digest: "PRIVATE_DIGEST",
  documents: [{ name: "PRIVATE_FILE.pdf", text: "PRIVATE_TEXT" }],
});
const root = { id: agent.id, version: agent.version };
const base = {
  nodeId: "aidash://local",
  root,
  entries: [agent, model, tool, skill, cluster, other],
  runs: [],
  tasks: [],
};
const key = (e) => entityKey(base.nodeId, e.kind, e);
const graph = (patch = {}, options = {}) =>
  buildAgentGraph({ ...base, ...patch }, options);
const byId = (g, id) => g.nodes.find((n) => n.entity?.id === id);
const run = (id = "run-1", patch = {}) => ({
  id,
  agent_id: "agent",
  agent_version: "1.0.0",
  task_id: "task-1",
  phase: "RUNNING",
  control: "ACTIVE",
  ...patch,
});

test("uses exact versioned references and typed configuration links", () => {
  const g = graph({
    entries: [...base.entries, entry("model", "model", {}, "2.0.0")],
  });
  assert.equal(g.rootId, key(agent));
  assert.equal(g.nodes.length, 4);
  assert.deepEqual(g.edges.map((e) => e.relation).sort(), [
    "model",
    "skill",
    "tool",
  ]);
  assert.ok(g.edges.every((e) => e.layer === "configuration"));
  assert.equal(byId(g, "model").entity.version, "1.0.0");
  assert.equal(byId(g, "other"), undefined);
});

test("returns no stale graph when the root is outside the authorized snapshot", () => {
  assert.equal(graph({ entries: [model, tool] }), null);
  assert.equal(
    graph({ entries: [entry("agent", "agent", {}, "2.0.0")] }),
    null,
  );
});

test("does not copy documents, instructions, credentials or arbitrary metadata", () => {
  const serialized = JSON.stringify(graph());
  for (const word of [
    "PRIVATE_DIGEST",
    "PRIVATE_FILE",
    "PRIVATE_TEXT",
    "Mentioning",
    "instructions",
    "knowledge_digest",
  ]) {
    assert.ok(!serialized.includes(word), word);
  }
});

test("ignores expansions that are not reachable from the root", () => {
  const isolated = entry("agent", "isolated", { tools: [ref("secret")] });
  const g = graph(
    { entries: [...base.entries, isolated, entry("tool", "secret")] },
    { expandedIds: [key(isolated)] },
  );
  assert.equal(byId(g, "isolated"), undefined);
  assert.equal(byId(g, "secret"), undefined);
});

test("joins activity through exact-version runs and their explicit task IDs", () => {
  const g = graph({
    runs: [
      run(),
      run("wrong-version", { agent_version: "2.0.0" }),
      run("unrelated", { agent_id: "other" }),
    ],
    tasks: [{ id: "task-1", title: "Investigation", status: "RUNNING" }],
  });
  assert.equal(g.nodes.filter((n) => n.kind === "run").length, 1);
  assert.equal(g.nodes.filter((n) => n.kind === "task").length, 1);
  assert.deepEqual(
    g.edges
      .filter((e) => e.layer === "runtime")
      .map((e) => e.relation)
      .sort(),
    ["executes", "run"],
  );
  assert.ok(!JSON.stringify(g).includes("wrong-version"));
});

test("filters are applied before the graph budget and truncation is explicit", () => {
  const tools = Array.from({ length: 200 }, (_, i) =>
    entry("tool", `tool-${i}`),
  );
  const many = entry("agent", "agent", {
    model: ref("model"),
    tools: tools.map((e) => ref(e.id)),
  });
  const input = { entries: [many, model, ...tools] };
  const g = graph(input, { maxNodes: 10 });
  assert.equal(g.nodes.length, 10);
  assert.equal(g.omitted, 192);
  const filtered = graph(input, { maxNodes: 10, kinds: ["model"] });
  assert.equal(filtered.nodes.length, 2);
  assert.equal(filtered.omitted, 0);
});

test("caps dense edges while retaining a connected spanning path for every displayed node", () => {
  const tools = Array.from({ length: 30 }, (_, i) =>
    entry("tool", `dense-${i}`),
  );
  const agents = Array.from({ length: 30 }, (_, i) =>
    entry("agent", i === 0 ? "agent" : `peer-${i}`, {
      tools: tools.map((t) => ref(t.id)),
    }),
  );
  const g = graph(
    { entries: [...tools, ...agents] },
    { expandedIds: tools.map(key) },
  );
  assert.equal(g.nodes.length, 60);
  assert.ok(g.edges.length <= 360);
  assert.equal(g.omittedEdges, 900 - g.edges.length);
  const seen = new Set([g.rootId]);
  for (let i = 0; i < g.nodes.length; i++) {
    for (const e of g.edges) {
      if (seen.has(e.source)) seen.add(e.target);
      if (seen.has(e.target)) seen.add(e.source);
    }
  }
  assert.equal(seen.size, g.nodes.length);
});
