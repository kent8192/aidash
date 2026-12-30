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
    about: "What only you can answer, from every Workspace you are in.",
    kinds: {
      consent: "Consent to a call",
      judge_question: "Question from the Goal judge",
      limit_reached: "Limit reached",
      budget_exhausted: "Budget used up",
      duty_attention: "Duty needs you",
      connection_reconnect: "Sign in again",
    },
    empty: "Nothing waits for you",
    emptyBody:
      "When a Task needs your consent or an answer, it appears here and in the Task itself.",
    rest: (shown, total) =>
      `The oldest ${shown} of ${total} are shown. The others follow once these are answered.`,
    arrived: (count) => `${count} new things wait for you`,
  },
  {
    about:
      "あなたにしか答えられないものを、参加しているすべてのワークスペースから集めています。",
    kinds: {
      consent: "外部への操作の同意",
      judge_question: "ゴール判定からの質問",
      limit_reached: "上限に到達",
      budget_exhausted: "予算を使い切り",
      duty_attention: "職務の確認",
      connection_reconnect: "再接続が必要",
    },
    empty: "対応が必要なものはありません",
    emptyBody:
      "タスクに同意や回答が必要になると、ここと、そのタスクの画面に表示されます。",
    rest: (shown, total) =>
      `${total} 件のうち、古いものから ${shown} 件を表示しています。答えると、残りも表示されます。`,
    arrived: (count) => `新しく対応が必要なもの ${count} 件`,
  },
);
