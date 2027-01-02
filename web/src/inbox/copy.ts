import type { InboxItemKind } from "../api/types";
import { localized } from "../ui";

export const inboxCopy = localized<{
  about: string;
  kinds: Record<InboxItemKind, string>;
  empty: string;
  emptyBody: string;
  rest: (shown: number, total: number) => string;
  arrived: (count: number) => string;
}>(
  {
    about: "Action items requiring your input across all Workspaces.",
    kinds: {
      consent: "External call approval",
      judge_question: "Goal Judge question",
      limit_reached: "Task limit reached",
      improvement: "Review suggested change",
      registry_proposal: "Registry publication",
      task_proposal: "Task proposal",
      duty_attention: "Duty requires review",
      connection_reconnect: "Reconnection required",
      run_alert: "Run alert",
      image_approval: "Image approval",
      image_attention: "Image requires attention",
    },
    empty: "You're all caught up",
    emptyBody:
      "Approvals, questions, and alerts from your Tasks will show up here as well as inside each Task.",
    rest: (shown, total) =>
      `Displaying the ${shown} oldest items out of ${total}. Resolve them to surface the rest.`,
    arrived: (count) => `${count} new items need attention`,
  },
  {
    about:
      "参加中の全ワークスペースから、あなたの判断が必要な項目を一覧表示します。",
    kinds: {
      consent: "外部操作の承認",
      judge_question: "ゴール判定からの確認",
      limit_reached: "実行上限に到達",
      improvement: "改善案の確認",
      registry_proposal: "レジストリへの公開",
      task_proposal: "タスクの提案",
      duty_attention: "定期タスクの要確認",
      connection_reconnect: "再サインインが必要",
      run_alert: "警告",
      image_approval: "イメージの承認",
      image_attention: "イメージの確認が必要",
    },
    empty: "未対応の項目はありません",
    emptyBody:
      "タスクで承認や回答が必要になると、ここおよび該当タスク画面に通知されます。",
    rest: (shown, total) =>
      `全 ${total} 件のうち古い順に ${shown} 件を表示しています。対応すると残りが順に表示されます。`,
    arrived: (count) => `新しい要確認項目が ${count} 件あります`,
  },
);
