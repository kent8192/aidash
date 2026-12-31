import { useQueryClient } from "@tanstack/react-query";
import { useNavigate, useParams } from "@tanstack/react-router";
import { queries } from "../api/queries";
import { useTenant } from "../tenants/context";
import { startingWorkspace } from "./model";

/** Goes on to another Workspace from one this person cannot open any more. */
export const useWorkspaceExit = (): ((workspace: string) => Promise<void>) => {
  const { tenant, workspaces } = useTenant();
  const client = useQueryClient();
  const navigate = useNavigate();
  const { ws } = useParams({ strict: false });
  return async (workspace) => {
    const next = startingWorkspace(
      workspaces.filter(({ id }) => id !== workspace),
    );
    // Leave first: the address of a Workspace out of reach opens nothing.
    if (ws === workspace)
      await (next
        ? navigate({ to: "/w/$ws/tasks", params: { ws: next.id } })
        : navigate({
            to: "/t/$tenant/settings",
            params: { tenant: tenant.id },
          }));
    client.setQueryData(queries.workspaces().queryKey, (known) =>
      known?.filter(({ id }) => id !== workspace),
    );
  };
};
