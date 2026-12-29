/**
 * The JSON of the Workspace API. Fields and enum values are snake_case, times
 * are RFC 3339 strings, and money is in nanocredits (10^9 per credit).
 */
export type Json =
  | null
  | boolean
  | number
  | string
  | Json[]
  | { [key: string]: Json };
export type JsonObject = { [key: string]: Json };

export type Session = {
  identity_id: string;
  display_name: string | null;
  email: string | null;
};

// Workspaces ---------------------------------------------------------------

export type WorkspaceKind = "personal" | "shared";
export type Workspace = {
  id: string;
  slug: string;
  label: string;
  kind: WorkspaceKind;
  owner_identity_id: string;
  dreaming_enabled: boolean;
  monthly_budget_nanocredits: number | null;
  created_at: string;
  updated_at: string;
};
export type WorkspacePatch = Partial<
  Pick<Workspace, "label" | "dreaming_enabled" | "monthly_budget_nanocredits">
>;
export type Member = {
  identity_id: string;
  role: "owner" | "member";
  display_name: string | null;
  email: string | null;
  joined_at: string;
};
/** Sharing opens every earlier Task and Artifact, so both people confirm it. */
export type HistoryDisclosure = { history_disclosure_accepted: true };
export type Invitation = { token: string; expires_at: string };

// Connections and models ---------------------------------------------------

export type Connection = {
  id: string;
  /** Scripts call it by this name, which no other live Connection has. */
  name: string;
  provider: string;
  /** The account the credential belongs to, when the provider names one. */
  account: string | null;
  destinations: string[];
  operations: string[];
  /** Usable only while active: before that the Owner has to sign in. */
  state: "pending" | "active" | "needs_reconnection" | "revoked";
  created_at: string;
};
export type NewConnection = {
  name: string;
  provider: string;
  destinations: string[];
  operations: string[];
  /** Write-only: no response returns it. */
  credential?: string;
};
export type CreatedConnection = Connection & {
  /** Where the Owner signs in when the provider uses OAuth. */
  authorization_url?: string | null;
};
export type Model = {
  id: string;
  version: string;
  /** The provider's own name for the model. */
  slug: string;
  label: string;
  provider: string;
  /** The Connection that pays, or the Owner's ChatGPT Plan. */
  source:
    | { kind: "connection"; connection_id: string }
    | { kind: "chatgpt_plan" };
};
export type NewModel = Pick<Model, "slug" | "label" | "source">;

// Agents, Skills and Plugins -----------------------------------------------

export type Agent = {
  id: string;
  version: string;
  name: string;
  description: string;
  instructions: string;
  model_id: string;
  skill_ids: string[];
  plugin_ids: string[];
  removed_default_tools: string[];
  created_at: string;
};
export type NewAgent = Omit<Agent, "id" | "version" | "created_at">;
export type Skill = {
  id: string;
  version: string;
  name: string;
  description: string;
  created_at: string;
};
export type NewSkill = {
  name: string;
  description: string;
  instructions: string;
};

export type PluginSource =
  | { kind: "marketplace"; plugin_id: string; version: string }
  /** The URL names a commit, so the package cannot change underneath. */
  | { kind: "github"; url: string }
  | { kind: "artifact"; artifact_id: string; version: number };
/** A part of a package: a Skill by its directory, a server by its name. */
export type PluginComponent =
  | "manifest"
  | "mcp"
  | { skill: string }
  | { server: string };
export type PluginFinding = {
  component: PluginComponent;
  /** An ignored part has no effect; a skipped one is missing from the rest. */
  outcome: "ignored" | "skipped";
  reason: string;
  detail: string;
};
/** One tool call that a test makes, to see the tool work. */
export type TrialCall = { server: string; tool: string; arguments: Json };
/** What the workflow needs from the package. The test fails without it. */
export type PluginTrial = {
  components: PluginComponent[];
  calls: TrialCall[];
};
/** Why the workflow cannot rely on the package. */
export type PluginProblem =
  | {
      problem: "skipped";
      component: PluginComponent;
      reason: string;
      detail: string;
    }
  | { problem: "missing"; component: PluginComponent }
  | { problem: "unreachable"; server: string; cause: string }
  /** It answers, and no call has shown that one of its tools works. */
  | { problem: "untried"; server: string }
  | { problem: "no_tool"; server: string; tool: string }
  | { problem: "not_called"; server: string; tool: string }
  | { problem: "call_failed"; server: string; tool: string; cause: string };
