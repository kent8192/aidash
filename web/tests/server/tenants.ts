/** Tenants with their people, and the Workspaces inside them. */
import type * as Api from "../../src/api/types.ts";
import * as data from "../workspace-data.ts";
import {
  asAdministrator,
  asOwner,
  disclosed,
  found,
  here,
  inTenant,
  isMember,
  newId,
  refuse,
  roleIn,
  seen,
  shown,
  slugOf,
  stamp,
  tenantRoute as tenant,
  workspaceRoute as ws,
  type Call,
  type Routes,
} from "./call.ts";
import { stopDutiesOf } from "./duties.ts";
import {
  emptyRegistry,
  memberOf,
  newShelf,
  type OpenInvitation,
  type TenantRow,
  type World,
} from "./world.ts";

const summary = (
  world: World,
  row: TenantRow,
  me: string,
): Api.TenantSummary => ({ ...row, role: found(roleIn(world, row.id, me)) });

/** What all Workspaces of a Tenant spent together. */
const spent = (world: World, { id }: TenantRow): Api.TenantUsage => {
  const usages = world.workspaces
    .filter(({ tenant_id }) => tenant_id === id)
    .map((workspace) => world.shelves[workspace.id].usage);
  const sum = (part: keyof Api.Spending) =>
    usages.reduce((total, usage) => total + usage.workspace[part], 0);
  return {
    month: "2026-12",
    spent_nanocredits: sum("spent_nanocredits"),
    unknown_cost_calls: sum("unknown_cost_calls"),
    included_calls: sum("included_calls"),
    input_tokens: sum("input_tokens"),
    output_tokens: sum("output_tokens"),
  };
};
const addWorkspace = (
  { world, me }: Call,
  tenant: string,
  { label, slug, ...given }: Api.NewWorkspace,
): Api.Workspace => {
  const at = stamp(world);
  const row = data.workspace({
    ...given,
    id: newId(world),
    tenant_id: tenant,
    slug: slug ?? slugOf(label),
    label,
    created_at: at,
    updated_at: at,
  });
  world.workspaces.push(row);
  // Whoever makes a Restricted Workspace is in it from the start.
  world.shelves[row.id] = newShelf({ joined: [me] });
  return found(shown(world, row, me) ?? undefined);
};
const shared = (call: Call) => {
  const open = inTenant(call);
  if (open.tenant.kind !== "shared") refuse(422, "shared_tenant_only");
  return open;
};
/** Takes someone out of a Workspace, and what waited for them with it. */
const leave = ({ world }: Call, workspace: string, identity: string): void => {
  const shelf = world.shelves[workspace];
  shelf.joined = shelf.joined.filter((id) => id !== identity);
  stopDutiesOf(world, shelf, identity);
};
/** An invitation that can still be accepted. */
const invitation = ({ world, params }: Call): OpenInvitation => {
  const open = found(world.invitations[params.token]);
  if (open.used || Date.parse(open.expires_at) <= world.now)
    refuse(409, "invitation_closed");
  return open;
};

