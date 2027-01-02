/** What every route needs: who asks, for what, and what they may see. */
import { createHash } from "node:crypto";
import type * as Api from "../../src/api/types.ts";
import * as data from "../workspace-data.ts";
import type {
  Registry,
  Shelf,
  TenantRow,
  WorkspaceRow,
  World,
} from "./world.ts";

export type Sent = {
  method: string;
  /** Path and query. */
  url: string;
  headers: Record<string, string>;
  bytes: Buffer | null;
};
export type Call = {
  world: World;
  sent: Sent;
  /** The signed-in person. */
  me: string;
  params: Record<string, string>;
  query: URLSearchParams;
  body: unknown;
};
export type Routes = Record<string, (call: Call) => unknown>;

/** An answer that is not plain JSON. */
export class Reply {
  status: number;
  headers: Record<string, string>;
  body: string | Buffer;
  constructor(
    status: number,
    headers: Record<string, string> = {},
    body: string | Buffer = "",
  ) {
    this.status = status;
    this.headers = headers;
    this.body = body;
  }
}
/** A `text/event-stream` body with these events. */
export const stream = (
  events: readonly { id?: string; event: string; data: unknown }[],
): Reply =>
  new Reply(
    200,
    { "content-type": "text/event-stream" },
    [
      ": current\n\n",
      ...events.map(
        ({ id, event, data }) =>
          `${id ? `id: ${id}\n` : ""}event: ${event}\ndata: ${JSON.stringify(data)}\n\n`,
      ),
    ].join(""),
  );
export const wantsStream = ({ sent }: Call): boolean =>
  sent.headers.accept === "text/event-stream";

export class Refusal extends Error {
  status: number;
  detail: Record<string, unknown>;
  constructor(status: number, error: string, detail = {}) {
    super(error);
    this.status = status;
    this.detail = detail;
  }
}
export const refuse: (
  status: number,
  error: string,
  detail?: object,
) => never = (status: number, error: string, detail = {}): never => {
  throw new Refusal(status, error, detail);
};
export const found = <T>(item: T | undefined): T =>
  item ?? refuse(404, "NOT_FOUND");

export const newId = (world: World) => data.uuid(++world.ids);
export const stamp = (world: World) =>
  new Date((world.now += 1000)).toISOString().replace(".000Z", "Z");
export const same = (left: unknown, right: unknown) =>
  JSON.stringify(left) === JSON.stringify(right);
export const hash = (bytes: Buffer) =>
  createHash("sha256").update(bytes).digest("hex");
export const slugOf = (label: string) =>
  label.toLowerCase().replace(/\W+/g, "-");

/** What the person is in a Tenant; `undefined` hides that it exists. */
export const roleIn = (
  world: World,
  tenant: string,
  identity: string,
): Api.TenantRole | undefined => {
  return world.registries[tenant]?.members.find(
    ({ identity_id }) => identity_id === identity,
  )?.role;
};
/** A Tenant that the person belongs to. */
export type InTenant = {
  tenant: TenantRow;
  registry: Registry;
  role: Api.TenantRole;
};
export const inTenant = (
  { world, me, params }: Call,
  id = params.tenant,
): InTenant => {
  const tenant = found(world.tenants.find((entry) => entry.id === id));
  const role = found(roleIn(world, id, me));
  return { tenant, registry: world.registries[id], role };
};
/** Owners and Administrators; nobody else changes what a Tenant shares. */
export const asAdministrator = (call: Call, id?: string): InTenant => {
  const open = inTenant(call, id);
  if (open.role === "member") refuse(403, "administrator_only");
  return open;
};
export const asOwner = (call: Call): InTenant => {
  const open = inTenant(call);
  if (open.role !== "owner") refuse(403, "owner_only");
  return open;
};
/** The one person of a Personal Tenant. */
export const asSolePerson = (call: Call): InTenant => {
  const open = inTenant(call);
  if (open.tenant.kind !== "personal") refuse(422, "personal_tenant_only");
  return open;
};

/** Whether the person may read what a Workspace holds. */
export const isMember = (
  world: World,
  { id, tenant_id, access_mode }: WorkspaceRow,
  identity: string,
): boolean => {
  return (
    roleIn(world, tenant_id, identity) !== undefined &&
    (access_mode === "open" || world.shelves[id].joined.includes(identity))
  );
};
/** The Workspace as this person sees it; `null` when they must not see it. */
export const shown = (
  world: World,
  row: WorkspaceRow,
  identity: string,
): Api.Workspace | null => {
  const role = roleIn(world, row.tenant_id, identity);
  const tenant = world.tenants.find(({ id }) => id === row.tenant_id);
  if (!role || !tenant) return null;
  const is_member = isMember(world, row, identity);
  if (!is_member && role === "member") return null;
  return { ...row, tenant_kind: tenant.kind, is_member, my_tenant_role: role };
};
/** The row of a Workspace, whose contents may still be closed. */
export const seen = (
  call: Call,
): InTenant & {
  workspace: WorkspaceRow;
  shelf: Shelf;
} => {
  const { world, me, params } = call;
  const workspace = found(
    world.workspaces.find((entry) => entry.id === params.ws),
  );
  if (!shown(world, workspace, me)) refuse(404, "NOT_FOUND");
  return {
    ...inTenant(call, workspace.tenant_id),
    workspace,
    shelf: world.shelves[workspace.id],
  };
};
/** The Workspace with everything in it, for those who are in it alone. */
export const here = (call: Call): ReturnType<typeof seen> => {
  const open = seen(call);
  if (!isMember(call.world, open.workspace, call.me))
    refuse(403, "workspace_membership_required");
  return open;
};
/** The Requester, or an administrator who is in the Workspace. */
export const mayDecide = (
  { me }: Call,
  requester: string | null,
  { role }: InTenant,
): void => {
  if (requester !== me && role === "member")
    refuse(403, "requester_or_administrator_only");
};
/** Both people confirm that every earlier Task and Artifact opens up. */
export const disclosed = (body: unknown): void => {
  if (
    (body as Partial<Api.HistoryDisclosure>).history_disclosure_accepted !==
    true
  )
    refuse(422, "history_disclosure_required");
};
/** Repeats the first answer for a key that was used before. */
export const once = <T>({ world, body }: Call, act: () => T): T => {
  const key = (body as { idempotency_key: string }).idempotency_key;
  if (!key) refuse(422, "IDEMPOTENCY_KEY_REQUIRED");
  if (!world.answered.has(key)) world.answered.set(key, structuredClone(act()));
  return world.answered.get(key) as T;
};

export const workspaceRoute = "/api/workspaces/:ws";
export const tenantRoute = "/api/tenants/:tenant";
