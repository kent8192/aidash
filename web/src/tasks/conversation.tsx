import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  ArrowDown,
  AtSign,
  CheckCircle2,
  MessageCircleQuestion,
  SendHorizontal,
  X,
} from "lucide-react";
import {
  useCallback,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent,
  type RefObject,
} from "react";
import { flushSync } from "react-dom";
import { api } from "../api/client";
import { messageOf } from "../api/errors";
import { queries, taskKey } from "../api/queries";
import type {
  GoalRevision,
  Message,
  NewMessage,
  NoticePriority,
} from "../api/types";
import { FilterTabs } from "../components/filter-tabs";
import { Loaded, onSubmit } from "../components/form";
import { Alert, Hint } from "../components/patterns";
import { Badge } from "../components/ui/badge";
import { Button } from "../components/ui/button";
import { composerClass, composerInputClass } from "../components/ui/control";
import { Input } from "../components/ui/input";
import { NativeSelect } from "../components/ui/native-select";
import { formatDateTime } from "../format";
import { inComposition } from "../ime";
import { cn } from "../lib/utils";
import { localized, useCopy, useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { AttentionCards } from "./attention";
import { countKinds, shownMessages, type Shown } from "./board-model";
import { HeldClaims } from "./claims";
import { CompletedBanner } from "./completed-banner";
import { useTask } from "./context";
import {
  activeMentionQuery,
  completeMention,
  encodeConversationMessage,
  mentionCandidates,
  showMentions,
  unpostedRequest,
  unsent,
  withoutHandle,
  type MentionCandidate,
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
    placeholder: "Message the Task, or type @ to mention an Agent…",
    mentionButton: "Mention with @",
    suggestions: "Mention suggestions",
    activeRun: "Active",
    waitingRun: "Waiting",
    priority: "Priority",
    reason: "Reason for urgency",
    remove: (name: string) => `Remove recipient ${name}`,
    left: (name: string) =>
      `${name} has left. Remove this recipient or cancel the reply.`,
    urgentTarget:
      "Choose one Participant with @. For a reply, choose its author.",
    broadcast: "Urgent message to all Participants",
    unavailable: "This message is unavailable.",
    everyoneHandle: "everyone",
    everyoneDesc: "Share an announcement on the Board",
    questionHandle: "question",
    questionDesc: "Ask all active Agents a question",
    questionMode: "Ask as question",
    keysHint: "Enter to send · Shift+Enter for new line · @ to mention",
    replying: (name: string) => `Replying to ${name}`,
    stopReplying: "Cancel reply",
    send: "Send",
    nextTurn: "Use @ to choose a Run for direct delivery.",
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
    placeholder: "メッセージを入力（@ でエージェントにメンション）…",
    mentionButton: "@ でメンション",
    suggestions: "メンション候補",
    activeRun: "稼働中",
    waitingRun: "待機中",
    priority: "優先度",
    reason: "緊急の理由",
    remove: (name) => `宛先から ${name} を削除`,
    left: (name) =>
      `${name} は離脱しました。宛先から削除するか返信をキャンセルしてください。`,
    urgentTarget:
      "@ で参加者を 1 人選択してください。返信の場合は投稿者を選択してください。",
    broadcast: "参加者全員に緊急メッセージを送信します",
    unavailable: "このメッセージは表示できません。",
    everyoneHandle: "全員",
    everyoneDesc: "稼働中の全エージェントにボードで共有",
    questionHandle: "質問",
    questionDesc: "稼働中の全エージェントに質問",
    questionMode: "質問として送信",
    keysHint: "Enter で送信 · Shift+Enter で改行 · @ でメンション",
    replying: (name) => `${name} への返信`,
    stopReplying: "返信をキャンセル",
    send: "送信",
    nextTurn: "@ から通知先の Run を選択できます。",
    ended:
      "このタスクは終了しているためメッセージを送信できません。続ける場合は新規タスクを作成してください。",
    completedFooter:
      "このタスクは完了しました。この結果をもとに続ける場合は新規タスクを作成してください。",
  },
);

/** Drawing every Message of a long Task at once would block the page. */
const PAGE = 200;

