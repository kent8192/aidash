// Replace these wire adapters with the generated clients when the web OpenAPI export includes them.
import { apiFetch } from "../transport";
import type { TaskModel } from "../generated/models";
import type { Topology } from "./document";
export type Activity = "awake" | "asleep" | "waiting_on_person" | "failed";
export type MemberState = { id: string; state: Activity } & (
  | {
      current_work: { id: string; title: string; status: string } | null;
      cost_nanocredits: number | null;
      open_questions?: number;
      result?: never;
    }
  | {
      result: string | null;
      current_work?: never;
      cost_nanocredits?: never;
      open_questions?: never;
    }
);
export type Snapshot = {
  conducted: boolean;
  conductor: {
    model: TaskModel | null;
    state: Activity;
    cost_nanocredits: number | null;
    goal: { goal: string | null };
  } | null;
  topology: { revision: number; document: Topology } | null;
  participants: MemberState[];
  can_write?: boolean;
  thread_ids?: Record<string, string>;
};
const base = (id: string) =>
  "/api/threads/" + encodeURIComponent(id) + "/topology";
export const readTopology = (id: string, signal?: AbortSignal) =>
  apiFetch<Snapshot>(base(id), { signal });
export type MarkKind =
  | "topology_update"
  | "topology_request"
  | "question"
  | "failure"
  | "verdict"
  | "participant_state";
export type Mark = {
  id: string;
  at: string;
  kind: MarkKind;
  summary: string;
  request?: string | null;
  reasons?: string[];
  snapshot: Snapshot;
};
export type Replay = { started_at: string; initial: Snapshot; events: Mark[] };
// The history read must project every frame under the viewer's current authority.
export async function readReplay(
  id: string,
  signal: AbortSignal,
): Promise<Replay> {
  const path = base(id) + "/history";
  type Page = Replay & { next_cursor?: string | null };
  const first = await apiFetch<Page>(path, { signal });
  const events = [...first.events],
    seen = new Set<string>();
  let cursor = first.next_cursor;
  while (cursor) {
    if (seen.has(cursor)) throw new Error("Repeated replay cursor");
    seen.add(cursor);
    const page = await apiFetch<Page>(
      path + "?" + new URLSearchParams({ cursor }),
      { signal },
    );
    events.push(...page.events);
    cursor = page.next_cursor;
  }
  return {
    ...first,
    events: [...new Map(events.map((e) => [e.id, e])).values()].sort(
      (a, b) => Date.parse(a.at) - Date.parse(b.at),
    ),
  };
}
export type EditRequest = {
  expected_revision: number;
  document: unknown;
  reason: string;
  summary: string;
  changes: import("./edit-model").Change[];
};
export const sendRequest = (id: string, request: EditRequest, key: string) =>
  apiFetch<{ message_id: string }>(base(id) + "/requests", {
    method: "POST",
    headers: { "Content-Type": "application/json", "Idempotency-Key": key },
    body: JSON.stringify(request),
  });
export const startThread = (
  tenant: string | null,
  input: {
    request: string;
    node?: string;
    saved_topology?: { id: string; version: string };
    task_model?: import("../task-model").TaskModel;
    scratch_space_id?: string;
  },
) =>
  apiFetch<{ id: string }>(
    tenant
      ? "/api/tenants/" + encodeURIComponent(tenant) + "/configurator/threads"
      : "/api/threads",
    {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(input),
    },
  );
const modelPath = (tenant: string) =>
  "/api/tenants/" + encodeURIComponent(tenant) + "/conductor-model";
export const readDefault = (tenant: string, signal: AbortSignal) =>
  apiFetch<{ task_model: TaskModel | null }>(modelPath(tenant), { signal });
export const writeDefault = (tenant: string, model: TaskModel | null) =>
  apiFetch(modelPath(tenant), {
    method: "PUT",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ task_model: model }),
  });
export const saveDraft = (
  id: string,
  revision: number,
  name: string,
  description: string,
  key: string,
) =>
  apiFetch<{ id: string; version: string }>(base(id) + "/drafts", {
    method: "POST",
    headers: { "Content-Type": "application/json", "Idempotency-Key": key },
    body: JSON.stringify({ revision, name, description }),
  });
