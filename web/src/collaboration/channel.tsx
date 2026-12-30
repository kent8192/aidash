import { CardOutcome } from "./card-outcome";
import { ThreadReviewActions } from "./completion-review";
import { ThreadReviewSetting } from "../completion-settings";
import { useTenantActions } from "../tenant-administration";
import type { KanbanCard } from "./kanban-api";
import { useWindowPages } from "../use-window-pages";
import { ThreadCapabilities } from "../capabilities/thread";
import { ReferenceName, RecordView } from "../record-view";
import { skippedServers } from "../agent-plugins";
import { ThreadScratchSpace } from "../scratch-spaces";
import { useState, useCallback, useRef, useSyncExternalStore } from "react";
import { Alert } from "../components/patterns";
import { useNavigate } from "@tanstack/react-router";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { mergeEventWindow, uniqueById } from "../window-pages";
import {
  ChevronRight,
  FileText,
  MoreHorizontal,
  PanelRight,
  PanelRightClose,
  PanelRightOpen,
  Pause,
  Play,
  Plus,
} from "lucide-react";
import { ThreadTopology } from "../topology/thread-view";
import { threadGet, threadExecutions } from "../generated/aidash";
import type {
  Discovery,
  HumanRequest,
  MeshEvent,
  Run,
  State,
  Task,
  Thread,
} from "../types";
import { Badge, useI18n, useAgentLabel } from "../ui";
import { cn } from "../lib/utils";
import {
  readUnconfirmed,
  unconfirmedFor,
  type UnconfirmedKind,
} from "../unconfirmed";
import { UnconfirmedNotice } from "../unconfirmed-notice";
import { isLocalRun } from "../node-selection";
import { answeredAtDeadline } from "../approval-settings-model";
import { collaborationCopy } from "./copy";
import { threadCopy } from "./thread-copy";
import { taskProgress } from "./model";
import type { Selection } from "./details";
import { ChannelConversation, type SystemLine } from "./conversation";
import { ChannelStatus, useRunControl } from "./status";
import { channelAgents, terminalRun } from "./thread-model";
import { ChannelRequests } from "./requests";
import { ChannelFiles } from "./attachments";
import { RequestCanvas } from "./request/canvas";
import {
  LivePreviewContext,
  type LivePreviewSelection,
} from "../capabilities/live-preview-context";
import { LivePreviewPane } from "../capabilities/live-preview-pane";
import { corePreviewAvailability } from "../generated/aidash";
import type { PreviewAvailability } from "../generated/models";
import { TimelineStrip } from "./request/timeline";
import { DutiesPanel } from "../duties";
import { Phase, SegmentedProgress } from "./request/progress";
import { parseOwner, runDisplayStatus } from "./request/canvas-model";
import { Button } from "../components/ui/button";
import {
  Tabs,
  TabsList,
  TabsTrigger,
  TabsContent,
} from "../components/ui/tabs";
import {
  Sheet,
  SheetContent,
  SheetDescription,
  SheetHeader,
  SheetTitle,
} from "../components/ui/sheet";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "../components/ui/dropdown-menu";

const requestCopy = {
  "ja-JP": {
    actions: "依頼の操作",
    files: "ファイル",
    viewProgress: "進捗を見る",
    progressTitle: "依頼の進捗",
    schedules: "職務",
    overview: "概要",
    recovery: "整合性と復旧",
    details: "依頼の詳細",
    conversation: "会話",
    canvas: "キャンバス",
    tasks: "タスク",
    results: "成果物",
    hideDock: "パネルを閉じる",
    showDock: "会話を開く",
    running: "実行中",
    blocked: "保留・要対応",
    done: "完了",
    queued: "未着手",
    since: "開始",
    events: {
      "task.created": "タスクを作成しました",
      "task.claimed": "タスクを引き受けました",
      "task.delegated": "タスクを委任しました",
      "task.completed": "タスクを完了しました",
      "task.abandoned": "タスクを中止しました",
      "execution.created": "実行を開始しました",
      "execution.memory_notice": "メモリの削除通知を受け取りました",
      "execution.plan_connection_used":
        "ChatGPT サブスクリプション（Plan Connection）で内容を送りました",
      "execution.cancelled": "実行を中止しました",
      "execution.semantic_degraded": "Degraded contextで続行しました",
      "execution.plugin_tools_pinned": "Agent Plugin のツールを確定しました",
    } as Record<string, string>,
    skippedServers: "使えなかったサーバー",
  },
  "en-US": {
    actions: "Request actions",
    files: "Files",
    viewProgress: "View progress",
    progressTitle: "Request progress",
    schedules: "Duties",
    overview: "Overview",
    recovery: "Consistency and recovery",
    details: "Request details",
    conversation: "Conversation",
    canvas: "Canvas",
    tasks: "Tasks",
    results: "Results",
    hideDock: "Hide panel",
    showDock: "Show conversation",
    running: "Running",
    blocked: "Needs attention",
    done: "Done",
    queued: "Not started",
    since: "Started",
    events: {
      "task.created": "Task created",
      "task.claimed": "Task claimed",
      "task.delegated": "Task delegated",
      "task.completed": "Task completed",
      "task.abandoned": "Task abandoned",
      "execution.created": "Run started",
      "execution.memory_notice": "Received a memory deletion notice",
      "execution.plan_connection_used":
        "Sent content through a ChatGPT subscription (Plan Connection)",
      "execution.cancelled": "Run cancelled",
      "execution.semantic_degraded": "Continued with Degraded context",
      "execution.plugin_tools_pinned": "Pinned Agent Plugin tools",
    } as Record<string, string>,
    skippedServers: "unavailable servers",
  },
} as const;

