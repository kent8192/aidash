import { bisectLeft, cumsum, extent, max, mean, min, range, sum } from "d3";
import type { Cast, Figure, Link } from "./cast.ts";
import { TASK, type RunNode } from "./story.ts";

export type Point = { x: number; y: number };
/** Where a figure stands, and where its name has room. */
export type Place = Point & {
  side: "above" | "below" | "right";
  /** How wide the name may get before it is cut. */
  room: number;
};
export type Box = { w: number; h: number };
export type Layout = {
  width: number;
  height: number;
  places: ReadonlyMap<string, Place>;
  /** The Agents, where their Runs stand too close to be named one by one. */
  sectors: {
    agent: string;
    at: Point;
    side: "above" | "below";
    /** How wide the Agent's name may get before it is cut. */
    room: number;
  }[];
};

/** Less than this is too small to read, so the picture gets scaled instead. */
const SMALLEST = { width: 700, height: 340 };
/** Names cannot be read any more when the picture is scaled further. */
const FARTHEST = 2.4;
const HUB = 38;
export const HUB_CORNER = 16;
/** The least distance between the centres of two Runs without names. */
const TIGHT = 38;
/** How far apart the rows of Runs are that share one side of the Task. */
const TIER = 42;
const MOST_TIERS = 3;
/** What a name with its note takes below a figure. */
const NAME = 28;
/** What a cluster's name takes at the least: it also counts its members. */
const CROWD_ROOM = 124;
/** How far a crowd may spread, as a part of the picture's height. */
const CROWD_SPREAD = 0.17;

/** The outline of a figure without its name. */
export const boxOf = (figure: Figure, height: number, name: number): Box => {
  const [node] = figure.members;
  if (figure.crowd?.of === "artifact") return { w: 30, h: 28 };
  if (figure.crowd) {
    const r = crowdRadius(figure.members.length, height);
    return { w: 2 * r, h: 2 * r };
  }
  switch (node.kind) {
    case "task":
      return { w: 2 * HUB, h: 2 * HUB };
    case "run":
      return node.run.role_kind === "goal_judge"
        ? { w: 30, h: 38 }
        : { w: 30, h: 30 };
    case "claim":
      return { w: Math.min(name, 116) + 30, h: 21 };
    case "artifact":
      return { w: 20, h: 26 };
    case "candidate":
      return { w: 36, h: 31 };
    case "person":
      return { w: 32, h: 32 };
    case "question":
    case "consent":
      return { w: 28, h: 28 };
  }
};
/** A cluster grows a little with what it holds; its number tells the rest. */
const crowdRadius = (count: number, height: number): number => {
  return Math.min(Math.max(CROWD_SPREAD * height, 24), 20 + Math.sqrt(count));
};

/**
 * Reads from the left to the right: the people and what they are asked, the
 * Task with its Runs above and below and the claims between, and what comes
 * out of it. New figures join where their kind stands, so nobody has to look
 * for the ones that were there before.
 */
export const layoutOf = (
  cast: Cast,
  size: { width: number; height: number },
  /** How wide a figure's name is when it is written out. */
  nameWidth: (figure: Figure) => number,
): Layout => {
  let scale = Math.max(
    1,
    SMALLEST.width / size.width,
    SMALLEST.height / size.height,
  );
  // Zoom out until big clusters have room beside each other.
  for (;;) {
    const { layout, settled } = arrange(cast, size, scale, nameWidth);
    if (settled || scale > FARTHEST) return layout;
    scale *= 1.08;
  }
};

