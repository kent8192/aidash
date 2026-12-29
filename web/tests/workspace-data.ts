/**
 * Values of the Workspace API for tests. Each builder returns something the
 * server could send, and a test names only what it is about.
 */
import type {
  AdvanceConsent,
  Agent,
  Allowance,
  Artifact,
  BoardEntry,
  BoardEntryKind,
  Collection,
  CollectionRecord,
  CompletionCandidate,
  Connection,
  ConsentApproval,
  Duty,
  DutyDefinition,
  ExactCall,
  GoalRevision,
  Judgment,
  Member,
  MemoryNote,
  Message,
  Model,
  OperationApproval,
  Plugin,
  Script,
  Session,
  Skill,
  Task,
  TaskDetail,
  TaskRun,
  UsageAttempt,
  WorkClaim,
  Workspace,
  WorkspaceFile,
} from "../src/api/types.ts";

/** Stable ids that still look like the server's. */
export const uuid = (number: number) =>
  `00000000-0000-4000-8000-${String(number).padStart(12, "0")}`;

export const NOW = Date.parse("2026-12-30T03:00:00Z");
/** A time this many minutes after `NOW`; negative ones are past. */
export const minutes = (offset: number) =>
  new Date(NOW + offset * 60_000).toISOString();

export const owner = uuid(1);
export const member = uuid(2);
export const personalId = uuid(10);
export const sharedId = uuid(11);
export const taskId = uuid(20);
/** Runs of the Task: two peers, and a third that joined later. */
export const [firstRun, secondRun, thirdRun, judgeRun] = [31, 32, 33, 39].map(
  uuid,
);
export const connectionId = uuid(40);
export const agentId = uuid(50);
export const digest = (letter: string) => letter.repeat(64);

export const session = (given: Partial<Session> = {}): Session => ({
  identity_id: owner,
  display_name: "Aki",
  email: "aki@example.test",
  ...given,
});
export const workspace = (given: Partial<Workspace> = {}): Workspace => ({
  id: sharedId,
  slug: "research",
  label: "Research",
  kind: "shared",
  owner_identity_id: owner,
  dreaming_enabled: false,
  monthly_budget_nanocredits: null,
  created_at: minutes(-9000),
  updated_at: minutes(-9000),
  ...given,
});
export const person = (given: Partial<Member> = {}): Member => ({
  identity_id: owner,
  role: "owner",
  display_name: "Aki",
  email: "aki@example.test",
  joined_at: minutes(-9000),
  ...given,
});
export const connection = (given: Partial<Connection> = {}): Connection => ({
  id: connectionId,
  name: "GitHub",
  provider: "github",
  account: "aki",
  destinations: ["api.github.com"],
  operations: ["issues.create", "issues.comment"],
  state: "active",
  created_at: minutes(-8000),
  ...given,
});
export const model = (given: Partial<Model> = {}): Model => ({
  id: uuid(45),
  version: "1",
  slug: "openai/gpt-6.3",
  label: "GPT-6.3",
  provider: "openrouter",
  source: { kind: "connection", connection_id: connectionId },
  ...given,
});
export const agent = (given: Partial<Agent> = {}): Agent => ({
  id: agentId,
  version: "1",
  name: "Reader",
  description: "Reads sources and writes down what they say.",
  instructions: "Read before you write.",
  model_id: uuid(45),
  skill_ids: [],
  plugin_ids: [],
  removed_default_tools: [],
  created_at: minutes(-7000),
  ...given,
});
export const skill = (given: Partial<Skill> = {}): Skill => ({
  id: uuid(55),
  version: "1",
  name: "cite-sources",
  description: "How to cite a source.",
  created_at: minutes(-7000),
  ...given,
});

