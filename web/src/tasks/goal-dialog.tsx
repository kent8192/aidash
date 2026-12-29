import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { statusOf } from "../api/errors";
import { taskKey } from "../api/queries";
import { FormFooter, onSubmit } from "../components/form";
import { formClass, Hint, Notice } from "../components/patterns";
import { Textarea } from "../components/ui/textarea";
import { Field, localized, Modal, useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { useTask } from "./context";
import { currentGoal } from "./model";

const text = localized(
  {
    title: "Revise the Goal",
    help: "The new Goal takes effect when you approve it here. Submissions made for the current one are no longer judged, and judgments already started still count.",
    proposed:
      "This text comes from the conversation. Nothing changes until you approve it.",
    goal: "Goal",
    approve: (revision: number) => `Approve as revision ${revision}`,
    moved:
      "Someone revised the Goal while this was open. Read the newest revision, then decide again.",
  },
  {
    title: "ゴールの改訂",
    help: "ここで承認すると、新しいゴールが有効になります。今のゴールに対する提出物は判定されなくなり、すでに始まった判定も回数に数えます。",
    proposed:
      "会話から取り込んだ文章です。あなたが承認するまで、ゴールは変わりません。",
    goal: "ゴール",
    approve: (revision) => `第 ${revision} 版として承認`,
    moved:
      "この画面を開いている間にゴールが改訂されました。最新の版を読んでから、もう一度判断してください。",
  },
);

/** The Requester's explicit approval of a new Goal revision. */
export function GoalDialog({
  draft,
  close,
}: {
  /** What someone proposed in the conversation. */
  draft?: string;
  close: () => void;
}) {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  const { task } = useTask();
  const goal = currentGoal(task)?.text ?? "";
  // The revision the person had in front of them, whatever happens meanwhile.
  const [reviewed] = useState(task.current_goal_revision);
  const [value, setValue] = useState(draft ?? goal);
  const reload = () =>
    client.invalidateQueries({ queryKey: taskKey(workspace.id, task.id) });
  const revise = useMutation({
    mutationFn: () =>
      api.tasks.reviseGoal(workspace.id, task.id, {
        text: value.trim(),
        expected_revision: reviewed,
      }),
    onSuccess: async () => {
      close();
      await reload();
    },
    onError: (error) => {
      if (statusOf(error) === 409) void reload();
    },
  });
  const moved = task.current_goal_revision !== reviewed;
  return (
    <Modal title={copy.title} close={close} wide>
      <form className={formClass} onSubmit={onSubmit(() => revise.mutate())}>
        <Hint>{copy.help}</Hint>
        {draft !== undefined && <Notice>{copy.proposed}</Notice>}
        <Field label={copy.goal}>
          <Textarea
            required
            rows={12}
            value={value}
            onChange={(event) => setValue(event.target.value)}
          />
        </Field>
        {moved && <Notice tone="warning">{copy.moved}</Notice>}
        <FormFooter
          label={copy.approve(reviewed + 1)}
          pending={revise.isPending}
          disabled={moved || !value.trim() || value.trim() === goal.trim()}
          error={revise.error}
          cancel={close}
        />
      </form>
    </Modal>
  );
}
