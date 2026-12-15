import type { PlannedTask, TaskPlanSnapshot } from "./api";

export type Dependency = PlannedTask["dependencies"][number];
export type Edge = {
  from: string;
  to: string;
  requirements: { receiver: string; dependency: Dependency }[];
};

export function dependencyEdges(
  entries: TaskPlanSnapshot["plan"]["entries"],
  open: ReadonlySet<string>,
) {
  const tasks = Object.values(entries).filter((entry) => !entry.retired);
  const representative = (id: string) => {
    let visible = id;
    let parent = entries[id]?.task.parent;
    while (parent && entries[parent]) {
      if (!open.has(parent)) visible = parent;
      parent = entries[parent].task.parent;
    }
    return visible;
  };
  const groups = new Map<string, Edge>();
  for (const { task } of tasks)
    for (const dependency of task.dependencies) {
      const from = representative(dependency.producer);
      const to = representative(task.id);
      if (!entries[from] || entries[from].retired || from === to) continue;
      const key = JSON.stringify([from, to]);
      const edge = groups.get(key) ?? { from, to, requirements: [] };
      edge.requirements.push({ receiver: task.id, dependency });
      groups.set(key, edge);
    }
  return [...groups.values()];
}

type Port = { x: number; y: number };

export const DEPENDENCY_LABEL_WIDTH = 128;
const LANE_WIDTH = DEPENDENCY_LABEL_WIDTH + 12;
const LABEL_HALF_HEIGHT = 12;
const GUTTER_MARGIN = 12;

export function routeDependencies(
  edges: readonly Edge[],
  ports: ReadonlyMap<string, Port>,
) {
  const lanes: { start: number; end: number }[][] = [];
  const routes = edges.flatMap((edge) => {
    const from = ports.get(edge.from);
    const to = ports.get(edge.to);
    if (!from || !to) return [];
    const y = (from.y + to.y) / 2;
    const label = { start: y - LABEL_HALF_HEIGHT, end: y + LABEL_HALF_HEIGHT };
    const start = Math.min(from.y, to.y, label.start);
    const end = Math.max(from.y, to.y, label.end);
    let lane = lanes.findIndex((used) =>
      used.every((interval) => interval.end < start || end < interval.start),
    );
    if (lane < 0) {
      lane = lanes.length;
      lanes.push([]);
    }
    lanes[lane].push({ start, end });
    const x = GUTTER_MARGIN + LANE_WIDTH * lane + DEPENDENCY_LABEL_WIDTH / 2;
    return [
      { edge, line: `M${from.x},${from.y} H${x} V${to.y} H${to.x}`, x, y },
    ];
  });
  return {
    routes,
    gutter: lanes.length ? lanes.length * LANE_WIDTH + GUTTER_MARGIN : 0,
  };
}
