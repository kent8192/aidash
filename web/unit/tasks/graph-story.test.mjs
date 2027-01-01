import assert from "node:assert/strict";
import { test } from "node:test";
import { badgeOf, lookOf, stateOf } from "../../src/tasks/graph/look.ts";
import {
  candidateAt,
  claimAt,
  goalAt,
  heldAt,
  isPending,
  presentAt,
  runAt,
  taskAt,
} from "../../src/tasks/graph/moment.ts";
import { alone } from "../../src/tasks/graph/cast.ts";
import { signOf } from "../../src/tasks/graph/marks.ts";
import { isStop, TASK, tell } from "../../src/tasks/graph/story.ts";
import { threadOf } from "../../src/tasks/graph/thread.ts";
import {
  addUsed,
  readActivity,
  tallyOf,
  usedAt,
  wentWell,
} from "../../src/tasks/graph/turns.ts";
import { busyTask, endTask } from "../../tests/busy-task.ts";
import {
  activity,
  artifact,
  candidate,
  claim,
  consent,
  detail,
  firstRun,
  goal,
  judgeRun,
  judgment,
  member,
  message,
  minutes,
  operation,
  owner,
  run,
  secondRun,
  uuid,
} from "../../tests/workspace-data.ts";
import { newWorld } from "../../tests/workspace-server.ts";
import { SIMPLE_ICON_PATHS } from "../../src/vendor-logos.ts";

const at = (offset) => Date.parse(minutes(offset));

/** One row of a Run's log; each gets the next place in it. */
let written = 0;
const row = (activity_kind, from, given = {}) => {
  written += 1;
  return activity({
    id: uuid(3000 + written),
    sequence: written,
    activity_kind,
    status: "running",
    started_at: minutes(from),
    finished_at: null,
    ...given,
  });
};
const done = (kind, from, given = {}) =>
  row(kind, from, {
    status: "succeeded",
    finished_at: minutes(from),
    ...given,
  });

/** The records of a Task, with only what a test is about. */
const records = ({ task, ...given } = {}) => ({
  task: detail({ runs: [run()], ...task }),
  messages: [],
  claims: [],
  artifacts: [],
  candidates: [],
  judgments: [],
  activities: [],
  approvals: [],
  ...given,
});
const busy = () => {
  const shelf = busyTask(newWorld());
  return { shelf, story: () => tell({ ...shelf, task: shelf.tasks[0] }) };
};
const of = (story, kind) => story.nodes.filter((node) => node.kind === kind);

test("a call is one thing, however its start and its end are logged", () => {
  const start = row("dispatch_started", -30);
  const end = done("dispatch_finished", -28, {
    input_tokens: 100,
    output_tokens: 10,
    source_bytes_read: 500,
  });
  const closed = { ...start, finished_at: minutes(-28) };
  for (const rows of [
    [start, end],
    // What arrives late still has its place.
    [end, start],
    [closed, { ...end, started_at: minutes(-30) }],
  ]) {
    const { turns } = readActivity(rows, null);
    assert.equal(turns.length, 1);
    const [{ from, until, input, output, bytes, refused }] = turns;
    assert.deepEqual([from, until], [at(-30), at(-28)]);
    assert.deepEqual([input, output, bytes, refused], [100, 10, 500, false]);
  }
});

test("a call whose end got lost is over when the next one starts", () => {
  const rows = [row("dispatch_started", -30), row("dispatch_started", -20)];
  const spans = readActivity(rows, null).turns.map(({ from, until }) => [
    from,
    until,
  ]);
  assert.deepEqual(spans, [
    [at(-30), at(-20)],
    [at(-20), null],
  ]);
});

test("calls that overlap each keep their own end and use", () => {
  const call = (attempt_id) => ({ payload: { attempt_id } });
  const rows = [
    row("dispatch_started", -30, call("a")),
    row("dispatch_started", -29, call("b")),
    done("dispatch_finished", -28, { ...call("a"), input_tokens: 100 }),
    // Its start got lost.
    done("dispatch_finished", -27, { ...call("c"), input_tokens: 300 }),
    done("dispatch_finished", -26, { ...call("b"), input_tokens: 200 }),
  ];
  const seen = (log) =>
    readActivity(log, null).turns.map(({ from, until, input }) => [
      from,
      until,
      input,
    ]);
  assert.deepEqual(seen(rows), [
    [at(-30), at(-28), 100],
    [at(-29), at(-26), 200],
    [at(-27), at(-27), 300],
  ]);
  assert.deepEqual(seen(rows.slice(0, 3)), [
    [at(-30), at(-28), 100],
    [at(-29), null, null],
  ]);
});

