import type { RunAlert, RunAlertKind } from "../api/types";
import { taskWords } from "../tasks/copy";
import { localized, useCopy } from "../ui";
import type { Window } from "./model";

/** What a Run Alert says is wrong; the Inbox uses the same words. */
export const alertKinds = localized<Record<RunAlertKind, string>>(
  {
    model_reply_overdue: "Model reply overdue",
    waiting_overdue: "Waiting too long",
    notice_delivery_blocked: "Notice delivery blocked",
    run_stalled: "No recent progress",
    repeated_call: "Same call repeated",
    consecutive_tool_failures: "Tool keeps failing",
  },
  {
    model_reply_overdue: "モデルの返答が遅延",
    waiting_overdue: "待機が長期化",
    notice_delivery_blocked: "通知の提示が遅延",
    run_stalled: "進捗が停滞",
    repeated_call: "同じ呼び出しの繰り返し",
    consecutive_tool_failures: "ツールの連続失敗",
  },
);

/** What happened, where the server has only an English sentence. */
const alertSentences = localized<
  Record<RunAlertKind, (subject: string, count: number) => string>
>(
  {
    notice_delivery_blocked: () =>
      "A delayed Notice is preventing this Run from making progress.",
    model_reply_overdue: () => "The model has not replied to the last request.",
    waiting_overdue: (wait) =>
      `The Run cannot go on yet${wait && ` (${wait})`}.`,
    run_stalled: () => "The Run is active but makes no progress.",
    repeated_call: (tool, count) =>
      `${tool || "A tool"} got the same call ${count} times in a row, with the same result.`,
    consecutive_tool_failures: (tool, count) =>
      `${count} tool calls in a row failed.${tool && ` The last one was ${tool}.`}`,
  },
  {
    notice_delivery_blocked: () =>
      "通知の提示が遅れているため、この Run は作業を進められません。",
    model_reply_overdue: () => "最後の送信にモデルがまだ返答していません。",
    waiting_overdue: (wait) =>
      `Run はまだ再開できません${wait && `（${wait}）`}。`,
    run_stalled: () => "Run は実行中ですが、進捗がありません。",
    repeated_call: (tool, count) =>
      `${tool || "ツール"} を同じ内容で ${count} 回続けて呼び出し、毎回同じ結果でした。`,
    consecutive_tool_failures: (tool, count) =>
      `ツールの呼び出しが ${count} 回続けて失敗しました。${tool && `最後は ${tool} です。`}`,
  },
);
export const useAlertSentence = (): ((alert: RunAlert) => string) => {
  const sentences = useCopy(alertSentences);
  const waits: Partial<Record<string, string>> = useCopy(taskWords).wait;
  return ({ kind, subject, streak_count }) =>
    sentences[kind](
      kind === "waiting_overdue"
        ? (waits[subject ?? ""] ?? "")
        : (subject ?? ""),
      streak_count ?? 0,
    );
};

