import test from "node:test";
import assert from "node:assert/strict";
import { layout, roundLabels } from "../src/topology/layout.ts";
import {
  DEPENDENCY_LABEL_WIDTH,
  dependencyEdges,
  routeDependencies,
} from "../src/topology/task-plan-edges.ts";
test("nested regions contain each Participant once, including shared overlay members", () => {
  const ring = {
    ring: { order: ["a", "b", "c"], rounds: 3 },
    why: "iteration",
  };
  const shape = { overlay: [ring, { one: "b", why: "review" }], why: "both" };
  const drawn = layout({
    shape,
    participants: ["a", "b", "c"].map((id) => ({ id })),
  });
  assert.equal(drawn.positions.size, 3);
  assert.equal(drawn.regions[0].shape.name, "overlay");
  assert.equal(drawn.regions[1].y > drawn.regions[0].y, true);
  assert.equal(roundLabels({ shape })("c", "a"), 3);
  assert.equal(roundLabels({ shape })("a", "c"), undefined);
});
import { checkDocument, reapply } from "../src/topology/edit-model.ts";
const one = {
  participants: [
    { id: "a", agent: "worker@1", role: "Review", why: "standard" },
  ],
  threads: [],
  shape: { one: "a", why: "standard" },
  entry_points: ["a"],
  exit_points: ["a"],
  why_entry_exit: "standard",
};
test("cheap checks agree with one-agent shape and diagnose an unknown exit and empty reason", () => {
  assert.deepEqual(checkDocument(JSON.stringify(one)), []);
  assert.match(
    checkDocument(
      JSON.stringify({ ...one, why_entry_exit: " ", exit_points: ["b"] }),
    ).join(" "),
    /Invalid work Participant b/,
  );
  assert.match(
    checkDocument(JSON.stringify({ ...one, why_entry_exit: " " })).join(" "),
    /reason/,
  );
});
test("reapplying retains concurrent Participants and edits to untouched fields", () => {
  const edited = structuredClone(one);
  edited.participants[0].role = "Writer";
  const latest = structuredClone(one);
  latest.participants[0].why = "Peer edit";
  latest.participants.push({ id: "b" });
  const merged = reapply(one, edited, latest);
  assert.equal(merged.participants[0].role, "Writer");
  assert.equal(merged.participants[0].why, "Peer edit");
  assert.equal(merged.participants[1].id, "b");
});
test("only identical parallel components above eighty members collapse", () => {
  const members = Array.from({ length: 81 }, (_, i) => ({
    ...one.participants[0],
    id: "a" + i,
  }));
  const draw = (n) =>
    layout({
      ...one,
      participants: members.slice(0, n),
      shape: {
        parallel: members
          .slice(0, n)
          .map((m) => ({ one: m.id, why: "Independent scan" })),
        why: "Fan out",
      },
    });
  assert.equal(draw(80).positions.size, 80);
  const stacked = draw(81);
  assert.equal(stacked.positions.size, 1);
  assert.equal(stacked.regions[1].shape.copies, 81);
  members[80].role = "Writer";
  assert.equal(draw(81).positions.size, 2);
});
test("board notes make a non-carrier reachable from an entering writer", () => {
  const doc = {
    ...one,
    participants: ["a", "b", "c"].map((id) => ({ ...one.participants[0], id })),
    shape: {
      board: { members: ["a", "b", "c"], wake: "named" },
      why: "standard",
    },
    threads: [
      {
        id: "room",
        participants: ["a", "b", "c"],
        writers: ["a"],
        ask: [],
        pass: [],
        wake: "named",
        why: "standard",
      },
    ],
  };
  assert.deepEqual(checkDocument(JSON.stringify(doc)), []);
  assert.ok(
    checkDocument(
      JSON.stringify({ ...doc, threads: [{ ...doc.threads[0], writers: [] }] }),
    ).some((v) => v.includes("Unreachable")),
  );
});

test("a substituted ring returns at the replacement's local exit", () => {
  const shape = {
    substitute: {
      in: { ring: { order: ["a", "slot"], rounds: 3 }, why: "repeat" },
      replace: "slot",
      with: { chain: ["writer", "checker"], why: "review" },
    },
    why: "Specialists",
  };
  const rounds = roundLabels({
    shape,
    entry_points: ["a"],
    exit_points: ["a"],
  });
  assert.equal(rounds("checker", "a"), 3);
  assert.equal(rounds("writer", "a"), undefined);
});

test("collapsed tasks group external dependencies and expand to exact endpoints", () => {
  const input = (producer, result, version) => ({
    producer,
    result,
    version,
    confirmed_by: "conductor",
  });
  const task = (id, parent, dependencies = []) => ({
    task: { id, parent, dependencies },
  });
  const plan = {
    collection: task("collection"),
    logs: task("logs", "collection"),
    counters: task("counters", "collection"),
    analysis: task("analysis", undefined, [
      input("logs", "Incident timeline", "message-logs"),
      input("counters", "Traffic capture", "message-counters"),
    ]),
  };
  const collapsed = dependencyEdges(plan, new Set());
  assert.equal(collapsed.length, 1);
  assert.equal(collapsed[0].from, "collection");
  assert.equal(collapsed[0].to, "analysis");
  assert.deepEqual(
    collapsed[0].requirements.map(({ dependency }) => dependency.version),
    ["message-logs", "message-counters"],
  );
  const expanded = dependencyEdges(plan, new Set(["collection"]));
  assert.deepEqual(
    expanded.map(({ from, to }) => [from, to]),
    [
      ["logs", "analysis"],
      ["counters", "analysis"],
    ],
  );
});

test("Task Plan dependencies reserve label space and reuse a clear gutter lane", () => {
  const endpoints = [
    ["parent", { x: 300, y: 40 }],
    ["nested", { x: 330, y: 100 }],
    ["consumer", { x: 300, y: 170 }],
    ["later", { x: 300, y: 250 }],
    ["exit", { x: 300, y: 360 }],
  ];
  const edges = [
    ["nested", "consumer"],
    ["parent", "consumer"],
    ["later", "exit"],
    ["parent", "hidden"],
  ].map(([from, to]) => ({ from, to, requirements: [] }));
  const { gutter, routes } = routeDependencies(edges, new Map(endpoints));
  assert.equal(routes.length, 3);
  const [nested, root, independent] = routes;
  assert.equal(nested.x, independent.x);
  assert.ok(root.x - nested.x > DEPENDENCY_LABEL_WIDTH);
  for (const route of routes) {
    assert.ok(route.x - DEPENDENCY_LABEL_WIDTH / 2 > 0);
    assert.ok(route.x + DEPENDENCY_LABEL_WIDTH / 2 < gutter);
  }
  assert.equal(nested.line, `M330,100 H${nested.x} V170 H300`);
});
