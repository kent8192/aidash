import { createContext, useContext } from "react";
import type { TenantSummary, Workspace } from "../api/types";

type TenantValue = {
  tenant: TenantSummary;
  /** Every Tenant this person belongs to. */
  tenants: TenantSummary[];
  /** The Workspaces of this Tenant, also those they have yet to join. */
  workspaces: Workspace[];
  /**
   * The Workspace that is open, or was open last in this Tenant. `null` while
   * they have joined none.
   */
  workspace: Workspace | null;
  /** The signed-in person. */
  identity: string;
  /** Whether they are an Owner or an Administrator. */
  administers: boolean;
};
export const TenantContext = createContext<TenantValue | null>(null);
/** The Tenant of the open place; every screen inside the frame has one. */
export const useTenant = (): TenantValue => {
  const value = useContext(TenantContext);
  if (!value) throw new Error("useTenant needs the frame around it");
  return value;
};