const arrange = (
  cast: Cast,
  size: { width: number; height: number },
  scale: number,
  nameWidth: (figure: Figure) => number,
): { layout: Layout; settled: boolean } => {
  const parts = partsOf(cast.figures);
  const crew = seat(parts.runs);
  const boxes = (height: number) => (figure: Figure) =>
    boxOf(figure, height, nameWidth(figure));

  let width = size.width * scale;
  let height = size.height * scale;
  const need = (named: boolean) =>
    max(crew, (side) =>
      sum(side, (figure) =>
        Math.max(
          boxes(height)(figure).w + 8,
          named ? Math.min(nameWidth(figure), 96) + 12 : 0,
        ),
      ),
    ) ?? 0;
  const orbitOf = () => ({ x: width * 0.27, y: height / 2 - 48 });
  const innerOf = () => ({
    x: width * 0.2,
    y: Math.max(66, orbitOf().y * 0.56),
  });
  const along = () => arcOf(orbitOf(), 0.9).length;
  const named = need(true) <= along();
  /** How many rows fit between the edge and the claims around the Task. */
  const tiersOf = () => {
    if (named || crew.some((side) => side.some(({ crowd }) => crowd))) return 1;
    const room = orbitOf().y - innerOf().y - 32;
    const fitting = Math.min(MOST_TIERS, 1 + Math.floor(room / TIER));
    return Math.max(1, Math.min(fitting, Math.ceil(need(false) / along())));
  };
  // Zoom out as far as the fullest side needs.
  const farthest = width * FARTHEST;
  while (!named && need(false) > along() * tiersOf() && width < farthest) {
    width *= 1.04;
    height *= 1.04;
  }

  const boxFor = boxes(height);
  const centre = { x: width * 0.4, y: height / 2 };
  const places = new Map<string, Place>();
  const put = (figure: Figure, at: Point, side: Place["side"], room: number) =>
    places.set(figure.id, { ...at, side, room });

  for (const figure of parts.task) put(figure, centre, "below", 160);

  const orbit = orbitOf();
  const tiers = tiersOf();
  const sectors: Layout["sectors"] = [];
  crew.forEach((side, index) => {
    const up = index === 0 ? -1 : 1;
    const arc = arcOf(orbit, 0.9);
    const widths = side.map((figure) =>
      Math.max(
        boxFor(figure).w + 8,
        named ? Math.min(nameWidth(figure), 96) + 12 : TIGHT,
      ),
    );
    // Neighbours stand one behind the other, so an Agent keeps its sector.
    const spots = spread(
      arc,
      widths.filter((_, place) => place % tiers === 0),
    );
    side.forEach((figure, place) => {
      const inward = (place % tiers) * TIER;
      const { x, y } = on(
        { x: orbit.x - inward, y: orbit.y - inward },
        spots[Math.floor(place / tiers)],
      );
      // A cluster stays inside the picture together with its name.
      const inset = Math.max(0, boxFor(figure).h / 2 - 15);
      put(
        figure,
        { x: centre.x + x, y: centre.y + up * (y - inset) },
        up < 0 ? "above" : "below",
        figure.crowd
          ? Math.max(CROWD_ROOM, widths[place] - 6)
          : named
            ? widths[place] - 6
            : 0,
      );
    });
    if (named) return;
    for (const agent of new Set(side.map(agentOf))) {
      const own = side.filter(
        (figure) => !figure.crowd && agentOf(figure) === agent,
      );
      const [left, right] = extent(own, ({ id }) => places.get(id)?.x);
      const y = up * (max(own, ({ id }) => up * (places.get(id)?.y ?? 0)) ?? 0);
      if (left !== undefined)
        sectors.push({
          agent,
          at: { x: (left + right) / 2, y: y + up * 27 },
          side: up < 0 ? "above" : "below",
          room: right - left + TIGHT - 6,
        });
    }
  });

  // A claim stands on the side of whoever took it first.
  const inner = innerOf();
  const holderOf = (figure: Figure): Place | undefined => {
    const [node] = figure.members;
    const holder =
      node.kind === "claim" && cast.figureOf.get(node.grants[0].holder);
    return holder ? places.get(holder.id) : undefined;
  };
  const above = parts.claims.filter(
    (figure) => (holderOf(figure)?.side ?? "above") === "above",
  );
  const sides = [above, parts.claims.filter((each) => !above.includes(each))];
  // Among clusters the ring is taken, but there is room behind the Task.
  const clustered = [...parts.runs, ...parts.claims].some(({ crowd }) => crowd);
  // Nothing may pile up on one side while the other one is free.
  const [long, short] =
    sides[0].length > sides[1].length ? sides : [...sides].reverse();
  while (long.length > short.length + 2) short.push(...long.splice(-1));
  (clustered ? [] : sides).forEach((side, index) => {
    const up = index === 0 ? -1 : 1;
    const row = [...side].sort(
      (left, right) =>
        (holderOf(left)?.x ?? centre.x) - (holderOf(right)?.x ?? centre.x),
    );
    const spots = spread(
      arcOf(inner, 0.94),
      row.map((figure) => boxFor(figure).w + 6),
    );
    row.forEach((figure, place) => {
      const { x, y } = on(inner, spots[place]);
      put(
        figure,
        { x: centre.x + x, y: centre.y + up * y },
        up < 0 ? "above" : "below",
        boxFor(figure).w - 28,
      );
    });
  });

  const column = (
    figures: Figure[],
    at: { x: number; middle?: number; gap: number; side: Place["side"] },
    room: number,
    /** Returns whether there was room for the names. */
  ): boolean => {
    const middle = at.middle ?? centre.y;
    const free = height - 24;
    // Beside a cluster there is no room for its name, but a stack of Artifacts
    // is as small as one of them.
    const sideOf = ({ crowd }: Figure) =>
      crowd && crowd.of !== "artifact" ? "below" : at.side;
    const heights = figures.map(
      (figure) => boxFor(figure).h + (sideOf(figure) === "below" ? NAME : 0),
    );
    const taken = sum(heights);
    const gap = Math.min(
      at.gap,
      (free - taken) / Math.max(1, figures.length - 1),
    );
    if (gap >= 4) {
      let top = middle - (taken + gap * (figures.length - 1)) / 2;
      figures.forEach((figure, index) => {
        const { w, h } = boxFor(figure);
        const side = sideOf(figure);
        // Beside icons with their names, a cluster starts where they start.
        const x =
          side === at.side ? at.x + indentOf(figure) : at.x + w / 2 - 10;
        const own = figure.crowd ? Math.max(CROWD_ROOM, room) : room;
        put(figure, { x, y: top + h / 2 }, side, own);
        top += heights[index] + gap;
      });
      return true;
    }
    // Too many to be named one by one.
    const rows = Math.max(1, Math.floor(free / 34));
    const columns = Math.ceil(figures.length / rows);
    figures.forEach((figure, index) => {
      const own = Math.floor(index / rows);
      const inColumn = Math.min(rows, figures.length - own * rows);
      const x = at.x + (own - (columns - 1) / 2) * 34;
      const y = middle + ((index % rows) - (inColumn - 1) / 2) * 34;
      put(figure, { x, y }, at.side, 0);
    });
    return false;
  };
  if (clustered)
    column(
      parts.claims,
      { x: width * 0.6, gap: 10, side: "below" },
      CROWD_ROOM,
    );
  column(parts.people, { x: 46, gap: 14, side: "below" }, 84);
  column(parts.asks, { x: width * 0.155, gap: 8, side: "below" }, 96);
  const artifactsNamed = column(
    parts.artifacts,
    { x: width * 0.69, gap: 20, side: "right" },
    // Up to where the names of the candidates begin.
    width * 0.12 - 20,
  );
  column(
    parts.candidates,
    { x: width * 0.86, gap: 18, side: "below" },
    width * 0.1,
  );
  column(
    parts.dreaming,
    { x: 46, middle: height - 48, gap: 4, side: "below" },
    90,
  );

  // Each judge stands beside the submission that it judged.
  const judges = parts.judges
    .map((figure) => ({ figure, y: besideOf(figure, cast.links, places) }))
    .sort((left, right) => (left.y ?? centre.y) - (right.y ?? centre.y));
  let free = -Infinity;
  const pitch = Math.min(58, (height - 72) / Math.max(1, judges.length - 1));
  const placed = judges.map(({ figure, y }) => {
    const at = Math.max(free + pitch, y ?? centre.y);
    free = at;
    return { figure, y: at };
  });
  // Pushed apart they may leave the picture, so they move up together.
  const over = Math.max(0, free - (height - 40));
  for (const { figure, y } of placed)
    put(figure, { x: width - 42, y: Math.max(32, y - over) }, "below", 78);

  const standing = cast.figures.map((figure) => ({
    figure,
    box: boxFor(figure),
    name: nameWidth(figure),
  }));
  const settled = loosen(standing, places, { width, height });
  if (settled && artifactsNamed) straighten(parts.artifacts, standing, places);
  return {
    layout: { width, height, places, sectors },
    // An Artifact without its name says nothing.
    settled: settled && artifactsNamed,
  };
};