export type PluginCheck = {
  /** The copy that was tested. The report says nothing about any other. */
  digest: string;
  findings: PluginFinding[];
  problems: PluginProblem[];
  checked_at: string;
};
export type Plugin = {
  id: string;
  workspace_id: string;
  /** The pinned copy. A changed package is another Plugin. */
  package: {
    digest: string;
    name: string;
    source: PluginSource;
    version?: string;
    license?: string;
    skills: string[];
    servers: { [name: string]: Json };
    findings: PluginFinding[];
  };
  /** The person who keeps it; `null` while it is only here to be tested. */
  saved_by: string | null;
  enabled: boolean;
  /** Whether it keeps data between Runs. */
  keeps_data: boolean;
  /** An observation for people to read. It enables nothing. */
  last_check: PluginCheck | null;
  created_at: string;
  updated_at: string;
};
export type NewPlugin = { source: PluginSource };
/** What one Agent's Runs keep in a Plugin that was allowed to keep data. */
export type PluginData = {
  agent_id: string;
  plugin_id: string;
  /** Raised by each save, zero before the first. */
  version: number;
  files: { path: string; size_bytes: number }[];
  updated_at: string | null;
};
export type NewPluginData = {
  files: { path: string; content_base64: string }[];
  expected_version: number;
};

// Files and Artifacts ------------------------------------------------------

/** The newest version of one file. An upload to its path adds another. */
export type WorkspaceFile = {
  id: string;
  version: number;
  workspace_id: string;
  path: string;
  media_type: string;
  size_bytes: number;
  sha256: string;
  created_by: string;
  created_at: string;
};
export type NewWorkspaceFile = {
  upload_id: string;
  path: string;
  /** The version it replaces, so that nobody loses an upload unseen. */
  expected_version?: number;
};
/** The units of one input that a version covers, both ends included. */
export type CompletedRange = { unit: string; from: number; through: number };
export type ArtifactFile = { path: string; sha256: string; size_bytes: number };
/** One published version; nothing changes it afterwards. */
export type Artifact = {
  id: string;
  workspace_id: string;
  task_id: string;
  name: string;
  version: number;
  sha256: string;
  size_bytes: number;
  media_type: string;
  author_run_id: string;
  author_generation: number;
  input_version: string | null;
  completed_range: CompletedRange | null;
  files_manifest: ArtifactFile[] | null;
  created_at: string;
};
export type ArtifactRef = { artifact_id: string; version: number };
export type NewArtifact = {
  upload_id: string;
  name: string;
  input_version?: string;
  completed_range?: CompletedRange;
};

// Tasks --------------------------------------------------------------------

export type TaskStatus =
  | "active"
  | "waiting_for_human"
  | "completed"
  | "stopped"
  | "failed";
export type Task = {
  id: string;
  workspace_id: string;
  requester_identity_id: string;
  title: string;
  status: TaskStatus;
  current_goal_revision: number;
  initial_participants: number;
  max_concurrency: number;
  budget_limit_nanocredits: number | null;
  judge_headroom_nanocredits: number;
  max_judgment_attempts: number;
  started_judgment_attempts: number;
  max_all_retired_review_rounds: number;
  all_retired_review_rounds: number;
  deliverable_candidate_id: string | null;
  duty_event_id: string | null;
  created_at: string;
  updated_at: string;
};
export type GoalRevision = {
  revision: number;
  text: string;
  /** The Requester, who asked for it or agreed to it. */
  agreed_by: string;
  created_at: string;
};
export type RunPhase =
  | "ready"
  | "running"
  | "waiting_for_human"
  | "waiting_for_operation"
  | "retired"
  | "completed"
  | "stopped"
  | "failed";
