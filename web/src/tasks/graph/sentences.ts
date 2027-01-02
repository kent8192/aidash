import type { Locale } from "../../ui.tsx";
import {
  factsOf,
  targetOf,
  type Action,
  type StepFacts,
} from "./step-facts.ts";
import { wentBadly, type Step } from "./turns.ts";

/** What is known by a name; `null` for an id that nobody has a name for. */
export type Names = Record<
  "artifact" | "file" | "run" | "agent",
  (id: string) => string | null
>;
/**
 * How much a step matters to someone who reads along: what changes something,
 * what only looks at it, and what nobody here knows.
 */
export type Weight = "main" | "context" | "fallback";
export type Sentence = { text: string; weight: Weight; failed: boolean };

/** The same thing, over and going on. */
type Said = { done: string; doing: string };
type Phrase = (object: string | null) => Said;

/** `Ran cargo test` */
const en =
  (done: string, doing: string, nothing: string): Phrase =>
  (object) => ({
    done: `${done} ${object ?? nothing}`,
    doing: `${doing} ${object ?? nothing}`,
  });
/** `cargo test を実行した` */
const ja =
  (done: string, doing: string, nothing: string): Phrase =>
  (object) => ({
    done: joined(object ?? nothing, done),
    doing: joined(object ?? nothing, doing),
  });
/** Japanese leaves a gap after a word in Latin letters. */
const joined = (object: string, rest: string): string => {
  return /[\u0021-\u024f”…−–]$/.test(object)
    ? `${object} ${rest}`
    : object + rest;
};

type Entry = { weight: Weight } & Record<Locale, Phrase>;
const main = (english: Phrase, japanese: Phrase): Entry => ({
  weight: "main",
  "en-US": english,
  "ja-JP": japanese,
});
const context = (english: Phrase, japanese: Phrase): Entry => ({
  ...main(english, japanese),
  weight: "context",
});

/** Those that are put together below have more to say than one object. */
const phrases: Record<
  Exclude<Action, "command" | "memory" | "plan" | "hidden" | "other">,
  Entry
