import { SIMPLE_ICON_PATHS } from "../../vendor-logos.ts";
import { harnessProviders } from "../../agents/engine.ts";
import type { RunEngine } from "../context.tsx";
import type { Badge } from "./look.ts";
import type { Layer } from "./story.ts";

/**
 * The outlines of what takes part, around their middle. What something is
 * shows in its shape, so that colour is left for what it does.
 */
export const shapes = {
  shield:
    "M0 -18.5 L15 -13 V1 C15 10 7.5 16 0 19.5 C-7.5 16 -15 10 -15 1 V-13 Z",
  page: "M-10 -13 H4 L10 -7 V13 H-10 Z",
  fold: "M4 -13 V-7 H10",
  hexagon: "M-18 0 L-9.5 -15.5 H9.5 L18 0 L9.5 15.5 H-9.5 Z",
  bubble:
    "M-10 -12 H10 A4 4 0 0 1 14 -8 V3 A4 4 0 0 1 10 7 H1 L-5 13 V7 H-10 A4 4 0 0 1 -14 3 V-8 A4 4 0 0 1 -10 -12 Z",
  diamond: "M0 -15 L15 0 L0 15 L-15 0 Z",
} as const;
export const glyphs = {
  interruption: "M1 -5L-4 1H-1L-2 5L4 -1H0Z",
  person:
    "M0 -9.5 a4.4 4.4 0 1 1 0 8.8 a4.4 4.4 0 1 1 0 -8.8 Z M-8.5 9.5 C-8.5 3.6 -4.8 1.4 0 1.4 C4.8 1.4 8.5 3.6 8.5 9.5 Z",
  moon: "M1.5 -8 A8 8 0 1 0 8 2.7 A6.6 6.6 0 0 1 1.5 -8 Z",
  locked: "M-4 -0.5 H4 V5 H-4 Z M-2.5 -0.5 V-2.8 A2.5 2.5 0 0 1 2.5 -2.8 V-0.5",
  unlocked: "M-4 -0.5 H4 V5 H-4 Z M-2.5 -0.5 V-3.6 A2.5 2.5 0 0 1 2.2 -4.8",
  /** A call that goes out. */
  outward: "M-5.5 0 H5 M1 -4 L5 0 L1 4",
  /** The face of an Agent that Aidash itself runs, with its antenna. */
  robot:
    "M0 -4 V-7.5 H-2.8 M-4.6 -4 H4.6 A1.8 1.8 0 0 1 6.4 -2.2 V4.4 A1.8 1.8 0 0 1 4.6 6.2 H-4.6 A1.8 1.8 0 0 1 -6.4 4.4 V-2.2 A1.8 1.8 0 0 1 -4.6 -4 Z M-9 1.1 H-6.4 M6.4 1.1 H9 M-2.4 0.2 V2 M2.4 0.2 V2",
} as const;
export const badges: Record<Badge, string> = {
  check: "M-3 0.2 L-0.9 2.4 L3.2 -2.2",
  cross: "M-2.4 -2.4 L2.4 2.4 M2.4 -2.4 L-2.4 2.4",
  pause: "M-1.7 -2.6 V2.6 M1.7 -2.6 V2.6",
  alert: "M0 -3.4 V0.7 M0 3 V3.1",
  question: "M-1.9 -1.6 A2 2 0 1 1 0.6 0.4 C0 0.6 0 1 0 1.4 M0 3.4 V3.5",
  /** A wrench. */
  tool: "M-3.4 3.4 L0 0 M3.7 -1.5 A2.2 2.2 0 1 1 1.5 -3.7",
  /** An arrow that leaves through the open side of a bracket. */
  exit: "M-0.8 -3.4 H-3.4 V3.4 H-0.8 M-1.2 0 H3.6 M1.6 -2 L3.6 0 L1.6 2",
};

/** How each layer's lines differ besides their colour. */
export const arrows: Record<Layer, { path: string; open: boolean }> = {
  board: { path: "M-6.5 -4 L-0.5 0 L-6.5 4", open: true },
  claims: { path: "M0 0 L-8 -4.2 V4.2 Z", open: false },
  artifacts: { path: "M-0.5 0 L-8 -4 V4 Z", open: true },
  judgment: {
    path: "M-10 -4 L-5 0 L-10 4 M-5.5 -4 L-0.5 0 L-5.5 4",
    open: true,
  },
  people: { path: "M0 0 L-8 -4.2 L-5.2 0 L-8 4.2 Z", open: false },
  runs: { path: "M0 0 L-6 -2.8 V2.8 Z", open: false },
};
/** The same layers as marks on the lanes: from where on, and how. */
const ticks: Record<Layer, readonly [x: number, y: number, way: string]> = {
  board: [-3, 0, "a3 3 0 1 0 6 0a3 3 0 1 0 -6 0z"],
  claims: [-3, -3, "h6v6h-6z"],
  artifacts: [0, -3.8, "l3.8 6.8h-7.6z"],
  judgment: [0, -4.4, "l4.4 4.4l-4.4 4.4l-4.4 -4.4z"],
  people: [0, -4, "l3.6 2.8l-1.4 4.6h-4.4l-1.4 -4.6z"],
  runs: [-0.8, -4, "h1.6v8h-1.6z"],
};
/** The mark of a layer around a point; several of them make one path. */
export const tickAt = (
  layer: Layer,
  x: number,
  y: number,
  interrupted = false,
): string => {
  if (interrupted) return `M${x + 1} ${y - 5}l-5 6h3l-1 4 6-6h-4z`;
  const [dx, dy, way] = ticks[layer];
  return `M${x + dx} ${y + dy}${way}`;
};

/** The sign of the engine that does a Run's work. */
type EngineSign = { kind: "logo"; path: string } | { kind: "robot" };
/** Aidash's own Agents are robots; the others carry the logo of their vendor. */
export const signOf = (engine: RunEngine | null): EngineSign => {
  if (engine === null || engine.kind === "internal_model")
    return { kind: "robot" };
  const [provider] = harnessProviders[engine.kind];
  return { kind: "logo", path: SIMPLE_ICON_PATHS[provider] };
};
