import { connectionOrigin } from "../transport";

/** Per server and person, because ids mean nothing on another server. */
const storageKey = (
  kind: "tenant" | "workspace",
  identity: string,
  tenant?: string,
) =>
  [`aidash-${kind}`, connectionOrigin(), identity, tenant]
    .filter((part) => part !== undefined)
    .join(":");

export const rememberedTenant = (identity: string): string | null => {
  return localStorage.getItem(storageKey("tenant", identity));
};
/** The last open Workspace, of one Tenant when it is named. */
export const rememberedWorkspace = (
  identity: string,
  tenant?: string,
): string | null => {
  return localStorage.getItem(storageKey("workspace", identity, tenant));
};
export const rememberPlace = (
  identity: string,
  tenant: string,
  /** `null` in a Tenant where the person has joined no Workspace. */
  workspace: string | null,
): void => {
  localStorage.setItem(storageKey("tenant", identity), tenant);
  if (workspace === null) return;
  localStorage.setItem(storageKey("workspace", identity), workspace);
  localStorage.setItem(storageKey("workspace", identity, tenant), workspace);
};
