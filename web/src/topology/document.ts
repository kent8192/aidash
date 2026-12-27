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
  | { node: string; agent?: string }
);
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
  fold_verification?: import("../generated/models").FoldVerificationPolicy;
  queue: string;
  members: string[];
  source?: QueueSource;
  scaling?: QueueScaling;
  /** The queue's shared completion condition; an item's own
   *  `completion_criteria` overrides it. The host makes it each item Task's Goal. */
  completion_criteria: string;
  why: string;
};
export type LoopControl = "fixed" | "break_continue";
export type BackPass = {
  pair: Pair;
  rounds?: number | null;
  control?: LoopControl;
};
export type Link = {
  id: string;
  participants: string[];
  writers: string[];
  ask: Pair[];
  pass: Pair[];
  wake?: Wake | null;
  back?: BackPass[];
  why: string;
};
export type Topology = {
  participants: Member[];
  threads: Link[];
  entry_points: string[];
  exit_points: string[];
  why_entry_exit: string;
  load_balancing?: LoadBalancing[];
};
export const memberKind = (p: Member) =>
  "node" in p
    ? "node"
    : "agent" in p
      ? "agent"
      : "external_agent" in p
        ? "external_agent"
        : "person";
export const wakeName = (w: Wake) =>
  typeof w === "string" ? w : "moderator · " + w.moderator;
export const effectiveControl = (back: BackPass): LoopControl =>
  back.rounds == null ? "break_continue" : (back.control ?? "fixed");
export const pairKey = (pair: Pair) => JSON.stringify(pair);
export const backFor = (thread: Link, pair: Pair) =>
  thread.back?.find((back) => pairKey(back.pair) === pairKey(pair));
