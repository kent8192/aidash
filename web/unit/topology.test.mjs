import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { bundleForTest } from "./bundle-for-test.mjs";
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
  countFollowUps,
  countJudgmentHolds,
  formatFollowUpState,
  formatWaveLabel,
  isTerminalQueueItemStatus,
  itemJoinParticipants,
  itemJudgmentState,
  latestEvidenceCheck,
  queueWaitReason,
  resolveSelectedItem,
  resolveSelectedQueue,
  sortedItemHistory,
  translateItemLabel,
  waitsOutOutage,
} from "../src/topology/work-queue-view.ts";

import {
  DEPENDENCY_LABEL_WIDTH,
  dependencyEdges,
  routeDependencies,
} from "../src/topology/task-plan-edges.ts";
import {
  activeRevisions,
  buildEditProposal,
  createDraftMigration,
  detectStaleMappings,
  mappingKind,
  migrationAwaitingApproval,
  migrationDiff,
  migrationVisualLinks,
  participantChanges,
  reconcileConcurrentUpdate,
  resolveSelectedPiece,
  sanitizeMigrationRecord,
  sanitizeWorkPieces,
  tracePieceLineage,
  validateMigrationDraft,
} from "../src/topology/migration.ts";
import {
  isPlanUnconfirmed,
  planControlPermissions,
  planDisplayState,
} from "../src/topology/task-plan-model.ts";

const {
  renderTaskPlan,
  renderThreadTopology,
  renderTopologyView,
  renderEditorView,
  renderReplayView,
} = await bundleForTest(import.meta.url, {
  entryPoints: [
    fileURLToPath(new URL("./topology-render.tsx", import.meta.url)),
  ],
});

const one = {
  participants: [{ id: "a", agent: "worker@1", why: "standard" }],
  threads: [],
  entry_points: ["a"],
  exit_points: ["a"],
  why_entry_exit: "standard",
};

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

test("Work Queue follow-up view helpers count follow-ups and format open and closed states", () => {
  assert.equal(countFollowUps(undefined), 0);
  assert.equal(
    countFollowUps([
      { follow_ups: undefined },
      {
        follow_ups: [
          {
            request_id: "req-1",
            delivery_ref: "del-1",
            requester: "join7",
            producer: "read7",
            original_deliverable: "orig-1",
            additions: ["amend-1"],
            state: "delivered",
            deadline: "2026-12-27T12:15:00Z",
          },
          {
            request_id: "req-2",
            delivery_ref: "del-2",
            requester: "join7",
            producer: "read7",
            original_deliverable: "orig-1",
            state: { closed: "expired" },
            deadline: "2026-12-27T12:15:00Z",
          },
        ],
      },
    ]),
    2,
  );
  const en = JSON.parse(
    readFileSync(new URL("../src/locales/en-US.json", import.meta.url)),
  );
  const t = (key) => en[key] ?? key;
  assert.equal(formatFollowUpState("admitted", t), "Admitted");
  assert.equal(formatFollowUpState("delivered", t), "Delivered");
  assert.equal(
    formatFollowUpState({ closed: "authority_revoked" }, t),
    "Closed (authority revoked)",
  );
  assert.equal(
    formatFollowUpState({ closed: "expired" }, t),
    "Closed (expired)",
  );
});

