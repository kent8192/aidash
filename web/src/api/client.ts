import type {
  PlanAuthorizationCompleted,
  PlanAuthorizationReceived,
  PlanAuthorizationStarted,
  PlanConnectionStatus,
  PlanDisconnection,
} from "../plan-connection-api";
import { apiFetch, authenticatedFetch } from "../transport";
import type {
  AcceptedInvitation,
  AcknowledgeRunAlert,
  AdvanceConsent,
  Agent,
  AgentHarness,
  AgentPatch,
  Approval,
  ApprovalResponse,
  ApproveImage,
  Artifact,
  AuditPage,
  AuthorizedMcpClient,
  BoardEntry,
  ClaimRenewal,
  Collection,
  CollectionRecord,
  CompletionCandidate,
  ConfiguratorModelChoice,
  ConfiguratorSession,
  ConfiguratorSessionDetail,
  ConfiguratorStatus,
  Connection,
  ConnectionPatch,
  ConnectionSecret,
  CreatedConnection,
  CreatedTenant,
  DependencyPolicyToml,
  DependencyPolicyView,
  Duty,
  DutyDefinition,
  EnabledDuty,
  ExternalAgentCallback,
  ExternalAgentProfile,
  ExternalAgentSignIn,
  FoundNotes,
  GoalRevision,
  HistoryDisclosure,
  ImageApproval,
  ImageInspection,
  ImportDependencyPolicyToml,
  InboxResponse,
  InboxItem,
  Revision,
  Invitation,
  InvitationPreview,
  Json,
  Judgment,
  LivePreviewStatus,
  McpClientPatch,
  Member,
  MemoryNote,
  MemoryNotePatch,
  Message,
  Model,
  NewAdvanceConsent,
  NewAgent,
  NewArtifact,
  NewCandidate,
  NewClaim,
  NewCollection,
  NewConfiguratorMessage,
  NewConfiguratorSession,
  NewConnection,
  NewGoal,
  NewImage,
  NewInvitation,
  NewMember,
  NewMemoryNote,
  NewMessage,
  NewModel,
  NewPlugin,
  NewPluginData,
  NewPolicyException,
  NewRecord,
  NewScript,
  NewSkill,
  NewTask,
  NewTenant,
  NewWorkspace,
  NewWorkspaceFile,
  Plugin,
  PluginCheck,
  PluginData,
  PluginTrial,
  PolicyException,
  PreviewAvailability,
  RecordPatch,
  RunActivityDetail,
  RunAlertAck,
  RunRedoResult,
  Script,
  ScriptInvocation,
  ScriptPatch,
  SelectableImage,
  SelectableImagesResponse,
  Session,
  Skill,
  SkillPatch,
  Task,
  TaskDetail,
  TaskTimeline,
  TenantDetail,
  TenantImage,
  TenantImagesView,
  TenantMember,
  TenantPatch,
  TenantRole,
  TenantSummary,
  UpdateDependencyPolicy,
  Usage,
  WorkClaim,
  Workspace,
  WorkspaceFile,
  WorkspaceMonitoring,
  WorkspacePatch,
} from "./types";

/** Builds a path whose interpolated values are each one encoded segment. */
export const path = (
  strings: TemplateStringsArray,
  ...values: (string | number)[]
): string => {
  return strings.reduce(
    (built, part, index) =>
      built + encodeURIComponent(String(values[index - 1])) + part,
  );
};

type Options = RequestInit;
/** A part of a list; the server names its own first 100 when neither is given. */
type Page = { limit?: number; offset?: number };
/** How much of a long list one request asks for when all of it is wanted. */
export const PAGE_SIZE = 500;

/** Reads page after page until one is not full. */
const everyPage = async <T extends { id: string }>(
  read: (page: Required<Page>) => Promise<T[]>,
): Promise<T[]> => {
  // What moves to a later page between two requests arrives twice.
  const found = new Map<string, T>();
  for (let offset = 0; ; offset += PAGE_SIZE) {
    const page = await read({ limit: PAGE_SIZE, offset });
    for (const item of page) found.set(item.id, item);
    if (page.length < PAGE_SIZE) return [...found.values()];
  }
};

