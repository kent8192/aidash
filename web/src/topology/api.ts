// Replace these wire adapters with the generated clients when the web OpenAPI export includes them.
import { apiFetch } from "../transport";
import {
  getRegistryPlaybookImportUrl,
  tenantConductorModelUpdate,
  threadPlaybookDraft,
} from "../generated/aidash";
import type {
  InterventionSummary,
  JudgmentActivity,
  RegistryCreateResult,
  Task,
  RequestSaveTopology,
  TaskModel,
} from "../generated/models";
import type { Topology } from "./document";
import type { PlaybookPlanView } from "./playbook-plan";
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
export type FileDigest = {
  path: string;
  sha256: string;
  bytes: number;
};
export type AcpItemMetadata = {
  exchange_id: string;
  harness: string;
  saved_files?: FileDigest[];
  findings_ref?: string | null;
};
export type QueueItemStatus =
  | "pending"
  | "running"
  | "waiting_sign_in"
  | "waiting_api_key"
  | "waiting_outage"
  | "needs_reconciliation"
  | "completed"
  | "failed"
  | "fold_conflict"
  | "cancelled";
export type QueueItemParticipant = {
  id: string;
  task_id?: string | null;
  status: string;
  wait_reason?: string | null;
};
export type QueueItemHistoryEntry = {
  judgment_run?: JudgmentActivity | null;
  seq: number;
  operation: string;
  from?: string | null;
  to?: string | null;
  thread?: string | null;
  round?: number | null;
  request_id?: string | null;
  reason?: string | null;
};
export type DeliveryState = "undecided" | "on_hold" | "accepted" | "rejected";
export type DeliveryEvidenceStatus = "verified" | "absent" | "unverifiable";
export type DeliveryView = {
  recipient: string;
  state: DeliveryState;
  version: number;
  reason?: string | null;
  evidence: DeliveryEvidenceStatus;
};
export type FollowUpClosure =
  | "cancelled"
  | "origin_ended"
  | "authority_revoked"
  | "expired"
  | "subnode_ended";
export type FollowUpState =
  | "admitted"
  | "running"
  | "completed"
  | "delivered"
  | "observed"
  | { closed: FollowUpClosure };
