import { useQuery, useQueryClient } from "@tanstack/react-query";
import type { EngineSupply } from "../agents/engine";
import { useEngineSupply } from "../agents/use-engine-supply";
import { useHarnesses } from "../agents/use-harnesses";
import { queries } from "../api/queries";
import type { Agent } from "../api/types";
import { useTenant } from "../tenants/context";
import { usesPersonalSignIn } from "../tenants/model";
import { useWorkspace } from "../workspaces/context";

/** Who can work here, and on what. */
export const useWorkforce = () => {
  const client = useQueryClient();
  const { tenant } = useTenant();
  const { workspace } = useWorkspace();
  const harnesses = useHarnesses();
  const agents = useQuery(queries.agents(workspace.id));
  const models = useQuery(queries.models(workspace.id)).data;
  const connections = useQuery(queries.connections(workspace.id)).data;
  return {
    agents,
    models,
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
        supply: {
          kind: tenant.kind,
          models,
          connections,
          profiles,
          harnesses,
        },
      };
    },
  };
};