const get = <T>(url: string, options?: Options) => apiFetch<T>(url, options);
const remove = (url: string) => apiFetch<void>(url, { method: "DELETE" });
const send = <T>(
  method: "POST" | "PUT" | "PATCH" | "DELETE",
  url: string,
  body?: unknown,
  options?: Options,
): Promise<T> => {
  return apiFetch<T>(url, {
    ...options,
    method,
    ...(body !== undefined && {
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    }),
  });
};

const recordPage = (
  ws: string,
  slug: string,
  { limit, offset, ...options }: Options & Page = {},
): Promise<CollectionRecord[]> => {
  const page = new URLSearchParams();
  if (limit !== undefined) page.set("limit", String(limit));
  if (offset !== undefined) page.set("offset", String(offset));
  return get(
    path`/api/workspaces/${ws}/collections/${slug}/records` +
      (page.size > 0 ? `?${page}` : ""),
    options,
  );
};

/**
 * Every route of the API, in the order the contract lists them. A first
 * argument named `tenant` or `ws` says which of the two owns the data.
 */
const revisionPath = (item: InboxItem) =>
  item.workspace_id && item.task_id
    ? path`/api/workspaces/${item.workspace_id}/tasks/${item.task_id}/improvements/${item.id}`
    : path`/api/tenants/${item.tenant_id}/improvements/${item.id}`;