test("a bill that comes late belongs to the call that it names", () => {
  const call = (attempt_id) => ({ payload: { attempt_id } });
  const { turns, steps } = readActivity(
    [
      row("dispatch_started", -30, call("a")),
      done("dispatch_finished", -28, { ...call("a"), status: "unknown" }),
      row("dispatch_started", -27, call("b")),
      done("dispatch_finished", -25, {
        ...call("a"),
        started_at: minutes(-30),
        status: "completed",
        input_tokens: 100,
        cost_nanocredits: 5,
      }),
      done("dispatch_finished", -24, { ...call("b"), input_tokens: 200 }),
    ],
    null,
  );
  assert.deepEqual(
    turns.map(({ from, until, status, input, cost }) => [
      from,
      until,
      status,
      input,
      cost,
    ]),
    [
      // The call itself was over when nobody waited for it any more.
      [at(-30), at(-28), "completed", 100, 5],
      [at(-27), at(-24), "succeeded", 200, null],
    ],
  );
  const { calls, input, cost } = usedAt(tallyOf(turns, steps), at(0));
  assert.deepEqual([calls, input, cost], [2, 300, 5]);
});

test("a call that was given up and never left is one refused call", () => {
  const given = {
    payload: { attempt_id: "a" },
    started_at: minutes(-30),
  };
  const { turns, steps } = readActivity(
    [
      row("dispatch_started", -30, given),
      done("dispatch_finished", -28, { ...given, status: "unknown" }),
      done("dispatch_finished", -25, { ...given, status: "rejected" }),
    ],
    null,
  );
  assert.deepEqual(
    turns.map(({ until, status, refused, cost }) => [
      until,
      status,
      refused,
      cost,
    ]),
    [[at(-28), "rejected", true, null]],
  );
  assert.equal(usedAt(tallyOf(turns, steps), at(0)).calls, 1);
});

test("a call that was given up ends there, and a late bill opens no second one", () => {
  const call = (attempt_id) => ({ payload: { attempt_id } });
  const asked = [
    row("dispatch_started", -30, call("a")),
    row("dispatch_started", -20, call("b")),
  ];
  const given_up = done("dispatch_finished", -21, {
    ...call("a"),
    started_at: minutes(-30),
    status: "unknown",
  });
  const answered = done("dispatch_finished", -19, {
    ...call("b"),
    status: "completed",
  });
  const bill = done("dispatch_finished", -5, {
    ...call("a"),
    started_at: minutes(-30),
    status: "completed",
    input_tokens: 100,
    output_tokens: 10,
    cost_nanocredits: 5,
  });
  const waiting = run({
    phase: "waiting_for_human",
    wait_reason: "human_question",
  });
  const nodeOf = (activities) =>
    tell(records({ task: { runs: [waiting] }, activities })).runs[0];

  assert.equal(
    runAt(nodeOf([...asked, answered]), at(0)).state,
    "thinking",
    "without its end, the call goes on",
  );
  const rows = [...asked, given_up, answered];
  for (const log of [rows, [...rows, bill]]) {
    const node = nodeOf(log);
    assert.equal(node.turns.length, 2);
    assert.equal(node.turns[0].until, at(-21));
    assert.notEqual(runAt(node, at(0)).state, "thinking");
    assert.equal(presentAt({ runs: [node] }, at(0)).busy, 0);
  }
  const [lost] = nodeOf(rows).turns;
  assert.deepEqual([lost.status, lost.input], ["unknown", null]);
  const [{ status, refused, input, output, cost }] = nodeOf([
    ...rows,
    bill,
  ]).turns;
  assert.deepEqual(
    { status, refused, input, output, cost },
    { status: "completed", refused: false, input: 100, output: 10, cost: 5 },
  );
});

