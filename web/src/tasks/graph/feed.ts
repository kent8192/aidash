import {
  isEventStream,
  readEvents,
  type StreamEvent,
} from "../../api/event-stream.ts";
import type {
  Message,
  RunActivityItem,
  TaskStreamState,
  TaskNoticeItem,
  TaskTimeline,
} from "../../api/types.ts";
import { isNotice, mergeNotices } from "../notices.ts";
import { isJsonObject, parseJson } from "../../json.ts";

/** What the stream of a Task tells, one thing at a time. */
export type News =
  | { event: "notice"; data: TaskNoticeItem }
  | { event: "message"; data: Message }
  | { event: "activity"; data: RunActivityItem }
  | { event: "state"; data: TaskStreamState };

const events = [
  "message",
  "activity",
  "state",
] as const satisfies readonly News["event"][];

/** One event of the stream; `null` for one that this version does not know. */
export const newsOf = ({ event, data }: StreamEvent): News | null => {
  const value = parseJson(data);
  if (event === "notice")
    return isNotice(value) ? { event, data: value } : null;
  return events.some((known) => known === event) && isJsonObject(value)
    ? // The fields are the server's word, as in every other answer of its API.
      ({ event, data: value } as unknown as News)
    : null;
};

/** Whether something changed that the stream itself does not carry. */
export const asksToRead = ({ event, data }: News): boolean => {
  switch (event) {
    case "notice":
    case "state":
      return true;
    case "activity":
      return (
        data.activity_kind === "coordination_call" ||
        data.activity_kind === "notice_delivered"
      );
    case "message":
      return (
        !!data.recipient_run_ids?.length ||
        !!data.reply_to_id ||
        data.priority === "urgent" ||
        data.board_kind === "claim" ||
        data.board_kind === "candidate_submitted" ||
        data.board_kind === "judge_defect" ||
        data.board_kind === "goal_revised"
      );
  }
};

/** What the stream told since the timeline was read. */
type Fresh = {
  notices?: TaskNoticeItem[];
  messages: Message[];
  activities: RunActivityItem[];
};
export const nothingFresh: Fresh = { messages: [], activities: [] };

/** Keeps the news, and forgets those that the timeline has by now. */
export const keepNews = (
  fresh: Fresh,
  news: readonly News[],
  timeline: TaskTimeline | undefined,
): Fresh => {
  const incoming = news.flatMap((item) =>
    item.event === "notice" ? [item.data] : [],
  );
  const readNotices = new Map(
    mergeNotices(timeline?.task?.notices, timeline?.notices).map((row) => [
      row.id,
      row,
    ]),
  );
  const notices = mergeNotices(fresh.notices, incoming).filter((row) => {
    const known = readNotices.get(row.id);
    return (
      !known ||
      (row.presented_at && !known.presented_at) ||
      (row.delivery_state === "presented" &&
        known.delivery_state === "pending") ||
      (row.interrupted_at && !known.interrupted_at) ||
      (row.delivery_state === "downgraded" &&
        known.delivery_state !== "downgraded")
    );
  });
  const updates = notices.length ? { notices } : {};
  const messages = [...fresh.messages];
  const activities = [...fresh.activities];
  for (const { event, data } of news) {
    if (event === "message") messages.push(data);
    if (event === "activity") activities.push(data);
  }
  if (!timeline) return { messages, activities, ...updates };
  const known = new Set(timeline.messages.map(({ id }) => id));
  const rows = new Map(timeline.activities.map((row) => [row.id, row]));
  return {
    ...updates,
    messages: messages.filter(({ id }) => !known.has(id)),
    activities: activities.filter((row) => {
      const read = rows.get(row.id);
      return !read || isNewer(row, read);
    }),
  };
};
/** A row changes once: when what it tells about is over. */
const isNewer = (row: RunActivityItem, other: RunActivityItem): boolean =>
  other.finished_at === null && row.finished_at !== null;

/** The timeline together with what happened since it was read. */
export const withNews = (
  timeline: TaskTimeline,
  fresh: Fresh,
): TaskTimeline => {
  if (
    !fresh.notices?.length &&
    fresh.messages.length + fresh.activities.length === 0
  )
    return timeline;
  const messages = new Map(timeline.messages.map((entry) => [entry.id, entry]));
  for (const message of fresh.messages) messages.set(message.id, message);
  const activities = new Map(timeline.activities.map((row) => [row.id, row]));
  for (const row of fresh.activities) {
    const read = activities.get(row.id);
    if (!read || isNewer(row, read)) activities.set(row.id, row);
  }
  return {
    ...timeline,
    ...(fresh.notices?.length && {
      notices: mergeNotices(timeline.notices, fresh.notices),
    }),
    messages: [...messages.values()],
    activities: [...activities.values()],
  };
};

const FIRST_PAUSE_MS = 1_000;
const LONGEST_PAUSE_MS = 15_000;
/** A stream that held this long was fine, whatever ended it. */
const HELD_MS = 10_000;

/**
 * Listens for as long as `signal` allows. A stream that ends is opened again
 * where it ended; one that keeps ending is asked for less and less often.
 */
export const follow = async ({
  connect,
  hear,
  connected,
  signal,
}: {
  connect: (cursor: string | null) => Promise<Response>;
  hear: (event: StreamEvent) => void;
  /** Whether the stream can be relied on. */
  connected: (yes: boolean) => void;
  signal: AbortSignal;
}): Promise<void> => {
  let cursor: string | null = null;
  let pause = FIRST_PAUSE_MS;
  while (!signal.aborted) {
    const start = Date.now();
    let whole = false;
    try {
      const response = await connect(cursor);
      if (response.ok && isEventStream(response)) {
        connected(true);
        for await (const event of readEvents(response)) {
          cursor = event.id ?? cursor;
          hear(event);
        }
        whole = true;
      } else await response.body?.cancel();
    } catch {
      // It broke off. The next attempt goes on from the last event.
    }
    if (signal.aborted) return;
    connected(whole);
    if (Date.now() - start > HELD_MS) pause = FIRST_PAUSE_MS;
    await sleep(pause, signal);
    pause = Math.min(LONGEST_PAUSE_MS, pause * 2);
  }
};
const sleep = (milliseconds: number, signal: AbortSignal): Promise<void> => {
  return new Promise((wake) => {
    const done = () => {
      clearTimeout(timer);
      signal.removeEventListener("abort", done);
      wake();
    };
    const timer = setTimeout(done, milliseconds);
    signal.addEventListener("abort", done);
  });
};