export type Area = { x0: number; x1: number; y0: number; y1: number };
export const meet = (a: Area, b: Area) =>
  a.x0 < b.x1 && a.x1 > b.x0 && a.y0 < b.y1 && a.y1 > b.y0;
/** What a figure covers together with its name. */
export const areaOf = (
  { x, y, side, room }: Place,
  box: Box,
  /** How wide the name is when it is written out. */
  name: number,
): Area => {
  const w = box.w / 2;
  const h = box.h / 2;
  // The line below the name may be longer than the name.
  const text = Math.min(room, Math.max(name, 84));
  const reach = Math.max(w, text / 2);
  const label = room > 0 ? NAME : 0;
  return {
    x0: x - (side === "right" ? w : reach),
    x1: x + (side === "right" ? w + 6 + text : reach),
    y0: y - h - (side === "above" ? label : 0),
    y1: y + h + (side === "below" ? label : 0),
  };
};

type Standing = { figure: Figure; box: Box; name: number };
/**
 * Moves apart what would cover each other, and tells whether there was room
 * for it. Most pictures have nothing to move; this is for long names and for
 * clusters, which can be of any size.
 */
const loosen = (
  figures: Standing[],
  places: Map<string, Place>,
  size: { width: number; height: number },
): boolean => {
  const placeOf = ({ figure }: Standing) => places.get(figure.id);
  const shift = (standing: Standing, dx: number, dy: number) => {
    const place = placeOf(standing);
    if (!place) return;
    place.x += dx;
    place.y += dy;
    // Nothing gets pushed out of the picture.
    const { x0, x1, y0, y1 } = areaOf(place, standing.box, standing.name);
    place.x += Math.max(0, 4 - x0) - Math.max(0, x1 - size.width + 4);
    place.y += Math.max(0, 4 - y0) - Math.max(0, y1 - size.height + 4);
  };
  for (let turn = 0; turn < 40; turn += 1) {
    let moved = false;
    figures.forEach((left, index) => {
      for (const right of figures.slice(index + 1)) {
        const [a, z] = [placeOf(left), placeOf(right)];
        if (!a || !z) continue;
        const one = areaOf(a, left.box, left.name);
        const other = areaOf(z, right.box, right.name);
        if (!meet(one, other)) continue;
        moved = true;
        const dx = Math.min(one.x1, other.x1) - Math.max(one.x0, other.x0);
        const dy = Math.min(one.y1, other.y1) - Math.max(one.y0, other.y0);
        // The shorter way out, and a little more so that it stays out.
        const way =
          dx < dy
            ? { x: (dx + 1) * (a.x <= z.x ? 1 : -1), y: 0 }
            : { x: 0, y: (dy + 1) * (a.y <= z.y ? 1 : -1) };
        // Everything stands around the Task, so the Task stays.
        const share =
          left.figure.id === TASK ? 0 : right.figure.id === TASK ? 1 : 0.5;
        shift(left, -way.x * share, -way.y * share);
        shift(right, way.x * (1 - share), way.y * (1 - share));
      }
    });
    if (!moved) return true;
  }
  return false;
};

