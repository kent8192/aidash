import type {
  BoardEntryKind,
  CandidateStatus,
  Judgment,
  NoticePriority,
  NoticeDeliveryState,
  RunPhase,
  RunWaitDetail,
  RunWaitReason,
  TaskRun,
  TaskStatus,
} from "../api/types";
import { localized, useCopy } from "../ui";
import { waitOf } from "./model";

export type TaskWords = {
  status: Record<TaskStatus, string>;
  priority: Record<NoticePriority, string>;
  delivery: Record<NoticeDeliveryState, string>;
  interrupted: string;
  original: string;
  allParticipants: string;
  notices: string;
  phase: Record<RunPhase, string>;
  /** Says more than the phase about a Run that waits. */
  wait: Record<RunWaitReason | RunWaitDetail, string>;
  board: Record<BoardEntryKind, string>;
  candidate: Record<CandidateStatus, string>;
  judgment: Record<Judgment["state"], string>;
  judge: string;
  dreaming: string;
  specialist: string;
  aidash: string;
};

/** Words the Task's views share for its states and the people and Runs in it. */
export const taskWords = localized<TaskWords>(
  {
    priority: { normal: "Normal", high: "High", urgent: "Urgent" },
    delivery: {
      pending: "Pending",
      presented: "Presented",
      downgraded: "Downgraded",
    },
    interrupted: "Inference interrupted",
    original: "Open original message",
    allParticipants: "All Participants",
    notices: "Notices",
    status: {
      active: "In progress",
      waiting_for_human: "Needs input",
      completed: "Completed",
      stopped: "Stopped",
      failed: "Failed",
    },
    phase: {
      ready: "Queued for Worker",
      running: "Running",
      waiting_for_human: "Awaiting input",
      waiting_for_operation: "Awaiting external response",
      retired: "Retired (exited Task)",
      completed: "Finished",
      stopped: "Stopped",
      failed: "Failed",
    },
    wait: {
      peer: "Peer Wait",
      peer_wait: "Peer Wait",
      human_question: "Awaiting your reply",
      external_operation: "Awaiting external response",
      consent: "Awaiting approval",
      model_reply: "Awaiting model reply",
      retry_backoff: "Waiting to retry",
      model_unbound: "Awaiting model setup",
      account_sign_in: "Account sign-in required",
      worker_slot: "Awaiting a free Worker",
      image_revoked: "Paused: base image withdrawn",
      image_malware: "Stopped: malware detected in base image",
      image_check: "Waiting for image inspection",
    },
    board: {
      announcement: "Announcement",
      claim: "Work Claim",
      progress: "Progress update",
      finding: "Finding",
      handover: "Handover",
      question: "Question",
      candidate_submitted: "Candidate submitted",
      judge_defect: "Judge defect",
      goal_revised: "Goal revised",
    },
    candidate: {
      pending_judgment: "Under review",
      queued: "Queued for review",
      superseded: "Superseded",
      accepted: "Accepted",
      defect_reported: "Defects found",
      needs_human_decision: "Needs decision",
    },
    judgment: {
      investigating: "Evaluating",
      verdict_recorded: "Verdict logged",
      adopted: "Verdict adopted",
      discarded: "Discarded (attempt counted)",
      inconclusive: "Inconclusive",
    },
    judge: "Goal Judge",
    dreaming: "Dreaming",
    specialist: "Task-local Agent",
    aidash: "Aidash",
  },
  {
    priority: { normal: "通常", high: "高", urgent: "緊急" },
    delivery: {
      pending: "提示待ち",
      presented: "提示済み",
      downgraded: "優先度を引き下げ",
    },
    interrupted: "推論を中断",
    original: "元のメッセージを開く",
    allParticipants: "参加者全員",
    notices: "通知",
    status: {
      active: "進行中",
      waiting_for_human: "対応待ち",
      completed: "完了",
      stopped: "停止",
      failed: "失敗",
    },
    phase: {
      ready: "Worker 待機中",
      running: "実行中",
      waiting_for_human: "確認待ち",
      waiting_for_operation: "外部応答待ち",
      retired: "離脱済み（参加終了）",
      completed: "完了",
      stopped: "停止",
      failed: "失敗",
    },
    wait: {
      peer: "他の参加者を待機中",
      peer_wait: "他の参加者を待機中",
      human_question: "回答待ち",
      external_operation: "外部応答待ち",
      consent: "承認待ち",
      model_reply: "モデルの返答待ち",
      retry_backoff: "再試行の待機中",
      model_unbound: "モデル設定待ち",
      account_sign_in: "アカウントの再サインイン待ち",
      worker_slot: "空き Worker 待ち",
      image_revoked: "一時停止: ベースイメージ失効",
      image_malware: "停止: ベースイメージでマルウェア検出",
      image_check: "ベースイメージの検査待ち",
    },
    board: {
      announcement: "宣言",
      claim: "作業ロック",
      progress: "進捗報告",
      finding: "調査結果",
      handover: "引き継ぎ",
      question: "質問",
      candidate_submitted: "完了候補の提出",
      judge_defect: "判定での指摘事項",
      goal_revised: "ゴール改訂",
    },
    candidate: {
      pending_judgment: "判定中",
      queued: "判定待ち",
      superseded: "差し替え済み",
      accepted: "承認済み",
      defect_reported: "修正が必要",
      needs_human_decision: "判断待ち",
    },
    judgment: {
      investigating: "検証中",
      verdict_recorded: "判定記録済み",
      adopted: "採用済み",
      discarded: "破棄（試行回数に計上）",
      inconclusive: "判定不能",
    },
    judge: "ゴール判定",
    dreaming: "Dreaming",
    specialist: "タスク専用エージェント",
    aidash: "Aidash",
  },
);

/** What a Run does now, or what exactly it waits for. */
export const useRunState = (): ((
  run: Pick<TaskRun, "phase" | "wait_reason" | "wait_detail">,
) => string) => {
  const words = useCopy(taskWords);
  return (run) => {
    const wait = waitOf(run);
    return wait ? words.wait[wait] : words.phase[run.phase];
  };
};
