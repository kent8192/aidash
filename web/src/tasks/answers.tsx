import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { queries, taskKey } from "../api/queries";
import type { Message, NewMessage } from "../api/types";
import { FormFooter, onSubmit } from "../components/form";
import { Hint, pairClass } from "../components/patterns";
import { Button } from "../components/ui/button";
import { Input } from "../components/ui/input";
import { NativeSelect } from "../components/ui/native-select";
import { Textarea } from "../components/ui/textarea";
import { Field, localized, useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";
import type { JudgeQuestion } from "./candidates-model";
import { useTask } from "./context";
import { ArtifactLinks, MessageBody } from "./message";
import {
  answerKey,
  DEFAULT_JUDGMENT_ATTEMPTS,
  DEFAULT_REVIEW_ROUNDS,
  mayDecide,
  MESSAGE_MAX,
  type UsedLimits,
} from "./model";

const text = localized(
  {
    othersDecide:
      "Only the Requester of the Task or an administrator of the Tenant can answer.",
    answer: "Answer",
    send: "Send answer",
    sent: "Answer sent.",
    kind: "Your answer is",
    information: "Information that the judge could not find",
    preference: "A choice of mine that the Goal leaves open",
    judgeHint:
      "The judge examines the same submission again with this answer. If the result is good enough for you as it is, revise the Goal instead.",
    revise: "Revise Goal",
    runHint: "Only this Run waits for the answer. The others go on.",
    judgments: (count: number) =>
      `This Task has used all ${count} of its judgments. No result can be accepted until more are allowed.`,
    reviews:
      "Every Agent left the Task, and the ones that looked again found nothing more to do. Fresh Agents start only when more rounds are allowed.",
    waiting:
      "Read the latest question in the conversation, then say how to go on.",
    next: "What should happen next?",
    nextHint: "Every Agent on the Task reads this.",
    goOn: "Go on with the Task.",
    moreJudgments: "More judgments",
    moreReviews: "More look-again rounds",
    continue: "Continue Task",
    continued: "The Task goes on.",
  },
  {
    othersDecide:
      "回答できるのは、タスクの依頼者か、テナントのオーナーと管理者だけです。",
    answer: "回答",
    send: "回答を送る",
    sent: "回答を送りました。",
    kind: "回答の種類",
    information: "判定者が確認できなかった情報",
    preference: "ゴールで決めていなかった点についての希望",
    judgeHint:
      "判定者は、この回答を踏まえて同じ提出物をもう一度調べます。今の結果で十分な場合は、回答ではなくゴールを改訂してください。",
    revise: "ゴールを改訂",
    runHint:
      "回答を待っているのは、この Run だけです。ほかの Run の作業は進みます。",
    judgments: (count) =>
      `判定の上限 ${count} 回を使い切りました。回数を増やすまで、結果は採用できません。`,
    reviews:
      "すべてのエージェントがタスクを離れ、見直しでも追加の作業は見つかりませんでした。新しいエージェントが作業を始めるのは、見直しの回数を増やしたときだけです。",
    waiting: "会話の最新の質問を確認し、進め方を書いてください。",
    next: "この先の進め方",
    nextHint: "タスクのすべてのエージェントが読みます。",
    goOn: "作業を続けてください。",
    moreJudgments: "追加する判定の回数",
    moreReviews: "追加する見直しの回数",
    continue: "タスクを続ける",
    continued: "タスクを再開しました。",
  },
);
type Finish = (done?: string) => void;

/** Sends words that settle what the Task waits for. */
function useSettle() {
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  const { task } = useTask();
  return useMutation({
    mutationKey: answerKey(task.id),
    mutationFn: (message: NewMessage) =>
      api.messages.create(workspace.id, task.id, message),
    // A refusal means that somebody else settled it meanwhile.
    onSettled: () => {
      void client.invalidateQueries({
        queryKey: taskKey(workspace.id, task.id),
      });
      void client.invalidateQueries(queries.inbox());
    },
  });
}
function useDecides(): boolean {
  const { workspace, identity } = useWorkspace();
  const { task } = useTask();
  return mayDecide(task, workspace, identity);
}

/** The answer to a question of the Goal judge about one submission. */
export function JudgeAnswer({
  asked,
  finish,
}: {
  asked: JudgeQuestion;
  finish: Finish;
}) {
  const copy = useCopy(text);
  const { requester, reviseGoal } = useTask();
  const settle = useSettle();
  const decides = useDecides();
  return (
    <>
      <p className="whitespace-pre-wrap text-[13px] font-medium [overflow-wrap:anywhere]">
        {asked.question}
      </p>
      <p className="whitespace-pre-wrap text-xs text-muted-foreground [overflow-wrap:anywhere]">
        {asked.reason}
      </p>
      {decides ? (
        <form
          className="grid min-w-0 gap-3"
          onSubmit={onSubmit((form) =>
            settle.mutate(
              {
                body: String(form.get("answer")),
                response: {
                  kind:
                    form.get("kind") === "preference"
                      ? "preference"
                      : "information",
                  candidate_id: asked.candidate_id,
                },
              },
              { onSuccess: () => finish(copy.sent) },
            ),
          )}
        >
          <Field label={copy.answer} hint={copy.judgeHint}>
            <Textarea name="answer" required rows={3} maxLength={MESSAGE_MAX} />
          </Field>
          <Field label={copy.kind}>
            <NativeSelect name="kind" defaultValue="information">
              <option value="information">{copy.information}</option>
              <option value="preference">{copy.preference}</option>
            </NativeSelect>
          </Field>
          <FormFooter
            label={copy.send}
            pending={settle.isPending}
            error={settle.error}
          >
            {requester && (
              <Button
                type="button"
                variant="outline"
                onClick={() => reviseGoal()}
              >
                {copy.revise}
              </Button>
            )}
          </FormFooter>
        </form>
      ) : (
        <Hint>{copy.othersDecide}</Hint>
      )}
    </>
  );
}

/** The answer to what one Run asked. Only a reply to it wakes that Run. */
export function RunAnswer({
  asked,
  finish,
}: {
  asked: Message;
  finish: Finish;
}) {
  const copy = useCopy(text);
  const settle = useSettle();
  const decides = useDecides();
  return (
    <>
      <MessageBody message={asked} />
      <ArtifactLinks refs={asked.artifact_refs} />
      {decides ? (
        <form
          className="grid min-w-0 gap-3"
          onSubmit={onSubmit((form) =>
            settle.mutate(
              { body: String(form.get("answer")), reply_to_id: asked.id },
              { onSuccess: () => finish(copy.sent) },
            ),
          )}
        >
          <Field label={copy.answer} hint={copy.runHint}>
            <Textarea name="answer" required rows={3} maxLength={MESSAGE_MAX} />
          </Field>
          <FormFooter
            label={copy.send}
            pending={settle.isPending}
            error={settle.error}
          />
        </form>
      ) : (
        <Hint>{copy.othersDecide}</Hint>
      )}
    </>
  );
}

/** Lets a waiting Task go on, with more room in the limits it used up. */
export function ContinueAnswer({
  used,
  finish,
}: {
  used: UsedLimits;
  finish: Finish;
}) {
  const copy = useCopy(text);
  const { task } = useTask();
  const settle = useSettle();
  const decides = useDecides();
  const [next, setNext] = useState(copy.goOn);
  return (
    <>
      {used.judgments && (
        <p className="text-[13px]">
          {copy.judgments(task.max_judgment_attempts)}
        </p>
      )}
      {used.reviews && <p className="text-[13px]">{copy.reviews}</p>}
      {!used.judgments && !used.reviews && (
        <p className="text-[13px]">{copy.waiting}</p>
      )}
      {decides ? (
        <form
          className="grid min-w-0 gap-3"
          onSubmit={onSubmit((form) =>
            settle.mutate(
              {
                body: next.trim(),
                // Runs hear of the Board, also those that join to look again.
                board_kind: "announcement",
                response: {
                  kind: "continue",
                  allow: {
                    ...(used.judgments && {
                      judgment_attempts: Number(form.get("judgments")),
                    }),
                    ...(used.reviews && {
                      review_rounds: Number(form.get("reviews")),
                    }),
                  },
                },
              },
              { onSuccess: () => finish(copy.continued) },
            ),
          )}
        >
          <Field label={copy.next} hint={copy.nextHint}>
            <Textarea
              required
              rows={2}
              maxLength={MESSAGE_MAX}
              value={next}
              onChange={({ target }) => setNext(target.value)}
            />
          </Field>
          {(used.judgments || used.reviews) && (
            <div className={pairClass}>
              {used.judgments && (
                <Field label={copy.moreJudgments}>
                  <Input
                    name="judgments"
                    type="number"
                    required
                    min={1}
                    defaultValue={DEFAULT_JUDGMENT_ATTEMPTS}
                  />
                </Field>
              )}
              {used.reviews && (
                <Field label={copy.moreReviews}>
                  <Input
                    name="reviews"
                    type="number"
                    required
                    min={1}
                    defaultValue={DEFAULT_REVIEW_ROUNDS}
                  />
                </Field>
              )}
            </div>
          )}
          <FormFooter
            label={copy.continue}
            pending={settle.isPending}
            disabled={!next.trim()}
            error={settle.error}
          />
        </form>
      ) : (
        <Hint>{copy.othersDecide}</Hint>
      )}
    </>
  );
}
