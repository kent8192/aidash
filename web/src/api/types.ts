/**
 * The JSON of the Tenant and Workspace APIs. Fields and enum values are
 * snake_case, times are RFC 3339 strings, and money is in nanocredits (10^9
 * per credit).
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
  /** The Personal Tenant that Aidash made at the first sign-in. */
  default_tenant_id: string;
  default_workspace_id: string;
  /** The External Agents that this deployment can run. Others are not offered. */
  harnesses: AgentHarness[];
  /** External Agents whose personal subscription can run isolated on this deployment. */
  subscription_harnesses: AgentHarness[];
};

export type McpAnswerSource = "human_dialog" | "model_tool";
export type McpClientProvenance = {
  client_id: string;
  client_name: string;
  answer_source?: McpAnswerSource | null;
};
export type AuthorizedMcpClient = {
  id: string;
  client_id: string;
  client_name: string;
  selected_tenant_ids: string[];
  created_at: string;
  last_used_at: string | null;
};
export type McpClientPatch = { selected_tenant_ids: string[] };

// Tenants ------------------------------------------------------------------

export type TenantKind = "personal" | "shared";
export type TenantRole = "owner" | "admin" | "member";
export type TenantSummary = {
  id: string;
  slug: string;
  label: string;
  kind: TenantKind;
  /** What the signed-in person is in it. */
  role: TenantRole;
  owner_identity_id: string;
  mcp_clients_enabled?: boolean;
  separate_image_approver?: boolean;
  created_at: string;
  updated_at: string;
  /** External Agents enabled for this Tenant (or any of its Workspaces). */
  harnesses?: AgentHarness[];
  /** External Agents whose personal subscription can run isolated in this Tenant. */
  subscription_harnesses?: AgentHarness[];
};
/** What calls cost together. Only calls that are paid for by use cost credits. */
export type Spending = {
  /** The sum of the costs that are known. */
  spent_nanocredits: number;
  /** Calls that are over without anybody knowing what they cost. */
  unknown_cost_calls: number;
  /** Calls that a subscription covers, or whose endpoint asks for no key. */
  included_calls: number;
  input_tokens: number;
  output_tokens: number;
};
export type TenantUsage = Spending & {
  /** `YYYY-MM` */
  month: string;
  stored_bytes?: number;
};
export type TenantDetail = TenantSummary & { usage_summary: TenantUsage };
export type NewTenant = {
  label: string;
  slug?: string;
};
export type CreatedTenant = {
  tenant: TenantSummary;
  default_workspace: Workspace;
};
export type TenantPatch = {
  label?: string;
  mcp_clients_enabled?: boolean;
  separate_image_approver?: boolean;
};
export type TenantMember = {
  identity_id: string;
  role: TenantRole;
  display_name: string | null;
  email: string | null;
  joined_at: string;
};
/** Access opens every earlier Task and Artifact, so both people confirm it. */
export type HistoryDisclosure = { history_disclosure_accepted: true };
export type NewInvitation = HistoryDisclosure & {
  role: Exclude<TenantRole, "owner">;
  /** Restricted Workspaces the person is added to when they accept. */
  workspace_ids?: string[];
};
export type Invitation = { token: string; expires_at: string };
/** What an invitation is about, for the person who decides whether to join. */
export type InvitationPreview = {
  tenant_id: string;
  tenant_label: string;
  inviter_name: string | null;
  role: Exclude<TenantRole, "owner">;
  /** The Restricted Workspaces that accepting opens as well. */
  workspace_labels: string[];
  expires_at: string;
};
export type AcceptedInvitation = { tenant_id: string; workspace_id: string };

// Workspaces ---------------------------------------------------------------

/** `restricted` opens a Workspace only to the people added to it. */
export type WorkspaceAccess = "open" | "restricted";
/**
 * The public hosts that sandboxed tools and agents reach. Without `allow_all`,
 * only `hosts`: names, or `*.example.com` for everything below one.
 */
export type AllowedHosts = { hosts: string[]; allow_all: boolean };
export type Workspace = {
  id: string;
  tenant_id: string;
  tenant_kind: TenantKind;
  slug: string;
  label: string;
  access_mode: WorkspaceAccess;
  /**
   * Whether this person may read its contents. An administrator also sees the
   * Restricted Workspaces that they have not joined.
   */
  is_member: boolean;
  my_tenant_role: TenantRole;
  dreaming_enabled: boolean;
  network: AllowedHosts;
  created_at: string;
  updated_at: string;
  /** External Agents enabled for this Workspace. */
  harnesses?: AgentHarness[];
  /** External Agents whose personal subscription can run isolated in this Workspace. */
  subscription_harnesses?: AgentHarness[];
};
export type NewWorkspace = {
  label: string;
  slug?: string;
  access_mode?: WorkspaceAccess;
  dreaming_enabled?: boolean;
  network?: AllowedHosts;
};
export type WorkspacePatch = Partial<
  Pick<Workspace, "label" | "access_mode" | "dreaming_enabled" | "network">