test("unconfirmed Task Plan reads show one generic warning, keep confirmed views & stop controls, disable edits/proposals, and recover cleanly", () => {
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

test("sanitizers strip private content and drop unknown selected work pieces", () => {
  const pieces = sanitizeWorkPieces([
    {
      id: "piece-1",
      holder: "writer-a",
      prompt: "PRIVATE_PROMPT",
      secrets: ["TOKEN"],
    },
    { id: " ", holder: "writer-b" },
    null,
  ]);
  assert.deepEqual(pieces, [{ id: "piece-1", holder: "writer-a" }]);
  assert.equal(JSON.stringify(pieces).includes("PRIVATE_PROMPT"), false);

  const record = sanitizeMigrationRecord({
    id: "mig-1",
    reason: "Split chapters",
    evidence: "Queue depth grew",
    from_revision: 1,
    to_revision: 2,
    status: "completed",
    private_notes: "SECRET_INTERNAL_NOTE",
    mappings: [
      {
        sources: ["piece-1"],
        destinations: [
          {
            holder: "writer-b",
            instruction: "Draft chapters 4-6",
            units: ["ch-4", "ch-5", "ch-6"],
            private_payload: "LEAKED",
          },
        ],
        units: ["ch-4", "ch-5", "ch-6"],
        extra_secret: "HIDDEN",
      },
    ],
  });
  const serialized = JSON.stringify(record);
  for (const forbidden of ["SECRET_INTERNAL_NOTE", "LEAKED", "HIDDEN"]) {
    assert.equal(serialized.includes(forbidden), false);
  }
  assert.equal(resolveSelectedPiece("piece-1", pieces, [record]), "piece-1");
  assert.equal(resolveSelectedPiece("redacted-piece", pieces, [record]), "");
});

test("lineage tracing, mapping classification, active revisions, and approval detection match ADR 0213", () => {
  assert.equal(
    mappingKind({
      sources: ["p1"],
      destinations: [
        { holder: "b", instruction: "part 1" },
        { holder: "c", instruction: "part 2" },
      ],
    }),
    "split",
  );
  assert.equal(
    mappingKind({
      sources: ["p1", "p2"],
      destinations: [{ holder: "d", instruction: "integrate" }],
    }),
    "combine",
  );
  assert.equal(
    mappingKind({
      sources: ["p1", "p2"],
      destinations: [
        { holder: "b", instruction: "first" },
        { holder: "c", instruction: "second" },
      ],
    }),
    "redistribute",
  );
  assert.equal(
    mappingKind({
      sources: ["p1"],
      destinations: [],
      retire_reason: "Obsolete",
    }),
    "retire",
  );
  assert.equal(
    mappingKind({
      sources: [],
      select_holder: "writer-a",
      destinations: [{ holder: "writer-b", instruction: "Take over" }],
    }),
    "select_holder",
  );
  assert.equal(
    mappingKind({
      sources: ["p1"],
      destinations: [{ holder: "writer-b", instruction: "Continue" }],
    }),
    "reassign",
  );

  const workPieces = [
    { id: "p-ch1-3", holder: "writer-b" },
    { id: "p-ch4-6", holder: "writer-c" },
  ];
  const migrations = [
    {
      id: "mig-1",
      reason: "Balance chapter drafting",
      evidence: "writer-a has 6 chapters queued",
      from_revision: 1,
      to_revision: 2,
      status: "completed",
      mappings: [
        {
          sources: ["p-root"],
          units: ["ch1", "ch2", "ch3", "ch4", "ch5", "ch6"],
          destinations: [
            {
              holder: "writer-b",
              instruction: "Draft chapters 1-3",
              units: ["ch1", "ch2", "ch3"],
            },
            {
              holder: "writer-c",
              instruction: "Draft chapters 4-6",
              units: ["ch4", "ch5", "ch6"],
            },
          ],
        },
      ],
    },
    {
      id: "mig-2",
      reason: "Verify overlap reading",
      from_revision: 2,
      to_revision: 3,
      status: "proposed",
      mappings: [
        {
          sources: ["p-ch1-3"],
          destinations: [
            { holder: "writer-b", instruction: "Keep chapters 1-3" },
          ],
        },
      ],
    },
  ];

  const lineage = tracePieceLineage("p-ch1-3", workPieces, migrations);
  assert.ok(lineage);
  assert.equal(lineage.holder, "writer-b");
  assert.equal(lineage.steps.length, 2);
  assert.equal(lineage.steps[0].relation, "destination_holder");
  assert.equal(lineage.steps[0].kind, "split");
  assert.equal(lineage.steps[1].relation, "direct_source");
  assert.equal(lineage.steps[1].status, "proposed");

  assert.deepEqual(
    activeRevisions(3, migrations, [
      {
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
            item_id: "item-1",
            wave: "w1",
            status: "running",
            revision: 1,
            output_dir: "/out",
          },
        ],
      },
    ]),
    [1, 2, 3],
  );

  assert.equal(migrationAwaitingApproval(migrations, "automatic"), undefined);
  assert.equal(
    migrationAwaitingApproval(migrations, "approval_required")?.id,
    "mig-2",
  );
  assert.equal(migrationAwaitingApproval(migrations, "fixed")?.id, "mig-2");
});

