import type { BoardEntryKind } from "../../api/types";
import { localized } from "../../ui";
import type { Crowd } from "./cast";
import type { TaskMoment } from "./moment";
import type { Landmark, Layer } from "./story";

export type GraphCopy = {
  graph: string;
  layers: Record<Layer, string>;
  layersLabel: string;
  zoomIn: string;
  zoomOut: string;
  fit: string;
  controls: string;
  live: string;
  backToLive: string;
  following: string;
  replay: string;
  ended: string;
  play: string;
  pause: string;
  previous: string;
  next: string;
  speed: string;
  ghosts: string;
  time: string;
  elapsed: (time: string) => string;
  landmarks: string;
  landmark: (kind: Landmark["kind"], number: number | null) => string;
  polling: string;
  // Lanes under the picture
  tracks: string;
  present: string;
  presentOf: (count: number, most: number) => string;
  people: string;
  claims: string;
  tokens: (count: string) => string;
  read: (bytes: string) => string;
  tokensHead: string;
  readHead: string;
  free: string;
  bars: Record<"active" | "done" | "refused" | "waiting", string>;
  barsLabel: string;
  waited: (time: string) => string;
  /** What the usual outcomes other than success are called. */
  results: Record<string, string>;
  // How things look at one moment
  task: Record<TaskMoment, string>;
  /** The same where there is only room for a few letters. */
  revision: (revision: number) => string;
  model: string;
  agent: string;
  acting: (tool: string) => string;
  stalled: string;
  between: string;
  claim: Record<"held" | "released" | "lapsed", string>;
  claimLeft: (time: string) => string;
  question: string;
  consent: string;
  answerWanted: string;
  answered: string;
  dropped: string;
  consentWanted: string;
  allowed: string;
  refused: string;
  candidate: (number: number) => string;
  crowd: (crowd: Exclude<Crowd["of"], "run" | "claim">) => string;
  busy: (busy: number, all: number) => string;
  held: (held: number, all: number) => string;
  later: string;
  // What happened, as a sentence
  askedFor: (person: string) => string;
  revisedGoal: (person: string, revision: number) => string;
  joined: (run: string) => string;
  left: Record<
    "retired" | "completed" | "stopped" | "failed",
    (run: string) => string
  >;
  posted: Record<BoardEntryKind | "plain", (author: string) => string>;
  repliedTo: (author: string, other: string) => string;
  noticed: (run: string) => string;
  readSource: (run: string, artifact: string) => string;
  claimed: (run: string, work: string) => string;
  released: (run: string, work: string) => string;
  lapsed: (run: string, work: string) => string;
  published: (run: string, artifact: string, version: number) => string;
  submitted: (run: string, number: number) => string;
  bundled: (artifact: string, number: number) => string;
  judging: (number: number) => string;
  accepted: (number: number) => string;
  defects: (number: number, count: number) => string;
  undecided: (number: number) => string;
  withoutVerdict: (number: number) => string;
  asked: (run: string) => string;
  answeredBy: (person: string) => string;
  needsConsent: (run: string, operation: string) => string;
  // The same in a word or two, beside a line of the picture
  verbs: Record<
    | "asked_for"
    | "revised_goal"
    | "joined"
    | "left"
    | "posted"
    | "replied"
    | "noticed"
    | "read"
    | "claimed"
    | "released"
    | "lapsed"
    | "published"
    | "submitted"
    | "bundled"
    | "judging"
    | "accepted"
    | "defects"
    | "undecided"
    | "discarded"
    | "asked"
    | "answered"
    | "needs_consent"
    | "allowed"
    | "refused",
    string
  >;
  times: (what: string, count: number) => string;
};

