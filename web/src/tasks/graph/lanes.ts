import { group } from "d3";
import type { Judgment } from "../../api/types.ts";
import type { Axis } from "./axis.ts";
import { tickAt } from "./marks.ts";
import type {
  ClaimNode,
  ConsentNode,
  Layer,
  QuestionNode,
  RunNode,
  Story,
  StoryEvent,
} from "./story.ts";

/** One line of the lanes under the picture. */
export type LaneRow =
  | { kind: "presence"; id: string }
  | {
      kind: "people";
      id: string;
      asks: (QuestionNode | ConsentNode)[];
      events: StoryEvent[];
    }
  | { kind: "run"; id: string; node: RunNode; events: StoryEvent[] }
  /** Many Runs of one Agent, counted instead of listed. */
  | { kind: "agent"; id: string; agent: string; nodes: RunNode[] }
  | { kind: "claim"; id: string; node: ClaimNode }
  | { kind: "claims"; id: string; nodes: ClaimNode[] }
  | { kind: "judge"; id: string; judgments: Judgment[]; nodes: RunNode[] };

/** Up to so many Runs each have a line of their own. */
const LISTED_RUNS = 12;
const LISTED_CLAIMS = 4;

export function rowsOf({ nodes, runs, events }: Story): LaneRow[] {
  const by = group(events, ({ from }) => from);
  const own = (node: RunNode): LaneRow => ({
    kind: "run",
    id: node.id,
    node,
    events: (by.get(node.id) ?? []).filter(({ layer }) => layer !== "runs"),
  });
  const role = (kind: RunNode["run"]["role_kind"]) =>
    runs.filter(({ run }) => run.role_kind === kind);
  const participants = role("participant");
  const asks = nodes.filter(
    (node) => node.kind === "question" || node.kind === "consent",
  );
  const claims = nodes.filter((node) => node.kind === "claim");
  const judges = role("goal_judge");
  const judgments = nodes.flatMap((node) =>
    node.kind === "candidate" ? node.judgments : [],
  );

  return [
    { kind: "presence", id: "presence" },
    {
      kind: "people",
      id: "people",
      asks,
      events: events.filter(
        ({ verb }) =>
          verb === "asked_for" ||
          verb === "revised_goal" ||
          verb === "answered" ||
          verb === "decided",
      ),
    },
    ...[...group(participants, ({ run }) => run.agent_id)].flatMap(
      ([agent, list]): LaneRow[] =>
        participants.length <= LISTED_RUNS || list.length <= 2
          ? list.map(own)
          : [{ kind: "agent", id: `agent:${agent}`, agent, nodes: list }],
    ),
    ...(claims.length <= LISTED_CLAIMS
      ? claims.map((node): LaneRow => ({ kind: "claim", id: node.id, node }))
      : [{ kind: "claims" as const, id: "claims", nodes: claims }]),
    ...(judges.length > 0
      ? [{ kind: "judge" as const, id: "judge", judgments, nodes: judges }]
      : []),
    ...role("dreaming").map(own),
  ];
}

/** Something that took a while; `null` as its end means until now. */
type Span = { from: number; until: number | null };

/** When the model of a Run worked. A turn and the calls inside it are one. */
export function workOf({ turns }: RunNode): Span[] {
  const spans: Span[] = [];
  for (const { from, until } of turns) {
    const last = spans.at(-1);
    if (!last || (last.until !== null && from >= last.until))
      spans.push({ from, until });
    else if (last.until !== null)
      last.until = until === null ? null : Math.max(last.until, until);
  }
  return spans;
}
const round = (value: number) => Math.round(value * 10) / 10;

/** The least width at which a bar is still seen. */
const HAIR = 1.5;
/** Draws spans, oldest first, as one path. Those that touch become one bar. */
export function barsOf(
  spans: readonly Span[],
  axis: Axis,
  now: number,
  { y, height }: { y: number; height: number },
): string {
  let path = "";
  let start = NaN;
  let end = -Infinity;
  const close = () => {
    if (!Number.isNaN(start))
      path += `M${round(start)} ${y}H${round(end)}v${height}H${round(start)}Z`;
  };
  for (const { from, until } of spans) {
    const x = axis.x(from);
    const z = Math.max(x + HAIR, axis.x(until ?? now));
    if (x < end + 0.5) end = Math.max(end, z);
    else {
      close();
      start = x;
      end = z;
    }
  }
  close();
  return path;
}

/** How many spans went on at each pixel, on average. */
export function densityOf(
  spans: Iterable<Span>,
  axis: Axis,
  now: number,
): number[] {
  const size = Math.max(1, Math.ceil(axis.width));
  /** What covers a part of a pixel, and where full cover begins and ends. */
  const parts = new Array<number>(size + 1).fill(0);
  const steps = new Array<number>(size + 2).fill(0);
  for (const { from, until } of spans) {
    const x = axis.x(from);
    const z = Math.max(x, axis.x(until ?? now));
    const first = Math.floor(x);
    const last = Math.floor(z);
    if (first === last) parts[first] += z - x;
    else {
      parts[first] += first + 1 - x;
      parts[last] += z - last;
      steps[first + 1] += 1;
      steps[last] -= 1;
    }
  }
  let full = 0;
  return parts.slice(0, size).map((part, index) => {
    full += steps[index];
    return full + part;
  });
}

/** The least distance between two marks, so that they never form a pattern. */
const MARK_ROOM = 28;
/** What people look for keeps its mark where there is no room for all. */
const markOrder: readonly Layer[] = [
  "judgment",
  "people",
  "artifacts",
  "claims",
  "board",
  "runs",
];
/** The events of each layer as one path, as far as there is room for marks. */
export function ticksOf(
  events: readonly StoryEvent[],
  axis: Axis,
  y: number,
): Map<Layer, string> {
  const paths = new Map<Layer, string>();
  const taken: number[] = [];
  for (const layer of markOrder)
    for (const event of events) {
      if (event.layer !== layer) continue;
      const x = Math.round(axis.x(event.at));
      if (taken.some((other) => Math.abs(other - x) < MARK_ROOM)) continue;
      taken.push(x);
      paths.set(layer, (paths.get(layer) ?? "") + tickAt(layer, x, y));
    }
  return paths;
}
