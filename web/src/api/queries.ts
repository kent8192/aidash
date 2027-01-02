import { queryOptions, type QueryClient } from "@tanstack/react-query";
import { planConnectionApi } from "@slots/plan-connections";
import { desktopAvailable } from "../desktop";
import { orderNotes, type ShownNote } from "../memory/model";
import { isOpen } from "../tasks/model";
import { api, PAGE_SIZE } from "./client";
import { statusOf } from "./errors";
import type { Session } from "./types";

const LIVE_MS = 3_000;
const LIST_MS = 10_000;
const SLOW_MS = 60_000;

/** Everything read about one Tenant itself sits under this key. */
export const tenantKey = (tenant: string) => ["tenant", tenant] as const;
/** Everything read inside one Workspace sits under this key. */
export const workspaceKey = (ws: string) => ["workspace", ws] as const;
/**
 * Drops what was read in every other Tenant and in every Workspace outside
 * `tenantWorkspaces`, so nothing of one Tenant lingers once another one is
 * open, while moving within a Tenant shows at once what was read before. A read
 * that a part of the screen still shows stays until that part goes.
 */
export const keepOnly = (
  client: QueryClient,
  open: {
    tenant: string;
    workspace: string | null;
    /** The Workspaces of the Tenant that this person can see. */
    tenantWorkspaces?: ReadonlySet<string>;
  },
): void => {
  client.removeQueries({
    type: "inactive",
    predicate: ({ queryKey: [scope, id] }) =>
      (scope === "tenant" && id !== open.tenant) ||
      (scope === "workspace" &&
        id !== open.workspace &&
        !open.tenantWorkspaces?.has(String(id))),
  });
};
/** Asking again cannot turn a refusal into an answer. */
export const retryRead = (failures: number, error: Error): boolean => {
  const status = statusOf(error);
  return failures < 1 && (status === null || status >= 500);
};

export type RegistryKind =
  | "connections"
  | "models"
  | "skills"
  | "agents"
  | "plugins"
  | "scripts"
  | "images";
/**
 * Reads the changed parts of a Registry again, also where a Workspace shows
 * what it can use of them.
 */
export const refreshRegistry = (
  client: QueryClient,
  tenant: string,
  ...kinds: RegistryKind[]
): Promise<void> => {
  return client.invalidateQueries({
    predicate: ({ queryKey: [scope, id, kind] }) =>
      kinds.some((changed) => changed === kind) &&
      (scope === "workspace" || (scope === "tenant" && id === tenant)),
  });
};

/** The Task itself and everything read about it. */
export const taskKey = (ws: string, task: string) =>
  [...workspaceKey(ws), "task", task] as const;

