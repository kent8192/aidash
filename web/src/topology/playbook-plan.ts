import type {
  Departure,
  EntityRef,
  FilledSeat,
  PendingTask,
  PlaybookView,
} from "../generated/models";

/** The projection shared by the Graph View and Kanban card. */
export type PlaybookPlanView = PlaybookView;

/** The Task a departure is about, when its key names one. */
export function departureTask(
  departure: Pick<Departure, "key" | "playbook">,
): string | null {
  const { key, playbook } = departure;
  const at = key.indexOf(":");
  const rest = at < 0 ? "" : key.slice(at + 1);
  if (!rest) return null;
  if (key.startsWith("task_removed:"))
    return rest.startsWith(playbook.id + ".")
      ? rest.slice(playbook.id.length + 1)
      : rest;
  if (
    key.startsWith("seat_") ||
    key.startsWith("structure_changed:") ||
    key.startsWith("task_changed:")
  )
    return rest.split("/")[0];
  if (key.startsWith("task_added:")) return rest;
  return null;
}

export type DepartureGroup = {
  playbook: EntityRef;
  task: string | null;
  changes: Departure[];
  filled: FilledSeat[];
  statuses: PendingTask[];
};

export function groupDepartures(plan: PlaybookPlanView): DepartureGroup[] {
  const groups = new Map<string, DepartureGroup>();
  function groupFor(playbook: EntityRef, task: string | null): DepartureGroup {
    const key = JSON.stringify([playbook.id, playbook.version, task]);
    const existing = groups.get(key);
    if (existing) return existing;
    const group: DepartureGroup = {
      playbook,
      task,
      changes: [],
      filled: [],
      statuses: [],
    };
    groups.set(key, group);
    return group;
  }
  for (const change of plan.departures)
    groupFor(change.playbook, departureTask(change)).changes.push(change);
  for (const seat of plan.seat_filled)
    groupFor(seat.playbook, departureTask(seat)).filled.push(seat);
  for (const task of plan.tasks)
    groupFor(task.playbook, task.task).statuses.push(task);
  return [...groups.values()];
}
