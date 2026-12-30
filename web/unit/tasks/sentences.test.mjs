import assert from "node:assert/strict";
import { test } from "node:test";
import { patchLines } from "../../src/tasks/graph/patch.ts";
import { sentenceOf } from "../../src/tasks/graph/sentences.ts";
import {
  factsOf,
  opensUp,
  payloadOf,
  targetOf,
} from "../../src/tasks/graph/step-facts.ts";
import { tell } from "../../src/tasks/graph/story.ts";
import { threadOf } from "../../src/tasks/graph/thread.ts";
import { readActivity } from "../../src/tasks/graph/turns.ts";
import {
  activity,
  detail,
  message,
  minutes,
  run,
  secondRun,
  uuid,
} from "../../tests/workspace-data.ts";

const names = {
  artifact: (id) => (id === uuid(500) ? "comparison.md" : null),
  file: (id) => (id === uuid(600) ? "notes.txt" : null),
  run: (id) => (id === secondRun ? "Reader 2" : null),
  agent: (id) => (id === uuid(50) ? "Reader" : null),
};
/** A step as it comes out of a Run's log. */
const stepOf = (label, payload = {}, given = {}) =>
  readActivity([activity({ label, payload, ...given })], null).steps[0];
const say = (step, locale, options) =>
  sentenceOf(step, { locale, names, ...options });
const both = (step, options) =>
  ["en-US", "ja-JP"].map((locale) => say(step, locale, options).text);

test("a command is told by its purpose, or else by its first line", () => {
  const purpose = { description: "Run tests", command_preview: "npm test" };
  const command = { command_preview: "cargo test" };
  for (const label of ["shell", "Bash", "exec_command", "run_command"]) {
    assert.deepEqual(both(stepOf(label, command)), [
      "Ran cargo test",
      "cargo test を実行した",
    ]);
    assert.equal(say(stepOf(label, purpose), "en-US").text, "Ran tests");
  }
  assert.equal(
    say(stepOf("shell", { description: "テストを実行する" }), "ja-JP").text,
    "テストを実行した",
  );
  // Words in another language are quoted, so that they read as one thing.
  assert.equal(
    say(stepOf("shell", purpose), "ja-JP").text,
    "「Run tests」を実行した",
  );
  // An External Agent's own title says less than what kind of tool it was.
  const execute = { kind: "execute", ...command };
  assert.deepEqual(both(stepOf("Terminal session", execute)), [
    "Ran cargo test",
    "cargo test を実行した",
  ]);
  assert.equal(say(stepOf("shell", command), "en-US").weight, "main");
  // Its first word can be the name of a tool that it does not use.
  for (const payload of [{ kind: "execute" }, { tool_name: "Bash" }])
    assert.deepEqual(both(stepOf("grep -n order src", payload)), [
      "Ran grep -n order src",
      "grep -n order src を実行した",
    ]);
});

test("a command that failed says so, with its exit code", () => {
  const failed = stepOf(
    "shell",
    { description: "Run tests", exit_code: 1 },
    { status: "failed" },
  );
  assert.deepEqual(say(failed, "en-US"), {
    text: "Ran tests: failed (exit code 1)",
    weight: "main",
    failed: true,
  });
  const japanese = stepOf(
    "Bash",
    { description: "テストを実行", exit_code: 1 },
    { status: "failed" },
  );
  assert.equal(
    say(japanese, "ja-JP").text,
    "テストを実行した：失敗（終了コード 1）",
  );
  // The code alone is enough, whatever the harness made of it.
  const quiet = stepOf(
    "Bash",
    { command_preview: "false", exit_code: 2 },
    { status: "completed" },
  );
  assert.equal(say(quiet, "en-US").failed, true);
  assert.equal(say(quiet, "en-US").text, "Ran false: failed (exit code 2)");
  const refused = stepOf(
    "Bash",
    { command_preview: "rm -rf /" },
    { status: "rejected" },
  );
  assert.deepEqual(both(refused), [
    "Ran rm -rf /: rejected",
    "rm -rf / を実行した：却下",
  ]);
  const fine = { command_preview: "true", exit_code: 0 };
  assert.equal(say(stepOf("Bash", fine), "en-US").text, "Ran true");
});