> = {
  code: main(
    en("Ran", "Running", "Python code"),
    ja("を実行した", "を実行中", "Python コード"),
  ),
  script: main(
    en("Ran", "Running", "a Workspace Script"),
    ja("を実行した", "を実行中", "ワークスペースのスクリプト"),
  ),
  edit: main(
    en("Edited", "Editing", "a file"),
    ja("を編集した", "を編集中", "ファイル"),
  ),
  write: main(
    en("Wrote", "Writing", "a file"),
    ja("を書き込んだ", "を書き込み中", "ファイル"),
  ),
  remove: main(
    en("Deleted", "Deleting", "a file"),
    ja("を削除した", "を削除中", "ファイル"),
  ),
  copy: main(
    en("Copied", "Copying", "a file"),
    ja("をコピーした", "をコピー中", "ファイル"),
  ),
  move: main(
    en("Moved", "Moving", "a file"),
    ja("を移動した", "を移動中", "ファイル"),
  ),
  claim: main(
    en("Claimed", "Claiming", "a piece of work"),
    ja("の作業ロックを取得した", "の作業ロックを取得中", "作業"),
  ),
  renew: main(
    en("Renewed the claim on", "Renewing the claim on", "its work"),
    ja("の作業ロックを延長した", "の作業ロックを延長中", "作業"),
  ),
  release: main(
    en("Released", "Releasing", "a piece of work"),
    ja("の作業ロックを解放した", "の作業ロックを解放中", "作業"),
  ),
  publish: main(
    en("Published", "Publishing", "an Artifact"),
    ja("を公開した", "を公開中", "成果物"),
  ),
  submit: main(
    en("Submitted", "Submitting", "an answer for review"),
    ja("を提出した", "を提出中", "完了候補"),
  ),
  invite: main(
    en("Asked for help from", "Asking for help from", "another Agent"),
    ja("に協力を依頼した", "に協力を依頼中", "ほかのエージェント"),
  ),
  specialist: main(
    en("Created", "Creating", "a task-local Agent"),
    ja("を作成した", "を作成中", "タスク専用エージェント"),
  ),
  ask: main(
    en("Asked", "Asking", "the Requester a question"),
    ja("に質問した", "に質問中", "依頼者"),
  ),
  goal: main(
    en("Proposed", "Proposing", "a revision of the Goal"),
    ja("を提案した", "を提案中", "ゴールの改訂"),
  ),
  post: main(
    en("Posted a message to", "Posting a message to", "the Task"),
    ja("にメッセージを投稿した", "にメッセージを投稿中", "タスク"),
  ),
  peer_wait: main(
    en("Requested", "Requesting", "a Peer Wait"),
    ja("を要求した", "を要求中", "他の参加者の待機"),
  ),
  participants: context(
    en("Checked", "Checking", "the Participant list"),
    ja("を確認した", "を確認中", "参加者一覧"),
  ),
  wait: main(
    en("Started to wait for", "Starting to wait for", "an event"),
    ja("の待機を始めた", "の待機を開始中", "イベント"),
  ),
  leave: main(
    en("Left", "Leaving", "the Task"),
    ja("から離脱した", "から離脱中", "タスク"),
  ),
  connect: main(
    en("Asked for", "Asking for", "a Connection"),
    ja("の設定を依頼した", "の設定を依頼中", "接続"),
  ),
  call: main(
    en("Called", "Calling", "an outside service"),
    ja("を呼び出した", "を呼び出し中", "外部サービス"),
  ),
  duty_draft: main(
    en("Drafted", "Drafting", "a Duty"),
    ja("を下書きした", "を下書き中", "定期タスク"),
  ),
  duty_update: main(
    en("Updated", "Updating", "a Duty"),
    ja("を更新した", "を更新中", "定期タスク"),
  ),
  plugin: main(
    en("Checked", "Checking", "a Plugin"),
    ja("を検査した", "を検査中", "プラグイン"),
  ),
  preview: main(
    en("Started", "Starting", "a live preview"),
    ja("を開始した", "を開始中", "ライブプレビュー"),
  ),
  read: context(
    en("Read", "Reading", "a file"),
    ja("を読んだ", "を読み込み中", "ファイル"),
  ),
  import: context(
    en("Imported", "Importing", "a file"),
    ja("を取り込んだ", "を取り込み中", "ファイル"),
  ),
  messages: context(
    en("Read", "Reading", "the messages of the Task"),
    ja("を読んだ", "を読み込み中", "タスクのメッセージ"),
  ),
  message_search: context(
    en("Searched", "Searching", "the messages of the Task"),
    ja("を検索した", "を検索中", "タスクのメッセージ"),
  ),
  files: context(
    en("Searched", "Searching", "the shared files"),
    ja("を検索した", "を検索中", "共有ファイル"),
  ),
  search: context(
    en("Searched", "Searching", "the files"),
    ja("を検索した", "を検索中", "ファイル"),
  ),
  web_search: context(
    en("Searched", "Searching", "the web"),
    ja("を検索した", "を検索中", "ウェブ"),
  ),
  fetch: context(
    en("Fetched", "Fetching", "a web page"),
    ja("を取得した", "を取得中", "ウェブページ"),
  ),
  agents: context(
    en("Looked up", "Looking up", "the available Agents"),
    ja("を確認した", "を確認中", "利用できるエージェント"),
  ),
  duties: context(
    en("Looked up", "Looking up", "the Duties"),
    ja("を確認した", "を確認中", "定期タスク"),
  ),
  notice: context(
    en("Received", "Receiving", "a notice"),
    ja("を受け取った", "を受け取り中", "通知"),
  ),
};

type Parts = {
  command: Record<"unrecorded" | "unnamed", Said>;
  memory: (count: number | null) => Said;
  /** With what the Run works on now, if the plan says so. */
  plan: (current: string) => Said;
  hidden: Said;
  other: (tool: string, server: string | null, about: string) => Said;
  /** What a purpose that an Agent wrote down becomes once it is a sentence. */
  purpose: (purpose: string) => Said;
  ran: Phrase;
  /** Where something was looked for, and what. */
  found: (place: string | null, query: string) => string;
  places: Record<"message_search" | "files" | "web_search", string>;
  more: (path: string, others: number) => string;
  part: (object: string, range: string) => string;
  lines: (counts: string) => string;
  times: (count: number) => string;
  outcome: (what: string) => string;
  outcomes: Record<Outcome, string>;
  exit: (code: number) => string;
  notices: Record<string, string>;
};
/** `Run tests` becomes `Ran tests`; anything less plain is quoted. */
const purposeInEnglish = (purpose: string): Said => {
  const [, word, rest] = /^([a-z]+)( .+?)\.?$/i.exec(purpose) ?? [];
  const verb = word?.toLowerCase();
  if (
    verb &&
    Object.hasOwn(verbs, verb) &&
    // A second verb would keep its form.
    !/;|, | and | then /.test(rest)
  ) {
    const [done, doing] = verbs[verb];
    return { done: done + rest, doing: doing + rest };
  }
  return { done: `Ran “${purpose}”`, doing: `Running “${purpose}”` };
};

