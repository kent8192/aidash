import {
  shapeName,
  type QueuedShape,
  type Shape,
  type Topology,
} from "./document.ts";
export type Region = {
  name: string;
  why: string;
  ids: string[];
  children: Region[];
  rounds?: number;
  copies?: number;
  queue?: string;
  source: Shape;
};
const isQueuedShape = (value: unknown): value is QueuedShape =>
  typeof value === "object" &&
  value !== null &&
  "queue" in value &&
  typeof (value as QueuedShape).queue === "string" &&
  "body" in value;
export function region(shape: Shape): Region {
  const queue =
    "parallel" in shape && !Array.isArray(shape.parallel)
      ? shape.parallel.queue
      : undefined;
  let children: Region[] = [];
  if ("series" in shape) {
    children = shape.series.map(region);
  } else if ("parallel" in shape) {
    children = Array.isArray(shape.parallel)
      ? shape.parallel.map(region)
      : [region(shape.parallel.body)];
  } else if ("overlay" in shape) {
    children = shape.overlay.map(region);
  } else if ("substitute" in shape) {
    children = [shape.substitute.in, shape.substitute.with].map(region);
  } else if ("loop" in shape) {
    children = [region(shape.loop.body)];
  } else if ("star" in shape) {
    children = shape.star.spokes.filter(isQueuedShape).map((spoke) => {
      const bodyRegion = region(spoke.body);
      if (bodyRegion.queue !== undefined) {
        return {
          source: spoke.body,
          name: "queue",
          why: spoke.body.why,
          ids: [],
          children: [bodyRegion],
          queue: spoke.queue,
        };
      }
      return { ...bodyRegion, queue: spoke.queue };
    });
  }
  const ids =
    "one" in shape
      ? [shape.one]
      : "chain" in shape
        ? shape.chain
        : "star" in shape
          ? [
              shape.star.hub,
              ...shape.star.spokes.filter(
                (spoke): spoke is string => typeof spoke === "string",
              ),
            ]
          : "ring" in shape
            ? shape.ring.order
            : "tree" in shape
              ? [
                  shape.tree.root,
                  ...Object.keys(shape.tree.children),
                  ...Object.values(shape.tree.children).flat(),
                ]
              : "board" in shape
                ? shape.board.members
                : "mesh" in shape
                  ? shape.mesh.members
                  : [];
  return {
    source: shape,
    name: shapeName(shape),
    why: shape.why,
    ids: [...new Set(ids)],
    children,
    queue,
    rounds:
      "loop" in shape
        ? shape.loop.rounds
        : "ring" in shape
          ? shape.ring.rounds
          : undefined,
  };
}
export type Point = { x: number; y: number };
export function layout(doc: Topology) {
  const positions = new Map<string, Point>();
  const regions: {
    path: string;
    shape: Region;
    x: number;
    y: number;
    width: number;
    height: number;
  }[] = [];
  const members = new Set(doc.participants.map((p) => p.id));
  const root = region(doc.shape);
  const aliases = new Map<string, string>();
  if (members.size > 80) {
    const definitions = new Map(doc.participants.map((m) => [m.id, m]));
    function memberIds(r: Region): string[] {
      return [...r.ids, ...r.children.flatMap(memberIds)];
    }
    function signature(r: Region) {
      const ids = [...new Set(memberIds(r))],
        index = new Map(ids.map((id, i) => [id, i]));
      function names(value: unknown): unknown {
        if (typeof value === "string")
          return index.has(value) ? { slot: index.get(value) } : value;
        if (Array.isArray(value)) return value.map(names);
        if (value && typeof value === "object")
          return Object.fromEntries(
            Object.entries(value).map(([key, val]) => [
              index.has(key) ? "slot:" + index.get(key) : key,
              key === "why" ? val : names(val),
            ]),
          );
        return value;
      }
      return JSON.stringify([
        r.queue ?? null,
        names(r.source),
        ids.map((id) => ({ ...definitions.get(id), id: undefined })),
        doc.threads
          .filter((l) => l.participants.every((id) => index.has(id)))
          .map((l) => names({ ...l, id: undefined })),
      ]);
    }
    function stack(r: Region) {
      if (r.name === "parallel") {
        const groups = new Map<string, Region>();
        for (const child of r.children) {
          const key = signature(child),
            existing = groups.get(key);
          if (existing) {
            existing.copies = (existing.copies ?? 1) + 1;
            const representatives = memberIds(existing);
            memberIds(child).forEach((id, i) => {
              if (id !== representatives[i])
                aliases.set(id, representatives[i]);
            });
          } else groups.set(key, child);
        }
        r.children = [...groups.values()];
      }
      r.children.forEach(stack);
    }
    stack(root);
  }
  function place(
    r: Region,
    x: number,
    y: number,
    path: string,
  ): { width: number; height: number } {
    const visible = r.ids.filter((id) => members.has(id) && !positions.has(id));
    const cols = Math.min(4, Math.max(1, Math.ceil(Math.sqrt(visible.length))));
    let height = 76,
      width = 240;
    visible.forEach((id, i) =>
      positions.set(id, {
        x: x + 120 + (i % cols) * 208,
        y: y + 100 + Math.floor(i / cols) * 104,
      }),
    );
    if (visible.length) {
      width = 32 + cols * 208;
      height = 76 + Math.ceil(visible.length / cols) * 104;
    }
    r.children.forEach((child, i) => {
      const size = place(child, x + 16, y + height, path + "." + i);
      width = Math.max(width, size.width + 32);
      height += size.height + 16;
    });
    regions.push({ path, shape: r, x, y, width, height });
    return { width, height };
  }
  const size = place(root, 0, 0, "0");
  function positionFor(id: string): Point | undefined {
    const seen = new Set<string>();
    while (!positions.has(id) && aliases.has(id) && !seen.has(id)) {
      seen.add(id);
      id = aliases.get(id)!;
    }
    return positions.get(id);
  }
  return { positions, positionFor, regions: regions.reverse(), ...size };
}
// Interfaces follow the composition operators, including substituted back pairs.
type Ports = {
  entry: string[];
  exit: string[];
  backs: [string, string, number][];
};
export function roundLabels(
  doc: Pick<Topology, "shape" | "entry_points" | "exit_points">,
) {
  function expand(s: Shape): Ports {
    if ("parallel" in s && !Array.isArray(s.parallel))
      return expand(s.parallel.body);
    if ("series" in s || "parallel" in s || "overlay" in s) {
      const list =
        "series" in s
          ? s.series
          : "parallel" in s
            ? (s.parallel as Shape[])
            : s.overlay;
      const parts = list.map(expand);
      const entry =
        "parallel" in s
          ? parts.flatMap((p) => p.entry)
          : (parts[0]?.entry ?? []);
      const exit =
        "parallel" in s
          ? parts.flatMap((p) => p.exit)
          : (("series" in s ? parts.at(-1) : parts[0])?.exit ?? []);
      return { entry, exit, backs: parts.flatMap((p) => p.backs) };
    }
    if ("substitute" in s) {
      const { replace } = s.substitute,
        base = expand(s.substitute.in),
        child = expand(s.substitute.with);
      const rewrite = (ids: string[], withIds: string[]) =>
        ids.flatMap((id) => (id === replace ? withIds : [id]));
      const backs: Ports["backs"] = [...child.backs];
      for (const [a, b, n] of base.backs)
        for (const from of rewrite([a], child.exit))
          for (const to of rewrite([b], child.entry)) backs.push([from, to, n]);
      return {
        entry: rewrite(base.entry, child.entry),
        exit: rewrite(base.exit, child.exit),
        backs,
      };
    }
    if ("loop" in s) {
      const body = expand(s.loop.body);
      if (body.entry.length === 1 && body.exit.length === 1)
        body.backs.push([body.exit[0], body.entry[0], s.loop.rounds]);
      return body;
    }
    if ("mesh" in s || "board" in s) {
      const local = "mesh" in s ? s.mesh : s.board;
      return {
        entry:
          local.entry_points ??
          doc.entry_points.filter((id) => local.members.includes(id)),
        exit:
          local.exit_points ??
          doc.exit_points.filter((id) => local.members.includes(id)),
        backs: [],
      };
    }
    if ("chain" in s)
      return { entry: s.chain.slice(0, 1), exit: s.chain.slice(-1), backs: [] };
    if ("ring" in s) {
      const [first] = s.ring.order,
        last = s.ring.order.at(-1);
      return {
        entry: [first],
        exit: [first],
        backs: last ? [[last, first, s.ring.rounds]] : [],
      };
    }
    if ("star" in s) {
      const backs = s.star.spokes.flatMap((spoke) =>
        typeof spoke === "string" ? [] : expand(spoke.body).backs,
      );
      return { entry: [s.star.hub], exit: [s.star.hub], backs };
    }
    const id = "tree" in s ? s.tree.root : s.one;
    return { entry: [id], exit: [id], backs: [] };
  }
  const backs = new Map(
    expand(doc.shape).backs.map(([a, b, n]) => [JSON.stringify([a, b]), n]),
  );
  return (a: string, b: string) => backs.get(JSON.stringify([a, b]));
}
