// @vitest-environment node
import { expect, test } from "vitest";
import {
  activity,
  detail,
  firstRun,
  secondRun,
  thirdRun,
  message,
  minutes,
  owner,
  run,
  uuid,
} from "../../../tests/workspace-data";
import type { PeerWaitRegistration, TaskNoticeItem } from "../../api/types";
import { castOf, lastOn } from "./cast";
import {
  asksToRead,
  keepNews,
  newsOf,
  nothingFresh,
  withNews,
  type News,
} from "./feed";
import { rowsOf } from "./lanes";
import { runAt } from "./moment";
import { opening, playbackAfter, momentOf } from "./playback";
import { tell, type Records } from "./story";
import { threadOf } from "./thread";

const at = (offset: number) => Date.parse(minutes(offset));
const records = (given: Partial<Records> = {}): Records => ({
  task: detail({
    runs: [run(), run({ id: secondRun }), run({ id: thirdRun })],
  }),
  approvals: [],
  claims: [],
  artifacts: [],
  judgments: [],
  candidates: [],
  messages: [],
  activities: [],
  ...given,
});
const wire = (news: News) => {
  const parsed = newsOf({
    id: null,
    event: news.event,
    data: JSON.stringify(news.data),
  });
  if (!parsed) throw new Error("Event was not read");
  return parsed;
};

test("a reply and a directed question reach distinct Runs once, live and in replay", () => {
  const original = message({ from: firstRun });
  const question = message({
    id: uuid(101),
    from: owner,
    board_kind: "question",
    recipient_run_ids: [secondRun, firstRun, secondRun],
    reply_to_id: original.id,
    created_at: minutes(-24),
  });
  const reply = message({
    id: uuid(102),
    from: thirdRun,
    reply_to_id: original.id,
    recipient_run_ids: [secondRun],
    created_at: minutes(-23),
  });
  const quoted = message({
    id: uuid(103),
    from: owner,
    body: `“@${thirdRun}”`,
    created_at: minutes(-22),
  });
  const base = records({ messages: [original] });
  const fresh = keepNews(
    nothingFresh,
    [quoted, question, reply, question].map((data) =>
      wire({ event: "message", data }),
    ),
    base,
  );
  const story = tell({ ...withNews(base, fresh), approvals: [] });
  expect(story.events).toEqual(
    tell(records({ messages: [original, question, reply, quoted] })).events,
  );
  const edges = story.events.filter(
    (event) => event.verb === "posted" && event.to !== "task",
  );
  expect(edges.map((event) => [event.from, event.to])).toEqual([
    [owner, secondRun],
    [owner, firstRun],
    [thirdRun, secondRun],
    [thirdRun, firstRun],
  ]);
  expect(new Set(edges.map((event) => event.id)).size).toBe(4);
  const directed = castOf(story).links.filter(
    (link) =>
      link.from === owner && link.layer === "board" && link.to !== "task",
  );
  expect(directed).toHaveLength(2);
  for (const link of directed) {
    expect(lastOn(link, at(-25))).toBeUndefined();
    expect(lastOn(link, at(-24))?.verb).toBe("posted");
  }
  expect(
    threadOf(story.runs[2], story, at(0)).filter((e) => e.of === "message"),
  ).toHaveLength(1);
});

const wait: PeerWaitRegistration = {
  any_of: [
    { kind: "message_from", run_id: secondRun },
    { kind: "artifact", artifact_id: uuid(300), minimum_version: 2 },
  ],
  registered_at: minutes(-21),
  registered_at_task_seq: 9,
  deadline_at: minutes(-16),
  impossible: [],
};
test("a Peer Wait occupies its actual interval and retains its dependencies after resumption", () => {
  const base = records({
    task: detail({
      runs: [
        run({
          wait_reason: "peer",
          wait_detail: "peer_wait",
          phase: "waiting_for_operation",
          peer_wait: wait,
        }),
        run({ id: secondRun }),
      ],
    }),
  });
  const live = tell(base);
  const edge = live.events.find((event) => event.verb === "peer_wait");
  expect(edge).toMatchObject({
    from: firstRun,
    to: secondRun,
    registration: wait,
    at: at(-21),
  });
  expect(runAt(live.runs[0], at(-22))).toEqual({ state: "between" });
  expect(runAt(live.runs[0], at(-20))).toEqual({
    state: "waiting",
    reason: "peer",
    since: at(-21),
  });
  const finished = wire({
    event: "activity",
    data: activity({
      label: "peer_wait",
      activity_kind: "coordination_call",
      started_at: minutes(-21),
      payload: { peer_wait: wait, resolved_at: minutes(-18) },
    }),
  });
  expect(asksToRead(finished)).toBe(true);
  const read = records();
  const story = tell({
    ...withNews(read, keepNews(nothingFresh, [finished], read)),
    approvals: [],
  });
  expect(story.runs[0].waits).toEqual([
    { reason: "peer", peer: wait, from: at(-21), until: at(-18) },
  ]);
  expect(runAt(story.runs[0], at(-19)).state).toBe("waiting");
  expect(runAt(story.runs[0], at(-18)).state).toBe("between");
  expect(rowsOf(story).find((row) => row.id === firstRun)).toMatchObject({
    events: [{ verb: "peer_wait" }],
  });
});