export type TaskRun = {
  id: string;
  workspace_id: string;
  task_id: string;
  role_kind: "participant" | "goal_judge" | "dreaming";
  agent_id: string;
  agent_version: string;
  is_task_local_specialist: boolean;
  phase: RunPhase;
  execution_generation: number;
  lease_holder_worker_id: string | null;
  lease_expires_at: string | null;
  last_progress_at: string;
  stall_warned_at: string | null;
  scratch_checkpoint_id: string | null;
  scratch_gap_detected: boolean;
};
export type TaskDetail = Task & { goals: GoalRevision[]; runs: TaskRun[] };
export type NewTask = {
  /** Becomes Goal revision 1; work starts at once. */
  request: string;
  title?: string;
  initial_participants: number;
  budget_limit_nanocredits?: number;
  max_judgment_attempts?: number;
  input_file_ids?: string[];
};
export type NewGoal = { text: string; expected_revision: number };

export type BoardEntryKind =
  | "announcement"
  | "claim"
  | "finding"
  | "progress"
  | "handover"
  | "candidate_submitted"
  | "judge_defect"
  | "goal_revised"
  | "question";
export type Author =
  | { author_kind: "person" | "run"; author_id: string }
  | { author_kind: "system" };
export type Message = Author & {
  id: string;
  workspace_id: string;
  task_id: string;
  reply_to_id: string | null;
  board_kind: BoardEntryKind | null;
  body: string;
  artifact_refs: ArtifactRef[];
  claim_id: string | null;
  created_at: string;
};
/**
 * What a Message settles while its Task waits for a person. The Requester and
 * the Owner can settle something; from anyone else it is refused.
 */
export type TaskResponse =
  /** Answers the Goal judge, who then examines the submission again. */
  | { kind: "preference" | "information"; candidate_id: string }
  /** `allow` adds to the limits of the Task; what was used stays used. */
  | {
      kind: "continue";
      allow: { judgment_attempts?: number; review_rounds?: number };
    };
export type NewMessage = {
  body: string;
  reply_to_id?: string;
  /** Aidash itself posts claims, candidates, defects and Goal revisions. */
  board_kind?: Exclude<
    BoardEntryKind,
    "claim" | "candidate_submitted" | "judge_defect" | "goal_revised"
  >;
  response?: TaskResponse;
};

/** `?view=board`: a Message with what is true now about what it names. */
export type BoardEntry = {
  message: Message;
  /** The claim it announced; a later holder shows here too. */
  claim:
    | {
        state: "held";
        holder_run_id: string;
        expires_at: string;
        hard_cap_at: string;
      }
    | { state: "free" }
    | null;
  artifacts: (ArtifactRef & { name: string; newest_version: number })[];
  replies: number;
};

/** The claim on one resource: one row for each, whoever holds it. */
export type WorkClaim = {
  id: string;
  workspace_id: string;
  task_id: string;
  resource_kind: string;
  resource_key: string;
  input_version: string;
  holder_run_id: string;
  claim_generation: number;
  initial_granted_at: string;
  hard_cap_at: string;
  expires_at: string;
  released_at: string | null;
  /** Peers that asked while someone else held it, in order. */
  waiting_run_ids: string[];
};
export type NewClaim = Pick<
  WorkClaim,
  "resource_kind" | "resource_key" | "input_version"
>;
export type ClaimRenewal = {
  claim_generation: number;
  /** Work not used to renew this claim before; a heartbeat earns no time. */
  progress_fingerprint: string;
};
export type CandidateStatus =
  | "pending_judgment"
  | "queued"
  | "superseded"
  | "accepted"
  | "defect_reported"
  | "needs_human_decision";
