import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useNavigate, useParams, useSearch } from "@tanstack/react-router";
import { PanelRight, Square } from "lucide-react";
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
import { useScreenTitle } from "../shell/title";
import { localized, useCopy, useI18n } from "../ui";
import { useMedia } from "../use-media";
import { useWide } from "../use-wide";
import { useWorkspace } from "../workspaces/context";
import { ActivityView } from "./activity";
import { ArtifactViewer } from "./artifact-viewer";
import { TaskContext, useTask, type RunEngine } from "./context";
import { ConversationView } from "./conversation";
import { taskWords } from "./copy";
import { GoalDialog } from "./goal-dialog";
import { TaskInspector } from "./inspector";
import {
  isOpen,
  mayDecide,
  runNames,
  taskTone,
  taskViews,
  type TaskView,
} from "./model";

const text = localized<{
  views: Record<TaskView, string>;
  overview: string;
  stop: string;
  stopTitle: string;
  stopBody: string;
}>(
  {
    views: { conversation: "Conversation", activity: "Activity" },
    overview: "Goal, outcomes & usage",
    stop: "Stop Task",
    stopTitle: "Stop this Task?",
    stopBody:
      "All active Runs will terminate immediately and no new judgments will start. Published Artifacts and messages remain readable, and already-dispatched external calls aren't undone. Stopped Tasks can't be resumed.",
  },
  {
    views: { conversation: "会話", activity: "アクティビティ" },
    overview: "ゴール・成果物・利用状況",
    stop: "タスクを停止",
    stopTitle: "このタスクを停止しますか？",
    stopBody:
      "すべての Run が即座に終了し、新規の判定も開始されなくなります。公開済みの成果物と会話履歴は保持されますが、送信済みの外部操作は取り消されません。停止したタスクは再開できません。",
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

/** What to call the Runs of a Task, and what each of them works with. */
function useRuns(runs: TaskRun[]): {
  names: ReadonlyMap<string, string>;
  agentName: (id: string) => string;
  engines: ReadonlyMap<string, RunEngine>;
} {
  const words = useCopy(taskWords);
  const { workspace } = useWorkspace();
  const agents = useQuery(queries.agents(workspace.id)).data;
  const models = useQuery(queries.models(workspace.id)).data;
  const agentOf = (id: string) => agents?.find((agent) => agent.id === id);
  // A specialist is made for this Task only, so no list has it.
  const specialists = new Set(
    runs
      .filter((run) => run.is_task_local_specialist)
      .map((run) => run.agent_id),
  );
  const agentName = (id: string) =>
    agentOf(id)?.name ?? (specialists.has(id) ? words.specialist : shortId(id));
  // Its Agent's name, or its part in the Task when it has no Agent.
  const names = runNames(runs, (run) => {
    if (run.role_kind === "goal_judge") return words.judge;
    if (run.role_kind === "dreaming") return words.dreaming;
    return agentName(run.agent_id);
  });
  const providerOf = (run: TaskRun) =>
    models?.find(({ id }) => id === agentOf(run.agent_id)?.model_id)?.provider;
  const engines = new Map(
    runs.map((run) => [
      run.id,
      { kind: run.engine_kind, provider: providerOf(run) },
    ]),
  );
  return { names, agentName, engines };
}

function TaskScreen({ task }: { task: TaskDetail }) {
  const client = useQueryClient();
  const { workspace, identity } = useWorkspace();
  const people = usePeople();
  const { names, agentName, engines } = useRuns(task.runs);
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
        agentName,
        engineOf: (id) => engines.get(id) ?? null,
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

/** From this width on, the Goal and the outcomes stand beside the work. */
const PANE_FROM = 900;

function TaskFrame() {
  const copy = useCopy(text);
  const words = useCopy(taskWords);
  const { t } = useI18n();
  const { workspace, identity } = useWorkspace();
  const { task } = useTask();
  const { view = "conversation", card } = useSearch({
    from: "/signed-in/w/$ws/tasks/$task",
  });
  const navigate = useNavigate({ from: "/w/$ws/tasks/$task" });
  const frame = useRef<HTMLDivElement>(null);
  const beside = useWide(frame, PANE_FROM);
  // On a smaller screen a graph is too small to read or to touch.
  const roomy = useMedia("(min-width: 768px)");
  const [overview, setOverview] = useState(false);
  const [pane, setPane] = useState<HTMLElement | null>(null);
  useScreenTitle(task.title);
  const show = (next: TaskView) =>
    navigate({
      search: next === "activity" ? { view: next } : {},
      replace: true,
    });
  return (
    <div ref={frame} className="flex min-h-0 flex-1 flex-col">
      <ScreenHeader
        title={task.title}
        status={
          <StateBadge tone={taskTone[task.status]}>
            {words.status[task.status]}
          </StateBadge>
        }
        actions={
          <>
            {!beside && (
              <Button
                type="button"
                variant="outline"
                size="sm"
                onClick={() => setOverview(true)}
              >
                <PanelRight aria-hidden />
                {copy.overview}
              </Button>
            )}
            {mayDecide(task, workspace, identity) && <StopButton />}
          </>
        }
      />
      <div className="flex min-h-0 flex-1">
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
          {/* Stays mounted, so that a draft survives a look at the Activity. */}
          <TabsContent
            value="conversation"
            forceMount
            className="flex flex-1 flex-col data-[state=inactive]:hidden"
          >
            <ConversationView active={view === "conversation"} named={card} />
          </TabsContent>
          <TabsContent
            value="activity"
            className="flex flex-1 flex-col data-[state=inactive]:hidden"
          >
            <ActivityView roomy={roomy} pane={pane} />
          </TabsContent>
        </Tabs>
        {beside && (
          <aside
            aria-label={copy.overview}
            className="min-h-0 w-[340px] shrink-0 overflow-y-auto border-l border-border bg-surface"
          >
            {/* What someone picks in the graph takes the place of the rest. */}
            <div ref={setPane} className="peer" />
            <div className="peer-not-empty:hidden">
              <TaskInspector />
            </div>
          </aside>
        )}
      </div>
      <Sheet open={overview && !beside} onOpenChange={setOverview}>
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
