import type {
  GoalRevision,
  Message,
  NewMessage,
  TaskDetail,
} from "../api/types.ts";

/**
 * Whom a Message should reach. Runs hear of Board entries at their next turn;
 * a Run that is named or answered gets a notice of its own. Anything else
 * stays in the history until somebody looks.
 */
export type Audience =
  | { to: "everyone" }
  | { to: "question" }
  | { to: "run"; run: string }
  | { to: "author"; message: string };
export const composeMessage = (
  text: string,
  audience: Audience,
): NewMessage => {
  const body = text.trim();
  switch (audience.to) {
    case "everyone":
      return { body, board_kind: "announcement" };
    case "question":
      return { body, board_kind: "question" };
    case "run":
      return { body: `@${audience.run} ${body}` };
    case "author":
      return { body, reply_to_id: audience.message };
  }
};

const ID = "[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}";
const mentionedId = new RegExp(`@(${ID})`, "gi");

/** A Message in pieces: its own words, and the names it mentions. */
export type BodyPart = { text: string } | { mention: string };
/** An id that `nameOf` does not know stays a part of the words. */
export const bodyParts = (
  body: string,
  nameOf: (id: string) => string | null,
): BodyPart[] => {
  const parts: BodyPart[] = [];
  let from = 0;
  for (const { 0: written, 1: id, index } of body.matchAll(mentionedId)) {
    const mention = nameOf(id.toLowerCase());
    if (mention === null) continue;
    if (index > from) parts.push({ text: body.slice(from, index) });
    parts.push({ mention });
    from = index + written.length;
  }
  if (from < body.length) parts.push({ text: body.slice(from) });
  return parts;
};
/** Writes `@<id>` as the name of the Run or person it stands for. */
export const showMentions = (
  body: string,
  nameOf: (id: string) => string | null,
): string => {
  return bodyParts(body, nameOf)
    .map((part) => ("text" in part ? part.text : `@${part.mention}`))
    .join("");
};

/** What is left in the box once `sent` is away: what came after it. */
export const unsent = (draft: string, sent: string): string => {
  return draft.startsWith(sent) ? draft.slice(sent.length) : draft;
};

// A Japanese IME can leave the wide form of the sign.
const SIGN = "[@＠]";
const BEFORE_SIGN = "[\\s([「（、,]";
const signs = new RegExp(SIGN);
const beforeSign = new RegExp(BEFORE_SIGN);
/** Longer text after a sign is prose, not a name on its way. */
const QUERY_MAX = 40;

export type MentionQuery = { start: number; end: number; query: string };
/**
 * The name being typed at the caret. It can hold spaces, as names do; whether
 * it still leads to anyone is for `mentionCandidates` to say.
 */
export const activeMentionQuery = (
  text: string,
  caret: number,
): MentionQuery | null => {
  const first = Math.max(0, caret - QUERY_MAX - 1);
  for (let start = caret - 1; start >= first; start -= 1) {
    if (text[start] === "\n") return null;
    if (!signs.test(text[start])) continue;
    if (start > 0 && !beforeSign.test(text[start - 1])) continue;
    const query = text.slice(start + 1, caret);
    return /^\s/.test(query) ? null : { start, end: caret, query };
  }
  return null;
};

export type NamedRun = { id: string; name: string };
/** What `@` can stand for besides a Run, in each language. */
const handles = {
  question: ["question", "質問"],
  everyone: ["everyone", "全員"],
} as const;
type Handle = keyof typeof handles;
export type MentionCandidate =
  | (NamedRun & { kind: "run"; active: boolean })
  | { kind: Handle; name: string };

const folded = (text: string) => text.normalize("NFKC").toLowerCase();

/**
 * Whom `query` can still mean: names that begin with it first, and of those
 * the Runs that work, then all Runs at once, then the Runs that ended.
 */
