/** The three Budgets that every model call has to fit under. */
import type * as Api from "../../src/api/types.ts";
import type { World } from "./world.ts";

const hasRoom = (limit: number | null, used: number) =>
  limit === null || used < limit;
const usedOf = ({
  spent_nanocredits,
  reserved_nanocredits,
}: Pick<Api.Allowance, "spent_nanocredits" | "reserved_nanocredits">) =>
  spent_nanocredits + reserved_nanocredits;

/** Runs that waited for money go on once all three Budgets have room. */
export function wakeParked(world: World, tenant: string): void {
  const rows = world.workspaces.filter(({ tenant_id }) => tenant_id === tenant);
  const whole = rows.reduce(
    (sum, { id }) => sum + usedOf(world.shelves[id].usage.workspace),
    0,
  );
  const limit =
    world.tenants.find(({ id }) => id === tenant)?.monthly_budget_nanocredits ??
    null;
  if (!hasRoom(limit, whole)) return;
  for (const row of rows) {
    const { usage, tasks } = world.shelves[row.id];
    if (!hasRoom(row.monthly_budget_nanocredits, usedOf(usage.workspace)))
      continue;
    for (const task of tasks) {
      const spent = usage.tasks.find(({ task_id }) => task_id === task.id);
      if (!hasRoom(task.budget_limit_nanocredits, spent ? usedOf(spent) : 0))
        continue;
      for (const run of task.runs)
        if (run.wait_reason === "budget")
          Object.assign(run, { phase: "ready", wait_reason: null });
    }
  }
}
