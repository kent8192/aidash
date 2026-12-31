import type { AgentHarness } from "../api/types";
import { useSession } from "../session";
import { harnesses } from "./engine";

/** The External Agents that this deployment can run; nobody is offered another. */
export const useHarnesses = (): AgentHarness[] => {
  const { session } = useSession();
  return harnesses.filter((harness) => session.harnesses.includes(harness));
};
