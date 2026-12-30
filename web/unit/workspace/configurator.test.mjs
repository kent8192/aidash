import assert from "node:assert/strict";
import { test } from "node:test";
import {
  changesByCall,
  codeTokens,
  commandOf,
  currentEngine,
  diffLines,
  engineKey,
  hasPromptAfter,
  isCode,
  lastSequence,
  mainArgument,
  matchingCommands,
  orderSessions,
  readableField,
  registryKindOf,
  resultLine,
  waitingSince,
} from "../../src/configurator/model.ts";
import {
  beginTurn,
  changedItems,
  continueTurn,
  hasAnswerAfter,
  turnEvent,
} from "../../src/configurator/turn.ts";
import {
  configuratorSession,
  minutes,
  NOW,
  owner,
  uuid,
} from "../../tests/workspace-data.ts";

const said = (sequence, given = {}) => ({
  id: uuid(1500 + sequence),
  session_id: uuid(1400),
  sequence,
  author_kind: "configurator",
  author_id: null,
  body: "Done.",
  tool_calls: [],
  diffs: [],
  action_cards: [],
  created_at: minutes(sequence),
  ...given,
});
const asked = (sequence, given = {}) =>
  said(sequence, { author_kind: "person", author_id: owner, ...given });
const diff = (given = {}) => ({
  tool_call_id: null,
  target_kind: "agent",
  target_id: uuid(50),
  target_label: "Reader",
  change: "updated",
  fields: [],
  ...given,
});
const called = (id, given = {}) => ({
  id,
  name: "agent_upsert",
  arguments: {},
  status: "succeeded",
  result: null,
  started_at: minutes(0),
  finished_at: minutes(0),
  ...given,
});

test("a slash offers what can follow, until the command is written out", () => {
  assert.deepEqual(matchingCommands("/"), [
    "model",
    "skill",
    "agent",
    "plugin",
    "script",
    "connection",
    "workspace",
    "budget",
  ]);
  assert.deepEqual(matchingCommands("/s"), ["skill", "script"]);
  assert.deepEqual(matchingCommands("/BUD"), ["budget"]);
  for (const prompt of ["", "s", "/x", "/agent ", "Use /agent", "/agent\n"])
    assert.deepEqual(matchingCommands(prompt), [], JSON.stringify(prompt));

  assert.equal(commandOf("/agent add a critic"), "agent");
  assert.equal(commandOf("/Agent"), "agent");
  assert.equal(commandOf("/agents"), undefined);
  assert.equal(commandOf("the /agent"), undefined);
});

test("a session goes on with its engine while that one is there", () => {
  const model = { kind: "internal_model", model_id: uuid(45) };
  const claude = {
    kind: "external_acp",
    harness: "claude_code",
    model: null,
    connection_id: null,
  };
  const [first, second] = [model, claude].map((engine) => ({
    label: "x",
    engine,
  }));
  const status = {
    ready: true,
    bootstrap_required: false,
    available_engines: [first, second],
    default_engine: first,
  };
  assert.equal(currentEngine(status, null), first);
  assert.equal(currentEngine(status, { ...claude }), second);
  assert.equal(currentEngine(status, { ...claude, model: "opus" }), first);
  assert.notEqual(
    engineKey(claude),
    engineKey({ ...claude, connection_id: uuid(42) }),
  );
  const empty = { ...status, available_engines: [], default_engine: null };
  assert.equal(currentEngine(empty, claude), null);
});

test("the last session used comes first", () => {
  const [old, recent] = [-9, -1].map((offset) =>
    configuratorSession({ id: uuid(90 - offset), updated_at: minutes(offset) }),
  );
  assert.deepEqual(orderSessions([old, recent]), [recent, old]);
});

