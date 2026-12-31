import assert from "node:assert/strict";
import { test } from "node:test";
import {
  countKinds,
  hasNewerVersion,
  shownMessages,
} from "../../src/tasks/board-model.ts";
import {
  activeMentionQuery,
  completeMention,
  composeMessage,
  encodeConversationMessage,
  mentionCandidates,
  showMentions,
  threadWith,
  unpostedRequest,
  unsent,
  withoutHandle,
} from "../../src/tasks/conversation-model.ts";
import {
  detail,
  firstRun,
  goal,
  message,
  owner,
  secondRun,
  thirdRun,
  uuid,
} from "../../tests/workspace-data.ts";

test("the Board is a part of the conversation, in the same order", () => {
  const said = message();
  const defect = message({ id: uuid(101), board_kind: "judge_defect" });
  const plan = message({ id: uuid(102), board_kind: "announcement" });
  const found = message({ id: uuid(103), board_kind: "finding" });
  const more = message({ id: uuid(104), board_kind: "finding" });
  const all = [said, defect, plan, found, more];
  assert.deepEqual(shownMessages(all, "all"), all);
  assert.deepEqual(shownMessages(all, "board"), [defect, plan, found, more]);
  assert.deepEqual(shownMessages(all, "finding"), [found, more]);
  assert.deepEqual(shownMessages(all, "question"), []);
  // Kinds nobody used offer nothing to look at; the others keep one order.
  assert.deepEqual(countKinds(all), [
    { kind: "announcement", count: 1 },
    { kind: "finding", count: 2 },
    { kind: "judge_defect", count: 1 },
  ]);
  assert.deepEqual(countKinds([said]), []);
});

test("a newer Artifact version is a hint; the entry keeps its own", () => {
  const cited = { artifact_id: uuid(500), version: 1, name: "comparison.md" };
  assert.equal(hasNewerVersion({ ...cited, newest_version: 2 }), true);
  assert.equal(hasNewerVersion({ ...cited, newest_version: 1 }), false);
});

test("a person reaches all Runs, one Run, or the author of a Message", () => {
  const send = (audience) => composeMessage("  Check table 2. ", audience);
  assert.deepEqual(send({ to: "everyone" }), {
    body: "Check table 2.",
    board_kind: "announcement",
  });
  assert.deepEqual(send({ to: "question" }), {
    body: "Check table 2.",
    board_kind: "question",
  });
  assert.deepEqual(send({ to: "run", run: firstRun }), {
    body: `@${firstRun} Check table 2.`,
  });
  assert.deepEqual(send({ to: "author", message: uuid(100) }), {
    body: "Check table 2.",
    reply_to_id: uuid(100),
  });
});

test("mentions read as names, and an unknown one stays as written", () => {
  const nameOf = (id) => (id === firstRun ? "Reader 1" : null);
  assert.equal(
    showMentions(`@${firstRun.toUpperCase()} and @${uuid(9)}`, nameOf),
    `@Reader 1 and @${uuid(9)}`,
  );
});

test("the first request is shown once, posted or not", () => {
  const first = goal();
  const posted = message({
    board_kind: "goal_revised",
    created_at: first.created_at,
  });
  assert.equal(unpostedRequest(detail({ goals: [first] }), []), first);
  assert.equal(unpostedRequest(detail({ goals: [first] }), [posted]), null);
});

/** The query at `|`, or `null`. */
const queryAt = (marked) => {
  const caret = marked.indexOf("|");
  return activeMentionQuery(marked.replace("|", ""), caret)?.query ?? null;
};

test("a name is being typed from an @ that begins a word to the caret", () => {
  assert.deepEqual(activeMentionQuery("Ask @Rea now", 8), {
    start: 4,
    end: 8,
    query: "Rea",
  });
  for (const [marked, query] of [
    ["@|", ""],
    ["@Reader |", "Reader "],
    ["@Corpus MCP Pe|", "Corpus MCP Pe"],
    ["(@Cri|", "Cri"],
    ["[@Cri|", "Cri"],
    ["「@Cri|", "Cri"],
    ["（@Cri|", "Cri"],
    ["表は、@Cri|", "Cri"],
    ["a,@Cri|", "Cri"],
    ["one\n@Cri|", "Cri"],
    ["@Critic and @Re|", "Re"],
    ["＠質|", "質"],
    // An address, a new line and a lone sign name nobody.
    ["ren@critic|", null],
    ["@Critic\n|", null],
    ["at 5 @ |", null],
    ["|@Critic", null],
    ["\n|", null],
    ["|", null],
    [`@${"x".repeat(41)}|`, null],
  ])
    assert.equal(queryAt(marked), query, marked);
});

const crew = [
  { id: firstRun, name: "Reader 1", active: true },
  { id: uuid(20), name: "Reader 10", active: true },
  { id: secondRun, name: "Old Reader", active: false },
  { id: thirdRun, name: "Critic", active: true },
];
const english = { question: "question", everyone: "everyone" };
const japanese = { question: "質問", everyone: "全員" };
const offered = (query, special = english, runs = crew) =>
  mentionCandidates(query, runs, special).map(({ name }) => name);

