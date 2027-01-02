import type {
  HistoryDisclosure,
  TenantSummary,
  Workspace,
} from "../api/types.ts";
import { administers } from "../tenants/model.ts";

/**
 * Whether the person sees that the Workspace exists but may not read it. Only
 * an administrator can be in this place, and only joining ends it.
 */
export const awaitsJoin = (workspace: Workspace): boolean => {
  return !workspace.is_member;
};
/** Its people are picked one by one; an Open one takes the whole Tenant. */
export const picksPeople = (workspace: Workspace): boolean => {
  return (
    workspace.tenant_kind === "shared" && workspace.access_mode === "restricted"
  );
};
/**
 * Whether this person decides about work here: whoever asked for it, or an
 * Owner or Administrator who can open the Workspace.
 */
export const answersFor = (
  requester: string | null | undefined,
  workspace: Workspace,
  identity: string,
): boolean => {
  return (
    workspace.is_member &&
    (requester === identity || administers(workspace.my_tenant_role))
  );
};
/** A Tenant always keeps a Workspace, so its last one stays. */
export const mayDelete = (
  workspace: Workspace,
  workspaces: Workspace[],
): boolean => {
  return (
    administers(workspace.my_tenant_role) &&
    workspaces.some(
      ({ id, tenant_id }) =>
        tenant_id === workspace.tenant_id && id !== workspace.id,
    )
  );
};

/** Those open to this person first, each part by name. */
export const orderWorkspaces = (workspaces: Workspace[]): Workspace[] => {
  return [...workspaces].sort((left, right) =>
    left.is_member === right.is_member
      ? left.label.localeCompare(right.label)
      : left.is_member
        ? -1
        : 1,
  );
};
/**
 * Where a visit starts: the first of `preferred` that is open to this person,
 * else any that is.
 */
export const startingWorkspace = (
  workspaces: Workspace[],
  ...preferred: (string | null)[]
): Workspace | null => {
  const open = orderWorkspaces(workspaces.filter(({ is_member }) => is_member));
  for (const id of preferred) {
    const found = open.find((workspace) => workspace.id === id);
    if (found) return found;
  }
  return open[0] ?? null;
};

/** Everything open to one person. */
export type Places = { tenants: TenantSummary[]; workspaces: Workspace[] };
/** A Tenant, with the Workspace that its work screens show. */
type Place = {
  tenant: TenantSummary;
  /** `null` in a Tenant where the person has joined no Workspace. */
  workspace: Workspace | null;
};
/**
 * The place an address opens. The Inbox names none, because it covers them
 * all, so there the place of the last visit stays. `null` says that what the
 * address names is not open to this person.
 */
export const placeOf = (
  { tenants, workspaces }: Places,
  address: { ws?: string; tenant?: string },
  remembered: {
    tenant: string | null;
    workspace: (tenant: string) => string | null;
  },
): Place | null => {
  if (address.ws !== undefined) {
    const workspace = workspaces.find(({ id }) => id === address.ws);
    const tenant = tenants.find(({ id }) => id === workspace?.tenant_id);
    return workspace && tenant ? { tenant, workspace } : null;
  }
  const tenant =
    address.tenant === undefined
      ? (tenants.find(({ id }) => id === remembered.tenant) ??
        tenants.find(({ kind }) => kind === "personal") ??
        tenants[0])
      : tenants.find(({ id }) => id === address.tenant);
  if (!tenant) return null;
  return {
    tenant,
    workspace: startingWorkspace(
      workspaces.filter(({ tenant_id }) => tenant_id === tenant.id),
      remembered.workspace(tenant.id),
    ),
  };
};

/**
 * What both the person who gives access and the one who takes it send. There
 * is nothing to send until they confirm that every earlier Task and Artifact
 * opens up.
 */
export const historyDisclosure = (
  accepted: boolean,
): HistoryDisclosure | null => {
  return accepted ? { history_disclosure_accepted: true } : null;
};
