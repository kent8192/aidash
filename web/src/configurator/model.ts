import type { RegistryKind } from "../api/queries.ts";
import type {
  ConfiguratorDiff,
  ConfiguratorEngine,
  ConfiguratorMessage,
  ConfiguratorPayer,
  ConfiguratorSession,
  ConfiguratorSessionDetail,
  ConfiguratorStatus,
  Json,
} from "../api/types.ts";
import { isJsonObject } from "../json.ts";
import type { ShownCall, ShownMessage } from "./turn.ts";

export const PROMPT_MAX = 16_000;

/** What a prompt can start with, in the order the palette shows it. */
const commands = [
  "model",
  "skill",
  "agent",
  "plugin",
  "script",
  "connection",
  "workspace",
  "policy",
  "image",
] as const;
export type Command = (typeof commands)[number];

/** The commands that go on from what was typed; none once a space follows. */
export const matchingCommands = (prompt: string): Command[] => {
  const typed = /^\/([a-z]*)$/i.exec(prompt)?.[1];
  if (typed === undefined) return [];
  return commands.filter((command) => command.startsWith(typed.toLowerCase()));
};
/** The command a prompt starts with. */
export const commandOf = (prompt: string): Command | undefined => {
  const typed = /^\/([a-z]+)(?=\s|$)/i.exec(prompt)?.[1]?.toLowerCase();
  return commands.find((command) => command === typed);
};

/** Each is asked to pay before those after it. */
const payers = [
  "deployment",
  "tenant",
  "chatgpt_plan",
  "anthropic",
  "google",
  "openai",
  "openrouter",
] as const satisfies readonly ConfiguratorPayer[];
/** Whose logo stands for a payer, unless it is somebody's own choice of model. */
export const vendorOf = (payer: ConfiguratorPayer): string | null => {
  switch (payer) {
    case "deployment":
    case "tenant":
      return null;
    case "chatgpt_plan":
      return "openai";
    default:
      return payer;
  }
};
/**
 * What answers in a session. Each prompt asks the first payer again, but where
 * a later one was approved and answered last, the first most likely still
 * cannot pay.
 */
export const currentEngine = (
  { engine: first }: Pick<ConfiguratorStatus, "engine">,
  detail: ConfiguratorSessionDetail | undefined,
): ConfiguratorEngine | null => {
  const last = detail?.messages
    .map(({ engine }) => engine)
    .filter((engine) => engine !== null)
    .at(-1);
  return first &&
    last &&
    detail?.session.approved_payers.includes(last.payer) &&
    payers.indexOf(last.payer) > payers.indexOf(first.payer)
    ? last
    : first;
};

export const orderSessions = (
  sessions: readonly ConfiguratorSession[],
): ConfiguratorSession[] => {
  return [...sessions].sort((a, b) => b.updated_at.localeCompare(a.updated_at));
};
/** The newest place in a session; a new prompt gets a later one. */
export const lastSequence = (
  messages: readonly ConfiguratorMessage[],
): number => {
  return Math.max(-1, ...messages.map(({ sequence }) => sequence));
};
/**
 * Whether a person said it, so that an answer follows: a prompt, or the
 * approval of a payer, which the system writes down in their name.
 */
export const isAsked = ({
  author_kind,
  author_id,
}: Pick<ConfiguratorMessage, "author_kind" | "author_id">): boolean => {
  return (
    author_kind === "person" || (author_kind === "system" && author_id !== null)
  );
};
/** Whether the server has what was sent after `sequence`. */
export const hasPromptAfter = (
  messages: readonly ConfiguratorMessage[],
  sequence: number,
): boolean => {
  return messages.some(
    (message) => isAsked(message) && message.sequence > sequence,
  );
};
/** A turn that runs longer than this was lost, not slow. */
const TURN_MS = 15 * 60_000;
/**
 * Since when the newest prompt has waited for an answer, or `null`. This also
 * finds the turn of another window, or of this one before it was reloaded.
 */
export const waitingSince = (
  messages: readonly ConfiguratorMessage[],
  now: number,
): number | null => {
  const last = messages.at(-1);
  if (!last || !isAsked(last)) return null;
  const asked = Date.parse(last.created_at);
  return now - asked < TURN_MS ? asked : null;
};

/** What each call changed, and the changes that belong to none of them. */
export const changesByCall = ({
  tool_calls,
  diffs,
}: Pick<ShownMessage, "tool_calls" | "diffs">): {
  calls: { call: ShownCall; diffs: ConfiguratorDiff[] }[];
  others: ConfiguratorDiff[];
} => {
  return {
    calls: tool_calls.map((call) => ({
      call,
      diffs: diffs.filter(({ tool_call_id }) => tool_call_id === call.id),
    })),
    others: diffs.filter(
      ({ tool_call_id }) => !tool_calls.some(({ id }) => id === tool_call_id),
    ),
  };
};

const telling = [
  "name",
  "label",
  "slug",
  "title",
  "plugin",
  "kind",
  "role",
  "plugin_id",
];
/** The argument that tells one call of a tool from the next. */
export const mainArgument = (call: ShownCall): string | null => {
  for (const name of telling) {
    const value = call.arguments[name];
    if (typeof value === "string" && value.trim()) return value.trim();
  }
  return null;
};
/** A tool's answer in one line: its own words, or how much it found. */
export const resultLine = (
  result: Json,
): { text: string } | { count: number } | null => {
  if (typeof result === "string") {
    const text = result.trim().split("\n", 1)[0];
    return text ? { text } : null;
  }
  if (Array.isArray(result)) return { count: result.length };
  if (!isJsonObject(result)) return null;
  for (const name of ["message", "error", "summary"])
    if (typeof result[name] === "string") return resultLine(result[name]);
  const lists = Object.values(result).filter((value) => Array.isArray(value));
  return lists.length === 1 ? { count: lists[0].length } : null;
};

