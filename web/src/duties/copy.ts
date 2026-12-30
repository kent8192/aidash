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
    status: { draft: "Draft", enabled: "Enabled", stopped: "Stopped" },
    stopReason: {
      stopped: "A person stopped it.",
      requester_left:
        "Its Requester left this Workspace. It stays stopped until someone takes it over and enables it.",
      awaiting_review: "Its new Requester has not enabled it yet.",
    },
    trigger: {
      cron: "At set times",
      interval: "At a fixed interval",
      webhook: "When a service calls a webhook",
      workspace_event: "On a Workspace event",
      poll: "When a Script finds something new",
    },
    every: (gap) => `Every ${gap}`,
    cron: (expression, zone) => `At ${expression} (${zone})`,
    event: (topic) => `On the event ${topic}`,
    poll: (script, gap) =>
      `When ${script} finds something, checked every ${gap}`,
    pollAt: (script, gap, expression, zone) =>
      `When ${script} finds something, checked at ${expression} (${zone}) and at least ${gap} apart`,
    outcome: {
      pending: "Waiting",
      started: "Started a Task",
      delivered: "Given to a waiting Task",
      filtered: "Filtered out",
      superseded: "Replaced by a newer event",
      skipped: "Skipped",
      failed: "Failed",
    },
    goal: "Goal",
    input: "Input",
    when: "When",
    filter: "Filter",
    noFilter: "None: every event starts a Task",
    reads: "Connection it reads",
    connections: "Connections its Tasks can use",
    noConnections: "None",
    participants: "Agents at the start",
    concurrency: "Agents at once, at the most",
    limit: "Limit for each Task",
    noLimit: "None; only the Budgets of the Workspace and the Tenant apply",
    credits: (amount) => `${amount} credits`,
    coalesce: "While it is busy",
    everyEvent: "Keep every event, in order",
    latestPerKey: "Keep only the latest event for each key",
    webhookUrl: "Webhook address",
    unknown: "Not available any more",
  },
  {
    status: { draft: "下書き", enabled: "有効", stopped: "停止中" },
    stopReason: {
      stopped: "人の操作で停止しました。",
      requester_left:
        "依頼者がこのワークスペースを離れました。ほかの人が引き継いで有効にするまで動きません。",
      awaiting_review:
        "新しい依頼者が内容を確かめて有効にするまで、停止したままです。",
    },
    trigger: {
      cron: "決まった時刻",
      interval: "一定の間隔",
      webhook: "Webhook を受信したとき",
      workspace_event: "ワークスペースのイベント",
      poll: "スクリプトが新しいものを見つけたとき",
    },
    every: (gap) => `${gap}ごと`,
    cron: (expression, zone) => `${expression}（${zone}）`,
    event: (topic) => `イベント ${topic} が起きたとき`,
    poll: (script, gap) =>
      `${script} が新しいものを見つけたとき（${gap}ごとに確認）`,
    pollAt: (script, gap, expression, zone) =>
      `${script} が新しいものを見つけたとき（${expression}、${zone} の時刻に、${gap}以上の間隔で確認）`,
    outcome: {
      pending: "待機中",
      started: "タスクを開始",
      delivered: "待機中のタスクに配信",
      filtered: "対象外",
      superseded: "新しいイベントに置き換え",
      skipped: "見送り",
      failed: "失敗",
    },
    goal: "ゴール",
    input: "入力",
    when: "きっかけ",
    filter: "選別",
    noFilter: "なし（すべてのイベントでタスクを始めます）",
    reads: "読み取る接続",
    connections: "タスクが使える接続",
    noConnections: "なし",
    participants: "最初に参加するエージェントの数",
    concurrency: "同時に作業するエージェントの上限",
    limit: "タスクごとの上限",
    noLimit: "なし（ワークスペースとテナントの予算だけが適用されます）",
    credits: (amount) => `${amount} クレジット`,
    coalesce: "処理が追いつかないとき",
    everyEvent: "すべてのイベントを順番に残す",
    latestPerKey: "キーごとに最新のイベントだけを残す",
    webhookUrl: "Webhook の URL",
    unknown: "現在は利用できません",
  },
);
