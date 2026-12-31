import assert from "node:assert/strict";
import { test } from "node:test";
import {
  eventParser,
  isEventStream,
  readEvents,
} from "../../src/api/event-stream.ts";
import {
  asksToRead,
  follow,
  keepNews,
  newsOf,
  nothingFresh,
  withNews,
} from "../../src/tasks/graph/feed.ts";
import {
  activity,
  detail,
  message,
  minutes,
  uuid,
} from "../../tests/workspace-data.ts";

const STREAM = { headers: { "content-type": "text/event-stream" } };
/** A stream that arrives in these pieces; it stays open without `ends`. */
const streamOf = (pieces, { ends = true, onClose = () => {} } = {}) => {
  const bytes = new TextEncoder();
  let next = 0;
  return new Response(
    new ReadableStream({
      pull(controller) {
        if (next < pieces.length)
          controller.enqueue(bytes.encode(pieces[next++]));
        else if (ends) controller.close();
        else return new Promise(() => {});
      },
      cancel: onClose,
    }),
    STREAM,
  );
};
const collect = async (response) => {
  const events = [];
  for await (const event of readEvents(response)) events.push(event);
  return events;
};

test("a stream reads the same however it is cut into pieces", () => {
  const text = [
    ": current\n\n",
    'id: 7\nevent: message\ndata: {"body":"完了"}\n\n',
    "event: state\r\ndata: one\r\ndata:two\r\n\r\n",
    // Only an event with data is one, but its id counts all the same.
    "id: 8\nevent: nothing\n\n",
    "retry: 10\ndata\n\n",
  ].join("");
  const expected = [
    { id: "7", event: "message", data: '{"body":"完了"}' },
    { id: "7", event: "state", data: "one\ntwo" },
    { id: "8", event: "message", data: "" },
  ];
  assert.deepEqual(eventParser()(text), expected);
  for (let cut = 1; cut < text.length; cut += 1) {
    const parse = eventParser();
    assert.deepEqual(
      [...parse(text.slice(0, cut)), ...parse(text.slice(cut))],
      expected,
      `cut at ${cut}`,
    );
  }
  const parse = eventParser();
  assert.deepEqual([...text].flatMap(parse), expected);
});

test("a character split between two pieces is still one", async () => {
  const bytes = new TextEncoder().encode("data: 完\n\n");
  const response = new Response(
    new ReadableStream({
      start(controller) {
        for (const byte of bytes) controller.enqueue(Uint8Array.of(byte));
        controller.close();
      },
    }),
  );
  assert.deepEqual(
    (await collect(response)).map(({ data }) => data),
    ["完"],
  );
});

test("an event that never ended is not one", async () => {
  assert.deepEqual(await collect(streamOf(["data: a\n\ndata: b"])), [
    { id: null, event: "message", data: "a" },
  ]);
  assert.deepEqual(await collect(new Response(null)), []);
});

test("who stops listening closes the connection", async () => {
  let closed = false;
  const response = streamOf(["data: a\n\n"], {
    ends: false,
    onClose: () => (closed = true),
  });
  for await (const event of readEvents(response)) {
    assert.equal(event.data, "a");
    break;
  }
  assert.equal(closed, true);
});

test("only a server that streams is read as a stream", () => {
  const type = (value) =>
    isEventStream(new Response("", { headers: { "content-type": value } }));
  assert.equal(type("text/event-stream; charset=utf-8"), true);
  assert.equal(type("application/json"), false);
});

test("news that this version does not know change nothing", () => {
  const event = (event, data) => newsOf({ id: null, event, data });
  const row = activity();
  assert.deepEqual(event("activity", JSON.stringify(row)), {
    event: "activity",
    data: row,
  });
  assert.equal(event("weather", "{}"), null);
  assert.equal(event("message", "{"), null);
  assert.equal(event("message", "3"), null);
});

test("what the stream does not carry itself is read again", () => {
  const says = (board_kind) =>
    asksToRead({ event: "message", data: message({ board_kind }) });
  const does = (activity_kind) =>
    asksToRead({ event: "activity", data: activity({ activity_kind }) });
  assert.equal(asksToRead({ event: "state", data: {} }), true);
  for (const kind of [
    "claim",
    "candidate_submitted",
    "judge_defect",
    "goal_revised",
  ])
    assert.equal(says(kind), true, kind);
  assert.equal(says("finding"), false);
  assert.equal(says(null), false);
  assert.equal(does("coordination_call"), true);
  assert.equal(does("dispatch_started"), false);
});

