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
      "Only the Task Requester or a Tenant Administrator can submit a response.",
    answer: "Response",
    send: "Send response",
    sent: "Response sent.",
    kind: "Response type",
    information: "Missing factual information",
    preference: "Preference not specified in Goal",
    judgeHint:
      "The Goal Judge will re-evaluate the same candidate using this response. To accept partial results as-is, revise the Goal instead.",
    revise: "Revise Goal",
    runHint:
      "Only this Run is paused for your reply; peer Runs continue working.",
    judgments: (count: number) =>
      `All ${count} judgment attempts have been used. Increase the limit to evaluate further candidates.`,
    reviews:
      "All Participants have retired and review rounds found no remaining work. Allow additional review rounds to launch fresh Participants.",
    waiting:
      "Check the latest prompt in the conversation and provide guidance to resume.",
    next: "Instructions for resuming",
    nextHint: "Visible to all Participants in this Task.",
    goOn: "Resume work on the Task.",
    moreJudgments: "Additional judgment attempts",
    moreReviews: "Additional review rounds",
    continue: "Resume Task",
    continued: "Task resumed.",
  },
  {
    othersDecide:
      "回答できるのはタスクの依頼者、またはテナントのオーナー・管理者のみです。",
    answer: "回答内容",
    send: "回答を送信",
    sent: "回答を送信しました。",
    kind: "回答の種別",
    information: "判定者が確認できなかった事実情報",
    preference: "ゴールに未記載の選好・方針",
    judgeHint:
      "ゴール判定はこの回答を踏まえて同じ完了候補を再検証します。現状の結果で完了とする場合は、回答ではなくゴールを改訂してください。",
    revise: "ゴールを改訂",
    runHint:
      "この Run のみが回答を待っています。他の Run は並行して作業を続けます。",
    judgments: (count) =>
      `ゴール判定の上限（${count} 回）に達しました。結果を確定するには上限を追加してください。`,
    reviews:
      "すべての参加者が離脱し、見直しラウンドでも残作業は見つかりませんでした。新しい参加者を投入するには見直し回数を追加してください。",
    waiting: "会話内の最新の確認事項を読み、次の進め方を指示してください。",
    next: "再開時の指示",
    nextHint: "タスクに参加するすべてのエージェントに共有されます。",
    goOn: "タスクの作業を再開してください。",
    moreJudgments: "追加する判定回数",
    moreReviews: "追加する見直し回数",
    continue: "タスクを再開",
    continued: "タスクを再開しました。",
  },
);
type Finish = (done?: string) => void;

/** Sends words that settle what the Task waits for. */
const useSettle = () => {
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
};
const useDecides = (): boolean => {
  const { workspace, identity } = useWorkspace();
  const { task } = useTask();
  return mayDecide(task, workspace, identity);
};

/** The answer to a question of the Goal judge about one submission. */
export const JudgeAnswer = ({
  asked,
  finish,
}: {
  asked: JudgeQuestion;
  finish: Finish;
}) => {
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
};

/** The answer to what one Run asked. Only a reply to it wakes that Run. */
export const RunAnswer = ({
  asked,
  finish,
}: {
  asked: Message;
  finish: Finish;
}) => {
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
};

/** Lets a waiting Task go on, with more room in the limits it used up. */
export const ContinueAnswer = ({
  used,
  finish,
}: {
  used: UsedLimits;
  finish: Finish;
}) => {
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
};
