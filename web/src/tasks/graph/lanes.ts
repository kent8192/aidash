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
import { isAction } from "./turns.ts";

/** One line of the lanes under the picture. */
export type LaneRow =
  | { kind: "presence"; id: string }
  | {
      kind: "people";
      id: string;
      asks: (QuestionNode | ConsentNode)[];
      events: StoryEvent[];
    }
  /** All participants, all Runs of one Agent, or all claims: what folds. */
  | { kind: "runs"; id: string; nodes: RunNode[]; open: boolean }
  | {
      kind: "agent";
      id: string;
      agent: string;
      nodes: RunNode[];
      open: boolean;
    }
  | { kind: "claims"; id: string; nodes: ClaimNode[]; open: boolean }
  | { kind: "run"; id: string; node: RunNode; events: StoryEvent[] }
  | { kind: "claim"; id: string; node: ClaimNode }
  | { kind: "judge"; id: string; judgments: Judgment[]; nodes: RunNode[] };

/** Up to so many lines a group is open until someone folds it. */
const OPEN_RUNS = 8;
const OPEN_CLAIMS = 4;
/** With more Runs than this, those of one Agent fold together. */
const BY_AGENT = 6;
/** Opened, a group of more Runs than this lists its Agents first. */
const LISTED_RUNS = 64;

/** The groups that someone opened or folded, by the id of their line. */
export type Folds = ReadonlyMap<string, boolean>;

export const rowsOf = (
  { nodes, runs, events, node }: Story,
  folds: Folds = new Map(),
): LaneRow[] => {
  const by = new Map<string, StoryEvent[]>();
  const mark = (id: string, event: StoryEvent) => {
    const row = by.get(id);
    if (row) row.push(event);
    else by.set(id, [event]);
  };
  for (const event of events) {
    if (event.layer !== "runs" || event.verb === "peer_wait")
      mark(event.from, event);
    if (event.layer === "board" && event.to !== event.from)
      mark(event.to, event);
  }
  const own = (node: RunNode): LaneRow => ({
    kind: "run",
    id: node.id,
    node,
    events: by.get(node.id) ?? [],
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

  const listed = participants.length <= LISTED_RUNS;
  const byAgent = [...group(participants, ({ run }) => run.agent_id)].flatMap(
    ([agent, list]): LaneRow[] => {
      if (participants.length <= BY_AGENT || list.length === 1)
        return list.map(own);
      const id = `agent:${agent}`;
      const open = folds.get(id) ?? listed;
      return [
        { kind: "agent", id, agent, nodes: list, open },
        ...(open ? list.map(own) : []),
      ];
    },
  );
  /** The line of a whole group, with those of its parts while it is open. */
  const folding = <Kind extends "runs" | "claims">(
    kind: Kind,
    of: Extract<LaneRow, { kind: Kind }>["nodes"],
    most: number,
    parts: LaneRow[],
  ): LaneRow[] => {
    if (of.length === 0) return [];
    const open = folds.get(kind) ?? of.length <= most;
    const head = { kind, id: kind, nodes: of, open } as LaneRow;
    return [head, ...(open ? parts : [])];
  };

  return [
    { kind: "presence", id: "presence" },
    {
      kind: "people",
      id: "people",
      asks,
      events: events.filter(
        ({ verb, from }) =>
          (verb === "posted" && node.get(from)?.kind === "person") ||
          verb === "asked_for" ||
          verb === "revised_goal" ||
          verb === "answered" ||
          verb === "decided",
      ),
    },
    ...folding("runs", participants, OPEN_RUNS, byAgent),
    ...folding(
      "claims",
      claims,
      OPEN_CLAIMS,
      claims.map((node) => ({ kind: "claim", id: node.id, node })),
    ),
    ...(judges.length > 0
      ? [{ kind: "judge" as const, id: "judge", judgments, nodes: judges }]
      : []),
    ...role("dreaming").map(own),
  ];
};

/** Something that took a while; `null` as its end means until now. */
type Span = { from: number; until: number | null };

/** When a Run worked. A turn and the calls inside it are one. */
export const workOf = ({ turns }: Pick<RunNode, "turns">): Span[] =>
  merged(turns);
/** When tools worked for a Run, those side by side as one. */
export const toolSpansOf = ({ steps }: Pick<RunNode, "steps">): Span[] =>
  merged(steps.filter(isAction).sort((left, right) => left.from - right.from));
/** Spans, oldest first, with those that overlap put together. */
const merged = (list: readonly Span[]): Span[] => {
  const spans: Span[] = [];
  for (const { from, until } of list) {
    const last = spans.at(-1);
    if (!last || (last.until !== null && from >= last.until))
      spans.push({ from, until });
    else if (last.until !== null)
      last.until = until === null ? null : Math.max(last.until, until);
  }
  return spans;
};
const round = (value: number) => Math.round(value * 10) / 10;

/** The least width at which a bar is still seen. */
const HAIR = 1.5;
/** Draws spans, oldest first, as one path. Those that touch become one bar. */
export const barsOf = (
  spans: readonly Span[],
  axis: Axis,
  now: number,
  { y, height, least = HAIR }: { y: number; height: number; least?: number },
): string => {
  let path = "";
  let start = NaN;
  let end = -Infinity;
  const close = () => {
    if (!Number.isNaN(start))
      path += `M${round(start)} ${y}H${round(end)}v${height}H${round(start)}Z`;
  };
  for (const { from, until } of spans) {
    const x = axis.x(from);
    const z = Math.max(x + least, axis.x(until ?? now));
    if (x < end + 0.5) end = Math.max(end, z);
    else {
      close();
      start = x;
      end = z;
    }
  }
  close();
  return path;
};

/** How many spans went on at each pixel, on average. */
export const densityOf = (
  spans: Iterable<Span>,
  axis: Axis,
  now: number,
): number[] => {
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
};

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
export const ticksOf = (
  events: readonly StoryEvent[],
  axis: Axis,
  y: number,
): Map<Layer, string> => {
  const paths = new Map<Layer, string>();
  const taken: number[] = [];
  // The urgent interruption often coincides with the post and its Notice.
  const interruptions = events.filter((event) => event.verb === "interrupted");
  for (const layer of markOrder)
    for (const event of layer === "board" && interruptions.length
      ? [...interruptions, ...events]
      : events) {
      if (event.layer !== layer) continue;
      const x = Math.round(axis.x(event.at));
      if (taken.some((other) => Math.abs(other - x) < MARK_ROOM)) continue;
      taken.push(x);
      paths.set(
        layer,
        (paths.get(layer) ?? "") +
          tickAt(layer, x, y, event.verb === "interrupted"),
      );
    }
  return paths;
};