test("an older row of a command says that nothing was recorded", () => {
  assert.deepEqual(both(stepOf("shell", { tool_call_id: "1" })), [
    "Ran command (not recorded)",
    "コマンドを実行した（記録なし）",
  ]);
  assert.equal(opensUp(stepOf("shell", { tool_call_id: "1" })), false);
  // Something was recorded, though not the command itself.
  assert.deepEqual(both(stepOf("shell", { has_content: true })), [
    "Ran a command",
    "コマンドを実行した",
  ]);
});

test("a change of a file names it and counts its lines", () => {
  const counts = { added_lines: 12, removed_lines: 3 };
  const edited = { path: "src/runtime.rs", ...counts };
  for (const step of [
    stepOf("apply_patch", edited),
    stepOf("Edit", edited),
    stepOf("Changes the runtime", { kind: "edit", ...edited }),
  ])
    assert.deepEqual(both(step), [
      "Edited src/runtime.rs (+12/−3)",
      "src/runtime.rs を編集した（+12/−3）",
    ]);
  assert.deepEqual(both(stepOf("file_remove", { file_id: uuid(600) })), [
    "Deleted notes.txt",
    "notes.txt を削除した",
  ]);
  assert.equal(
    say(stepOf("rm", { kind: "delete", path: "a.md" }), "en-US").text,
    "Deleted a.md",
  );
});

test("what is shared goes by its name, and never by its id", () => {
  for (const [label, payload, english, japanese] of [
    [
      "work_claim",
      { resource_kind: "paper", resource_key: "paper-2.pdf" },
      "Claimed paper paper-2.pdf",
      "paper paper-2.pdf の作業ロックを取得した",
    ],
    [
      "artifact_publish",
      { artifact_id: uuid(500), version: 2 },
      "Published comparison.md v2",
      "comparison.md v2 を公開した",
    ],
    [
      "message_post",
      { target_run_id: secondRun },
      "Posted a message to Reader 2",
      "Reader 2 にメッセージを投稿した",
    ],
    [
      "help_request",
      { agent_id: uuid(50) },
      "Asked for help from Reader",
      "Reader に協力を依頼した",
    ],
    ["human_request", {}, "Asked the Requester a question", "依頼者に質問した"],
    ["retire", {}, "Left the Task", "タスクから離脱した"],
  ]) {
    const step = stepOf(label, payload);
    assert.deepEqual(both(step), [english, japanese], label);
    assert.equal(say(step, "en-US").weight, "main", label);
  }
  // Nobody knows these, so the sentence does without them.
  for (const [label, payload] of [
    ["artifact_publish", { artifact_id: uuid(999) }],
    ["message_post", { target_run_id: uuid(999) }],
    ["help_request", { agent_id: uuid(999) }],
    ["file_read", { file_id: uuid(999) }],
  ])
    for (const text of both(stepOf(label, payload)))
      assert.doesNotMatch(text, /0{4}/, label);
});

test("of the Memory only the number of notes is told", () => {
  const lookup = (note_count, more = {}) =>
    stepOf("memory_lookup", {
      query: "salary of Ren",
      note_count,
      has_content: true,
      ...more,
    });
  assert.deepEqual(both(lookup(3)), [
    "Looked up 3 Memory notes",
    "3件のメモリを参照した",
  ]);
  assert.deepEqual(both(lookup(0)), [
    "Looked up 0 Memory notes",
    "0件のメモリを参照した",
  ]);
  assert.equal(say(lookup(1), "en-US").text, "Looked up 1 Memory note");
  const leaky = lookup(3, { result: { notes: ["42"] } });
  assert.equal(opensUp(leaky), false);
  assert.doesNotMatch(both(leaky).join(), /salary|42/);
  assert.equal(say(leaky, "en-US").weight, "context");
});