export type CompletionCandidate = {
  id: string;
  workspace_id: string;
  task_id: string;
  goal_revision: number;
  submitter_run_id: string;
  content_fingerprint: string;
  answer_text: string;
  artifact_versions: ArtifactRef[];
  status: CandidateStatus;
  created_at: string;
};
export type NewCandidate = Pick<
  CompletionCandidate,
  "goal_revision" | "answer_text" | "artifact_versions"
> & {
  /** The active candidate this one replaces; only its submitter may. */
  replaces_candidate_id?: string;
};
export type Defect = {
  unmet_condition: string;
  affected:
    | { in: "answer" }
    | { in: "artifact"; version: ArtifactRef; location?: string | null };
  /** How to see it for oneself. */
  reproduction: string;
  correction: string;
};
export type Verdict =
  | { verdict: "accepted"; reason: string }
  | { verdict: "defect_reported"; defects: Defect[] }
  /** Only a person can settle what the judge asks here. */
  | { verdict: "needs_human_decision"; question: string; reason: string };
/** One started judgment. It counts whatever becomes of its verdict. */
export type Judgment = {
  id: string;
  workspace_id: string;
  task_id: string;
  candidate_id: string;
  goal_revision: number;
  judge_run_id: string;
  /** Which of the Task's attempts it is. */
  number: number;
  state:
    | "investigating"
    /** The verdict is stored and about to be applied. */
    | "verdict_recorded"
    | "adopted"
    /** The submission or the Goal moved on first. */
    | "discarded"
    /** It ended without a verdict. */
    | "inconclusive";
  /** Model calls made so far. */
  dispatches: number;
  verdict: Verdict | null;
  started_at: string;
  settled_at: string | null;
};

// Approvals ----------------------------------------------------------------

/** One call, down to its arguments. Consent to it covers nothing else. */
export type ExactCall = {
  connection_id: string;
  /** The host it goes to. */
  destination: string;
  operation: string;
  /** What it acts on, such as a repository or a recipient. */
  target: string;
  arguments_sha256: string;
};
export type ExternalOperationState =
  | "reserved"
  | "consent_pending"
  | "payload_conflict"
  | "dispatched_outcome_unknown"
  | "succeeded"
  | "definitely_not_sent"
  | "failed_after_send"
  | "stopped";
export type OperationReceipt = {
  source: "response" | "service_record" | "person_supplied";
  /** The service's name for it. */
  reference: string;
  outcome: "succeeded" | "failed" | "not_sent";
  supplied_by: string | null;
  recorded_at: string;
};
type ApprovalBase = {
  id: string;
  task_id: string;
  /** The Run that wants to make the call, or made it. */
  run_id: string;
  /** Every Run that asks for the same action shares one operation. */
  operation_id: string;
  call: ExactCall;
  /** What `call.arguments_sha256` is the digest of. */
  arguments: Json;
  connection_name: string;
  created_at: string;
};
export type ConsentApproval = ApprovalBase & {
  kind: "consent";
  /** A call that changed before it left makes its consent `invalidated`. */
  status: "pending" | "approved" | "denied" | "invalidated";
  /** Why the call needs a person. */
  reason: string;
};
export type OperationApproval = ApprovalBase & {
  kind: "operation";
  state: ExternalOperationState;
  /** What a second Run would send instead, until a person picks one. */
  conflicting: { call: ExactCall; arguments: Json } | null;
  receipts: OperationReceipt[];
  /** Set when a person ended what depends on the unknown outcome. */
  dependent_work_stopped_at: string | null;
  dispatched_at: string | null;
};
export type Approval = ConsentApproval | OperationApproval;
export type ApprovalResponse =
  | { kind: "consent"; decision: "approve" | "deny"; call: ExactCall }
  | {
      kind: "operation";
      operation_id: string;
      resolution: "attach_receipt";
      reference: string;
    }
  | {
      kind: "operation";
      operation_id: string;
      resolution: "pick_call";
      call: ExactCall;
    }
  | { kind: "operation"; operation_id: string; resolution: "stop" };