test("the list narrows with each letter, the likeliest name first", () => {
  assert.deepEqual(offered(""), [
    "Reader 1",
    "Reader 10",
    "Critic",
    "question",
    "everyone",
    "Old Reader",
  ]);
  assert.deepEqual(offered("read"), ["Reader 1", "Reader 10", "Old Reader"]);
  assert.deepEqual(offered("Reader "), ["Reader 1", "Reader 10"]);
  assert.deepEqual(offered("ＣＲＩ"), ["Critic"]);
  // A whole name and the space after it lead no further.
  assert.deepEqual(offered("Critic "), []);
  assert.deepEqual(offered("Critic check"), []);
  // Both languages find a handle, which is written in the person's own.
  for (const query of ["q", "質"]) {
    assert.deepEqual(offered(query), ["question"]);
    assert.deepEqual(offered(query, japanese), ["質問"]);
  }
  for (const query of ["ev", "全"])
    assert.deepEqual(offered(query, japanese), ["全員"]);
  assert.deepEqual(offered("q", null), []);
  // A name that begins so comes first, also when its Run has ended.
  assert.deepEqual(
    offered("re", null, [
      { id: firstRun, name: "Corpus Reader", active: true },
      { id: secondRun, name: "Reader", active: false },
    ]),
    ["Reader", "Corpus Reader"],
  );
});

test("a picked name replaces what was typed of it", () => {
  const pick = (text, caret, name) =>
    completeMention(text, activeMentionQuery(text, caret), name);
  assert.deepEqual(pick("@Rea", 4, "Reader 1"), {
    text: "@Reader 1 ",
    caret: 10,
  });
  assert.deepEqual(pick("Ask ＠cr about it", 7, "Critic"), {
    text: "Ask @Critic about it",
    caret: 12,
  });
});

test("names become ids, and the words around them stay", () => {
  const encode = (raw, given = {}) =>
    encodeConversationMessage(raw, crew, given);
  const tenth = uuid(20);
  for (const [raw, body] of [
    ["@Critic Check table 2.", `@${thirdRun} Check table 2.`],
    ["@Reader 1 go", `@${firstRun} go`],
    ["@Reader 10 go", `@${tenth} go`],
    [
      "@Reader 1, @Reader 10 and @Critic: go",
      `@${firstRun}, @${tenth} and @${thirdRun}: go`,
    ],
    ["「@Critic」、@Reader 1", `「@${thirdRun}」、@${firstRun}`],
    ["ask @critic", `ask @${thirdRun}`],
    ["＠Critic 見て", `@${thirdRun} 見て`],
    [`@${firstRun} go`, `@${firstRun} go`],
    ["@Old Reader why?", `@${secondRun} why?`],
  ])
    assert.deepEqual(encode(raw), { body }, raw);
  // Part of a longer word is no name; without one, the Board hears of it.
  for (const body of ["@Critics go", "ren@Critic.example", "@Reader 11"])
    assert.deepEqual(encode(body), { body, board_kind: "announcement" });
  // A Run called like the beginning of an id does not break that id.
  assert.deepEqual(
    encodeConversationMessage(
      `@${firstRun} go`,
      [...crew, { id: uuid(21), name: firstRun.slice(0, 8) }],
      {},
    ),
    { body: `@${firstRun} go` },
  );
  // The sign of a pattern in a name is a letter like any other.
  assert.deepEqual(
    encodeConversationMessage(
      "@C++ (a.b) go",
      [{ id: firstRun, name: "C++ (a.b)" }],
      {},
    ),
    { body: `@${firstRun} go` },
  );
});

test("a question and an announcement can be asked for by name", () => {
  const encode = (raw, given = {}) =>
    encodeConversationMessage(raw, crew, given);
  const asked = { body: "Which is newest?", board_kind: "question" };
  assert.deepEqual(encode("@question Which is newest?"), asked);
  assert.deepEqual(encode("@質問　Which is newest?"), asked);
  assert.deepEqual(encode("Which is newest? @Question"), asked);
  assert.deepEqual(encode("Which @question is newest?"), asked);
  assert.deepEqual(encode("Which is newest?", { asQuestion: true }), asked);
  assert.deepEqual(encode("@question @Critic why?"), {
    body: `@${thirdRun} why?`,
    board_kind: "question",
  });
  for (const raw of ["@everyone Lunch.", "@全員 Lunch.", "Lunch."])
    assert.deepEqual(encode(raw), {
      body: "Lunch.",
      board_kind: "announcement",
    });
  assert.deepEqual(encode("@everyone see @Critic"), {
    body: `see @${thirdRun}`,
    board_kind: "announcement",
  });
  // Lines stay lines, and a longer word is no handle.
  assert.equal(encode("@question\nOne\nTwo").body, "One\nTwo");
  assert.deepEqual(encode("@questions"), {
    body: "@questions",
    board_kind: "announcement",
  });
  assert.equal(encode("@everyone ").body, "");
  assert.equal(withoutHandle("@質問 なぜ", "question"), "なぜ");
  // A reply goes to its author, whatever else it says.
  assert.deepEqual(
    encode("@Critic is right.", { replyTo: message(), asQuestion: true }),
    { body: `@${thirdRun} is right.`, reply_to_id: uuid(100) },
  );
});

test("the thread with a Run holds its words, its mentions and the replies", () => {
  const say = (id, given) => message({ id: uuid(id), from: owner, ...given });
  const all = [
    say(1, { body: "For everyone" }),
    say(2, { body: `@${thirdRun.toUpperCase()} look` }),
    say(3, { from: thirdRun, body: "Looking" }),
    say(4, { reply_to_id: uuid(3) }),
    say(5, { from: firstRun, reply_to_id: uuid(4) }),
    say(6, { reply_to_id: uuid(1) }),
    say(7, { from: firstRun, body: `@${secondRun} hello` }),
  ];
  assert.deepEqual(
    threadWith(thirdRun, all).map(({ id }) => id),
    [2, 3, 4, 5].map(uuid),
  );
});

test("what was typed while a Message was on its way stays", () => {
  assert.equal(unsent("One", "One"), "");
  assert.equal(unsent("One two", "One"), " two");
  assert.equal(unsent("Else", "One"), "Else");
});