const pending: TaskNoticeItem = {
  id: uuid(900),
  message_id: uuid(100),
  run_id: firstRun,
  kind: "mention",
  priority: "urgent",
  delivery_state: "pending",
  created_at: minutes(-12),
  presented_at: null,
};
test("a Notice can interrupt before presentation and survives late snapshots and repeated SSE", () => {
  const base = records({ task: detail({ notices: [pending] }) });
  const interrupted = { ...pending, interrupted_at: minutes(-11) };
  const delivered = activity({
    activity_kind: "notice_delivered",
    started_at: minutes(-10),
    payload: { notice_id: pending.id, message_id: pending.message_id },
  });
  const updates = [
    wire({ event: "notice", data: interrupted }),
    wire({ event: "activity", data: delivered }),
    wire({ event: "notice", data: pending }),
  ];
  const fresh = keepNews(nothingFresh, [...updates, ...updates], base);
  const live = tell({ ...withNews(base, fresh), approvals: [] });
  const later = records({
    task: detail(),
    notices: [
      {
        ...interrupted,
        delivery_state: "presented",
        presented_at: minutes(-10),
      },
    ],
    activities: [delivered],
  });
  const story = tell(later);
  expect(live.events).toEqual(story.events);
  expect(keepNews(fresh, [], later)).toEqual(nothingFresh);
  const reel = {
    from: story.from,
    until: at(0),
    open: true,
    quietUntil: () => null,
  };
  const replay = (minute: number) => {
    const now = momentOf(
      playbackAfter(opening(reel), { do: "seek", at: at(minute) }, reel),
      reel,
    );
    return story.events.filter((e) => e.at <= now && "notice" in e);
  };
  expect(replay(-13)).toHaveLength(0);
  expect(replay(-12)).toMatchObject([
    {
      outcome: "pending",
      notice: {
        message_id: uuid(100),
        presented_at: null,
        interrupted_at: null,
      },
    },
  ]);
  expect(replay(-11).at(-1)).toMatchObject({
    verb: "interrupted",
    notice: { presented_at: null },
  });
  expect(replay(-10).map((e) => e.verb)).toEqual([
    "noticed",
    "interrupted",
    "noticed",
  ]);
  expect(replay(-10).at(-1)).toMatchObject({ outcome: "presented" });
  expect(rowsOf(story).find((row) => row.id === firstRun)).toMatchObject({
    events: replay(-10),
  });
});

test("a downgrade stays recorded after presentation, including when only the activity survives", () => {
  const down = activity({
    activity_kind: "notice_delivered",
    started_at: minutes(-9),
    payload: {
      notice_id: pending.id,
      message_id: uuid(100),
      priority: "high",
      delivery_state: "downgraded",
      created_at: pending.created_at,
    },
  });
  const story = tell(records({ activities: [down] }));
  expect(story.events.filter((e) => "notice" in e)).toMatchObject([
    {
      outcome: "downgraded",
      at: at(-12),
      notice: { priority: "high", presented_at: null },
    },
    {
      outcome: "presented",
      at: at(-9),
      notice: { delivery_state: "downgraded", message_id: uuid(100) },
    },
  ]);
  expect(
    newsOf({
      id: null,
      event: "notice",
      data: JSON.stringify({ ...pending, priority: "interrupt" }),
    }),
  ).toBeNull();
});
