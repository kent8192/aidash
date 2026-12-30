import type { Json, JsonObject } from "../../api/types.ts";
import { isJsonObject, parseJson } from "../../json.ts";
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
  | { of: "step"; step: Step }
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
export function threadOf(
  { id, turns, steps }: RunNode,
  { events }: Pick<Story, "events">,
  at: number,
): ThreadEntry[] {
  const isTold = (event: StoryEvent, tool: RegExp) =>
    steps.some(
      ({ kind, label, from, until }) =>
        (kind === "coordination_call" || kind === "tool_call") &&
        tool.test(label) &&
        from - SOON <= event.at &&
        event.at <= (until ?? Infinity) + SOON,
    );
  const said = events.flatMap((event): ThreadEntry[] => {
    if (event.from !== id || event.at > at) return [];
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
  return [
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
      }),
    ),
    ...said,
  ]
    .filter(({ from }) => from <= at)
    .sort((left, right) => left.from - right.from);
}

/** Ids of the protocol, which tell people nothing. */
const calls = new Set(["tool_call_id", "toolCallId"]);
const results = new Set(["result", "output", "response", "error"]);
/** What a step was about, the most telling first. */
const targets = [
  "tool",
  "name",
  "command",
  "path",
  "file",
  "query",
  "resource_key",
  "range",
  "arguments",
  "locations",
  "entries",
];

/** What a tool got and what it gave back, as far as anyone recorded it. */
export function payloadOf({ label, payload }: Step): {
  target: string;
  input: JsonObject | null;
  output: JsonObject | null;
} {
  const pick = (test: (key: string) => boolean) => {
    const found = Object.entries(payload).filter(
      ([key]) => !calls.has(key) && test(key),
    );
    return found.length > 0 ? Object.fromEntries(found) : null;
  };
  const input = pick((key) => !results.has(key));
  const words = input ? wordsOf(input) : [];
  return {
    // The label often names the tool or its file already.
    target: [...new Set(words)]
      .filter((word) => !label.includes(word))
      .join(" · "),
    input,
    output: pick((key) => results.has(key)),
  };
}

function wordsOf(value: Json | undefined): string[] {
  if (typeof value === "string") {
    const inside = parseJson(value);
    if (isJsonObject(inside)) return wordsOf(inside);
    return value.trim() ? [value.trim().replace(/\s+/g, " ")] : [];
  }
  if (typeof value === "number") return [String(value)];
  if (Array.isArray(value)) {
    // Of a plan, what is being worked on.
    const current = value.filter(
      (entry) => isJsonObject(entry) && entry.status === "in_progress",
    );
    return (current.length > 0 ? current : value).slice(0, 3).flatMap(wordsOf);
  }
  if (!isJsonObject(value)) return [];
  if (typeof value.from === "number" && typeof value.through === "number")
    return [
      [value.unit, `${value.from}–${value.through}`].filter(Boolean).join(" "),
    ];
  if (typeof value.content === "string") return wordsOf(value.content);
  return targets.flatMap((key) => wordsOf(value[key]));
}