test("what only looks at something is told more quietly", () => {
  for (const [label, payload, english, japanese] of [
    ["Read", { path: "a.md" }, "Read a.md", "a.md を読んだ"],
    ["Read a.md", {}, "Read a.md", "a.md を読んだ"],
    [
      "file_read",
      { artifact_id: uuid(500), version: 1 },
      "Read comparison.md v1",
      "comparison.md v1 を読んだ",
    ],
    [
      "Grep",
      { kind: "search", query: "control", path: "papers" },
      "Searched papers for “control”",
      "papers で「control」を検索した",
    ],
    [
      "WebFetch",
      { url: "https://a.test" },
      "Fetched https://a.test",
      "https://a.test を取得した",
    ],
  ]) {
    const step = stepOf(label, payload);
    assert.deepEqual(both(step), [english, japanese], label);
    assert.equal(say(step, "en-US").weight, "context", label);
  }
});

test("a tool that nobody here knows is still told", () => {
  const issue = stepOf("mcp__github__create_issue", {
    tool_name: "mcp__github__create_issue",
  });
  assert.deepEqual(both(issue), [
    "Used create_issue on github",
    "github の create_issue を使った",
  ]);
  assert.equal(say(issue, "en-US").weight, "fallback");
  const failed = stepOf("levitate", {}, { status: "failed" });
  assert.deepEqual(both(failed), [
    "Used levitate: failed",
    "levitate を使った：失敗",
  ]);
  // Aidash's own tools go through an MCP server too, under several names.
  for (const prefix of [
    "mcp__aidash_coordination__",
    "mcp.aidash_coordination.",
    "aidash_coordination/",
    "mcp__aidash__",
    "aidash ",
  ])
    assert.equal(factsOf(stepOf(`${prefix}retire`)).action, "leave", prefix);
});

test("a step that goes on says what it does now", () => {
  const command = stepOf("Bash", { command_preview: "python check.py" });
  assert.deepEqual(both(command, { active: true }), [
    "Running python check.py",
    "python check.py を実行中",
  ]);
  assert.equal(say(command, "en-US", { active: true }).failed, false);
});

/** One call of an External Agent, told in rows that each know only a part. */
const callOf = (...rows) =>
  readActivity(
    rows.map(([activity_kind, status, payload], index) =>
      activity({
        id: uuid(3100 + index),
        sequence: index + 1,
        harness_kind: "claude_code",
        activity_kind,
        label: "Terminal",
        status,
        started_at: minutes(-30 + index),
        finished_at: status === "pending" ? null : minutes(-30 + index),
        payload: { toolCallId: "call-1", ...payload },
      }),
    ),
    null,
  ).steps;

test("a call that is told in several rows is one step with all its facts", () => {
  const [command, ...others] = callOf(
    ["tool_call", "pending", { kind: "execute", has_content: true }],
    [
      "tool_update",
      "failed",
      { command_preview: "npm test", exit_code: 1, has_content: false },
    ],
  );
  assert.equal(others.length, 0);
  assert.deepEqual(both(command), [
    "Ran npm test: failed (exit code 1)",
    "npm test を実行した：失敗（終了コード 1）",
  ]);
  // The texts of the whole call are kept under the row that began it.
  assert.equal(opensUp(command), true);
  assert.equal(command.id, uuid(3100));

  const [edited] = callOf(
    [
      "tool_call",
      "pending",
      { kind: "edit", path: "src/a.rs", has_content: false },
    ],
    [
      "tool_update",
      "completed",
      { added_lines: 4, removed_lines: 0, has_content: true },
    ],
  );
  assert.equal(say(edited, "en-US").text, "Edited src/a.rs (+4/−0)");
  assert.equal(opensUp(edited), true);
});

test("a call whose beginning is not known is told all the same", () => {
  const [step, ...others] = callOf([
    "tool_update",
    "rejected",
    { kind: "execute", command_preview: "rm -rf /" },
  ]);
  assert.equal(others.length, 0);
  assert.equal(say(step, "en-US").text, "Ran rm -rf /: rejected");
});

