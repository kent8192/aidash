import type { Json, JsonObject } from "../../api/types.ts";
import { isJsonObject, parseJson } from "../../json.ts";
import { wentBadly, type Step } from "./turns.ts";

/** What each tool does. The engines call the same thing by different names. */
const tools = {
  shell: "command",
  bash: "command",
  exec_command: "command",
  run_command: "command",
  run_shell_command: "command",
  terminal: "command",
  code_interpreter: "code",
  script_invoke: "script",
  apply_patch: "edit",
  edit: "edit",
  multiedit: "edit",
  notebookedit: "edit",
  file_save: "write",
  write: "write",
  file_remove: "remove",
  file_copy: "copy",
  work_claim: "claim",
  work_claim_renew: "renew",
  work_claim_release: "release",
  artifact_publish: "publish",
  candidate_submit: "submit",
  help_request: "invite",
  specialist_create: "specialist",
  human_request: "ask",
  goal_propose: "goal",
  message_post: "post",
  task_wait: "wait",
  peer_wait: "peer_wait",
  participant_list: "participants",
  retire: "leave",
  connection_request: "connect",
  connection_call: "call",
  duty_create: "duty_draft",
  duty_update: "duty_update",
  plugin_check: "plugin",
  live_preview_start: "preview",
  memory_lookup: "memory",
  recovery_details: "read",
  file_read: "read",
  skill_asset_read: "read",
  read: "read",
  file_import: "import",
  message_read: "messages",
  message_search: "message_search",
  file_search: "files",
  grep: "search",
  glob: "search",
  websearch: "web_search",
  outbound_get: "fetch",
  research_fetch: "fetch",
  web_request: "fetch",
  webfetch: "fetch",
  agent_discover: "agents",
  duty_list: "duties",
  plan_update: "plan",
  todowrite: "plan",
  // The server gives this name to a step whose own words named a credential.
  tool_step: "hidden",
} as const;
export type Action =
  | (typeof tools)[keyof typeof tools]
  | "move"
  | "notice"
  /** A tool that nobody here knows, such as one of an MCP server. */
  | "other";

/** What an External Agent says about a tool that it alone knows. */
const actionOfKind: Record<string, Action> = {
  execute: "command",
  edit: "edit",
  delete: "remove",
  move: "move",
  read: "read",
  search: "search",
  fetch: "fetch",
};
/** What only looks at something, so that doing it again tells nothing new. */
const looks: ReadonlySet<Action> = new Set([
  "read",
  "import",
  "messages",
  "message_search",
  "files",
  "search",
]);

/** What a step tells about itself, read once from its loose row. */
export type StepFacts = {
  action: Action;
  tool: string;
  /** The MCP server that the tool belongs to. */
  server: string | null;
  /** What else the title says, such as the file in `Read a.md`. */
  subject: string | null;
  purpose: string | null;
  command: string | null;
  path: string | null;
  /** How many files it worked on besides that one. */
  morePaths: number;
  file: string | null;
  artifact: string | null;
  version: number | null;
  range: string | null;
  query: string | null;
  url: string | null;
  resource: string | null;
  run: string | null;
  agent: string | null;
  name: string | null;
  notes: number | null;
  exitCode: number | null;
  added: number | null;
  removed: number | null;
  /** Whether the server keeps what went into it and came out of it. */
  hasContent: boolean;
};

const known = new WeakMap<Step, StepFacts>();
export const factsOf = (step: Step): StepFacts => {
  const before = known.get(step);
  if (before) return before;
  const facts = read(step);
  known.set(step, facts);
  return facts;
};

const read = (step: Step): StepFacts => {
  const { payload } = step;
  const given = { ...objectOf(payload.arguments), ...payload };
  const text = (...keys: string[]): string | null => {
    for (const key of keys) {
      const value = given[key];
      if (typeof value === "string" && value.trim())
        return value.trim().replace(/\s+/g, " ");
    }
    return null;
  };
  const count = (key: string): number | null => {
    const value = given[key];
    return typeof value === "number" ? value : null;
  };
  const named = text("tool_name");
  const { tool, server, subject } = callOf(step.label, named);
  const action = server ? "other" : actionOf(step, tool, named !== null);
  const paths = (Array.isArray(given.locations) ? given.locations : []).flatMap(
    (place) =>
      isJsonObject(place) && typeof place.path === "string" ? [place.path] : [],
  );
  const others = new Set(paths).size - 1;
  const kind = text("resource_kind");
  const key = text("resource_key");
  return {
    action,
    tool,
    server,
    subject: isMisread(step.label, action) ? step.label.trim() : subject,
    purpose: text("description"),
    command: text("command_preview", "command"),
    path: text("path") ?? paths[0] ?? null,
    morePaths: Math.max(0, others),
    file: text("file_id"),
    artifact: text("artifact_id"),
    version: count("version"),
    range: wordsOf(given.range)[0] ?? null,
    query: text("query"),
    url: text("url"),
    resource: key && [kind, key].filter(Boolean).join(" "),
    run: text("target_run_id"),
    agent: text("agent_id"),
    name: text("name"),
    notes: count("note_count"),
    exitCode: count("exit_code"),
    added: count("added_lines"),
    removed: count("removed_lines"),
    hasContent: payload.has_content === true,
  };
};

/**
 * A tool's own name says it best, then its kind. The first word of a title
 * comes last, because the title of a command can begin with `grep`.
 */