/** `テストを実行する` and `テストを実行` become `テストを実行した`. */
const purposeInJapanese = (purpose: string): Said => {
  const plain = purpose.replace(/[。.]+$/, "");
  const stem = plain.replace(/(?:しました|します|した|する|中)$/, "");
  const isNoun = /[\p{sc=Han}\p{sc=Katakana}ー]$/u.test(stem);
  if (isNoun && (stem !== plain || /[をにへ]/.test(stem)))
    return { done: `${stem}した`, doing: `${stem}中` };
  // Another kind of verb, or language, stays as the Agent wrote it.
  const isPhrase =
    /\p{sc=Hiragana}$/u.test(plain) ||
    !/[\p{sc=Han}\p{sc=Katakana}\p{sc=Hiragana}]/u.test(plain);
  const object = isPhrase ? `「${plain}」` : plain;
  return {
    done: joined(object, "を実行した"),
    doing: joined(object, "を実行中"),
  };
};

const parts: Record<Locale, Parts> = {
  "en-US": {
    command: {
      unrecorded: {
        done: "Ran command (not recorded)",
        doing: "Running a command",
      },
      unnamed: { done: "Ran a command", doing: "Running a command" },
    },
    memory: (count) => ({
      done:
        count === null
          ? "Looked up Memory notes"
          : `Looked up ${count} Memory ${count === 1 ? "note" : "notes"}`,
      doing: "Looking up Memory notes",
    }),
    plan: (current) => ({
      done: `Updated the plan${current && `: ${current}`}`,
      doing: "Updating the plan",
    }),
    hidden: {
      done: "Used a tool (details withheld)",
      doing: "Using a tool (details withheld)",
    },
    other: (tool, server, about) => {
      const what = `${tool}${server ? ` on ${server}` : ""}${about && `: ${about}`}`;
      return { done: `Used ${what}`, doing: `Using ${what}` };
    },
    purpose: purposeInEnglish,
    ran: en("Ran", "Running", "a command"),
    found: (place, query) =>
      place ? `${place} for “${query}”` : `for “${query}”`,
    places: {
      message_search: "the messages of the Task",
      files: "the shared files",
      web_search: "the web",
    },
    more: (path, others) => `${path} and ${others} more`,
    part: (object, range) => `${object} (${range})`,
    lines: (counts) => ` (${counts})`,
    times: (count) => ` ×${count}`,
    outcome: (what) => `: ${what}`,
    outcomes: {
      failed: "failed",
      rejected: "rejected",
      cancelled: "cancelled",
      timed_out: "timed out",
      unknown: "outcome unknown",
    },
    exit: (code) => ` (exit code ${code})`,
    notices: {
      mention: "a message for it",
      question: "a question",
      broadcast: "a Task announcement",
      stall_warning: "a warning that it made no progress",
      goal_revised: "the revised Goal",
      interrupt: "an interruption",
    },
  },
  "ja-JP": {
    command: {
      unrecorded: {
        done: "コマンドを実行した（記録なし）",
        doing: "コマンドを実行中",
      },
      unnamed: { done: "コマンドを実行した", doing: "コマンドを実行中" },
    },
    memory: (count) => ({
      done:
        count === null ? "メモリを参照した" : `${count}件のメモリを参照した`,
      doing: "メモリを参照中",
    }),
    plan: (current) => ({
      done: `計画を更新した${current && `：${current}`}`,
      doing: "計画を更新中",
    }),
    hidden: {
      done: "ツールを使った（内容は非公開）",
      doing: "ツールを使用中（内容は非公開）",
    },
    other: (tool, server, about) => {
      const what = `${server ? `${server} の ` : ""}${tool}${about && `（${about}）`}`;
      return {
        done: joined(what, "を使った"),
        doing: joined(what, "を使用中"),
      };
    },
    purpose: purposeInJapanese,
    ran: ja("を実行した", "を実行中", "コマンド"),
    found: (place, query) =>
      place ? joined(place, `で「${query}」`) : `「${query}」`,
    places: {
      message_search: "タスクのメッセージ",
      files: "共有ファイル",
      web_search: "ウェブ",
    },
    more: (path, others) => `${path} ほか${others}件`,
    part: (object, range) => `${object}（${range}）`,
    lines: (counts) => `（${counts}）`,
    times: (count) => `（${count}回）`,
    outcome: (what) => `：${what}`,
    outcomes: {
      failed: "失敗",
      rejected: "却下",
      cancelled: "キャンセル",
      timed_out: "タイムアウト",
      unknown: "結果不明",
    },
    exit: (code) => `（終了コード ${code}）`,
    notices: {
      mention: "自分宛てのメッセージ",
      question: "質問",
      broadcast: "タスク全体への連絡",
      stall_warning: "進捗停滞の警告",
      goal_revised: "ゴールの改訂",
      interrupt: "中断の指示",
    },
  },
};