test("a status is free text, and only its sense counts", () => {
  const refused = (status) =>
    readActivity([done("dispatch_finished", -1, { status })], null).turns[0]
      .refused;
  for (const status of ["rejected", "failed: timeout", "Cancelled", "denied"]) {
    assert.equal(refused(status), true, status);
    assert.equal(wentWell(status), false, status);
  }
  for (const status of ["succeeded", "completed", "Done", "ok"]) {
    assert.equal(refused(status), false, status);
    assert.equal(wentWell(status), true, status);
  }
});

test("news about a tool belong to the call that they name", () => {
  const tool = (from, id) =>
    row("tool_call", from, {
      label: "Read a.md",
      payload: { tool_call_id: id },
    });
  const { steps } = readActivity(
    [
      row("acp_turn_started", -30),
      tool(-29, "a"),
      tool(-28, "b"),
      done("tool_update", -27, {
        label: "Read a.md",
        source_bytes_read: 900,
        payload: { tool_call_id: "a" },
      }),
      done("acp_turn_finished", -20),
    ],
    null,
  );
  assert.deepEqual(
    steps.map(({ until, bytes, status }) => [until, bytes, status]),
    [
      [at(-27), 900, "succeeded"],
      // Nobody reported the end of the other one, so it ends with its turn.
      [at(-20), 0, "running"],
    ],
  );
});

test("nothing goes on after the Run has left", () => {
  const rows = [row("dispatch_started", -30), row("tool_call", -29)];
  const { turns, steps } = readActivity(rows, at(-25));
  assert.equal(turns[0].until, at(-25));
  assert.equal(steps[0].until, at(-25));
});

test("what a gateway counts is not counted again as an Agent's turn", () => {
  const rows = [
    row("acp_turn_started", -30),
    row("dispatch_started", -29),
    done("dispatch_finished", -28, {
      input_tokens: 100,
      output_tokens: 10,
      cost_nanocredits: 5,
    }),
    row("dispatch_started", -27),
    done("dispatch_finished", -26, {
      input_tokens: 200,
      output_tokens: 20,
      cost_nanocredits: 7,
    }),
    done("acp_turn_finished", -25, { input_tokens: 300, output_tokens: 30 }),
  ];
  const used = (log, offset) => {
    const { turns, steps } = readActivity(log, null);
    return usedAt(tallyOf(turns, steps), at(offset));
  };
  const nothing = { calls: 0, input: 0, output: 0, cost: 0, bytes: 0 };
  const first = { calls: 1, input: 100, output: 10, cost: 5, bytes: 0 };
  const both = { calls: 2, input: 300, output: 30, cost: 12, bytes: 0 };
  assert.deepEqual(used(rows, -29), nothing);
  assert.deepEqual(used(rows, -28), first);
  assert.deepEqual(used(rows, 0), both);
  assert.deepEqual(addUsed([first, both]), {
    calls: 3,
    input: 400,
    output: 40,
    cost: 17,
    bytes: 0,
  });
  // Without a gateway, the Agent's own word is all there is.
  const own = rows.filter(({ activity_kind }) => /^acp/.test(activity_kind));
  assert.deepEqual(used(own, 0), {
    calls: 1,
    input: 300,
    output: 30,
    cost: 0,
    bytes: 0,
  });
});

test("a story has a node for everything, and events only between nodes", () => {
  const { shelf, story } = busy();
  const told = story();
  const count = (kind) => of(told, kind).length;
  assert.deepEqual(
    [
      "task",
      "person",
      "run",
      "claim",
      "artifact",
      "candidate",
      "question",
      "consent",
    ].map(count),
    [1, 1, 4, 2, 2, 4, 0, 0],
  );
  assert.equal(told.nodes[0].id, TASK);
  const ids = told.events.map(({ id }) => id);
  assert.equal(new Set(ids).size, ids.length);
  for (const { id, from, to } of told.events) {
    assert.ok(told.node.has(from), `${id} from ${from}`);
    assert.ok(told.node.has(to), `${id} to ${to}`);
  }
  for (const list of [
    told.events.map((event) => event.at),
    told.nodes.map(({ born }) => born),
  ])
    assert.deepEqual(
      list,
      [...list].sort((left, right) => left - right),
    );
  // The Board's words about a claim or a verdict are told by these themselves.
  const posted = told.events.filter(({ verb }) => verb === "posted");
  assert.deepEqual(
    posted.map((event) => event.message.id).sort(),
    [100, 102, 103, 104, 105, 106].map(uuid),
  );
  // Reading it again tells the same, so the picture does not jump.
  assert.deepEqual(story(), told);
  assert.equal(shelf.messages.length, 9);
});