const actionOf = (
  { kind, payload }: Step,
  tool: string,
  isNamed: boolean,
): Action => {
  if (kind === "plan_update") return "plan";
  if (kind === "notice_delivered") return "notice";
  const name = tool.toLowerCase();
  if (isNamed && isTool(name)) return tools[name];
  const said = typeof payload.kind === "string" ? payload.kind : "";
  if (Object.hasOwn(actionOfKind, said)) return actionOfKind[said];
  if (isTool(name)) return tools[name];
  return kind === "source_read" ? "read" : "other";
};
/** Whether a title begins with a tool that it is not about. */
const isMisread = (label: string, action: Action): boolean => {
  const word = label.trim().split(/\s/, 1)[0].toLowerCase();
  return action !== "other" && isTool(word) && tools[word] !== action;
};
const isTool = (name: string): name is keyof typeof tools =>
  Object.hasOwn(tools, name);

const ofServer = /^mcp__(.+?)__(.+)$/;
/** Aidash's own tools reach an External Agent through an MCP server as well. */
const own =
  /^(?:Run )?(?:mcp[_.:/]*)?(?:aidash_coordination[\s_.:/]+|aidash(?:__|[\s.:/]+))/i;

/** Older rows have a title such as `Read a.md` in place of the tool's name. */
const callOf = (
  label: string,
  named: string | null,
): Pick<StepFacts, "tool" | "server" | "subject"> => {
  const title = label.trim();
  const bare = title.replace(own, "");
  const [word] = bare.split(/\s/, 1);
  const leads =
    isTool(word.toLowerCase()) || ofServer.test(word) || word === named;
  // Nobody knows a tool of ours by this name, so its title stays whole.
  const tool = named?.replace(own, "") ?? (leads ? word : title);
  const [, server = null, name = tool] = ofServer.exec(tool) ?? [];
  const rest = leads ? bare.slice(word.length) : title;
  return { tool: name, server, subject: unquoted(rest) || null };
};
const unquoted = (text: string): string => {
  return text
    .trim()
    .replace(/^(["'`“「])(.*)["'`”」]$/s, "$2")
    .trim();
};

/**
 * What tells one look from another; `null` for a step that is more than a
 * look, or that did not get what it wanted.
 */
export const lookKey = (step: Step): string | null => {
  const facts = factsOf(step);
  if (!looks.has(facts.action) || (step.status && wentBadly(step.status)))
    return null;
  return JSON.stringify([step.kind, { ...facts, hasContent: false }]);
};

/** Ids of the protocol, which tell people nothing, and what the line says. */
const told = new Set([
  "tool_call_id",
  "toolCallId",
  "tool_name",
  "kind",
  "description",
  "command_preview",
  "path",
  "exit_code",
  "added_lines",
  "removed_lines",
  "note_count",
  "has_more",
  "query",
  "file_id",
  "artifact_id",
  "version",
  "target_run_id",
  "agent_id",
  "resource_key",
  "resource_kind",
  "has_content",
  "notice_id",
  "peer_wait",
  "resolved_at",
  "message_id",
]);
const results = new Set(["result", "output", "response", "error"]);

/** What a tool got and gave back, as far as its row holds more than its line. */
export const payloadOf = ({
  payload,
}: Pick<Step, "payload">): {
  input: JsonObject | null;
  output: JsonObject | null;
} => {
  const pick = (test: (key: string, value: Json) => boolean) => {
    const found = Object.entries(payload).filter(
      ([key, value]) => !told.has(key) && test(key, value),
    );
    return found.length > 0 ? Object.fromEntries(found) : null;
  };
  return {
    input: pick(
      (key, value) =>
        !results.has(key) &&
        // The line names the first file already.
        !(key === "locations" && Array.isArray(value) && value.length < 2),
    ),
    output: pick((key) => results.has(key)),
  };
};

/** Whether a step has more to show than its line. What was remembered stays out. */
export const opensUp = (step: Step): boolean => {
  const { action, hasContent } = factsOf(step);
  if (action === "memory") return false;
  if (action === "notice") return hasContent;
  const { input, output } = payloadOf(step);
  return hasContent || input !== null || output !== null;
};

/** What a step was about, the most telling first. */
const targets = [
  "tool",
  "name",
  "command",
  "path",
  "file",
  "query",
  "resource_key",
  "range",
  "arguments",
  "locations",
  "entries",
];
/** The same in a few words that its title does not have yet. */
export const targetOf = ({
  label,
  payload,
}: Pick<Step, "label" | "payload">): string => {
  const asked = Object.entries(payload).filter(([key]) => !results.has(key));
  return [...new Set(wordsOf(Object.fromEntries(asked)))]
    .filter((word) => !label.includes(word))
    .join(" · ");
};

const objectOf = (value: Json | undefined): JsonObject => {
  const inside = typeof value === "string" ? parseJson(value) : value;
  return isJsonObject(inside) ? inside : {};
};
const wordsOf = (value: Json | undefined): string[] => {
  if (typeof value === "string") {
    const inside = parseJson(value);
    if (isJsonObject(inside)) return wordsOf(inside);
    return value.trim() ? [value.trim().replace(/\s+/g, " ")] : [];
  }
  if (typeof value === "number") return [String(value)];
  if (Array.isArray(value)) {
    // Of a plan, what is being worked on.
    const current = value.filter(
      (entry) => isJsonObject(entry) && entry.status === "in_progress",
    );
    return (current.length > 0 ? current : value).slice(0, 3).flatMap(wordsOf);
  }
  if (!isJsonObject(value)) return [];
  if (typeof value.from === "number" && typeof value.through === "number")
    return [
      [value.unit, `${value.from}–${value.through}`].filter(Boolean).join(" "),
    ];
  if (typeof value.content === "string") return wordsOf(value.content);
  return targets.flatMap((key) => wordsOf(value[key]));
};