/** How the purposes begin that Agents write down most, with both its forms. */
const verbs: Record<string, [done: string, doing: string]> = {
  add: ["Added", "Adding"],
  apply: ["Applied", "Applying"],
  build: ["Built", "Building"],
  check: ["Checked", "Checking"],
  clean: ["Cleaned", "Cleaning"],
  clone: ["Cloned", "Cloning"],
  commit: ["Committed", "Committing"],
  compare: ["Compared", "Comparing"],
  compile: ["Compiled", "Compiling"],
  convert: ["Converted", "Converting"],
  copy: ["Copied", "Copying"],
  count: ["Counted", "Counting"],
  create: ["Created", "Creating"],
  delete: ["Deleted", "Deleting"],
  download: ["Downloaded", "Downloading"],
  execute: ["Executed", "Executing"],
  extract: ["Extracted", "Extracting"],
  fetch: ["Fetched", "Fetching"],
  find: ["Found", "Finding"],
  fix: ["Fixed", "Fixing"],
  format: ["Formatted", "Formatting"],
  generate: ["Generated", "Generating"],
  get: ["Got", "Getting"],
  inspect: ["Inspected", "Inspecting"],
  install: ["Installed", "Installing"],
  lint: ["Linted", "Linting"],
  list: ["Listed", "Listing"],
  look: ["Looked", "Looking"],
  make: ["Made", "Making"],
  move: ["Moved", "Moving"],
  open: ["Opened", "Opening"],
  print: ["Printed", "Printing"],
  read: ["Read", "Reading"],
  remove: ["Removed", "Removing"],
  render: ["Rendered", "Rendering"],
  restart: ["Restarted", "Restarting"],
  run: ["Ran", "Running"],
  search: ["Searched", "Searching"],
  see: ["Saw", "Seeing"],
  set: ["Set", "Setting"],
  show: ["Showed", "Showing"],
  start: ["Started", "Starting"],
  stop: ["Stopped", "Stopping"],
  test: ["Tested", "Testing"],
  update: ["Updated", "Updating"],
  validate: ["Validated", "Validating"],
  verify: ["Verified", "Verifying"],
  view: ["Viewed", "Viewing"],
  write: ["Wrote", "Writing"],
};

/** How a step ended, unless it simply went well. */
type Outcome = "failed" | "rejected" | "cancelled" | "timed_out" | "unknown";
const outcomeOf = (
  status: string | null,
  exitCode: number | null,
): Outcome | null => {
  if (status && wentBadly(status)) {
    if (/time/i.test(status)) return "timed_out";
    if (/cancel|abort/i.test(status)) return "cancelled";
    return /reject|refus|denied/i.test(status) ? "rejected" : "failed";
  }
  if (exitCode) return "failed";
  return status && /unknown/i.test(status) ? "unknown" : null;
};