const threadWith = (rows, messages = []) => {
  const activities = rows.map(([from, label, given], index) =>
    activity({
      id: uuid(3000 + index),
      sequence: index + 1,
      label,
      started_at: minutes(from),
      ...given,
    }),
  );
  const story = tell({
    task: detail({ runs: [run()] }),
    messages,
    claims: [],
    artifacts: [],
    candidates: [],
    judgments: [],
    approvals: [],
    activities,
  });
  return threadOf(story.runs[0], story, Date.parse(minutes(0)))
    .filter(({ of }) => of === "step")
    .map(({ step, times }) => say(step, "ja-JP", { times }).text);
};

test("the same look again and again is one line with its count", () => {
  const read = (from, path = "a.md", given = {}) => [
    from,
    "file_read",
    { payload: { tool_call_id: `${from}`, path }, ...given },
  ];
  assert.deepEqual(threadWith([read(-30), read(-29), read(-28)]), [
    "a.md を読んだ（3回）",
  ]);
  assert.deepEqual(threadWith([read(-30), read(-29, "b.md"), read(-28)]), [
    "a.md を読んだ",
    "b.md を読んだ",
    "a.md を読んだ",
  ]);
  // One that failed, or that goes on, stands for itself.
  assert.deepEqual(
    threadWith([read(-30), read(-29, "a.md", { status: "failed" }), read(-28)]),
    ["a.md を読んだ", "a.md を読んだ：失敗", "a.md を読んだ"],
  );
  // What the Run said in between may be why it looked again.
  const said = message({ from: run().id, created_at: minutes(-29.5) });
  assert.equal(threadWith([read(-30), read(-29)], [said]).length, 2);
  // To do something twice is not the same as to look twice.
  const command = ["Bash", { payload: { command_preview: "date" } }];
  assert.equal(
    threadWith([
      [-30, ...command],
      [-29, ...command],
    ]).length,
    2,
  );
});

test("a payload says what a tool was about, without ids of the protocol", () => {
  const read = (label, payload) => ({
    ...payloadOf({ payload }),
    target: targetOf({ label, payload }),
  });
  assert.deepEqual(payloadOf({ payload: { toolCallId: "1" } }), {
    input: null,
    output: null,
  });
  const grep = read("Grep", {
    tool_call_id: "1",
    arguments: '{"query":"control group","path":"papers"}',
    result: { matches: 3 },
  });
  assert.equal(grep.target, "papers · control group");
  assert.deepEqual(Object.keys(grep.input), ["arguments"]);
  assert.deepEqual(grep.output, { result: { matches: 3 } });
  assert.equal(read("Read a.md", { path: "a.md" }).target, "");
  assert.equal(
    read("source_read", {
      path: "b.pdf",
      range: { unit: "page", from: 1, through: 4 },
    }).target,
    "b.pdf · page 1–4",
  );
  const entries = [
    { content: "Read", status: "completed" },
    { content: "Compare", status: "in_progress" },
  ];
  assert.equal(read("Plan", { entries }).target, "Compare");
});

test("a step opens where there is more than its line", () => {
  const facts = { path: "a.md", exit_code: 0, tool_name: "Read" };
  assert.equal(opensUp(stepOf("Read", facts)), false);
  assert.equal(opensUp(stepOf("Read", { ...facts, has_content: true })), true);
  assert.equal(opensUp(stepOf("Read", { ...facts, output: "Text" })), true);
});

test("a patch tells its lines apart, whatever they begin with", () => {
  const kinds = (patch) => patchLines(patch).map(({ kind }) => kind);
  assert.deepEqual(
    kinds("--- a/q.sql\n+++ b/q.sql\n@@ -1,2 +1,2 @@\n a\n--- old\n+++ new\n"),
    ["place", "place", "place", "same", "removed", "added"],
  );
  assert.deepEqual(kinds("-old\n+new"), ["removed", "added"]);
});
