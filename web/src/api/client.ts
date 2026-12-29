import type {
  PlanAuthorizationCompleted,
  PlanAuthorizationReceived,
  PlanAuthorizationStarted,
  PlanConnectionStatus,
  PlanDisconnection,
} from "../plan-connection-api";
import { apiFetch, authenticatedFetch } from "../transport";
import type {
  AdvanceConsent,
  Agent,
  Approval,
  ApprovalResponse,
  Artifact,
  BoardEntry,
  ClaimRenewal,
  Collection,
  CollectionRecord,
  CompletionCandidate,
  Connection,
  CreatedConnection,
  Duty,
  DutyDefinition,
  EnabledDuty,
  FoundNotes,
  GoalRevision,
  HistoryDisclosure,
  Invitation,
  Json,
  Judgment,
  LivePreviewStatus,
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
  NewConnection,
  NewGoal,
  NewMemoryNote,
  NewMessage,
  NewModel,
  NewPlugin,
  NewPluginData,
  NewRecord,
  NewScript,
  NewSkill,
  NewTask,
  NewWorkspaceFile,
  Plugin,
  PluginCheck,
  PluginData,
  PluginTrial,
  PreviewAvailability,
  RecordPatch,
  Script,
  ScriptInvocation,
  Session,
  Skill,
  Task,
  TaskDetail,
  Usage,
  WorkClaim,
  Workspace,
  WorkspaceFile,
  WorkspacePatch,
} from "./types";

/** Builds a path whose interpolated values are each one encoded segment. */
export function path(
  strings: TemplateStringsArray,
  ...values: (string | number)[]
): string {
  return strings.reduce(
    (built, part, index) =>
      built + encodeURIComponent(String(values[index - 1])) + part,
  );
}

type Options = RequestInit;

const get = <T>(url: string, options?: Options) => apiFetch<T>(url, options);
const remove = (url: string) => apiFetch<void>(url, { method: "DELETE" });
function send<T>(
  method: "POST" | "PUT" | "PATCH" | "DELETE",
  url: string,
  body?: unknown,
  options?: Options,
): Promise<T> {
  return apiFetch<T>(url, {
    ...options,
    method,
    ...(body !== undefined && {
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    }),
  });
}

