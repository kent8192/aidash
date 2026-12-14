import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { effectiveControl, memberKind } from "../src/topology/document.ts";
import { layout } from "../src/topology/layout.ts";
import {
  changesTo,
  checkDocument,
  connectThread,
  editableDocument,
  reapply,
} from "../src/topology/edit-model.ts";
import {
  formatWaveLabel,
  itemJoinParticipants,
  resolveSelectedItem,
  resolveSelectedQueue,
  sortedItemHistory,
  translateItemLabel,
} from "../src/topology/work-queue-view.ts";

import {
  DEPENDENCY_LABEL_WIDTH,
  dependencyEdges,
  routeDependencies,
} from "../src/topology/task-plan-edges.ts";
const one = {
  participants: [{ id: "a", agent: "worker@1", why: "standard" }],
  threads: [],
  entry_points: ["a"],
  exit_points: ["a"],
  why_entry_exit: "standard",
};

test("cheap checks agree with one participant and diagnose an unknown exit and empty reason", () => {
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

test("a Node may name a remote Agent but cannot set its model", () => {
  const doc = structuredClone(one);
  const participant = doc.participants[0];
  participant.node = "aidash://peer/brave-otter-k3m9q2xa";
  participant.agent = "reviewer@1.2.3";
  assert.equal(memberKind(participant), "node");
  assert.deepEqual(editableDocument(JSON.stringify(doc)).participants, [
    participant,
  ]);
  assert.deepEqual(checkDocument(JSON.stringify(doc)), []);
  for (const extra of [{ model: "model" }, { agent: 4 }, { person: "alex" }]) {
    const invalid = { ...doc, participants: [{ ...participant, ...extra }] };
    assert.equal(editableDocument(JSON.stringify(invalid)), null);
  }
});

test("reapplying retains concurrent Participants, load_balancing, and edits to untouched fields", () => {
  const base = {
    ...one,
    load_balancing: [
      {
        queue: "ingest",
        members: ["a"],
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

const participant = (id) => ({ ...one.participants[0], id });
const thread = (id, a, b) => ({
  id,
  participants: [a, b],
  writers: [a, b],
  ask: [],
  pass: [[a, b]],
  why: "Handoff",
});
const validate = (doc, cap) => checkDocument(JSON.stringify(doc), cap);

test("the old shape field is refused and a free-form graph can be edited", () => {
  const legacy = { ...one, shape: { one: "a", why: "standard" } };
  assert.match(validate(legacy).join(), /Remove shape/);
  assert.equal(editableDocument(JSON.stringify(legacy)), null);
  const doc = {
    ...one,
    participants: ["a", "b", "c", "d"].map(participant),
    threads: [
      thread("ab", "a", "b"),
      thread("ac", "a", "c"),
      thread("bc", "b", "c"),
      thread("cd", "c", "d"),
    ],
    exit_points: ["d"],
  };
  assert.deepEqual(validate(doc), []);
  assert.deepEqual(editableDocument(JSON.stringify(doc)), doc);
});

test("drawing creates one edge and extending it adds spokes while preserving traffic and writers", () => {
  const doc = { ...one, participants: ["a", "b", "c", "d"].map(participant) };
  const created = connectThread(doc, "a", { kind: "participant", id: "b" });
  assert.deepEqual(created.doc.threads[0], {
    id: created.id,
    participants: ["a", "b"],
    writers: ["a", "b"],
    ask: [],
    pass: [],
    why: "",
  });
  assert.equal(layout(created.doc).edges[0].segments.length, 1);
  const extended = connectThread(created.doc, "c", {
    kind: "thread",
    id: created.id,
  });
  const edge = layout(extended.doc).edges[0];
  assert.equal(edge.point, true);
  assert.deepEqual(
    edge.segments.map(({ from }) => from),
    ["a", "b", "c"],
  );
  assert.deepEqual(edge.thread.writers, ["a", "b"]);
  assert.equal(edge.thread.wake, "named");
  assert.equal(
    connectThread(extended.doc, "c", { kind: "thread", id: edge.thread.id }),
    undefined,
  );
  assert.equal(doc.threads.length, 0);
});

test("board notes make a non-carrier reachable from an entering writer", () => {
  const board = {
    ...one,
    participants: [
      participant("a"),
      participant("b"),
      { id: "p", person: "reviewer", why: "Read notes" },
    ],
    threads: [
      {
        id: "board",
        participants: ["a", "b", "p"],
        writers: ["a"],
        ask: [],
        pass: [],
        wake: "named",
        why: "Notify reviewers",
      },
    ],
  };
  assert.deepEqual(validate(board), []);
});

function cyclic(back) {
  const closing = thread("ba", "b", "a");
  if (back !== undefined) closing.back = [back];
  return {
    ...one,
    participants: ["a", "b"].map(participant),
    threads: [thread("ab", "a", "b"), closing],
  };
}

test("Back Passes mark explicit pass pairs and bounded control defaults to fixed", () => {
  assert.match(validate(cyclic()).join(), /Declare a Back Pass/);
  const back = { pair: ["b", "a"], rounds: 4 };
  const doc = cyclic(back);
  assert.deepEqual(validate(doc, 4), []);
  assert.equal(effectiveControl(back), "fixed");
  assert.match(validate(doc, 3).join(), /lower rounds to 3/);
  assert.match(
    validate(cyclic({ ...back, rounds: 0 })).join(),
    /positive integer/,
  );
  assert.match(
    validate(cyclic({ ...back, pair: ["a", "b"] })).join(),
    /also be a pass in this Thread/,
  );
  const duplicate = structuredClone(doc);
  duplicate.threads[1].back.push(back);
  assert.match(validate(duplicate).join(), /Duplicate Back Pass/);

  const changed = cyclic({ ...back, control: "break_continue" });
  assert.equal(effectiveControl(changed.threads[1].back[0]), "break_continue");
  assert.deepEqual(
    changesTo(doc, changed).map(({ path }) => path),
    ["/threads/ba/back"],
  );
  const latest = structuredClone(doc);
  latest.threads[1].why = "Concurrent reason";
  assert.deepEqual(reapply(doc, changed, latest).threads[1], {
    ...changed.threads[1],
    why: "Concurrent reason",
  });
});

test("each independent cycle needs a Back Pass even when cycles share a participant", () => {
  const doc = cyclic({ pair: ["b", "a"], rounds: 4 });
  doc.participants.push(participant("c"));
  doc.threads.push(thread("ac", "a", "c"), thread("ca", "c", "a"));
  assert.match(validate(doc).join(), /Declare a Back Pass/);
});

test("an unbounded Back Pass defaults to break/continue and needs an exit outside its cycle", () => {
  const back = { pair: ["b", "a"] };
  const doc = cyclic(back);
  assert.equal(effectiveControl(back), "break_continue");
  assert.match(validate(doc).join(), /needs a pass out/);
  assert.match(
    validate(cyclic({ ...back, control: "fixed" })).join(),
    /requires break\/continue/,
  );
  doc.participants.push(participant("c"));
  doc.threads.push(thread("bc", "b", "c"));
  doc.exit_points = ["c"];
  assert.deepEqual(validate(doc), []);
  doc.threads[2].wake = null;
  assert.ok(editableDocument(JSON.stringify(doc)));
});

test("a break/continue holder needs an ordinary pass or must be an Exit Point", () => {
  for (const back of [
    { pair: ["b", "a"], rounds: 4, control: "break_continue" },
    { pair: ["b", "a"] },
  ]) {
    const doc = cyclic(back);
    doc.participants.push(participant("c"));
    doc.threads.push(thread("ac", "a", "c"));
    doc.exit_points = ["c"];
    assert.deepEqual(validate(doc), [
      "/threads/1/back/0: b closes a break/continue loop but has nowhere to go on break. Give it a pass pair that is not a Back Pass, or make it an Exit Point.",
    ]);
    doc.exit_points.push("b");
    assert.deepEqual(validate(doc), []);
    doc.exit_points.pop();
    doc.threads[2] = thread("bc", "b", "c");
    assert.deepEqual(validate(doc), []);
  }
});

const queued = {
  ...one,
  participants: ["a", "b", "c", "d"].map(participant),
  threads: [
    thread("ab", "a", "b"),
    thread("bc", "b", "c"),
    thread("cd", "c", "d"),
  ],
  exit_points: ["d"],
  load_balancing: [
    {
      queue: "docs",
      members: ["b", "c"],
      scaling: { mode: "dynamic" },
      completion_criteria: "Each document is summarized",
      why: "Process a batch",
    },
  ],
};

test("a Work Queue frames just its members and derives its entry and exit from passes", () => {
  assert.deepEqual(validate(queued), []);
  const drawn = layout(queued);
  assert.equal(drawn.frames.length, 1);
  const frame = drawn.frames[0];
  assert.equal(frame.queue, "docs");
  const inside = ([, { x, y }]) =>
    x > frame.x &&
    x < frame.x + frame.width &&
    y > frame.y &&
    y < frame.y + frame.height;
  assert.deepEqual(
    [...drawn.positions].filter(inside).map(([id]) => id),
    ["b", "c"],
  );

  const draft = structuredClone(queued);
  draft.threads[0].pass = [];
  assert.match(validate(draft).join(), /incoming and outgoing passes/);
  draft.load_balancing[0].members.push("unknown");
  assert.match(validate(draft).join(), /Unknown Participant unknown/);
  draft.load_balancing.push({ ...queued.load_balancing[0], queue: "second" });
  assert.match(validate(draft).join(), /Work Queues cannot overlap/);
  draft.load_balancing[0].members = [];
  assert.match(validate(draft).join(), /Choose at least one Participant/);
});

test("a Work Queue rejects an ask through a non-interface member or a Board crossing its boundary", () => {
  const doc = structuredClone(queued);
  doc.threads.push({ ...thread("ac", "a", "c"), pass: [], ask: [["a", "c"]] });
  assert.match(validate(doc).join(), /must cross the Work Queue boundary/);
  doc.threads.at(-1).participants.push("b");
  doc.threads.at(-1).wake = "named";
  assert.match(validate(doc).join(), /Board ac cannot cross/);
});

test("queue member changes are tracked and the person-owned concurrency limit stays outside the document", () => {
  const edited = structuredClone(queued);
  edited.load_balancing[0].members = ["b"];
  assert.deepEqual(
    changesTo(queued, edited).map(({ path }) => path),
    ["/load_balancing/docs/members"],
  );
  assert.deepEqual(validate(edited), []);
  for (const blank of ["", "  ", undefined]) {
    const invalid = structuredClone(edited);
    invalid.load_balancing[0].completion_criteria = blank;
    assert.match(validate(invalid).join(), /completion_criteria/);
    assert.equal(
      editableDocument(JSON.stringify(invalid)) === null,
      blank === undefined,
    );
  }
  edited.load_balancing[0].scaling.max_concurrency = 4;
  edited.load_balancing[0].scaling.why_limit = "Protect the renderer";
  assert.match(
    validate(edited).join(),
    /A person sets max_concurrency through the queue limit control/,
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

test("an explicit control must select break/continue without rounds", () => {
  for (const control of [null, false, "unknown", "fixed", {}, []]) {
    const doc = cyclic({ pair: ["b", "a"], control });
    assert.equal(editableDocument(JSON.stringify(doc)), null);
    assert.match(
      validate(doc).join(),
      /\/threads\/1\/back\/0\/control.*requires break\/continue/,
    );
  }
});

test("crossing and repeated edges reserve separate targets clear of Participants", () => {
  const { edges, positions } = layout({
    ...one,
    participants: ["a", "b", "c", "d"].map(participant),
    threads: [
      thread("ad", "a", "d"),
      thread("bc", "b", "c"),
      thread("again", "a", "d"),
      thread("ab", "a", "b"),
      thread("ac", "a", "c"),
    ],
  });
  for (const [index, edge] of edges.entries()) {
    for (const other of edges.slice(0, index)) {
      assert.ok(
        Math.abs(edge.label.x - other.label.x) >= 88 ||
          Math.abs(edge.label.y - other.label.y) >= 38,
        edge.thread.id,
      );
    }
    for (const pos of positions.values()) {
      assert.ok(
        Math.abs(edge.label.x - pos.x) >= 108 ||
          Math.abs(edge.label.y - 9 - pos.y) >= 48,
        edge.thread.id,
      );
    }
  }
});

test("a pair needs a writer and one holder needs consistent loop controls", () => {
  const doc = cyclic({
    pair: ["b", "a"],
    rounds: 1,
    control: "break_continue",
  });
  doc.threads[0].writers = ["b"];
  assert.match(validate(doc).join(), /Only a writer may ask or pass from a/);
  doc.threads[0].writers.push("a");
  doc.participants.push(participant("c"));
  doc.threads.push(
    { ...thread("bc", "b", "c"), back: [{ pair: ["b", "c"], rounds: 1 }] },
    thread("cb", "c", "b"),
  );
  assert.match(validate(doc).join(), /same control for every Back Pass from b/);
});

test("outside ask into a Work Queue entry is refused with pair and suggestion while exit and internal asks are allowed", () => {
  const outsideEntryAsk = structuredClone(queued);
  outsideEntryAsk.threads[0].ask = [["a", "b"]];
  const entryErrors = validate(outsideEntryAsk).join(" ");
  assert.match(entryErrors, /a → b/);
  assert.match(entryErrors, /Pass/);
  assert.match(entryErrors, /queue_enqueue/);

  const internalAsk = {
    ...one,
    participants: ["feeder", "reader", "reviewer", "collector"].map(
      participant,
    ),
    threads: [
      thread("fr", "feeder", "reader"),
      {
        id: "rr",
        participants: ["reader", "reviewer"],
        writers: ["reader", "reviewer"],
        ask: [["reader", "reviewer"]],
        pass: [],
        why: "Independent review",
      },
      thread("rc", "reader", "collector"),
    ],
    entry_points: ["feeder"],
    exit_points: ["collector"],
    load_balancing: [
      {
        queue: "ocr",
        members: ["reader", "reviewer"],
        scaling: { mode: "dynamic" },
        completion_criteria: "Reviewed OCR output",
        why: "Process each page",
      },
    ],
  };
  assert.deepEqual(validate(internalAsk), []);

  const wrongEntry = structuredClone(internalAsk);
  wrongEntry.entry_points.push("reviewer");
  assert.match(
    validate(wrongEntry).join(" "),
    /Entry Point reviewer must be an entry/,
  );
  const sourced = structuredClone(internalAsk);
  sourced.load_balancing[0].source = {
    items: [{ item_id: "page", instruction: "Read" }],
  };
  assert.match(
    validate(sourced).join(" "),
    /queue entry as a Topology Entry Point/,
  );
  sourced.entry_points.push("reader");
  assert.deepEqual(validate(sourced), []);

  const exitAsk = structuredClone(internalAsk);
  exitAsk.participants.push(participant("expert"));
  exitAsk.threads.push({
    id: "re",
    participants: ["reader", "expert"],
    writers: ["reader", "expert"],
    ask: [["reader", "expert"]],
    pass: [],
    why: "Consult outside specialist from exit",
  });
  assert.deepEqual(validate(exitAsk), []);

  const nonExitAsk = structuredClone(queued);
  nonExitAsk.participants.push(participant("expert"));
  nonExitAsk.threads.push({
    id: "be",
    participants: ["b", "expert"],
    writers: ["b", "expert"],
    ask: [["b", "expert"]],
    pass: [],
    why: "Non-exit asks outside",
  });
  assert.match(validate(nonExitAsk).join(" "), /b → expert.*exits/);
});

test("Work Queue view helpers format waves, detect joins, sort history, and drop redacted selections", () => {
  assert.equal(formatWaveLabel("wave-1"), "wave-1");
  assert.equal(formatWaveLabel("wave-1", "wave-1"), "wave-1");
  assert.equal(formatWaveLabel("wave-2", "OCR Batch"), "OCR Batch (wave-2)");
  assert.equal(formatWaveLabel("wave-3", "OCR Batch"), "OCR Batch (wave-3)");

  const itemDoc = {
    participants: ["reader", "left", "right", "joiner"].map(participant),
    threads: [
      thread("rl", "reader", "left"),
      thread("rr", "reader", "right"),
      thread("lj", "left", "joiner"),
      thread("rj", "right", "joiner"),
      {
        ...thread("jr", "joiner", "reader"),
        back: [{ pair: ["joiner", "reader"], rounds: 2 }],
      },
    ],
    entry_points: ["reader"],
    exit_points: ["joiner"],
    why_entry_exit: "Merge parallel checks",
  };
  assert.deepEqual(itemJoinParticipants(itemDoc), ["joiner"]);

  assert.deepEqual(
    sortedItemHistory([
      { seq: 3, operation: "reply" },
      { seq: 1, operation: "dispatch" },
      { seq: 2, operation: "ask" },
    ]).map((entry) => entry.seq),
    [1, 2, 3],
  );

  assert.equal(resolveSelectedQueue("docs", one, []), null);
  assert.ok(resolveSelectedQueue("docs", queued, [])?.config);

  const summary = {
    queue: "docs",
    total: 1,
    pending: 0,
    running: 1,
    waiting_outage: 0,
    completed: 0,
    failed: 0,
    fold_conflicts: 0,
    cancelled: 0,
    current_concurrency: 1,
    circuit_broken: false,
    items: [
      {
        item_id: "page-1",
        wave: "wave-1",
        status: "running",
        output_dir: "/work/page-1",
      },
    ],
  };
  assert.equal(resolveSelectedItem("page-1", summary)?.item_id, "page-1");
  assert.equal(
    resolveSelectedItem("page-1", { ...summary, items: [] }),
    undefined,
  );

  const dict = { wqOp_ask: "Ask", awake: "Awake" };
  const t = (key) => dict[key] ?? key;
  assert.equal(translateItemLabel(t, "wqOp_", "ask"), "Ask");
  assert.equal(translateItemLabel(t, "wqStatus_", "awake"), "Awake");
  assert.equal(translateItemLabel(t, "wqOp_", "custom_step"), "custom_step");
});

test("Work Queue item localization keys exist in both en-US and ja-JP", () => {
  const required = [
    "wqCapacityWaiting",
    "wqFoldConflicts",
    "wqCancelled",
    "wqAttempts",
    "wqWaitReason",
    "wqRevision",
    "wqPinnedRevision",
    "wqExpandItem",
    "wqCollapseItem",
    "wqItemDetails",
    "wqChildTask",
    "wqItemParticipants",
    "wqItemTopology",
    "wqItemHistory",
    "wqItemOutputs",
    "wqJoins",
    "wqRound",
    "wqRequestId",
    "wqSavedFiles",
    "wqOp_dispatch",
    "wqOp_ask",
    "wqOp_pass",
    "wqOp_back_pass",
    "wqOp_reply",
    "wqOp_work_return",
    "wqOp_join",
    "wqOp_retry",
    "wqOp_host_return",
    "wqOp_complete",
    "wqOp_cancel",
  ];
  for (const name of ["en-US", "ja-JP"]) {
    const locale = JSON.parse(
      readFileSync(new URL(`../src/locales/${name}.json`, import.meta.url)),
    );
    for (const key of required) assert.ok(locale[key], `${name}: ${key}`);
  }
});

test("unconfirmed Task Plan reads show one generic warning, keep confirmed views & stop controls, disable edits/proposals, and recover cleanly", async () => {
  const { bundleForTest } = await import("./bundle-for-test.mjs");
  const { isPlanUnconfirmed, planControlPermissions, planDisplayState } =
    await import("../src/topology/task-plan-model.ts");
  const { renderTaskPlan, renderThreadTopology } = await bundleForTest(
    import.meta.url,
    {
      entryPoints: [
        new URL("./task-plan-render.tsx", import.meta.url).pathname,
      ],
    },
  );

  // 1. Disclosure boundary & control permissions model
  assert.equal(
    isPlanUnconfirmed({ unconfirmed: false }, { unconfirmed: false }),
    false,
  );
  assert.equal(isPlanUnconfirmed({ unconfirmed: true }, undefined), true);
  assert.equal(isPlanUnconfirmed(undefined, { unconfirmed: true }), true);
  assert.equal(planDisplayState(0, true), "warning");
  assert.equal(planDisplayState(0, false), "empty");
  assert.equal(planDisplayState(2, true), "entries");

  const restricted = planControlPermissions({
    canWrite: true,
    canSave: true,
    unconfirmed: true,
  });
  assert.deepEqual(restricted, {
    canViewConfirmed: true,
    canStopRunningWork: true,
    canEditStructure: false,
    canEditDependencies: false,
    canSubmitProposals: false,
    canSaveDraft: false,
  });

  // When warning is suppressed (disclosure boundary), controls remain unlocked for authorized editors.
  const unlocked = planControlPermissions({
    canWrite: true,
    canSave: true,
    unconfirmed: false,
  });
  assert.deepEqual(unlocked, {
    canViewConfirmed: true,
    canStopRunningWork: true,
    canEditStructure: true,
    canEditDependencies: true,
    canSubmitProposals: true,
    canSaveDraft: true,
  });

  const makeEntry = (id, producer) => ({
    task: {
      id,
      deliverable: `Deliver ${id}`,
      completion_criteria: `Done ${id}`,
      dependencies: producer
        ? [
            {
              producer,
              result: "out",
              confirmed_by: "conductor",
              version: "msg-1",
            },
          ]
        : [],
    },
    execution: "running",
  });

  const partialSnapshot = {
    plan: {
      revision: 3,
      entries: {
        alpha: makeEntry("alpha"),
        beta: makeEntry("beta", "alpha"),
      },
    },
    proposals: [],
    observations: [],
    results: [],
    playbooks: null,
    unconfirmed: true,
  };

  // 2. Partial plan with confirmed entries: renders confirmed entries + 1 generic warning (no Node/Task/count leaks), disables edit/dep/proposal controls.
  const partialHtml = renderTaskPlan({
    snapshot: partialSnapshot,
    canWrite: true,
    canSave: true,
    locale: "en-US",
  });
  assert.match(
    partialHtml,
    /Some information could not be confirmed\. This plan may be incomplete\./,
  );
  assert.match(partialHtml, /Deliver alpha/);
  assert.match(partialHtml, /Deliver beta/);
  assert.doesNotMatch(partialHtml, /secret-node|hidden-task|\b2 items\b/i);
  assert.doesNotMatch(partialHtml, /data-testid="task-plan-empty"/);
  assert.match(partialHtml, /<button[^>]*disabled=""[^>]*>Connect from here/);
  assert.match(partialHtml, /<button[^>]*disabled=""[^>]*>Draft Task/);
  assert.match(partialHtml, /<button[^>]*disabled=""[^>]*>Draft dependency/);
  assert.match(partialHtml, /<button[^>]*disabled=""[^>]*>Send proposal/);
  assert.doesNotMatch(partialHtml, /Save as Playbook draft/);

  // 3. Japanese locale check
  const partialJaHtml = renderTaskPlan({
    snapshot: partialSnapshot,
    canWrite: true,
    canSave: false,
    locale: "ja-JP",
  });
  assert.match(
    partialJaHtml,
    /一部の情報を確認できませんでした。このプランは不完全な可能性があります。/,
  );

  // 4. 0 visible entries + warning: shows warning instead of empty plan message.
  const emptyPartialHtml = renderTaskPlan({
    snapshot: {
      ...partialSnapshot,
      plan: { revision: 3, entries: {} },
    },
    canWrite: true,
    canSave: true,
  });
  assert.match(emptyPartialHtml, /data-testid="task-plan-unconfirmed"/);
  assert.doesNotMatch(emptyPartialHtml, /data-testid="task-plan-empty"/);

  // 5. 0 visible entries + confirmed (no warning): shows empty plan message, no warning.
  const emptyConfirmedHtml = renderTaskPlan({
    snapshot: {
      ...partialSnapshot,
      plan: { revision: 3, entries: {} },
      unconfirmed: false,
    },
    canWrite: true,
    canSave: true,
  });
  assert.doesNotMatch(
    emptyConfirmedHtml,
    /data-testid="task-plan-unconfirmed"/,
  );
  assert.match(emptyConfirmedHtml, /data-testid="task-plan-empty"/);

  // 6. Recovery on next complete read: warning clears and editing/proposal/draft controls re-enable.
  const recoveredHtml = renderTaskPlan({
    snapshot: {
      ...partialSnapshot,
      unconfirmed: false,
    },
    canWrite: true,
    canSave: true,
  });
  assert.doesNotMatch(recoveredHtml, /data-testid="task-plan-unconfirmed"/);
  assert.match(recoveredHtml, /Save as Playbook draft/);
  assert.doesNotMatch(recoveredHtml, /<button[^>]*disabled[^>]*>Send proposal/);

  // 7. ThreadTopology integration: disables Edit topology button when unconfirmed, clears on complete read.
  const topologyBase = {
    conducted: true,
    conductor: null,
    topology: {
      revision: 1,
      document: {
        participants: [{ kind: "agent", id: "worker", agent: "a@1" }],
        threads: [],
        entry_points: ["worker"],
        exit_points: ["worker"],
      },
    },
    participants: [],
    can_write: true,
    task_plan: partialSnapshot,
    unconfirmed: true,
  };
  const topoPartial = renderThreadTopology({
    snapshot: topologyBase,
    canSave: true,
  });
  assert.match(
    topoPartial,
    /<button[^>]*disabled=""[^>]*>Edit topology<\/button>/,
  );
  assert.match(topoPartial, /data-testid="task-plan-unconfirmed"/);
  const topoCleared = renderThreadTopology({
    snapshot: {
      ...topologyBase,
      unconfirmed: false,
      task_plan: { ...partialSnapshot, unconfirmed: false },
    },
    canSave: true,
  });
  assert.doesNotMatch(
    topoCleared,
    /<button[^>]*disabled[^>]*>Edit topology<\/button>/,
  );
  assert.doesNotMatch(topoCleared, /data-testid="task-plan-unconfirmed"/);
});
