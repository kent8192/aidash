import type { Topology } from "./document.ts";

export type Point = { x: number; y: number };
const columnWidth = 232;
const rowHeight = 116;
export const threadLabelWidth = 88;

export function layout(doc: Topology) {
  const positions = new Map<string, Point>();
  const participants = doc.participants.map(({ id }) => id);
  const known = new Set(participants);
  const frames: {
    queue: string;
    x: number;
    y: number;
    width: number;
    height: number;
  }[] = [];
  let width = 256;
  let y = 16;

  function place(ids: string[], queue?: string) {
    if (!ids.length) return;
    const columns = Math.min(4, Math.ceil(Math.sqrt(ids.length)));
    ids.forEach((id, index) =>
      positions.set(id, {
        x: 16 + columnWidth * (0.5 + (index % columns)),
        y: y + 48 + rowHeight * (0.5 + Math.floor(index / columns)),
      }),
    );
    const bounds = {
      x: 16,
      y,
      width: columnWidth * columns,
      height: 48 + rowHeight * Math.ceil(ids.length / columns),
    };
    if (queue !== undefined) frames.push({ queue, ...bounds });
    y += bounds.height + 16;
    width = Math.max(width, bounds.width + 32);
  }

  for (const queue of doc.load_balancing ?? []) {
    place(
      [...new Set(queue.members ?? [])].filter(
        (id) => known.has(id) && !positions.has(id),
      ),
      queue.queue,
    );
  }
  place(participants.filter((id) => !positions.has(id)));

  // The button sits above its mark. The drop target covers both.
  const reserved = [...positions.values()].map(({ x, y }) => ({
    x,
    y,
    halfWidth: 64,
    halfHeight: 30,
  }));
  function reserveLabel(ideal: Point) {
    const halfWidth = threadLabelWidth / 2;
    const halfHeight = 20;
    const x = Math.max(halfWidth, Math.min(ideal.x, width - halfWidth));
    for (let i = 0; ; i++) {
      const offset = Math.ceil(i / 2) * (i % 2 ? -1 : 1) * 2 * halfHeight;
      const cy = ideal.y - 9 + offset;
      if (
        cy < halfHeight ||
        reserved.some(
          (box) =>
            Math.abs(x - box.x) < halfWidth + box.halfWidth &&
            Math.abs(cy - box.y) < halfHeight + box.halfHeight,
        )
      )
        continue;
      reserved.push({ x, y: cy, halfWidth, halfHeight });
      y = Math.max(y, cy + halfHeight + 8);
      return { x, y: cy + 9 };
    }
  }

  const edges = doc.threads.flatMap((thread) => {
    const members = [...new Set(thread.participants)].flatMap((id) => {
      const position = positions.get(id);
      return position ? [{ id, ...position }] : [];
    });
    const [first, second] = members;
    if (!first) return [];
    const centroid = {
      x: members.reduce((sum, p) => sum + p.x, 0) / members.length,
      y: members.reduce((sum, p) => sum + p.y, 0) / members.length,
    };
    if (!second) {
      const label = reserveLabel({ x: first.x, y: first.y - 70 });
      const endY = first.y + (label.y < first.y ? -17 : 17);
      const controlY = (4 * label.y - endY) / 3;
      return [
        {
          thread,
          point: false,
          label,
          segments: [
            {
              from: first.id,
              to: first.id,
              path: `M${first.x - 16},${endY} C${first.x - 54},${controlY} ${first.x + 54},${controlY} ${first.x + 16},${endY}`,
              marksAt: () => ({ ...label, angle: 0 }),
            },
          ],
        },
      ];
    }

    const point = members.length >= 3;
    const label = reserveLabel({
      x: centroid.x,
      y: centroid.y - (point ? 34 : 0),
    });
    const segments = (point ? members : [first]).map((member) => {
      const end = point ? label : second;
      const bend = point
        ? { x: (member.x + end.x) / 2, y: (member.y + end.y) / 2 }
        : { x: 2 * label.x - centroid.x, y: 2 * label.y - centroid.y };
      return {
        from: member.id,
        to: point ? undefined : second.id,
        path: `M${member.x},${member.y} Q${bend.x},${bend.y} ${end.x},${end.y}`,
        marksAt: (t: number) => {
          const u = 1 - t;
          return {
            x: u * u * member.x + 2 * u * t * bend.x + t * t * end.x,
            y: u * u * member.y + 2 * u * t * bend.y + t * t * end.y,
            angle:
              (Math.atan2(
                u * (bend.y - member.y) + t * (end.y - bend.y),
                u * (bend.x - member.x) + t * (end.x - bend.x),
              ) *
                180) /
              Math.PI,
          };
        },
      };
    });
    return [{ thread, point, label, segments }];
  });

  return { positions, frames, edges, width, height: Math.max(100, y) };
}