test("migration proposal validation requires explicit reason, prevents stale or overlapping mappings, and emits exact wire fields", () => {
  const baseDoc = {
    participants: [participant("a"), participant("b"), participant("c")],
    threads: [thread("ab", "a", "b"), thread("ac", "a", "c")],
    entry_points: ["a"],
    exit_points: ["b", "c"],
    why_entry_exit: "Split review",
  };
  const livePieces = [
    { id: "piece-1", holder: "a" },
    { id: "piece-2", holder: "b" },
  ];

  // Missing explicit migration reason and stale piece IDs are rejected.
  const badDraft = {
    id: "mig-bad",
    reason: " ",
    evidence: "Latency",
    mappings: [
      {
        sources: ["stale-piece"],
        units: ["u1", "u2"],
        destinations: [
          { holder: "b", instruction: "Handle u1", units: ["u1"] },
          { holder: "c", instruction: "Also u1", units: ["u1"] },
        ],
      },
    ],
  };
  const errors = validateMigrationDraft(badDraft, livePieces, baseDoc);
  assert.match(errors.join(" "), /explicit migration reason/);
  assert.match(errors.join(" "), /stale-piece is stale/);
  assert.match(errors.join(" "), /overlap_reason/);
  assert.match(errors.join(" "), /uncovered \(u2\)/);

  // Mode-only change succeeds even without topology document edits and omits unused optional fields.
  const modeOnly = buildEditProposal({
    baseRevision: 4,
    baseDoc,
    editedDoc: baseDoc,
    reason: "Require human approval for future moves",
    baseMigrationMode: "automatic",
    nextMigrationMode: "approval_required",
    workPieces: livePieces,
  });
  assert.equal(modeOnly.ok, true);
  assert.equal(modeOnly.request.migration_mode, "approval_required");
  assert.equal("migration" in modeOnly.request, false);
  assert.equal("approve_migration" in modeOnly.request, false);

  // Valid migration with explicit reason and human confirmation includes top-level fields.
  const validDraft = {
    id: "mig-ok",
    reason: "Move piece-1 to b and c with intentional overlap",
    evidence: "a is saturated",
    mappings: [
      {
        sources: ["piece-1"],
        units: ["u1", "u2"],
        overlap_reason: "Independent double-check on u1",
        destinations: [
          { holder: "b", instruction: "Primary u1-u2", units: ["u1", "u2"] },
          { holder: "c", instruction: "Second opinion on u1", units: ["u1"] },
        ],
      },
    ],
  };
  const withApproval = buildEditProposal({
    baseRevision: 4,
    baseDoc,
    editedDoc: baseDoc,
    reason: "Approve split",
    baseMigrationMode: "approval_required",
    nextMigrationMode: "approval_required",
    draftMigration: validDraft,
    approveMigration: true,
    workPieces: livePieces,
  });
  assert.equal(withApproval.ok, true);
  assert.equal(withApproval.request.approve_migration, true);
  assert.equal("migration_mode" in withApproval.request, false);
  assert.equal(withApproval.request.migration?.id, "mig-ok");
  assert.equal(
    withApproval.request.migration?.mappings[0].overlap_reason,
    "Independent double-check on u1",
  );
});

test("concurrent work_pieces or revision changes detect stale mappings and reset human confirmation", () => {
  const baseDoc = {
    participants: [participant("a"), participant("b")],
    threads: [thread("ab", "a", "b")],
    entry_points: ["a"],
    exit_points: ["b"],
    why_entry_exit: "Standard",
  };
  const draft = createDraftMigration();
  draft.reason = "Reassign piece-1 to b";
  draft.mappings = [
    {
      sources: ["piece-1"],
      destinations: [{ holder: "b", instruction: "Continue piece-1" }],
    },
  ];
  const stale = detectStaleMappings(
    draft,
    [{ id: "piece-1", holder: "a" }],
    [{ id: "piece-2", holder: "b" }],
  );
  assert.equal(stale.stale, true);
  assert.deepEqual(stale.missingSources, ["piece-1"]);

  const reconciled = reconcileConcurrentUpdate({
    base: { revision: 2, document: baseDoc },
    baseWorkPieces: [{ id: "piece-1", holder: "a" }],
    baseMigrationMode: "automatic",
    baseMigrations: [],
    editedDoc: baseDoc,
    draftMigration: draft,
    latest: {
      conducted: true,
      conductor: null,
      topology: { revision: 2, document: baseDoc },
      participants: [],
      work_pieces: [{ id: "piece-1", holder: "b" }],
      migration_mode: "approval_required",
      migrations: [],
    },
  });
  assert.equal(reconciled.changed, true);
  assert.equal(reconciled.resetApproval, true);
  assert.deepEqual(reconciled.staleReport.reassignedSources, [
    { id: "piece-1", from: "a", to: "b" },
  ]);
  assert.equal(reconciled.nextMigrationMode, "approval_required");
});