export type FollowUpSummary = {
  request_id: string;
  delivery_ref: string;
  requester: string;
  producer: string;
  original_deliverable: string;
  additions?: string[];
  state: FollowUpState;
  deadline: string;
};
export type ManifestEntry = {
  item_id: string;
  wave: string;
  wave_name?: string | null;
  status: QueueItemStatus;
  attempts?: number;
  wait_reason?: string | null;
  revision?: number | null;
  output_dir: string;
  child_task_id?: string | null;
  summary?: string | null;
  error?: string | null;
  acp?: AcpItemMetadata | null;
  participants?: QueueItemParticipant[];
  history?: QueueItemHistoryEntry[];
  topology?: Topology | null;
  deliveries?: DeliveryView[];
  follow_ups?: FollowUpSummary[];
};
export type SignInHold = {
  profile: { requester: string; harness: string };
  request_id: string;
};
export type SharedOutageHold = {
  dependency_scope: string;
  reason: string;
  reset_at?: string | null;
  metered_fallback_forbidden: boolean;
};
export type AcpProfileKey = {
  tenant: string;
  requester_subject: string;
  harness: "claude_code" | "codex" | "antigravity";
};
export type ProfileHoldKind = "sign_in" | "api_key" | "allowance_outage";
export type ProfileHoldRecord = {
  hold_id: string;
  profile: AcpProfileKey;
  kind: ProfileHoldKind;
  hold_generation: number;
  credential_generation: number;
  reason: string;
  resets_at?: string | null;
  expired?: boolean;
};
export type WorkQueueSummary = {
  queue: string;
  current_wave?: string | null;
  total: number;
  pending: number;
  running: number;
  waiting_outage: number;
  completed: number;
  failed: number;
  fold_conflicts: number;
  cancelled: number;
  current_concurrency: number;
  max_concurrency?: number | null;
  capacity_waiting?: boolean;
  circuit_broken: boolean;
  breaker_hold?: BreakerHold | null;
  sign_in_hold?: SignInHold | null;
  outage_hold?: SharedOutageHold | null;
  profile_holds?: ProfileHoldRecord[];
  evidence_gates_retired?: boolean;
  items: ManifestEntry[];
};
/// The first items of a Work Queue failed one after another, so the host
/// holds the queue instead of cancelling it (#1849). The Conductor may resume
/// it twice; after that `person_required` is set and a person decides.
export type BreakerHold = {
  reason: string;
  failed_items: string[];
  conductor_resumes_left: number;
  person_required: boolean;
};
/// A person's protective concurrency ceiling for one Work Queue (ADR 0193).
export type QueueLimit = {
  queue: string;
  max_concurrency: number;
  why_limit: string;
  revision: number;
  updated_by: string;
  updated_at: string;
};
type Confirmer = "conductor" | { exit_point: string };
export type PlannedTask = {
  fold_verification?: import("../generated/models").FoldVerificationPolicy;
  id: string;
  parent?: string | null;
  deliverable: string;
  completion_criteria: string;
  required_byproducts?: string[];
  approvals?: string[];
  topology?: Topology | null;
  dependencies: {
    producer: string;
    result: string;
    confirmed_by: Confirmer;
    version?: string;
  }[];
};
export type TaskPlanSnapshot = {
  plan: {
    revision: number;
    entries: Record<
      string,
      {
        task: PlannedTask;
        execution:
          | "ready"
          | "running"
          | "stopping"
          | "stopped"
          | "finished"
          | "failed";
        stop_reason?: string;
        execution_reason?: string;
        members?: (Pick<Task, "status" | "outcome" | "outcome_reason"> & {
          task_id: string;
          agent: string;
          intervention?: InterventionSummary;
        })[];
        retired?: string;
      }
    >;
  };
  proposals: {
    id: string;
    reason: string;
    status: "reviewing" | "draft" | "adopted" | "rejected" | "withdrawn";
    can_withdraw: boolean;
    waits?: {
      consumer: string;
      dependency: PlannedTask["dependencies"][number];
      status: "awaiting_confirmation" | "choose_version" | "producer_ended";
    }[];
    change: { revision: number; operations: unknown[] };
  }[];
  observations: {
    id: string;
    condition: string;
    event_id: string | null;
    released: boolean;
  }[];
  results: { task: string; name: string; version: string; by: Confirmer }[];
  /** Tasks that used a Deliverable known to be wrong (ADR 0253). */
  tainted_tasks?: string[];
  /** A reader who may not see who reported the taint gets no reason. */
  confirmed_taints?: {
    taint_id: string;
    deliverable_id: string;
    reason?: string;
    source_hidden?: boolean;
  }[];
  unconfirmed?: boolean;
  /** The Playbooks this Thread used and each change from them (#1497 §4). */
  playbooks: PlaybookPlanView | null;
};
export type MigrationMode = "automatic" | "approval_required" | "fixed";
export type MigrationDestination = {
  holder: string;
  instruction: string;
  units?: string[];
};
export type MigrationMapping = {
  sources: string[];
  destinations: MigrationDestination[];
  units?: string[];
  overlap_reason?: string;
  retire_reason?: string;
  select_holder?: string;
};
export type MigrationPlan = {
  id: string;
  reason: string;
  evidence: string;
  mappings: MigrationMapping[];
};
export type MigrationRecord = {
  id: string;
  reason: string;
  evidence?: string;
  from_revision: number;
  to_revision: number;
  mappings: MigrationMapping[];
  status: string;
};
export type WorkPiece = {
  id: string;
  holder: string;
};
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
  /** Which Duty stands behind each entry of the document, until it ends. */
  duties?: { id: string; duty_id: string }[];
  send_holds?: { id: string; participant: string; reason: string }[];
  can_lift_send_hold?: boolean;
  work_queues?: WorkQueueSummary[];
  queue_limits?: QueueLimit[];
  cleared_queue_revisions?: Record<string, number>;
  /// The Tenant's person-owned ceiling on a ring or loop's rounds (ADR 0193).
  rounds_cap?: number;
  can_write?: boolean;
  task_plan?: TaskPlanSnapshot;
  unconfirmed?: boolean;
  thread_ids?: Record<string, string>;
  migrations?: MigrationRecord[];
  work_pieces?: WorkPiece[];
  migration_mode?: MigrationMode;
};
const threadPath = (id: string) => "/api/threads/" + encodeURIComponent(id);
const base = (id: string) => threadPath(id) + "/topology";
export const readTopology = (id: string, signal?: AbortSignal) =>
  apiFetch<Snapshot>(base(id), { signal });
