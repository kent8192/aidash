import {
  engineObstacle,
  workingEngine,
  type EngineSupply,
} from "../agents/engine.ts";
import type {
  Agent,
  AgentEngine,
  Task,
  TaskDetail,
  TaskRun,
} from "../api/types.ts";
import { repairOf, type Repair } from "../setup/model.ts";

/** The Task that was started last. */
export function newestTask(tasks: Task[]): Task | undefined {
  return tasks.reduce<Task | undefined>(
    (newest, task) =>
      !newest || task.created_at > newest.created_at ? task : newest,
    undefined,
  );
}
/**
 * The Agents that a Task gets when nobody picks any: those of the newest Task
 * here that still exist, or all of them. The server goes by the same rule.
 */
export function usualAgents(
  agents: Agent[],
  newest: Pick<TaskDetail, "runs"> | undefined,
): Agent[] {
  const took = new Set(
    (newest?.runs ?? [])
      .filter(({ role_kind }: TaskRun) => role_kind === "participant")
      .map(({ agent_id }) => agent_id),
  );
  const again = agents.filter(({ id }) => took.has(id));
  return again.length > 0 ? again : agents;
}

/** What starting a Task takes, the way things are. */
type Start =
  /** `named` is whether the server would choose other Agents by itself. */
  | { kind: "start"; agents: Agent[]; named: boolean }
  /** Something can do the work, but no Agent uses it yet. */
  | { kind: "make_agent"; engine: AgentEngine }
  | { kind: "set_up"; repair: Repair | null };
export function startOf({
  agents,
  picked,
  newest,
  supply,
}: {
  agents: Agent[];
  /** Ids of the Agents that the person picked. */
  picked: string[];
  newest: Pick<TaskDetail, "runs"> | undefined;
  supply: EngineSupply;
}): Start {
  const able = (some: Agent[]) =>
    some.filter(({ engine }) => engineObstacle(engine, supply) === null);
  const chosen = agents.filter(({ id }) => picked.includes(id));
  if (chosen.length > 0)
    return able(chosen).length > 0
      ? { kind: "start", agents: chosen, named: true }
      : { kind: "set_up", repair: repairOf(chosen, supply) };
  const usual = usualAgents(agents, newest);
  const here = able(usual);
  // One that cannot start would only hold a place in the Task.
  if (here.length > 0)
    return {
      kind: "start",
      agents: here,
      named: here.length < usual.length,
    };
  const others = able(agents);
  if (others.length > 0) return { kind: "start", agents: others, named: true };
  const engine = workingEngine(supply);
  return engine
    ? { kind: "make_agent", engine }
    : { kind: "set_up", repair: repairOf(usual, supply) };
}