> &
  /** Opening a Restricted Workspace shows its past to everyone in the Tenant. */
  Partial<HistoryDisclosure>;
/** A person who can open one Workspace, with their role in its Tenant. */
export type Member = TenantMember;
export type NewMember = HistoryDisclosure & { identity_id: string };

// Inbox --------------------------------------------------------------------

/** What waits for this person, in any Workspace that is open to them. */
export type InboxItemKind =
  | "consent"
  | "judge_question"
  | "limit_reached"
  | "registry_proposal"
  | "improvement"
  | "task_proposal"
  | "duty_attention"
  | "connection_reconnect"
  | "run_alert"
  | "image_approval"
  | "image_attention";
export type InboxItem = {
  /** The thing that waits, such as the approval, the Duty or the Connection. */
  id: string;
  kind: InboxItemKind;
  tenant_id: string;
  /** `null` for what belongs to the Tenant, such as a Connection. */
  workspace_id: string | null;
  workspace_label: string | null;
  task_id: string | null;
  task_title: string | null;
  /** The Run that a Run Alert is about; `null` for every other kind. */
  run_id: string | null;
  alert_kind: RunAlertKind | null;
  summary: string;
  created_at: string;
};
export type Revision = {
  change: {
    kind: "skill" | "agent" | "new_agent" | "duty";
    target: string;
    replacement: string;
    rationale: string;
    benefit: string;
  };
  before: string;
  version: string;
  created_at: string;
};
export type InboxResponse = { items: InboxItem[]; total: number };

// Connections and models ---------------------------------------------------

/** The Workspaces whose Runs may use a Connection. */
export type ConnectionScope =
  | { kind: "all" }
  | { kind: "selected"; workspace_ids: string[] };
export type Connection = {
  id: string;
  /** Scripts call it by this name, which no other live Connection has. */
  name: string;
  provider: string;
  /** The account the credential belongs to, when the provider names one. */
  account: string | null;
  destinations: string[];
  operations: string[];
  workspace_scope: ConnectionScope;
  /** Usable only while active: before that somebody has to give the secret. */
  state: "pending" | "active" | "needs_reconnection" | "revoked";
  created_at: string;
};
export type NewConnection = {
  name: string;
  provider: string;
  destinations: string[];
  operations: string[];
  workspace_scope: ConnectionScope;
  /** Write-only: no response returns it. */
  credential?: string;
};
export type CreatedConnection = Connection & {
  /** Where an administrator signs in when the provider uses OAuth. */
  authorization_url?: string | null;
};
export type ConnectionPatch = Partial<
  Pick<Connection, "name" | "destinations" | "operations" | "workspace_scope">
>;
/** Only a person sends it. No response and no Agent ever sees the value. */
export type ConnectionSecret = {
  credential: string;
  /** The hosts the credential may go to, when the person changes them. */
  destinations?: string[];
};
export type Model = {
  id: string;
  version: string;
  /** The provider's own name for the model. */
  slug: string;
  label: string;
  provider: string;
  /** `null` for a model whose endpoint asks for no key. */
  source: ModelSource | null;
};
/** The Connection that pays, or the ChatGPT Plan of a Personal Tenant. */
export type ModelSource =
  | { kind: "connection"; connection_id: string }
  | { kind: "chatgpt_plan" };
export type NewModel = Pick<Model, "slug" | "label"> & { source: ModelSource };

// Agents, Skills and Plugins -----------------------------------------------

/** The harness that an External Agent runs in, over ACP. */
export type AgentHarness = "claude_code" | "codex" | "antigravity";
/** What does the work of an Agent. Nothing else about the two kinds differs. */
export type AgentEngine =
  | { kind: "internal_model"; model_id: string }
  | {
      kind: "external_acp";
      harness: AgentHarness;
      /** The harness's own name for a model; `null` lets it choose. */
      model: string | null;
      /**
       * The Connection that pays. `null` is the person's own sign-in, which
       * only a Personal Tenant can use.
       */
      connection_id: string | null;
    };
/** The engine of a Run, as every view of a Task names it. */
export type EngineKind =
  | "internal_model"
  | "claude_code"
  | "codex"
  | "antigravity";