export const tenantRoutes: Routes = {
  "GET /api/session": ({ world }) => world.session,

  "GET /api/tenants": ({ world, me }) =>
    world.tenants
      .filter(({ id }) => roleIn(world, id, me))
      .map((row) => summary(world, row, me)),
  "POST /api/tenants": (call) => {
    const { world, me, body } = call;
    const { label, slug } = body as Api.NewTenant;
    const at = stamp(world);
    const row = data.tenant({
      id: newId(world),
      slug: slug ?? slugOf(label),
      label,
      owner_identity_id: me,
      created_at: at,
      updated_at: at,
    });
    world.tenants.push(row);
    world.registries[row.id] = emptyRegistry([
      memberOf(world.people[me], "owner"),
    ]);
    return {
      tenant: summary(world, row, me),
      default_workspace: addWorkspace(call, row.id, { label }),
    } satisfies Api.CreatedTenant;
  },
  [`GET ${tenant}`]: (call) => {
    const { tenant } = inTenant(call);
    return {
      ...summary(call.world, tenant, call.me),
      usage_summary: spent(call.world, tenant),
    } satisfies Api.TenantDetail;
  },
  [`PATCH ${tenant}`]: (call) => {
    const { tenant } = asAdministrator(call);
    const patch = call.body as Api.TenantPatch;
    if (tenant.kind === "personal" && patch.mcp_clients_enabled === false)
      refuse(422, "shared_tenant_only");
    Object.assign(tenant, patch, { updated_at: stamp(call.world) });
    return summary(call.world, tenant, call.me);
  },
  [`DELETE ${tenant}`]: (call) => {
    const { tenant } = asOwner(call);
    if (tenant.kind === "personal") refuse(422, "shared_tenant_only");
    const { world } = call;
    world.tenants = world.tenants.filter((entry) => entry !== tenant);
    world.workspaces = world.workspaces.filter(
      ({ tenant_id }) => tenant_id !== tenant.id,
    );
  },

  [`GET ${tenant}/members`]: (call) => inTenant(call).registry.members,
  [`PATCH ${tenant}/members/:member`]: (call) => {
    const { registry } = asOwner(call);
    const { role } = call.body as { role: Api.TenantRole };
    const member = found(
      registry.members.find(
        ({ identity_id }) => identity_id === call.params.member,
      ),
    );
    const owners = registry.members.filter((entry) => entry.role === "owner");
    if (role !== "owner" && same(owners, [member])) refuse(422, "last_owner");
    return Object.assign(member, { role });
  },
  [`DELETE ${tenant}/members/:member`]: (call) => {
    const { registry, role, tenant } = shared(call);
    const gone = call.params.member;
    const member = found(
      registry.members.find(({ identity_id }) => identity_id === gone),
    );
    const allowed =
      gone === call.me ||
      role === "owner" ||
      (role === "admin" && member.role === "member");
    if (!allowed) refuse(403, "owner_only");
    if (
      member.role === "owner" &&
      registry.members.filter((entry) => entry.role === "owner").length === 1
    )
      refuse(422, "last_owner");
    registry.members = registry.members.filter((entry) => entry !== member);
    for (const { id, tenant_id } of call.world.workspaces)
      if (tenant_id === tenant.id) leave(call, id, gone);
  },

  [`POST ${tenant}/invitations`]: (call) => {
    const { tenant, role } = shared(call);
    if (role === "member") refuse(403, "administrator_only");
    const asked = call.body as Api.NewInvitation;
    disclosed(asked);
    if (asked.role === "admin" && role !== "owner") refuse(403, "owner_only");
    const token = `invitation-${++call.world.ids}`;
    const expires_at = data.minutes(7 * 24 * 60);
    call.world.invitations[token] = {
      tenant: tenant.id,
      inviter: call.me,
      role: asked.role,
      workspace_ids: asked.workspace_ids ?? [],
      expires_at,
      used: false,
    };
    return { token, expires_at } satisfies Api.Invitation;
  },
  "GET /api/invitations/:token": (call) => {
    const { tenant, inviter, role, workspace_ids, expires_at } =
      invitation(call);
    const { world } = call;
    return {
      tenant_id: tenant,
      tenant_label: found(world.tenants.find(({ id }) => id === tenant)).label,
      inviter_name: world.people[inviter]?.display_name ?? null,
      role,
      workspace_labels: world.workspaces
        .filter(({ id }) => workspace_ids.includes(id))
        .map(({ label }) => label),
      expires_at,
    } satisfies Api.InvitationPreview;
  },
  "POST /api/invitations/:token/accept": (call) => {
    const { world, me, body } = call;
    const open = invitation(call);
    disclosed(body);
    open.used = true;
    const { members } = world.registries[open.tenant];
    if (!roleIn(world, open.tenant, me))
      members.push(memberOf(world.people[me], open.role));
    for (const id of open.workspace_ids) world.shelves[id].joined.push(me);
    const first = found(
      world.workspaces.find(
        (row) => row.tenant_id === open.tenant && isMember(world, row, me),
      ),
    );
    return {
      tenant_id: open.tenant,
      workspace_id: open.workspace_ids[0] ?? first.id,
    } satisfies Api.AcceptedInvitation;
  },

  "GET /api/workspaces": ({ world, me }) =>
    world.workspaces.flatMap((row) => shown(world, row, me) ?? []),
  [`GET ${tenant}/workspaces`]: (call) => {
    const { tenant } = inTenant(call);
    return call.world.workspaces
      .filter(({ tenant_id }) => tenant_id === tenant.id)
      .flatMap((row) => shown(call.world, row, call.me) ?? []);
  },
  [`POST ${tenant}/workspaces`]: (call) => {
    const { tenant } = asAdministrator(call);
    return addWorkspace(call, tenant.id, call.body as Api.NewWorkspace);
  },
  [`GET ${ws}`]: (call) => shown(call.world, seen(call).workspace, call.me),
  [`PATCH ${ws}`]: (call) => {
    const { workspace, role } = seen(call);
    if (role === "member") refuse(403, "administrator_only");
    const { history_disclosure_accepted, ...patch } =
      call.body as Api.WorkspacePatch;
    if (patch.access_mode === "open" && workspace.access_mode !== "open") {
      if (!isMember(call.world, workspace, call.me))
        refuse(403, "workspace_membership_required");
      disclosed({ history_disclosure_accepted });
    }
    Object.assign(workspace, patch, { updated_at: stamp(call.world) });
    return shown(call.world, workspace, call.me);
  },
  [`DELETE ${ws}`]: (call) => {
    const { workspace, role, tenant } = seen(call);
    if (role === "member") refuse(403, "administrator_only");
    const { world } = call;
    if (
      world.workspaces.filter(({ tenant_id }) => tenant_id === tenant.id)
        .length === 1
    )
      refuse(422, "last_workspace");
    world.workspaces = world.workspaces.filter((entry) => entry !== workspace);
  },

  [`GET ${ws}/members`]: (call) => {
    const { workspace, registry } = seen(call);
    return registry.members.filter(({ identity_id }) =>
      isMember(call.world, workspace, identity_id),
    ) satisfies Api.Member[];
  },
  [`POST ${ws}/members`]: (call) => {
    const { shelf, registry, role } = seen(call);
    if (role === "member") refuse(403, "administrator_only");
    disclosed(call.body);
    const { identity_id: added } = call.body as Api.NewMember;
    const member = found(
      registry.members.find(({ identity_id }) => identity_id === added),
    );
    shelf.joined.push(added);
    return member;
  },
  [`DELETE ${ws}/members/:member`]: (call) => {
    const { workspace, role } = seen(call);
    const gone = call.params.member;
    if (gone !== call.me && role === "member")
      refuse(403, "administrator_only");
    if (workspace.access_mode === "open") refuse(422, "workspace_is_open");
    leave(call, workspace.id, gone);
  },
  [`POST ${ws}/join`]: (call) => {
    const { workspace, shelf, role } = seen(call);
    if (role === "member") refuse(403, "administrator_only");
    disclosed(call.body);
    if (!isMember(call.world, workspace, call.me)) shelf.joined.push(call.me);
    return shown(call.world, workspace, call.me);
  },
  [`GET ${ws}/usage`]: (call) => here(call).shelf.usage satisfies Api.Usage,
  "GET /api/mcp-clients": ({ world }) => {
    if (world.mcpClientsUnavailable) refuse(404, "NOT_FOUND");
    return world.mcpClients;
  },
  "PATCH /api/mcp-clients/:client": ({ world, me, params, body }) => {
    if (world.mcpClientsUnavailable) refuse(404, "NOT_FOUND");
    const entry = found(
      world.mcpClients.find(({ id }) => id === params.client),
    );
    const { selected_tenant_ids } = body as Api.McpClientPatch;
    if (selected_tenant_ids.length === 0)
      refuse(422, "at_least_one_tenant_required");
    for (const tenantId of selected_tenant_ids) {
      if (!roleIn(world, tenantId, me)) refuse(403, "tenant_not_accessible");
      const target = found(world.tenants.find(({ id }) => id === tenantId));
      if (
        !entry.selected_tenant_ids.includes(tenantId) &&
        target.kind === "shared" &&
        target.mcp_clients_enabled === false
      )
        refuse(422, "mcp_clients_disabled");
    }
    entry.selected_tenant_ids = [...selected_tenant_ids];
    return entry;
  },
  "DELETE /api/mcp-clients/:client": ({ world, params }) => {
    if (world.mcpClientsUnavailable) refuse(404, "NOT_FOUND");
    const entry = found(
      world.mcpClients.find(({ id }) => id === params.client),
    );
    world.mcpClients = world.mcpClients.filter((item) => item !== entry);
  },
  [`GET ${tenant}/billing`]: (call) =>
    // The community server has no such route.
    inTenant(call).registry.billing ?? refuse(404, "NOT_FOUND"),
};

const same = <T>(left: T[], right: T[]) =>
  left.length === right.length && left.every((item, at) => item === right[at]);