test("Graph View, Editor, and Replay render migration mode, work_pieces, source lineage, and approval controls without leaking private data", () => {
  const doc = {
    participants: [participant("a"), participant("b")],
    threads: [thread("ab", "a", "b")],
    entry_points: ["a"],
    exit_points: ["b"],
    why_entry_exit: "Review",
  };
  const snapshot = {
    conducted: true,
    conductor: null,
    topology: { revision: 2, document: doc },
    participants: [],
    can_write: true,
    migration_mode: "approval_required",
    work_pieces: [{ id: "piece-9", holder: "b", secret_text: "DO_NOT_LEAK" }],
    migrations: [
      {
        id: "mig-9",
        reason: "Hand off chapter 3 to b",
        evidence: "a reached capacity",
        from_revision: 1,
        to_revision: 2,
        status: "awaiting_approval",
        mappings: [
          {
            sources: ["piece-9"],
            destinations: [{ holder: "b", instruction: "Finish chapter 3" }],
          },
        ],
      },
    ],
  };

  const graphHtml = renderTopologyView(snapshot);
  assert.match(graphHtml, /Migration mode: Approval required/);
  assert.match(graphHtml, /piece-9 · b/);
  assert.match(graphHtml, /mig-9/);
  assert.match(graphHtml, /Awaiting approval/);
  assert.match(graphHtml, /Hand off chapter 3 to b/);
  assert.match(graphHtml, /Finish chapter 3/);
  assert.equal(graphHtml.includes("DO_NOT_LEAK"), false);

  // Baseline snapshots without migration fields keep the existing UI clean.
  const plainHtml = renderTopologyView({
    conducted: true,
    conductor: null,
    topology: { revision: 1, document: doc },
    participants: [],
  });
  assert.equal(plainHtml.includes("Migration mode"), false);
  assert.equal(plainHtml.includes("Migration history"), false);

  const editorHtml = renderEditorView(snapshot);
  assert.match(editorHtml, /Topology document/);
  assert.match(editorHtml, /Reason for the request/);
  assert.match(editorHtml, /Send Topology Request/);
  assert.match(editorHtml, /Migration plan and mode/);
  assert.match(editorHtml, /Pending migration awaiting review/);
  assert.match(editorHtml, /Confirm and approve this migration/);
  assert.match(editorHtml, /piece-9 \(b\)/);

  const replayHtml = renderReplayView({
    started_at: "2026-12-13T00:00:00Z",
    initial: snapshot,
    events: [
      {
        id: "evt-1",
        at: "2026-12-13T00:01:00Z",
        kind: "topology_migration",
        summary: "Migrated piece-9",
        snapshot,
      },
    ],
  });
  assert.match(replayHtml, /Topology migration/);
  assert.match(replayHtml, /Hand off chapter 3 to b/);
  assert.match(replayHtml, /Awaiting approval/);
});

