import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useNavigate, useParams, useSearch } from "@tanstack/react-router";
import { PanelRight, Square, Target } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { api } from "../api/client";
import { queries, taskKey } from "../api/queries";
import type { ArtifactRef, TaskDetail, TaskRun } from "../api/types";
import { ConfirmDialog, Loaded } from "../components/form";
import { ScreenHeader, StateBadge } from "../components/patterns";
import { Button } from "../components/ui/button";
import {
  Sheet,
  SheetContent,
  SheetHeader,
  SheetTitle,
} from "../components/ui/sheet";
import {
  Tabs,
  TabsContent,
  TabsList,
  TabsTrigger,
} from "../components/ui/tabs";
import { shortId } from "../format";
import { usePeople } from "../people";
import { localized, useCopy, useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { ArtifactViewer } from "./artifact-viewer";
import { ArtifactsView } from "./artifacts";
import { AttentionList } from "./attention";
import { BoardView } from "./board";
import { CandidatesView } from "./candidates";
import { TaskContext, useTask } from "./context";
import { ConversationView } from "./conversation";
import { taskWords } from "./copy";
import { GoalDialog } from "./goal-dialog";
import { TaskInspector } from "./inspector";
import {
  isOpen,
  mayReviseGoal,
  mayStop,
  runNames,
  taskTone,
  taskViews,
  type TaskView,
} from "./model";
import { RunsView } from "./runs";

const text = localized<{
  views: Record<TaskView, string>;
  overview: string;
  revise: string;
  stop: string;
  stopTitle: string;
  stopBody: string;
}>(
  {
    views: {
      conversation: "Conversation",
      board: "Board",
      candidates: "Candidates",
      artifacts: "Artifacts",
      runs: "Runs",
    },
    overview: "Goal, result and spending",
    revise: "Revise Goal",
    stop: "Stop Task",
    stopTitle: "Stop this Task?",
    stopBody:
      "Every Run stops at once and no judgment starts. Published Artifacts and the conversation stay readable, and nothing takes back a call that already went out. A stopped Task cannot go on.",
  },
  {
    views: {
      conversation: "会話",
      board: "ボード",
      candidates: "完了候補",
      artifacts: "アーティファクト",
      runs: "Run",
    },
    overview: "ゴール・成果物・費用",
    revise: "ゴールを改訂",
    stop: "タスクを停止",
    stopTitle: "このタスクを停止しますか？",
    stopBody:
      "すべての Run がすぐに止まり、判定も始まらなくなります。公開済みのアーティファクトと会話は読めるまま残ります。すでに送信した外部操作は取り消されません。停止したタスクは再開できません。",
  },
);

export function TaskPage() {
  const { ws, task } = useParams({ from: "/signed-in/w/$ws/tasks/$task" });
  const query = useQuery(queries.task(ws, task));
  if (query.data === undefined)
    return (
      <div className="px-4 py-3 md:px-6">
        <Loaded query={query}>{() => null}</Loaded>
      </div>
    );
  // Drafts and open dialogs belong to the Task they were made in.
  return <TaskScreen key={task} task={query.data} />;
}

/** What to call a Run: its Agent's name, or its part when it has no Agent. */
function useRunNames(runs: TaskRun[]): ReadonlyMap<string, string> {
  const words = useCopy(taskWords);
  const { workspace } = useWorkspace();
  const agents = useQuery(queries.agents(workspace.id)).data;
  return runNames(runs, (run) => {
    if (run.role_kind === "goal_judge") return words.judge;
    if (run.role_kind === "dreaming") return words.dreaming;
    return (
      agents?.find((agent) => agent.id === run.agent_id)?.name ??
      (run.is_task_local_specialist ? words.specialist : shortId(run.agent_id))
    );
  });
}

function TaskScreen({ task }: { task: TaskDetail }) {
  const client = useQueryClient();
  const { workspace, identity } = useWorkspace();
  const people = usePeople();
  const names = useRunNames(task.runs);
  const open = isOpen(task);
  const artifacts = useQuery(queries.artifacts(workspace.id, task.id, open));
  const [shown, setShown] = useState<ArtifactRef>();
  const [goalDraft, setGoalDraft] = useState<{ text?: string }>();
  useEffect(() => {
    // Views stop asking once the Task ends, so read its last state again.
    if (!open)
      void client.invalidateQueries({
        queryKey: taskKey(workspace.id, task.id),
      });
  }, [client, open, workspace.id, task.id]);
  return (
    <TaskContext
      value={{
        task,
        open,
        requester: task.requester_identity_id === identity,
        runName: (id) => names.get(id) ?? id,
        personName: people.nameOf,
        mentionName: (id) =>
          names.get(id) ?? (people.isMember(id) ? people.nameOf(id) : null),
        artifacts: artifacts.data ?? [],
        showArtifact: setShown,
        reviseGoal: (draft) => setGoalDraft({ text: draft }),
      }}
    >
      <TaskFrame />
      {shown && (
        <ArtifactViewer artifact={shown} close={() => setShown(undefined)} />
      )}
      {goalDraft && (
        <GoalDialog
          draft={goalDraft.text}
          close={() => setGoalDraft(undefined)}
        />
      )}
    </TaskContext>
  );
}

function TaskFrame() {
  const copy = useCopy(text);
  const words = useCopy(taskWords);
  const { t } = useI18n();
  const { workspace, identity } = useWorkspace();
  const { task, reviseGoal } = useTask();
  const { view = "conversation" } = useSearch({
    from: "/signed-in/w/$ws/tasks/$task",
  });
  const navigate = useNavigate({ from: "/w/$ws/tasks/$task" });
  const [overview, setOverview] = useState(false);
  const composer = useRef<HTMLTextAreaElement>(null);
  const show = (next: TaskView) =>
    navigate({
      search: next === "conversation" ? {} : { view: next },
      replace: true,
    });
  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <ScreenHeader
        title={task.title}
        status={
          <StateBadge tone={taskTone[task.status]}>
            {words.status[task.status]}
          </StateBadge>
        }
        actions={
          <>
            <Button
              type="button"
              variant="outline"
              size="sm"
              className="lg:hidden"
              onClick={() => setOverview(true)}
            >
              <PanelRight aria-hidden />
              {copy.overview}
            </Button>
            {mayReviseGoal(task, identity) && (
              <Button
                type="button"
                variant="outline"
                size="sm"
                onClick={() => reviseGoal()}
              >
                <Target aria-hidden />
                {copy.revise}
              </Button>
            )}
            {mayStop(task, workspace, identity) && <StopButton />}
          </>
        }
      />
      <AttentionList
        answer={async () => {
          await show("conversation");
          composer.current?.focus();
        }}
      />
      <div className="min-h-0 flex-1 max-lg:flex lg:grid lg:grid-cols-[minmax(0,1fr)_340px]">
        <Tabs
          value={view}
          onValueChange={(value) => void show(value as TaskView)}
          className="flex min-h-0 min-w-0 flex-1 flex-col"
        >
          <TabsList aria-label={task.title} className="md:px-6">
            {taskViews.map((name) => (
              <TabsTrigger key={name} value={name}>
                {copy.views[name]}
              </TabsTrigger>
            ))}
          </TabsList>
          {/* Stays mounted, so that a draft survives a look at the Board. */}
          <TabsContent
            value="conversation"
            forceMount
            className="flex flex-1 flex-col data-[state=inactive]:hidden"
          >
            <ConversationView
              active={view === "conversation"}
              composer={composer}
            />
          </TabsContent>
          {(
            [
              ["board", BoardView],
              ["candidates", CandidatesView],
              ["artifacts", ArtifactsView],
              ["runs", RunsView],
            ] as const
          ).map(([name, View]) => (
            <TabsContent
              key={name}
              value={name}
              className="flex-1 overflow-y-auto px-4 py-4 md:px-6"
            >
              <View />
            </TabsContent>
          ))}
        </Tabs>
        <aside
          aria-label={copy.overview}
          className="hidden min-h-0 overflow-y-auto border-l border-border bg-surface lg:block"
        >
          <TaskInspector />
        </aside>
      </div>
      <Sheet open={overview} onOpenChange={setOverview}>
        <SheetContent
          closeLabel={t("close")}
          aria-describedby={undefined}
          className="gap-0 overflow-y-auto p-0"
        >
          <SheetHeader className="px-4 py-3">
            <SheetTitle>{copy.overview}</SheetTitle>
          </SheetHeader>
          <TaskInspector />
        </SheetContent>
      </Sheet>
    </div>
  );
}

function StopButton() {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  const { task } = useTask();
  const [confirming, setConfirming] = useState(false);
  const stop = useMutation({
    mutationFn: () => api.tasks.stop(workspace.id, task.id),
    onSuccess: async () => {
      setConfirming(false);
      await Promise.all([
        client.invalidateQueries({ queryKey: taskKey(workspace.id, task.id) }),
        client.invalidateQueries(queries.tasks(workspace.id)),
      ]);
    },
  });
  return (
    <>
      <Button
        type="button"
        variant="outline"
        size="sm"
        onClick={() => setConfirming(true)}
      >
        <Square aria-hidden />
        {copy.stop}
      </Button>
      {confirming && (
        <ConfirmDialog
          title={copy.stopTitle}
          label={copy.stop}
          pending={stop.isPending}
          error={stop.error}
          confirm={() => stop.mutate()}
          close={() => {
            stop.reset();
            setConfirming(false);
          }}
        >
          <p>{copy.stopBody}</p>
        </ConfirmDialog>
      )}
    </>
  );
}
