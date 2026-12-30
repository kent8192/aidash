import type { RegistryKind } from "../api/queries.ts";
import type {
  AgentEngine,
  ConfiguratorDiff,
  ConfiguratorDiffField,
  ConfiguratorEngineOption,
  ConfiguratorMessage,
  ConfiguratorSession,
  ConfiguratorStatus,
  Json,
} from "../api/types.ts";
import { formatCredits } from "../format.ts";
import { isJsonObject } from "../json.ts";
import type { Locale } from "../ui.tsx";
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
  "budget",
] as const;
export type Command = (typeof commands)[number];

/** The commands that go on from what was typed; none once a space follows. */
export function matchingCommands(prompt: string): Command[] {
  const typed = /^\/([a-z]*)$/i.exec(prompt)?.[1];
  if (typed === undefined) return [];
  return commands.filter((command) => command.startsWith(typed.toLowerCase()));
}
/** The command a prompt starts with. */
export function commandOf(prompt: string): Command | undefined {
  const typed = /^\/([a-z]+)(?=\s|$)/i.exec(prompt)?.[1]?.toLowerCase();
  return commands.find((command) => command === typed);
}

/** Tells engines apart in a list of options: equal engines, equal keys. */
export function engineKey(engine: AgentEngine): string {
  return JSON.stringify(
    engine.kind === "internal_model"
      ? [engine.model_id]
      : [engine.harness, engine.model, engine.connection_id],
  );
}
/** The engine a session goes on with; one that is gone gives way. */
export function currentEngine(
  status: ConfiguratorStatus,
  wanted: AgentEngine | null | undefined,
): ConfiguratorEngineOption | null {
  const key = wanted && engineKey(wanted);
  return (
    status.available_engines.find(({ engine }) => engineKey(engine) === key) ??
    status.default_engine
  );
}

export function orderSessions(
  sessions: readonly ConfiguratorSession[],
): ConfiguratorSession[] {
  return [...sessions].sort((a, b) => b.updated_at.localeCompare(a.updated_at));
}
/** The newest place in a session; a new prompt gets a later one. */
export function lastSequence(messages: readonly ConfiguratorMessage[]): number {
  return Math.max(-1, ...messages.map(({ sequence }) => sequence));
}
/** Whether the server has the prompt that was sent after `sequence`. */
export function hasPromptAfter(
  messages: readonly ConfiguratorMessage[],
  sequence: number,
): boolean {
  return messages.some(
    (message) =>
      message.author_kind === "person" && message.sequence > sequence,
  );
}
/** A turn that runs longer than this was lost, not slow. */
const TURN_MS = 15 * 60_000;
/**
 * Since when the newest prompt has waited for an answer, or `null`. This also
 * finds the turn of another window, or of this one before it was reloaded.
 */
export function waitingSince(
  messages: readonly ConfiguratorMessage[],
  now: number,
): number | null {
  const last = messages.at(-1);
  if (last?.author_kind !== "person") return null;
  const asked = Date.parse(last.created_at);
  return now - asked < TURN_MS ? asked : null;
}

/** What each call changed, and the changes that belong to none of them. */
export function changesByCall({
  tool_calls,
  diffs,
}: Pick<ShownMessage, "tool_calls" | "diffs">): {
  calls: { call: ShownCall; diffs: ConfiguratorDiff[] }[];
  others: ConfiguratorDiff[];
} {
  return {
    calls: tool_calls.map((call) => ({
      call,
      diffs: diffs.filter(({ tool_call_id }) => tool_call_id === call.id),
    })),
    others: diffs.filter(
      ({ tool_call_id }) => !tool_calls.some(({ id }) => id === tool_call_id),
    ),
  };
}

const telling = ["name", "label", "slug", "title", "kind", "role", "plugin_id"];
/** The argument that tells one call of a tool from the next. */
export function mainArgument(call: ShownCall): string | null {
  for (const name of telling) {
    const value = call.arguments[name];
    if (typeof value === "string" && value.trim()) return value.trim();
  }
  return null;
}
/** A tool's answer in one line: its own words, or how much it found. */
export function resultLine(
  result: Json,
): { text: string } | { count: number } | null {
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
}

/** The part of the Registry that shows such an item, if one does. */
export function registryKindOf(
  target: ConfiguratorDiff["target_kind"],
): RegistryKind | null {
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
    case "workspace":
    case "budget":
    case "invitation":
      return null;
  }
}

export type DiffLine =
  | { kind: "same" | "removed" | "added"; text: string }
  /** Lines that did not change, too far from a change to help. */
  | { kind: "skipped"; count: number };
const CONTEXT = 2;
/** Above this many pairs of lines a comparison would block the page. */
const MAX_PAIRS = 1_000_000;

function changedLines(before: string[], after: string[]): DiffLine[] {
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
}
/**
 * How a field changed, line by line, with a little of what surrounds it. A
 * side that is `null` has no lines at all.
 */
export function diffLines(
  before: string | null,
  after: string | null,
): DiffLine[] {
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
}

const NANOCREDITS = "_nanocredits";
/** A changed field as people read it: amounts are credits. */
export function readableField(
  change: ConfiguratorDiffField,
  locale: Locale,
): ConfiguratorDiffField {
  if (!change.field.endsWith(NANOCREDITS)) return change;
  const credits = (value: string | null) =>
    value !== null && /^\d+$/.test(value)
      ? formatCredits(Number(value), locale)
      : value;
  return {
    field: change.field.slice(0, -NANOCREDITS.length),
    before: credits(change.before),
    after: credits(change.after),
  };
}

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
export function codeTokens(line: string): CodeToken[] {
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
}
/** Whether a changed field holds code rather than words for people. */
export function isCode(diff: ConfiguratorDiff, field: string): boolean {
  return (
    diff.target_kind === "script" &&
    ["source_code", "test_cases", "input_schema", "output_schema"].includes(
      field,
    )
  );
}