const desktopQuery = "(min-width: 768px)";
function useDesktop() {
  return useSyncExternalStore(
    (notify) => {
      const media = window.matchMedia(desktopQuery);
      media.addEventListener("change", notify);
      return () => media.removeEventListener("change", notify);
    },
    () => window.matchMedia(desktopQuery).matches,
  );
}

/** The system line for a question closed at its person's Answer Deadline. A
 *  person's own answer gets no line of its own. */
function deadlineLabel(event: MeshEvent, label: string) {
  if (!answeredAtDeadline(event.data)) return undefined;
  const { prompt } = event.data as { prompt?: unknown };
  return typeof prompt === "string"
    ? `${label}: ${prompt.slice(0, 120)}`
    : label;
}

/** Task referenced by a thread event payload (`Task`, `{ task }` or `Run`). */
function eventTask(event: MeshEvent, tasks: readonly Task[]) {
  const data = event.data as {
    id?: unknown;
    task_id?: unknown;
    task?: { id?: unknown };
  } | null;
  const id = event.kind.startsWith("task.")
    ? (data?.task?.id ?? data?.id)
    : data?.task_id;
  return tasks.find((task) => task.id === id);
}

const channelState = {
  active: "RUNNING",
  paused: "PAUSED",
  completed: "COMPLETED",
  preparing: "OPEN",
} as const;

const noEvents: MeshEvent[] = [];