/** The pages behind the one in front take room on the left of a stack. */
const indentOf = ({ crowd }: Figure): number =>
  crowd?.of === "artifact" ? -5 : 0;
/**
 * Puts the Artifacts in one line again after some of them made way for a
 * neighbour, unless that would cover something.
 */
const straighten = (
  artifacts: Figure[],
  standing: Standing[],
  places: Map<string, Place>,
): void => {
  const before = artifacts.flatMap((figure) => {
    const place = places.get(figure.id);
    return place ? [{ place, x: place.x, indent: indentOf(figure) }] : [];
  });
  const line = min(before, ({ x, indent }) => x - indent);
  if (line === undefined) return;
  for (const { place, indent } of before) place.x = line + indent;
  const areas = standing.flatMap(({ figure, box, name }) => {
    const place = places.get(figure.id);
    return place ? [areaOf(place, box, name)] : [];
  });
  const covered = areas.some(
    (one, index) =>
      one.x0 < 0 || areas.slice(index + 1).some((other) => meet(one, other)),
  );
  if (covered) for (const { place, x } of before) place.x = x;
};

const partsOf = (figures: Figure[]) => {
  const pick = (test: (figure: Figure) => boolean) => figures.filter(test);
  const kind = ({ members: [node] }: Figure) => node.kind;
  const role = ({ members: [node] }: Figure) =>
    node.kind === "run" ? node.run.role_kind : null;
  return {
    task: pick(({ id }) => id === TASK),
    people: pick((figure) => kind(figure) === "person"),
    asks: pick((figure) => ["question", "consent"].includes(kind(figure))),
    runs: pick((figure) => role(figure) === "participant"),
    judges: pick((figure) => role(figure) === "goal_judge"),
    dreaming: pick((figure) => role(figure) === "dreaming"),
    claims: pick((figure) => kind(figure) === "claim"),
    artifacts: pick((figure) => kind(figure) === "artifact"),
    candidates: pick((figure) => kind(figure) === "candidate"),
  };
};