test("Work Queue judgment hold, resumption, and evidence verification helpers handle unsorted and terminal states", () => {
  assert.equal(isTerminalQueueItemStatus("pending"), false);
  assert.equal(isTerminalQueueItemStatus("running"), false);
  assert.equal(isTerminalQueueItemStatus("completed"), true);
  assert.equal(isTerminalQueueItemStatus("failed"), true);
  assert.equal(isTerminalQueueItemStatus("fold_conflict"), true);
  assert.equal(isTerminalQueueItemStatus("cancelled"), true);

  const redacted = { status: "pending", history: [] };
  assert.equal(itemJudgmentState(redacted), null);
  assert.equal(latestEvidenceCheck(redacted), undefined);

  const heldUnsorted = {
    status: "pending",
    history: [
      {
        seq: 3,
        operation: "judgment_hold",
        reason: "Waiting for access decision",
      },
      { seq: 1, operation: "dispatch" },
      { seq: 2, operation: "evidence_checked", reason: "1/2 verified" },
    ],
  };
  assert.deepEqual(itemJudgmentState(heldUnsorted), {
    status: "held",
    holdEvent: {
      seq: 3,
      operation: "judgment_hold",
      reason: "Waiting for access decision",
    },
  });
  assert.equal(latestEvidenceCheck(heldUnsorted)?.reason, "1/2 verified");

  const resumed = {
    status: "running",
    history: [
      ...heldUnsorted.history,
      {
        seq: 4,
        operation: "judgment_resumed",
        reason: "Access restored",
      },
      { seq: 5, operation: "evidence_checked", reason: "2/2 verified" },
    ],
  };
  assert.deepEqual(itemJudgmentState(resumed), {
    status: "resumed",
    holdEvent: {
      seq: 3,
      operation: "judgment_hold",
      reason: "Waiting for access decision",
    },
    resumedEvent: {
      seq: 4,
      operation: "judgment_resumed",
      reason: "Access restored",
    },
  });
  assert.equal(latestEvidenceCheck(resumed)?.reason, "2/2 verified");

  const reheld = {
    status: "pending",
    history: [
      ...resumed.history,
      {
        seq: 6,
        operation: "judgment_hold",
        reason: "Source node unreachable",
      },
    ],
  };
  assert.equal(itemJudgmentState(reheld)?.status, "held");
  assert.equal(
    itemJudgmentState(reheld)?.holdEvent.reason,
    "Source node unreachable",
  );

  const cancelledAfterHold = {
    status: "cancelled",
    history: heldUnsorted.history,
  };
  assert.equal(itemJudgmentState(cancelledAfterHold), null);

  assert.equal(
    countJudgmentHolds([redacted, heldUnsorted, resumed, cancelledAfterHold]),
    1,
  );
});

test("Task Plan explains failed work and keeps disclosed member outcomes separate from successful work", () => {
  const entry = {
    task: {
      id: "source",
      deliverable: "Page transcription",
      completion_criteria: "Check the original",
      dependencies: [],
    },
    execution: "failed",
    execution_reason: "The dispatcher ended while holding work.",
    members: [
      {
        task_id: "reader",
        agent: "reader@1",
        status: "FAILED",
        outcome_reason: "Missing <page> input",
      },
      {
        task_id: "collector",
        agent: "collector@1",
        status: "CANCELLED",
        outcome_reason: "Stopped after reader failure",
      },
      {
        task_id: "other",
        agent: "other@1",
        status: "COMPLETED",
        outcome_reason: "Successful sibling",
      },
    ],
  };
  const render = (source) =>
    renderTaskPlan({
      snapshot: {
        plan: { revision: 1, entries: { source } },
        proposals: [],
        observations: [],
        results: [],
        playbooks: null,
      },
      canWrite: false,
    });
  const failed = render(entry);
  assert.match(failed, /The dispatcher ended while holding work/);
  assert.match(failed, /reader@1/);
  assert.match(failed, /Missing &lt;page&gt; input/);
  assert.match(failed, /Stopped after reader failure/);
  assert.doesNotMatch(failed, /Successful sibling/);

  const paused = render({
    ...entry,
    execution: "running",
    execution_reason: undefined,
    members: [
      {
        task_id: "reader",
        agent: "reader@1",
        status: "RUNNING",
        intervention: { kind: "media_route" },
      },
    ],
  });
  assert.match(paused, /Open interventions.*media_route/);
  assert.doesNotMatch(paused, /Missing|dispatcher ended/);

  const stopped = render({
    ...entry,
    execution: "stopped",
    members: undefined,
    stop_reason: entry.execution_reason,
  });
  assert.equal(stopped.split(entry.execution_reason).length - 1, 1);
  assert.doesNotMatch(stopped, /reader@1/);
});
