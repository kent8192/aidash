import { selfHostedPlanConnections } from "@slots/plan-connections";
import { useWorkspace } from "../workspaces/context";
import { offersPlanConnection } from "../workspaces/model";

/** Whether the person can pay with their own ChatGPT Plan in this Workspace. */
export function usePlanOffer(): boolean {
  const { workspace, identity } = useWorkspace();
  return selfHostedPlanConnections && offersPlanConnection(workspace, identity);
}