/** Everything said in the Task, oldest first, and the box to add to it. */
export const ConversationView = ({
  active,
  named,
  messageId,
}: {
  /** Whether the person looks at it; it reads nothing otherwise. */
  active: boolean;
  /** What they came to settle. */
  named?: string;
  messageId?: string;
}) => {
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
  // A direct link may name a Message on an older page or outside the Board.
  const [target, setTarget] = useState<string>();
  const jumped = useRef<string | undefined>(undefined);
  if (messageId !== target) {
    setTarget(messageId);
    if (messageId) {
      setShown("all");
      setAtEnd(false);
      setSpan(PAGE);
    }
  }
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
  useLayoutEffect(() => {
    if (!active || !messageId) {
      jumped.current = undefined;
      return;
    }
    if (!messages || jumped.current === messageId) return;
    const target = document.getElementById(`message-${messageId}`);
    if (target) {
      jumped.current = messageId;
      target.focus({ preventScroll: true });
      target.scrollIntoView({ block: "center" });
    }
  }, [active, messageId, messages]);
  const reply = useCallback((message: Message) => {
    setReplyTo(message);
    composer.current?.focus();
  }, []);
  return (
    <>
      <ShownBar messages={messages ?? []} shown={shown} show={setShown} />
      {active && <CompletedBanner />}
      {messageId && messages && !byId.has(messageId) && !query.isFetching && (
        <Hint>{copy.unavailable}</Hint>
      )}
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
              const index =
                messageId && shown === "all"
                  ? wanted.findIndex((entry) => entry.id === messageId)
                  : -1;
              const visible = Math.max(
                span,
                index < 0 ? 0 : wanted.length - index,
              );
              const hidden = Math.max(0, wanted.length - visible);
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
                          setSpan(visible + PAGE);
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
};

/** Whether the conversation shows all Messages, or only the Board. */
const ShownBar = ({
  messages,
  shown,
  show,
}: {
  messages: Message[];
  shown: Shown;
  show: (shown: Shown) => void;
}) => {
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
};

/** What the Requester asked for, at the head of the conversation. */
const Request = ({ goal }: { goal: GoalRevision }) => {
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
};

/** Where `@` stands for somebody already, and what it says there. */
type Settled = { start: number; text: string };

const Composer = ({
  input,
  replyTo,
  stopReplying,
  sent,
}: {
  input: RefObject<HTMLTextAreaElement | null>;
  replyTo?: Message;
  stopReplying: () => void;
  sent: () => void;
}) => {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  const { task, runName, mentionName, requester } = useTask();
  const words = useCopy(taskWords);
  const [recipients, setRecipients] = useState<string[]>([]);
  const [priority, setPriority] = useState<NoticePriority>("normal");
  const [reason, setReason] = useState("");
  const authorName = useAuthorName();
  const id = useId();
  const [body, setBody] = useState("");
  const [asQuestion, setAsQuestion] = useState(false);
  const [caret, setCaret] = useState(0);
  const [focused, setFocused] = useState(false);
  const [at, setAt] = useState(0);
  // A name that was picked, or that Escape left alone, asks no more.
  const [settled, setSettled] = useState<Settled>();
  const runs = task.runs
    .filter((run) => run.role_kind === "participant")
    .map((run) => ({
      id: run.id,
      name: runName(run.id),
      active: isWorking(run),
      waiting:
        run.wait_reason === "peer" ||
        run.phase === "waiting_for_human" ||
        run.phase === "waiting_for_operation" ||
        run.wait_detail === "peer_wait",
    }));
  const replyRun =
    replyTo?.author_kind === "run" ? replyTo.author_id : undefined;
  const available = new Set(
    runs.filter((run) => run.active).map((run) => run.id),
  );
  const selected = new Set(recipients);
  const left = [...recipients, ...(replyRun ? [replyRun] : [])].find(
    (id) => !available.has(id),
  );
  const urgent = priority === "urgent";
  const wrongTarget =
    urgent &&
    !requester &&
    (selected.size !== 1 ||
      (replyRun !== undefined && !selected.has(replyRun)));
  const message = encodeConversationMessage(body, {
    recipientRunIds: recipients,
    priority,
    reason,
    replyTo,
    asQuestion,
  });
  const query = focused ? activeMentionQuery(body, caret) : null;
  const done =
    settled !== undefined &&
    query?.start === settled.start &&
    body.startsWith(settled.text, settled.start);
  const matches =
    query && !done
      ? mentionCandidates(
          query.query,
          runs.filter(({ id }) => !selected.has(id)),
          replyTo
            ? null
            : { question: copy.questionHandle, everyone: copy.everyoneHandle },
        )
      : [];
  const active = matches.at(Math.min(at, matches.length - 1));
  const send = useMutation({
    mutationFn: ({ message }: { message: NewMessage; typed: string }) =>
      api.messages.create(workspace.id, task.id, message),
    onSuccess: async (_, { typed }) => {
      setBody((current) => unsent(current, typed));
      setRecipients([]);
      setPriority("normal");
      setReason("");
      setAsQuestion(false);
      setSettled(undefined);
      stopReplying();
      sent();
      input.current?.focus();
      await client.invalidateQueries({
        queryKey: taskKey(workspace.id, task.id),
      });
    },
  });
  const ready =
    !left &&
    !wrongTarget &&
    (!urgent || reason.trim() !== "") &&
    message.body !== "" &&
    message.body.length <= MESSAGE_MAX &&
    !send.isPending;
  const submit = () => {
    if (ready) send.mutate({ message, typed: body });
  };
  /** Changes the text for the person, who goes on typing at `next`. */
  const write = (next: string, position: number) => {
    // The caret can only go where the text already is.
    flushSync(() => {
      setBody(next);
      setCaret(position);
      setAt(0);
    });
    input.current?.focus();
    input.current?.setSelectionRange(position, position);
  };
  const complete = (choice: MentionCandidate) => {
    if (!query || send.isPending) return;
    if (choice.kind === "run") {
      setRecipients([...recipients, choice.id]);
      setSettled(undefined);
      write(body.slice(0, query.start) + body.slice(query.end), query.start);
      return;
    }
    const next = completeMention(body, query, choice.name);
    setSettled({
      start: query.start,
      text: next.text.slice(query.start, next.caret),
    });
    write(next.text, next.caret);
  };
  const startMention = () => {
    const element = input.current;
    if (!element) return;
    const before = body.slice(0, element.selectionStart);
    const head = `${before}${/\S$/.test(before) ? " " : ""}@`;
    setSettled(undefined);
    write(head + body.slice(element.selectionEnd), head.length);
  };
  const onKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    if (inComposition(event)) return;
    const { key, shiftKey } = event;
    const send = key === "Enter" && !shiftKey;
    if (active && query) {
      const step = key === "ArrowDown" ? 1 : key === "ArrowUp" ? -1 : 0;
      if (step !== 0)
        setAt(
          (matches.indexOf(active) + step + matches.length) % matches.length,
        );
      else if (send || (key === "Tab" && !shiftKey)) complete(active);
      else if (key === "Escape")
        setSettled({
          start: query.start,
          text: body.slice(query.start, query.end),
        });
      else return;
      event.preventDefault();
    } else if (send) {
      event.preventDefault();
      submit();
    }
  };
  const question = message.board_kind === "question";
  return (
    <form className="grid gap-2" onSubmit={onSubmit(submit)}>
      {replyTo && (
        <p className="flex min-w-0 items-center gap-2 text-xs text-muted-foreground">
          <span className="min-w-0 truncate border-l-2 border-brand-line pl-2">
            {copy.replying(authorName(replyTo))}:{" "}
            {showMentions(replyTo, mentionName)}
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
      {recipients.length > 0 && (
        <div className="flex max-h-24 min-w-0 flex-wrap gap-1 overflow-y-auto">
          {recipients.map((run) => {
            const label = `${runName(run)} · ${run.slice(-8)}`;
            return (
              <Button
                key={run}
                type="button"
                size="sm"
                variant="outline"
                className="max-w-full text-brand"
                title={run}
                disabled={send.isPending}
                aria-label={copy.remove(label)}
                onClick={() =>
                  setRecipients(recipients.filter((id) => id !== run))
                }
              >
                <span className="truncate">@{label}</span>
                <X aria-hidden />
              </Button>
            );
          })}
        </div>
      )}
      {urgent && (
        <>
          <Input
            required
            value={reason}
            aria-label={copy.reason}
            placeholder={copy.reason}
            disabled={send.isPending}
            onChange={({ target }) => setReason(target.value)}
          />
          {wrongTarget && <Hint>{copy.urgentTarget}</Hint>}
          {requester && !recipients.length && !replyRun && (
            <p role="status" className="text-xs font-medium text-warning">
              {copy.broadcast}
            </p>
          )}
        </>
      )}
      {left && <Alert>{copy.left(runName(left))}</Alert>}
      {send.isError && <Alert>{messageOf(send.error)}</Alert>}
      <div className={cn(composerClass, "relative")}>
        {active && (
          <Suggestions
            id={id}
            matches={matches}
            active={active}
            point={setAt}
            pick={complete}
          />
        )}
        <textarea
          ref={input}
          value={body}
          rows={2}
          maxLength={MESSAGE_MAX}
          aria-label={copy.message}
          aria-describedby={`${id}-keys`}
          aria-autocomplete="list"
          aria-controls={active && `${id}-list`}
          aria-activedescendant={active && optionId(id, active)}
          placeholder={copy.placeholder}
          className={cn(composerInputClass, "max-h-[40vh] px-3 pt-2.5")}
          onChange={({ target }) => {
            setBody(target.value);
            setCaret(target.selectionEnd);
            setAt(0);
            // Once its text is changed, the same place can ask again.
            if (
              settled &&
              !target.value.startsWith(settled.text, settled.start)
            )
              setSettled(undefined);
          }}
          onSelect={({ currentTarget }) => setCaret(currentTarget.selectionEnd)}
          onFocus={() => setFocused(true)}
          onBlur={() => setFocused(false)}
          onKeyDown={onKeyDown}
        />
        <div className="flex min-w-0 flex-wrap items-center gap-1 p-1.5">
          <Button
            type="button"
            variant="ghost"
            size="icon"
            className="size-7 shrink-0"
            aria-label={copy.mentionButton}
            title={copy.mentionButton}
            // The text box keeps the focus, and with it the caret.
            onMouseDown={(event) => event.preventDefault()}
            onClick={startMention}
          >
            <AtSign aria-hidden />
          </Button>
          {!replyTo && (
            <Button
              type="button"
              variant="ghost"
              size="sm"
              aria-pressed={question}
              className="aria-pressed:bg-brand-soft aria-pressed:text-brand"
              onClick={() => {
                setAsQuestion(!question);
                if (question) setBody(withoutHandle(body, "question"));
              }}
            >
              <MessageCircleQuestion aria-hidden />
              {copy.questionMode}
            </Button>
          )}
          <NativeSelect
            aria-label={copy.priority}
            value={priority}
            wrapperClassName="w-auto"
            className="h-7 text-xs"
            disabled={send.isPending}
            onChange={({ target: { value } }) => {
              if (value === "normal" || value === "high" || value === "urgent")
                setPriority(value);
            }}
          >
            {Object.entries(words.priority).map(([value, label]) => (
              <option key={value} value={value}>
                {label}
              </option>
            ))}
          </NativeSelect>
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
      <p className="flex flex-wrap justify-between gap-x-3 text-[11px] text-faint max-sm:hidden">
        <span>{copy.nextTurn}</span>
        <span id={`${id}-keys`}>{copy.keysHint}</span>
      </p>
    </form>
  );
};

const optionId = (list: string, option: MentionCandidate) =>
  `${list}-${option.kind === "run" ? option.id : option.kind}`;

/** Whom the name being typed can mean. The text box handles every key. */
const Suggestions = ({
  id,
  matches,
  active,
  point,
  pick,
}: {
  id: string;
  matches: MentionCandidate[];
  active: MentionCandidate;
  point: (index: number) => void;
  pick: (candidate: MentionCandidate) => void;
}) => {
  const copy = useCopy(text);
  const current = useRef<HTMLLIElement>(null);
  const activeId = optionId(id, active);
  // Some browsers return a promise here, which is no way to clean up.
  useLayoutEffect(() => {
    current.current?.scrollIntoView({ block: "nearest" });
  }, [activeId]);
  return (
    <ul
      id={`${id}-list`}
      role="listbox"
      aria-label={copy.suggestions}
      className="absolute inset-x-0 bottom-full z-10 mb-1.5 max-h-72 overflow-y-auto rounded-lg border border-border-strong bg-popover p-1 shadow-overlay"
    >
      {matches.map((candidate, index) => {
        const selected = candidate === active;
        const handle = `@${candidate.name}`;
        return (
          // The textarea keeps the focus and handles every key.
          // eslint-disable-next-line jsx-a11y/click-events-have-key-events
          <li
            key={optionId(id, candidate)}
            ref={selected ? current : undefined}
            id={optionId(id, candidate)}
            role="option"
            aria-selected={selected}
            className={cn(
              "flex min-w-0 cursor-pointer items-center gap-3 rounded-md px-2.5 py-1.5 text-xs",
              selected && "bg-accent",
            )}
            onMouseMove={() => point(index)}
            onMouseDown={(event) => event.preventDefault()}
            onClick={() => pick(candidate)}
          >
            <span
              className={cn(
                "min-w-0 truncate text-[13px] font-medium",
                selected ? "text-brand" : "text-foreground",
              )}
            >
              {handle}
            </span>{" "}
            {candidate.kind === "run" ? (
              <>
                <span
                  className="shrink-0 font-mono text-faint"
                  title={candidate.id}
                >
                  {candidate.id.slice(-8)}
                </span>
                <Badge
                  tone={candidate.waiting ? "warning" : "success"}
                  className="ml-auto shrink-0"
                >
                  {candidate.waiting ? copy.waitingRun : copy.activeRun}
                </Badge>
              </>
            ) : (
              <span className="min-w-0 text-muted-foreground">
                {candidate.kind === "question"
                  ? copy.questionDesc
                  : copy.everyoneDesc}
              </span>
            )}
          </li>
        );
      })}
    </ul>
  );
};
