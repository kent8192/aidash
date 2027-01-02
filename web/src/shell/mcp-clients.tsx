import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { PlugZap } from "lucide-react";
import { useState } from "react";
import { api } from "../api/client";
import { messageOf } from "../api/errors";
import { queries } from "../api/queries";
import type { AuthorizedMcpClient, TenantSummary } from "../api/types";
import { Alert, Check } from "../components/patterns";
import { Button } from "../components/ui/button";
import { formatDateTime } from "../format";
import { useTenant } from "../tenants/context";
import { orderTenants } from "../tenants/model";
import { localized, useCopy, useI18n } from "../ui";
import { clientTenantState, toggleClientTenant } from "./mcp-clients-model";

const text = localized(
  {
    title: "MCP clients",
    revoke: "Revoke",
    lastUsed: (time: string) => `Last used ${time}`,
    authorized: (time: string) => `Authorized ${time}`,
    tenantsFor: (name: string) => `Allowed Tenants for ${name}`,
    disabledByAdmin: "Disabled by administrator",
    lastSelectedHint:
      "At least one Tenant must remain selected. Click Revoke to remove all access.",
  },
  {
    title: "MCP クライアント",
    revoke: "取り消す",
    lastUsed: (time) => `最終利用 ${time}`,
    authorized: (time) => `認可日時 ${time}`,
    tenantsFor: (name) => `${name} に許可するテナント`,
    disabledByAdmin: "管理者により無効",
    lastSelectedHint:
      "少なくとも 1 つのテナントを選択したままにする必要があります。すべてのアクセスを取り消すには「取り消す」を押してください。",
  },
);

/** Authorized MCP client sessions for the signed-in person, with per-session Tenant toggles. */
export const McpClientsGroup = () => {
  const copy = useCopy(text);
  const { tenants } = useTenant();
  const query = useQuery(queries.mcpClients());
  if (query.isError || !query.data || query.data.length === 0) return null;
  const visibleTenants = orderTenants(tenants);
  return (
    <section
      data-testid="mcp-clients"
      aria-label={copy.title}
      className="grid gap-2 border-t border-border px-2 py-2.5"
    >
      <span className="flex items-center gap-1.5 text-[11px] text-faint">
        <PlugZap aria-hidden className="size-3.5" />
        {copy.title}
      </span>
      <div className="grid gap-2">
        {query.data.map((client) => (
          <McpClientRow
            key={client.id}
            client={client}
            visibleTenants={visibleTenants}
          />
        ))}
      </div>
    </section>
  );
};

const McpClientRow = ({
  client,
  visibleTenants,
}: {
  client: AuthorizedMcpClient;
  visibleTenants: TenantSummary[];
}) => {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const queryClient = useQueryClient();
  const update = useMutation({
    mutationFn: (selected_tenant_ids: string[]) =>
      api.mcpClients.update(client.id, { selected_tenant_ids }),
    onSuccess: (updated) => {
      queryClient.setQueryData(queries.mcpClients().queryKey, (known) =>
        known?.map((entry) => (entry.id === updated.id ? updated : entry)),
      );
      void queryClient.invalidateQueries(queries.mcpClients());
    },
  });
  const revoke = useMutation({
    mutationFn: () => api.mcpClients.remove(client.id),
    onSuccess: () => {
      queryClient.setQueryData(queries.mcpClients().queryKey, (known) =>
        known?.filter((entry) => entry.id !== client.id),
      );
      void queryClient.invalidateQueries(queries.mcpClients());
    },
  });
  const [optimistic, setOptimistic] = useState<string[] | null>(null);
  const busy = update.isPending || revoke.isPending;
  const error = update.error ?? revoke.error;
  const selectedTenantIds = optimistic ?? client.selected_tenant_ids;
  const onToggle = (tenantId: string) => {
    const next = toggleClientTenant(
      selectedTenantIds,
      visibleTenants,
      tenantId,
    );
    if (!next) return;
    revoke.reset();
    setOptimistic(next);
    update.mutate(next, { onSettled: () => setOptimistic(null) });
  };
  return (
    <article
      aria-label={client.client_name}
      className="grid min-w-0 gap-1.5 rounded-md border border-border bg-surface/60 p-2"
    >
      <div className="flex min-w-0 items-start justify-between gap-2">
        <div className="min-w-0 flex-1">
          <p className="truncate text-xs font-medium text-foreground">
            {client.client_name}
          </p>
          <p
            title={client.client_id}
            className="truncate font-mono text-[11px] text-faint"
          >
            {client.client_id}
          </p>
          <p className="truncate text-[11px] text-muted-foreground">
            {client.last_used_at
              ? copy.lastUsed(formatDateTime(client.last_used_at, locale))
              : copy.authorized(formatDateTime(client.created_at, locale))}
          </p>
        </div>
        <Button
          type="button"
          variant="ghost"
          size="sm"
          className="h-6 shrink-0 px-2 text-xs text-destructive hover:text-destructive"
          disabled={busy}
          onClick={() => {
            update.reset();
            revoke.mutate();
          }}
        >
          {copy.revoke}
        </Button>
      </div>
      <fieldset className="grid min-w-0 gap-1">
        <legend className="sr-only">
          {copy.tenantsFor(client.client_name)}
        </legend>
        {visibleTenants.map((tenant) => {
          const state = clientTenantState(
            selectedTenantIds,
            visibleTenants,
            tenant.id,
          );
          return (
            <Check
              key={tenant.id}
              checked={state.checked}
              disabled={busy || state.disabled}
              title={
                state.reason === "last_selected"
                  ? copy.lastSelectedHint
                  : undefined
              }
              className="text-xs"
              onChange={() => onToggle(tenant.id)}
            >
              <span>{tenant.label}</span>
              {state.reason === "disabled_by_admin" && (
                <span className="ml-1 text-[11px] text-faint">
                  ({copy.disabledByAdmin})
                </span>
              )}
            </Check>
          );
        })}
      </fieldset>
      {error && <Alert>{messageOf(error)}</Alert>}
    </article>
  );
};