test("a Run's question is a node while a person has to answer it", () => {
  const asked = message({
    id: uuid(120),
    board_kind: "question",
    created_at: minutes(-25),
  });
  const peers = message({
    id: uuid(121),
    from: secondRun,
    board_kind: "question",
    created_at: minutes(-24),
  });
  const reply = message({
    id: uuid(122),
    from: owner,
    reply_to_id: asked.id,
    created_at: minutes(-20),
  });
  const runs = [run(), run({ id: secondRun })];
  const answered = tell(
    records({ task: { runs }, messages: [asked, peers, reply] }),
  );
  const [question] = of(answered, "question");
  assert.equal(of(answered, "question").length, 1);
  assert.equal(question.settled, at(-20));
  assert.equal(question.answer, reply);
  assert.equal(isPending(question, at(-21)), true);
  assert.equal(isPending(question, at(-20)), false);
  // A question among peers is a Message like any other.
  assert.ok(answered.events.some(({ id }) => id === `posted:${peers.id}`));
  const [asker] = answered.runs;
  assert.deepEqual(runAt(asker, at(-22)), {
    state: "waiting",
    reason: "human_question",
    since: at(-25),
  });
  assert.equal(runAt(asker, at(-19)).state, "between");

  const waiting = tell(
    records({
      task: {
        runs: [
          run({ phase: "waiting_for_human", wait_reason: "human_question" }),
        ],
      },
      messages: [asked],
    }),
  );
  assert.equal(of(waiting, "question")[0].settled, null);
  assert.equal(taskAt(waiting, at(0)), "waiting");
});

test("the judge's question waits until it judges again", () => {
  const held = candidate({ id: uuid(310), created_at: minutes(-30) });
  const question = judgment({
    candidate_id: held.id,
    started_at: minutes(-29),
    settled_at: minutes(-28),
    verdict: {
      verdict: "needs_human_decision",
      question: "Which year?",
      reason: "The Goal names none.",
    },
  });
  const again = judgment({
    id: uuid(401),
    candidate_id: held.id,
    number: 2,
    started_at: minutes(-20),
    settled_at: minutes(-19),
  });
  const reply = message({ from: owner, created_at: minutes(-21) });
  const runs = [run(), run({ id: judgeRun, role_kind: "goal_judge" })];
  const story = tell(
    records({
      task: { runs },
      candidates: [held],
      judgments: [question, again],
      messages: [reply],
    }),
  );
  const [node] = of(story, "question");
  assert.deepEqual([node.born, node.settled], [at(-28), at(-21)]);
  assert.equal(node.asker, judgeRun);
  assert.equal(node.text, "Which year?");
  assert.equal(node.answer, reply);

  const [submission] = of(story, "candidate");
  const statuses = [-30, -28.5, -28, -19.5, -19].map((offset) =>
    candidateAt(submission, at(offset)),
  );
  assert.deepEqual(statuses, [
    "queued",
    "pending_judgment",
    "needs_human_decision",
    "pending_judgment",
    "accepted",
  ]);
});