const agentOf = ({ members: [node] }: Figure): string =>
  (node as RunNode).run.agent_id;

/**
 * Puts the Runs above and below the Task. Those of one Agent stay together,
 * and one with most of the Runs takes both sides.
 */
const seat = (runs: Figure[]): [Figure[], Figure[]] => {
  const sides: [Figure[], Figure[]] = [[], []];
  const half = Math.ceil(runs.length / 2);
  const byAgent = new Map<string, Figure[]>();
  for (const figure of runs) {
    const agent = agentOf(figure);
    byAgent.set(agent, [...(byAgent.get(agent) ?? []), figure]);
  }
  for (const group of byAgent.values()) {
    const [above, below] = sides;
    const parts =
      group.length > half && runs.length > 3
        ? [group.slice(0, half), group.slice(half)]
        : [group];
    for (const part of parts)
      (above.length <= below.length ? above : below).push(...part);
  }
  return sides;
};

/** How flat the ways around the Task are; 2 would be an ellipse. */
const FLATNESS = 2.5;
const on = (orbit: Point, u: number): Point => {
  const rise = (1 - Math.min(1, Math.abs(u)) ** FLATNESS) ** (1 / FLATNESS);
  return { x: u * orbit.x, y: orbit.y * rise };
};
type Arc = { us: number[]; lengths: number[]; length: number };
const arcOf = (orbit: Point, reach: number): Arc => {
  const us = range(201).map((index) => -reach + (2 * reach * index) / 200);
  const steps = us.map((u, index) => {
    if (index === 0) return 0;
    const a = on(orbit, us[index - 1]);
    const b = on(orbit, u);
    return Math.hypot(b.x - a.x, b.y - a.y);
  });
  const lengths = [...cumsum(steps)];
  return { us, lengths, length: lengths[200] };
};
/** Things of different widths along an arc, with the same gap between them. */
const spread = ({ us, lengths, length }: Arc, widths: number[]): number[] => {
  const taken = sum(widths);
  const gap = Math.min(
    (length - taken) / Math.max(1, widths.length - 1),
    // Two of them look lost at the far ends.
    length / (widths.length + 1),
  );
  let from = (length - taken - gap * (widths.length - 1)) / 2;
  return widths.map((width) => {
    const want = Math.min(length, Math.max(0, from + width / 2));
    from += width + gap;
    const index = Math.min(200, Math.max(1, bisectLeft(lengths, want)));
    const [low, high] = [lengths[index - 1], lengths[index]];
    const part = high > low ? (want - low) / (high - low) : 0;
    return us[index - 1] + part * (us[index] - us[index - 1]);
  });
};

