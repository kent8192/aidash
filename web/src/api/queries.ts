import { queryOptions, type QueryClient } from "@tanstack/react-query";
import { planConnectionApi } from "@slots/plan-connections";
import { orderNotes, type ShownNote } from "../memory/model";
import { isOpen } from "../tasks/model";
import { api } from "./client";
import { statusOf } from "./errors";
import type { Session } from "./types";

/** The API has no event stream, so open screens ask again at these paces. */
const LIVE_MS = 3_000;
const LIST_MS = 10_000;
const SLOW_MS = 60_000;

/** Everything read inside one Workspace sits under this key. */
export const workspaceKey = (ws: string) => ["workspace", ws] as const;
/** Ends the reads of a Workspace the person left and drops their results. */
export function forgetWorkspace(client: QueryClient, ws: string): void {
  client.removeQueries({ queryKey: workspaceKey(ws) });
}
/** Asking again cannot turn a refusal into an answer. */
export function retryRead(failures: number, error: Error): boolean {
  const status = statusOf(error);
  return failures < 1 && (status === null || status >= 500);
}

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
  workspaces: () =>
    queryOptions({
      queryKey: ["workspaces"],
      queryFn: ({ signal }) => api.workspaces.list({ signal }),
      refetchInterval: SLOW_MS,
    }),
  members: (ws: string) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "members"],
      queryFn: ({ signal }) => api.members.list(ws, { signal }),
      staleTime: LIST_MS,
    }),
  connections: (ws: string) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "connections"],
      queryFn: ({ signal }) => api.connections.list(ws, { signal }),
      staleTime: LIST_MS,
    }),
  /** The person's own ChatGPT Plan; only a Personal Workspace has one. */
  plan: (ws: string) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "plan"],
      queryFn: ({ signal }) => planConnectionApi.status(ws, { signal }),
      refetchInterval: SLOW_MS,
    }),
  models: (ws: string) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "models"],
      queryFn: ({ signal }) => api.models.list(ws, { signal }),
      staleTime: LIST_MS,
    }),
  agents: (ws: string) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "agents"],
      queryFn: ({ signal }) => api.agents.list(ws, { signal }),
      staleTime: LIST_MS,
    }),
  skills: (ws: string) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "skills"],
      queryFn: ({ signal }) => api.skills.list(ws, { signal }),
      staleTime: LIST_MS,
    }),
  plugins: (ws: string) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "plugins"],
      queryFn: ({ signal }) => api.plugins.list(ws, { signal }),
      // Agents bring packages in and test them too.
      refetchInterval: LIST_MS,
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
      // 404 says this server or this Run has no Live preview to follow.
      refetchInterval: ({ state }) => statusOf(state.error) !== 404 && LIVE_MS,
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
      queryFn: ({ signal }) => api.collections.records(ws, slug, { signal }),
      refetchInterval: LIST_MS,
    }),
  scripts: (ws: string) =>
    queryOptions({
      queryKey: [...workspaceKey(ws), "scripts"],
      queryFn: ({ signal }) => api.scripts.list(ws, { signal }),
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
