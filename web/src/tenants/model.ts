import type {
  Model,
  TenantKind,
  TenantMember,
  TenantRole,
  TenantSummary,
  Workspace,
} from "../api/types.ts";

/**
 * Owners and Administrators keep the Registry, the people and the Workspaces
 * of a Tenant. Every Member works with what they set up.
 */
export const administers = (role: TenantRole): boolean => {
  return role !== "member";
};
/** Nobody else can ever join a Personal Tenant. */
export const managesPeople = (tenant: TenantSummary): boolean => {
  return tenant.kind === "shared" && administers(tenant.role);
};
/** Giving someone a role, and ending the Tenant, stays with its Owners. */
export const assignsRoles = (tenant: TenantSummary): boolean => {
  return tenant.kind === "shared" && tenant.role === "owner";
};
/** Every Tenant keeps an Owner, so the last one cannot step down or leave. */
export const isLastOwner = (
  member: TenantMember,
  members: TenantMember[],
): boolean => {
  return (
    member.role === "owner" &&
    members.filter(({ role }) => role === "owner").length === 1
  );
};
/**
 * Whether this person may end the membership: anyone their own, an
 * Administrator that of a Member, and an Owner that of everybody.
 */
export const mayRemove = (
  tenant: TenantSummary,
  member: TenantMember,
  members: TenantMember[],
  identity: string,
): boolean => {
  return (
    tenant.kind === "shared" &&
    (member.identity_id === identity ||
      tenant.role === "owner" ||
      (tenant.role === "admin" && member.role === "member")) &&
    !isLastOwner(member, members)
  );
};

/**
 * Whether Runs may be paid with a person's own subscription: their ChatGPT
 * Plan, or their sign-in to an External Agent. A Shared Tenant pays only
 * through Connections of its Registry, also when none of them works.
 */
export const usesPersonalSignIn = (kind: TenantKind): boolean => {
  return kind === "personal";
};
/**
 * Whether the Tenant is a single place: one person with one Workspace. What
 * tells Workspaces apart, such as what each one spent, would only repeat
 * there what is said of the Tenant.
 */
export const isOnePlace = (
  kind: TenantKind,
  workspaces: Workspace[],
): boolean => {
  return kind === "personal" && workspaces.length < 2;
};
/**
 * Whether there is anywhere else to go. Someone with a single Workspace of
 * their own never has to learn what a Tenant is.
 */
export const hasOtherPlaces = (
  tenants: TenantSummary[],
  workspaces: Workspace[],
): boolean => {
  return (
    tenants.length > 1 ||
    tenants.some(({ kind }) => kind === "shared") ||
    workspaces.length > 1
  );
};
/** Models a Run can use; a Shared Tenant never reaches for a Plan. */
export const usableModels = (kind: TenantKind, models: Model[]): Model[] => {
  return usesPersonalSignIn(kind)
    ? models
    : models.filter((model) => model.source?.kind !== "chatgpt_plan");
};

/** The Personal Tenant first, then Shared ones by name. */
export const orderTenants = (tenants: TenantSummary[]): TenantSummary[] => {
  return [...tenants].sort((left, right) =>
    left.kind === right.kind
      ? left.label.localeCompare(right.label)
      : left.kind === "personal"
        ? -1
        : 1,
  );
};
