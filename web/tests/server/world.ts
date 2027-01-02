/**
 * Everything the server in memory knows. UI tests change it directly to play
 * the part of the Agents, of another person, or of the service outside.
 */
import type * as Api from "../../src/api/types.ts";
import type { PlanConnection } from "../../src/plan-connection-api.ts";
import * as data from "../workspace-data.ts";
import { nothingMeasured, type Measured } from "./monitoring.ts";

/** A Tenant without what depends on who looks at it. */
export type TenantRow = Omit<Api.TenantSummary, "role">;
export type WorkspaceRow = Omit<
  Api.Workspace,
  "tenant_kind" | "is_member" | "my_tenant_role"
>;

/** What one Tenant owns and all its Workspaces share. */
export type Registry = {
  members: Api.TenantMember[];
  connections: Api.Connection[];
  models: Api.Model[];
  skills: Api.Skill[];
  agents: Api.Agent[];
  plugins: Api.Plugin[];
  scripts: Api.Script[];
  /** The person's own sign-ins, in a Personal Tenant alone. */
  profiles: Api.ExternalAgentProfile[];
  plan: PlanConnection | null;
  /** Every session with the Tenant Configurator. */
  sessions: Api.ConfiguratorSessionDetail[];
  /** What the operator lends to the Configurator, and what the Tenant set. */
  configurator: {
    lent: string | null;
    model_id: string | null;
  };
  /** What the hosted edition says about the subscription. */
  billing: Billing | null;
};
export type Billing = {
  plan: string;
  status: string;
  slots: number;
  portal_url: string | null;
  owner_name: string | null;
};
/** What belongs to one Workspace alone. */
export type Shelf = {
  /** Who was added to it, which matters while it is Restricted. */
  joined: string[];
  pluginData: Api.PluginData[];
  files: Api.WorkspaceFile[];
  tasks: Api.TaskDetail[];
  messages: Api.Message[];
  claims: Api.WorkClaim[];
  candidates: Api.CompletionCandidate[];
  judgments: Api.Judgment[];
  artifacts: Api.Artifact[];
  activities: Api.RunActivityItem[];
  /** What went into a step and came out of it, by the id of the step. */
  stepTexts: Record<string, Partial<Api.RunActivityDetail>>;
  /** What looks wrong, with whom it concerns left to the server. */
  alerts: Api.RunAlert[];
  measured: Measured;
  approvals: Api.Approval[];
  notes: Api.MemoryNote[];
  collections: Api.Collection[];
  records: Api.CollectionRecord[];
  duties: Api.Duty[];
  usage: Api.Usage;
};
export type OpenInvitation = {
  tenant: string;
  inviter: string;
  role: Api.InvitationPreview["role"];
  workspace_ids: string[];
  expires_at: string;
  used: boolean;
};
/** One thing the Tenant Configurator does in its answer to a prompt. */
export type ConfiguratorStep =
  | { say: string }
  | {
      tool: string;
      arguments: Api.JsonObject;
      /** Changes the world, and tells what the tool answers. */
      does?: () => {
        result: Api.Json;
        failed?: boolean;
        diffs?: Omit<Api.ConfiguratorDiff, "tool_call_id">[];
      };
    }
  | { card: Api.ConfiguratorActionCard };

export type World = {
  /** Who is signed in; `null` answers every request with 401. */
  session: Api.Session | null;
  /** Everyone who has an account, by identity. */
  people: Record<string, Api.Session>;
  tenants: TenantRow[];
  /** By Tenant. */
  registries: Record<string, Registry>;
  workspaces: WorkspaceRow[];
  /** By Workspace. */
  shelves: Record<string, Shelf>;
  /** By token. */
  invitations: Record<string, OpenInvitation>;
  /** Authorized MCP client sessions for the signed-in person. */
  mcpClients: Api.AuthorizedMcpClient[];
  /** Simulates Cloud deployments where `/api/mcp-clients` returns 404. */
  mcpClientsUnavailable: boolean;
  /** Bytes, by `id@version` of an Artifact or of a Workspace file. */
  contents: Record<string, string | Buffer>;
  /** What the service says when Aidash looks a reference up there. */
  lookUp: (reference: string) => Api.OperationReceipt["outcome"] | null;
  /** What a Script writes for its input. */
  runScript: (script: Api.Script, input: Api.Json) => Api.Json;
  /** How the Tenant Configurator answers. */
  configure: (prompt: string) => ConfiguratorStep[];
  /** Whether it can stream; otherwise it answers once the turn is over. */
  streams: boolean;
  /** Breaks the stream of a turn off after so many events. */
  breakTurnAfter: number | null;
  /** Loses the next answer to this route after the request took effect. */
  loseAnswerTo: string | null;
  /** Routes that answer 503, whatever is asked of them. */
  failing: Set<string>;
  /** Nothing answers while the server is down. */
  down: boolean;
  /** Every request, for what a screen sends and what it must never send. */
  requests: { route: string; body: unknown }[];
  /** How often each route was read. */
  reads: Map<string, number>;
  /** How often a page said that a person is at work. */
  activity: number;
  /** Requests the contract has no route for. */
  unknown: string[];
  /** The server's clock, which each write moves on. */
  now: number;
  ids: number;
  uploads: Record<string, { bytes: Buffer; length: number; type: string }>;
  /** Answers by idempotency key. */
  answered: Map<string, unknown>;
};

