import { lookKey } from "./step-facts.ts";
import type { RunNode, Story, StoryEvent } from "./story.ts";
import type { Step, Turn } from "./turns.ts";

/** One thing that a Run thought, did or said. */
export type ThreadEntry = {
  id: string;
  from: number;
  /** `null` while it goes on. */
  until: number | null;
} & (
  | { of: "turn"; turn: Turn }
  /** `times` counts the same look at the same thing, one after another. */
  | { of: "step"; step: Step; times: number }
  /** What it wrote to the others or to a person. */
  | { of: "message"; event: StoryEvent }
  /** What it did to something shared that no step tells about. */
  | { of: "event"; event: StoryEvent }
);

/** Which tools do what the story also tells as an event. */
const doneBy: Partial<Record<StoryEvent["verb"], RegExp>> = {
  claimed: /claim(?!.*(release|renew))/i,
  released: /release/i,
  published: /publish/i,
  submitted: /submit/i,
};
/** A row is written this soon after what it tells about. */
const SOON = 1_000;

/** Everything that a Run did by some moment, oldest first. */
export const threadOf = (
  { id, turns, steps }: RunNode,
  { events }: Pick<Story, "events">,
  at: number,
): ThreadEntry[] => {
  const isTold = (event: StoryEvent, tool: RegExp) =>
    steps.some(
      ({ kind, label, from, until }) =>
        (kind === "coordination_call" || kind === "tool_call") &&
        tool.test(label) &&
        from - SOON <= event.at &&
        event.at <= (until ?? Infinity) + SOON,
    );
  const posted = new Set<string>();
  const said = events.flatMap((event): ThreadEntry[] => {
    if (event.from !== id || event.at > at) return [];
    if (event.verb === "posted") {
      if (posted.has(event.message.id)) return [];
      posted.add(event.message.id);
    }
    const entry = {
      id: event.id,
      from: event.at,
      until: event.at,
      event,
    };
    if (event.verb === "posted" || event.verb === "asked")
      return [{ of: "message", ...entry }];
    const tool = doneBy[event.verb];
    return tool && !isTold(event, tool) ? [{ of: "event", ...entry }] : [];
  });
  const entries = [
    ...turns.map(
      (turn): ThreadEntry => ({
        of: "turn",
        id: turn.id,
        from: turn.from,
        until: turn.until,
        turn,
      }),
    ),
    ...steps.map(
      (step): ThreadEntry => ({
        of: "step",
        id: step.id,
        from: step.from,
        until: step.until,
        step,
        times: 1,
      }),
    ),
    ...said,
  ]
    .filter(({ from }) => from <= at)
    .sort((left, right) => left.from - right.from);
  return withoutRepeats(entries, at);
};

/**
 * Looking at the same thing again tells nothing new, so it is counted in the
 * line of the first look. A model call between two looks does not part them;
 * anything that the Run did or said does.
 */
const withoutRepeats = (entries: ThreadEntry[], at: number): ThreadEntry[] => {
  const shown: ThreadEntry[] = [];
  let first: Extract<ThreadEntry, { of: "step" }> | null = null;
  let seen: string | null = null;
  for (const entry of entries) {
    if (entry.of !== "step") {
      if (entry.of !== "turn") first = null;
      shown.push(entry);
      continue;
    }
    const { step, until } = entry;
    const key = until !== null && until <= at ? lookKey(step) : null;
    if (first && key !== null && key === seen) {
      first.times += 1;
      first.until = until;
      first.step = { ...step, bytes: first.step.bytes + step.bytes };
      continue;
    }
    first = { ...entry };
    seen = key;
    shown.push(first);
  }
  return shown;
};
