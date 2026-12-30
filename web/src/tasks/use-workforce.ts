import { useQuery, useQueryClient } from "@tanstack/react-query";
import type { EngineSupply } from "../agents/engine";
import { useEngineSupply } from "../agents/use-engine-supply";
import { queries } from "../api/queries";
import type { Agent } from "../api/types";
import { useTenant } from "../tenants/context";
import { usesPersonalSignIn } from "../tenants/model";
import { useWorkspace } from "../workspaces/context";
import { newestTask } from "./start-model";

/** Who can work here, on what, and who worked on the newest Task. */
export function useWorkforce() {
  const client = useQueryClient();
  const { tenant } = useTenant();
  const { workspace } = useWorkspace();
  const agents = useQuery(queries.agents(workspace.id));
  const models = useQuery(queries.models(workspace.id)).data;
  const connections = useQuery(queries.connections(workspace.id)).data;
  const latest = newestTask(useQuery(queries.tasks(workspace.id)).data ?? []);
  const newest = useQuery({
    ...queries.task(workspace.id, latest?.id ?? ""),
    enabled: latest !== undefined,
    // Only its Agents matter here, and those hardly ever change.
    refetchInterval: false,
  }).data;
  return {
    agents,
    models,
    newest,
    supply: useEngineSupply(models, connections),
    /** The state on the server, for a decision that a stale one would spoil. */
    async read(): Promise<{ agents: Agent[]; supply: EngineSupply }> {
      const [agents, models, connections, profiles] = await Promise.all([
        client.fetchQuery({ ...queries.agents(workspace.id), staleTime: 0 }),
        client.fetchQuery({ ...queries.models(workspace.id), staleTime: 0 }),
        client.fetchQuery({
          ...queries.connections(workspace.id),
          staleTime: 0,
        }),
        usesPersonalSignIn(tenant.kind)
          ? client.fetchQuery({ ...queries.profiles(tenant.id), staleTime: 0 })
          : [],
      ]);
      return {
        agents,
        supply: { kind: tenant.kind, models, connections, profiles },
      };
    },
  };
}
