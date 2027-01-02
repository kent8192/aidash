import type { TenantSummary } from "../api/types.ts";

export type VisibleTenantForMcp = Pick<
  TenantSummary,
  "id" | "kind" | "mcp_clients_enabled"
>;

export type ClientTenantDisableReason = "disabled_by_admin" | "last_selected";

export type ClientTenantState = {
  checked: boolean;
  disabled: boolean;
  reason: ClientTenantDisableReason | null;
};

export const isTenantMcpDisabled = (
  tenant: Pick<TenantSummary, "kind" | "mcp_clients_enabled">,
): boolean => {
  return tenant.kind === "shared" && tenant.mcp_clients_enabled === false;
};

export const visibleSelectedTenantIds = (
  selectedTenantIds: readonly string[],
  visibleTenants: readonly Pick<TenantSummary, "id">[],
): string[] => {
  const selected = new Set(selectedTenantIds);
  return visibleTenants
    .filter((tenant) => selected.has(tenant.id))
    .map((tenant) => tenant.id);
};

export const clientTenantState = (
  selectedTenantIds: readonly string[],
  visibleTenants: readonly VisibleTenantForMcp[],
  targetTenantId: string,
): ClientTenantState => {
  const target = visibleTenants.find((tenant) => tenant.id === targetTenantId);
  if (!target) return { checked: false, disabled: true, reason: null };
  const visibleSelected = visibleSelectedTenantIds(
    selectedTenantIds,
    visibleTenants,
  );
  const checked = visibleSelected.includes(targetTenantId);
  if (isTenantMcpDisabled(target))
    return { checked, disabled: true, reason: "disabled_by_admin" };
  if (checked && visibleSelected.length <= 1)
    return { checked: true, disabled: true, reason: "last_selected" };
  return { checked, disabled: false, reason: null };
};

export const toggleClientTenant = (
  selectedTenantIds: readonly string[],
  visibleTenants: readonly VisibleTenantForMcp[],
  targetTenantId: string,
): string[] | null => {
  const state = clientTenantState(
    selectedTenantIds,
    visibleTenants,
    targetTenantId,
  );
  if (state.disabled) return null;
  const visibleSelected = visibleSelectedTenantIds(
    selectedTenantIds,
    visibleTenants,
  );
  if (state.checked)
    return visibleSelected.filter((id) => id !== targetTenantId);
  const next = new Set([...visibleSelected, targetTenantId]);
  return visibleTenants
    .filter((tenant) => next.has(tenant.id))
    .map((tenant) => tenant.id);
};
