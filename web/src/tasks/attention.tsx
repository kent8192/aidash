import { useQuery } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { queries } from "../api/queries";
import { decisionsByTask } from "../approvals/model";
import { Notice } from "../components/patterns";
import { Button } from "../components/ui/button";
import { localized, useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { openQuestion } from "./candidates-model";
import { useTask } from "./context";
import { attentionOf } from "./model";

const text = localized(
  {
    approvals: (count: number) =>
      count === 1
        ? "One external call of this Task waits for a decision."
        : `${count} external calls of this Task wait for a decision.`,
    openApprovals: "Open approvals",
    judge: "The Goal judge needs an answer",
    judgeHelp:
      "Answer in the conversation, or revise the Goal. The Requester's answer settles the question, not the Goal: the judge still decides whether it is met.",
    answer: "Answer",
    revise: "Revise Goal",
    judgments: (count: number) =>
      `This Task has used all ${count} of its judgments, so no result can be accepted any more. Artifacts stay available; start a new Task to continue.`,
    reviews:
      "Every Agent left the Task, and the ones that looked again found nothing more to do. Revise the Goal to say what is still missing, or stop the Task.",
    waiting:
      "This Task waits for its Requester. Read the latest question in the conversation.",
  },
  {
    approvals: (count) =>
      `このタスクの外部操作 ${count} 件が判断を待っています。`,
    openApprovals: "承認を開く",
    judge: "ゴール判定者からの質問",
    judgeHelp:
      "会話で答えるか、ゴールを改訂してください。依頼者の回答で決まるのは質問の答えだけです。ゴールを満たしたかどうかは、引き続き判定者が判断します。",
    answer: "回答する",
    revise: "ゴールを改訂",
    judgments: (count) =>
      `判定の上限 ${count} 回を使い切ったため、これ以上は結果を採用できません。アーティファクトは引き続き使えます。続けるには新しいタスクを始めてください。`,
    reviews:
      "すべてのエージェントがタスクを離れ、見直しでも追加の作業は見つかりませんでした。足りない点をゴールに書いて改訂するか、タスクを停止してください。",
    waiting:
      "このタスクは依頼者の返答を待っています。会話の最新の質問を確認してください。",
  },
);

/** What this Task waits for a person to do, above all of its views. */
export function AttentionList({ answer }: { answer: () => void }) {
  const copy = useCopy(text);
  const { workspace } = useWorkspace();
  const { task, open, requester, reviseGoal } = useTask();
  const approvals = useQuery(queries.approvals(workspace.id)).data ?? [];
  const asks = open && task.status === "waiting_for_human";
  const candidates = useQuery({
    ...queries.candidates(workspace.id, task.id, open),
    enabled: asks,
  }).data;
  const judgments = useQuery({
    ...queries.judgments(workspace.id, task.id, open),
    enabled: asks,
  }).data;
  const reasons = attentionOf(task, {
    approvals: decisionsByTask(approvals).get(task.id) ?? 0,
    question:
      asks && candidates && judgments
        ? openQuestion(candidates, judgments)
        : null,
  });
  if (reasons.length === 0) return null;
  return (
    <div className="grid gap-2 border-b border-border px-4 py-3 md:px-6">
      {reasons.map((reason) => {
        switch (reason.kind) {
          case "approvals":
            return (
              <Notice key={reason.kind} tone="warning" role="status">
                {copy.approvals(reason.count)}{" "}
                <Link
                  to="/w/$ws/approvals"
                  params={{ ws: workspace.id }}
                  className="font-medium underline underline-offset-2"
                >
                  {copy.openApprovals}
                </Link>
              </Notice>
            );
          case "judge_question":
            return (
              <Notice key={reason.kind} tone="warning" role="status">
                <p className="font-semibold">{copy.judge}</p>
                <p className="mt-1 whitespace-pre-wrap text-[13px] text-foreground">
                  {reason.question}
                </p>
                <p className="mt-1 whitespace-pre-wrap">{reason.reason}</p>
                <p className="mt-1">{copy.judgeHelp}</p>
                <div className="mt-2 flex flex-wrap gap-2">
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    onClick={answer}
                  >
                    {copy.answer}
                  </Button>
                  {requester && (
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      onClick={() => reviseGoal()}
                    >
                      {copy.revise}
                    </Button>
                  )}
                </div>
              </Notice>
            );
          case "judgments_used":
            return (
              <Notice key={reason.kind} tone="warning" role="status">
                {copy.judgments(task.max_judgment_attempts)}
              </Notice>
            );
          case "reviews_used":
          case "waiting":
            return (
              <Notice key={reason.kind} tone="warning" role="status">
                {reason.kind === "waiting" ? copy.waiting : copy.reviews}
              </Notice>
            );
        }
      })}
    </div>
  );
}