const timelineOf = (given) => ({
  task: detail(),
  messages: [],
  claims: [],
  artifacts: [],
  candidates: [],
  judgments: [],
  activities: [],
  ...given,
});

test("news stand in until the timeline has them, and never twice", () => {
  const [old, fresh] = [message(), message({ id: uuid(101) })];
  const running = activity({ status: "running", finished_at: null });
  const over = { ...running, status: "succeeded", finished_at: minutes(-1) };
  const read = timelineOf({ messages: [old], activities: [running] });
  const news = [
    { event: "message", data: old },
    { event: "message", data: fresh },
    { event: "activity", data: over },
  ];
  const kept = keepNews(nothingFresh, news, read);
  assert.deepEqual(kept, { messages: [fresh], activities: [over] });
  const shown = withNews(read, kept);
  assert.deepEqual(shown.messages, [old, fresh]);
  assert.deepEqual(shown.activities, [over]);
  // The next read has it all, so nothing has to stand in any more.
  const later = timelineOf({ messages: [old, fresh], activities: [over] });
  assert.deepEqual(keepNews(kept, [], later), nothingFresh);
  assert.equal(withNews(later, nothingFresh), later);
  // Old news cannot start something again that is over.
  const late = keepNews(
    nothingFresh,
    [{ event: "activity", data: running }],
    later,
  );
  assert.deepEqual(late.activities, []);
  assert.deepEqual(
    withNews(later, { messages: [], activities: [running] }).activities,
    [over],
  );
});

/** Lets everything run that waits for nothing but its turn. */
const settle = async () => {
  for (let turn = 0; turn < 10; turn += 1)
    await new Promise((resolve) => setImmediate(resolve));
};

test("a stream that ends goes on from the last event", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout", "Date"] });
  const leaving = new AbortController();
  /** As a browser ends the body of a request that is given up. */
  const untilLeft = new ReadableStream({
    start(controller) {
      controller.enqueue(new TextEncoder().encode("data: b\n\n"));
      leaving.signal.addEventListener("abort", () =>
        controller.error(leaving.signal.reason),
      );
    },
  });
  const answers = [
    () => streamOf(["id: 4\ndata: a\n\n"]),
    () => Promise.reject(new TypeError("offline")),
    () =>
      new Response("[]", { headers: { "content-type": "application/json" } }),
    () => new Response(untilLeft, STREAM),
  ];
  const cursors = [];
  const states = [];
  const heard = [];
  const following = follow({
    connect: async (cursor) => {
      cursors.push(cursor);
      return answers.shift()();
    },
    hear: ({ data }) => heard.push(data),
    connected: (yes) => states.push(yes),
    signal: leaving.signal,
  });
  await settle();
  assert.deepEqual([cursors, heard, states], [[null], ["a"], [true, true]]);
  // Each failure makes the next attempt wait longer.
  t.mock.timers.tick(1_000);
  await settle();
  assert.deepEqual([cursors.length, states.at(-1)], [2, false]);
  t.mock.timers.tick(1_999);
  await settle();
  assert.equal(cursors.length, 2);
  t.mock.timers.tick(1);
  await settle();
  // A server without the stream answers with a list, which tells nothing new.
  assert.deepEqual([cursors.length, states.at(-1)], [3, false]);
  t.mock.timers.tick(4_000);
  await settle();
  assert.deepEqual(cursors, [null, "4", "4", "4"]);
  assert.deepEqual([heard, states.at(-1)], [["a", "b"], true]);
  leaving.abort();
  await following;
  assert.equal(cursors.length, 4);
});

test("nobody listens any more once the screen is gone", async () => {
  const leaving = new AbortController();
  let asked = 0;
  await follow({
    connect: async () => {
      asked += 1;
      leaving.abort();
      return streamOf(["data: a\n\n"]);
    },
    hear: () => {},
    connected: () => {},
    signal: leaving.signal,
  });
  assert.equal(asked, 1);
});