export const task = (given: Partial<Task> = {}): Task => ({
  id: taskId,
  workspace_id: sharedId,
  requester_identity_id: owner,
  title: "Compare three papers",
  status: "active",
  current_goal_revision: 1,
  initial_participants: 3,
  max_concurrency: 8,
  budget_limit_nanocredits: null,
  judge_headroom_nanocredits: 500_000_000,
  max_judgment_attempts: 5,
  started_judgment_attempts: 0,
  max_all_retired_review_rounds: 3,
  all_retired_review_rounds: 0,
  deliverable_candidate_id: null,
  duty_event_id: null,
  created_at: minutes(-60),
  updated_at: minutes(-1),
  ...given,
});
export const goal = (given: Partial<GoalRevision> = {}): GoalRevision => ({
  revision: 1,
  text: "Compare the three papers and name the one with the best evidence.",
  agreed_by: owner,
  created_at: minutes(-60),
  ...given,
});
export const run = (given: Partial<TaskRun> = {}): TaskRun => ({
  id: firstRun,
  workspace_id: sharedId,
  task_id: taskId,
  role_kind: "participant",
  agent_id: agentId,
  agent_version: "1",
  is_task_local_specialist: false,
  phase: "running",
  execution_generation: 1,
  lease_holder_worker_id: "worker-1",
  lease_expires_at: minutes(1),
  last_progress_at: minutes(-1),
  stall_warned_at: null,
  scratch_checkpoint_id: null,
  scratch_gap_detected: false,
  ...given,
});
export const detail = (given: Partial<TaskDetail> = {}): TaskDetail => ({
  ...task(),
  goals: [goal()],
  runs: [run(), run({ id: secondRun })],
  ...given,
});
export const message = (
  given: Partial<Omit<Message, "author_kind" | "author_id">> & {
    from?: string;
  } = {},
): Message => {
  const { from = firstRun, ...rest } = given;
  return {
    id: uuid(100),
    workspace_id: sharedId,
    task_id: taskId,
    author_kind: from === owner || from === member ? "person" : "run",
    author_id: from,
    reply_to_id: null,
    board_kind: null,
    body: "I read the first paper.",
    artifact_refs: [],
    claim_id: null,
    created_at: minutes(-30),
    ...rest,
  };
};
export const boardEntry = (
  board_kind: BoardEntryKind,
  given: Parameters<typeof message>[0] = {},
  known: Partial<Omit<BoardEntry, "message">> = {},
): BoardEntry => ({
  message: message({ board_kind, ...given }),
  claim: null,
  artifacts: [],
  replies: 0,
  ...known,
});
export const claim = (given: Partial<WorkClaim> = {}): WorkClaim => ({
  id: uuid(200),
  workspace_id: sharedId,
  task_id: taskId,
  resource_kind: "paper",
  resource_key: "paper-2.pdf",
  input_version: "sha256:1",
  holder_run_id: firstRun,
  claim_generation: 1,
  initial_granted_at: minutes(0),
  expires_at: minutes(5),
  hard_cap_at: minutes(30),
  released_at: null,
  waiting_run_ids: [],
  ...given,
});
export const candidate = (
  given: Partial<CompletionCandidate> = {},
): CompletionCandidate => ({
  id: uuid(300),
  workspace_id: sharedId,
  task_id: taskId,
  goal_revision: 1,
  submitter_run_id: firstRun,
  content_fingerprint: digest("a"),
  answer_text: "The second paper has the best evidence.",
  artifact_versions: [],
  status: "pending_judgment",
  created_at: minutes(-10),
  ...given,
});
export const judgment = (given: Partial<Judgment> = {}): Judgment => ({
  id: uuid(400),
  workspace_id: sharedId,
  task_id: taskId,
  candidate_id: uuid(300),
  goal_revision: 1,
  judge_run_id: judgeRun,
  number: 1,
  state: "adopted",
  dispatches: 3,
  verdict: {
    verdict: "accepted",
    reason: "The answer names one paper and why.",
  },
  started_at: minutes(-9),
  settled_at: minutes(-8),
  ...given,
});
export const artifact = (given: Partial<Artifact> = {}): Artifact => ({
  id: uuid(500),
  workspace_id: sharedId,
  task_id: taskId,
  name: "comparison.md",
  version: 1,
  sha256: digest("b"),
  size_bytes: 1200,
  media_type: "text/markdown",
  author_run_id: firstRun,
  author_generation: 1,
  input_version: null,
  completed_range: null,
  files_manifest: null,
  created_at: minutes(-20),
  ...given,
});
export const file = (given: Partial<WorkspaceFile> = {}): WorkspaceFile => ({
  id: uuid(600),
  version: 1,
  workspace_id: sharedId,
  path: "papers/paper-1.pdf",
  media_type: "application/pdf",
  size_bytes: 480_000,
  sha256: digest("c"),
  created_by: owner,
  created_at: minutes(-90),
  ...given,
});

export const call = (given: Partial<ExactCall> = {}): ExactCall => ({
  connection_id: connectionId,
  destination: "api.github.com",
  operation: "issues.create",
  target: "example/papers",
  arguments_sha256: digest("d"),
  ...given,
});
const approval = {
  task_id: taskId,
  run_id: firstRun,
  connection_name: "GitHub",
  arguments: { title: "Paper 2 has the best evidence" },
};
export const consent = (
  given: Partial<ConsentApproval> = {},
): ConsentApproval => ({
  ...approval,
  id: uuid(700),
  operation_id: uuid(710),
  call: call(),
  created_at: minutes(-5),
  kind: "consent",
  status: "pending",
  reason: "It writes to a public repository.",
  ...given,
});
export const operation = (
  given: Partial<OperationApproval> = {},
): OperationApproval => ({
  ...approval,
  id: uuid(701),
  operation_id: uuid(711),
  call: call(),
  created_at: minutes(-4),
  kind: "operation",
  state: "dispatched_outcome_unknown",
  conflicting: null,
  receipts: [],
  dependent_work_stopped_at: null,
  dispatched_at: minutes(-4),
  ...given,
});

