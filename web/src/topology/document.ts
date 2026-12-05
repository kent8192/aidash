export type Wake = "all" | "named" | { moderator: string };
export type Pair = [string, string];
export type Member = {
  id: string;
  role: string;
  why: string;
  model?: string;
  tools?: string[];
  secrets?: string[];
} & (
  | { agent: string }
  | { draft: { policy: string; instructions: string } }
  | { person: string }
  | { node: string }
);
export type Shape = { why: string } & (
  | { one: string }
  | { chain: string[] }
  | { star: { hub: string; spokes: string[] } }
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
  | { parallel: Shape[] }
  | { overlay: [Shape, Shape] }
  | { substitute: { in: Shape; replace: string; with: Shape } }
  | { loop: { body: Shape; rounds: number } }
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
};
export const memberKind = (p: Member) =>
  "agent" in p
    ? "agent"
    : "draft" in p
      ? "draft"
      : "node" in p
        ? "node"
        : "person";
export const wakeName = (w: Wake) =>
  typeof w === "string" ? w : "moderator · " + w.moderator;
export const shapeName = (s: Shape) =>
  Object.keys(s).find((k) => k !== "why") ?? "";