test("a prompt without an answer waits, until its turn must be lost", () => {
  const messages = [
    asked(1, { created_at: minutes(-20) }),
    said(2, { created_at: minutes(-19) }),
    asked(3, { created_at: minutes(-3) }),
  ];
  assert.equal(waitingSince(messages, NOW), NOW - 3 * 60_000);
  assert.equal(waitingSince(messages, NOW + 13 * 60_000), null);
  assert.equal(waitingSince(messages.slice(0, 2), NOW), null);
  assert.equal(waitingSince([], NOW), null);

  assert.equal(lastSequence([]), -1);
  assert.equal(lastSequence(messages), 3);
  assert.equal(hasPromptAfter(messages, 2), true);
  assert.equal(hasPromptAfter(messages, 3), false);
  assert.equal(hasAnswerAfter(messages, 1), true);
  assert.equal(hasAnswerAfter(messages, 2), false);
});

test("a turn grows event by event, and ends as the session keeps it", () => {
  const steps = [
    ["delta", { text: "I look " }],
    ["delta", { text: "first." }],
    [
      "tool_start",
      {
        id: "a",
        name: "registry_list",
        arguments: { kind: "agents" },
        started_at: minutes(0),
      },
    ],
    [
      "tool_end",
      {
        id: "a",
        status: "succeeded",
        result: [1, 2],
        finished_at: minutes(1),
      },
    ],
    ["diff", diff({ tool_call_id: "a" })],
    ["action_card", { kind: "confirm_purge" }],
  ].map(([event, data]) =>
    turnEvent({ id: null, event, data: JSON.stringify(data) }),
  );
  let turn = beginTurn("List them", 4);
  const states = steps.map((step) => {
    turn = continueTurn(turn, step);
    return turn.message.tool_calls.map(({ status }) => status);
  });
  assert.deepEqual(states, [
    [],
    [],
    ["running"],
    ["succeeded"],
    ["succeeded"],
    ["succeeded"],
  ]);
  assert.equal(turn.message.body, "I look first.");
  assert.deepEqual(turn.message.tool_calls[0].result, [1, 2]);
  assert.equal(turn.message.diffs.length, 1);
  assert.equal(turn.message.action_cards.length, 1);
  assert.equal(turn.complete, false);

  const stored = said(6);
  const over = continueTurn(turn, { event: "message", data: stored });
  assert.equal(over.message, stored);
  assert.equal(over.complete, true);
  // A newer server may say more than this version knows.
  assert.equal(turnEvent({ id: null, event: "thought", data: "{}" }), null);
  assert.equal(turnEvent({ id: null, event: "delta", data: "oops" }), null);
});

test("the screen beside marks what the newest turn wrote, and no more", () => {
  const messages = [
    asked(1),
    said(2, { diffs: [diff({ target_id: uuid(60) })] }),
    asked(3),
    said(4, {
      diffs: [
        diff(),
        diff({ target_id: uuid(61), change: "removed" }),
        diff({ target_kind: "budget", target_id: null }),
      ],
    }),
  ];
  assert.deepEqual([...changedItems(messages, null)], [uuid(50)]);
  const live = {
    ...beginTurn("More", 4),
    message: { diffs: [diff({ target_id: uuid(62) })] },
  };
  assert.deepEqual([...changedItems(messages, live)], [uuid(62)]);
  // Once the answer is stored, the running turn has nothing more to say.
  const stored = [
    ...messages,
    asked(5),
    said(6, { diffs: [diff({ target_id: uuid(63) })] }),
  ];
  assert.deepEqual([...changedItems(stored, live)], [uuid(63)]);
  assert.deepEqual([...changedItems([], null)], []);
});

test("each change stands with the call that made it", () => {
  const [mine, loose] = [diff({ tool_call_id: "a" }), diff()];
  const calls = [called("a"), called("b")];
  const { calls: shown, others } = changesByCall({
    tool_calls: calls,
    diffs: [loose, mine],
  });
  assert.deepEqual(
    shown.map(({ diffs }) => diffs),
    [[mine], []],
  );
  assert.deepEqual(others, [loose]);
});