/** A person as the member list of a Tenant shows them. */
export const memberOf = (
  { identity_id, display_name, email }: Api.Session,
  role: Api.TenantRole,
): Api.TenantMember => data.person({ identity_id, display_name, email, role });

/** A Registry with one working Agent, or an empty one. */
export const newRegistry = (
  members: Api.TenantMember[],
  given: Partial<Registry> = {},
): Registry => {
  return {
    members,
    connections: [data.connection(), data.modelConnection()],
    models: [data.model()],
    skills: [],
    agents: [data.agent()],
    plugins: [],
    scripts: [],
    profiles: [],
    plan: null,
    sessions: [],
    configurator: { lent: null, model_id: null },
    billing: null,
    ...given,
  };
};
export const emptyRegistry = (members: Api.TenantMember[]): Registry =>
  newRegistry(members, { connections: [], models: [], agents: [] });

export const newShelf = (given: Partial<Shelf> = {}): Shelf => {
  return {
    joined: [],
    pluginData: [],
    files: [],
    tasks: [],
    messages: [],
    claims: [],
    candidates: [],
    judgments: [],
    artifacts: [],
    activities: [],
    stepTexts: {},
    alerts: [],
    measured: nothingMeasured(),
    approvals: [],
    notes: [],
    collections: [],
    records: [],
    duties: [],
    usage: {
      month: "2026-12",
      workspace: data.spending(),
      tasks: [],
      attempts: [],
    },
    ...given,
  };
};

const ren = data.session({
  identity_id: data.member,
  display_name: "Ren",
  email: "ren@example.test",
  default_tenant_id: data.uuid(7),
  default_workspace_id: data.uuid(12),
});
const mio = data.session({
  identity_id: data.administrator,
  display_name: "Mio",
  email: "mio@example.test",
  default_tenant_id: data.uuid(8),
  default_workspace_id: data.uuid(13),
});
/** Aki alone: a Personal Tenant with one Workspace, and nothing else. */
export const personalWorld = (): World => {
  const aki = data.session();
  return {
    session: aki,
    people: {
      [data.owner]: aki,
      [data.member]: ren,
      [data.administrator]: mio,
    },
    tenants: [
      data.tenant({
        id: data.personalTenant,
        slug: "aki",
        label: "Aki",
        kind: "personal",
      }),
    ],
    registries: {
      [data.personalTenant]: newRegistry([memberOf(aki, "owner")]),
    },
    workspaces: [
      data.workspace({
        id: data.personalId,
        tenant_id: data.personalTenant,
        slug: "aki",
        label: "Aki",
        dreaming_enabled: true,
      }),
    ],
    shelves: { [data.personalId]: newShelf() },
    invitations: {},
    mcpClients: [],
    mcpClientsUnavailable: false,
    contents: {},
    lookUp: () => null,
    runScript: (_script, input) => input,
    configure: () => [{ say: "Nothing to change." }],
    streams: true,
    breakTurnAfter: null,
    loseAnswerTo: null,
    failing: new Set(),
    down: false,
    requests: [],
    reads: new Map(),
    activity: 0,
    unknown: [],
    now: data.NOW,
    ids: 5000,
    uploads: {},
    answered: new Map(),
  };
};
/** The same person, who also owns "Kestrel Lab" and shares it with others. */
export const newWorld = (): World => {
  const world = personalWorld();
  world.tenants.push(data.tenant());
  world.registries[data.sharedTenant] = newRegistry([
    memberOf(world.people[data.owner], "owner"),
    memberOf(mio, "admin"),
    memberOf(ren, "member"),
  ]);
  world.workspaces.push(data.workspace());
  world.shelves[data.sharedId] = newShelf();
  return world;
};
/** Another person of the Lab opens the page, with their own Tenant beside it. */
export const signInAs = (world: World, identity: string): void => {
  const person = world.people[identity];
  world.session = person;
  const { default_tenant_id: tenant, default_workspace_id: ws } = person;
  if (world.registries[tenant]) return;
  const label = person.display_name ?? "";
  const place = { slug: label.toLowerCase(), label };
  world.tenants.push(
    data.tenant({
      ...place,
      id: tenant,
      kind: "personal",
      owner_identity_id: identity,
    }),
  );
  world.registries[tenant] = newRegistry([memberOf(person, "owner")]);
  world.workspaces.push(
    data.workspace({ ...place, id: ws, tenant_id: tenant }),
  );
  world.shelves[ws] = newShelf();
};