const besideOf = (
  figure: Figure,
  links: Link[],
  places: ReadonlyMap<string, Place>,
): number | undefined => {
  return mean(
    links.filter(({ to, layer }) => to === figure.id && layer === "judgment"),
    ({ from }) => places.get(from)?.y,
  );
};

/** What a link has to know about the figures at its ends. */
export type End = Point & Box & { round: boolean; hub: boolean };

/** How far it is from the middle of a figure to its rim, in one direction. */
const rim = ({ w, h, round: circle, hub }: End, dx: number, dy: number) => {
  if (hub) return rimOfHub(Math.abs(dx), Math.abs(dy), w / 2 + 7);
  if (circle) return Math.max(w, h) / 2;
  return Math.min(
    w / 2 / Math.max(Math.abs(dx), 1e-6),
    h / 2 / Math.max(Math.abs(dy), 1e-6),
  );
};

/** The same for the Task, whose corners are round. */
const rimOfHub = (dx: number, dy: number, half: number): number => {
  const flat = half / Math.max(dx, dy);
  const corner = HUB_CORNER + 7;
  const start = half - corner;
  if (Math.min(dx, dy) * flat <= start) return flat;
  const toward = (dx + dy) * start;
  return toward + Math.sqrt(toward ** 2 - 2 * start ** 2 + corner ** 2);
};

/** How many points a link's way is drawn with. */
export const WAY = 28;
/**
 * The way of a link. Links between the same two figures bend apart, and one
 * that would cross the Task goes around it.
 */
export const wayOf = (slot: number, a: End, z: End, hub: End): Point[] => {
  const dx = z.x - a.x;
  const dy = z.y - a.y;
  const length = Math.hypot(dx, dy) || 1;
  const normal = { x: -dy / length, y: dx / length };
  const bent = (bend: number): Point[] => {
    const c = {
      x: (a.x + z.x) / 2 + normal.x * bend * 2,
      y: (a.y + z.y) / 2 + normal.y * bend * 2,
    };
    const toA = Math.hypot(c.x - a.x, c.y - a.y) || 1;
    const toZ = Math.hypot(c.x - z.x, c.y - z.y) || 1;
    const fromA = { x: (c.x - a.x) / toA, y: (c.y - a.y) / toA };
    const fromZ = { x: (c.x - z.x) / toZ, y: (c.y - z.y) / toZ };
    const ra = Math.min(rim(a, fromA.x, fromA.y) + 2, length * 0.4);
    const rz = Math.min(rim(z, fromZ.x, fromZ.y) + 3, length * 0.4);
    const s = { x: a.x + fromA.x * ra, y: a.y + fromA.y * ra };
    const e = { x: z.x + fromZ.x * rz, y: z.y + fromZ.y * rz };
    return range(WAY + 1).map((index) => {
      const q = index / WAY;
      const m = 1 - q;
      return {
        x: m * m * s.x + 2 * m * q * c.x + q * q * e.x,
        y: m * m * s.y + 2 * m * q * c.y + q * q * e.y,
      };
    });
  };
  const base = Math.min(6 + slot * 9, length * 0.2);
  let way = bent(base);
  if (a.hub || z.hub) return way;
  const clears = () =>
    way.every(({ x, y }) => Math.hypot(x - hub.x, y - hub.y) > hub.w / 2 + 16);
  // The normal points up or down depending on which end comes first.
  const up = normal.y < 0 || (normal.y === 0 && normal.x < 0) ? 1 : -1;
  const turn = (a.y + z.y) / 2 > hub.y ? -up : up;
  for (let step = 1; step <= 40 && !clears(); step += 1)
    way = bent(turn * (base + step * 6));
  return way;
};
