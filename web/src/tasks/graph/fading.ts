import type { Link } from "./cast.ts";
import type { Story, StoryEvent } from "./story.ts";

/** How long a line stays after what it stands for is over; `null`: for good. */
export const wireFades = {
  immediate: 0,
  s30: 30_000,
  m1: 60_000,
  m5: 5 * 60_000,
  m15: 15 * 60_000,
  keep: null,
} as const satisfies Record<string, number | null>;
export type WireFade = keyof typeof wireFades;

/**
 * When what an event began is over: `Infinity` while nobody knows of an end,
 * and the time of the event itself where it began nothing that goes on.
 */
const endOf = (event: StoryEvent, { node, closed }: Story): number => {
  switch (event.verb) {
    case "peer_wait":
      return event.until ?? Infinity;
    case "claimed":
      return event.grant.until;
    case "asked":
    case "needs_consent": {
      const ask = node.get(event.to);
      return ask?.kind === "question" || ask?.kind === "consent"
        ? Math.max(event.at, ask.settled ?? Infinity)
        : event.at;
    }
    case "joined": {
      const run = node.get(event.to);
      return run?.kind === "run" ? (run.ended ?? Infinity) : event.at;
    }
    case "judging": {
      const { settled_at } = event.judgment;
      return settled_at ? Date.parse(settled_at) : (closed ?? Infinity);
    }
    default:
      return event.at;
  }
};

/**
 * Since when nothing on a link goes on any more, as seen at a moment; `null`
 * while something still does, or before anything happened on it.
 */
export const overSince = (
  link: Link,
  story: Story,
  at: number,
): number | null => {
  let since: number | null = null;
  for (const event of link.events) {
    if (event.at > at) break;
    const end = endOf(event, story);
    if (end > at) return null;
    since = Math.max(since ?? end, end);
  }
  return since;
};

/** Whether a line has been over for so long that it is no longer drawn. */
export const isFaded = (
  link: Link,
  story: Story,
  at: number,
  wireTtlMs: number | null,
): boolean => {
  if (wireTtlMs === null) return false;
  const since = overSince(link, story, at);
  return since !== null && at - since >= wireTtlMs;
};
