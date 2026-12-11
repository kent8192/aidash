/** The plan view's Playbook record (#1497 contract §4): what the Thread used
 *  and each change the Conductor made from it. Pure helpers for the Card and
 *  the Graph View panel. */
export type PlaybookUse =
  | "adapted"
  | "as_written"
  | "tenant_configurator"
  | string;
export type PlaybookRef = { id: string; version: string };
export type PlaybookPlanItem = PlaybookRef & { name: string };
export type SeatFilled = {
  kind?: string;
  ref?: string | null;
  description?: string | null;
};
export type PlaybookDeparture = {
  key: string;
  playbook: PlaybookRef;
  description: string;
  reason?: string | null;
  /** `seat_filled` only: the definition the Conductor put in the Open Seat. */
  seat?: SeatFilled | null;
  /** A Playbook Task the plan has not committed yet. */
  status?: "not_started" | "left_out";
};
export type PlaybookPlanView = {
  use: PlaybookUse;
  items: PlaybookPlanItem[];
  departures?: PlaybookDeparture[];
  /** The server may report the seats it filled apart from the changes. */
  seat_filled?: PlaybookDeparture[];
  /** The server may report unstarted Playbook Tasks apart from the changes. */
  tasks?: {
    playbook: PlaybookRef;
    task: string;
    status: "not_started" | "left_out";
  }[];
};

export const isSeatFilled = (departure: PlaybookDeparture): boolean =>
  departure.key.startsWith("seat_filled:") || departure.seat != null;

export function departureStatus(
  departure: PlaybookDeparture,
): "not_started" | "left_out" | null {
  if (departure.status) return departure.status;
  if (departure.key.startsWith("task_not_started:")) return "not_started";
  if (departure.key.startsWith("task_left_out:")) return "left_out";
  return null;
}

/** The Task a departure is about, when its key names one. */
export function departureTask(departure: PlaybookDeparture): string | null {
  const { key } = departure;
  const at = key.indexOf(":");
  const rest = at < 0 ? "" : key.slice(at + 1);
  if (!rest) return null;
  if (key.startsWith("task_removed:"))
    return rest.startsWith(departure.playbook.id + ".")
      ? rest.slice(departure.playbook.id.length + 1)
      : rest;
  if (
    key.startsWith("seat_") ||
    key.startsWith("structure_changed:") ||
    key.startsWith("task_changed:")
  )
    return rest.split("/")[0];
  if (
    key.startsWith("task_added:") ||
    key.startsWith("task_not_started:") ||
    key.startsWith("task_left_out:")
  )
    return rest;
  return null;
}

/** The departures the Card counts: changes, not filled seats or Task status. */
export function departureCount(plan: PlaybookPlanView): number {
  const departures = [...(plan.departures ?? []), ...(plan.seat_filled ?? [])];
  return departures.filter(
    (departure) =>
      !isSeatFilled(departure) && departureStatus(departure) === null,
  ).length;
}

export type DepartureGroup = {
  playbook: PlaybookRef | null;
  task: string | null;
  changes: PlaybookDeparture[];
  filled: PlaybookDeparture[];
  statuses: PlaybookDeparture[];
};

/** Every departure, grouped by Playbook (with several) and then by Task. */
export function groupDepartures(plan: PlaybookPlanView): DepartureGroup[] {
  const several = plan.items.length > 1;
  const groups = new Map<string, DepartureGroup>();
  const departures = [
    ...(plan.departures ?? []),
    ...(plan.seat_filled ?? []),
    ...(plan.tasks ?? []).map(
      (task): PlaybookDeparture => ({
        key: `task_${task.status}:${task.task}`,
        playbook: task.playbook,
        description: "",
        status: task.status,
      }),
    ),
  ];
  for (const departure of departures) {
    const task = departureTask(departure);
    const key =
      (several ? departure.playbook.id : "") + "\u0000" + (task ?? "");
    const group = groups.get(key) ?? {
      playbook: several ? departure.playbook : (plan.items[0] ?? null),
      task,
      changes: [],
      filled: [],
      statuses: [],
    };
    if (isSeatFilled(departure)) group.filled.push(departure);
    else if (departureStatus(departure)) group.statuses.push(departure);
    else group.changes.push(departure);
    groups.set(key, group);
  }
  return [...groups.values()];
}