export const queries = {
  /** `null` when nobody is signed in. */
  session: () =>
    queryOptions({
      queryKey: ["session"],
      queryFn: async ({ signal }): Promise<Session | null> => {
        try {
          return await api.session.get({ signal });
        } catch (error) {
          if (statusOf(error) === 401) return null;
          throw error;
        }
      },
      staleTime: ({ state }) => (state.data ? SLOW_MS : 0),
    }),
  mcpClients: () =>
    queryOptions({
      queryKey: ["mcp-clients"],
      queryFn: ({ signal }) => api.mcpClients.list({ signal }),
      retry: false,
    }),
  /** What waits for this person, wherever they are. */
  inbox: () =>
    queryOptions({
      queryKey: ["inbox"],
      queryFn: ({ signal }) => api.inbox.get({ signal }),
      refetchInterval: LIST_MS,
      // The desktop app tells the person also while its window is hidden.
      refetchIntervalInBackground: desktopAvailable(),
    }),
  invitation: (token: string) =>
    queryOptions({
      queryKey: ["invitation", token],
      queryFn: ({ signal }) => api.invitations.get(token, { signal }),
    }),
  tenants: () =>
    queryOptions({
      queryKey: ["tenants"],
      queryFn: ({ signal }) => api.tenants.list({ signal }),
      refetchInterval: SLOW_MS,
    }),
  /** Every Workspace of every Tenant, also those that are not joined yet. */
  workspaces: () =>
    queryOptions({
      queryKey: ["workspaces"],
      queryFn: ({ signal }) => api.workspaces.list({ signal }),
      refetchInterval: SLOW_MS,
    }),
  /** The Tenant with what it spent this month. */
  tenant: (tenant: string) =>
    queryOptions({
      queryKey: [...tenantKey(tenant), "detail"],
      queryFn: ({ signal }) => api.tenants.get(tenant, { signal }),
      refetchInterval: LIST_MS,
    }),
  tenantMembers: (tenant: string) =>
    queryOptions({
      queryKey: [...tenantKey(tenant), "members"],
      queryFn: ({ signal }) => api.tenantMembers.list(tenant, { signal }),
      staleTime: LIST_MS,
    }),
  dependencyPolicy: (tenant: string) =>
    queryOptions({
      queryKey: [...tenantKey(tenant), "dependency-policy"],
      queryFn: ({ signal }) => api.dependencyPolicy.get(tenant, { signal }),
      staleTime: LIST_MS,
    }),
  audit: (
    tenant: string,
    params: { before?: string; limit?: number; subject_id?: string } = {},
  ) =>
    queryOptions({
      queryKey: [
        ...tenantKey(tenant),
        "audit",
        params.subject_id ?? "",
        params.before ?? "",
        params.limit ?? 50,
      ],
      queryFn: ({ signal }) => api.audit.page(tenant, { ...params, signal }),
      staleTime: LIST_MS,
    }),
  /** The person's own ChatGPT Plan; only a Personal Tenant has one. */
  plan: (tenant: string) =>
    queryOptions({
      queryKey: [...tenantKey(tenant), "plan"],
      queryFn: ({ signal }) => planConnectionApi.status(tenant, { signal }),
      refetchInterval: SLOW_MS,
    }),
  /** Their own sign-ins to External Agents; only a Personal Tenant has any. */
  profiles: (tenant: string) =>
    queryOptions({
      queryKey: [...tenantKey(tenant), "profiles"],
      queryFn: ({ signal }) => api.profiles.list(tenant, { signal }),
      refetchInterval: ({ state }) =>
        state.data?.some((profile) => profile.state === "pending")
          ? LIVE_MS
          : SLOW_MS,
    }),
  configuratorStatus: (tenant: string) =>
    queryOptions({
      queryKey: [...tenantKey(tenant), "configurator", "status"],
      queryFn: ({ signal }) => api.configurator.status(tenant, { signal }),
      staleTime: LIST_MS,
    }),
  configuratorSessions: (tenant: string) =>
    queryOptions({
      queryKey: [...tenantKey(tenant), "configurator", "sessions"],
      queryFn: ({ signal }) => api.configurator.sessions(tenant, { signal }),
      staleTime: LIST_MS,
    }),
  configuratorSession: (tenant: string, session: string) =>
    queryOptions({
      queryKey: [...tenantKey(tenant), "configurator", "session", session],
      queryFn: ({ signal }) =>
        api.configurator.session(tenant, session, { signal }),
      staleTime: LIST_MS,
    }),
  /** Who can open the Workspace. */
  members: (ws: string) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "members"],
      queryFn: ({ signal }) => api.members.list(ws, { signal }),
      staleTime: LIST_MS,
    }),
  /** This and the next five: what Runs of the Workspace can use. */
  connections: (ws: string) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "connections"],
      queryFn: ({ signal }) => api.available.connections(ws, { signal }),
      staleTime: LIST_MS,
    }),
  models: (ws: string) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "models"],
      queryFn: ({ signal }) => api.available.models(ws, { signal }),
      staleTime: LIST_MS,
    }),
  agents: (ws: string) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "agents"],
      queryFn: ({ signal }) => api.available.agents(ws, { signal }),
      staleTime: LIST_MS,
    }),
  skills: (ws: string) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "skills"],
      queryFn: ({ signal }) => api.available.skills(ws, { signal }),
      staleTime: LIST_MS,
    }),
  plugins: (ws: string) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "plugins"],
      queryFn: ({ signal }) => api.available.plugins(ws, { signal }),
      staleTime: LIST_MS,
    }),
  scripts: (ws: string) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "scripts"],
      queryFn: ({ signal }) => api.available.scripts(ws, { signal }),
    }),
  images: (ws: string) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "images"],
      queryFn: ({ signal }) => api.available.images(ws, { signal }),
      staleTime: LIST_MS,
    }),
  pluginData: (ws: string, agent: string, plugin: string) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "plugin-data", agent, plugin],
      queryFn: ({ signal }) => api.plugins.data(ws, agent, plugin, { signal }),
    }),
  files: (ws: string) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "files"],
      queryFn: ({ signal }) => api.files.list(ws, { signal }),
    }),
  /** An upload to the same path is another version, so this one stays. */
  fileContent: (ws: string, file: string, version: number) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "file", file, version],
      queryFn: async ({ signal }) =>
        (await api.files.content(ws, file, version, { signal })).arrayBuffer(),
      staleTime: Infinity,
      gcTime: SLOW_MS,
    }),
  tasks: (ws: string) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "tasks"],
      queryFn: ({ signal }) => api.tasks.list(ws, { signal }),
      refetchInterval: LIST_MS,
    }),
  task: (ws: string, task: string) =>
    queryOptions({
      queryKey: [...taskKey(ws, task), "detail"],
      queryFn: ({ signal }) => api.tasks.get(ws, task, { signal }),
      // A finished Task no longer changes.
      refetchInterval: ({ state }) =>
        (!state.data || isOpen(state.data)) && LIVE_MS,
    }),
  /** `live` is whether the Task is open, here and in the reads below. */
  messages: (ws: string, task: string, live: boolean) =>
    queryOptions({
      queryKey: [...taskKey(ws, task), "messages"],
      queryFn: ({ signal }) => api.messages.list(ws, task, { signal }),
      refetchInterval: live && LIVE_MS,
    }),
  board: (ws: string, task: string, live: boolean) =>
    queryOptions({
      queryKey: [...taskKey(ws, task), "board"],
      queryFn: ({ signal }) => api.messages.board(ws, task, { signal }),
      refetchInterval: live && LIVE_MS,
    }),
  claims: (ws: string, task: string, live: boolean) =>
    queryOptions({
      queryKey: [...taskKey(ws, task), "claims"],
      queryFn: ({ signal }) => api.claims.list(ws, task, { signal }),
      refetchInterval: live && LIVE_MS,
    }),
  candidates: (ws: string, task: string, live: boolean) =>
    queryOptions({
      queryKey: [...taskKey(ws, task), "candidates"],
      queryFn: ({ signal }) => api.candidates.list(ws, task, { signal }),
      refetchInterval: live && LIVE_MS,
    }),
  judgments: (ws: string, task: string, live: boolean) =>
    queryOptions({
      queryKey: [...taskKey(ws, task), "judgments"],
      queryFn: ({ signal }) => api.candidates.judgments(ws, task, { signal }),
      refetchInterval: live && LIVE_MS,
    }),
  artifacts: (ws: string, task: string, live: boolean) =>
    queryOptions({
      queryKey: [...taskKey(ws, task), "artifacts"],
      queryFn: ({ signal }) => api.artifacts.list(ws, task, { signal }),
      refetchInterval: live && LIVE_MS,
    }),
  /**
   * The Task over time. While its stream tells what happens, it is read just
   * to be sure; a long one is read less often, because it is all there is.
   */
  timeline: (ws: string, task: string, poll: "often" | "slowly" | false) =>
    queryOptions({
      queryKey: [...taskKey(ws, task), "timeline"],
      queryFn: ({ signal }) => api.tasks.timeline(ws, task, { signal }),
      refetchInterval: ({ state }) =>
        poll &&
        (poll === "often" ? LIVE_MS : LIST_MS) *
          Math.max(1, Math.ceil((state.data?.activities.length ?? 0) / 2000)),
    }),
  /** Read when somebody opens the step; it can expire or be withdrawn. */
  activityDetail: (ws: string, task: string, activity: string) =>
    queryOptions({
      queryKey: [...taskKey(ws, task), "activity", activity],
      queryFn: ({ signal }) =>
        api.tasks.activityDetail(ws, task, activity, { signal }),
      staleTime: SLOW_MS,
    }),
  /** How the Runs of the Workspace are doing over the last minutes. */
  monitoring: (ws: string, windowMinutes: number) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "monitoring", windowMinutes],
      queryFn: ({ signal }) =>
        api.monitoring.read(ws, windowMinutes, { signal }),
      refetchInterval: LIST_MS,
    }),
  /** A published version never changes, so its bytes are read once. */
  artifactContent: (ws: string, artifact: string, version: number) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "artifact", artifact, version],
      queryFn: async ({ signal }) =>
        (
          await api.artifacts.content(ws, artifact, version, { signal })
        ).arrayBuffer(),
      staleTime: Infinity,
      gcTime: SLOW_MS,
    }),
  livePreview: (ws: string, run: string) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "live-preview", run],
      queryFn: ({ signal }) => api.livePreview.status(run, { signal }),
      retry: false,
      // 404 says that this Run is not open to this person any more. Most Runs
      // never start a preview, so a Run without one is asked less often.
      refetchInterval: ({ state }) =>
        statusOf(state.error) !== 404 &&
        (state.data?.live_preview ? LIVE_MS : LIST_MS),
    }),
  previewAvailability: () =>
    queryOptions({
      queryKey: ["preview-availability"],
      queryFn: ({ signal }) => api.livePreview.availability({ signal }),
      staleTime: SLOW_MS,
    }),
  approvals: (ws: string) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "approvals"],
      queryFn: ({ signal }) => api.approvals.list(ws, { signal }),
      refetchInterval: LIVE_MS * 2,
    }),
  /** The notes that match, best first; every note, newest first, for no query. */
  notes: (ws: string, query: string) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "memory", query],
      queryFn: async ({
        signal,
      }): Promise<{ notes: ShownNote[]; has_more: boolean }> =>
        query
          ? api.memory.search(ws, query, { signal })
          : {
              notes: orderNotes(await api.memory.list(ws, { signal })),
              has_more: false,
            },
    }),
  collections: (ws: string) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "collections"],
      queryFn: ({ signal }) => api.collections.list(ws, { signal }),
    }),
  records: (ws: string, slug: string) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "records", slug],
      queryFn: ({ signal }) => api.collections.allRecords(ws, slug, { signal }),
      // The same number of requests, however many pages the Collection has.
      refetchInterval: ({ state }) =>
        LIST_MS * Math.max(1, Math.ceil((state.data?.length ?? 0) / PAGE_SIZE)),
    }),
  duties: (ws: string) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "duties"],
      queryFn: ({ signal }) => api.duties.list(ws, { signal }),
      refetchInterval: LIST_MS,
    }),
  usage: (ws: string) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "usage"],
      queryFn: ({ signal }) => api.usage.get(ws, { signal }),
      refetchInterval: LIST_MS,
    }),
};