/** The part of the Registry that shows such an item, if one does. */
export const registryKindOf = (
  target: ConfiguratorDiff["target_kind"],
): RegistryKind | null => {
  switch (target) {
    case "model":
      return "models";
    case "skill":
      return "skills";
    case "agent":
      return "agents";
    case "plugin":
      return "plugins";
    case "script":
      return "scripts";
    case "connection":
      return "connections";
    case "image":
      return "images";
    case "workspace":
    case "invitation":
    case "dependency_policy":
    case "dependency_exception":
      return null;
  }
};

export type DiffLine =
  | { kind: "same" | "removed" | "added"; text: string }
  /** Lines that did not change, too far from a change to help. */
  | { kind: "skipped"; count: number };
const CONTEXT = 2;
/** Above this many pairs of lines a comparison would block the page. */
const MAX_PAIRS = 1_000_000;

const changedLines = (before: string[], after: string[]): DiffLine[] => {
  const removed = before.map((text) => ({ kind: "removed", text }) as const);
  const added = after.map((text) => ({ kind: "added", text }) as const);
  if (before.length * after.length > MAX_PAIRS) return [...removed, ...added];
  // `common[i][j]` lines are shared by the rest of both sides.
  const common = Array.from(
    { length: before.length + 1 },
    () => new Uint32Array(after.length + 1),
  );
  for (let i = before.length - 1; i >= 0; i -= 1)
    for (let j = after.length - 1; j >= 0; j -= 1)
      common[i][j] =
        before[i] === after[j]
          ? common[i + 1][j + 1] + 1
          : Math.max(common[i + 1][j], common[i][j + 1]);
  const lines: DiffLine[] = [];
  let i = 0;
  let j = 0;
  while (i < before.length && j < after.length)
    if (before[i] === after[j]) {
      lines.push({ kind: "same", text: before[i] });
      i += 1;
      j += 1;
    } else if (common[i + 1][j] >= common[i][j + 1]) lines.push(removed[i++]);
    else lines.push(added[j++]);
  return [...lines, ...removed.slice(i), ...added.slice(j)];
};
/**
 * How a field changed, line by line, with a little of what surrounds it. A
 * side that is `null` has no lines at all.
 */
export const diffLines = (
  before: string | null,
  after: string | null,
): DiffLine[] => {
  const old = before?.split("\n") ?? [];
  const now = after?.split("\n") ?? [];
  let start = 0;
  while (start < old.length && start < now.length && old[start] === now[start])
    start += 1;
  let end = 0;
  while (
    end < old.length - start &&
    end < now.length - start &&
    old[old.length - 1 - end] === now[now.length - 1 - end]
  )
    end += 1;
  const same = (text: string): DiffLine => ({ kind: "same", text });
  const lines = [
    ...old.slice(0, start).map(same),
    ...changedLines(
      old.slice(start, old.length - end),
      now.slice(start, now.length - end),
    ),
    ...old.slice(old.length - end).map(same),
  ];
  const near = (index: number) =>
    lines
      .slice(Math.max(0, index - CONTEXT), index + CONTEXT + 1)
      .some(({ kind }) => kind !== "same");
  const shown: DiffLine[] = [];
  lines.forEach((line, index) => {
    if (near(index)) {
      shown.push(line);
      return;
    }
    const last = shown.at(-1);
    if (last?.kind === "skipped") last.count += 1;
    else shown.push({ kind: "skipped", count: 1 });
  });
  return shown;
};

export type CodeToken = {
  kind: "plain" | "comment" | "string" | "keyword" | "number";
  text: string;
};
const KEYWORDS =
  "async|await|break|case|catch|class|const|continue|default|else|export|extends|false|finally|for|from|function|if|import|in|interface|let|new|null|of|return|satisfies|switch|throw|true|try|type|typeof|undefined|while";
const CODE = new RegExp(
  [
    "(?<comment>//.*$|/\\*.*?(?:\\*/|$)|^\\s*\\*.*$)",
    "(?<string>\"(?:\\\\.|[^\"\\\\])*\"?|'(?:\\\\.|[^'\\\\])*'?|`(?:\\\\.|[^`\\\\])*`?)",
    `(?<keyword>\\b(?:${KEYWORDS})\\b)`,
    "(?<number>\\b\\d[\\d_.]*\\b)",
  ].join("|"),
  "g",
);
/** One line of a Script or of JSON, split where its colour changes. */
export const codeTokens = (line: string): CodeToken[] => {
  const tokens: CodeToken[] = [];
  let end = 0;
  for (const match of line.matchAll(CODE)) {
    if (match.index > end)
      tokens.push({ kind: "plain", text: line.slice(end, match.index) });
    const { comment, string, keyword } = match.groups ?? {};
    tokens.push({
      kind:
        comment !== undefined
          ? "comment"
          : string !== undefined
            ? "string"
            : keyword !== undefined
              ? "keyword"
              : "number",
      text: match[0],
    });
    end = match.index + match[0].length;
  }
  if (end < line.length) tokens.push({ kind: "plain", text: line.slice(end) });
  return tokens;
};
/** Whether a changed field holds code rather than words for people. */
export const isCode = (diff: ConfiguratorDiff, field: string): boolean => {
  return (
    diff.target_kind === "script" &&
    ["source_code", "test_cases", "input_schema", "output_schema"].includes(
      field,
    )
  );
};