/** One sentence that says what a step did, to what, and how it went. */
export const sentenceOf = (
  step: Step,
  {
    locale,
    names,
    active = false,
    times = 1,
  }: {
    locale: Locale;
    names: Names;
    /** Whether it still goes on. */
    active?: boolean;
    /** How often the same was done in a row. */
    times?: number;
  },
): Sentence => {
  const facts = factsOf(step);
  const words = parts[locale];
  const { said, weight } = saidOf(step, facts, names, locale);
  const outcome = active ? null : outcomeOf(step.status, facts.exitCode);
  if (active) return { text: said.doing, weight, failed: false };
  const counts = [
    facts.added !== null && `+${facts.added}`,
    facts.removed !== null && `−${facts.removed}`,
  ]
    .filter(Boolean)
    .join("/");
  return {
    text: [
      said.done,
      counts && words.lines(counts),
      times > 1 && words.times(times),
      outcome &&
        words.outcome(
          words.outcomes[outcome] +
            (facts.exitCode ? words.exit(facts.exitCode) : ""),
        ),
    ]
      .filter(Boolean)
      .join(""),
    weight,
    failed: outcome !== null && outcome !== "unknown",
  };
};

const saidOf = (
  step: Step,
  facts: StepFacts,
  names: Names,
  locale: Locale,
): { said: Said; weight: Weight } => {
  const words = parts[locale];
  const { action } = facts;
  switch (action) {
    case "command":
      return { said: commandOf(facts, words), weight: "main" };
    case "memory":
      return { said: words.memory(facts.notes), weight: "context" };
    case "plan": {
      const { payload } = step;
      return {
        said: words.plan(targetOf({ label: "", payload })),
        weight: "context",
      };
    }
    case "hidden":
      return { said: words.hidden, weight: "fallback" };
    case "other": {
      const { tool, server, subject } = facts;
      const about = targetOf({ label: tool, payload: step.payload });
      return {
        said: words.other(
          tool,
          server,
          about || (subject && subject !== tool ? subject : ""),
        ),
        weight: "fallback",
      };
    }
    default: {
      const { [locale]: phrase, weight } = phrases[action];
      return { said: phrase(objectOf(step, facts, names, words)), weight };
    }
  }
};

const commandOf = (facts: StepFacts, words: Parts): Said => {
  const { purpose, command, subject, hasContent } = facts;
  if (purpose) return words.purpose(purpose);
  const line = command ?? subject;
  if (line) return words.ran(line);
  return hasContent ? words.command.unnamed : words.command.unrecorded;
};

/** What it was done to, by its name; never by an id that tells nothing. */
const objectOf = (
  step: Step,
  facts: StepFacts,
  names: Names,
  words: Parts,
): string | null => {
  const { action, subject, version, query, name } = facts;
  const named = (id: string | null, nameOf: (id: string) => string | null) =>
    id && nameOf(id);
  const artifact = () => {
    const known = named(facts.artifact, names.artifact) ?? name;
    return known && version !== null ? `${known} v${version}` : known;
  };
  const file = () => {
    const { path, morePaths, range } = facts;
    const known =
      path ?? artifact() ?? named(facts.file, names.file) ?? subject;
    if (!known) return null;
    const all = morePaths > 0 ? words.more(known, morePaths) : known;
    return range ? words.part(all, range) : all;
  };
  switch (action) {
    case "edit":
    case "write":
    case "remove":
    case "copy":
    case "move":
    case "read":
    case "import":
      return file();
    case "publish":
      return artifact() ?? facts.path ?? subject;
    case "plugin":
      return artifact();
    case "claim":
    case "renew":
    case "release":
      return facts.resource ?? subject;
    case "invite":
      return named(facts.run, names.run) ?? named(facts.agent, names.agent);
    case "specialist":
      return name ?? named(facts.agent, names.agent);
    case "post":
      return named(facts.run, names.run);
    case "search": {
      const asked = query ?? subject;
      return asked ? words.found(facts.path, asked) : facts.path;
    }
    case "message_search":
    case "files":
    case "web_search": {
      const asked = query ?? subject;
      return asked && words.found(words.places[action], asked);
    }
    case "fetch":
      return facts.url ?? subject;
    case "connect":
    case "script":
      return name;
    case "call":
      return name ?? subject;
    case "notice":
      return words.notices[step.label] ?? null;
    default:
      return null;
  }
};
