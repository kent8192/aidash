export type Wake = "all" | "named" | { moderator: string };
export type Pair = [string, string];
export type Member = {
  id: string;
  why: string;
  model?: string;
} & (
  | { agent: string }
  | { external_agent: string }
  | { person: string }
  | { node: string }
);
export type QueuedShape = {
  queue: string;
  body: Shape;
};
export type StarSpoke = string | QueuedShape;
export type ParallelSpec = Shape[] | QueuedShape;
export type QueueItemSpec = {
  item_id: string;
  instruction: string;
  inputs?: string[];
  completion_criteria?: string;
};
export type QueueSource =
  | { items: (string | QueueItemSpec)[] }
  | { manifest_path: string }
  | { glob: string };
// Host-managed dynamic scaling only. The protective ceiling is a person's
// control, keyed by (Thread, queue), and never part of the document (ADR 0193).
export type QueueScaling = {
  mode?: "dynamic";
};
export type LoadBalancing = {
  queue: string;
  source?: QueueSource;
  scaling?: QueueScaling;
  /** The queue's shared completion condition; an item's own
   *  `completion_criteria` overrides it. The host makes it each item Task's Goal. */
  completion_criteria: string;
  why: string;
};
export type Shape = { why: string } & (
  | { one: string }
  | { chain: string[] }
  | { star: { hub: string; spokes: StarSpoke[] } }
  | { tree: { root: string; children: Record<string, string[]> } }
  | { ring: { order: string[]; rounds: number } }
  | {
      mesh: {
        members: string[];
        pairs?: Pair[] | null;
        entry_points?: string[];
        exit_points?: string[];
      };
    }
  | {
      board: {
        members: string[];
        wake: Wake;
        entry_points?: string[];
        exit_points?: string[];
      };
    }
  | { series: Shape[] }
  | { parallel: ParallelSpec }
  | { overlay: [Shape, Shape] }
  | { substitute: { in: Shape; replace: string; with: Shape } }
  | { loop: { body: Shape; rounds: number } }
  | { queue: string; body: Shape }
);
export type Link = {
  id: string;
  participants: string[];
  writers: string[];
  ask: Pair[];
  pass: Pair[];
  wake?: Wake;
  why: string;
};
export type Topology = {
  participants: Member[];
  shape: Shape;
  threads: Link[];
  entry_points: string[];
  exit_points: string[];
  why_entry_exit: string;
  load_balancing?: LoadBalancing[];
};
export const memberKind = (p: Member) =>
  "agent" in p
    ? "agent"
    : "external_agent" in p
      ? "external_agent"
      : "node" in p
        ? "node"
        : "person";
export const wakeName = (w: Wake) =>
  typeof w === "string" ? w : "moderator · " + w.moderator;
export const shapeName = (s: Shape) =>
  "queue" in s ? "queue" : (Object.keys(s).find((k) => k !== "why") ?? "");

/** Every `rounds` a shape chooses, including nested rings and loops. A person
 *  owns the ceiling they must stay under (ADR 0193). */
export function roundsOf(shape: Shape): number[] {
  const found: number[] = [];
  if ("ring" in shape) found.push(shape.ring.rounds);
  else if ("loop" in shape) {
    found.push(shape.loop.rounds, ...roundsOf(shape.loop.body));
  } else if ("series" in shape) {
    for (const part of shape.series) found.push(...roundsOf(part));
  } else if ("parallel" in shape) {
    if (Array.isArray(shape.parallel))
      for (const part of shape.parallel) found.push(...roundsOf(part));
    else found.push(...roundsOf(shape.parallel.body));
  } else if ("overlay" in shape) {
    for (const part of shape.overlay) found.push(...roundsOf(part));
  } else if ("substitute" in shape) {
    found.push(
      ...roundsOf(shape.substitute.in),
      ...roundsOf(shape.substitute.with),
    );
  } else if ("queue" in shape) found.push(...roundsOf(shape.body));
  else if ("star" in shape) {
    for (const spoke of shape.star.spokes)
      if (typeof spoke !== "string") found.push(...roundsOf(spoke.body));
  }
  return found;
}
