import { useMutation, useQueryClient } from "@tanstack/react-query";
import { api } from "../api/client";
import { taskKey } from "../api/queries";
import type { NewMessage } from "../api/types";
import { FormFooter, onSubmit } from "../components/form";
import { formClass, pairClass } from "../components/patterns";
import { Input } from "../components/ui/input";
import { NativeSelect } from "../components/ui/native-select";
import { Textarea } from "../components/ui/textarea";
import { Field, localized, Modal, useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";
import type { JudgeQuestion } from "./candidates-model";
import { useTask } from "./context";
import {
  DEFAULT_JUDGMENT_ATTEMPTS,
  DEFAULT_REVIEW_ROUNDS,
  MESSAGE_MAX,
  usedLimits,
} from "./model";

const text = localized(
  {
    answerTitle: "Answer the Goal judge",
    kind: "Your answer is",
    choose: "Choose…",
    preference: "A choice of mine that the Goal leaves open",
    information: "Information the judge could not find",
    answer: "Answer",
    answerHint:
      "The judge examines the same submission again with this answer. Calling a result good enough does not meet the Goal; revise the Goal instead.",
    send: "Send answer",
    continueTitle: "Continue the Task",
    next: "What should happen next?",
    nextHint: "Every Agent on the Task reads this.",
    judgments: "More judgments",
    judgmentsHint: (used: number) => `${used} are used so far.`,
    reviews: "More look-again rounds",
    reviewsHint: "Each one starts fresh Agents after everyone has left.",
    continue: "Continue Task",
  },
  {
    answerTitle: "ゴール判定者に回答",
    kind: "回答の種類",
    choose: "選択してください",
    preference: "ゴールで決めていなかった点についての希望",
    information: "判定者が確認できなかった情報",
    answer: "回答",
    answerHint:
      "判定者は、この回答を踏まえて同じ提出物をもう一度調べます。「これで十分」と伝えてもゴールは達成されません。その場合はゴールを改訂してください。",
    send: "回答を送る",
    continueTitle: "タスクを続ける",
    next: "この先の進め方",
    nextHint: "タスクのすべてのエージェントが読みます。",
    judgments: "追加する判定の回数",
    judgmentsHint: (used) => `これまでに ${used} 回を使いました。`,
    reviews: "追加する見直しの回数",
    reviewsHint:
      "全員がタスクを離れるたびに、新しいエージェントが見直しを始めます。",
    continue: "タスクを続ける",
  },
);

/** Sends words that settle what the Task waits for. */
function useRespond(close: () => void) {
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  const { task } = useTask();
  return useMutation({
    mutationFn: (message: NewMessage) =>
      api.messages.create(workspace.id, task.id, message),
    onSuccess: close,
    // A refusal means that somebody else settled it meanwhile.
    onSettled: () =>
      client.invalidateQueries({ queryKey: taskKey(workspace.id, task.id) }),
  });
}

/** The question stays the one the person read, whatever is asked meanwhile. */
export function AnswerDialog({
  asked,
  close,
}: {
  asked: JudgeQuestion;
  close: () => void;
}) {
  const copy = useCopy(text);
  const respond = useRespond(close);
  return (
    <Modal title={copy.answerTitle} close={close}>
      <form
        className={formClass}
        onSubmit={onSubmit((form) =>
          respond.mutate({
            body: String(form.get("answer")),
            response: {
              kind:
                form.get("kind") === "preference"
                  ? "preference"
                  : "information",
              candidate_id: asked.candidate_id,
            },
          }),
        )}
      >
        <div className="grid gap-1 border-l-2 border-warning/60 pl-3">
          <p className="whitespace-pre-wrap text-[13px] font-medium [overflow-wrap:anywhere]">
            {asked.question}
          </p>
          <p className="whitespace-pre-wrap text-xs text-muted-foreground [overflow-wrap:anywhere]">
            {asked.reason}
          </p>
        </div>
        <Field label={copy.kind}>
          <NativeSelect name="kind" required defaultValue="">
            <option value="">{copy.choose}</option>
            <option value="preference">{copy.preference}</option>
            <option value="information">{copy.information}</option>
          </NativeSelect>
        </Field>
        <Field label={copy.answer} hint={copy.answerHint}>
          <Textarea name="answer" required rows={5} maxLength={MESSAGE_MAX} />
        </Field>
        <FormFooter
          label={copy.send}
          pending={respond.isPending}
          error={respond.error}
          cancel={close}
        />
      </form>
    </Modal>
  );
}

/** Lets a waiting Task go on, with more room in the limits it used up. */
export function ContinueDialog({ close }: { close: () => void }) {
  const copy = useCopy(text);
  const { task } = useTask();
  const respond = useRespond(close);
  const used = usedLimits(task);
  return (
    <Modal title={copy.continueTitle} close={close}>
      <form
        className={formClass}
        onSubmit={onSubmit((form) =>
          respond.mutate({
            body: String(form.get("next")),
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
          }),
        )}
      >
        <Field label={copy.next} hint={copy.nextHint}>
          <Textarea name="next" required rows={5} maxLength={MESSAGE_MAX} />
        </Field>
        {(used.judgments || used.reviews) && (
          <div className={pairClass}>
            {used.judgments && (
              <Field
                label={copy.judgments}
                hint={copy.judgmentsHint(task.started_judgment_attempts)}
              >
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
              <Field label={copy.reviews} hint={copy.reviewsHint}>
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
          pending={respond.isPending}
          error={respond.error}
          cancel={close}
        />
      </form>
    </Modal>
  );
}