export const graphCopy = localized<GraphCopy>(
  {
    graph: "Graph of this Task",
    layers: {
      board: "Messages",
      claims: "Exclusive work",
      artifacts: "Artifacts",
      judgment: "Judgment",
      people: "People",
      runs: "Joining and leaving",
    },
    layersLabel: "Show in the graph",
    zoomIn: "Zoom in",
    zoomOut: "Zoom out",
    fit: "Show everything",
    controls: "Playback",
    live: "Live",
    backToLive: "Back to live",
    following: "Following the Task as it goes on",
    replay: "Replay",
    ended: "Ended",
    play: "Play",
    pause: "Pause",
    previous: "Previous event",
    next: "Next event",
    speed: "Speed",
    ghosts: "Show what comes later",
    time: "Time in this Task",
    elapsed: (time) => `${time} after the start`,
    landmarks: "Jump to",
    landmark: (kind, number) => {
      switch (kind) {
        case "goal":
          return number === 1 ? "Goal" : `Goal ${number}`;
        case "claim":
          return "Claim";
        case "artifact":
          return "Artifact";
        case "candidate":
          return `Candidate ${number}`;
        case "verdict":
          return `Verdict ${number}`;
      }
    },
    polling:
      "The live connection is down. The graph is read again every few seconds.",
    tracks: "What went on when",
    present: "Runs at work",
    presentOf: (count, most) => `${count} of up to ${most}`,
    people: "Goal and people",
    claims: "Exclusive work",
    tokens: (count) => `${count} tokens`,
    read: (bytes) => `${bytes} read`,
    tokensHead: "Tokens",
    readHead: "Read",
    free: "Nobody",
    bars: {
      active: "Model working",
      done: "Done",
      refused: "Refused or failed",
      waiting: "Waiting",
    },
    barsLabel: "Bars",
    waited: (time) => `Nothing happened for ${time}`,
    results: {
      rejected: "Refused",
      failed: "Failed",
      cancelled: "Cancelled",
      timed_out: "Timed out",
    },
    task: {
      working: "Working",
      judging: "Judging",
      waiting: "Waiting",
      quiet: "Open",
      completed: "Goal met",
      stopped: "Stopped",
      failed: "Failed",
    },
    revision: (revision) => `Goal ${revision}`,
    model: "Model working",
    agent: "Agent working",
    acting: (tool) => `Running ${tool}`,
    stalled: "No new progress",
    between: "Between steps",
    claim: { held: "Held", released: "Given back", lapsed: "Lapsed" },
    claimLeft: (time) => `Held, ${time} left`,
    question: "Question",
    consent: "Consent",
    answerWanted: "Waiting for an answer",
    answered: "Answered",
    dropped: "No longer needed",
    consentWanted: "Waiting for consent",
    allowed: "Allowed",
    refused: "Not allowed",
    candidate: (number) => `Candidate ${number}`,
    crowd: (of) =>
      ({
        person: "Other people",
        judge: "Earlier judgments",
        artifact: "Other Artifacts",
        candidate: "Earlier candidates",
        question: "Other questions",
        consent: "Other consents",
      })[of],
    busy: (busy, all) => `${busy} of ${all} working`,
    held: (held, all) => `${held} of ${all} held`,
    later: "Comes later",
    askedFor: (person) => `${person} asked for this Task`,
    revisedGoal: (person, revision) =>
      `${person} revised the Goal (revision ${revision})`,
    joined: (run) => `${run} joined`,
    left: {
      retired: (run) => `${run} left the Task`,
      completed: (run) => `${run} finished`,
      stopped: (run) => `${run} was stopped`,
      failed: (run) => `${run} failed`,
    },
    posted: {
      plain: (author) => `${author} wrote a Message`,
      announcement: (author) => `${author} announced something`,
      claim: (author) => `${author} announced exclusive work`,
      progress: (author) => `${author} reported progress`,
      finding: (author) => `${author} shared a finding`,
      handover: (author) => `${author} handed work over`,
      question: (author) => `${author} asked the others`,
      candidate_submitted: (author) => `${author} announced a submission`,
      judge_defect: (author) => `${author} reported a defect`,
      goal_revised: (author) => `${author} announced a new Goal`,
    },
    repliedTo: (author, other) => `${author} replied to ${other}`,
    noticed: (run) => `${run} read a notice`,
    readSource: (run, artifact) => `${run} read ${artifact}`,
    claimed: (run, work) => `${run} took ${work}`,
    released: (run, work) => `${run} gave back ${work}`,
    lapsed: (run, work) => `The claim of ${run} to ${work} lapsed`,
    published: (run, artifact, version) =>
      `${run} published ${artifact}, version ${version}`,
    submitted: (run, number) => `${run} submitted candidate ${number}`,
    bundled: (artifact, number) => `${artifact} is part of candidate ${number}`,
    judging: (number) => `Judgment ${number} started`,
    accepted: (number) => `Judgment ${number}: Goal met`,
    defects: (number, count) =>
      `Judgment ${number}: ${count === 1 ? "1 defect" : `${count} defects`}`,
    undecided: (number) => `Judgment ${number}: only a person can decide`,
    withoutVerdict: (number) => `Judgment ${number} ended without a verdict`,
    asked: (run) => `${run} asked the people`,
    answeredBy: (person) => `${person} answered`,
    needsConsent: (run, operation) => `${run} asked to call ${operation}`,
    verbs: {
      asked_for: "asked",
      revised_goal: "revised",
      joined: "joined",
      left: "left",
      posted: "posted",
      replied: "replied",
      noticed: "noticed",
      read: "read",
      claimed: "took",
      released: "gave back",
      lapsed: "lapsed",
      published: "published",
      submitted: "submitted",
      bundled: "included",
      judging: "judging",
      accepted: "Goal met",
      defects: "defects",
      undecided: "asks a person",
      discarded: "no verdict",
      asked: "asked",
      answered: "answered",
      needs_consent: "asks consent",
      allowed: "allowed",
      refused: "not allowed",
    },
    times: (what, count) => `${what} ×${count}`,
  },
  {
    graph: "このタスクのグラフ",
    layers: {
      board: "メッセージ",
      claims: "担当",
      artifacts: "アーティファクト",
      judgment: "判定",
      people: "人とのやり取り",
      runs: "参加と離脱",
    },
    layersLabel: "グラフに表示するもの",
    zoomIn: "拡大",
    zoomOut: "縮小",
    fit: "全体を表示",
    controls: "再生の操作",
    live: "ライブ",
    backToLive: "ライブに戻る",
    following: "タスクの進行に合わせて表示しています",
    replay: "リプレイ",
    ended: "終了時点",
    play: "再生",
    pause: "一時停止",
    previous: "前の出来事",
    next: "次の出来事",
    speed: "再生速度",
    ghosts: "この先の出来事も表示",
    time: "タスク内の時刻",
    elapsed: (time) => `開始から ${time}`,
    landmarks: "節目へ移動",
    landmark: (kind, number) => {
      switch (kind) {
        case "goal":
          return number === 1 ? "ゴール" : `ゴール第 ${number} 版`;
        case "claim":
          return "担当";
        case "artifact":
          return "アーティファクト";
        case "candidate":
          return `完了候補 ${number}`;
        case "verdict":
          return `判定 ${number}`;
      }
    },
    polling: "ライブ接続が切れています。グラフは数秒ごとに読み直しています。",
    tracks: "時間ごとの動き",
    present: "作業中の Run",
    presentOf: (count, most) => `${count} 件（最大 ${most} 件）`,
    people: "ゴールと人",
    claims: "担当",
    tokens: (count) => `${count} トークン`,
    read: (bytes) => `${bytes} を読み込み`,
    tokensHead: "トークン",
    readHead: "読み込み",
    free: "担当なし",
    bars: {
      active: "モデルが処理中",
      done: "完了",
      refused: "拒否または失敗",
      waiting: "待機",
    },
    barsLabel: "バー",
    waited: (time) => `${time} の間、動きなし`,
    results: {
      rejected: "拒否",
      failed: "失敗",
      cancelled: "取り消し",
      timed_out: "時間切れ",
    },
    task: {
      working: "作業中",
      judging: "判定中",
      waiting: "待機中",
      quiet: "進行中",
      completed: "ゴール達成",
      stopped: "停止",
      failed: "失敗",
    },
    revision: (revision) => `第 ${revision} 版`,
    model: "モデルが処理中",
    agent: "エージェントが作業中",
    acting: (tool) => `${tool} を実行中`,
    stalled: "新しい進捗なし",
    between: "次の手順の前",
    claim: { held: "担当中", released: "返却済み", lapsed: "期限切れ" },
    claimLeft: (time) => `担当中（残り ${time}）`,
    question: "質問",
    consent: "同意",
    answerWanted: "回答待ち",
    answered: "回答済み",
    dropped: "回答は不要になりました",
    consentWanted: "同意待ち",
    allowed: "許可済み",
    refused: "不許可",
    candidate: (number) => `完了候補 ${number}`,
    crowd: (of) =>
      ({
        person: "ほかの人",
        judge: "以前の判定",
        artifact: "ほかのアーティファクト",
        candidate: "以前の完了候補",
        question: "ほかの質問",
        consent: "ほかの同意",
      })[of],
    busy: (busy, all) => `${all} 件中 ${busy} 件が処理中`,
    held: (held, all) => `${all} 件中 ${held} 件を担当中`,
    later: "この先に登場",
    askedFor: (person) => `${person} がこのタスクを依頼`,
    revisedGoal: (person, revision) =>
      `${person} がゴールを改訂（第 ${revision} 版）`,
    joined: (run) => `${run} が参加`,
    left: {
      retired: (run) => `${run} がタスクから離脱`,
      completed: (run) => `${run} が完了`,
      stopped: (run) => `${run} が停止`,
      failed: (run) => `${run} が失敗`,
    },
    posted: {
      plain: (author) => `${author} がメッセージを投稿`,
      announcement: (author) => `${author} が告知を投稿`,
      claim: (author) => `${author} が担当を宣言`,
      progress: (author) => `${author} が進捗を報告`,
      finding: (author) => `${author} が発見を共有`,
      handover: (author) => `${author} が作業を引き継ぎ`,
      question: (author) => `${author} がほかの参加者に質問`,
      candidate_submitted: (author) => `${author} が提出を告知`,
      judge_defect: (author) => `${author} が不備を報告`,
      goal_revised: (author) => `${author} が新しいゴールを告知`,
    },
    repliedTo: (author, other) => `${author} が ${other} に返信`,
    noticed: (run) => `${run} が通知を確認`,
    readSource: (run, artifact) => `${run} が ${artifact} を読み込み`,
    claimed: (run, work) => `${run} が ${work} を担当`,
    released: (run, work) => `${run} が ${work} を返却`,
    lapsed: (run, work) => `${run} の ${work} の担当期限切れ`,
    published: (run, artifact, version) =>
      `${run} が ${artifact} 第 ${version} 版を公開`,
    submitted: (run, number) => `${run} が完了候補 ${number} を提出`,
    bundled: (artifact, number) => `${artifact} を完了候補 ${number} に同梱`,
    judging: (number) => `判定 ${number} を開始`,
    accepted: (number) => `判定 ${number}: ゴール達成`,
    defects: (number, count) => `判定 ${number}: 不備 ${count} 件`,
    undecided: (number) => `判定 ${number}: 人の判断が必要`,
    withoutVerdict: (number) => `判定 ${number}: 判定なしで終了`,
    asked: (run) => `${run} が人に質問`,
    answeredBy: (person) => `${person} が回答`,
    needsConsent: (run, operation) => `${run} が ${operation} の同意を依頼`,
    verbs: {
      asked_for: "依頼",
      revised_goal: "改訂",
      joined: "参加",
      left: "離脱",
      posted: "投稿",
      replied: "返信",
      noticed: "通知を確認",
      read: "読み込み",
      claimed: "担当",
      released: "返却",
      lapsed: "期限切れ",
      published: "公開",
      submitted: "提出",
      bundled: "同梱",
      judging: "判定中",
      accepted: "ゴール達成",
      defects: "不備あり",
      undecided: "人に質問",
      discarded: "判定なし",
      asked: "質問",
      answered: "回答",
      needs_consent: "同意を依頼",
      allowed: "許可",
      refused: "不許可",
    },
    times: (what, count) => `${what} ×${count}`,
  },
);