// Memory -------------------------------------------------------------------

/** A note as a search finds it. Who wrote it is left out: it adds no weight. */
export type FoundNote = {
  id: string;
  title: string;
  body: string;
  tags: string[];
  revision: number;
  updated_at: string;
};
export type FoundNotes = {
  /** Best match first. */
  notes: FoundNote[];
  /** Whether more notes matched than these. */
  has_more: boolean;
};
export type MemoryNote = FoundNote & {
  workspace_id: string;
  /** The item the note is withdrawn with; a note a person wrote has none. */
  source: {
    kind: "task" | "message" | "artifact" | "workspace_file";
    id: string;
    version: number;
  } | null;
  updated_by_kind: "person" | "agent" | "dreaming";
};
export type NewMemoryNote = Pick<MemoryNote, "title" | "body" | "tags">;
export type MemoryNotePatch = NewMemoryNote & { expected_revision: number };

// Collections and Scripts --------------------------------------------------

export type RuleKind =
  | "unique"
  | "required"
  | { type: "text" | "number" | "integer" | "boolean" | "datetime" }
  | {
      reference: {
        target_collection_id: string;
        target_collection_name?: string;
      };
    };
export type CollectionRule = {
  id: string;
  field_path: string;
  kind: RuleKind;
};
export type Collection = {
  id: string;
  slug: string;
  label: string;
  rules: CollectionRule[];
  created_at: string;
};
export type NewCollection = Pick<Collection, "slug" | "label"> & {
  rules: Pick<CollectionRule, "field_path" | "kind">[];
};
export type CollectionRecord = {
  id: string;
  collection_id: string;
  version: number;
  data: JsonObject;
  created_at: string;
  updated_by: string;
  updated_at: string;
};
export type RuleViolation = {
  rule_id: string;
  field_path: string;
  message: string;
};
export type NewRecord = { data: JsonObject; idempotency_key: string };
export type RecordPatch = {
  /** RFC 7396 merge patch: `null` removes a field. */
  patch: JsonObject;
  expected_version: number;
  idempotency_key: string;
};
export type ScriptLanguage = "python" | "typescript" | "shell";
/** What may happen to a call whose answer was lost. */
export type ScriptReplay =
  /** It changes nothing, so it runs again. */
  | "read_only"
  /** It runs again under the same key, which has its effect once. */
  | "idempotent"
  /** Only a person can decide to run it again. */
  | "unsafe";
/** A run that has to end as written before a version is stored. */
export type ScriptExample = { name: string; input: Json } & (
  | { expected_output: Json }
  | { expected_error: string }
);
export type Script = {
  /** Names this one version, which is what a Duty runs. */
  id: string;
  version: string;
  name: string;
  description: string;
  language: ScriptLanguage;
  source: string;
  /** Pinned packages that it brings along. */
  dependencies?: { ecosystem: string; name: string; version: string }[];
  /** What it may do in the Workspace, left out for nothing. */
  declared_effects?: string[];
  replay: ScriptReplay;
  input_schema: JsonObject;
  output_schema: JsonObject;
  examples: ScriptExample[];
  created_at: string;
};
export type NewScript = Omit<Script, "id" | "version" | "created_at">;
export type ScriptInvocation = {
  version: string;
  input: Json;
  idempotency_key: string;
};

// Duties -------------------------------------------------------------------

type ClockTimes = { expression: string; time_zone: string };
export type DutyTrigger =
  | {
      trigger_kind: "schedule";
      trigger_config:
        | ({ kind: "cron" } & ClockTimes)
        | { kind: "interval"; every_seconds: number };
    }
  | { trigger_kind: "webhook"; trigger_config: Record<string, never> }
  | { trigger_kind: "workspace_event"; trigger_config: { topic: string } }
  | {
      trigger_kind: "poll";
      /** With `cron`, `every_seconds` is the shortest gap between two polls. */
      trigger_config: { every_seconds: number; cron?: ClockTimes };
    };