export const note = (given: Partial<MemoryNote> = {}): MemoryNote => ({
  id: uuid(800),
  workspace_id: sharedId,
  title: "Citation style",
  body: "Use numbers in square brackets.",
  tags: ["writing"],
  revision: 1,
  source: null,
  updated_by_kind: "person",
  updated_at: minutes(-300),
  ...given,
});
export const plugin = ({
  package: contents,
  ...given
}: Partial<Omit<Plugin, "package">> & {
  package?: Partial<Plugin["package"]>;
} = {}): Plugin => ({
  id: uuid(900),
  workspace_id: sharedId,
  package: {
    digest: digest("e"),
    name: "book-skills",
    source: { kind: "artifact", artifact_id: uuid(500), version: 2 },
    version: "1.0.0",
    skills: ["read-a-book"],
    servers: { search: {} },
    findings: [],
    ...contents,
  },
  saved_by: null,
  enabled: false,
  keeps_data: false,
  last_check: null,
  created_at: minutes(-50),
  updated_at: minutes(-50),
  ...given,
});
export const collection = (given: Partial<Collection> = {}): Collection => ({
  id: uuid(1000),
  slug: "papers",
  label: "Papers",
  rules: [{ id: uuid(1001), field_path: "title", kind: "required" }],
  created_at: minutes(-6000),
  ...given,
});
export const record = (
  given: Partial<CollectionRecord> = {},
): CollectionRecord => ({
  id: uuid(1010),
  collection_id: uuid(1000),
  version: 1,
  data: { title: "Paper 1", year: 2026 },
  created_at: minutes(-5000),
  updated_by: owner,
  updated_at: minutes(-5000),
  ...given,
});
export const script = (given: Partial<Script> = {}): Script => ({
  id: uuid(1100),
  version: "1",
  name: "count-papers",
  description: "Counts the papers of a year.",
  language: "python",
  source: "from aidash import run_script\n\nrun_script(lambda value: 1)\n",
  declared_effects: ["records:read"],
  replay: "read_only",
  input_schema: {},
  output_schema: {},
  examples: [{ name: "One year", input: { year: 2026 }, expected_output: 1 }],
  created_at: minutes(-4000),
  ...given,
});
export const advanceConsent = (
  given: Partial<AdvanceConsent> = {},
): AdvanceConsent => ({
  id: uuid(1210),
  connection_id: connectionId,
  destination: "api.github.com",
  operation: "issues.comment",
  target: "example/papers#1",
  expires_at: minutes(60 * 24 * 30),
  revoked_at: null,
  ...given,
});
export const duty = ({
  definition,
  ...given
}: Partial<Omit<Duty, "definition">> & {
  definition?: Partial<DutyDefinition>;
} = {}): Duty => ({
  id: uuid(1200),
  workspace_id: sharedId,
  requester_identity_id: owner,
  definition: {
    title: "Weekly reading list",
    goal: "List the new papers of the week.",
    input: {},
    trigger: {
      trigger_kind: "schedule",
      trigger_config: {
        kind: "cron",
        expression: "0 9 * * 1",
        time_zone: "Asia/Tokyo",
      },
    },
    connection_id: null,
    poll_script_tool_id: null,
    filter_script_tool_id: null,
    coalesce_by_key: false,
    initial_participants: 3,
    budget_limit_nanocredits: null,
    ...definition,
  },
  status: "draft",
  stop_reason: null,
  drafted_by_run_id: null,
  next_due_at: null,
  enabled_at: null,
  stopped_at: null,
  webhook_url: null,
  advance_consents: [],
  recent_events: [],
  created_at: minutes(-3000),
  updated_at: minutes(-3000),
  ...given,
});
export const allowance = (given: Partial<Allowance> = {}): Allowance => ({
  limit_nanocredits: 10_000_000_000,
  spent_nanocredits: 2_000_000_000,
  reserved_nanocredits: 1_000_000_000,
  judge_headroom_nanocredits: 1_000_000_000,
  ...given,
});
export const attempt = (given: Partial<UsageAttempt> = {}): UsageAttempt => ({
  attempt_id: uuid(1300),
  task_id: taskId,
  run_id: firstRun,
  purpose: "work",
  reserved_nanocredits: 40_000_000,
  state: "completed",
  actual_nanocredits: 12_000_000,
  created_at: minutes(-15),
  settled_at: minutes(-14),
  ...given,
});