export const monitoringCopy = localized<{
  window: string;
  windows: Record<Window, string>;
  live: string;
  refreshFailed: string;
  open: (task: string, agent: string) => string;
  history: string;
  table: string;
  period: string;
  run: string;
  // Alerts
  scratch: string;
  saved: string;
  failedSave: string;
  gap: string;
  alerts: string;
  alertsBody: string;
  noAlerts: string;
  noAlertsBody: string;
  alert: string;
  acknowledged: string;
  acknowledge: string;
  lasting: (time: string) => string;
  delivery: string;
  deliveryHelp: string;
  interruptions: string;
  downgraded: string;
  deferred: string;
  peers: string;
  // States
  states: string;
  statesBody: string;
  state: Record<"ready" | "running" | "waiting" | "stalled", string>;
  noStates: string;
  neverRecorded: string;
  recordedSince: (time: string) => string;
  // Replies
  latency: string;
  latencyBody: string;
  p50: string;
  p95: string;
  noLatency: string;
  // Tools
  failures: string;
  failuresBody: string;
  noFailures: string;
  failedOf: (failed: string, total: string) => string;
  more: (count: number) => string;
  // Usage
  usage: string;
  usageBody: string;
  tokens: string;
  credits: string;
  input: string;
  output: string;
  noUsage: string;
}>(
  {
    window: "Time window",
    windows: { "60": "1h", "360": "6h", "1440": "24h" },
    live: "Updates every 10 seconds",
    refreshFailed: "Couldn't refresh. Showing the last known state.",
    open: (task, agent) => `Open the execution history: ${task}, ${agent}`,
    history: "Execution history",
    table: "Show as a table",
    period: "Period",
    run: "Run",
    scratch: "Scratch checkpoints",
    saved: "Last saved",
    failedSave: "Save failed",
    gap: "Changes lost during recovery",
    alerts: "Current alerts",
    alertsBody:
      "Runs that look stuck right now. Open one to see what it did, or act on it here.",
    noAlerts: "Nothing looks wrong right now",
    noAlertsBody:
      "A Run shows up here when its model or its wait takes too long, when a delayed Notice blocks work, when it stops making progress, or when it repeats the same call or failure.",
    alert: "Alert",
    acknowledged: "Acknowledged",
    acknowledge: "Acknowledge",
    lasting: (time) => `for ${time}`,
    delivery: "Notice delivery",
    deliveryHelp:
      "Time to presentation in the selected period and the number of Runs currently waiting for peers.",
    interruptions: "Inference interruptions",
    downgraded: "Downgraded",
    deferred: "Deferred",
    peers: "Runs in Peer Wait",
    states: "Run states over time",
    statesBody: "How many Runs were in each state.",
    state: {
      ready: "Queued",
      running: "Running",
      waiting: "Waiting",
      stalled: "Stalled",
    },
    noStates: "No Run was active in this period.",
    neverRecorded:
      "State changes are recorded from the introduction of this screen onward. There are none yet.",
    recordedSince: (time) =>
      `State changes are recorded since ${time}. Earlier periods are incomplete.`,
    latency: "Model reply time",
    latencyBody: "From the request to the end of the reply.",
    p50: "Median",
    p95: "Slowest 5%",
    noLatency: "No model replied in this period.",
    failures: "Failure rate by tool",
    failuresBody: "Select a tool to open the last Run in which it failed.",
    noFailures: "No tool was called in this period.",
    failedOf: (failed, total) => `${failed} of ${total} calls failed`,
    more: (count) => `Show ${count} more`,
    usage: "Tokens & credits",
    usageBody: "What the Runs used in each period.",
    tokens: "Tokens",
    credits: "Credits",
    input: "Input",
    output: "Output",
    noUsage: "Nothing was used in this period.",
  },
  {
    window: "表示期間",
    windows: { "60": "1時間", "360": "6時間", "1440": "24時間" },
    live: "10 秒ごとに更新",
    refreshFailed: "更新できませんでした。最後に取得した状態を表示しています。",
    open: (task, agent) => `実行履歴を開く: ${task}、${agent}`,
    history: "実行履歴",
    table: "表で見る",
    period: "期間",
    run: "Run",
    scratch: "Scratch のチェックポイント",
    saved: "最終保存",
    failedSave: "保存失敗",
    gap: "復元時に未保存の変更が失われました",
    alerts: "いま起きている異常",
    alertsBody:
      "止まっている可能性がある Run です。開いて何をしたか確認するか、ここで対処できます。",
    noAlerts: "いま異常はありません",
    noAlertsBody:
      "モデルの返答や待機が長引いたとき、通知の遅延が作業を妨げているとき、進捗が止まったとき、同じ呼び出しや失敗を繰り返したときに、その Run を表示します。",
    alert: "警告",
    acknowledged: "確認済み",
    acknowledge: "確認済みにする",
    lasting: (time) => `${time}経過`,
    delivery: "通知の提示状況",
    deliveryHelp:
      "選択期間中の通知の提示までの時間と、現在他の参加者を待っている Run の数です。",
    interruptions: "推論の中断",
    downgraded: "優先度の引き下げ",
    deferred: "提示の延期",
    peers: "他の参加者を待機中の Run",
    states: "Run の状態の推移",
    statesBody: "それぞれの状態にあった Run の数です。",
    state: {
      ready: "開始待ち",
      running: "実行中",
      waiting: "待機中",
      stalled: "停滞",
    },
    noStates: "この期間に動いていた Run はありません。",
    neverRecorded:
      "状態の変化はこの画面の導入以降に記録されます。まだ記録はありません。",
    recordedSince: (time) =>
      `状態の変化は ${time} から記録しています。それより前の期間は不完全です。`,
    latency: "モデルの返答時間",
    latencyBody: "送信から返答が終わるまでの時間です。",
    p50: "中央値",
    p95: "遅いほうの 5%",
    noLatency: "この期間にモデルの返答はありません。",
    failures: "ツール別の失敗率",
    failuresBody: "ツールを選ぶと、最後に失敗した Run を開きます。",
    noFailures: "この期間にツールの呼び出しはありません。",
    failedOf: (failed, total) => `${total} 回中 ${failed} 回失敗`,
    more: (count) => `さらに ${count} 件を表示`,
    usage: "トークンとクレジットの消費",
    usageBody: "期間ごとに Run が使った量です。",
    tokens: "トークン",
    credits: "クレジット",
    input: "入力",
    output: "出力",
    noUsage: "この期間の消費はありません。",
  },
);
