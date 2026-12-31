import { useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import { queries } from "../api/queries";

/** Goes home from a Tenant that this person cannot open any more. */
export const useTenantExit = (): ((tenant: string) => Promise<void>) => {
  const client = useQueryClient();
  const navigate = useNavigate();
  return async (tenant) => {
    client.setQueryData(queries.workspaces().queryKey, (known) =>
      known?.filter(({ tenant_id }) => tenant_id !== tenant),
    );
    // Leave first: the address of a Tenant out of reach opens nothing.
    await navigate({ to: "/" });
    client.setQueryData(queries.tenants().queryKey, (known) =>
      known?.filter(({ id }) => id !== tenant),
    );
  };
};