test("a call is told in one line: what it was for, and what came of it", () => {
  const main = (args) => mainArgument(called("a", { arguments: args }));
  assert.equal(main({ kind: "agents", name: " Critic " }), "Critic");
  assert.equal(main({ kind: "agents" }), "agents");
  assert.equal(main({ limit: 3 }), null);

  assert.deepEqual(resultLine("\n Saved.\nMore"), { text: "Saved." });
  assert.deepEqual(resultLine([1, 2, 3]), { count: 3 });
  assert.deepEqual(resultLine({ message: "Not found" }), {
    text: "Not found",
  });
  assert.deepEqual(resultLine({ agents: [1, 2], total: 2 }), { count: 2 });
  assert.equal(resultLine({ agents: [], models: [] }), null);
  assert.equal(resultLine(null), null);
  assert.equal(resultLine(""), null);
});

test("a change is shown with its surroundings, and the rest is counted", () => {
  const lines = Array.from({ length: 12 }, (_, index) => `line ${index + 1}`);
  const changed = [...lines];
  changed[5] = "another line";
  const shown = diffLines(lines.join("\n"), changed.join("\n"));
  assert.deepEqual(shown, [
    { kind: "skipped", count: 3 },
    { kind: "same", text: "line 4" },
    { kind: "same", text: "line 5" },
    { kind: "removed", text: "line 6" },
    { kind: "added", text: "another line" },
    { kind: "same", text: "line 7" },
    { kind: "same", text: "line 8" },
    { kind: "skipped", count: 4 },
  ]);
  assert.deepEqual(diffLines(null, "a\nb"), [
    { kind: "added", text: "a" },
    { kind: "added", text: "b" },
  ]);
  assert.deepEqual(diffLines("a", null), [{ kind: "removed", text: "a" }]);
  assert.deepEqual(diffLines("a\nx\nb", "a\nb"), [
    { kind: "same", text: "a" },
    { kind: "removed", text: "x" },
    { kind: "same", text: "b" },
  ]);
  // Two long texts with nothing in common do not hold up the page.
  const long = (word) =>
    Array.from({ length: 3000 }, (_, index) => `${word} ${index}`).join("\n");
  const started = performance.now();
  assert.equal(diffLines(long("a"), long("b")).length, 6000);
  assert.ok(performance.now() - started < 1000);
});

test("amounts in a change are credits, whatever unit the server counts", () => {
  const field = "monthly_budget_nanocredits";
  assert.deepEqual(
    readableField({ field, before: null, after: "2500000000" }, "en-US"),
    { field: "monthly_budget", before: null, after: "2.50" },
  );
  const other = { field: "name", before: "1", after: "2" };
  assert.equal(readableField(other, "en-US"), other);
});

test("code keeps every character that it had when it is coloured", () => {
  const lines = [
    'const total = 12; // "two"',
    "  * a comment that goes on",
    "return `a ${b} \\` c` + 'it\\'s';",
    '{"schema": {"type": "object"}}',
    "",
  ];
  for (const line of lines)
    assert.equal(
      codeTokens(line)
        .map(({ text }) => text)
        .join(""),
      line,
    );
  assert.deepEqual(
    codeTokens(lines[0]).filter(({ kind }) => kind !== "plain"),
    [
      { kind: "keyword", text: "const" },
      { kind: "number", text: "12" },
      { kind: "comment", text: '// "two"' },
    ],
  );
  const script = diff({ target_kind: "script" });
  assert.equal(isCode(script, "source_code"), true);
  assert.equal(isCode(script, "description"), false);
  assert.equal(isCode(diff(), "source_code"), false);
});

test("a changed item is found where the Registry lists its kind", () => {
  assert.equal(registryKindOf("agent"), "agents");
  assert.equal(registryKindOf("connection"), "connections");
  for (const kind of ["workspace", "budget", "invitation"])
    assert.equal(registryKindOf(kind), null);
});