test("a consent is settled when its call leaves, or the work goes on", () => {
  const given = consent({ status: "approved", created_at: minutes(-9) });
  const sent = operation({
    operation_id: given.operation_id,
    state: "succeeded",
    created_at: minutes(-6),
    dispatched_at: minutes(-6),
  });
  const next = [row("dispatch_started", -12), row("dispatch_started", -4)];
  const node = (approvals) =>
    of(tell(records({ approvals, activities: next })), "consent")[0];
  const allowed = node([given, sent]);
  assert.deepEqual([allowed.settled, allowed.allowed], [at(-6), true]);
  assert.equal(allowed.approvals.length, 2);
  const denied = node([{ ...given, status: "denied" }]);
  assert.deepEqual([denied.settled, denied.allowed], [at(-4), false]);
  const open = node([{ ...given, status: "pending" }]);
  assert.equal(open.settled, null);
  // Nobody can tell yet what became of a call without an answer.
  const unknown = node([
    given,
    { ...sent, state: "dispatched_outcome_unknown" },
  ]);
  assert.equal(unknown.settled, null);
});

test("earlier grants of a claim come back from the Board", () => {
  const held = claim({
    claim_generation: 3,
    holder_run_id: firstRun,
    initial_granted_at: minutes(-10),
    expires_at: minutes(-7),
    hard_cap_at: minutes(20),
  });
  const says = (id, from, offset) =>
    message({
      id: uuid(id),
      from,
      board_kind: "claim",
      claim_id: held.id,
      created_at: minutes(offset),
    });
  const story = tell(
    records({
      task: { runs: [run(), run({ id: secondRun })] },
      claims: [held],
      messages: [
        says(130, secondRun, -30),
        says(131, firstRun, -28),
        says(132, firstRun, -10),
      ],
    }),
  );
  const [node] = of(story, "claim");
  assert.deepEqual(
    node.grants.map(({ generation, holder, from, until, estimated }) => [
      generation,
      holder,
      from,
      until,
      estimated,
    ]),
    [
      // Somebody else took it over before five minutes were up.
      [1, secondRun, at(-30), at(-28), true],
      [2, firstRun, at(-28), at(-23), true],
      [3, firstRun, at(-10), at(-7), false],
    ],
  );
  assert.equal(claimAt(node, at(-29)).state, "held");
  assert.equal(claimAt(node, at(-20)).state, "lapsed");
  assert.equal(claimAt(node, at(-9)).state, "held");
  // The entries themselves are not told a second time.
  assert.ok(!story.events.some(({ verb }) => verb === "posted"));
});

test("only the claims held at a moment count, not those over or yet to come", () => {
  const taken = (id, from, until, released_at = null) =>
    claim({
      id: uuid(id),
      initial_granted_at: minutes(from),
      expires_at: minutes(until),
      released_at,
    });
  const story = tell(
    records({
      claims: [
        taken(301, -30, -25, minutes(-28)),
        taken(302, -20, -15),
        taken(303, -10, -5, minutes(-8)),
        taken(304, -9, 2),
        taken(305, -4, 3),
      ],
    }),
  );
  const heldThen = (offset) =>
    heldAt(story.nodes, at(offset)).map(({ id }) => id);
  assert.deepEqual(heldThen(-31), []);
  assert.deepEqual(heldThen(-29), [uuid(301)]);
  assert.deepEqual(heldThen(-28), []);
  assert.deepEqual(heldThen(-9), [uuid(303), uuid(304)]);
  assert.deepEqual(heldThen(0), [uuid(304), uuid(305)]);
  assert.deepEqual(heldThen(3), []);
});

test("a Run thinks, acts, waits, stalls and leaves", () => {
  const story = tell(
    records({
      task: {
        runs: [
          run({
            phase: "retired",
            last_progress_at: minutes(-5),
            stall_warned_at: minutes(-10),
          }),
        ],
      },
      activities: [
        row("dispatch_started", -30),
        done("dispatch_finished", -28),
        row("tool_call", -27, { label: "Grep", finished_at: minutes(-26) }),
        row("dispatch_started", -8),
        done("dispatch_finished", -7),
      ],
    }),
  );
  const [node] = story.runs;
  const state = (offset) => stateOf(lookOf(alone(node), at(offset), story));
  assert.deepEqual([-29, -26.5, -15, -9, -7.5, -6, -5].map(state), [
    "thinking",
    "acting",
    "between",
    "stalled",
    "thinking",
    "between",
    "ended",
  ]);
  assert.deepEqual(presentAt(story, at(-29)), { present: 1, busy: 1 });
  assert.deepEqual(presentAt(story, at(-4)), { present: 0, busy: 0 });
});