export const liftSendHold = (id: string, hold: string) =>
  apiFetch<{ lifted: boolean }>(
    base(id) + "/send-holds/" + encodeURIComponent(hold) + "/lift",
    { method: "POST" },
  );
export type MarkKind =
  | "topology_update"
  | "task_plan_revision"
  | "topology_request"
  | "topology_migration"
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
  migration?: MigrationRecord;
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
const queuePath = (id: string, queue: string, action: string) =>
  "/api/threads/" +
  encodeURIComponent(id) +
  "/queues/" +
  encodeURIComponent(queue) +
  "/" +
  action;
/// A person resumes a Breaker Hold or closes the queue, which makes its held
/// failures final (#1849).
export const queueBreaker = (
  id: string,
  queue: string,
  action: "resume" | "close",
) =>
  apiFetch<WorkQueueSummary>(queuePath(id, queue, action), { method: "POST" });
/// A person sets, replaces (`max_concurrency` set) or clears (absent) a Work
/// Queue limit. `expected_revision` is the limit revision they read.
export const setQueueLimit = (
  id: string,
  queue: string,
  change: {
    expected_revision: number;
    max_concurrency?: number;
    why_limit?: string;
  },
) =>
  apiFetch<{ revision: number; limit: QueueLimit | null }>(
    queuePath(id, queue, "limit"),
    {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(change),
    },
  );
export type EditRequest = {
  task_plan?: boolean;
  expected_revision: number;
  document: unknown;
  reason: string;
  summary: string;
  changes: import("./edit-model").Change[];
  migration?: MigrationPlan;
  migration_mode?: MigrationMode;
  approve_migration?: boolean;
};
export const sendRequest = (id: string, request: EditRequest, key: string) =>
  apiFetch<{
    message_id: string;
    plan_review?:
      | { status: "draft"; reviewing?: string }
      | {
          status: "refused";
          violations: { code: string; path: string; message: string }[];
        }
      | { status: "reviewing" | "withdrawn" | "adopted" | "rejected" };
  }>(base(id) + "/requests", {
    method: "POST",
    headers: { "Content-Type": "application/json", "Idempotency-Key": key },
    body: JSON.stringify(request),
  });
export const startThread = (
  tenant: string | null,
  input: {
    request: string;
    node?: string;
    playbooks?: { id: string; version: string }[];
    playbook_use?: "adapted" | "as_written";
    /** By Playbook id, then `task/duty` (#1659). */
    standing_duties?: Record<string, Record<string, string>>;
    task_model?: import("../task-model").TaskModel;
    scratch_space_id?: string;
    completion_review?: boolean;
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
export const writeDefault = (
  tenant: string,
  model: Parameters<typeof tenantConductorModelUpdate>[1]["task_model"],
) => tenantConductorModelUpdate(tenant, { task_model: model });
type SavedDraft = Pick<RegistryCreateResult, "id" | "version">;
/** A saved draft, or `202` while the Conductor writes its texts (#1498). */
export const saveDraft = (
  id: string,
  draft: RequestSaveTopology,
  key: string,
) =>
  threadPlaybookDraft(encodeURIComponent(id), draft, {
    headers: { "Idempotency-Key": key },
  });

/** Register one imported Playbook file, not approved (#1498). */
export const importPlaybookFile = (file: import("./playbook").PlaybookFile) =>
  apiFetch<SavedDraft>(getRegistryPlaybookImportUrl(), {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(file),
  });
