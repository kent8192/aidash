import { useMutation, useQueryClient } from "@tanstack/react-query";
import { MessageCircleQuestion, RotateCcw, Square } from "lucide-react";
import { useState, type ReactNode } from "react";
import { toast } from "sonner";
import { api } from "../api/client";
import { queries, taskKey, workspaceKey } from "../api/queries";
import type { RunRedoResult, TaskRun } from "../api/types";
import { ConfirmDialog, FormFooter, onSubmit } from "../components/form";
import { formClass, Hint } from "../components/patterns";
import { Button } from "../components/ui/button";
import { Textarea } from "../components/ui/textarea";
import { Field, localized, Modal, useCopy } from "../ui";
import { composeMessage } from "./conversation-model";
import { MESSAGE_MAX } from "./model";

const text = localized(
  {
    label: (name: string) => `Actions for ${name}`,
    stop: "Stop this Run",
    stopTitle: (name: string) => `Stop ${name}?`,
    stopBody:
      "Only this Run ends; the other Runs of the Task go on. Its Work Claims are released at once, and the Artifacts it published stay.",
    stopped: (name: string) => `${name} was stopped`,
    redo: "Redo Run",
    redoTitle: (name: string) => `Redo ${name}?`,
    redoBody:
      "This Run ends, and a new Run of the same Agent starts over from the Goal, the Board and the published Artifacts. It doesn't take over the conversation or the private files of this Run.",
    redone: (name: string) => `A new Run of ${name} started`,
    ask: "Ask Agent",
    askTitle: (name: string) => `Ask ${name}`,
    question: "Question",
    askHint:
      "It is posted to the Task conversation, and the Agent reads it on its next turn.",
    send: "Send question",
    asked: "Question sent to the Task conversation",
  },
  {
    label: (name) => `${name} への操作`,
    stop: "この Run だけ止める",
    stopTitle: (name) => `${name} を止めますか？`,
    stopBody:
      "この Run だけが終了し、タスクのほかの Run は作業を続けます。保持中の作業ロックはすぐに解放され、公開済みの成果物は残ります。",
    stopped: (name) => `${name} を止めました`,
    redo: "やり直す",
    redoTitle: (name) => `${name} をやり直しますか？`,
    redoBody:
      "この Run を終了し、同じエージェントの新しい Run がゴール・ボード・公開済みの成果物から始め直します。この Run の会話と作業中のファイルは引き継ぎません。",
    redone: (name) => `${name} の新しい Run を開始しました`,
    ask: "本人に聞く",
    askTitle: (name) => `${name} に聞く`,
    question: "質問",
    askHint: "タスクの会話に投稿され、エージェントは次のターンで読みます。",
    send: "質問を送る",
    asked: "タスクの会話に質問を投稿しました",
  },
);

export type RunTarget = {
  ws: string;
  task: string;
  id: string;
  role: TaskRun["role_kind"];
  name: string;
};

/**
 * What a person may do about one Run that still works. Whoever shows it has
 * checked that this person may decide about its Task.
 */
export function RunActions({
  run,
  redone,
  children,
}: {
  run: RunTarget;
  /** Gets the Run that took over. */
  redone?: (run: string) => void;
  /** More that can be done about it, in the same row. */
  children?: ReactNode;
}) {
  const copy = useCopy(text);
  const [doing, setDoing] = useState<"stop" | "redo" | "ask" | null>(null);
  const close = () => setDoing(null);
  const refresh = useRefresh(run);
  const { ws, task, id, name } = run;
  const stop = useMutation({
    mutationFn: () => api.tasks.stopRun(ws, task, id),
    onSuccess: async () => {
      await refresh();
      toast.success(copy.stopped(name));
      close();
    },
  });
  const redo = useMutation({
    mutationFn: () => api.tasks.redoRun(ws, task, id),
    onSuccess: async ({ new_run_id }: RunRedoResult) => {
      // The new Run has to be known before anyone can be led to it.
      await refresh();
      toast.success(copy.redone(name));
      close();
      redone?.(new_run_id);
    },
  });
  return (
    <div
      role="group"
      aria-label={copy.label(name)}
      className="flex min-w-0 flex-wrap gap-1.5"
    >
      <Button
        type="button"
        variant="outline"
        size="sm"
        onClick={() => setDoing("stop")}
      >
        <Square aria-hidden />
        {copy.stop}
      </Button>
      {/* The judge and Dreaming are started by the Task itself. */}
      {run.role === "participant" && (
        <Button
          type="button"
          variant="outline"
          size="sm"
          onClick={() => setDoing("redo")}
        >
          <RotateCcw aria-hidden />
          {copy.redo}
        </Button>
      )}
      <Button
        type="button"
        variant="outline"
        size="sm"
        onClick={() => setDoing("ask")}
      >
        <MessageCircleQuestion aria-hidden />
        {copy.ask}
      </Button>
      {children}
      {doing === "stop" && (
        <ConfirmDialog
          title={copy.stopTitle(name)}
          label={copy.stop}
          pending={stop.isPending}
          error={stop.error}
          confirm={() => stop.mutate()}
          close={() => {
            stop.reset();
            close();
          }}
        >
          <p>{copy.stopBody}</p>
        </ConfirmDialog>
      )}
      {doing === "redo" && (
        <ConfirmDialog
          title={copy.redoTitle(name)}
          label={copy.redo}
          pending={redo.isPending}
          error={redo.error}
          confirm={() => redo.mutate()}
          close={() => {
            redo.reset();
            close();
          }}
        >
          <p>{copy.redoBody}</p>
        </ConfirmDialog>
      )}
      {doing === "ask" && <AskDialog run={run} close={close} />}
    </div>
  );
}

/** Reads again whatever told about the Run. */
export function useRefresh({ ws, task }: Pick<RunTarget, "ws" | "task">) {
  const client = useQueryClient();
  return () =>
    Promise.all([
      client.invalidateQueries({ queryKey: taskKey(ws, task) }),
      client.invalidateQueries(queries.tasks(ws)),
      client.invalidateQueries({
        queryKey: [...workspaceKey(ws), "monitoring"],
      }),
      client.invalidateQueries(queries.inbox()),
    ]);
}

/** One question to one Run, which its Task's conversation keeps. */
function AskDialog({ run, close }: { run: RunTarget; close: () => void }) {
  const copy = useCopy(text);
  const client = useQueryClient();
  const [question, setQuestion] = useState("");
  const { ws, task, id, name } = run;
  const message = composeMessage(question, { to: "run", run: id });
  const ask = useMutation({
    mutationFn: () => api.messages.create(ws, task, message),
    onSuccess: () => {
      void client.invalidateQueries({ queryKey: taskKey(ws, task) });
      toast.success(copy.asked);
      close();
    },
  });
  return (
    <Modal title={copy.askTitle(name)} close={close}>
      <form className={formClass} onSubmit={onSubmit(() => ask.mutate())}>
        <Field label={copy.question}>
          <Textarea
            required
            rows={4}
            value={question}
            onChange={(event) => setQuestion(event.target.value)}
          />
        </Field>
        <Hint>{copy.askHint}</Hint>
        <FormFooter
          label={copy.send}
          pending={ask.isPending}
          disabled={!question.trim() || message.body.length > MESSAGE_MAX}
          error={ask.error}
          cancel={close}
        />
      </form>
    </Modal>
  );
}