test("a tool that runs inside a turn is what the Run does", () => {
  const story = tell(
    records({
      activities: [
        row("acp_turn_started", -30),
        row("tool_call", -28, { label: "Grep", finished_at: minutes(-26) }),
        done("acp_turn_finished", -20),
      ],
    }),
  );
  const [node] = story.runs;
  assert.equal(runAt(node, at(-29)).state, "thinking");
  const acting = runAt(node, at(-27));
  assert.equal(acting.state, "acting");
  assert.equal(acting.step.label, "Grep");
  assert.equal(acting.since, at(-28));
  assert.equal(runAt(node, at(-25)).state, "thinking");
  assert.equal(badgeOf(lookOf(alone(node), at(-27), story)), "tool");
  assert.equal(badgeOf(lookOf(alone(node), at(-29), story)), null);
  assert.deepEqual(presentAt(story, at(-27)), { present: 1, busy: 1 });
});

test("an Agent carries the mark of its maker, a Model one a robot", () => {
  assert.deepEqual(signOf(null), { kind: "robot" });
  assert.deepEqual(signOf({ kind: "internal_model" }), { kind: "robot" });
  for (const [kind, provider] of [
    ["claude_code", "anthropic"],
    ["codex", "openai"],
    ["antigravity", "google"],
  ])
    assert.deepEqual(
      signOf({ kind }),
      { kind: "logo", path: SIMPLE_ICON_PATHS[provider] },
      kind,
    );
  for (const provider of ["anthropic", "openai", "google", "openrouter"])
    assert.match(SIMPLE_ICON_PATHS[provider], /^M[\d.\s,a-z-]+$/i, provider);
});

test("a thread tells what a Run thought, did and said, in order", () => {
  const story = tell(
    records({
      activities: [
        row("acp_turn_started", -30),
        done("tool_call", -29, { label: "Grep" }),
        done("coordination_call", -28, { label: "work_claim" }),
        done("acp_turn_finished", -26),
        row("acp_turn_started", -10),
      ],
      claims: [
        claim({ holder_run_id: firstRun, initial_granted_at: minutes(-28) }),
      ],
      messages: [
        message({ from: firstRun, created_at: minutes(-27) }),
        message({
          id: uuid(140),
          from: secondRun,
          created_at: minutes(-27.5),
        }),
      ],
      artifacts: [
        artifact({ author_run_id: firstRun, created_at: minutes(-20) }),
      ],
    }),
  );
  const [node] = story.runs;
  const told = (offset) =>
    threadOf(node, story, at(offset)).map((entry) =>
      entry.of === "step"
        ? entry.step.label
        : "event" in entry
          ? entry.event.verb
          : entry.of,
    );
  // The claim is told once, by the call that made it.
  assert.deepEqual(told(0), [
    "turn",
    "Grep",
    "work_claim",
    "posted",
    "published",
    "turn",
  ]);
  assert.deepEqual(told(-28.5), ["turn", "Grep"]);
  assert.equal(threadOf(node, story, at(0)).at(-1).until, null);
});

test("a live Run waits for exactly what the server says", () => {
  const live = (given, activities = []) =>
    tell(records({ task: { runs: [run(given)] }, activities })).runs[0];
  const blocked = {
    phase: "waiting_for_operation",
    wait_reason: "external_operation",
  };
  for (const [given, reason] of [
    [{ phase: "ready", wait_detail: "worker_slot" }, "worker_slot"],
    [{ ...blocked, wait_detail: "retry_backoff" }, "retry_backoff"],
    [{ ...blocked, wait_detail: "model_unbound" }, "model_unbound"],
    [blocked, "external_operation"],
  ]) {
    const moment = runAt(live(given), at(1));
    assert.deepEqual([moment.state, moment.reason], ["waiting", reason]);
  }
  // Its model works for a Run that waits for nothing but the reply, and an
  // open call knows since when.
  const asked = { wait_detail: "model_reply" };
  assert.deepEqual(runAt(live(asked, [row("dispatch_started", -3)]), at(1)), {
    state: "thinking",
    kind: "call",
    since: at(-3),
  });
  assert.equal(runAt(live(asked), at(1)).state, "thinking");
  // What the server says now is no history.
  assert.equal(runAt(live(asked), at(-20)).state, "between");
});