export const mentionCandidates = (
  query: string,
  runs: readonly (NamedRun & { active: boolean })[],
  /** What to write for each handle; a reply has its reader already. */
  special: Record<Handle, string> | null,
): MentionCandidate[] => {
  const wanted = folded(query);
  const run = (active: boolean) =>
    runs
      .filter((candidate) => candidate.active === active)
      .map((candidate) => ({ ...candidate, kind: "run" as const }));
  const all: MentionCandidate[] = [
    ...run(true),
    ...(special
      ? (["question", "everyone"] as const).map((kind) => ({
          kind,
          name: special[kind],
        }))
      : []),
    ...run(false),
  ];
  const place = (candidate: MentionCandidate) => {
    const names =
      candidate.kind === "run"
        ? [candidate.name]
        : [candidate.name, ...handles[candidate.kind]];
    const at = names
      .map((name) => folded(name).indexOf(wanted))
      .filter((index) => index >= 0);
    return at.length > 0 ? Math.min(1, ...at) : null;
  };
  return [0, 1].flatMap((wantedPlace) =>
    all.filter((candidate) => place(candidate) === wantedPlace),
  );
};

/** Puts the whole name where it was being typed, and the caret after it. */
export const completeMention = (
  text: string,
  { start, end }: MentionQuery,
  name: string,
): { text: string; caret: number } => {
  const head = `${text.slice(0, start)}@${name} `;
  return { text: head + text.slice(end).replace(/^ /, ""), caret: head.length };
};

const directive = (kind: Handle) =>
  new RegExp(
    `(^|${BEFORE_SIGN})${SIGN}(?:${handles[kind].join("|")})(?:[^\\S\\n]+|(?=\\n)|$)`,
    "giu",
  );
const directives = {
  question: directive("question"),
  everyone: directive("everyone"),
};
/** Takes `@question` or `@everyone` out of a text, in either language. */
export const withoutHandle = (text: string, kind: Handle): string => {
  return text.replace(directives[kind], "$1");
};

/** Writes `@<name>` of a Run as `@<id>`, which is what a Run hears. */
const encodeRuns = (text: string, runs: readonly NamedRun[]): string => {
  if (runs.length === 0) return text;
  const names = runs
    .map(({ name }) => name)
    .sort((left, right) => right.length - left.length)
    .map((name) => name.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"));
  // An id that is there already goes first, so that no name matches inside
  // it. An address such as `ren@critic.example` mentions nobody.
  const written = new RegExp(
    `(?<![A-Za-z0-9])${SIGN}(?:(${ID})|(${names.join("|")})(?=$|[\\s\\p{P}\\p{S}]))`,
    "giu",
  );
  return text.replace(written, (whole, id?: string, name?: string) => {
    if (id || !name) return whole;
    const run =
      runs.find((candidate) => candidate.name === name) ??
      runs.find((candidate) => folded(candidate.name) === folded(name));
    return run ? `@${run.id}` : whole;
  });
};

/** A Message as its author typed it, in the form that the server reads. */
export const encodeConversationMessage = (
  raw: string,
  runs: readonly NamedRun[],
  { replyTo, asQuestion = false }: { replyTo?: Message; asQuestion?: boolean },
): NewMessage => {
  const named = encodeRuns(raw, runs);
  const unasked = withoutHandle(named, "question");
  const body = withoutHandle(unasked, "everyone");
  if (replyTo)
    return composeMessage(body, { to: "author", message: replyTo.id });
  if (asQuestion || unasked !== named)
    return composeMessage(body, { to: "question" });
  const mentionsRun = [...body.matchAll(mentionedId)].some(([, id]) =>
    runs.some((run) => run.id === id.toLowerCase()),
  );
  return mentionsRun && body === unasked
    ? { body: body.trim() }
    : composeMessage(body, { to: "everyone" });
};

/** What was said between people and one Run, in the order it was said. */
export const threadWith = (
  run: string,
  messages: readonly Message[],
): Message[] => {
  const thread = new Set<string>();
  return messages.filter((message) => {
    const inside =
      (message.author_kind === "run" && message.author_id === run) ||
      message.body.toLowerCase().includes(`@${run}`) ||
      (message.reply_to_id !== null && thread.has(message.reply_to_id));
    if (inside) thread.add(message.id);
    return inside;
  });
};

/**
 * The request that began the Task, unless the conversation already carries it.
 * A Goal revision and the Message about it share their time.
 */
export const unpostedRequest = (
  task: TaskDetail,
  messages: Message[],
): GoalRevision | null => {
  const request = task.goals.find((goal) => goal.revision === 1);
  return request &&
    !messages.some(
      (message) =>
        message.board_kind === "goal_revised" &&
        message.created_at === request.created_at,
    )
    ? request
    : null;
};