/** All that a Duty does. Its Requester enables exactly what they read here. */
export type DutyDefinition = {
  title: string;
  goal: string;
  /** What every Task it starts is given besides the event. */
  input: JsonObject;
  trigger: DutyTrigger;
  /** What a poll reads. */
  connection_id: string | null;
  /** Looks for events. A poll needs one, and nothing else runs it. */
  poll_script_tool_id: string | null;
  /** Decides without a model which events start a Task; `null` lets all do. */
  filter_script_tool_id: string | null;
  /** Keeps only the newest pending value per key; the history stays whole. */
  coalesce_by_key: boolean;
  initial_participants: number;
  /** For each Task it starts. */
  budget_limit_nanocredits: number | null;
};
export type NewAdvanceConsent = {
  connection_id: string;
  destination: string;
  operation: string;
  target: string;
  expires_at: string;
};
export type AdvanceConsent = NewAdvanceConsent & {
  id: string;
  /** Set when the Owner took it back before its end. */
  revoked_at: string | null;
};
export type DutyEvent = {
  id: string;
  external_event_key: string;
  outcome:
    | "pending"
    /** It started a Task. */
    | "started"
    /** It went to a Task that waited for it. */
    | "delivered"
    | "filtered"
    /** A newer event of its key took its place. */
    | "superseded"
    | "skipped"
    | "failed";
  /** Why it was skipped or failed. */
  reason: string | null;
  task_id: string | null;
  received_at: string;
};
export type Duty = {
  id: string;
  workspace_id: string;
  /** `null` once that person left, until someone takes the Duty over. */
  requester_identity_id: string | null;
  definition: DutyDefinition;
  status: "draft" | "enabled" | "stopped";
  /** Set while it is stopped: a word of `StopReason`, or another text. */
  stop_reason: string | null;
  drafted_by_run_id: string | null;
  next_due_at: string | null;
  enabled_at: string | null;
  stopped_at: string | null;
  /** Where a webhook trigger receives its events. */
  webhook_url: string | null;
  advance_consents: AdvanceConsent[];
  recent_events: DutyEvent[];
  created_at: string;
  updated_at: string;
};
export type StopReason = "stopped" | "requester_left" | "awaiting_review";
export type EnabledDuty = Duty & {
  /** Signs the webhook's requests. No other response returns it. */
  webhook_secret?: string | null;
};

// Usage --------------------------------------------------------------------

/** The money of one model call, from before it leaves to its receipt. */
export type UsageAttempt = {
  attempt_id: string;
  task_id: string;
  run_id: string;
  purpose: "work" | "judgment" | "dreaming";
  /** The most the call can cost. */
  reserved_nanocredits: number;
  state: /** The call may have left, so its reservation stays taken. */
  | "dispatched"
    /** Its answer was lost. The reservation stays until evidence settles it. */
    | "unknown"
    | "completed"
    /** The call is known not to have left. */
    | "rejected";
  actual_nanocredits: number | null;
  created_at: string;
  settled_at: string | null;
};
/** One limit and what counts against it. */
export type Allowance = {
  /** `null` sets no limit. */
  limit_nanocredits: number | null;
  spent_nanocredits: number;
  reserved_nanocredits: number;
  /** What is kept back so that Goals can still be judged. */
  judge_headroom_nanocredits: number;
};
export type TaskUsage = Allowance & { task_id: string; title: string };
export type Usage = {
  /** `YYYY-MM`; the Workspace's Budget starts over each month. */
  month: string;
  workspace: Allowance;
  tasks: TaskUsage[];
  attempts: UsageAttempt[];
};

// Live preview --------------------------------------------------------------

export type LivePreview = {
  id: string;
  state: string;
  started_at: string;
  expires_at: string;
  stop_reason: string | null;
  idle_seconds: number;
  absolute_seconds: number;
};
export type LivePreviewStatus = {
  live_preview: LivePreview | null;
  may_stop: boolean;
};
export type PreviewAvailability = {
  available: boolean;
  preview_domain: string | null;
};
