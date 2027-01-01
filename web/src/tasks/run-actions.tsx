import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  MessageCircleQuestion,
  Pause,
  Play,
  RotateCcw,
  SendHorizontal,
  Square,
} from "lucide-react";
import {
  useId,
  useLayoutEffect,
  useRef,
  useState,
  type ReactNode,
  type RefObject,
} from "react";
import { toast } from "sonner";
import { api } from "../api/client";
import { messageOf } from "../api/errors";
import { queries, taskKey, workspaceKey } from "../api/queries";
import type { Message, NewMessage, RunRedoResult, TaskRun } from "../api/types";
import { ConfirmDialog, Loaded, onSubmit } from "../components/form";
import { Alert, Hint } from "../components/patterns";
import { Button } from "../components/ui/button";
import { composerClass, composerInputClass } from "../components/ui/control";
import { formatDateTime } from "../format";
import { inComposition } from "../ime";
import { cn } from "../lib/utils";
import { usePeople } from "../people";
import { localized, Modal, useCopy, useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { composeMessage, threadWith, unsent } from "./conversation-model";
import { taskWords } from "./copy";
import { AddressBadges, MentionPill, MessageText } from "./message";
import { MESSAGE_MAX } from "./model";
import { useRuns } from "./use-runs";

const text = localized(
  {
    label: (name: string) => `Actions for ${name}`,
    stop: "Stop this Run",
    stopTitle: (name: string) => `Stop ${name}?`,
    stopBody:
      "Only this Run ends; the other Runs of the Task go on. Its Work Claims are released at once, and the Artifacts it published stay.",
    stopped: (name: string) => `${name} was stopped`,
    pause: "Pause Run",
    pauseTitle: (name: string) => `Pause ${name}?`,
    pauseBody:
      "Execution stops, a Scratch checkpoint is saved, and the Execution Pod is released immediately. Resume this Run whenever you want it to continue.",
    paused: (name: string) => `${name} was paused`,
    resume: "Resume Run",
    resumed: (name: string) => `${name} was resumed`,
    redo: "Redo Run",
    redoTitle: (name: string) => `Redo ${name}?`,
    redoBody:
      "This Run ends, and a new Run of the same Agent starts over from the Goal, the Board and the published Artifacts. It doesn't take over the conversation or the private files of this Run.",
    redone: (name: string) => `A new Run of ${name} started`,
    ask: "Ask Agent",
    askTitle: (name: string) => `Ask ${name}`,
    threadLog: (name: string) => `Messages with ${name}`,
    emptyThread: (name: string) =>
      `No direct messages with ${name} yet. Send a message below — it will be delivered on the next turn.`,
    messageLabel: "Message",
    messagePlaceholder: (name: string) => `Message @${name}…`,
    keysHint: "Enter to send · Shift+Enter for new line",
    askHint: "Posted to the Task conversation and addressed to this Run.",
    send: "Send",
    you: "You",
  },
  {
    label: (name) => `${name} への操作`,
    stop: "この Run だけ止める",
    stopTitle: (name) => `${name} を止めますか？`,
    stopBody:
      "この Run だけが終了し、タスクのほかの Run は作業を続けます。保持中の作業ロックはすぐに解放され、公開済みの成果物は残ります。",
    stopped: (name) => `${name} を止めました`,
    pause: "一時停止",
    pauseTitle: (name) => `${name} を一時停止しますか？`,
    pauseBody:
      "実行を止めて Scratch チェックポイントを保存し、実行 Pod をすぐに解放します。いつでも再開できます。",
    paused: (name) => `${name} を一時停止しました`,
    resume: "再開",
    resumed: (name) => `${name} を再開しました`,
    redo: "やり直す",
    redoTitle: (name) => `${name} をやり直しますか？`,
    redoBody:
      "この Run を終了し、同じエージェントの新しい Run がゴール・ボード・公開済みの成果物から始め直します。この Run の会話と作業中のファイルは引き継ぎません。",
    redone: (name) => `${name} の新しい Run を開始しました`,
    ask: "本人に聞く",
    askTitle: (name) => `${name} に聞く`,
    threadLog: (name) => `${name} とのやり取り`,
    emptyThread: (name) =>
      `まだ ${name} とのやり取りはありません。下の入力欄からメッセージを送ると、次のターンで本人に届きます。`,
    messageLabel: "メッセージ",
    messagePlaceholder: (name) => `@${name} にメッセージを送る…`,
    keysHint: "Enter で送信 · Shift+Enter で改行",
    askHint: "タスクの会話に投稿し、この Run に通知します。",
    send: "送信",
    you: "あなた",
  },
);

export type RunTarget = {
  ws: string;
  task: string;
  id: string;
  role: TaskRun["role_kind"];
  name: string;
  paused?: boolean;
};

/**
 * What a person may do about one Run that still works. Whoever shows it has
 * checked that this person may decide about its Task.
 */
export const RunActions = ({
  run,
  redone,
  children,
}: {
  run: RunTarget;
  /** Gets the Run that took over. */
  redone?: (run: string) => void;
  /** More that can be done about it, in the same row. */
  children?: ReactNode;
}) => {
  const copy = useCopy(text);
  const [doing, setDoing] = useState<"stop" | "pause" | "redo" | "ask" | null>(
    null,
  );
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
  const pause = useMutation({
    mutationFn: () => api.tasks.pauseRun(ws, task, id),
    onSuccess: async () => {
      await refresh();
      toast.success(copy.paused(name));
      close();
    },
  });
  const resume = useMutation({
    mutationFn: () => api.tasks.resumeRun(ws, task, id),
    onSuccess: async () => {
      await refresh();
      toast.success(copy.resumed(name));
    },
    onError: (error) => {
      toast.error(messageOf(error));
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
      {run.paused === false && (
        <Button
          type="button"
          variant="outline"
          size="sm"
          onClick={() => setDoing("pause")}
        >
          <Pause aria-hidden />
          {copy.pause}
        </Button>
      )}
      {run.paused === true && (
        <Button
          type="button"
          variant="outline"
          size="sm"
          disabled={resume.isPending}
          onClick={() => resume.mutate()}
        >
          <Play aria-hidden />
          {copy.resume}
        </Button>
      )}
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
      {run.role === "participant" && (
        <Button
          type="button"
          variant="outline"
          size="sm"
          onClick={() => setDoing("ask")}
        >
          <MessageCircleQuestion aria-hidden />
          {copy.ask}
        </Button>
      )}
      {children}
      {doing === "pause" && (
        <ConfirmDialog
          title={copy.pauseTitle(name)}
          label={copy.pause}
          pending={pause.isPending}
          error={pause.error}
          confirm={() => pause.mutate()}
          close={() => {
            pause.reset();
            close();
          }}
        >
          <p>{copy.pauseBody}</p>
        </ConfirmDialog>
      )}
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
};

/** Reads again whatever told about the Run. */
export const useRefresh = ({ ws, task }: Pick<RunTarget, "ws" | "task">) => {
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
};

/**
 * What was said with one Run, and a box to say more. It opens outside of the
 * Task's page too, so it reads the Task by itself.
 */
const AskDialog = ({ run, close }: { run: RunTarget; close: () => void }) => {
  const copy = useCopy(text);
  const { ws, task, id, name } = run;
  const messages = useQuery(queries.messages(ws, task, true));
  const input = useRef<HTMLTextAreaElement>(null);
  return (
    <Modal title={copy.askTitle(name)} close={close} initialFocus={input}>
      <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1">
        <span aria-hidden className="size-2 shrink-0 rounded-full bg-success" />
        <span className="min-w-0 text-[13px]">
          <MentionPill name={name} />
        </span>
        <Hint>{copy.askHint}</Hint>
      </div>
      <Loaded query={messages}>
        {(loaded) => <Thread run={run} messages={threadWith(id, loaded)} />}
      </Loaded>
      <ThreadComposer run={run} input={input} />
    </Modal>
  );
};

const Thread = ({ run, messages }: { run: RunTarget; messages: Message[] }) => {
  const copy = useCopy(text);
  const words = useCopy(taskWords);
  const { locale } = useI18n();
  const { identity } = useWorkspace();
  const people = usePeople();
  const { data: task } = useQuery(queries.task(run.ws, run.task));
  const { names } = useRuns(task?.runs ?? []);
  const log = useRef<HTMLDivElement>(null);
  const newest = messages.at(-1)?.id;
  useLayoutEffect(() => {
    const element = log.current;
    if (element) element.scrollTop = element.scrollHeight;
  }, [newest]);
  // Whoever opened this may call the Run by another name than its Task does.
  const runName = (id: string) =>
    id === run.id ? run.name : (names.get(id) ?? null);
  const personName = (id: string) =>
    id === identity ? copy.you : people.nameOf(id);
  const authorName = (message: Message) => {
    switch (message.author_kind) {
      case "run":
        return runName(message.author_id) ?? "…";
      case "person":
        return personName(message.author_id);
      case "system":
        return words.aidash;
    }
  };
  return (
    <div
      ref={log}
      role="log"
      aria-label={copy.threadLog(run.name)}
      className="max-h-[45dvh] min-h-32 min-w-0 overflow-y-auto rounded-lg border border-border bg-surface"
    >
      {messages.length === 0 && (
        <Hint className="px-3 py-2.5">{copy.emptyThread(run.name)}</Hint>
      )}
      {messages.map((message) => (
        <article key={message.id} className="grid min-w-0 gap-0.5 px-3 py-2">
          <header className="flex min-w-0 items-baseline gap-2">
            <span className="min-w-0 truncate text-[13px] font-semibold text-foreground">
              {authorName(message)}
            </span>
            <time
              dateTime={message.created_at}
              className="shrink-0 font-mono text-[11px] text-faint"
            >
              {formatDateTime(message.created_at, locale)}
            </time>
          </header>
          <AddressBadges message={message} runName={runName} />
          <MessageText
            message={message}
            nameOf={(id) =>
              runName(id) ?? (people.isMember(id) ? personName(id) : null)
            }
          />
        </article>
      ))}
    </div>
  );
};

const ThreadComposer = ({
  run: { ws, task, id, name },
  input,
}: {
  run: RunTarget;
  input: RefObject<HTMLTextAreaElement | null>;
}) => {
  const copy = useCopy(text);
  const client = useQueryClient();
  const keys = useId();
  const [draft, setDraft] = useState("");
  const message = composeMessage(draft, { to: "run", run: id });
  const send = useMutation({
    mutationFn: ({ message }: { message: NewMessage; sent: string }) =>
      api.messages.create(ws, task, message),
    onSuccess: (_, { sent }) => {
      setDraft((current) => unsent(current, sent));
      input.current?.focus();
      return client.invalidateQueries({ queryKey: taskKey(ws, task) });
    },
  });
  const ready =
    draft.trim() !== "" &&
    message.body.length <= MESSAGE_MAX &&
    !send.isPending;
  const submit = () => {
    if (ready) send.mutate({ message, sent: draft });
  };
  return (
    <form className="grid min-w-0 gap-2" onSubmit={onSubmit(submit)}>
      {send.isError && <Alert>{messageOf(send.error)}</Alert>}
      <div className={composerClass}>
        <div className="flex min-w-0 items-start gap-2 px-3 pt-2.5">
          <span className="max-w-[40%] shrink-0 text-[13px] leading-relaxed">
            <MentionPill name={name} />
          </span>
          <textarea
            ref={input}
            rows={2}
            value={draft}
            maxLength={MESSAGE_MAX}
            aria-label={copy.messageLabel}
            aria-describedby={keys}
            placeholder={copy.messagePlaceholder(name)}
            className={cn(composerInputClass, "max-h-[30dvh] flex-1")}
            onChange={(event) => setDraft(event.target.value)}
            onKeyDown={(event) => {
              if (inComposition(event) || event.key !== "Enter") return;
              if (event.shiftKey) return;
              event.preventDefault();
              submit();
            }}
          />
        </div>
        <div className="flex min-w-0 items-center gap-2 py-1.5 pl-3 pr-1.5">
          <span id={keys} className="min-w-0 text-[11px] text-faint">
            {copy.keysHint}
          </span>
          <Button
            type="submit"
            size="sm"
            className="ml-auto shrink-0"
            disabled={!ready}
          >
            <SendHorizontal aria-hidden />
            {copy.send}
          </Button>
        </div>
      </div>
    </form>
  );
};
