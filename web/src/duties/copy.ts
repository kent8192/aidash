import type { Duty, DutyEvent, StopReason } from "../api/types";
import { localized } from "../ui";
import type { TriggerChoice } from "./model";

type Words = {
  status: Record<Duty["status"], string>;
  stopReason: Record<StopReason, string>;
  trigger: Record<TriggerChoice, string>;
  every: (gap: string) => string;
  cron: (expression: string, zone: string) => string;
  event: (topic: string) => string;
  poll: (script: string, gap: string) => string;
  pollAt: (
    script: string,
    gap: string,
    expression: string,
    zone: string,
  ) => string;
  outcome: Record<DutyEvent["outcome"], string>;
  goal: string;
  input: string;
  when: string;
  filter: string;
  noFilter: string;
  reads: string;
  connections: string;
  noConnections: string;
  participants: string;
  concurrency: string;
  limit: string;
  noLimit: string;
  credits: (amount: string) => string;
  coalesce: string;
  everyEvent: string;
  latestPerKey: string;
  webhookUrl: string;
  unknown: string;
};
/** Words for what a Duty waits for and what it then does. */
export const dutyWords = localized<Words>(
  {
    status: { draft: "Draft", enabled: "Active", stopped: "Paused" },
    stopReason: {
      stopped: "Manually paused.",
      requester_left:
        "The original Requester left this Workspace. Another member must take ownership and re-enable this Duty.",
      awaiting_review:
        "Paused pending review and activation by the new Requester.",
    },
    trigger: {
      cron: "Scheduled (cron)",
      interval: "Fixed interval",
      webhook: "Incoming webhook",
      workspace_event: "Workspace event",
      poll: "Script polling",
    },
    every: (gap) => `Every ${gap}`,
    cron: (expression, zone) => `Cron ${expression} (${zone})`,
    event: (topic) => `Workspace event: ${topic}`,
    poll: (script, gap) => `Polled by ${script} every ${gap}`,
    pollAt: (script, gap, expression, zone) =>
      `Polled by ${script} on ${expression} (${zone}), minimum ${gap} interval`,
    outcome: {
      pending: "Queued",
      started: "Task launched",
      delivered: "Delivered to waiting Task",
      filtered: "Ignored by filter",
      superseded: "Superseded by newer event",
      skipped: "Skipped",
      failed: "Failed",
    },
    goal: "Goal",
    input: "Input payload",
    when: "Trigger",
    filter: "Event filter",
    noFilter: "None (launch a Task for every event)",
    reads: "Polling Connection",
    connections: "Allowed Task Connections",
    noConnections: "None",
    participants: "Initial Participants",
    concurrency: "Max concurrent Participants",
    limit: "Per-Task budget cap",
    noLimit: "No separate cap (governed by Workspace and Tenant Budgets)",
    credits: (amount) => `${amount} credits`,
    coalesce: "Queue handling",
    everyEvent: "Process every event in order",
    latestPerKey: "Coalesce to latest event per key",
    webhookUrl: "Webhook endpoint",
    unknown: "No longer available",
  },
  {
    status: { draft: "下書き", enabled: "有効", stopped: "停止中" },
    stopReason: {
      stopped: "手動で停止されました。",
      requester_left:
        "依頼者がこのワークスペースを離れたため停止しています。引き継いで有効化するまで再開されません。",
      awaiting_review:
        "新しい依頼者が内容を確認して有効化するまで停止しています。",
    },
    trigger: {
      cron: "スケジュール（Cron）",
      interval: "一定間隔",
      webhook: "Webhook 受信",
      workspace_event: "ワークスペースイベント",
      poll: "スクリプトによるポーリング",
    },
    every: (gap) => `${gap} 間隔`,
    cron: (expression, zone) => `Cron: ${expression}（${zone}）`,
    event: (topic) => `イベント「${topic}」発生時`,
    poll: (script, gap) => `${script} で ${gap} ごとに監視`,
    pollAt: (script, gap, expression, zone) =>
      `${script} で ${expression}（${zone}）に監視（最短 ${gap} 間隔）`,
    outcome: {
      pending: "待機中",
      started: "タスク起動済み",
      delivered: "待機中タスクへ連携",
      filtered: "フィルタで除外",
      superseded: "最新イベントで上書き",
      skipped: "スキップ",
      failed: "失敗",
    },
    goal: "ゴール",
    input: "入力データ",
    when: "トリガー",
    filter: "イベントフィルタ",
    noFilter: "なし（全イベントでタスクを起動）",
    reads: "監視に使う接続",
    connections: "タスクに許可する接続",
    noConnections: "なし",
    participants: "開始時の参加者数",
    concurrency: "最大同時実行数",
    limit: "タスクあたりの予算上限",
    noLimit: "個別設定なし（ワークスペース・テナント予算に従う）",
    credits: (amount) => `${amount} クレジット`,
    coalesce: "混雑時のイベント処理",
    everyEvent: "全イベントを順に実行",
    latestPerKey: "キーごとに最新イベントのみ保持",
    webhookUrl: "Webhook URL",
    unknown: "利用不可",
  },
);