/** The Tenant Registry itself, which its administrators change. */
export const registry = {
  connections: (tenant: string) =>
    queryOptions({
      queryKey: [...tenantKey(tenant), "connections"],
      queryFn: ({ signal }) => api.connections.list(tenant, { signal }),
      staleTime: LIST_MS,
    }),
  models: (tenant: string) =>
    queryOptions({
      queryKey: [...tenantKey(tenant), "models"],
      queryFn: ({ signal }) => api.models.list(tenant, { signal }),
      staleTime: LIST_MS,
    }),
  skills: (tenant: string) =>
    queryOptions({
      queryKey: [...tenantKey(tenant), "skills"],
      queryFn: ({ signal }) => api.skills.list(tenant, { signal }),
      staleTime: LIST_MS,
    }),
  agents: (tenant: string) =>
    queryOptions({
      queryKey: [...tenantKey(tenant), "agents"],
      queryFn: ({ signal }) => api.agents.list(tenant, { signal }),
      staleTime: LIST_MS,
    }),
  plugins: (tenant: string) =>
    queryOptions({
      queryKey: [...tenantKey(tenant), "plugins"],
      queryFn: ({ signal }) => api.plugins.list(tenant, { signal }),
      // Agents bring packages in and test them too.
      refetchInterval: LIST_MS,
    }),
  scripts: (tenant: string) =>
    queryOptions({
      queryKey: [...tenantKey(tenant), "scripts"],
      queryFn: ({ signal }) => api.scripts.list(tenant, { signal }),
      staleTime: LIST_MS,
    }),
  images: (tenant: string) =>
    queryOptions({
      queryKey: [...tenantKey(tenant), "images"],
      queryFn: ({ signal }) => api.images.list(tenant, { signal }),
      refetchInterval: ({ state }) =>
        state.data?.images.some(
          (img) => img.status === "importing" || img.status === "inspecting",
        )
          ? LIVE_MS
          : LIST_MS,
    }),
  imageInspection: (tenant: string, id: string) =>
    queryOptions({
      queryKey: [...tenantKey(tenant), "images", id, "inspection"],
      queryFn: ({ signal }) => api.images.inspection(tenant, id, { signal }),
      staleTime: LIST_MS,
    }),
};