/** A person's own sign-in to one harness. Only a Personal Tenant has any. */
export type ExternalAgentProfile = {
  harness: AgentHarness;
  state: "pending" | "active" | "needs_reconnection" | "revoked";
  /** The account it belongs to, once the vendor named one. */
  account_label: string | null;
  /** Raised by each sign-in. */
  credential_generation: number;
  updated_at: string;
};
export type ExternalAgentSignIn = {
  /** The vendor's page, where the person agrees. */
  authorization_url: string;
  expires_at: string;
};
/** The page the browser ended on. Its one-time code belongs to one attempt. */
export type ExternalAgentCallback = { callback_url: string };

export type OfficialBaseImage = "base" | "office" | "browser" | "data-science";
export type BaseImage = string;
export type Agent = {
  base_image?: BaseImage | null;
  id: string;
  version: string;
  name: string;
  description: string;
  instructions: string;
  engine: AgentEngine;
  /** Repeats the Model of an internal engine, and is `null` for the others. */
  model_id: string | null;
  skill_ids: string[];
  plugin_ids: string[];
  removed_default_tools: string[];
  created_at: string;
};
export type NewAgent = Omit<
  Agent,
  "id" | "version" | "model_id" | "created_at"
>;
/** A change makes a new version. Runs that started keep the one they have. */
export type AgentPatch = Partial<NewAgent>;
export type Skill = {
  id: string;
  version: string;
  name: string;
  description: string;
  instructions: string;
  created_at: string;
};
export type NewSkill = {
  name: string;
  description: string;
  instructions: string;
};
export type SkillPatch = Partial<NewSkill>;

/** Where an administrator can add a package from. */
export type NewPluginSource =
  | { kind: "marketplace"; plugin_id: string; version: string }
  /** The URL names a commit, so the package cannot change underneath. */
  | { kind: "github"; url: string }
  | { kind: "artifact"; artifact_id: string; version: number };
export type PluginSource =
  | NewPluginSource
  /** Written with the Configurator. The Registry has the only copy. */
  | { kind: "authored"; digest: string };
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
  tenant_id: string;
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
export type NewPlugin = {
  source: NewPluginSource;
  /** Where an `artifact` source was published. Its bytes are copied over. */
  workspace_id?: string;
};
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
  max_judgment_attempts: number;
  started_judgment_attempts: number;
  max_all_retired_review_rounds: number;
  all_retired_review_rounds: number;
  deliverable_candidate_id: string | null;
  duty_event_id: string | null;
  mcp_client?: McpClientProvenance | null;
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
/** Why a Run waits. Without it every wait would look like a slow service. */
export type RunWaitReason =
  | "human_question"
  | "external_operation"
  | "consent"
  | "peer";
/** What a Run waits for right now, more exactly than its phase says. */
export type RunWaitDetail =
  | "model_reply"
  | "retry_backoff"
  | "model_unbound"
  | "account_sign_in"
  | "worker_slot"
  | "peer_wait"
  | "image_revoked"
  | "image_malware"
  | "image_check";

export type PeerWaitCondition =
  | { kind: "reply"; message_id: string }
  | { kind: "artifact"; artifact_id: string; minimum_version: number }
  | { kind: "message_from"; run_id: string }
  | { kind: "mention" }
  | {
      kind: "claim_released";
      claim_id: string;
      claim_generation?: number | null;
    }
  | { kind: "elapsed"; seconds: number };
