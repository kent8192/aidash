import test from "node:test";
import assert from "node:assert/strict";
import { memberKind, roundsOf, shapeName } from "../src/topology/document.ts";
import { layout, roundLabels } from "../src/topology/layout.ts";
import {
  changesTo,
  checkDocument,
  drawableDocument,
  editableDocument,
  reapply,
} from "../src/topology/edit-model.ts";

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

const one = {
  participants: [{ id: "a", agent: "worker@1", why: "standard" }],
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

test("slim Participants allow external_agent and reject draft, role, tools, secrets, and model", () => {
  const ext = {
    ...one,
    participants: [
      { id: "a", external_agent: "claude-code@1.0.0", why: "standard" },
    ],
  };
  assert.equal(memberKind(ext.participants[0]), "external_agent");
  assert.deepEqual(checkDocument(JSON.stringify(ext)), []);
  assert.ok(editableDocument(JSON.stringify(ext)));

  for (const [field, value] of [
    ["role", "Review"],
    ["tools", ["file_read"]],
    ["secrets", ["API_KEY"]],
  ]) {
    const bad = structuredClone(one);
    bad.participants[0][field] = value;
    assert.equal(editableDocument(JSON.stringify(bad)), null, field);
    assert.ok(checkDocument(JSON.stringify(bad)).length > 0, field);
  }
  // An Agent seat may name a model for an Agent without one (ADR 0192); no
  // other kind of seat may.
  const agentModel = structuredClone(one);
  agentModel.participants[0].model = "gpt@1";
  assert.ok(editableDocument(JSON.stringify(agentModel)));
  assert.deepEqual(checkDocument(JSON.stringify(agentModel)), []);
  const extModel = structuredClone(ext);
  extModel.participants[0].model = "gpt@1";
  assert.equal(editableDocument(JSON.stringify(extModel)), null);
  const draft = {
    ...one,
    participants: [
      {
        id: "a",
        draft: { policy: "default", instructions: "work" },
        why: "standard",
      },
    ],
  };
  assert.equal(editableDocument(JSON.stringify(draft)), null);
  assert.ok(checkDocument(JSON.stringify(draft)).length > 0);
});

test("reapplying retains concurrent Participants, load_balancing, and edits to untouched fields", () => {
  const base = {
    ...one,
    load_balancing: [
      {
        queue: "ingest",
        scaling: { mode: "dynamic" },
        completion_criteria: "Every record is ingested",
        why: "Dynamic scaling",
      },
    ],
  };
  const edited = structuredClone(base);
  edited.participants[0].agent = "writer@2";
  const latest = structuredClone(base);
  latest.participants[0].why = "Peer edit";
  latest.participants.push({ id: "b", agent: "worker@1", why: "Peer" });
  latest.load_balancing[0].why = "Updated reason";
  const merged = reapply(base, edited, latest);
  assert.equal(merged.participants[0].agent, "writer@2");
  assert.equal(merged.participants[0].why, "Peer edit");
  assert.equal(merged.participants[1].id, "b");
  assert.equal(merged.load_balancing[0].why, "Updated reason");
  assert.deepEqual(merged.load_balancing[0].scaling, { mode: "dynamic" });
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
  members[80].agent = "writer@2";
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

test("queued parallel shapes lay out, resolve roundLabels, and validate; a standalone queue is refused", () => {
  const parallelQueued = {
    participants: [
      { id: "ocr", agent: "ocr@1.0.0", why: "Extract document fields" },
    ],
    shape: {
      parallel: {
        queue: "ingest-docs",
        body: { one: "ocr", why: "Single document" },
      },
      why: "Dynamic document ingestion",
    },
    threads: [],
    entry_points: ["ocr"],
    exit_points: ["ocr"],
    why_entry_exit: "standard",
    load_balancing: [
      {
        queue: "ingest-docs",
        source: { glob: "docs/*.pdf" },
        completion_criteria: "Each PDF is transcribed",
        why: "Dynamic scaling across client files",
      },
    ],
  };
  assert.deepEqual(checkDocument(JSON.stringify(parallelQueued)), []);
  assert.ok(drawableDocument(JSON.stringify(parallelQueued)));
  const drawn = layout(parallelQueued);
  assert.equal(drawn.positions.size, 1);
  assert.equal(drawn.regions[0].shape.name, "parallel");
  assert.equal(drawn.regions[0].shape.queue, "ingest-docs");
  assert.equal(roundLabels(parallelQueued)("ocr", "ocr"), undefined);

  const queuedLoop = {
    ...parallelQueued,
    shape: {
      parallel: {
        queue: "ingest-docs",
        body: {
          loop: {
            body: { chain: ["ocr", "verify"], why: "Extract and check" },
            rounds: 2,
          },
          why: "Iterative check",
        },
      },
      why: "Queued loop",
    },
    participants: [
      { id: "ocr", agent: "ocr@1.0.0", why: "Extract" },
      { id: "verify", external_agent: "codex@1.0.0", why: "Verify" },
    ],
    threads: [
      {
        id: "extract-verify",
        participants: ["ocr", "verify"],
        writers: ["ocr", "verify"],
        ask: [],
        pass: [
          ["ocr", "verify"],
          ["verify", "ocr"],
        ],
        why: "Loop",
      },
    ],
    exit_points: ["verify"],
  };
  assert.equal(shapeName(queuedLoop.shape), "parallel");
  assert.deepEqual(checkDocument(JSON.stringify(queuedLoop)), []);
  const queuedDrawn = layout(queuedLoop);
  assert.equal(queuedDrawn.regions[0].shape.name, "parallel");
  assert.equal(queuedDrawn.regions[0].shape.queue, "ingest-docs");
  assert.equal(roundLabels(queuedLoop)("verify", "ocr"), 2);

  // A Work Queue is not a shape of its own (#1397).
  const standaloneQueue = {
    ...queuedLoop,
    shape: {
      queue: "ingest-docs",
      body: queuedLoop.shape.parallel.body,
      why: "Queued loop",
    },
  };
  assert.notDeepEqual(checkDocument(JSON.stringify(standaloneQueue)), []);
});

test("queued star.spokes with subgraph and external_agent lays out and validates load_balancing", () => {
  const consulting = {
    participants: [
      { id: "hub", agent: "engagement-manager@1.0.0", why: "Issue framing" },
      {
        id: "slide_author",
        external_agent: "claude-code-slides@1.0.0",
        why: "Chapter slide authoring",
      },
      {
        id: "fact_checker",
        agent: "fact-checker@1.0.0",
        why: "Independent figure verification",
      },
    ],
    shape: {
      star: {
        hub: "hub",
        spokes: [
          {
            queue: "slide-sections",
            body: {
              chain: ["slide_author", "fact_checker"],
              why: "Author and verify each chapter",
            },
          },
        ],
      },
      why: "Dispatch chapter waves",
    },
    threads: [
      {
        id: "hub-to-author",
        participants: ["hub", "slide_author"],
        writers: ["hub", "slide_author"],
        ask: [["hub", "slide_author"]],
        pass: [],
        why: "standard",
      },
      {
        id: "author-to-check",
        participants: ["slide_author", "fact_checker"],
        writers: ["slide_author", "fact_checker"],
        ask: [],
        pass: [["slide_author", "fact_checker"]],
        why: "standard",
      },
    ],
    entry_points: ["hub"],
    exit_points: ["hub"],
    why_entry_exit: "standard",
    load_balancing: [
      {
        queue: "slide-sections",
        scaling: { mode: "dynamic" },
        completion_criteria: "Each chapter section is drafted",
        why: "Scale chapters dynamically",
      },
    ],
  };

  assert.deepEqual(checkDocument(JSON.stringify(consulting)), []);
  assert.ok(drawableDocument(JSON.stringify(consulting)));
  const drawn = layout(consulting);
  assert.equal(drawn.positions.size, 3);
  const starRegion = drawn.regions.find((r) => r.shape.name === "star");
  const queueRegion = drawn.regions.find(
    (r) => r.shape.queue === "slide-sections",
  );
  assert.ok(starRegion);
  assert.ok(queueRegion);
  assert.equal(queueRegion.shape.name, "chain");
  assert.deepEqual(queueRegion.shape.ids, ["slide_author", "fact_checker"]);

  // The protective ceiling is a person's control, never a document field.
  const carryingLimit = structuredClone(consulting);
  carryingLimit.load_balancing[0].scaling = {
    mode: "dynamic",
    max_concurrency: 6,
    why_limit: "Protect ACP quota",
  };
  assert.ok(
    checkDocument(JSON.stringify(carryingLimit)).some((e) =>
      e.includes("A person sets max_concurrency"),
    ),
  );

  const orphanLb = structuredClone(consulting);
  orphanLb.load_balancing.push({
    queue: "ghost",
    completion_criteria: "Done",
    why: "Orphan",
  });
  assert.ok(
    checkDocument(JSON.stringify(orphanLb)).some((e) => e.includes("ghost")),
  );

  for (const blank of ["", "  ", undefined]) {
    const noCriteria = structuredClone(consulting);
    if (blank === undefined)
      delete noCriteria.load_balancing[0].completion_criteria;
    else noCriteria.load_balancing[0].completion_criteria = blank;
    assert.ok(
      checkDocument(JSON.stringify(noCriteria)).some((e) =>
        e.includes("completion_criteria"),
      ),
    );
    assert.equal(
      editableDocument(JSON.stringify(noCriteria)) === null,
      blank === undefined,
    );
  }

  const missingLb = structuredClone(consulting);
  missingLb.load_balancing = [];
  assert.ok(
    checkDocument(JSON.stringify(missingLb)).some((e) =>
      e.includes("slide-sections"),
    ),
  );

  const nested = structuredClone(consulting);
  nested.shape.star.spokes[0].body = {
    queue: "inner-q",
    body: { chain: ["slide_author", "fact_checker"], why: "Inner" },
    why: "Nested",
  };
  nested.load_balancing.push({
    queue: "inner-q",
    completion_criteria: "Done",
    why: "Inner",
  });
  // A queue body cannot be a Work Queue: it is not a shape (#1397).
  assert.notDeepEqual(checkDocument(JSON.stringify(nested)), []);
});

test("the queue limit stays out of the document the editor sends", () => {
  const doc = {
    ...one,
    shape: {
      parallel: { queue: "docs", body: { one: "a", why: "standard" } },
      why: "standard",
    },
    load_balancing: [
      {
        queue: "docs",
        scaling: { mode: "dynamic" },
        completion_criteria: "Each document is summarized",
        why: "standard",
      },
    ],
  };
  assert.deepEqual(checkDocument(JSON.stringify(doc)), []);

  // A person changes the limit through its own control, so the document the
  // editor sends carries no scaling field for it.
  const edited = structuredClone(doc);
  edited.load_balancing[0].why = "Fan out the documents";
  assert.deepEqual(
    changesTo(doc, edited).map((change) => change.path),
    ["/load_balancing/docs/why"],
  );
  assert.equal(
    "max_concurrency" in (edited.load_balancing[0].scaling ?? {}),
    false,
  );

  const carrying = structuredClone(doc);
  carrying.load_balancing[0].scaling = {
    mode: "dynamic",
    max_concurrency: 4,
    why_limit: "Protect the renderer",
  };
  assert.ok(
    checkDocument(JSON.stringify(carrying)).some((error) =>
      error.includes(
        "A person sets max_concurrency through the queue limit control",
      ),
    ),
  );
});

test("rounds above the Tenant's person-set ceiling are refused", () => {
  const ring = {
    ...one,
    participants: [
      { id: "a", agent: "worker@1", why: "standard" },
      { id: "b", agent: "worker@1", why: "standard" },
    ],
    shape: { ring: { order: ["a", "b"], rounds: 4 }, why: "iterate" },
    threads: [
      {
        id: "link-ab",
        participants: ["a", "b"],
        writers: ["a", "b"],
        ask: [],
        pass: [["a", "b"]],
        why: "standard",
      },
      {
        id: "link-ba",
        participants: ["a", "b"],
        writers: ["a", "b"],
        ask: [],
        pass: [["b", "a"]],
        why: "standard",
      },
    ],
    exit_points: ["a"],
  };
  // The cap is a person's Tenant execution setting, not a document field.
  assert.deepEqual(checkDocument(JSON.stringify(ring)), []);
  assert.deepEqual(checkDocument(JSON.stringify(ring), 4), []);
  assert.ok(
    checkDocument(JSON.stringify(ring), 3).includes(
      "A person sets the maximum rounds; lower rounds to 3 or ask them to raise the cap.",
    ),
  );
  assert.deepEqual(roundsOf(ring.shape), [4]);
  assert.deepEqual(
    roundsOf({
      loop: {
        body: { ring: { order: ["a", "b"], rounds: 2 }, why: "inner" },
        rounds: 3,
      },
      why: "outer",
    }),
    [3, 2],
  );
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
