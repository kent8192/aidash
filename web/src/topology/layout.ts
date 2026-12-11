import type { Topology } from "./document.ts";

export type Point = { x: number; y: number };
const columnWidth = 232;
const rowHeight = 116;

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

  const sharedEdges = new Map<string, number>();
  const edges = doc.threads.flatMap((thread) => {
    const members = [...new Set(thread.participants)].flatMap((id) => {
      const position = positions.get(id);
      return position ? [{ id, ...position }] : [];
    });
    const [first, second] = members;
    if (!first) return [];
    const key = JSON.stringify(members.map(({ id }) => id).sort());
    const index = sharedEdges.get(key) ?? 0;
    sharedEdges.set(key, index + 1);
    const offset =
      index === 0 ? 0 : Math.ceil(index / 2) * (index % 2 ? 1 : -1) * 32;
    const centroid = {
      x: members.reduce((sum, p) => sum + p.x, 0) / members.length,
      y: members.reduce((sum, p) => sum + p.y, 0) / members.length,
    };
    if (!second) {
      const radius = 30 + Math.min(26, Math.abs(offset) / 2);
      const endOffset = radius / Math.SQRT2;
      const endY = first.y - 17;
      const cy = endY - endOffset;
      return [
        {
          thread,
          point: false,
          label: { x: first.x, y: cy - radius },
          segments: [
            {
              from: first.id,
              to: first.id,
              path: `M${first.x - endOffset},${endY} A${radius},${radius} 0 1 1 ${first.x + endOffset},${endY}`,
              marksAt: (t: number) => {
                const angle = 135 + 270 * t;
                const radians = (angle * Math.PI) / 180;
                return {
                  x: first.x + radius * Math.cos(radians),
                  y: cy + radius * Math.sin(radians),
                  angle: angle + 90,
                };
              },
            },
          ],
        },
      ];
    }

    const point = members.length >= 3;
    const length = Math.hypot(second.x - first.x, second.y - first.y);
    const perpendicular = {
      x: (first.y - second.y) / length,
      y: (second.x - first.x) / length,
    };
    const center = {
      x: centroid.x + (point ? offset : perpendicular.x * offset),
      y: centroid.y + (point ? -34 : perpendicular.y * offset),
    };
    const segments = (point ? members : [first]).map((member) => {
      const end = point ? center : second;
      const bend = point
        ? { x: (member.x + end.x) / 2, y: (member.y + end.y) / 2 }
        : center;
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
    const label = point ? center : segments[0].marksAt(0.5);
    return [{ thread, point, label, segments }];
  });

  return { positions, frames, edges, width, height: Math.max(100, y) };
}
