import type { BoardEntryKind } from "../../api/types";
import { localized } from "../../ui";
import type { ArtifactGroup, Crowd } from "./cast";
import type { WireFade } from "./fading";
import type { TaskMoment } from "./moment";
import type { Landmark, Layer } from "./story";

export type GraphCopy = {
  graph: string;
  layers: Record<Layer, string>;
  layersLabel: string;
  wireFadeLabel: string;
  wireFadeOptions: Record<WireFade, string>;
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
  bars: Record<"active" | "tool" | "done" | "refused" | "waiting", string>;
  barsLabel: string;
  waited: (time: string) => string;
  // Groups of lanes, and the column with their names
  agentsGroup: (active: number, total: number) => string;
  claimsGroup: (held: number) => string;
  expandGroup: string;
  collapseGroup: string;
  expandSidebar: string;
  collapseSidebar: string;
  /** What the usual outcomes other than success are called. */
  results: Record<string, string>;
  // How things look at one moment
  task: Record<TaskMoment, string>;
  /** The same where there is only room for a few letters. */
  revision: (revision: number) => string;
  agent: string;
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
  crowd: (crowd: Exclude<Crowd["of"], "run" | "claim" | "artifact">) => string;
  /** A stack of Artifacts of one kind, with how many it holds. */
  artifactCrowd: (group: ArtifactGroup, count: number) => string;
  /** Some of their names, and how many more there are. */
  artifactPreview: (names: string, rest: number) => string;
  busy: (busy: number, all: number) => string;
  held: (held: number) => string;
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
  directed: (author: string, run: string) => string;
  peerWait: (run: string, target: string) => string;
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
    graph: "Task activity graph",
    layers: {
      board: "Messages",
      claims: "Work Claims",
      artifacts: "Artifacts",
      judgment: "Judgments",
      people: "Human input",
      runs: "Run lifecycle",
    },
    layersLabel: "Visible graph layers",
    wireFadeLabel: "Hide inactive lines",
    wireFadeOptions: {
      immediate: "Immediately",
      s30: "After 30s",
      m1: "After 1m",
      m5: "After 5m",
      m15: "After 15m",
      keep: "Keep all",
    },
    zoomIn: "Zoom in",
    zoomOut: "Zoom out",
    fit: "Fit to view",
    controls: "Timeline controls",
    live: "Live",
    backToLive: "Return to live",
    following: "Streaming live Task activity",
    replay: "Replay",
    ended: "Task finished",
    play: "Play",
    pause: "Pause",
    previous: "Previous event",
    next: "Next event",
    speed: "Playback speed",
    ghosts: "Preview upcoming nodes",
    time: "Timeline position",
    elapsed: (time) => `+${time} elapsed`,
    landmarks: "Jump to milestone",
    landmark: (kind, number) => {
      switch (kind) {
        case "goal":
          return number === 1 ? "Goal" : `Goal rev ${number}`;
        case "claim":
          return "Work Claim";
        case "artifact":
          return "Artifact";
        case "candidate":
          return `Candidate #${number}`;
        case "verdict":
          return `Judgment #${number}`;
      }
    },
    polling:
      "Live stream disconnected. Polling for graph updates every few seconds.",
    tracks: "Execution timeline",
    present: "Active Runs",
    presentOf: (count, most) => `${count} / ${most} max`,
    people: "Goal & human input",
    claims: "Work Claims",
    tokens: (count) => `${count} tok`,
    read: (bytes) => `${bytes} read`,
    tokensHead: "Tokens",
    readHead: "Data read",
    free: "Unclaimed",
    bars: {
      active: "Active",
      tool: "Running tool",
      done: "Completed",
      refused: "Rejected / failed",
      waiting: "Waiting",
    },
    barsLabel: "Timeline legend",
    waited: (time) => `Idle for ${time}`,
    agentsGroup: (active, total) => `Agents (${active}/${total})`,
    claimsGroup: (held) => `Work Claims (${held})`,
    expandGroup: "Expand rows",
    collapseGroup: "Collapse rows",
    expandSidebar: "Show lane list",
    collapseSidebar: "Collapse lane list",
    results: {
      rejected: "Rejected",
      failed: "Failed",
      cancelled: "Cancelled",
      timed_out: "Timed out",
      harness_not_isolated: "Harness adapter not verified for isolation",
      "failed: harness_not_isolated":
        "Harness adapter not verified for isolation",
      credentials_not_isolated: "Credentials could not be isolated",
      "failed: credentials_not_isolated": "Credentials could not be isolated",
    },
    task: {
      working: "In progress",
      judging: "Evaluating",
      waiting: "Needs input",
      quiet: "Active",
      completed: "Completed",
      stopped: "Stopped",
      failed: "Failed",
    },
    revision: (revision) => `Rev ${revision}`,
    agent: "Active",
    stalled: "No recent progress",
    between: "Participating (next turn)",
    claim: { held: "Active", released: "Released", lapsed: "Expired" },
    claimLeft: (time) => `Active (${time} left)`,
    question: "Question",
    consent: "Approval",
    answerWanted: "Awaiting reply",
    answered: "Replied",
    dropped: "No longer needed",
    consentWanted: "Awaiting approval",
    allowed: "Approved",
    refused: "Rejected",
    candidate: (number) => `Candidate #${number}`,
    crowd: (of) =>
      ({
        person: "Other people",
        judge: "Prior judgments",
        candidate: "Prior candidates",
        question: "Other questions",
        consent: "Other approvals",
      })[of],
    artifactCrowd: (group, count) =>
      ({
        package: `Packages (${count})`,
        doc: `Documents (${count})`,
        code: `Code files (${count})`,
        data: `Data files (${count})`,
        other: `Other Artifacts (${count})`,
      })[group],
    artifactPreview: (names, rest) =>
      rest > 0 ? `${names} +${rest} more` : names,
    busy: (busy, all) => `${busy}/${all} active`,
    held: (held) => `${held} held`,
    later: "Upcoming",
    askedFor: (person) => `${person} created this Task`,
    revisedGoal: (person, revision) =>
      `${person} updated the Goal (rev ${revision})`,
    joined: (run) => `${run} joined`,
    left: {
      retired: (run) => `${run} retired`,
      completed: (run) => `${run} completed`,
      stopped: (run) => `${run} stopped`,
      failed: (run) => `${run} failed`,
    },
    posted: {
      plain: (author) => `${author} posted a message`,
      announcement: (author) => `${author} posted an announcement`,
      claim: (author) => `${author} posted a Work Claim`,
      progress: (author) => `${author} posted a progress update`,
      finding: (author) => `${author} shared a finding`,
      handover: (author) => `${author} posted a handover`,
      question: (author) => `${author} asked peers a question`,
      candidate_submitted: (author) => `${author} announced a candidate`,
      judge_defect: (author) => `${author} logged a defect`,
      goal_revised: (author) => `${author} announced a Goal revision`,
    },
    repliedTo: (author, other) => `${author} replied to ${other}`,
    directed: (author, run) => `${author} messaged ${run}`,
    peerWait: (run, target) =>
      `${run} started a Peer Wait${target && " for " + target}`,
    readSource: (run, artifact) => `${run} read ${artifact}`,
    claimed: (run, work) => `${run} claimed ${work}`,
    released: (run, work) => `${run} released ${work}`,
    lapsed: (run, work) => `${run}'s lease on ${work} expired`,
    published: (run, artifact, version) =>
      `${run} published ${artifact} (v${version})`,
    submitted: (run, number) => `${run} submitted Candidate #${number}`,
    bundled: (artifact, number) =>
      `${artifact} attached to Candidate #${number}`,
    judging: (number) => `Judgment #${number} started`,
    accepted: (number) => `Judgment #${number}: Accepted`,
    defects: (number, count) =>
      `Judgment #${number}: ${count === 1 ? "1 defect" : `${count} defects`}`,
    undecided: (number) => `Judgment #${number}: Human decision needed`,
    withoutVerdict: (number) => `Judgment #${number}: Inconclusive`,
    asked: (run) => `${run} requested human input`,
    answeredBy: (person) => `${person} replied`,
    needsConsent: (run, operation) =>
      `${run} requested approval for ${operation}`,
    verbs: {
      asked_for: "created",
      revised_goal: "revised",
      joined: "joined",
      left: "exited",
      posted: "posted",
      replied: "replied",
      read: "read",
      claimed: "claimed",
      released: "released",
      lapsed: "expired",
      published: "published",
      submitted: "submitted",
      bundled: "bundled",
      judging: "evaluating",
      accepted: "accepted",
      defects: "defects",
      undecided: "needs input",
      discarded: "inconclusive",
      asked: "asked",
      answered: "replied",
      needs_consent: "approval",
      allowed: "approved",
      refused: "rejected",
    },
    times: (what, count) => `${what} ×${count}`,
  },
  {
    graph: "タスクアクティビティグラフ",
    layers: {
      board: "メッセージ",
      claims: "作業ロック",
      artifacts: "成果物",
      judgment: "ゴール判定",
      people: "人の関与",
      runs: "参加・離脱",
    },
    layersLabel: "表示レイヤー",
    wireFadeLabel: "無効になった線が消去されるまでの時間",
    wireFadeOptions: {
      immediate: "直ちに消す",
      s30: "30秒後",
      m1: "1分後",
      m5: "5分後",
      m15: "15分後",
      keep: "すべて残す",
    },
    zoomIn: "拡大",
    zoomOut: "縮小",
    fit: "全体を表示",
    controls: "タイムライン操作",
    live: "ライブ",
    backToLive: "ライブ表示へ戻る",
    following: "進行状況をリアルタイム表示中",
    replay: "リプレイ",
    ended: "終了時点",
    play: "再生",
    pause: "一時停止",
    previous: "前のイベント",
    next: "次のイベント",
    speed: "再生速度",
    ghosts: "あとで登場する項目も薄く表示",
    time: "タイムライン位置",
    elapsed: (time) => `経過 ${time}`,
    landmarks: "マイルストーンへ移動",
    landmark: (kind, number) => {
      switch (kind) {
        case "goal":
          return number === 1 ? "ゴール" : `ゴール v${number}`;
        case "claim":
          return "作業ロック";
        case "artifact":
          return "成果物";
        case "candidate":
          return `完了候補 #${number}`;
        case "verdict":
          return `判定 #${number}`;
      }
    },
    polling: "リアルタイム接続が切断されたため、数秒おきに自動更新しています。",
    tracks: "実行タイムライン",
    present: "稼働中の Run",
    presentOf: (count, most) => `${count} / 最大 ${most}`,
    people: "ゴールと人の操作",
    claims: "作業ロック",
    tokens: (count) => `${count} トークン`,
    read: (bytes) => `${bytes} 読込`,
    tokensHead: "トークン数",
    readHead: "読み込み量",
    free: "空き",
    bars: {
      active: "行動中",
      tool: "ツール実行中",
      done: "完了",
      refused: "却下・エラー",
      waiting: "待機中",
    },
    barsLabel: "凡例",
    waited: (time) => `${time} 待機`,
    agentsGroup: (active, total) => `エージェント一覧（${active}/${total}）`,
    claimsGroup: (held) => `作業ロック（${held}）`,
    expandGroup: "一覧を展開",
    collapseGroup: "一覧を折りたたむ",
    expandSidebar: "左ペインを表示",
    collapseSidebar: "左ペインを折りたたむ",
    results: {
      rejected: "却下",
      failed: "失敗",
      cancelled: "キャンセル",
      timed_out: "タイムアウト",
      harness_not_isolated: "隔離未検証のアダプタのため拒否",
      "failed: harness_not_isolated": "隔離未検証のアダプタのため拒否",
      credentials_not_isolated: "認証情報を隔離できないため拒否",
      "failed: credentials_not_isolated": "認証情報を隔離できないため拒否",
    },
    task: {
      working: "進行中",
      judging: "判定中",
      waiting: "対応待ち",
      quiet: "稼働中",
      completed: "完了",
      stopped: "停止",
      failed: "失敗",
    },
    revision: (revision) => `v${revision}`,
    agent: "行動中",
    stalled: "進捗停滞中",
    between: "参加中・次ターン待機",
    claim: { held: "ロック中", released: "解放済み", lapsed: "期限切れ" },
    claimLeft: (time) => `ロック中（残り ${time}）`,
    question: "質問",
    consent: "承認",
    answerWanted: "回答待ち",
    answered: "回答済み",
    dropped: "対応不要",
    consentWanted: "承認待ち",
    allowed: "承認済み",
    refused: "却下済み",
    candidate: (number) => `完了候補 #${number}`,
    crowd: (of) =>
      ({
        person: "その他のメンバー",
        judge: "過去の判定",
        candidate: "過去の完了候補",
        question: "その他の質問",
        consent: "その他の承認",
      })[of],
    artifactCrowd: (group, count) =>
      ({
        package: `パッケージ（${count} 件）`,
        doc: `ドキュメント（${count} 件）`,
        code: `コード（${count} 件）`,
        data: `データ（${count} 件）`,
        other: `その他の成果物（${count} 件）`,
      })[group],
    artifactPreview: (names, rest) =>
      rest > 0 ? `${names} ほか${rest}件` : names,
    busy: (busy, all) => `${busy}/${all} 稼働中`,
    held: (held) => `${held} 件ロック中`,
    later: "登場前",
    askedFor: (person) => `${person} がタスクを作成`,
    revisedGoal: (person, revision) =>
      `${person} がゴールを改訂（v${revision}）`,
    joined: (run) => `${run} が参加`,
    left: {
      retired: (run) => `${run} が離脱`,
      completed: (run) => `${run} が完了`,
      stopped: (run) => `${run} が停止`,
      failed: (run) => `${run} が失敗`,
    },
    posted: {
      plain: (author) => `${author} がメッセージを投稿`,
      announcement: (author) => `${author} が宣言を投稿`,
      claim: (author) => `${author} が作業ロックを投稿`,
      progress: (author) => `${author} が進捗を報告`,
      finding: (author) => `${author} が調査結果を共有`,
      handover: (author) => `${author} が引き継ぎを投稿`,
      question: (author) => `${author} が参加者に質問`,
      candidate_submitted: (author) => `${author} が完了候補を通知`,
      judge_defect: (author) => `${author} が指摘事項を報告`,
      goal_revised: (author) => `${author} がゴール改訂を通知`,
    },
    repliedTo: (author, other) => `${author} が ${other} に返信`,
    directed: (author, run) => `${author} が ${run} に送信`,
    peerWait: (run, target) =>
      `${run} が${target && " " + target + " の"}待機を開始`,
    readSource: (run, artifact) => `${run} が ${artifact} を参照`,
    claimed: (run, work) => `${run} が ${work} をロック`,
    released: (run, work) => `${run} が ${work} を解放`,
    lapsed: (run, work) => `${run} の ${work} ロックが期限切れ`,
    published: (run, artifact, version) =>
      `${run} が ${artifact}（v${version}）を公開`,
    submitted: (run, number) => `${run} が完了候補 #${number} を提出`,
    bundled: (artifact, number) => `${artifact} を完了候補 #${number} に添付`,
    judging: (number) => `判定 #${number} を開始`,
    accepted: (number) => `判定 #${number}: 承認`,
    defects: (number, count) => `判定 #${number}: 指摘 ${count} 件`,
    undecided: (number) => `判定 #${number}: 人の判断が必要`,
    withoutVerdict: (number) => `判定 #${number}: 判定不能`,
    asked: (run) => `${run} が確認を依頼`,
    answeredBy: (person) => `${person} が回答`,
    needsConsent: (run, operation) => `${run} が ${operation} の承認を申請`,
    verbs: {
      asked_for: "作成",
      revised_goal: "改訂",
      joined: "参加",
      left: "終了",
      posted: "投稿",
      replied: "返信",
      read: "参照",
      claimed: "ロック",
      released: "解放",
      lapsed: "期限切れ",
      published: "公開",
      submitted: "提出",
      bundled: "添付",
      judging: "判定中",
      accepted: "承認",
      defects: "指摘あり",
      undecided: "確認待ち",
      discarded: "判定不能",
      asked: "質問",
      answered: "回答",
      needs_consent: "承認申請",
      allowed: "承認",
      refused: "却下",
    },
    times: (what, count) => `${what} ×${count}`,
  },
);
