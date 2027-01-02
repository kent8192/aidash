import { useMutation } from "@tanstack/react-query";
import { api } from "../api/client";
import { ConfirmDialog } from "../components/form";
import { useCopy } from "../ui";
import { tenantCopy } from "./copy";
import { useTenantExit } from "./use-exit";

/** Deletes a Shared Tenant once its Owner typed out its name. */
export const DeleteTenantDialog = ({
  tenant,
  close,
}: {
  tenant: { id: string; label: string };
  close: () => void;
}) => {
  const copy = useCopy(tenantCopy);
  const exit = useTenantExit();
  const remove = useMutation({
    mutationFn: () => api.tenants.remove(tenant.id),
    onSuccess: () => exit(tenant.id),
  });
  return (
    <ConfirmDialog
      title={copy.deleteTitle(tenant.label)}
      label={copy.deleteAction}
      typed={{ label: copy.deleteType, value: tenant.label }}
      pending={remove.isPending}
      error={remove.error}
      confirm={() => remove.mutate()}
      close={close}
    >
      <p>{copy.deleteBody}</p>
    </ConfirmDialog>
  );
};
