/**
 * A server in memory that keeps the rules of the Workspace API: who may do
 * what, which confirmations it needs, and which stale writes it refuses.
 * UI tests change the world directly to play the Agents' part.
 */
import { createHash } from "node:crypto";
import type * as Api from "../src/api/types.ts";
import type { PlanConnection } from "../src/plan-connection-api.ts";
import * as data from "./workspace-data.ts";

/** Everything one Workspace holds. */
export type Shelf = {
  members: Api.Member[];
  connections: Api.Connection[];
  models: Api.Model[];
  agents: Api.Agent[];
  skills: Api.Skill[];
  plugins: Api.Plugin[];
  pluginData: Api.PluginData[];
  files: Api.WorkspaceFile[];
  tasks: Api.TaskDetail[];
  messages: Api.Message[];
  claims: Api.WorkClaim[];
  candidates: Api.CompletionCandidate[];
  judgments: Api.Judgment[];
  artifacts: Api.Artifact[];
  approvals: Api.Approval[];
  notes: Api.MemoryNote[];
  collections: Api.Collection[];
  records: Api.CollectionRecord[];
  scripts: Api.Script[];
  duties: Api.Duty[];
  usage: Api.Usage;
};
export type World = {
  /** Who is signed in; `null` answers every request with 401. */
  session: Api.Session | null;
  /** Everyone who has an account, by identity. */
  people: Record<string, Api.Session>;
  workspaces: Api.Workspace[];
  shelves: Record<string, Shelf>;
  /** The Workspace that each open invitation leads to, by token. */
  invitations: Record<string, string>;
  /** The bytes of an Artifact version, by `id@version`. */
  contents: Record<string, string | Buffer>;
  plan: PlanConnection | null;
  /** What the service says when Aidash looks a reference up there. */
  lookUp: (reference: string) => Api.OperationReceipt["outcome"] | null;
  /** What a Script writes for its input. */
  runScript: (script: Api.Script, input: Api.Json) => Api.Json;
  /** Loses the next answer to this route after the request took effect. */
  loseAnswerTo: string | null;
  /** Routes that answer 503, whatever is asked of them. */
  failing: Set<string>;
  /** Nothing answers while the server is down. */
  down: boolean;
  /** Every request, for what a screen sends and what it must never send. */
  requests: { route: string; body: unknown }[];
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

const ren = data.session({
  identity_id: data.member,
  display_name: "Ren",
  email: "ren@example.test",
});
const memberOf = (person: Api.Session, role: Api.Member["role"]) =>
  data.person({ ...person, role });

export function newShelf(members: Api.Member[]): Shelf {
  return {
    members,
    connections: [data.connection()],
    models: [data.model()],
    agents: [data.agent()],
    skills: [],
    plugins: [],
    pluginData: [],
    files: [],
    tasks: [],
    messages: [],
    claims: [],
    candidates: [],
    judgments: [],
    artifacts: [],
    approvals: [],
    notes: [],
    collections: [],
    records: [],
    scripts: [],
    duties: [],
    usage: {
      month: "2026-12",
      workspace: data.allowance(),
      tasks: [],
      attempts: [],
    },
  };
}
/** Aki with a Personal Workspace, who owns "Research" and shares it with Ren. */
export function newWorld(): World {
  const aki = data.session();
  const mine = memberOf(aki, "owner");
  return {
    session: aki,
    people: { [data.owner]: aki, [data.member]: ren },
    workspaces: [
      data.workspace({
        id: data.personalId,
        slug: "aki",
        label: "Aki",
        kind: "personal",
        dreaming_enabled: true,
      }),
      data.workspace(),
    ],
    shelves: {
      [data.personalId]: newShelf([mine]),
      [data.sharedId]: newShelf([mine, memberOf(ren, "member")]),
    },
    invitations: {},
    contents: {},
    plan: null,
    lookUp: () => null,
    runScript: (_script, input) => input,
    loseAnswerTo: null,
    failing: new Set(),
    down: false,
    requests: [],
    activity: 0,
    unknown: [],
    now: data.NOW,
    ids: 5000,
    uploads: {},
    answered: new Map(),
  };
}

class Refusal extends Error {
  status: number;
  detail: Record<string, unknown>;
  constructor(status: number, error: string, detail = {}) {
    super(error);
    this.status = status;
    this.detail = detail;
  }
}
function refuse(status: number, error: string, detail = {}): never {
  throw new Refusal(status, error, detail);
}
const found = <T>(item: T | undefined): T => item ?? refuse(404, "NOT_FOUND");

/** The name of a Task that came without one: its request on a single line. */
const titleOf = (request: string) =>
  [...request.trim().split(/\s+/).join(" ")].slice(0, 200).join("");

/** An answer that is not plain JSON. */
class Reply {
  status: number;
  headers: Record<string, string>;
  body: string | Buffer;
  constructor(
    status: number,
    headers: Record<string, string> = {},
    body: string | Buffer = "",
  ) {
    this.status = status;
    this.headers = headers;
    this.body = body;
  }
}
export type Sent = {
  method: string;
  /** Path and query. */
  url: string;
  headers: Record<string, string>;
  bytes: Buffer | null;
};
type Call = {
  world: World;
  sent: Sent;
  /** The signed-in person. */
  me: string;
  params: Record<string, string>;
  query: URLSearchParams;
  body: unknown;
};

const newId = (world: World) => data.uuid(++world.ids);
const stamp = (world: World) =>
  new Date((world.now += 1000)).toISOString().replace(".000Z", "Z");
const same = (left: unknown, right: unknown) =>
  JSON.stringify(left) === JSON.stringify(right);
const hash = (bytes: Buffer) =>
  createHash("sha256").update(bytes).digest("hex");

/** The Workspace of the address, for its Members alone. */
function here({ world, me, params }: Call) {
  const workspace = world.workspaces.find((entry) => entry.id === params.ws);
  const shelf = world.shelves[params.ws];
  if (!workspace || !shelf.members.some((member) => member.identity_id === me))
    refuse(404, "NOT_FOUND");
  return { workspace, shelf };
}
function asOwner(call: Call) {
  const open = here(call);
  if (open.workspace.owner_identity_id !== call.me) refuse(403, "OWNER_ONLY");
  return open;
}
function asSharedOwner(call: Call) {
  const open = asOwner(call);
  if (open.workspace.kind === "personal") refuse(422, "PERSONAL_WORKSPACE");
  return open;
}
/** Both people confirm that every earlier Task and Artifact opens up. */
function disclosed(body: unknown) {
  if ((body as Api.HistoryDisclosure).history_disclosure_accepted !== true)
    refuse(422, "HISTORY_DISCLOSURE_REQUIRED");
}
function openTask(call: Call) {
  const { workspace, shelf } = here(call);
  const task = found(shelf.tasks.find(({ id }) => id === call.params.task));
  return { workspace, shelf, task };
}
/** The Requester of the Task, or the Owner of the Workspace. */
function mayDecide(
  { me }: Call,
  task: Api.TaskDetail,
  workspace: Api.Workspace,
) {
  if (![task.requester_identity_id, workspace.owner_identity_id].includes(me))
    refuse(403, "REQUESTER_OR_OWNER_ONLY");
}
function summary(detail: Api.TaskDetail): Api.Task {
  const task: Partial<Api.TaskDetail> = { ...detail };
  delete task.goals;
  delete task.runs;
  return task as Api.Task;
}
function post(
  { world, params }: Call,
  shelf: Shelf,
  given: Parameters<typeof data.message>[0],
): Api.Message {
  const message = data.message({
    id: newId(world),
    workspace_id: params.ws,
    task_id: params.task,
    created_at: stamp(world),
    ...given,
  });
  shelf.messages.push(message);
  return message;
}
/** A Message that settles what its Task waits for. */
function settle(
  call: Call,
  response: Api.TaskResponse,
  said: Omit<Api.NewMessage, "response">,
) {
  const { workspace, shelf, task } = openTask(call);
  mayDecide(call, task, workspace);
  if (response.kind === "continue") {
    if (task.status !== "waiting_for_human") refuse(422, "TASK_NOT_WAITING");
    const { judgment_attempts = 0, review_rounds = 0 } = response.allow;
    task.max_judgment_attempts += judgment_attempts;
    task.max_all_retired_review_rounds += review_rounds;
  } else {
    if (said.reply_to_id || said.board_kind) refuse(422, "NOT_A_PLAIN_MESSAGE");
    const asked = shelf.candidates.find(
      ({ id, status }) =>
        id === response.candidate_id && status === "needs_human_decision",
    );
    if (!asked) refuse(422, "CANDIDATE_ASKS_NOTHING");
    asked.status = "pending_judgment";
  }
  task.status = "active";
}
/** Repeats the first answer for a key that was used before. */
function once<T>({ world, body }: Call, act: () => T): T {
  const key = (body as { idempotency_key: string }).idempotency_key;
  if (!key) refuse(422, "IDEMPOTENCY_KEY_REQUIRED");
  if (!world.answered.has(key)) world.answered.set(key, structuredClone(act()));
  return world.answered.get(key) as T;
}
/** Refuses a Record that breaks a Rule of its Collection. */
function keepRules(
  shelf: Shelf,
  collection: Api.Collection,
  id: string | null,
  value: Api.JsonObject,
) {
  const others = shelf.records.filter(
    (record) => record.collection_id === collection.id && record.id !== id,
  );
  const violations = collection.rules.flatMap((rule) => {
    const field = rule.field_path;
    const broken =
      rule.kind === "required"
        ? value[field] === undefined && `${field} is required`
        : rule.kind === "unique"
          ? others.some((record) => same(record.data[field], value[field])) &&
            `${field} must be unique`
          : false;
    return broken
      ? [{ rule_id: rule.id, field_path: field, message: broken }]
      : [];
  });
  if (violations.length > 0) refuse(422, "RULE_VIOLATED", { violations });
}
/** RFC 7396, written apart from the code under test. */
function merge(target: Api.JsonObject, patch: Api.JsonObject): Api.JsonObject {
  const merged = Object.fromEntries(
    Object.entries(patch).map(([key, value]) => {
      const known = target[key];
      const nested = (entry: Api.Json | undefined) =>
        typeof entry === "object" && entry !== null && !Array.isArray(entry)
          ? entry
          : {};
      return [
        key,
        typeof value === "object" && value !== null && !Array.isArray(value)
          ? merge(nested(known), value)
          : value,
      ];
    }),
  );
  return Object.fromEntries(
    Object.entries({ ...target, ...merged }).filter(
      ([key]) => patch[key] !== null,
    ),
  );
}
function respond(call: Call, approval: Api.Approval): Api.Approval {
  const { world, me } = call;
  const answer = call.body as Api.ApprovalResponse;
  if (approval.kind === "consent") {
    if (answer.kind !== "consent") refuse(422, "WRONG_ANSWER");
    if (approval.status !== "pending") refuse(409, "ALREADY_DECIDED");
    if (!same(answer.call, approval.call)) refuse(409, "CALL_CHANGED");
    approval.status = answer.decision === "approve" ? "approved" : "denied";
    return approval;
  }
  if (
    answer.kind !== "operation" ||
    answer.operation_id !== approval.operation_id
  )
    refuse(422, "WRONG_ANSWER");
  switch (answer.resolution) {
    case "attach_receipt": {
      const outcome = world.lookUp(answer.reference);
      if (!outcome) refuse(422, "RECEIPT_NOT_VERIFIED");
      approval.receipts.push({
        source: "person_supplied",
        reference: answer.reference,
        outcome,
        supplied_by: me,
        recorded_at: stamp(world),
      });
      approval.state = {
        succeeded: "succeeded" as const,
        failed: "failed_after_send" as const,
        not_sent: "definitely_not_sent" as const,
      }[outcome];
      return approval;
    }
    case "pick_call": {
      const chosen = [approval, approval.conflicting].find((version) =>
        same(version?.call, answer.call),
      );
      if (approval.state !== "payload_conflict" || !chosen)
        refuse(409, "CALL_CHANGED");
      Object.assign(approval, {
        call: chosen.call,
        arguments: chosen.arguments,
        conflicting: null,
        state: "consent_pending",
      });
      return approval;
    }
    case "stop":
      approval.dependent_work_stopped_at = stamp(world);
      return approval;
    default:
      // Such as a person's word that nothing was sent.
      return refuse(422, "UNKNOWN_RESOLUTION");
  }
}
function tryPlugin(
  world: World,
  plugin: Api.Plugin,
  trial: Api.PluginTrial,
): Api.PluginCheck {
  const { digest, findings } = plugin.package;
  const problems = trial.components.flatMap(
    (component): Api.PluginProblem[] => {
      const lost = findings.find(
        (finding) =>
          finding.outcome === "skipped" && same(finding.component, component),
      );
      if (lost)
        return [
          {
            problem: "skipped",
            component,
            reason: lost.reason,
            detail: lost.detail,
          },
        ];
      return typeof component === "object" &&
        "server" in component &&
        !trial.calls.some((tried) => tried.server === component.server)
        ? [{ problem: "untried", server: component.server }]
        : [];
    },
  );
  return { digest, findings, problems, checked_at: stamp(world) };
}

const ws = "/api/workspaces/:ws";
const task = `${ws}/tasks/:task`;
const plan = `${ws}/plan-connections/chatgpt`;
const upload = `${ws}/uploads/:upload`;
const duty = `${ws}/duties/:duty`;
const plugin = `${ws}/plugins/:plugin`;
const pluginData = `${ws}/plugin-data/:agent/:plugin`;
const note = `${ws}/memory/notes/:note`;
const records = `${ws}/collections/:slug/records`;

/** The rows of one kind in the open Workspace. */
const list =
  <K extends keyof Shelf>(kind: K) =>
  (call: Call): Shelf[K] =>
    here(call).shelf[kind];
const ofTask =
  <K extends "messages" | "claims" | "candidates" | "judgments" | "artifacts">(
    kind: K,
  ) =>
  (call: Call) => {
    const { shelf, task } = openTask(call);
    return shelf[kind].filter((row) => row.task_id === task.id);
  };
const openDuty = (call: Call) => {
  const open = here(call);
  const duty = found(
    open.shelf.duties.find(({ id }) => id === call.params.duty),
  );
  return { ...open, duty };
};
const halt = (
  { world }: Call,
  duty: Api.Duty,
  stop_reason: Api.StopReason,
): Api.Duty => {
  const at = stamp(world);
  return Object.assign(duty, {
    status: "stopped",
    stop_reason,
    stopped_at: at,
    updated_at: at,
  });
};
const openPlugin = (call: Call) => {
  const { shelf } = here(call);
  return found(shelf.plugins.find(({ id }) => id === call.params.plugin));
};
const keptData = (call: Call): Api.PluginData => {
  const { shelf } = here(call);
  const { agent: agent_id, plugin: plugin_id } = call.params;
  return (
    shelf.pluginData.find(
      (kept) => kept.agent_id === agent_id && kept.plugin_id === plugin_id,
    ) ?? { agent_id, plugin_id, version: 0, files: [], updated_at: null }
  );
};
const openCollection = (call: Call) => {
  const { shelf } = here(call);
  const collection = found(
    shelf.collections.find(({ slug }) => slug === call.params.slug),
  );
  return { shelf, collection };
};
const personalOwner = (call: Call) => {
  const { workspace } = asOwner(call);
  if (workspace.kind !== "personal") refuse(404, "NOT_FOUND");
};

const routes: Record<string, (call: Call) => unknown> = {
  "GET /api/session": ({ world }) => world.session,
  "GET /api/workspaces": ({ world, me }) =>
    world.workspaces.filter(({ id }) =>
      world.shelves[id].members.some((member) => member.identity_id === me),
    ),
  "POST /api/workspaces": ({ world, me, body }) => {
    const { label } = body as { label: string };
    const at = stamp(world);
    const made = data.workspace({
      id: newId(world),
      slug: label.toLowerCase().replace(/\W+/g, "-"),
      label,
      owner_identity_id: me,
      created_at: at,
      updated_at: at,
    });
    world.workspaces.push(made);
    world.shelves[made.id] = {
      ...newShelf([memberOf(world.people[me], "owner")]),
      connections: [],
      models: [],
      agents: [],
    };
    return made;
  },
  [`GET ${ws}`]: (call) => here(call).workspace,
  [`PATCH ${ws}`]: (call) =>
    Object.assign(asOwner(call).workspace, call.body, {
      updated_at: stamp(call.world),
    }),
  [`DELETE ${ws}`]: (call) => {
    const { workspace } = asSharedOwner(call);
    call.world.workspaces = call.world.workspaces.filter(
      (entry) => entry !== workspace,
    );
  },
  [`POST ${ws}/transfer-ownership`]: (call) => {
    const { workspace, shelf } = asSharedOwner(call);
    const { new_owner_identity_id: heir } = call.body as {
      new_owner_identity_id: string;
    };
    found(shelf.members.find((member) => member.identity_id === heir));
    for (const member of shelf.members)
      member.role = member.identity_id === heir ? "owner" : "member";
    return Object.assign(workspace, { owner_identity_id: heir });
  },

  [`GET ${ws}/members`]: list("members"),
  [`POST ${ws}/invitations`]: (call) => {
    const { workspace } = asSharedOwner(call);
    disclosed(call.body);
    const token = `invitation-${++call.world.ids}`;
    call.world.invitations[token] = workspace.id;
    return { token, expires_at: data.minutes(7 * 24 * 60) };
  },
  "POST /api/invitations/:token/accept": ({ world, me, params, body }) => {
    disclosed(body);
    const id = world.invitations[params.token];
    if (!id) refuse(409, "INVITATION_CLOSED");
    delete world.invitations[params.token];
    world.shelves[id].members.push(memberOf(world.people[me], "member"));
    return found(world.workspaces.find((entry) => entry.id === id));
  },
  [`DELETE ${ws}/members/:member`]: (call) => {
    const { shelf } = asSharedOwner(call);
    const gone = call.params.member;
    shelf.members = shelf.members.filter(
      (member) => member.identity_id !== gone,
    );
    // Even a draft of theirs waits for someone to take it over.
    for (const duty of shelf.duties)
      if (duty.requester_identity_id === gone) {
        duty.requester_identity_id = null;
        halt(call, duty, "requester_left");
      }
  },

  [`GET ${ws}/connections`]: list("connections"),
  [`POST ${ws}/connections`]: (call) => {
    const { shelf } = asOwner(call);
    const { credential, ...asked } = call.body as Api.NewConnection;
    const made = data.connection({
      ...asked,
      id: newId(call.world),
      account: null,
      state: credential ? "active" : "pending",
      created_at: stamp(call.world),
    });
    shelf.connections.push(made);
    return {
      ...made,
      authorization_url: credential
        ? null
        : "https://service.example.test/authorize",
    };
  },
  [`DELETE ${ws}/connections/:connection`]: (call) => {
    const { shelf } = asOwner(call);
    shelf.connections = shelf.connections.filter(
      ({ id }) => id !== call.params.connection,
    );
  },
  [`GET ${plan}`]: (call) => {
    personalOwner(call);
    return { enabled: true, unavailable: null, connection: call.world.plan };
  },
  [`PUT ${plan}`]: (call) => {
    personalOwner(call);
    const { step } = call.body as { step: string };
    if (step === "authorize")
      return {
        attempt_id: newId(call.world),
        authorization_url: "https://chatgpt.example.test/authorize",
        redirect_uri: "http://127.0.0.1:1455/auth/callback",
        expires_at: data.minutes(10),
        listening: true,
      };
    call.world.plan = { state: "active", revision: 1 };
    const completed = { outcome: "connected", connection: call.world.plan };
    return step === "receive" ? { completed } : completed;
  },
  [`DELETE ${plan}`]: (call) => {
    personalOwner(call);
    call.world.plan = null;
    return { revoked: true };
  },
  [`GET ${ws}/models`]: (call) => ({ models: here(call).shelf.models }),
  [`POST ${ws}/models`]: (call) => {
    const { shelf } = asOwner(call);
    const made = data.model({
      ...(call.body as Api.NewModel),
      id: newId(call.world),
    });
    shelf.models.push(made);
    return made;
  },

  [`GET ${ws}/agents`]: list("agents"),
  [`POST ${ws}/agents`]: (call) => {
    const { shelf } = here(call);
    const made = data.agent({
      ...(call.body as Api.NewAgent),
      id: newId(call.world),
      created_at: stamp(call.world),
    });
    shelf.agents.push(made);
    return made;
  },
  [`GET ${ws}/skills`]: list("skills"),
  [`POST ${ws}/skills`]: (call) => {
    const { shelf } = here(call);
    const { name, description } = call.body as Api.NewSkill;
    const made = data.skill({
      name,
      description,
      id: newId(call.world),
      created_at: stamp(call.world),
    });
    shelf.skills.push(made);
    return made;
  },
  [`GET ${ws}/plugins`]: list("plugins"),
  [`POST ${ws}/plugins`]: (call) => {
    const { shelf } = here(call);
    const { source } = call.body as Api.NewPlugin;
    if (source.kind === "artifact") {
      const version = found(
        shelf.artifacts.find(
          (artifact) =>
            artifact.id === source.artifact_id &&
            artifact.version === source.version,
        ),
      );
      if (!version.files_manifest) refuse(422, "NOT_A_FOLDER");
    }
    const at = stamp(call.world);
    const made = data.plugin({
      id: newId(call.world),
      workspace_id: call.params.ws,
      package: { source },
      created_at: at,
      updated_at: at,
    });
    shelf.plugins.push(made);
    return made;
  },
  [`POST ${plugin}/test`]: (call) => {
    const tried = openPlugin(call);
    // What a test shows is kept beside the copy and enables nothing.
    tried.last_check = tryPlugin(
      call.world,
      tried,
      call.body as Api.PluginTrial,
    );
    return tried.last_check;
  },
  [`POST ${plugin}/enable`]: (call) =>
    Object.assign(openPlugin(call), call.body, {
      enabled: true,
      saved_by: call.me,
      updated_at: stamp(call.world),
    }),
  [`GET ${pluginData}`]: keptData,
  [`PUT ${pluginData}`]: (call) => {
    const { shelf } = here(call);
    const kept = keptData(call);
    const asked = call.body as Api.NewPluginData;
    if (asked.expected_version !== kept.version)
      refuse(409, "DATA_MOVED", { current_version: kept.version });
    const saved = {
      ...kept,
      version: kept.version + 1,
      files: asked.files.map((file) => ({
        path: file.path,
        size_bytes: Buffer.from(file.content_base64, "base64").length,
      })),
      updated_at: stamp(call.world),
    };
    shelf.pluginData = [
      ...shelf.pluginData.filter((entry) => entry !== kept),
      saved,
    ];
    return saved;
  },

  [`POST ${ws}/uploads`]: (call) => {
    here(call);
    const { headers } = call.sent;
    const id = newId(call.world);
    const type = /(?:^|,)filetype ([^,]*)/.exec(headers["upload-metadata"]);
    call.world.uploads[id] = {
      bytes: Buffer.alloc(0),
      length: Number(headers["upload-length"]),
      type: Buffer.from(type?.[1] ?? "", "base64").toString(),
    };
    return new Reply(201, { location: `${call.sent.url}/${id}` });
  },
  [`HEAD ${upload}`]: ({ world, params }) => {
    const { bytes, length } = found(world.uploads[params.upload]);
    return new Reply(200, {
      "upload-offset": String(bytes.length),
      "upload-length": String(length),
    });
  },
  [`PATCH ${upload}`]: ({ world, params, sent }) => {
    const kept = found(world.uploads[params.upload]);
    if (Number(sent.headers["upload-offset"]) !== kept.bytes.length)
      refuse(409, "UPLOAD_OFFSET_MISMATCH");
    kept.bytes = Buffer.concat([kept.bytes, sent.bytes ?? Buffer.alloc(0)]);
    return new Reply(204, { "upload-offset": String(kept.bytes.length) });
  },
  [`GET ${ws}/files`]: list("files"),
  [`POST ${ws}/files`]: (call) => {
    const { shelf } = here(call);
    const { upload_id, path, expected_version } =
      call.body as Api.NewWorkspaceFile;
    const { bytes, type } = found(call.world.uploads[upload_id]);
    const known = shelf.files.find((file) => file.path === path);
    if (known?.version !== expected_version)
      refuse(409, "FILE_MOVED", { current_version: known?.version ?? 0 });
    const file = data.file({
      id: known?.id ?? newId(call.world),
      version: (known?.version ?? 0) + 1,
      workspace_id: call.params.ws,
      path,
      media_type: type || "application/octet-stream",
      size_bytes: bytes.length,
      sha256: hash(bytes),
      created_by: call.me,
      created_at: stamp(call.world),
    });
    shelf.files = [...shelf.files.filter((entry) => entry !== known), file];
    return file;
  },
  [`GET ${task}/artifacts`]: ofTask("artifacts"),
  [`GET ${ws}/artifacts/:artifact/versions/:version/content`]: (call) => {
    const { artifact, version } = call.params;
    const { shelf } = here(call);
    const { media_type } = found(
      shelf.artifacts.find(
        (entry) => entry.id === artifact && String(entry.version) === version,
      ),
    );
    return new Reply(
      200,
      { "content-type": media_type },
      found(call.world.contents[`${artifact}@${version}`]),
    );
  },

  [`GET ${ws}/tasks`]: (call) => here(call).shelf.tasks.map(summary),
  [`POST ${ws}/tasks`]: (call) => {
    const { world, me, params } = call;
    const { shelf } = here(call);
    const { request, title, input_file_ids, ...limits } =
      call.body as Api.NewTask;
    for (const id of input_file_ids ?? [])
      found(shelf.files.find((file) => file.id === id));
    if (shelf.agents.length === 0)
      refuse(422, "a Task needs an Agent to work on it");
    const place = { id: newId(world), workspace_id: params.ws };
    const at = stamp(world);
    const made = data.detail({
      ...place,
      ...limits,
      title: title ?? titleOf(request),
      requester_identity_id: me,
      goals: [data.goal({ text: request, agreed_by: me, created_at: at })],
      runs: Array.from({ length: limits.initial_participants }, () =>
        data.run({
          id: newId(world),
          workspace_id: params.ws,
          task_id: place.id,
          agent_id: shelf.agents[0].id,
          last_progress_at: at,
        }),
      ),
      created_at: at,
      updated_at: at,
    });
    shelf.tasks.push(made);
    return summary(made);
  },
  [`GET ${task}`]: (call) => openTask(call).task,
  [`POST ${task}/goal`]: (call) => {
    const { shelf, task } = openTask(call);
    const { text, expected_revision } = call.body as Api.NewGoal;
    if (task.requester_identity_id !== call.me) refuse(403, "REQUESTER_ONLY");
    if (expected_revision !== task.current_goal_revision)
      refuse(422, "GOAL_MOVED");
    const revision = expected_revision + 1;
    const { created_at } = post(call, shelf, {
      from: call.me,
      board_kind: "goal_revised",
      body: text,
    });
    const goal = { revision, text, agreed_by: call.me, created_at };
    task.goals.push(goal);
    Object.assign(task, {
      current_goal_revision: revision,
      status: "active",
      updated_at: created_at,
    });
    return goal;
  },
  [`POST ${task}/stop`]: (call) => {
    const { workspace, task } = openTask(call);
    mayDecide(call, task, workspace);
    for (const run of task.runs) run.phase = "stopped";
    Object.assign(task, {
      status: "stopped",
      updated_at: stamp(call.world),
    });
    return summary(task);
  },
  [`GET ${task}/messages`]: (call) => {
    const messages = ofTask("messages")(call) as Api.Message[];
    if (call.query.get("view") !== "board") return messages;
    const { shelf } = here(call);
    return messages
      .filter((message) => message.board_kind)
      .map((message): Api.BoardEntry => {
        const claim = shelf.claims.find(({ id }) => id === message.claim_id);
        const held =
          claim &&
          !claim.released_at &&
          Date.parse(claim.expires_at) > call.world.now;
        return {
          message,
          claim: !claim
            ? null
            : held
              ? {
                  state: "held",
                  holder_run_id: claim.holder_run_id,
                  expires_at: claim.expires_at,
                  hard_cap_at: claim.hard_cap_at,
                }
              : { state: "free" },
          artifacts: message.artifact_refs.map((ref) => {
            const versions = shelf.artifacts.filter(
              ({ id }) => id === ref.artifact_id,
            );
            return {
              ...ref,
              name: versions[0].name,
              newest_version: Math.max(
                ...versions.map(({ version }) => version),
              ),
            };
          }),
          replies: messages.filter(
            ({ reply_to_id }) => reply_to_id === message.id,
          ).length,
        };
      });
  },
  [`POST ${task}/messages`]: (call) => {
    const { response, ...said } = call.body as Api.NewMessage;
    if (response) settle(call, response, said);
    return post(call, openTask(call).shelf, { from: call.me, ...said });
  },
  [`GET ${task}/claims`]: ofTask("claims"),
  [`GET ${task}/candidates`]: ofTask("candidates"),
  [`GET ${task}/judgments`]: ofTask("judgments"),

  [`GET ${ws}/approvals`]: list("approvals"),
  [`POST ${ws}/approvals/:approval/respond`]: (call) => {
    const { workspace, shelf } = here(call);
    const approval = found(
      shelf.approvals.find(({ id }) => id === call.params.approval),
    );
    const task = found(shelf.tasks.find(({ id }) => id === approval.task_id));
    mayDecide(call, task, workspace);
    return respond(call, approval);
  },

  [`GET ${ws}/memory/search`]: (call) => {
    const query = (call.query.get("q") ?? "").toLowerCase();
    const matched = here(call).shelf.notes.filter((note) =>
      JSON.stringify([note.title, note.body, note.tags])
        .toLowerCase()
        .includes(query),
    );
    return {
      notes: matched.slice(0, 20).map((note) => ({
        id: note.id,
        title: note.title,
        body: note.body,
        tags: note.tags,
        revision: note.revision,
        updated_at: note.updated_at,
      })),
      has_more: matched.length > 20,
    } satisfies Api.FoundNotes;
  },
  [`GET ${ws}/memory/notes`]: list("notes"),
  [`POST ${ws}/memory/notes`]: (call) => {
    const { shelf } = here(call);
    const made = data.note({
      ...(call.body as Api.NewMemoryNote),
      id: newId(call.world),
      workspace_id: call.params.ws,
      updated_at: stamp(call.world),
    });
    shelf.notes.push(made);
    return made;
  },
  [`PATCH ${note}`]: (call) => {
    const { shelf } = here(call);
    const kept = found(shelf.notes.find(({ id }) => id === call.params.note));
    const { expected_revision, ...draft } = call.body as Api.MemoryNotePatch;
    if (expected_revision !== kept.revision) refuse(409, "NOTE_MOVED");
    return Object.assign(kept, draft, {
      revision: kept.revision + 1,
      updated_by_kind: "person",
      updated_at: stamp(call.world),
    });
  },
  [`DELETE ${note}`]: (call) => {
    const { shelf } = here(call);
    shelf.notes = shelf.notes.filter(({ id }) => id !== call.params.note);
  },

  [`GET ${ws}/collections`]: list("collections"),
  [`POST ${ws}/collections`]: (call) => {
    const { shelf } = here(call);
    const { rules, ...asked } = call.body as Api.NewCollection;
    const made = data.collection({
      ...asked,
      id: newId(call.world),
      rules: rules.map((rule) => ({ ...rule, id: newId(call.world) })),
      created_at: stamp(call.world),
    });
    shelf.collections.push(made);
    return made;
  },
  [`GET ${records}`]: (call) => {
    const { shelf, collection } = openCollection(call);
    return shelf.records.filter(
      (record) => record.collection_id === collection.id,
    );
  },
  [`POST ${records}`]: (call) =>
    once(call, () => {
      const { shelf, collection } = openCollection(call);
      const { data: value } = call.body as Api.NewRecord;
      keepRules(shelf, collection, null, value);
      const at = stamp(call.world);
      const made = data.record({
        id: newId(call.world),
        collection_id: collection.id,
        data: value,
        created_at: at,
        updated_by: call.me,
        updated_at: at,
      });
      shelf.records.push(made);
      return made;
    }),
  [`PATCH ${records}/:record`]: (call) =>
    once(call, () => {
      const { shelf, collection } = openCollection(call);
      const kept = found(
        shelf.records.find(({ id }) => id === call.params.record),
      );
      const { patch, expected_version } = call.body as Api.RecordPatch;
      if (expected_version !== kept.version)
        refuse(409, "RECORD_MOVED", { current_version: kept.version });
      const value = merge(kept.data, patch);
      keepRules(shelf, collection, kept.id, value);
      return Object.assign(kept, {
        data: value,
        version: kept.version + 1,
        updated_by: call.me,
        updated_at: stamp(call.world),
      });
    }),
  [`GET ${ws}/scripts`]: list("scripts"),
  [`POST ${ws}/scripts`]: (call) => {
    const { shelf } = here(call);
    const asked = call.body as Api.NewScript;
    const effects = asked.declared_effects ?? [];
    const changes = effects.some((effect) =>
      ["records:write", "scripts:invoke"].includes(effect),
    );
    const known = effects.every((effect) =>
      /^(records:(read|write)|aidash:(tasks|files|members|agents|duties|usage)|scripts:invoke|external:\S+)$/.test(
        effect,
      ),
    );
    if (
      asked.examples.length === 0 ||
      !known ||
      (changes && asked.replay === "read_only")
    )
      refuse(422, "INVALID_SCRIPT");
    const made = data.script({
      ...asked,
      id: newId(call.world),
      created_at: stamp(call.world),
    });
    shelf.scripts.push(made);
    return made;
  },
  [`POST ${ws}/scripts/:script/invoke`]: (call) =>
    once(call, () => {
      const script = found(
        here(call).shelf.scripts.find(({ id }) => id === call.params.script),
      );
      const { input } = call.body as Api.ScriptInvocation;
      return { output: call.world.runScript(script, input) };
    }),

  [`GET ${ws}/duties`]: list("duties"),
  [`POST ${ws}/duties`]: (call) => {
    const { shelf } = here(call);
    const id = newId(call.world);
    const definition = call.body as Api.DutyDefinition;
    const kind = definition.trigger.trigger_kind;
    const polls = kind === "poll";
    if (
      polls !== (definition.poll_script_tool_id !== null) ||
      (polls && definition.connection_id === null)
    )
      refuse(422, "INVALID_DUTY");
    const at = stamp(call.world);
    const made = data.duty({
      id,
      workspace_id: call.params.ws,
      requester_identity_id: call.me,
      definition,
      webhook_url:
        kind === "webhook" ? `https://aidash.example.test/hooks/${id}` : null,
      created_at: at,
      updated_at: at,
    });
    shelf.duties.push(made);
    return made;
  },
  [`POST ${duty}/enable`]: (call) => {
    const { duty } = openDuty(call);
    if (duty.requester_identity_id !== call.me) refuse(403, "REQUESTER_ONLY");
    if (!same(duty.definition, call.body)) refuse(409, "DUTY_REVIEW_CHANGED");
    const at = stamp(call.world);
    Object.assign(duty, {
      status: "enabled",
      stop_reason: null,
      stopped_at: null,
      enabled_at: at,
      updated_at: at,
    });
    const webhook_secret = duty.webhook_url && `secret-${++call.world.ids}`;
    return { ...duty, webhook_secret } satisfies Api.EnabledDuty;
  },
  [`POST ${duty}/stop`]: (call) => {
    const { workspace, duty } = openDuty(call);
    if (
      ![duty.requester_identity_id, workspace.owner_identity_id].includes(
        call.me,
      )
    )
      refuse(403, "REQUESTER_OR_OWNER_ONLY");
    return halt(call, duty, "stopped");
  },
  [`POST ${duty}/takeover`]: (call) => {
    const { duty } = openDuty(call);
    if (duty.requester_identity_id !== null) refuse(409, "REQUESTER_PRESENT");
    duty.requester_identity_id = call.me;
    return halt(call, duty, "awaiting_review");
  },
  [`POST ${duty}/advance-consents`]: (call) => {
    asOwner(call);
    const { duty } = openDuty(call);
    const made = data.advanceConsent({
      ...(call.body as Api.NewAdvanceConsent),
      id: newId(call.world),
    });
    duty.advance_consents.push(made);
    return made;
  },
  [`GET ${ws}/usage`]: (call) => {
    const { workspace, shelf } = here(call);
    return {
      ...shelf.usage,
      workspace: {
        ...shelf.usage.workspace,
        limit_nanocredits: workspace.monthly_budget_nanocredits,
      },
    };
  },

  "GET /api/previews/availability": () => ({
    available: false,
    preview_domain: null,
  }),
  "GET /api/executions/:run/live-preview": () => ({
    live_preview: null,
    may_stop: true,
  }),

  "GET /auth/config": () => ({ enabled: true }),
  "POST /auth/oidc/start": () => ({
    authorization_url: "https://id.example.test/authorize",
  }),
  "POST /auth/activity": ({ world }) => {
    world.activity++;
  },
  "POST /auth/logout": ({ world }) => {
    world.session = null;
  },
  "POST /auth/logout-all": ({ world }) => {
    world.session = null;
  },
};
const patterns = Object.keys(routes).map((route) => ({
  route,
  pattern: new RegExp(`^${route.replace(/:(\w+)/g, "(?<$1>[^/]+)")}$`),
}));

/** What the server answers, and the route it answered on. */
export function answer(
  world: World,
  sent: Sent,
): { route: string; reply: Reply } {
  const { pathname, searchParams } = new URL(sent.url, "http://server.test");
  const asked = `${sent.method} ${pathname}`;
  const json = (status: number, value: unknown) =>
    new Reply(
      status,
      { "content-type": "application/json" },
      JSON.stringify(value),
    );
  const matched = patterns
    .map(({ route, pattern }) => ({ route, match: pattern.exec(asked) }))
    .find(({ match }) => match);
  if (!matched) {
    world.unknown.push(asked);
    return { route: asked, reply: json(404, { error: "NO_SUCH_ROUTE" }) };
  }
  const { route, match } = matched;
  const plain = sent.headers["content-type"] === "application/json";
  const body: unknown =
    plain && sent.bytes ? JSON.parse(sent.bytes.toString()) : undefined;
  if (sent.method !== "GET" && route !== "POST /auth/activity")
    world.requests.push({ route, body });
  if (!world.session && pathname.startsWith("/api/"))
    return { route, reply: json(401, { error: "UNAUTHENTICATED" }) };
  if (world.failing.has(route))
    return { route, reply: json(503, { error: "UNAVAILABLE" }) };
  try {
    const result = routes[route]({
      world,
      sent,
      me: world.session?.identity_id ?? "",
      params: Object.fromEntries(
        Object.entries(match?.groups ?? {}).map(([name, value]) => [
          name,
          decodeURIComponent(value),
        ]),
      ),
      query: searchParams,
      body,
    });
    if (result instanceof Reply) return { route, reply: result };
    return {
      route,
      reply: result === undefined ? new Reply(204) : json(200, result),
    };
  } catch (error) {
    if (!(error instanceof Refusal)) throw error;
    return {
      route,
      reply: json(error.status, { error: error.message, ...error.detail }),
    };
  }
}
