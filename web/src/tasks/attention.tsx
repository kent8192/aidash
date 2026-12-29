import { useQuery } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { useState } from "react";
import { queries } from "../api/queries";
import { decisionsByTask } from "../approvals/model";
import { Notice } from "../components/patterns";
import { Button } from "../components/ui/button";
import { localized, useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { openQuestion, type JudgeQuestion } from "./candidates-model";
import { useTask } from "./context";
import { attentionOf, mayDecide } from "./model";
import { AnswerDialog, ContinueDialog } from "./respond-dialogs";

const text = localized(
  {
    approvals: (count: number) =>
      count === 1
        ? "One external call of this Task waits for a decision."
        : `${count} external calls of this Task wait for a decision.`,
    openApprovals: "Open approvals",
    judge: "The Goal judge needs an answer",
    judgeHelp:
      "The Requester or the Owner answers here; a message in the conversation does not count as the answer. The answer settles the question, not the Goal: the judge still decides whether it is met.",
    answer: "Answer",
    revise: "Revise Goal",
    judgments: (count: number) =>
      `This Task has used all ${count} of its judgments. No result can be accepted until more are allowed.`,
    reviews:
      "Every Agent left the Task, and the ones that looked again found nothing more to do. Fresh Agents start only when more rounds are allowed.",
    waiting:
      "This Task waits for its Requester. Read the latest question in the conversation.",
    othersDecide: "Only the Requester or the Owner can continue it.",
    continue: "Continue Task",
  },
  {
    approvals: (count) =>
      `このタスクの外部操作 ${count} 件が判断を待っています。`,
    openApprovals: "承認を開く",
    judge: "ゴール判定者からの質問",
    judgeHelp:
      "依頼者かワークスペースのオーナーが、ここから回答します。会話に書いただけでは回答になりません。回答で決まるのは質問の答えだけで、ゴールを満たしたかどうかは引き続き判定者が判断します。",
    answer: "回答する",
    revise: "ゴールを改訂",
    judgments: (count) =>
      `判定の上限 ${count} 回を使い切りました。回数を増やすまで、結果は採用できません。`,
    reviews:
      "すべてのエージェントがタスクを離れ、見直しでも追加の作業は見つかりませんでした。新しいエージェントが作業を始めるのは、見直しの回数を増やしたときだけです。",
    waiting:
      "このタスクは依頼者の返答を待っています。会話の最新の質問を確認してください。",
    othersDecide: "続けられるのは、依頼者かワークスペースのオーナーだけです。",
    continue: "タスクを続ける",
  },
);

/** What this Task waits for a person to do, above all of its views. */
export function AttentionList() {
  const copy = useCopy(text);
  const { workspace, identity } = useWorkspace();
  const { task, open, requester, reviseGoal } = useTask();
  const [answering, setAnswering] = useState<JudgeQuestion>();
  const [continuing, setContinuing] = useState(false);
  const approvals = useQuery(queries.approvals(workspace.id)).data ?? [];
  // A question can stay open while the judge takes up another submission.
  const candidates = useQuery({
    ...queries.candidates(workspace.id, task.id, open),
    enabled: open,
  });
  const judgments = useQuery({
    ...queries.judgments(workspace.id, task.id, open),
    enabled: open,
  });
  const reasons = attentionOf(task, {
    approvals: decisionsByTask(approvals).get(task.id) ?? 0,
    question:
      candidates.isPending || judgments.isPending
        ? undefined
        : openQuestion(candidates.data ?? [], judgments.data ?? []),
  });
  const decides = mayDecide(task, workspace, identity);
  return (
    <>
      {reasons.length > 0 && (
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
                    {decides && (
                      <div className="mt-2 flex flex-wrap gap-2">
                        <Button
                          type="button"
                          variant="outline"
                          size="sm"
                          onClick={() => setAnswering(reason)}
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
                    )}
                  </Notice>
                );
              case "paused":
                return (
                  <Notice key={reason.kind} tone="warning" role="status">
                    {reason.judgments && (
                      <p>{copy.judgments(task.max_judgment_attempts)}</p>
                    )}
                    {reason.reviews && <p>{copy.reviews}</p>}
                    {!reason.judgments && !reason.reviews && (
                      <p>{copy.waiting}</p>
                    )}
                    {decides ? (
                      <Button
                        type="button"
                        variant="outline"
                        size="sm"
                        className="mt-2"
                        onClick={() => setContinuing(true)}
                      >
                        {copy.continue}
                      </Button>
                    ) : (
                      <p>{copy.othersDecide}</p>
                    )}
                  </Notice>
                );
            }
          })}
        </div>
      )}
      {answering && (
        <AnswerDialog asked={answering} close={() => setAnswering(undefined)} />
      )}
      {continuing && <ContinueDialog close={() => setContinuing(false)} />}
    </>
  );
}
