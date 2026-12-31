import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { ArrowDown, CheckCircle2, SendHorizontal, X } from "lucide-react";
import {
  useCallback,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type RefObject,
} from "react";
import { api } from "../api/client";
import { messageOf } from "../api/errors";
import { queries, taskKey } from "../api/queries";
import type { GoalRevision, Message, NewMessage } from "../api/types";
import { FilterTabs } from "../components/filter-tabs";
import { Loaded, onSubmit } from "../components/form";
import { Alert, Hint } from "../components/patterns";
import { Badge } from "../components/ui/badge";
import { Button } from "../components/ui/button";
import { Kbd } from "../components/ui/kbd";
import { NativeSelect } from "../components/ui/native-select";
import { Textarea } from "../components/ui/textarea";
import { formatDateTime } from "../format";
import { cn } from "../lib/utils";
import { localized, useCopy, useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { AttentionCards } from "./attention";
import { countKinds, shownMessages, type Shown } from "./board-model";
import { HeldClaims } from "./claims";
import { CompletedBanner } from "./completed-banner";
import { useTask } from "./context";
import {
  composeMessage,
  unpostedRequest,
  type Audience,
} from "./conversation-model";
import { taskWords } from "./copy";
import { isWorking, MESSAGE_MAX } from "./model";
import { MessageItem, useAuthorName } from "./message";

const text = localized(
  {
    label: "Task conversation",
    show: "Filter view",
    everything: "All messages",
    board: "Board",
    boardHelp:
      "Structured coordination feed used by Participants: announcements, Work Claims, findings, and handovers.",
    emptyBoard: "No Board entries yet.",
    kind: "Entry category",
    everyKind: "All categories",
    earlier: (count: number) => `Load ${count} older messages`,
    request: "Initial request (Goal rev 1)",
    latest: "Scroll to latest",
    message: "Message",
    placeholder: "Share context, reply to a question, or steer the work",
    to: "Audience",
    everyone: "Everyone (Board announcement)",
    question: "Everyone (question)",
    mention: (name: string) => `@${name} (mention)`,
    left: (name: string) => `${name} (inactive)`,
    replying: (name: string) => `Replying to ${name}`,
    stopReplying: "Cancel reply",
    send: "Send",
    nextTurn: "Delivered to Agents on their next turn.",
    ended:
      "This Task is closed — new messages can't be posted. Start a new Task to continue.",
    completedFooter:
      "This Task is complete. Start a new Task if you'd like to build on this result.",
  },
  {
    label: "タスク会話",
    show: "表示切替",
    everything: "すべてのメッセージ",
    board: "ボード",
    boardHelp:
      "参加エージェントが協調に使う投稿（宣言・作業ロック・調査結果・引き継ぎ等）を抽出表示します。",
    emptyBoard: "ボードへの投稿はまだありません。",
    kind: "投稿カテゴリ",
    everyKind: "すべてのカテゴリ",
    earlier: (count) => `過去のメッセージ ${count} 件を読み込む`,
    request: "初期リクエスト（ゴール v1）",
    latest: "最新へスクロール",
    message: "メッセージ",
    placeholder: "補足情報の共有、質問への回答、方針の調整を入力",
    to: "送信先",
    everyone: "全員（ボード宣言）",
    question: "全員（質問）",
    mention: (name) => `@${name}（メンション）`,
    left: (name) => `${name}（終了済み）`,
    replying: (name) => `${name} への返信`,
    stopReplying: "返信をキャンセル",
    send: "送信",
    nextTurn: "エージェントには次のターンで通知されます。",
    ended:
      "このタスクは終了しているためメッセージを送信できません。続ける場合は新規タスクを作成してください。",
    completedFooter:
      "このタスクは完了しました。この結果をもとに続ける場合は新規タスクを作成してください。",
  },
);

/** Drawing every Message of a long Task at once would block the page. */
const PAGE = 200;

/** Everything said in the Task, oldest first, and the box to add to it. */
export function ConversationView({
  active,
  named,
}: {
  /** Whether the person looks at it; it reads nothing otherwise. */
  active: boolean;
  /** What they came to settle. */
  named?: string;
}) {
  const copy = useCopy(text);
  const { workspace } = useWorkspace();
  const { task, open } = useTask();
  const completed = task.status === "completed";
  const query = useQuery({
    ...queries.messages(workspace.id, task.id, open),
    enabled: active,
  });
  const [shown, setShown] = useState<Shown>("all");
  const board = useQuery({
    ...queries.board(workspace.id, task.id, open),
    enabled: active && shown !== "all",
  });
  const [replyTo, setReplyTo] = useState<Message>();
  const [atEnd, setAtEnd] = useState(true);
  const [span, setSpan] = useState(PAGE);
  const scroller = useRef<HTMLDivElement>(null);
  const composer = useRef<HTMLTextAreaElement>(null);
  const messages = query.data;
  const byId = useMemo(
    () => new Map(messages?.map((message) => [message.id, message])),
    [messages],
  );
  const entries = useMemo(
    () => new Map(board.data?.map((entry) => [entry.message.id, entry])),
    [board.data],
  );
  const toEnd = () => {
    const element = scroller.current;
    if (element) element.scrollTop = element.scrollHeight;
  };
  // Follow new Messages while the person is at the end, and only then.
  useLayoutEffect(() => {
    if (active && atEnd) toEnd();
  }, [active, atEnd, messages, shown]);
  // Earlier Messages go in above, and what the person reads stays in place.
  const fromEnd = useRef<number>(null);
  useLayoutEffect(() => {
    const element = scroller.current;
    if (!element || fromEnd.current === null) return;
    element.scrollTop = element.scrollHeight - fromEnd.current;
    fromEnd.current = null;
  }, [span]);
  const reply = useCallback((message: Message) => {
    setReplyTo(message);
    composer.current?.focus();
  }, []);
  return (
    <>
      <ShownBar messages={messages ?? []} shown={shown} show={setShown} />
      {active && <CompletedBanner />}
      <div className="relative flex min-h-0 flex-1 flex-col">
        <div
          ref={scroller}
          role="log"
          aria-label={copy.label}
          className="min-h-0 flex-1 overflow-y-auto"
          onScroll={({ currentTarget: element }) =>
            setAtEnd(
              element.scrollHeight - element.scrollTop - element.clientHeight <
                48,
            )
          }
        >
          <Loaded query={query}>
            {(loaded) => {
              const wanted = shownMessages(loaded, shown);
              const hidden = Math.max(0, wanted.length - span);
              const request =
                shown === "all" && hidden === 0
                  ? unpostedRequest(task, loaded)
                  : null;
              return (
                <>
                  {hidden > 0 && (
                    <div className="border-b border-border px-4 py-2 md:px-6">
                      <Button
                        type="button"
                        variant="ghost"
                        size="sm"
                        onClick={() => {
                          const element = scroller.current;
                          if (element)
                            fromEnd.current =
                              element.scrollHeight - element.scrollTop;
                          setSpan(span + PAGE);
                        }}
                      >
                        {copy.earlier(Math.min(hidden, PAGE))}
                      </Button>
                    </div>
                  )}
                  {request && <Request goal={request} />}
                  {wanted.slice(hidden).map((message) => (
                    <MessageItem
                      key={message.id}
                      message={message}
                      answered={
                        message.reply_to_id
                          ? byId.get(message.reply_to_id)
                          : undefined
                      }
                      entry={
                        shown === "all" ? undefined : entries.get(message.id)
                      }
                      reply={reply}
                    />
                  ))}
                  {shown !== "all" && wanted.length === 0 && (
                    <Hint className="px-4 py-3 md:px-6">{copy.emptyBoard}</Hint>
                  )}
                </>
              );
            }}
          </Loaded>
        </div>
        {!atEnd && (
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={toEnd}
            className="absolute bottom-3 left-1/2 -translate-x-1/2 shadow-overlay"
          >
            <ArrowDown aria-hidden />
            {copy.latest}
          </Button>
        )}
      </div>
      <AttentionCards named={named} />
      <div
        className={cn(
          "shrink-0 border-t px-4 py-3 md:px-6",
          completed
            ? "border-success/30 bg-success-soft/60"
            : "border-border bg-surface",
        )}
      >
        {open ? (
          <Composer
            input={composer}
            replyTo={replyTo}
            stopReplying={() => setReplyTo(undefined)}
            sent={() => setAtEnd(true)}
          />
        ) : completed ? (
          <Hint className="flex items-start gap-2 text-foreground">
            <CheckCircle2
              aria-hidden
              className="mt-0.5 size-4 shrink-0 text-success"
            />
            {copy.completedFooter}
          </Hint>
        ) : (
          <Hint>{copy.ended}</Hint>
        )}
      </div>
    </>
  );
}

/** Whether the conversation shows all Messages, or only the Board. */
function ShownBar({
  messages,
  shown,
  show,
}: {
  messages: Message[];
  shown: Shown;
  show: (shown: Shown) => void;
}) {
  const copy = useCopy(text);
  const words = useCopy(taskWords);
  const { open } = useTask();
  const kinds = countKinds(messages);
  return (
    <div className="grid min-w-0 shrink-0 gap-1.5 border-b border-border px-4 py-1.5 md:px-6">
      <div className="flex flex-wrap items-center gap-2">
        <FilterTabs
          label={copy.show}
          value={shown === "all" ? "all" : "board"}
          onChange={show}
          options={[
            { value: "all", label: copy.everything },
            {
              value: "board",
              label: copy.board,
              count: shownMessages(messages, "board").length,
            },
          ]}
        />
        {shown !== "all" && (
          <NativeSelect
            aria-label={copy.kind}
            value={shown}
            wrapperClassName="w-auto max-w-full"
            className="h-7 text-xs"
            onChange={({ target }) =>
              show(
                kinds.find(({ kind }) => kind === target.value)?.kind ??
                  "board",
              )
            }
          >
            <option value="board">{copy.everyKind}</option>
            {kinds.map(({ kind, count }) => (
              <option key={kind} value={kind}>
                {words.board[kind]} ({count})
              </option>
            ))}
          </NativeSelect>
        )}
      </div>
      {shown !== "all" && (
        <>
          <Hint>{copy.boardHelp}</Hint>
          {open && <HeldClaims />}
        </>
      )}
    </div>
  );
}

/** What the Requester asked for, at the head of the conversation. */
function Request({ goal }: { goal: GoalRevision }) {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const { personName } = useTask();
  return (
    <article className="grid min-w-0 gap-2 border-b border-border px-4 py-3.5 md:px-6">
      <header className="flex flex-wrap items-center gap-x-2 gap-y-1">
        <span className="text-[13px] font-semibold">
          {personName(goal.agreed_by)}
        </span>
        <Badge tone="brand">{copy.request}</Badge>
        <time
          dateTime={goal.created_at}
          className="font-mono text-[11px] text-faint"
        >
          {formatDateTime(goal.created_at, locale)}
        </time>
      </header>
      <p className="whitespace-pre-wrap text-sm leading-relaxed [overflow-wrap:anywhere]">
        {goal.text}
      </p>
    </article>
  );
}

/** `@` and the id of the one Run a Message is for, with a space after it. */
const MENTION_LENGTH = 38;

function Composer({
  input,
  replyTo,
  stopReplying,
  sent,
}: {
  input: RefObject<HTMLTextAreaElement | null>;
  replyTo?: Message;
  stopReplying: () => void;
  sent: () => void;
}) {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  const { task, runName } = useTask();
  const authorName = useAuthorName();
  const [body, setBody] = useState("");
  const [to, setTo] = useState("everyone");
  const send = useMutation({
    mutationFn: (message: NewMessage) =>
      api.messages.create(workspace.id, task.id, message),
    onSuccess: async () => {
      setBody("");
      stopReplying();
      sent();
      await client.invalidateQueries({
        queryKey: taskKey(workspace.id, task.id),
      });
    },
  });
  const peers = task.runs.filter(
    (run) =>
      run.role_kind === "participant" && (isWorking(run) || run.id === to),
  );
  const audience = (): Audience => {
    if (replyTo) return { to: "author", message: replyTo.id };
    return to === "everyone" || to === "question"
      ? { to }
      : { to: "run", run: to };
  };
  const submit = () => {
    if (body.trim() && !send.isPending)
      send.mutate(composeMessage(body, audience()));
  };
  return (
    <form className="grid gap-2" onSubmit={onSubmit(submit)}>
      {replyTo && (
        <p className="flex min-w-0 items-center gap-2 text-xs text-muted-foreground">
          <span className="min-w-0 truncate border-l-2 border-brand-line pl-2">
            {copy.replying(authorName(replyTo))}: {replyTo.body}
          </span>
          <Button
            type="button"
            variant="ghost"
            size="icon"
            className="size-6 shrink-0"
            aria-label={copy.stopReplying}
            onClick={stopReplying}
          >
            <X aria-hidden />
          </Button>
        </p>
      )}
      <Textarea
        ref={input}
        value={body}
        rows={3}
        maxLength={MESSAGE_MAX - MENTION_LENGTH}
        aria-label={copy.message}
        aria-keyshortcuts="Meta+Enter Control+Enter"
        placeholder={copy.placeholder}
        className="max-h-[40vh] [field-sizing:content]"
        onChange={(event) => setBody(event.target.value)}
        onKeyDown={(event) => {
          if (event.key !== "Enter" || !(event.metaKey || event.ctrlKey))
            return;
          event.preventDefault();
          submit();
        }}
      />
      {send.isError && <Alert>{messageOf(send.error)}</Alert>}
      <div className="flex flex-wrap items-center gap-2">
        {!replyTo && (
          <NativeSelect
            aria-label={copy.to}
            value={to}
            wrapperClassName="w-auto max-w-full"
            className="h-7 text-xs"
            onChange={(event) => setTo(event.target.value)}
          >
            <option value="everyone">{copy.everyone}</option>
            <option value="question">{copy.question}</option>
            {peers.map((run) => (
              <option key={run.id} value={run.id}>
                {isWorking(run)
                  ? copy.mention(runName(run.id))
                  : copy.left(runName(run.id))}
              </option>
            ))}
          </NativeSelect>
        )}
        <span className="text-xs text-faint max-sm:hidden">
          {copy.nextTurn}
        </span>
        <Button
          type="submit"
          size="sm"
          className="ml-auto"
          disabled={!body.trim() || send.isPending}
        >
          <SendHorizontal aria-hidden />
          {copy.send}
          <Kbd className="max-md:hidden">⌘↵</Kbd>
        </Button>
      </div>
    </form>
  );
}