test("a state is never told by its colour alone", () => {
  const node = (kind, given) =>
    lookOf(alone({ kind, id: "x", born: 0, ...given }), at(0), { task: {} });
  const judged = (state, verdict) =>
    node("candidate", {
      judgments: [judgment({ state, verdict })],
      replaced: null,
    });
  assert.equal(badgeOf(judged("adopted", { verdict: "accepted" })), "check");
  const hub = (moment) => badgeOf({ kind: "task", moment, goal: 1 });
  assert.deepEqual(["completed", "stopped", "working"].map(hub), [
    "check",
    null,
    null,
  ]);
  assert.equal(
    badgeOf(judged("adopted", { verdict: "defect_reported" })),
    "cross",
  );
  assert.equal(
    badgeOf(judged("adopted", { verdict: "needs_human_decision" })),
    "question",
  );
  const asked = (settled, answer) => node("question", { settled, answer });
  assert.equal(badgeOf(asked(null, null)), "alert");
  assert.equal(badgeOf(asked(at(-1), message())), "check");
  assert.equal(badgeOf(node("consent", { settled: null })), "alert");
  assert.equal(
    badgeOf(node("consent", { settled: at(-1), allowed: false })),
    "cross",
  );
});

test("a submission is superseded by the next one of the same Run", () => {
  const { story } = busy();
  const [, second] = of(story(), "candidate");
  assert.equal(candidateAt(second, at(-14)), "queued");
  assert.equal(candidateAt(second, at(-6)), "superseded");
});

test("the Task shows its Goal and what it is doing at any moment", () => {
  const { shelf, story } = busy();
  const [task] = shelf.tasks;
  task.goals.push(goal({ revision: 2, created_at: minutes(-40) }));
  const open = story();
  assert.equal(goalAt(open, at(-41)).revision, 1);
  assert.equal(goalAt(open, at(-40)).revision, 2);
  // Between the first calls nobody's model works.
  assert.equal(taskAt(open, at(-59)), "working");
  assert.equal(taskAt(open, at(-40)), "quiet");
  assert.equal(taskAt(open, at(-4)), "judging");
  assert.equal(open.closed, null);

  endTask(shelf);
  const ended = story();
  assert.equal(ended.closed, at(-1));
  assert.equal(ended.until, at(-1));
  assert.equal(taskAt(ended, at(-1)), "completed");
  // What had to be there for the result is marked as part of it.
  const [table, plugin] = of(ended, "artifact").map((node) =>
    lookOf(alone(node), ended.until, ended),
  );
  assert.deepEqual([table.delivered, plugin.delivered], [true, false]);
  assert.equal(table.version, 2);
});

test("people find the moments that matter, and step from one to the next", () => {
  const { story } = busy();
  const { landmarks, events } = story();
  assert.deepEqual(
    landmarks.map(({ kind, number }) => [kind, number]),
    [
      ["goal", 1],
      ["claim", null],
      ["artifact", null],
      ["candidate", 1],
      ["candidate", 2],
      ["verdict", 1],
      ["candidate", 3],
      ["candidate", 4],
    ],
  );
  const verbs = new Set(events.filter(isStop).map(({ verb }) => verb));
  for (const verb of ["posted", "claimed", "published", "judged"])
    assert.ok(verbs.has(verb), verb);
  assert.ok(!verbs.has("bundled"));
});

test("who is not known here still has a place in the story", () => {
  // An Agent's Run that left long ago can be missing from the Task's list.
  const gone = uuid(77);
  const story = tell(
    records({
      messages: [
        message({ from: gone }),
        message({ id: uuid(101), from: member }),
      ],
      artifacts: [artifact({ author_run_id: gone })],
      candidates: [candidate({ submitter_run_id: gone })],
    }),
  );
  for (const { id, from, to } of story.events)
    assert.ok(story.node.has(from) && story.node.has(to), id);
  assert.deepEqual(
    of(story, "person").map(({ id }) => id),
    [owner, member],
  );
});