export type PeerWaitRegistration = {
  any_of: PeerWaitCondition[];
  registered_at: string;
  registered_at_task_seq: number;
  deadline_at: string;
  impossible: {
    condition: PeerWaitCondition;
    reason:
      | "missing_message"
      | "run_unavailable"
      | "artifact_withdrawn"
      | "claim_unavailable"
      | "no_other_participant";
  }[];
};
export type TaskRun = {
  id: string;
  workspace_id: string;
  task_id: string;
  role_kind: "participant" | "goal_judge" | "dreaming";
  agent_id: string;
  agent_version: string;
  is_task_local_specialist: boolean;
  /** Which engine does its work. */
  engine_kind: EngineKind;
  phase: RunPhase;
  /** Set exactly while the Run waits. */
  wait_reason: RunWaitReason | null;
  /** Refines why a `ready`, `running` or `waiting_for_operation` Run is waiting right now. */
  wait_detail: RunWaitDetail | null;
  peer_wait?: PeerWaitRegistration | null;
  execution_generation: number;
  lease_holder_worker_id: string | null;
  lease_expires_at: string | null;
  last_progress_at: string;
  stall_warned_at: string | null;
  paused_at: string | null;
  scratch_checkpoint_id: string | null;
  scratch_gap_detected: boolean;
};
export type TaskDetail = Task & {
  goals: GoalRevision[];
  runs: TaskRun[];
  notices?: TaskNoticeItem[];
};
/** One saved version of an Agent. */
export type AgentRef = { agent_id: string; agent_version: string };
export type NewTask = {
  base_image?: BaseImage;
  /** Becomes Goal revision 1; work starts at once. */
  request: string;
  title?: string;
  /**
   * Who may take part. Left out, it is the Agents of the Workspace's newest
   * Task, or any Agent of the Registry before there is a first Task.
   */
  agents?: AgentRef[];
  /** How many Agents start; more join when the work asks for it. */
  initial_participants: number;
  /** How many Runs may work at the same time, counting the first ones. */
  max_concurrency: number;
  max_judgment_attempts?: number;
  input_file_ids?: string[];
  case_keys?: string[];
  max_all_retired_review_rounds?: number;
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
export type NoticePriority = "normal" | "high" | "urgent";
export type NoticeDeliveryState = "pending" | "presented" | "downgraded";
export type TaskNoticeItem = {
  id: string;
  run_id: string;
  message_id: string | null;
  kind: string;
  priority: NoticePriority;
  reason?: string | null;
  delivery_state: NoticeDeliveryState;
  created_at: string;
  presented_at: string | null;
  interrupted_at?: string | null;
};
export type Message = Author & {
  recipient_run_ids?: string[];
  priority?: NoticePriority;
  reason?: string | null;
  task_seq?: number;
  goal_revision?: number | null;
  id: string;
  workspace_id: string;
  task_id: string;
  reply_to_id: string | null;
  board_kind: BoardEntryKind | null;
  body: string;
  artifact_refs: ArtifactRef[];
  claim_id: string | null;
  mcp_client?: McpClientProvenance | null;
  created_at: string;
};
/**
 * What a Message settles while its Task waits for a person. The Requester and
 * the Tenant's administrators can settle something; from anyone else it is
 * refused.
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
  recipient_run_ids?: string[];
  priority?: NoticePriority;
  reason?: string;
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

// Run Activity -------------------------------------------------------------

export type RunActivityKind =
  | "dispatch_started"
  | "dispatch_finished"
  | "acp_turn_started"
  | "acp_turn_finished"
  | "tool_call"
  | "tool_update"
  | "plan_update"
  | "coordination_call"
  | "notice_delivered"
  | "source_read"
  | "execution_pod"
  | "environment";
/** One thing a Run did. Secrets and sign-in profiles are never in it. */
export type RunActivityItem = {
  id: string;
  run_id: string;
  /** Counts up inside one Run. */
  sequence: number;
  harness_kind: EngineKind;
  activity_kind: RunActivityKind;
  label: string;
  status: string | null;
  started_at: string;
  /** `null` while it is still going on. */
  finished_at: string | null;
  input_tokens: number | null;
  output_tokens: number | null;
  cost_nanocredits: number | null;
  /** Bytes of files and Artifacts that reached the model. */
  source_bytes_read: number;
  payload: JsonObject;
};
export type RunActivityContentState =
  | "available"
  | "empty"
  | "expired"
  | "withdrawn";
/** What went into one step and came out of it, with secrets taken out. */
export type RunActivityDetail = {
  activity_id: string;
  run_id: string;
  state: RunActivityContentState;
  /** The command or the arguments; at most 64 KiB, the head and the tail. */
  input_text: string | null;
  /** A unified diff or a patch; at most 64 KiB, the head and the tail. */
  diff_text: string | null;
  /** What the tool answered; at most 64 KiB, the head and the tail. */
  output_text: string | null;
  input_truncated: boolean;
  diff_truncated: boolean;
  output_truncated: boolean;
};
/** Everything that happened in one Task, for a view of it over time. */
export type TaskTimeline = {
  notices?: TaskNoticeItem[];
  task: TaskDetail;
  messages: Message[];
  claims: WorkClaim[];
  artifacts: Artifact[];
  candidates: CompletionCandidate[];
  judgments: Judgment[];
  activities: RunActivityItem[];
};
/** What `event: state` of the Task's stream carries. */
export type TaskStreamState = {
  status: TaskStatus;
  current_goal_revision: number;
  runs_updated_at: string;
};

// Monitoring ---------------------------------------------------------------

export type RunAlertKind =
  | "notice_delivery_blocked"
  | "model_reply_overdue"
  | "waiting_overdue"
  | "run_stalled"
  | "repeated_call"
  | "consecutive_tool_failures"
  | "scratch_unsaved"
  | "image_revoked";
/** A Run that looks stuck, worked out from what it did. */
export type RunAlert = {
  /** Always the same for one Run and one kind, in the Inbox and here. */
  id: string;
  kind: RunAlertKind;
  task_id: string;
  task_title: string;
  run_id: string;
  role_kind: "participant" | "goal_judge" | "dreaming";
  agent_id: string;
  agent_version: string;
  engine_kind: EngineKind;
  /** When the wait, the silence or the streak began. */
  started_at: string;
  /** When it crossed the threshold. */
  detected_at: string;
  /** The tool or the wait it is about, such as `shell` or `worker_slot`. */
  subject: string | null;
  /** How many calls in a row, once there are three. */
  streak_count: number | null;
  summary: string;
  acknowledged: boolean;
  /** Whether this person may stop, redo and acknowledge in this Task. */
  may_act: boolean;
};
export type AcknowledgeRunAlert = { kind: RunAlertKind };
export type RunAlertAck = {
  run_id: string;
  kind: RunAlertKind;
  acknowledged_at: string;
};
/** The same Agent started over in a new Run. */
export type RunRedoResult = {
  task: TaskDetail;
  stopped_run_id: string;
  new_run_id: string;
};
/** The Run that a mark of a chart opens. */
export type MonitoringRunLink = {
  task_id: string;
  task_title: string;
  run_id: string;
  agent_id: string;
};
export type MonitoringStateBucket = {
  bucket_start: string;
  bucket_end: string;
  ready: number;
  running: number;
  waiting: number;
  stalled: number;
  focus_run: MonitoringRunLink | null;
};
export type MonitoringLatencyBucket = {
  bucket_start: string;
  bucket_end: string;
  sample_count: number;
  p50_ms: number | null;
  p95_ms: number | null;
  slowest_run: MonitoringRunLink | null;
};
export type MonitoringToolFailure = {
  tool_name: string;
  total_calls: number;
  failed_calls: number;
  /** From 0 to 1. */
  failure_rate: number;
  latest_failed_run: MonitoringRunLink | null;
};
export type MonitoringUsageBucket = {
  bucket_start: string;
  bucket_end: string;
  input_tokens: number;
  output_tokens: number;
  spent_nanocredits: number;
  unknown_cost_calls: number;
  included_calls: number;
  /** The Run that used the most tokens. */
  top_run: MonitoringRunLink | null;
};
export type OsPackageChangeKind = "installed" | "upgraded" | "removed";
export type OsPackageManager = "dpkg" | "apk" | "rpm";
export type OsPackageChange = {
  change: OsPackageChangeKind;
  manager: OsPackageManager;
  name: string;
  previous?: string | null;
  version?: string | null;
  source?: string | null;
  at: string;
};
export type EnvironmentPodState =
  | "none"
  | "starting"
  | "running"
  | "idle"
  | "releasing"
  | "gone";
export type CheckpointPurpose = "step" | "periodic" | "release";
export type SaveState = "saved" | "failed" | "unsaved";
export type RecoveryStatus = "none" | "latest" | "previous" | "lost";
export type RunEnvironmentStatus = {
  run: MonitoringRunLink;
  base_image?: {
    name: string;
    digest?: string | null;
    standing?: string | null;
    grace_until?: string | null;
    replaced_reason?: string | null;
  } | null;
  image_replaced_at?: string | null;
  pod: {
    state: EnvironmentPodState;
    pod_generation?: number | null;
    node?: string | null;
    since?: string | null;
    idle_until?: string | null;
    replacements: number;
    reason?: string | null;
  };
  os_packages: {
    installed: number;
    upgraded: number;
    removed: number;
    last_changed_at?: string | null;
    recent: OsPackageChange[];
  };
  temporary_disk?: {
    used_bytes: number;
    root_bytes: number;
    limit_bytes: number;
    measured_at: string;
  } | null;
  storage: {
    used_bytes: number;
    quota_bytes: number;
  };
  checkpoint?: {
    saved_at: string;
    bytes: number;
    archive_bytes: number;
    purpose: CheckpointPurpose;
  } | null;
  save: {
    state: SaveState;
    since?: string | null;
    reason?: string | null;
    unsaved_since?: string | null;
  };
  recovery: {
    status: RecoveryStatus;
    at?: string | null;
    gap: boolean;
    rebuild_needed: boolean;
  };
};
export type WorkspaceMonitoring = {
  environments?: RunEnvironmentStatus[];
  notice_delivery?: {
    p50_ms: number | null;
    p95_ms: number | null;
    interruptions: number;
    downgraded: number;
    deferred: number;
    peer_waiting_runs: number;
  };
  generated_at: string;
  window_minutes: number;
  bucket_minutes: number;
  /** When the changes of state began to be recorded; `null` before the first. */
  transitions_recorded_from: string | null;
  alerts: RunAlert[];
  state_series: MonitoringStateBucket[];
  reply_latency_series: MonitoringLatencyBucket[];
  tool_failures: MonitoringToolFailure[];
  usage_series: MonitoringUsageBucket[];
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
  decided_by?: string | null;
  decided_at?: string | null;
  mcp_client?: McpClientProvenance | null;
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
export type ScriptPatch = Partial<NewScript>;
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
  roster: { agent: AgentRef; count: number; auto_update: boolean }[];
  initial_participants: number;
  /** How many Runs of one Task may work at the same time. */
  max_concurrency: number;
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
  /** Set when an administrator took it back before its end. */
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

/**
 * How a call is paid for: by use, by a subscription, or, for a turn of an
 * External Agent, by requests that each have an attempt of their own.
 */
export type UsagePayment = "metered" | "included" | "per_request";
/** One model call, from before it leaves to its receipt. */
export type UsageAttempt = {
  attempt_id: string;
  task_id: string;
  run_id: string;
  purpose: "work" | "judgment" | "dreaming";
  payment: UsagePayment;
  state: /** The call may have left. */
  | "dispatched"
    /** Its answer was lost. A late receipt can still settle it. */
    | "unknown"
    | "completed"
    /** The call is known not to have left. */
    | "rejected";
  /** `null` in a completed call says that nobody told a price. */
  actual_nanocredits: number | null;
  created_at: string;
  settled_at: string | null;
  model: string | null;
  input_tokens: number | null;
  output_tokens: number | null;
  cache_read_tokens: number | null;
};
export type TaskUsage = Spending & { task_id: string; title: string };
export type Usage = {
  /** `YYYY-MM` */
  month: string;
  workspace: Spending;
  tasks: TaskUsage[];
  attempts: UsageAttempt[];
};

// Tenant Configurator -------------------------------------------------------

/** Who pays for an answer, in the order in which Aidash asks them. */
export type ConfiguratorPayer =
  | "deployment"
  | "tenant"
  | "chatgpt_plan"
  | "anthropic"
  | "google"
  | "openai"
  | "openrouter";
/** The model that answers, and who pays for it. Aidash chooses it. */
export type ConfiguratorEngine = {
  /** What people call the model. */
  label: string;
  payer: ConfiguratorPayer;
};
/** Why whoever paid until now does not any more. */
export type ConfiguratorPayerLoss =
  | "usage_limit"
  | "disconnected"
  | "refused"
  | "unavailable";
export type ConfiguratorStatus = {
  ready: boolean;
  tenant_kind: TenantKind;
  /** What answers the next prompt. */
  engine: ConfiguratorEngine | null;
  /** The model that the operator of the deployment lends to this Tenant. */
  deployment_model: string | null;
  /** The Model that an administrator set for the Configurator. */
  tenant_model_id: string | null;
};
/** `null` leaves the choice to the accounts that are connected. */
export type ConfiguratorModelChoice = { model_id: string | null };
export type ConfiguratorSession = {
  id: string;
  tenant_id: string;
  title: string;
  created_by: string;
  /** Who may pay here when whoever comes before them cannot. */
  approved_payers: ConfiguratorPayer[];
  created_at: string;
  updated_at: string;
};
/** One tool that the Configurator ran under the administrator's authority. */
export type ConfiguratorToolCall = {
  id: string;
  name: string;
  arguments: JsonObject;
  status: "succeeded" | "failed";
  /** What the tool answered, or why it refused. */
  result: Json;
  started_at: string;
  finished_at: string;
};
export type ConfiguratorDiffField = {
  /** The field's path inside the item, such as `engine.model`. */
  field: string;
  /** `null` for a field that is new, or that went away. */
  before: string | null;
  after: string | null;
};
/** What one tool call changed about one item. */
export type ConfiguratorDiff = {
  tool_call_id: string | null;
  change: "created" | "updated" | "removed";
  target_kind:
    | "model"
    | "skill"
    | "agent"
    | "plugin"
    | "script"
    | "connection"
    | "workspace"
    | "invitation"
    | "image"
    | "dependency_policy"
    | "dependency_exception";
  target_id: string | null;
  label: string;
  fields: ConfiguratorDiffField[];
};
/** What only a person can do. The Configurator can ask for it, no more. */
export type ConfiguratorActionCard =
  | {
      kind: "secret_input";
      connection_id: string;
      name: string;
      provider: string;
      suggested_hosts: string[];
    }
  | { kind: "issue_webhook_secret"; workspace_id: string; duty_id: string }
  | {
      kind: "confirm_purge";
      target_kind: "tenant" | "workspace";
      target_id: string;
      label: string;
    }
  /** Agree that `to` pays in this session when `from` cannot. */
  | {
      kind: "approve_payer";
      from: ConfiguratorPayer;
      to: ConfiguratorEngine;
      reason: ConfiguratorPayerLoss;
    }
  | { kind: "bootstrap_connection" };
export type ConfiguratorMessage = {
  id: string;
  session_id: string;
  sequence: number;
  author_kind: "person" | "configurator" | "system";
  author_id: string | null;
  /** What answered last in it. */
  engine: ConfiguratorEngine | null;
  body: string;
  tool_calls: ConfiguratorToolCall[];
  diffs: ConfiguratorDiff[];
  action_cards: ConfiguratorActionCard[];
  created_at: string;
};
export type ConfiguratorSessionDetail = {
  session: ConfiguratorSession;
  messages: ConfiguratorMessage[];
};
export type NewConfiguratorSession = { title?: string };
/** A prompt, or the answer to an `approve_payer` card. */
export type NewConfiguratorMessage =
  | { prompt: string }
  | { approve: ConfiguratorPayer };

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

// Dependency Policy, Audit Log, and Custom Images --------------------------

export type DependencySubject =
  | "official_image"
  | "custom_image"
  | "agent_plugin"
  | "runtime_package"
  | "marketplace";

export type DependencySeverity =
  | "negligible"
  | "low"
  | "medium"
  | "high"
  | "critical"
  | "unknown";

export type DependencyDecision =
  | "allow"
  | "approval_required"
  | "block"
  | "reject_malware";

export type DependencyOrigin = "deployment" | "tenant" | "builtin";

export type PackageBan = {
  ecosystem: string;
  name: string;
  version?: string | null;
  semver?: string | null;
};

export type DependencyPolicy = {
  inspect_before_install: boolean;
  require_known_licenses: boolean;
  allowed_sources?: string[] | null;
  banned_licenses: string[];
  banned_packages: PackageBan[];
  blocked_advisories: string[];
};

export type PolicyRule =
  | { kind: "inspect_before_install" }
  | { kind: "require_known_licenses" }
  | { kind: "sources" }
  | { kind: "license"; id: string }
  | {
      kind: "package";
      ecosystem: string;
      name: string;
      version?: string | null;
      semver?: string | null;
    }
  | { kind: "advisory"; id: string }
  | { kind: "severity"; severity: DependencySeverity };

export type DeploymentDependencyPolicy = DependencyPolicy & {
  mandatory: PolicyRule[];
  custom_images: boolean;
};

export type ExceptionApprover =
  | { kind: "person"; identity_id: string }
  | { kind: "deployment"; name: string };

export type ExceptionTarget =
  | { kind: "digest"; sha256: string }
  | {
      kind: "package";
      ecosystem: string;
      name: string;
      version?: string | null;
    }
  | { kind: "source"; url: string };

export type ExceptionScope = {
  workspaces?: string[] | null;
  subject: DependencySubject;
  target: ExceptionTarget;
};

export type NewPolicyException = {
  rule: PolicyRule;
  scope: ExceptionScope;
  reason: string;
  expires_at: string;
};

export type PolicyException = {
  id: string;
  rule: PolicyRule;
  scope: ExceptionScope;
  reason: string;
  approved_by: ExceptionApprover;
  approved_at: string;
  expires_at: string;
  revoked_at?: string | null;
  revoked_by?: ExceptionApprover | null;
};

export type DependencyPolicyView = {
  revision: number;
  deployment: DeploymentDependencyPolicy;
  tenant: DependencyPolicy;
  effective: DependencyPolicy;
  mandatory: string[];
  exceptions: PolicyException[];
};

export type UpdateDependencyPolicy = {
  expected_revision: number;
  policy: DependencyPolicy;
};

export type DependencyPolicyToml = {
  toml: string;
  revision: number;
};

export type ImportDependencyPolicyToml = {
  expected_revision: number;
  toml: string;
};

export type DependencyFindingReason =
  | { kind: "malware"; signatures: string[] }
  | { kind: "recalled"; reason: string }
  | { kind: "incomplete_evidence"; detail: string }
  | { kind: "evidence_stale" }
  | { kind: "incomplete_inventory"; detail: string }
  | { kind: "unknown_license" }
  | { kind: "source_not_allowed"; source: string }
  | { kind: "prohibited_license"; license: string }
  | {
      kind: "prohibited_package";
      ecosystem: string;
      name: string;
      version: string;
    }
  | {
      kind: "unparseable_version";
      ecosystem: string;
      name: string;
      version: string;
      semver: string;
    }
  | { kind: "blocked_advisory"; id: string; severity: DependencySeverity }
  | { kind: "advisory_severity"; id: string; severity: DependencySeverity };

export type DependencyFinding = {
  package_index?: number | null;
  component?: string | null;
  version?: string | null;
  id?: string | null;
  severity?: DependencySeverity | null;
  rule?: PolicyRule | null;
  origin: DependencyOrigin;
  decision: DependencyDecision;
  reason: DependencyFindingReason;
  waived_by?: string | null;
};

export type AuditActor =
  | { kind: "person"; identity_id: string; name?: string | null }
  | {
      kind: "configurator";
      identity_id: string;
      session_id: string;
      name?: string | null;
    }
  | { kind: "operator"; name?: string | null }
  | { kind: "system"; name?: string | null };

export type AuditEvent = {
  id: string;
  tenant_id: string;
  about_workspace_id?: string | null;
  actor: AuditActor;
  action: string;
  target: JsonObject;
  details: JsonObject;
  recorded_at: string;
};

export type AuditPage = {
  events: AuditEvent[];
  next: string | null;
};

export type ImageArchitecture = "amd64" | "arm64";

export type ImagePlatform = {
  os: string;
  architecture: ImageArchitecture;
  digest: string;
  layer_digests: string[];
  size_bytes: number;
  has_python: boolean;
};

export type ImageWithdrawal = {
  kind: "retired" | "emergency" | "malware";
  reason: string;
  at: string;
  grace_until?: string | null;
  successor_digest?: string | null;
};

export type ImageApproval = {
  workspace_id: string;
  image_id: string;
  digest: string;
  approved_by: string;
  acknowledged: string[];
  approved_at: string;
};

export type TenantImage = {
  id: string;
  name: string;
  reference: string;
  connection_id: string | null;
  username: string | null;
  digest: string | null;
  stored_reference: string | null;
  platforms: ImagePlatform[];
  size_bytes: number;
  is_public: boolean;
  status: string;
  status_reason: string | null;
  decision: DependencyDecision | null;
  high_ids: string[];
  findings: DependencyFinding[];
  evaluated_at: string | null;
  valid_until: string | null;
  withdrawal: ImageWithdrawal | null;
  approvals: ImageApproval[];
  registered_by: string;
  created_at: string;
  last_used_at: string | null;
  removed_at: string | null;
};

export type OfficialImageSummary = {
  variant: OfficialBaseImage;
  reference: string;
  digest: string;
};

export type InspectionLimits = {
  registrations_per_month: number;
  bytes_per_month: number;
  concurrent: number;
};

export type MonthlyInspectionUsage = {
  registrations: number;
  bytes: number;
  concurrent: number;
};

export type TenantImagesView = {
  enabled: boolean;
  disabled_reason: string | null;
  storage_used_bytes: number;
  storage_quota_bytes: number;
  limits: InspectionLimits;
  monthly_usage: MonthlyInspectionUsage;
  official: OfficialImageSummary[];
  images: TenantImage[];
};

export type NewImage = {
  name: string;
  reference: string;
  connection_id?: string | null;
  username?: string | null;
  approve_for?: string[];
};

export type FeedInfo = {
  version: string;
  built_at: string;
  checked_at: string;
};

export type FileVerdict =
  | { status: "not_scanned" }
  | { status: "clean" }
  | { status: "malware"; signatures: string[] }
  | { status: "incomplete"; reason: string };

export type FileScan = {
  verdict: FileVerdict;
  rules_version?: string | null;
  scanned_at?: string | null;
  files: number;
  bytes: number;
};

export type PlatformInspection = {
  os: string;
  arch: string;
  sbom_sha256: string;
  sbom_bytes: number;
  component_count: number;
  match_count: number;
  scan: FileScan;
};

export type ImageInspection = {
  image_id: string;
  digest: string | null;
  is_public: boolean;
  advisories_version: string | null;
  rules_version: string | null;
  scan_verdict: string | null;
  matched_at: string | null;
  scanned_at: string | null;
  advisories: FeedInfo | null;
  rules: FeedInfo | null;
  platforms: PlatformInspection[];
  decision: DependencyDecision | null;
  findings: DependencyFinding[];
  high_ids: string[];
  evaluated_at: string | null;
  valid_until: string | null;
};

export type SelectableImage = {
  kind: string;
  choice: BaseImage;
  id: string | null;
  name: string;
  digest: string;
  architectures: ImageArchitecture[];
  has_python: boolean;
  finding_count: number;
};

export type SelectableImagesResponse = {
  images: SelectableImage[];
};

export type ApproveImage = {
  digest: string;
  acknowledge?: string[];
};
