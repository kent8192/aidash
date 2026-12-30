import type {
  BoardEntryKind,
  CandidateStatus,
  Judgment,
  RunPhase,
  RunWaitReason,
  TaskRun,
  TaskStatus,
} from "../api/types";
import { localized, useCopy } from "../ui";

export type TaskWords = {
  status: Record<TaskStatus, string>;
  phase: Record<RunPhase, string>;
  /** Says more than the phase about a Run that waits. */
  wait: Record<RunWaitReason, string>;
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
    status: {
      active: "Working",
      waiting_for_human: "Waiting for a person",
      completed: "Goal met",
      stopped: "Stopped",
      failed: "Failed",
    },
    phase: {
      ready: "Waiting for a Worker",
      running: "Working",
      waiting_for_human: "Waiting for a person",
      waiting_for_operation: "Waiting for an outside service",
      retired: "Left the Task",
      completed: "Done",
      stopped: "Stopped",
      failed: "Failed",
    },
    wait: {
      human_question: "Waiting for an answer",
      external_operation: "Waiting for an outside service",
      consent: "Waiting for consent",
      budget: "Budget used up",
    },
    board: {
      announcement: "Announcement",
      claim: "Exclusive work",
      progress: "Progress",
      finding: "Finding",
      handover: "Handover",
      question: "Question",
      candidate_submitted: "Candidate submitted",
      judge_defect: "Defect found by the Goal judge",
      goal_revised: "Goal revised",
    },
    candidate: {
      pending_judgment: "Being judged",
      queued: "Waiting for judgment",
      superseded: "Replaced",
      accepted: "Goal met",
      defect_reported: "Defects reported",
      needs_human_decision: "Waiting for an answer",
    },
    judgment: {
      investigating: "Investigating",
      verdict_recorded: "Verdict recorded",
      adopted: "Verdict adopted",
      discarded: "Discarded, still counted",
      inconclusive: "Ended without a verdict",
    },
    judge: "Goal judge",
    dreaming: "Dreaming",
    specialist: "Specialist",
    aidash: "Aidash",
  },
  {
    status: {
      active: "作業中",
      waiting_for_human: "人の判断待ち",
      completed: "ゴール達成",
      stopped: "停止",
      failed: "失敗",
    },
    phase: {
      ready: "Worker の空き待ち",
      running: "作業中",
      waiting_for_human: "人の判断待ち",
      waiting_for_operation: "外部サービスの結果待ち",
      retired: "タスクから離脱",
      completed: "完了",
      stopped: "停止",
      failed: "失敗",
    },
    wait: {
      human_question: "回答待ち",
      external_operation: "外部サービスの結果待ち",
      consent: "同意待ち",
      budget: "予算切れで待機中",
    },
    board: {
      announcement: "告知",
      claim: "担当の宣言",
      progress: "進捗",
      finding: "発見",
      handover: "引き継ぎ",
      question: "質問",
      candidate_submitted: "完了候補の提出",
      judge_defect: "ゴール判定で見つかった不備",
      goal_revised: "ゴールの改訂",
    },
    candidate: {
      pending_judgment: "判定中",
      queued: "判定待ち",
      superseded: "差し替え済み",
      accepted: "ゴール達成",
      defect_reported: "不備あり",
      needs_human_decision: "回答待ち",
    },
    judgment: {
      investigating: "調査中",
      verdict_recorded: "判定を記録済み",
      adopted: "判定を採用",
      discarded: "破棄（回数には数えます）",
      inconclusive: "判定なしで終了",
    },
    judge: "ゴール判定者",
    dreaming: "Dreaming",
    specialist: "専門エージェント",
    aidash: "Aidash",
  },
);

/** What a Run does now, or what exactly it waits for. */
export function useRunState(): (
  run: Pick<TaskRun, "phase" | "wait_reason">,
) => string {
  const words = useCopy(taskWords);
  return ({ phase, wait_reason }) =>
    wait_reason ? words.wait[wait_reason] : words.phase[phase];
}
