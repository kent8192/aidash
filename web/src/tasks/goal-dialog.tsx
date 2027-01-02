import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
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
    title: "Revise Goal",
    help: "Approving publishes a new Goal revision. Pending and queued candidates for earlier revisions are invalidated, though started judgment attempts still count.",
    proposed:
      "Pre-filled from a conversation message. Nothing changes until you explicitly approve below.",
    goal: "Goal statement",
    approve: (revision: number) => `Approve as rev ${revision}`,
    moved:
      "The Goal was revised while this dialog was open. Review the newest revision before saving.",
  },
  {
    title: "ゴールを改訂",
    help: "承認すると新しいゴールバージョンが確定します。旧バージョン向けの待機中・判定中の完了候補は無効化されます（開始済みの判定回数は消費されます）。",
    proposed:
      "会話メッセージから引用したドラフトです。承認するまでゴールは変更されません。",
    goal: "ゴール本文",
    approve: (revision) => `v${revision} として承認`,
    moved:
      "編集中に別の操作でゴールが改訂されました。最新バージョンを確認してから再度実行してください。",
  },
);

/** The Requester's explicit approval of a new Goal revision. */
export const GoalDialog = ({
  draft,
  close,
}: {
  /** What someone proposed in the conversation. */
  draft?: string;
  close: () => void;
}) => {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  const { task } = useTask();
  const goal = currentGoal(task)?.text ?? "";
  // The revision the person had in front of them, whatever happens meanwhile.
  const [reviewed] = useState(task.current_goal_revision);
  const [value, setValue] = useState(draft ?? goal);
  const revise = useMutation({
    mutationFn: () =>
      api.tasks.reviseGoal(workspace.id, task.id, {
        text: value.trim(),
        expected_revision: reviewed,
      }),
    onSuccess: close,
    // A refusal can mean that somebody else revised it first.
    onSettled: () =>
      client.invalidateQueries({ queryKey: taskKey(workspace.id, task.id) }),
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
};
