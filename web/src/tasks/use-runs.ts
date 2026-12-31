import { useQuery } from "@tanstack/react-query";
import { queries } from "../api/queries";
import type { TaskRun } from "../api/types";
import { shortId } from "../format";
import { useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";
import type { RunEngine } from "./context";
import { taskWords } from "./copy";
import { runNames } from "./model";

/** What to call the Runs of a Task, and what each of them works with. */
export const useRuns = (
  runs: TaskRun[],
): {
  names: ReadonlyMap<string, string>;
  agentName: (id: string) => string;
  engines: ReadonlyMap<string, RunEngine>;
} => {
  const words = useCopy(taskWords);
  const { workspace } = useWorkspace();
  const agents = useQuery(queries.agents(workspace.id)).data;
  const agentOf = (id: string) => agents?.find((agent) => agent.id === id);
  // A specialist is made for this Task only, so no list has it.
  const specialists = new Set(
    runs
      .filter((run) => run.is_task_local_specialist)
      .map((run) => run.agent_id),
  );
  const agentName = (id: string) =>
    agentOf(id)?.name ?? (specialists.has(id) ? words.specialist : shortId(id));
  // Its Agent's name, or its part in the Task when it has no Agent.
  const names = runNames(runs, (run) => {
    if (run.role_kind === "goal_judge") return words.judge;
    if (run.role_kind === "dreaming") return words.dreaming;
    return agentName(run.agent_id);
  });
  const engines = new Map(
    runs.map((run) => [run.id, { kind: run.engine_kind }]),
  );
  return { names, agentName, engines };
};