export const api = {
  session: {
    get: (options?: Options) => get<Session>("/api/session", options),
  },
  mcpClients: {
    list: (options?: Options) =>
      get<AuthorizedMcpClient[]>("/api/mcp-clients", options),
    update: (id: string, body: McpClientPatch) =>
      send<AuthorizedMcpClient>("PATCH", path`/api/mcp-clients/${id}`, body),
    remove: (id: string) => remove(path`/api/mcp-clients/${id}`),
  },
  inbox: {
    revision: (item: InboxItem, options?: Options) =>
      get<Revision>(revisionPath(item), options),
    resolve: (item: InboxItem, decision: unknown) =>
      send("POST", revisionPath(item), decision),
    proposal: (ws: string, task: string, id: string, options?: Options) =>
      get<{ start: NewTask; reason: string }>(
        path`/api/workspaces/${ws}/tasks/${task}/proposals/${id}`,
        options,
      ),
    decide: (ws: string, task: string, id: string, body: unknown) =>
      send(
        "POST",
        path`/api/workspaces/${ws}/tasks/${task}/proposals/${id}`,
        body,
      ),
    get: (options?: Options) => get<InboxResponse>("/api/inbox", options),
  },
  tenants: {
    list: (options?: Options) => get<TenantSummary[]>("/api/tenants", options),
    /** Makes a Shared Tenant together with its first Open Workspace. */
    create: (body: NewTenant) =>
      send<CreatedTenant>("POST", "/api/tenants", body),
    get: (tenant: string, options?: Options) =>
      get<TenantDetail>(path`/api/tenants/${tenant}`, options),
    update: (tenant: string, body: TenantPatch) =>
      send<TenantSummary>("PATCH", path`/api/tenants/${tenant}`, body),
    remove: (tenant: string) => remove(path`/api/tenants/${tenant}`),
  },
  dependencyPolicy: {
    get: (tenant: string, options?: Options) =>
      get<DependencyPolicyView>(
        path`/api/tenants/${tenant}/dependency-policy`,
        options,
      ),
    update: (tenant: string, body: UpdateDependencyPolicy) =>
      send<DependencyPolicyView>(
        "PUT",
        path`/api/tenants/${tenant}/dependency-policy`,
        body,
      ),
    exportToml: (
      tenant: string,
      { effective, ...options }: Options & { effective?: boolean } = {},
    ) =>
      get<DependencyPolicyToml>(
        path`/api/tenants/${tenant}/dependency-policy/toml` +
          (effective ? "?effective=true" : ""),
        options,
      ),
    importToml: (tenant: string, body: ImportDependencyPolicyToml) =>
      send<DependencyPolicyView>(
        "POST",
        path`/api/tenants/${tenant}/dependency-policy/toml`,
        body,
      ),
    grantException: (tenant: string, body: NewPolicyException) =>
      send<PolicyException>(
        "POST",
        path`/api/tenants/${tenant}/dependency-policy/exceptions`,
        body,
      ),
    revokeException: (tenant: string, id: string) =>
      remove(path`/api/tenants/${tenant}/dependency-policy/exceptions/${id}`),
  },
  audit: {
    page: (
      tenant: string,
      {
        before,
        limit,
        subject_id,
        ...options
      }: Options & {
        before?: string;
        limit?: number;
        subject_id?: string;
      } = {},
    ) => {
      const query = new URLSearchParams();
      if (before) query.set("before", before);
      if (limit !== undefined) query.set("limit", String(limit));
      if (subject_id) query.set("subject_id", subject_id);
      return get<AuditPage>(
        path`/api/tenants/${tenant}/audit` +
          (query.size > 0 ? `?${query}` : ""),
        options,
      );
    },
  },
  images: {
    list: (tenant: string, options?: Options) =>
      get<TenantImagesView>(path`/api/tenants/${tenant}/images`, options),
    get: (tenant: string, id: string, options?: Options) =>
      get<TenantImage>(path`/api/tenants/${tenant}/images/${id}`, options),
    register: (tenant: string, body: NewImage) =>
      send<TenantImage>("POST", path`/api/tenants/${tenant}/images`, body),
    remove: (tenant: string, id: string) =>
      remove(path`/api/tenants/${tenant}/images/${id}`),
    retry: (tenant: string, id: string) =>
      send<TenantImage>(
        "POST",
        path`/api/tenants/${tenant}/images/${id}/retry`,
      ),
    inspection: (tenant: string, id: string, options?: Options) =>
      get<ImageInspection>(
        path`/api/tenants/${tenant}/images/${id}/inspection`,
        options,
      ),
    sbom: (
      tenant: string,
      id: string,
      { platform, ...options }: Options & { platform?: string } = {},
    ) => {
      const q = platform ? `?platform=${encodeURIComponent(platform)}` : "";
      return authenticatedFetch(
        path`/api/tenants/${tenant}/images/${id}/sbom` + q,
        options,
      );
    },
    recheck: (tenant: string, id: string) =>
      send<TenantImage>(
        "POST",
        path`/api/tenants/${tenant}/images/${id}/recheck`,
      ),
  },
  workspaceImages: {
    approve: (ws: string, id: string, body: ApproveImage) =>
      send<ImageApproval>(
        "PUT",
        path`/api/workspaces/${ws}/images/${id}/approval`,
        body,
      ),
    withdraw: (ws: string, id: string) =>
      remove(path`/api/workspaces/${ws}/images/${id}/approval`),
  },
  tenantMembers: {
    list: (tenant: string, options?: Options) =>
      get<TenantMember[]>(path`/api/tenants/${tenant}/members`, options),
    setRole: (tenant: string, identity: string, body: { role: TenantRole }) =>
      send<TenantMember>(
        "PATCH",
        path`/api/tenants/${tenant}/members/${identity}`,
        body,
      ),
    remove: (tenant: string, identity: string) =>
      remove(path`/api/tenants/${tenant}/members/${identity}`),
  },
  invitations: {
    create: (tenant: string, body: NewInvitation) =>
      send<Invitation>("POST", path`/api/tenants/${tenant}/invitations`, body),
    /** Joins nothing. A used or expired invitation answers 409. */
    get: (token: string, options?: Options) =>
      get<InvitationPreview>(path`/api/invitations/${token}`, options),
    accept: (token: string, body: HistoryDisclosure) =>
      send<AcceptedInvitation>(
        "POST",
        path`/api/invitations/${token}/accept`,
        body,
      ),
  },
  connections: {
    list: (tenant: string, options?: Options) =>
      get<Connection[]>(path`/api/tenants/${tenant}/connections`, options),
    create: (tenant: string, body: NewConnection) =>
      send<CreatedConnection>(
        "POST",
        path`/api/tenants/${tenant}/connections`,
        body,
      ),
    update: (tenant: string, id: string, body: ConnectionPatch) =>
      send<Connection>(
        "PATCH",
        path`/api/tenants/${tenant}/connections/${id}`,
        body,
      ),
    remove: (tenant: string, id: string) =>
      remove(path`/api/tenants/${tenant}/connections/${id}`),
    /** Straight from the person to the server; no Agent is in between. */
    setSecret: (tenant: string, id: string, body: ConnectionSecret) =>
      send<Connection>(
        "POST",
        path`/api/tenants/${tenant}/connections/${id}/secret`,
        body,
      ),
  },
  /** The one Plan route takes each step of its sign-in as a `PUT`. */
  plan: {
    status: (tenant: string, options?: Options) =>
      get<PlanConnectionStatus>(
        path`/api/tenants/${tenant}/plan-connections/chatgpt`,
        options,
      ),
    authorize: (tenant: string, body: { port?: number }, options?: Options) =>
      send<PlanAuthorizationStarted>(
        "PUT",
        path`/api/tenants/${tenant}/plan-connections/chatgpt`,
        { step: "authorize", ...body },
        options,
      ),
    complete: (
      tenant: string,
      body: { callback_url: string; attempt_id?: string },
      options?: Options,
    ) =>
      send<PlanAuthorizationCompleted>(
        "PUT",
        path`/api/tenants/${tenant}/plan-connections/chatgpt`,
        { step: "complete", ...body },
        options,
      ),
    receive: (
      tenant: string,
      body: { attempt_id: string; receipt?: string },
      options?: Options,
    ) =>
      send<PlanAuthorizationReceived>(
        "PUT",
        path`/api/tenants/${tenant}/plan-connections/chatgpt`,
        { step: "receive", ...body },
        options,
      ),
    disconnect: (
      tenant: string,
      body: { expected_revision: number },
      options?: Options,
    ) =>
      send<PlanDisconnection>(
        "DELETE",
        path`/api/tenants/${tenant}/plan-connections/chatgpt`,
        body,
        options,
      ),
  },
  /** A person's own sign-ins to the harnesses of External Agents. */
  profiles: {
    list: (tenant: string, options?: Options) =>
      get<ExternalAgentProfile[]>(
        path`/api/tenants/${tenant}/external-agent-profiles`,
        options,
      ),
    signIn: (tenant: string, harness: AgentHarness, options?: Options) =>
      send<ExternalAgentSignIn>(
        "POST",
        path`/api/tenants/${tenant}/external-agent-profiles/${harness}/sign-in`,
        undefined,
        options,
      ),
    callback: (
      tenant: string,
      harness: AgentHarness,
      body: ExternalAgentCallback,
      options?: Options,
    ) =>
      send<ExternalAgentProfile>(
        "POST",
        path`/api/tenants/${tenant}/external-agent-profiles/${harness}/callback`,
        body,
        options,
      ),
    remove: (tenant: string, harness: AgentHarness) =>
      remove(path`/api/tenants/${tenant}/external-agent-profiles/${harness}`),
  },
  models: {
    list: async (tenant: string, options?: Options) =>
      (
        await get<{ models: Model[] }>(
          path`/api/tenants/${tenant}/models`,
          options,
        )
      ).models,
    create: (tenant: string, body: NewModel) =>
      send<Model>("POST", path`/api/tenants/${tenant}/models`, body),
    remove: (tenant: string, id: string) =>
      remove(path`/api/tenants/${tenant}/models/${id}`),
  },
  skills: {
    list: (tenant: string, options?: Options) =>
      get<Skill[]>(path`/api/tenants/${tenant}/skills`, options),
    create: (tenant: string, body: NewSkill) =>
      send<Skill>("POST", path`/api/tenants/${tenant}/skills`, body),
    update: (tenant: string, id: string, body: SkillPatch) =>
      send<Skill>("PATCH", path`/api/tenants/${tenant}/skills/${id}`, body),
    remove: (tenant: string, id: string) =>
      remove(path`/api/tenants/${tenant}/skills/${id}`),
  },
  agents: {
    list: (tenant: string, options?: Options) =>
      get<Agent[]>(path`/api/tenants/${tenant}/agents`, options),
    create: (tenant: string, body: NewAgent) =>
      send<Agent>("POST", path`/api/tenants/${tenant}/agents`, body),
    update: (tenant: string, id: string, body: AgentPatch) =>
      send<Agent>("PATCH", path`/api/tenants/${tenant}/agents/${id}`, body),
    remove: (tenant: string, id: string) =>
      remove(path`/api/tenants/${tenant}/agents/${id}`),
  },
  plugins: {
    list: (tenant: string, options?: Options) =>
      get<Plugin[]>(path`/api/tenants/${tenant}/plugins`, options),
    create: (tenant: string, body: NewPlugin) =>
      send<Plugin>("POST", path`/api/tenants/${tenant}/plugins`, body),
    /** Checks the pinned copy in isolation; it enables nothing. */
    test: (tenant: string, id: string, body: PluginTrial) =>
      send<PluginCheck>(
        "POST",
        path`/api/tenants/${tenant}/plugins/${id}/test`,
        body,
      ),
    /** A person keeps the Plugin and lets Runs use it. */
    enable: (tenant: string, id: string, body: { keeps_data: boolean }) =>
      send<Plugin>(
        "POST",
        path`/api/tenants/${tenant}/plugins/${id}/enable`,
        body,
      ),
    /** No new Run can use it; the pinned copy stays. */
    disable: (tenant: string, id: string) =>
      send<Plugin>("POST", path`/api/tenants/${tenant}/plugins/${id}/disable`),
    /** What a Plugin keeps belongs to one Workspace. */
    data: (ws: string, agent: string, plugin: string, options?: Options) =>
      get<PluginData>(
        path`/api/workspaces/${ws}/plugin-data/${agent}/${plugin}`,
        options,
      ),
    saveData: (
      ws: string,
      agent: string,
      plugin: string,
      body: NewPluginData,
    ) =>
      send<PluginData>(
        "PUT",
        path`/api/workspaces/${ws}/plugin-data/${agent}/${plugin}`,
        body,
      ),
  },
  scripts: {
    list: (tenant: string, options?: Options) =>
      get<Script[]>(path`/api/tenants/${tenant}/scripts`, options),
    create: (tenant: string, body: NewScript) =>
      send<Script>("POST", path`/api/tenants/${tenant}/scripts`, body),
    update: (tenant: string, id: string, body: ScriptPatch) =>
      send<Script>("PATCH", path`/api/tenants/${tenant}/scripts/${id}`, body),
    remove: (tenant: string, id: string) =>
      remove(path`/api/tenants/${tenant}/scripts/${id}`),
    /** A Script runs inside one Workspace, with that Workspace's data. */
    invoke: (ws: string, id: string, body: ScriptInvocation) =>
      send<{ output: Json }>(
        "POST",
        path`/api/workspaces/${ws}/scripts/${id}/invoke`,
        body,
      ),
  },
  /** Only the Tenant's administrators can open any of these. */
  configurator: {
    status: (tenant: string, options?: Options) =>
      get<ConfiguratorStatus>(
        path`/api/tenants/${tenant}/configurator/status`,
        options,
      ),
    chooseModel: (tenant: string, body: ConfiguratorModelChoice) =>
      send<ConfiguratorStatus>(
        "PUT",
        path`/api/tenants/${tenant}/configurator/model`,
        body,
      ),
    sessions: (tenant: string, options?: Options) =>
      get<ConfiguratorSession[]>(
        path`/api/tenants/${tenant}/configurator/sessions`,
        options,
      ),
    start: (tenant: string, body: NewConfiguratorSession) =>
      send<ConfiguratorSessionDetail>(
        "POST",
        path`/api/tenants/${tenant}/configurator/sessions`,
        body,
      ),
    session: (tenant: string, session: string, options?: Options) =>
      get<ConfiguratorSessionDetail>(
        path`/api/tenants/${tenant}/configurator/sessions/${session}`,
        options,
      ),
    /**
     * Answers with a stream of what the turn does. A server without the stream
     * answers with the whole session once the turn is over.
     */
    say: (
      tenant: string,
      session: string,
      body: NewConfiguratorMessage,
      options?: Options,
    ) =>
      authenticatedFetch(
        path`/api/tenants/${tenant}/configurator/sessions/${session}/messages`,
        {
          ...options,
          method: "POST",
          headers: {
            Accept: "text/event-stream",
            "Content-Type": "application/json",
          },
          body: JSON.stringify(body),
        },
      ),
  },
  workspaces: {
    /** Every Workspace of every Tenant that this person can see. */
    list: (options?: Options) => get<Workspace[]>("/api/workspaces", options),
    ofTenant: (tenant: string, options?: Options) =>
      get<Workspace[]>(path`/api/tenants/${tenant}/workspaces`, options),
    create: (tenant: string, body: NewWorkspace) =>
      send<Workspace>("POST", path`/api/tenants/${tenant}/workspaces`, body),
    get: (ws: string, options?: Options) =>
      get<Workspace>(path`/api/workspaces/${ws}`, options),
    update: (ws: string, body: WorkspacePatch) =>
      send<Workspace>("PATCH", path`/api/workspaces/${ws}`, body),
    remove: (ws: string) => remove(path`/api/workspaces/${ws}`),
    /** An administrator joins a Restricted Workspace; the server records it. */
    join: (ws: string, body: HistoryDisclosure) =>
      send<Workspace>("POST", path`/api/workspaces/${ws}/join`, body),
  },
  members: {
    list: (ws: string, options?: Options) =>
      get<Member[]>(path`/api/workspaces/${ws}/members`, options),
    add: (ws: string, body: NewMember) =>
      send<Member>("POST", path`/api/workspaces/${ws}/members`, body),
    remove: (ws: string, identity: string) =>
      remove(path`/api/workspaces/${ws}/members/${identity}`),
  },
  /** The parts of the Tenant Registry that Runs of one Workspace can use. */
  available: {
    connections: (ws: string, options?: Options) =>
      get<Connection[]>(path`/api/workspaces/${ws}/connections`, options),
    models: async (ws: string, options?: Options) =>
      (
        await get<{ models: Model[] }>(
          path`/api/workspaces/${ws}/models`,
          options,
        )
      ).models,
    skills: (ws: string, options?: Options) =>
      get<Skill[]>(path`/api/workspaces/${ws}/skills`, options),
    agents: (ws: string, options?: Options) =>
      get<Agent[]>(path`/api/workspaces/${ws}/agents`, options),
    plugins: (ws: string, options?: Options) =>
      get<Plugin[]>(path`/api/workspaces/${ws}/plugins`, options),
    scripts: (ws: string, options?: Options) =>
      get<Script[]>(path`/api/workspaces/${ws}/scripts`, options),
    images: async (ws: string, options?: Options): Promise<SelectableImage[]> =>
      (
        await get<SelectableImagesResponse>(
          path`/api/workspaces/${ws}/images`,
          options,
        )
      ).images,
  },
  files: {
    list: (ws: string, options?: Options) =>
      get<WorkspaceFile[]>(path`/api/workspaces/${ws}/files`, options),
    create: (ws: string, body: NewWorkspaceFile) =>
      send<WorkspaceFile>("POST", path`/api/workspaces/${ws}/files`, body),
    /** The bytes of one version, for a person to open or save. */
    content: (ws: string, file: string, version: number, options?: Options) =>
      authenticatedFetch(
        path`/api/workspaces/${ws}/files/${file}/versions/${version}/content`,
        options,
      ),
  },
  artifacts: {
    list: (ws: string, task: string, options?: Options) =>
      get<Artifact[]>(
        path`/api/workspaces/${ws}/tasks/${task}/artifacts`,
        options,
      ),
    publish: (ws: string, task: string, body: NewArtifact) =>
      send<Artifact>(
        "POST",
        path`/api/workspaces/${ws}/tasks/${task}/artifacts`,
        body,
      ),
    /** The bytes of one immutable version. */
    content: (
      ws: string,
      artifact: string,
      version: number,
      options?: Options,
    ) =>
      authenticatedFetch(
        path`/api/workspaces/${ws}/artifacts/${artifact}/versions/${version}/content`,
        options,
      ),
  },
  tasks: {
    list: (ws: string, options?: Options) =>
      get<Task[]>(path`/api/workspaces/${ws}/tasks`, options),
    create: (ws: string, body: NewTask) =>
      send<Task>("POST", path`/api/workspaces/${ws}/tasks`, body),
    get: (ws: string, task: string, options?: Options) =>
      get<TaskDetail>(path`/api/workspaces/${ws}/tasks/${task}`, options),
    reviseGoal: (ws: string, task: string, body: NewGoal) =>
      send<GoalRevision>(
        "POST",
        path`/api/workspaces/${ws}/tasks/${task}/goal`,
        body,
      ),
    stop: (ws: string, task: string) =>
      send<Task>("POST", path`/api/workspaces/${ws}/tasks/${task}/stop`),
    /** Ends one Run; the others go on. */
    stopRun: (ws: string, task: string, run: string) =>
      send<TaskDetail>(
        "POST",
        path`/api/workspaces/${ws}/tasks/${task}/runs/${run}/stop`,
        {},
      ),
    /** Suspends, checkpoints, and releases one Run's Pod until resumed. */
    pauseRun: (ws: string, task: string, run: string) =>
      send<TaskDetail>(
        "POST",
        path`/api/workspaces/${ws}/tasks/${task}/runs/${run}/pause`,
        {},
      ),
    /** Allows a paused Run to be scheduled again. */
    resumeRun: (ws: string, task: string, run: string) =>
      send<TaskDetail>(
        "POST",
        path`/api/workspaces/${ws}/tasks/${task}/runs/${run}/resume`,
        {},
      ),
    /** Ends one Run and starts the same Agent over. */
    redoRun: (ws: string, task: string, run: string) =>
      send<RunRedoResult>(
        "POST",
        path`/api/workspaces/${ws}/tasks/${task}/runs/${run}/redo`,
        {},
      ),
    acknowledgeRunAlert: (
      ws: string,
      task: string,
      run: string,
      body: AcknowledgeRunAlert,
    ) =>
      send<RunAlertAck>(
        "POST",
        path`/api/workspaces/${ws}/tasks/${task}/runs/${run}/alerts/acknowledge`,
        body,
      ),
    /** What went into one step and came out of it. */
    activityDetail: (
      ws: string,
      task: string,
      activity: string,
      options?: Options,
    ) =>
      get<RunActivityDetail>(
        path`/api/workspaces/${ws}/tasks/${task}/activities/${activity}`,
        options,
      ),
    timeline: (ws: string, task: string, options?: Options) =>
      get<TaskTimeline>(
        path`/api/workspaces/${ws}/tasks/${task}/timeline`,
        options,
      ),
    /** What happens next, as it happens; `cursor` is the last event seen. */
    events: (
      ws: string,
      task: string,
      cursor: string | null,
      options?: Options,
    ) =>
      authenticatedFetch(path`/api/workspaces/${ws}/tasks/${task}/events`, {
        ...options,
        headers: {
          Accept: "text/event-stream",
          ...(cursor && { "Last-Event-ID": cursor }),
        },
      }),
  },
  monitoring: {
    read: (ws: string, windowMinutes: number, options?: Options) =>
      get<WorkspaceMonitoring>(
        path`/api/workspaces/${ws}/monitoring?window_minutes=${windowMinutes}`,
        options,
      ),
  },
  messages: {
    list: (ws: string, task: string, options?: Options) =>
      get<Message[]>(
        path`/api/workspaces/${ws}/tasks/${task}/messages`,
        options,
      ),
    board: (ws: string, task: string, options?: Options) =>
      get<BoardEntry[]>(
        path`/api/workspaces/${ws}/tasks/${task}/messages?view=board`,
        options,
      ),
    create: (ws: string, task: string, body: NewMessage) =>
      send<Message>(
        "POST",
        path`/api/workspaces/${ws}/tasks/${task}/messages`,
        body,
      ),
  },
  claims: {
    list: (ws: string, task: string, options?: Options) =>
      get<WorkClaim[]>(
        path`/api/workspaces/${ws}/tasks/${task}/claims`,
        options,
      ),
    acquire: (ws: string, task: string, body: NewClaim) =>
      send<WorkClaim>(
        "POST",
        path`/api/workspaces/${ws}/tasks/${task}/claims`,
        body,
      ),
    renew: (ws: string, task: string, claim: string, body: ClaimRenewal) =>
      send<WorkClaim>(
        "POST",
        path`/api/workspaces/${ws}/tasks/${task}/claims/${claim}/renew`,
        body,
      ),
    release: (
      ws: string,
      task: string,
      claim: string,
      body: { claim_generation: number },
    ) =>
      send<void>(
        "POST",
        path`/api/workspaces/${ws}/tasks/${task}/claims/${claim}/release`,
        body,
      ),
  },
  candidates: {
    list: (ws: string, task: string, options?: Options) =>
      get<CompletionCandidate[]>(
        path`/api/workspaces/${ws}/tasks/${task}/candidates`,
        options,
      ),
    submit: (ws: string, task: string, body: NewCandidate) =>
      send<CompletionCandidate>(
        "POST",
        path`/api/workspaces/${ws}/tasks/${task}/candidates`,
        body,
      ),
    judgments: (ws: string, task: string, options?: Options) =>
      get<Judgment[]>(
        path`/api/workspaces/${ws}/tasks/${task}/judgments`,
        options,
      ),
  },
  approvals: {
    list: (ws: string, options?: Options) =>
      get<Approval[]>(path`/api/workspaces/${ws}/approvals`, options),
    respond: (ws: string, id: string, body: ApprovalResponse) =>
      send<Approval>(
        "POST",
        path`/api/workspaces/${ws}/approvals/${id}/respond`,
        body,
      ),
  },
  memory: {
    policy: (ws: string, options?: Options) =>
      get<{ max_hops: number; equivalents: string[][]; rejected: string[][] }>(
        path`/api/workspaces/${ws}/memory/policy`,
        options,
      ),
    updatePolicy: (ws: string, body: unknown) =>
      send("PATCH", path`/api/workspaces/${ws}/memory/policy`, body),
    search: (ws: string, query: string, options?: Options) =>
      get<FoundNotes>(
        path`/api/workspaces/${ws}/memory/search?q=${query}`,
        options,
      ),
    list: (ws: string, options?: Options) =>
      get<MemoryNote[]>(path`/api/workspaces/${ws}/memory/notes`, options),
    create: (ws: string, body: NewMemoryNote) =>
      send<MemoryNote>("POST", path`/api/workspaces/${ws}/memory/notes`, body),
    update: (ws: string, id: string, body: MemoryNotePatch) =>
      send<MemoryNote>(
        "PATCH",
        path`/api/workspaces/${ws}/memory/notes/${id}`,
        body,
      ),
    remove: (ws: string, id: string) =>
      remove(path`/api/workspaces/${ws}/memory/notes/${id}`),
  },
  collections: {
    list: (ws: string, options?: Options) =>
      get<Collection[]>(path`/api/workspaces/${ws}/collections`, options),
    create: (ws: string, body: NewCollection) =>
      send<Collection>("POST", path`/api/workspaces/${ws}/collections`, body),
    /** One page of a Collection, in the order its Records were made. */
    records: recordPage,
    /** The whole Collection. */
    allRecords: (ws: string, slug: string, options?: Options) =>
      everyPage((page) => recordPage(ws, slug, { ...options, ...page })),
    /** Version zero says the Record must not exist yet. */
    createRecord: (ws: string, slug: string, body: NewRecord) =>
      send<CollectionRecord>(
        "POST",
        path`/api/workspaces/${ws}/collections/${slug}/records`,
        { ...body, expected_version: 0 },
      ),
    updateRecord: (ws: string, slug: string, id: string, body: RecordPatch) =>
      send<CollectionRecord>(
        "PATCH",
        path`/api/workspaces/${ws}/collections/${slug}/records/${id}`,
        body,
      ),
  },
  duties: {
    list: (ws: string, options?: Options) =>
      get<Duty[]>(path`/api/workspaces/${ws}/duties`, options),
    create: (ws: string, body: DutyDefinition) =>
      send<Duty>("POST", path`/api/workspaces/${ws}/duties`, body),
    /** Refused when the Duty no longer does what the Requester read. */
    enable: (ws: string, id: string, read: DutyDefinition) =>
      send<EnabledDuty>(
        "POST",
        path`/api/workspaces/${ws}/duties/${id}/enable`,
        read,
      ),
    stop: (ws: string, id: string) =>
      send<Duty>("POST", path`/api/workspaces/${ws}/duties/${id}/stop`),
    takeOver: (ws: string, id: string) =>
      send<Duty>("POST", path`/api/workspaces/${ws}/duties/${id}/takeover`),
    consentInAdvance: (ws: string, id: string, body: NewAdvanceConsent) =>
      send<AdvanceConsent>(
        "POST",
        path`/api/workspaces/${ws}/duties/${id}/advance-consents`,
        body,
      ),
  },
  usage: {
    get: (ws: string, options?: Options) =>
      get<Usage>(path`/api/workspaces/${ws}/usage`, options),
  },
  /**
   * Live previews keep the routes the Preview gateway already serves; the
   * Workspace contract does not name any.
   */
  livePreview: {
    availability: (options?: Options) =>
      get<PreviewAvailability>("/api/previews/availability", options),
    status: (run: string, options?: Options) =>
      get<LivePreviewStatus>(
        path`/api/executions/${run}/live-preview`,
        options,
      ),
    stop: (run: string) =>
      send<void>("POST", path`/api/executions/${run}/live-preview/stop`),
    ticket: (livePreview: string) =>
      send<{ url: string }>("POST", "/api/previews/live-tickets", {
        live_preview_id: livePreview,
      }),
  },
};
