import { useQuery } from "@tanstack/react-query";
import { queries } from "../api/queries";
import type { TaskRun } from "../api/types";
import { taskWords } from "../tasks/copy";
import { useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";

/** What to call the Agent of a Run outside of its Task. */
export const useAgentName = (): ((
  agent: string,
  role?: TaskRun["role_kind"],
) => string) => {
  const words = useCopy(taskWords);
  const { workspace } = useWorkspace();
  const agents = useQuery(queries.agents(workspace.id)).data;
  return (id, role = "participant") => {
    if (role === "goal_judge") return words.judge;
    if (role === "dreaming") return words.dreaming;
    if (!agents) return "…";
    // Only an Agent that was made for one Task is on no list.
    return agents.find((agent) => agent.id === id)?.name ?? words.specialist;
  };
};
