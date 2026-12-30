import { useMutation, useQueryClient } from "@tanstack/react-query";
import { toast } from "sonner";
import { api } from "../api/client";
import { queries } from "../api/queries";
import type { TenantPatch, TenantSummary } from "../api/types";
import { useCopy } from "../ui";
import { tenantCopy } from "./copy";

/** Saves Tenant settings and shows the answer everywhere at once. */
export function useTenantUpdate(tenant: TenantSummary) {
  const copy = useCopy(tenantCopy);
  const client = useQueryClient();
  return useMutation({
    mutationFn: (patch: TenantPatch) => api.tenants.update(tenant.id, patch),
    onSuccess(updated) {
      client.setQueryData(queries.tenants().queryKey, (known) =>
        known?.map((entry) => (entry.id === updated.id ? updated : entry)),
      );
      // A new Budget also changes what is left of it.
      void client.invalidateQueries(queries.tenant(tenant.id));
      toast.success(copy.saved);
    },
  });
}