export function Channel({
  card: initialCard,
  thread,
  data,
  discovery,
  runs,
  requests,
  open,
  tools,
}: {
  card?: Pick<KanbanCard, "number" | "conducted">;
  discovery?: Discovery;
  thread: Thread;
  data: State;
  runs: { run: Run; node: string }[];
  requests: { request: HumanRequest; node: string }[];
  open: (selection: Selection) => void;
  tools: (view: "files" | "progress") => void;
}) {
  const { locale, t } = useI18n();
  const agentLabel = useAgentLabel(data, discovery);
  const copy = collaborationCopy[locale];
  const words = threadCopy[locale];
  const view = requestCopy[locale];
  const navigate = useNavigate();
  const client = useQueryClient();
  const desktop = useDesktop();
  const [tab, setTab] = useState<
    "conversation" | "canvas" | "graph" | "tasks" | "results" | "schedules"
  >("conversation");
  const [copyStatus, setCopyStatus] = useState("");
  const copyReference = async () => {
    if (!card) return;
    try {
      await navigator.clipboard.writeText(`@T-${card.number}`);
      setCopyStatus(t("kanbanCopied"));
    } catch {
      setCopyStatus(`${t("kanbanCopyFailed")} @T-${card.number}`);
    }
  };
  const [dockOpen, setDockOpen] = useState(true);
  const [sheetTab, setSheetTab] = useState<
    "overview" | "work" | "results" | "activity"
  >("overview");
  const [statusOpen, setStatusOpen] = useState(false);
  const [preview, setPreview] = useState<LivePreviewSelection | null>(null);
  const previewTrigger = useRef<HTMLElement | null>(null);
  const openLivePreview = useCallback((selection: LivePreviewSelection) => {
    previewTrigger.current =
      document.activeElement instanceof HTMLElement
        ? document.activeElement
        : null;
    setPreview(selection);
  }, []);
  const closeLivePreview = useCallback(() => {
    setPreview(null);
    previewTrigger.current?.focus();
    previewTrigger.current = null;
  }, []);
  const previewAvailability = useQuery({
    queryKey: ["preview-availability"],
    queryFn: ({ signal }) => corePreviewAvailability({ signal }),
    staleTime: Infinity,
    gcTime: Infinity,
    retry: false,
  });
  const availability: PreviewAvailability | null =
    previewAvailability.data ??
    (previewAvailability.isError
      ? { available: false, preview_domain: null }
      : null);
  const query = useQuery({
    queryKey: ["thread", thread.id],
    queryFn: ({ signal }) => threadGet(thread.id, undefined, { signal }),
    refetchInterval: 2000,
    retry: false,
  });
  const detail = query.data as typeof query.data & {
    card_number?: number;
    conducted?: boolean;
  };
  const outcome = query.isError ? undefined : detail?.outcome_summary;
  const review = outcome?.completion_review;
  const card = query.isError
    ? undefined
    : detail?.card_number != null && detail.conducted != null
      ? { number: detail.card_number, conducted: detail.conducted }
      : initialCard;
  const { can } = useTenantActions(data.access);
  const graphNote = card?.conducted ? (
    <ThreadTopology
      key={thread.id}
      id={thread.id}
      canSave={can("registry.create")}
      exchange={() => {
        setDockOpen(true);
        setTab("conversation");
      }}
    />
  ) : (
    <p className="p-5 text-sm">{t("kanbanNoConductor")}</p>
  );
  const tasks: Task[] = query.isError
    ? []
    : (query.data?.tasks ??
      data.tasks.filter((task) => task.thread_id === thread.id));
  const exchangeGoal = card?.conducted
    ? tasks.find((task) => task.parent_id == null)?.goal
    : undefined;
  const liveRuns = useQuery({
    queryKey: ["thread-live-runs", thread.id],
    queryFn: async ({ signal }) => {
      const items: Run[] = [];
      let cursor: string | null = null;
      do {
        const page = await threadExecutions(
          thread.id,
          { live: true, cursor: cursor ?? undefined },
          { signal },
        );
        items.push(...page.items);
        cursor = page.next_cursor;
      } while (cursor);
      // Pages follow `updated_at`, so a Run that changes while they are read
      // can come back on a later page; the later copy is the newer one.
      return uniqueById(items);
    },
    refetchInterval: 2000,
    retry: false,
  });
  const scopedRuns = runs.filter(
    ({ run }) => run.thread_id === thread.id && isLocalRun(run, data),
  );
  const terminal = scopedRuns.filter(({ run }) => terminalRun(run));
  scopedRuns.splice(
    0,
    scopedRuns.length,
    ...terminal,
    ...(liveRuns.isError ? [] : (liveRuns.data ?? []))
      .filter((run) => isLocalRun(run, data))
      .map((run) => ({ run, node: data.node.id })),
  );
  const scopedRequests = requests.filter(
    ({ request }) =>
      request.thread_id === thread.id && request.response === null,
  );
  const agents = channelAgents(scopedRuns);
  const progress = taskProgress(tasks, thread.id);
  const control = useRunControl(scopedRuns, data.node.id);
  const active = scopedRuns.filter((item) => !terminalRun(item.run));
  const state = active.length
    ? active.every((item) => item.run.control === "PAUSED")
      ? "paused"
      : "active"
    : scopedRuns.length &&
        scopedRuns.every((item) => item.run.phase === "COMPLETED")
      ? "completed"
      : "preparing";
  const eventPages = useWindowPages<MeshEvent>({
    key: thread.id,
    windowCursor: query.isError
      ? null
      : (query.data?.next_event_cursor ?? null),
    freshAt: query.dataUpdatedAt,
    readPage: async (cursor, signal) => {
      const page = await threadGet(
        thread.id,
        { events_before: Number(cursor) },
        { signal },
      );
      return {
        items: page.events,
        next_cursor: page.next_event_cursor ?? null,
      };
    },
    none: noEvents,
  });
  const events = query.isError
    ? noEvents
    : mergeEventWindow(query.data?.events ?? noEvents, eventPages.older);
  // Tasks and events are read with the snapshot; Runs and requests
  // come from State. Until the snapshot answers, Tasks fall back to State.
  const missing = (kinds: UnconfirmedKind[], fromSnapshot: boolean) =>
    query.isError
      ? []
      : unconfirmedFor(
          fromSnapshot && query.data
            ? readUnconfirmed(query.data)
            : data.unconfirmed,
          kinds,
          [thread.id],
        );
  const missingTasks = missing(["task"], true);
  const missingEvents = missing(["event"], true);
  const missingRuns = missing(["run"], false);
  const missingRequests = missing(["human_request"], false);
  // The thread snapshot refreshes every 2 s; its fetch time is the render's "now".
  const now = query.dataUpdatedAt;
  const system: SystemLine[] = events.flatMap((event) => {
    const label =
      event.kind === "human.answered"
        ? deadlineLabel(event, copy.noAnswerBeforeDeadline)
        : view.events[event.kind];
    if (!label) return [];
    const task = eventTask(event, tasks);
    const skipped =
      event.kind === "execution.plugin_tools_pinned"
        ? skippedServers(event.data)
        : [];
    const text = task ? `${label}: ${task.title}` : label;
    return [
      {
        id: event.id,
        created_at: event.created_at,
        text: skipped.length
          ? `${text} (${view.skippedServers}: ${skipped.join(", ")})`
          : text,
      },
    ];
  });
  const participantLabel = (item: (typeof agents)[number]) =>
    agentLabel(item.node, {
      id: item.run.agent_id,
      version: item.run.agent_version,
    });
  const ownerLabel = (task: Task) => {
    const owner = parseOwner(task.owner);
    return owner ? agentLabel(owner.node, owner.agent) : undefined;
  };
  const showSheet = (value: typeof sheetTab) => {
    setSheetTab(value);
    setStatusOpen(true);
  };
  const inspect = (selection: Selection) => {
    setStatusOpen(false);
    open(selection);
  };
  const shownTab =
    desktop && (tab === "canvas" || tab === "graph") ? "conversation" : tab;
  const unavailable = query.isError && (
    <Alert
      className="mx-5 mt-3"
      retry={() => void query.refetch()}
      retryLabel={copy.retry}
    >
      <p className="font-medium">{copy.unavailable}</p>
      <p className="break-words text-muted-foreground">{query.error.message}</p>
    </Alert>
  );
  const decisions = (
    <>
      <UnconfirmedNotice className="mt-3" lines={missingRequests} />
      <ChannelRequests
        className="mt-3"
        requests={scopedRequests}
        open={open}
        tenant={data.access.kind === "subject" ? data.access.tenant : undefined}
      />
    </>
  );
  const canvas = (
    <>
      {desktop && (
        <UnconfirmedNotice className="mx-5 mt-3" lines={missingRequests} />
      )}
      <RequestCanvas
        data={data}
        discovery={discovery}
        tasks={tasks}
        runs={scopedRuns}
        requests={desktop ? scopedRequests : []}
        open={open}
        addTask={() => open({ kind: "task", thread })}
      />
      {query.data && (
        <TimelineStrip
          events={events}
          now={now}
          history={() => showSheet("activity")}
        />
      )}
    </>
  );
  const groups = [
    { label: view.running, statuses: ["RUNNING", "CLAIMED"] },
    { label: view.blocked, statuses: ["BLOCKED", "FAILED"] },
    { label: view.queued, statuses: ["OPEN"] },
    {
      label: view.done,
      statuses: ["COMPLETED", "CANCELLED", "ABANDONED"],
    },
  ];
  const elapsed = (task: Task) => {
    const run = scopedRuns
      .filter((item) => item.run.task_id === task.id)
      .sort((a, b) => b.run.updated_at.localeCompare(a.run.updated_at))[0];
    const end =
      run && terminalRun(run.run) ? Date.parse(run.run.updated_at) : now;
    const minutes = Math.max(
      0,
      Math.round((end - Date.parse(task.created_at)) / 60_000),
    );
    return minutes < 60
      ? `${minutes}m`
      : minutes < 2880
        ? `${Math.floor(minutes / 60)}h ${minutes % 60}m`
        : `${Math.floor(minutes / 1440)}d`;
  };
  const taskPane = (
    <div className="min-h-0 flex-1 overflow-y-auto">
      <div className="flex items-center justify-between gap-2 px-4 py-2.5">
        <span className="text-xs text-muted-foreground">
          <span className="font-mono tabular text-foreground">
            {progress.completed}/{progress.total}
          </span>{" "}
          {words.taskCounts}
        </span>
        <Button
          variant="outline"
          size="sm"
          type="button"
          onClick={() => open({ kind: "task", thread })}
        >
          <Plus />
          {copy.newTask}
        </Button>
      </div>
      <UnconfirmedNotice className="mx-4 mb-2" lines={missingTasks} />
      {tasks.length === 0 && missingTasks.length === 0 && (
        <p className="px-4 py-6 text-center text-xs text-muted-foreground">
          {copy.noTasks}
        </p>
      )}
      {groups.map((group) => {
        const list = tasks.filter((task) =>
          group.statuses.includes(task.status),
        );
        return list.length === 0 ? null : (
          <section key={group.label} className="border-t border-border">
            <h3 className="flex items-center gap-2 px-4 pb-1 pt-3 text-[11px] font-medium text-faint">
              {group.label}
              <span className="font-mono tabular">{list.length}</span>
            </h3>
            <ul>
              {list.map((task) => (
                <li key={task.id}>
                  <button
                    type="button"
                    className="grid w-full grid-cols-[1fr_auto] gap-x-3 gap-y-0.5 px-4 py-2 text-left transition-colors hover:bg-accent"
                    onClick={() => open({ kind: "taskDetail", task })}
                  >
                    <span className="truncate text-[13px] text-foreground">
                      {task.title}
                    </span>
                    <span className="font-mono text-[11px] tabular text-faint">
                      {elapsed(task)}
                    </span>
                    <span className="flex min-w-0 items-center gap-2 text-[11px] text-muted-foreground">
                      <Phase status={task.status} className="text-[11px]" />
                      {ownerLabel(task) && (
                        <span className="truncate">{ownerLabel(task)}</span>
                      )}
                    </span>
                    {(task.dependencies ?? []).length > 0 && (
                      <span className="truncate text-right text-[11px] text-faint">
                        {task.dependencies
                          .map(
                            (id) =>
                              tasks.find((candidate) => candidate.id === id)
                                ?.title,
                          )
                          .filter(Boolean)
                          .join(", ")}
                      </span>
                    )}
                  </button>
                </li>
              ))}
            </ul>
          </section>
        );
      })}
    </div>
  );
  const resultPane = (
    <div className="grid min-h-0 flex-1 content-start gap-5 overflow-y-auto p-4">
      <ChannelFiles thread={thread.id} />
      {data.access.kind === "subject" && (
        <ThreadCapabilities
          thread={thread.id}
          data={data}
          onDeleted={() =>
            // The section opens the first listed Thread, so the list is read
            // again first: the cached one still names the deleted Thread.
            void client.invalidateQueries({ queryKey: ["state"] }).finally(
              () =>
                void navigate({
                  to: "/$section",
                  params: { section: "collaboration" },
                }),
            )
          }
        />
      )}
    </div>
  );
  const conversation = query.isError ? null : (
    <ChannelConversation
      key={thread.id}
      thread={thread.id}
      title={thread.title}
      data={data}
      discovery={discovery}
      visible={shownTab === "conversation"}
      system={system}
      requests={desktop ? undefined : decisions}
    />
  );
  const count = (value: number) => (
    <span className="font-mono text-[11px] tabular text-faint">{value}</span>
  );
  return (
    <section
      className="flex h-full min-h-0 min-w-0 flex-1 flex-col"
      aria-label={thread.title}
    >
      <header className="flex shrink-0 flex-wrap items-center gap-x-6 gap-y-2 border-b border-border px-4 py-2.5 md:px-5 md:py-3">
        <div className="min-w-0 flex-1 basis-60">
          <div className="flex items-center gap-1.5 text-[11px]">
            <span className="truncate font-mono text-faint">
              {card ? `T-${card.number}` : thread.id}
            </span>
            {card && (
              <>
                <button
                  type="button"
                  className="text-muted-foreground underline"
                  onClick={() => void copyReference()}
                >
                  {t("kanbanCopyReference")}
                </button>
                <span role="status">{copyStatus}</span>
              </>
            )}
            <span aria-hidden className="text-faint">
              ·
            </span>
            <span className="inline-flex shrink-0 items-center gap-1.5 font-medium text-muted-foreground">
              <span
                aria-hidden
                className={cn(
                  "size-1.5 rounded-full",
                  state === "active"
                    ? "bg-brand-mark"
                    : state === "paused"
                      ? "bg-warning"
                      : state === "completed"
                        ? "bg-success"
                        : "bg-edge",
                )}
              />
              <span data-status={channelState[state]}>{words[state]}</span>
            </span>
          </div>
          <h1
            aria-label={`# ${thread.title}`}
            className="truncate font-mono text-lg font-semibold tracking-tight text-foreground md:text-xl"
          >
            {thread.title}
          </h1>
          <ThreadScratchSpace
            id={thread.scratch_space_id}
            channel={thread.id}
          />
        </div>
        <div className="flex flex-wrap items-center gap-1.5">
          <button
            type="button"
            aria-label={copy.work}
            title={copy.work}
            onClick={() => showSheet("work")}
            className="mr-1 flex h-8 items-center gap-2 rounded-md px-2 text-xs text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
          >
            <span>{view.tasks}</span>
            <span className="font-mono tabular text-foreground">
              {progress.completed}/{progress.total}
            </span>
            <SegmentedProgress
              tasks={tasks}
              label={view.tasks}
              className="w-20 md:w-28"
            />
          </button>
          <Button
            variant="ghost"
            size="sm"
            aria-label={view.files}
            onClick={() => tools("files")}
          >
            <FileText />
            <span className="hidden sm:inline">{view.files}</span>
          </Button>
          <Button
            variant="outline"
            size="sm"
            aria-label={words.details}
            aria-expanded={statusOpen}
            onClick={() => showSheet("overview")}
          >
            <PanelRight />
            <span className="hidden sm:inline">{view.viewProgress}</span>
          </Button>
          <DropdownMenu>
            <DropdownMenuTrigger asChild>
              <Button variant="ghost" size="icon" aria-label={view.actions}>
                <MoreHorizontal />
              </Button>
            </DropdownMenuTrigger>
            <DropdownMenuContent align="end">
              <DropdownMenuItem onSelect={() => open({ kind: "task", thread })}>
                {copy.newTask}
              </DropdownMenuItem>
              <DropdownMenuSeparator />
              <DropdownMenuItem
                disabled={control.disabled}
                onSelect={() => void control.toggle()}
              >
                {control.paused ? <Play /> : <Pause />}
                {control.label}
              </DropdownMenuItem>
            </DropdownMenuContent>
          </DropdownMenu>
          {desktop && !dockOpen && (
            <Button
              variant="outline"
              size="sm"
              type="button"
              onClick={() => setDockOpen(true)}
            >
              <PanelRightOpen />
              {view.showDock}
            </Button>
          )}
        </div>
        {!query.isError && detail && (outcome || detail.can_update) && (
          <details
            key={thread.id}
            className="max-h-[42vh] min-w-0 basis-full overflow-y-auto text-sm"
          >
            <summary className="cursor-pointer font-medium">
              {outcome ? t("outcomeSummary") : t("completionReview")}
              {review && " · " + t("review_" + review.status)}
            </summary>
            <div className="mt-2 grid gap-3">
              {outcome && <CardOutcome outcome={outcome} />}
              {review && (
                <ThreadReviewActions
                  key={review.review_id + review.status}
                  review={review}
                  threadId={thread.id}
                />
              )}
              {detail.can_update && (
                <ThreadReviewSetting
                  key={detail.thread.revision}
                  thread={detail.thread}
                />
              )}
            </div>
          </details>
        )}
        {control.error && <Alert className="basis-full">{control.error}</Alert>}
      </header>
      <LivePreviewContext.Provider
        value={{ openLive: openLivePreview, availability }}
      >
        <Tabs
          value={shownTab}
          onValueChange={(value) => setTab(value as typeof tab)}
          className="relative flex min-h-0 flex-1 flex-col md:flex-row"
        >
          {!desktop && (
            <TabsList className="bg-surface">
              <TabsTrigger value="conversation">
                {view.conversation}
              </TabsTrigger>
              <TabsTrigger value="canvas">{view.canvas}</TabsTrigger>
              {card && (
                <TabsTrigger value="graph">{t("kanbanGraph")}</TabsTrigger>
              )}
              <TabsTrigger value="tasks">
                {view.tasks}
                {count(tasks.length)}
              </TabsTrigger>
              <TabsTrigger value="results">{view.results}</TabsTrigger>
              <TabsTrigger value="schedules">{view.schedules}</TabsTrigger>
            </TabsList>
          )}
          {desktop ? (
            <div className="flex min-h-0 min-w-0 flex-1 flex-col">
              {unavailable}
              {card ? (
                <Tabs
                  defaultValue="canvas"
                  className="flex min-h-0 flex-1 flex-col"
                >
                  <TabsList>
                    <TabsTrigger value="canvas">{view.canvas}</TabsTrigger>
                    <TabsTrigger value="graph">{t("kanbanGraph")}</TabsTrigger>
                  </TabsList>
                  <TabsContent
                    value="canvas"
                    className="flex min-h-0 flex-1 flex-col"
                  >
                    {canvas}
                  </TabsContent>
                  <TabsContent value="graph" className="min-h-0 overflow-auto">
                    {graphNote}
                  </TabsContent>
                </Tabs>
              ) : (
                canvas
              )}
            </div>
          ) : (
            <TabsContent
              value="canvas"
              className="flex min-h-0 flex-1 flex-col data-[state=inactive]:hidden"
            >
              {unavailable}
              {canvas}
            </TabsContent>
          )}
          {!desktop && card && (
            <TabsContent value="graph" className="min-h-0 overflow-auto">
              {graphNote}
            </TabsContent>
          )}
          {preview && shownTab === "conversation" && (
            <LivePreviewPane
              key={`${preview.run}:${preview.livePreviewId}`}
              selection={preview}
              onClose={closeLivePreview}
            />
          )}
          <aside
            aria-label={view.details}
            hidden={desktop ? !dockOpen : tab === "canvas" || tab === "graph"}
            className="flex min-h-0 flex-1 flex-col bg-surface md:w-[400px] md:flex-none md:border-l md:border-border"
          >
            {desktop && (
              <div className="flex items-stretch border-b border-border">
                <TabsList className="flex-1 border-b-0">
                  <TabsTrigger value="conversation">
                    {view.conversation}
                    {count(query.data?.messages?.length ?? 0)}
                  </TabsTrigger>
                  <TabsTrigger value="tasks">
                    {view.tasks}
                    {count(tasks.length)}
                  </TabsTrigger>
                  <TabsTrigger value="results">{view.results}</TabsTrigger>
                  <TabsTrigger value="schedules">{view.schedules}</TabsTrigger>
                </TabsList>
                <Button
                  variant="ghost"
                  size="icon"
                  type="button"
                  className="mr-1.5 self-center"
                  aria-label={view.hideDock}
                  onClick={() => setDockOpen(false)}
                >
                  <PanelRightClose />
                </Button>
              </div>
            )}
            {!desktop && unavailable}
            <TabsContent
              value="conversation"
              forceMount
              className="flex min-h-0 flex-1 flex-col data-[state=inactive]:hidden"
            >
              {exchangeGoal && (
                <p className="border-b px-3 py-2 text-sm">
                  <strong>{t("taskGoal")}</strong> · {exchangeGoal}
                </p>
              )}
              {conversation}
            </TabsContent>
            <TabsContent value="tasks" className="flex min-h-0 flex-1 flex-col">
              {taskPane}
            </TabsContent>
            <TabsContent
              value="results"
              className="flex min-h-0 flex-1 flex-col"
            >
              {resultPane}
            </TabsContent>
            <TabsContent
              value="schedules"
              className="flex min-h-0 flex-1 flex-col overflow-y-auto"
            >
              <DutiesPanel
                data={data}
                scope={{ kind: "thread", thread: thread.id }}
              />
            </TabsContent>
          </aside>
        </Tabs>
      </LivePreviewContext.Provider>
      <Sheet open={statusOpen} onOpenChange={setStatusOpen}>
        <SheetContent closeLabel={t("close")} className="gap-0 p-0">
          <SheetHeader className="border-b border-border px-5 pb-3 pt-4">
            <SheetTitle>{view.progressTitle}</SheetTitle>
            <SheetDescription className="text-xs">
              {thread.title}
            </SheetDescription>
          </SheetHeader>
          <Tabs
            value={sheetTab}
            onValueChange={(value) => setSheetTab(value as typeof sheetTab)}
            className="flex min-h-0 flex-1 flex-col"
          >
            <div className="flex items-stretch border-b border-border pr-2">
              <TabsList className="flex-1 border-b-0 px-5">
                <TabsTrigger value="overview">{view.overview}</TabsTrigger>
                <TabsTrigger value="work">{copy.work}</TabsTrigger>
                <TabsTrigger value="results">{copy.files}</TabsTrigger>
                <TabsTrigger value="activity">{copy.activity}</TabsTrigger>
              </TabsList>
              <Button
                variant="ghost"
                size="sm"
                type="button"
                className="self-center"
                onClick={() => {
                  setStatusOpen(false);
                  tools("progress");
                }}
              >
                {view.recovery}
              </Button>
            </div>
            <TabsContent
              value="overview"
              className="flex min-h-0 flex-1 flex-col px-5 py-4"
            >
              <ChannelStatus
                thread={thread}
                data={data}
                tasks={tasks}
                runs={scopedRuns}
                waiting={scopedRequests.length}
                discovery={discovery}
                open={inspect}
                showTasks={() => setSheetTab("work")}
                unconfirmed={missingTasks}
              />
            </TabsContent>
            <TabsContent
              value="work"
              className="grid min-h-0 flex-1 content-start gap-5 overflow-y-auto px-5 py-4"
            >
              <div className="flex flex-wrap items-center gap-x-4 gap-y-2">
                <dl
                  className="flex flex-1 flex-wrap gap-x-4 gap-y-1 text-xs"
                  aria-label={copy.taskProgress}
                >
                  {[
                    [copy.completed, `${progress.completed}/${progress.total}`],
                    [copy.active, progress.active],
                    [copy.attention, progress.attention],
                  ].map(([term, value]) => (
                    <div key={term} className="flex gap-1.5">
                      <dt className="text-faint">{term}</dt>
                      <dd className="font-mono tabular text-foreground">
                        {value}
                      </dd>
                    </div>
                  ))}
                </dl>
                <Button
                  variant="outline"
                  size="sm"
                  type="button"
                  onClick={() => inspect({ kind: "task", thread })}
                >
                  <Plus />
                  {copy.newTask}
                </Button>
              </div>
              <UnconfirmedNotice lines={missingTasks} />
              {tasks.length === 0 ? (
                missingTasks.length === 0 && (
                  <p className="text-xs text-muted-foreground">
                    {copy.noTasks}
                  </p>
                )
              ) : (
                <ul className="divide-y divide-border rounded-md border border-border">
                  {tasks.map((task) => (
                    <li key={task.id}>
                      <button
                        type="button"
                        className="flex w-full items-start gap-3 px-3 py-2.5 text-left transition-colors hover:bg-accent"
                        onClick={() => inspect({ kind: "taskDetail", task })}
                      >
                        <span className="grid min-w-0 flex-1 gap-0.5">
                          <strong className="truncate text-[13px] font-medium text-foreground">
                            {task.title}
                          </strong>
                          <small className="line-clamp-2 text-xs text-muted-foreground">
                            {task.description}
                          </small>
                        </span>
                        <Badge value={task.status} />
                      </button>
                    </li>
                  ))}
                </ul>
              )}
              <section className="grid gap-2">
                <h3
                  id={`participants-${thread.id}`}
                  className="text-[11px] font-medium text-faint"
                >
                  {copy.participants}
                </h3>
                <ul
                  aria-labelledby={`participants-${thread.id}`}
                  className="divide-y divide-border rounded-md border border-border"
                >
                  {agents.map((item) => {
                    const ref = {
                      id: item.run.agent_id,
                      version: item.run.agent_version,
                    };
                    const label = (
                      <>
                        <span className="truncate text-[13px] text-foreground">
                          {participantLabel(item)}
                        </span>
                        <small className="truncate font-mono text-[11px] text-faint">
                          <ReferenceName id={item.node} />
                        </small>
                      </>
                    );
                    return (
                      <li key={`${item.node}:${JSON.stringify(ref)}`}>
                        <div className="flex items-center justify-between gap-3 px-3 py-2">
                          {label}
                        </div>
                      </li>
                    );
                  })}
                </ul>
              </section>
            </TabsContent>
            <TabsContent
              value="results"
              className="grid min-h-0 flex-1 content-start gap-5 overflow-y-auto px-5 py-4"
            >
              <ChannelFiles thread={thread.id} />
            </TabsContent>
            <TabsContent
              value="activity"
              className="grid min-h-0 flex-1 content-start gap-4 overflow-y-auto px-5 py-4"
            >
              <p className="text-xs text-muted-foreground">
                {t("threadActivityHistory")}
              </p>
              <UnconfirmedNotice lines={missingRuns} />
              {scopedRuns.length > 0 && (
                <ul className="divide-y divide-border rounded-md border border-border">
                  {scopedRuns.map((item) => (
                    <li key={`${item.node}:${item.run.id}`}>
                      <button
                        type="button"
                        className="flex w-full items-center gap-3 px-3 py-2 text-left transition-colors hover:bg-accent"
                        onClick={() => inspect({ kind: "run", ...item })}
                      >
                        <span className="grid min-w-0 flex-1">
                          <span className="truncate text-[13px] text-foreground">
                            {participantLabel(item)}
                          </span>
                          <small className="truncate font-mono text-[11px] text-faint">
                            <ReferenceName id={item.node} />
                          </small>
                        </span>
                        <Badge value={runDisplayStatus(item.run)} />
                      </button>
                    </li>
                  ))}
                </ul>
              )}
              <UnconfirmedNotice lines={missingEvents} />
              {eventPages.cursor && (
                <Button
                  variant="outline"
                  size="sm"
                  disabled={eventPages.loading}
                  onClick={() => void eventPages.loadMore()}
                >
                  {locale === "ja-JP"
                    ? "以前のイベントを表示"
                    : "Show older events"}
                </Button>
              )}
              {eventPages.error && (
                <p role="status">
                  {locale === "ja-JP"
                    ? "以前のイベントを取得できませんでした。"
                    : "Could not load older events."}
                </p>
              )}
              {events.length > 0 && (
                <ul className="divide-y divide-border rounded-md border border-border">
                  {[...events].reverse().map((event) => (
                    <li key={event.id}>
                      <details className="group">
                        <summary className="flex cursor-pointer list-none items-center gap-2 px-3 py-2 text-xs transition-colors hover:bg-accent [&::-webkit-details-marker]:hidden">
                          <ChevronRight
                            aria-hidden
                            className="size-3.5 shrink-0 text-faint transition-transform group-open:rotate-90"
                          />
                          <span className="font-mono text-foreground">
                            {event.kind}
                          </span>
                          <span className="ml-auto font-mono tabular text-faint">
                            {new Date(event.created_at).toLocaleString(locale)}
                          </span>
                        </summary>
                        <div className="px-3 pb-3">
                          <RecordView value={event.data} />
                        </div>
                      </details>
                    </li>
                  ))}
                </ul>
              )}
            </TabsContent>
          </Tabs>
        </SheetContent>
      </Sheet>
    </section>
  );
}
