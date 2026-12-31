import {
  engineObstacle,
  workingEngine,
  type EngineSupply,
} from "../agents/engine.ts";
import type { Agent, AgentEngine } from "../api/types.ts";
import { repairOf, type Repair } from "../setup/model.ts";

/** What starting a Task takes, the way things are. */
type Start =
  /** `named` is whether the server would choose other Agents by itself. */
  | { kind: "start"; agents: Agent[]; named: boolean }
  /** Something can do the work, but no Agent uses it yet. */
  | { kind: "make_agent"; engine: AgentEngine }
  | { kind: "set_up"; repair: Repair | null };
export const startOf = ({
  agents,
  picked,
  supply,
}: {
  agents: Agent[];
  /** Ids of the Agents that the person picked. Without any, all take part. */
  picked: string[];
  supply: EngineSupply;
}): Start => {
  const able = (some: Agent[]) =>
    some.filter(({ engine }) => engineObstacle(engine, supply) === null);
  const chosen = agents.filter(({ id }) => picked.includes(id));
  if (chosen.length > 0)
    return able(chosen).length > 0
      ? { kind: "start", agents: chosen, named: true }
      : { kind: "set_up", repair: repairOf(chosen, supply) };
  const here = able(agents);
  // One that cannot start would only hold a place in the Task.
  if (here.length > 0)
    return {
      kind: "start",
      agents: here,
      named: here.length < agents.length,
    };
  const engine = workingEngine(supply);
  return engine
    ? { kind: "make_agent", engine }
    : { kind: "set_up", repair: repairOf(agents, supply) };
};