/** Every route of the Workspace API, in the order the contract lists them. */
export const api = {
  session: {
    get: (options?: Options) => get<Session>("/api/session", options),
  },
  workspaces: {
    list: (options?: Options) => get<Workspace[]>("/api/workspaces", options),
    create: (body: { label: string }) =>
      send<Workspace>("POST", "/api/workspaces", body),
    get: (ws: string, options?: Options) =>
      get<Workspace>(path`/api/workspaces/${ws}`, options),
    update: (ws: string, body: WorkspacePatch) =>
      send<Workspace>("PATCH", path`/api/workspaces/${ws}`, body),
    remove: (ws: string) => remove(path`/api/workspaces/${ws}`),
    transferOwnership: (ws: string, body: { new_owner_identity_id: string }) =>
      send<Workspace>(
        "POST",
        path`/api/workspaces/${ws}/transfer-ownership`,
        body,
      ),
  },
  members: {
    list: (ws: string, options?: Options) =>
      get<Member[]>(path`/api/workspaces/${ws}/members`, options),
    invite: (ws: string, body: { email: string } & HistoryDisclosure) =>
      send<Invitation>("POST", path`/api/workspaces/${ws}/invitations`, body),
    accept: (token: string, body: HistoryDisclosure) =>
      send<Workspace>("POST", path`/api/invitations/${token}/accept`, body),
    remove: (ws: string, identity: string) =>
      remove(path`/api/workspaces/${ws}/members/${identity}`),
  },
  connections: {
    list: (ws: string, options?: Options) =>
      get<Connection[]>(path`/api/workspaces/${ws}/connections`, options),
    create: (ws: string, body: NewConnection) =>
      send<CreatedConnection>(
        "POST",
        path`/api/workspaces/${ws}/connections`,
        body,
      ),
    remove: (ws: string, id: string) =>
      remove(path`/api/workspaces/${ws}/connections/${id}`),
  },
  /** The one Plan route takes each step of its sign-in as a `PUT`. */
  plan: {
    status: (ws: string, options?: Options) =>
      get<PlanConnectionStatus>(
        path`/api/workspaces/${ws}/plan-connections/chatgpt`,
        options,
      ),
    authorize: (ws: string, body: { port?: number }, options?: Options) =>
      send<PlanAuthorizationStarted>(
        "PUT",
        path`/api/workspaces/${ws}/plan-connections/chatgpt`,
        { step: "authorize", ...body },
        options,
      ),
    complete: (
      ws: string,
      body: { callback_url: string; attempt_id?: string },
      options?: Options,
    ) =>
      send<PlanAuthorizationCompleted>(
        "PUT",
        path`/api/workspaces/${ws}/plan-connections/chatgpt`,
        { step: "complete", ...body },
        options,
      ),
    receive: (
      ws: string,
      body: { attempt_id: string; receipt?: string },
      options?: Options,
    ) =>
      send<PlanAuthorizationReceived>(
        "PUT",
        path`/api/workspaces/${ws}/plan-connections/chatgpt`,
        { step: "receive", ...body },
        options,
      ),
    disconnect: (
      ws: string,
      body: { expected_revision: number },
      options?: Options,
    ) =>
      send<PlanDisconnection>(
        "DELETE",
        path`/api/workspaces/${ws}/plan-connections/chatgpt`,
        body,
        options,
      ),
  },
  models: {
    list: async (ws: string, options?: Options) =>
      (
        await get<{ models: Model[] }>(
          path`/api/workspaces/${ws}/models`,
          options,
        )
      ).models,
    create: (ws: string, body: NewModel) =>
      send<Model>("POST", path`/api/workspaces/${ws}/models`, body),
  },
  agents: {
    list: (ws: string, options?: Options) =>
      get<Agent[]>(path`/api/workspaces/${ws}/agents`, options),
    create: (ws: string, body: NewAgent) =>
      send<Agent>("POST", path`/api/workspaces/${ws}/agents`, body),
  },
  skills: {
    list: (ws: string, options?: Options) =>
      get<Skill[]>(path`/api/workspaces/${ws}/skills`, options),
    create: (ws: string, body: NewSkill) =>
      send<Skill>("POST", path`/api/workspaces/${ws}/skills`, body),
  },
  plugins: {
    list: (ws: string, options?: Options) =>
      get<Plugin[]>(path`/api/workspaces/${ws}/plugins`, options),
    create: (ws: string, body: NewPlugin) =>
      send<Plugin>("POST", path`/api/workspaces/${ws}/plugins`, body),
    /** Checks the pinned copy in isolation; it enables nothing. */
    test: (ws: string, id: string, body: PluginTrial) =>
      send<PluginCheck>(
        "POST",
        path`/api/workspaces/${ws}/plugins/${id}/test`,
        body,
      ),
    /** A person keeps the Plugin and lets Runs use it. */
    enable: (ws: string, id: string, body: { keeps_data: boolean }) =>
      send<Plugin>(
        "POST",
        path`/api/workspaces/${ws}/plugins/${id}/enable`,
        body,
      ),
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
  files: {
    list: (ws: string, options?: Options) =>
      get<WorkspaceFile[]>(path`/api/workspaces/${ws}/files`, options),
    create: (ws: string, body: NewWorkspaceFile) =>
      send<WorkspaceFile>("POST", path`/api/workspaces/${ws}/files`, body),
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
    records: (ws: string, slug: string, options?: Options) =>
      get<CollectionRecord[]>(
        path`/api/workspaces/${ws}/collections/${slug}/records`,
        options,
      ),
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
  scripts: {
    list: (ws: string, options?: Options) =>
      get<Script[]>(path`/api/workspaces/${ws}/scripts`, options),
    create: (ws: string, body: NewScript) =>
      send<Script>("POST", path`/api/workspaces/${ws}/scripts`, body),
    invoke: (ws: string, id: string, body: ScriptInvocation) =>
      send<{ output: Json }>(
        "POST",
        path`/api/workspaces/${ws}/scripts/${id}/invoke`,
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
