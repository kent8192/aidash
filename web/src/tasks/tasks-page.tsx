import { useQuery } from "@tanstack/react-query";
import { Link, useNavigate, useSearch } from "@tanstack/react-router";
import { ChevronRight, ListChecks, Plus } from "lucide-react";
import { useState } from "react";
import { queries } from "../api/queries";
import type { Task } from "../api/types";
import { decisionsByTask } from "../approvals/model";
import { FilterTabs } from "../components/filter-tabs";
import { Loaded } from "../components/form";
import {
  Dot,
  EmptyState,
  MainColumn,
  RowList,
  ScreenHeader,
  StateBadge,
} from "../components/patterns";
import { SearchInput } from "../components/search-input";
import { Button } from "../components/ui/button";
import { formatDateTime, formatRelative } from "../format";
import { usePeople } from "../people";
import { shellCopy } from "../shell/copy";
import { localized, useCopy, useI18n } from "../ui";
import { useNow } from "../use-now";
import { useWorkspace } from "../workspaces/context";
import { taskWords } from "./copy";
import {
  filterTasks,
  isOpen,
  taskFilters,
  taskTone,
  type TaskFilter,
} from "./model";
import { emptyDraft, NewTaskDialog } from "./new-task";

const text = localized<{
  title: string;
  add: string;
  show: string;
  filters: Record<TaskFilter, string>;
  search: string;
  none: string;
  empty: string;
  emptyBody: string;
  revision: (revision: number) => string;
  duty: string;
}>(
  {
    title: "Tasks",
    add: "New Task",
    show: "Show",
    filters: {
      open: "Open",
      waiting: "Waiting for a person",
      closed: "Finished",
      all: "All",
    },
    search: "Find a Task by its title",
    none: "No Task matches.",
    empty: "No Tasks yet",
    emptyBody:
      "Describe what you want done. Several Agents take it on together, and you follow them in one conversation.",
    revision: (revision) => `Goal revision ${revision}`,
    duty: "From a Duty",
  },
  {
    title: "タスク",
    add: "新しいタスク",
    show: "表示",
    filters: {
      open: "進行中",
      waiting: "人の判断待ち",
      closed: "終了",
      all: "すべて",
    },
    search: "タイトルで探す",
    none: "一致するタスクがありません。",
    empty: "タスクはまだありません",
    emptyBody:
      "してほしいことを書いてください。複数のエージェントが一緒に取り組み、進み具合は 1 つの会話で追えます。",
    revision: (revision) => `ゴール第 ${revision} 版`,
    duty: "職務から開始",
  },
);

export function TasksPage() {
  const copy = useCopy(text);
  const { workspace } = useWorkspace();
  const { new: creating } = useSearch({ from: "/signed-in/w/$ws/tasks" });
  const navigate = useNavigate({ from: "/w/$ws/tasks" });
  const tasks = useQuery(queries.tasks(workspace.id));
  const approvals = useQuery(queries.approvals(workspace.id));
  const decisions = decisionsByTask(approvals.data ?? []);
  const [filter, setFilter] = useState<TaskFilter>("open");
  const [query, setQuery] = useState("");
  const [draft, setDraft] = useState(emptyDraft);
  const create = () => navigate({ search: { new: true } });
  return (
    <>
      <ScreenHeader
        title={copy.title}
        actions={
          <Button type="button" size="sm" onClick={() => void create()}>
            <Plus aria-hidden />
            {copy.add}
          </Button>
        }
      />
      <MainColumn wide>
        <Loaded query={tasks}>
          {(all) => {
            if (all.length === 0)
              return (
                <EmptyState
                  icon={<ListChecks />}
                  title={copy.empty}
                  action={
                    <Button type="button" onClick={() => void create()}>
                      <Plus aria-hidden />
                      {copy.add}
                    </Button>
                  }
                >
                  {copy.emptyBody}
                </EmptyState>
              );
            const shown = filterTasks(all, filter, query, decisions);
            return (
              <div className="grid min-w-0 gap-3">
                <div className="flex flex-wrap items-center gap-x-4 gap-y-2">
                  <FilterTabs
                    label={copy.show}
                    value={filter}
                    onChange={setFilter}
                    options={taskFilters.map((value) => ({
                      value,
                      label: copy.filters[value],
                      count: filterTasks(all, value, "", decisions).length,
                    }))}
                  />
                  <SearchInput
                    label={copy.search}
                    value={query}
                    className="min-w-52 flex-1 sm:max-w-xs"
                    onChange={(event) => setQuery(event.target.value)}
                  />
                </div>
                {shown.length === 0 ? (
                  <p className="py-3 text-xs text-muted-foreground">
                    {copy.none}
                  </p>
                ) : (
                  <RowList>
                    {shown.map((task) => (
                      <TaskRow
                        key={task.id}
                        task={task}
                        decisions={decisions.get(task.id) ?? 0}
                      />
                    ))}
                  </RowList>
                )}
              </div>
            );
          }}
        </Loaded>
      </MainColumn>
      {creating && (
        <NewTaskDialog
          draft={draft}
          setDraft={setDraft}
          close={() => void navigate({ search: {}, replace: true })}
        />
      )}
    </>
  );
}

function TaskRow({ task, decisions }: { task: Task; decisions: number }) {
  const copy = useCopy(text);
  const { pending } = useCopy(shellCopy);
  const words = useCopy(taskWords);
  const { locale } = useI18n();
  const { nameOf } = usePeople();
  const now = useNow(30_000);
  return (
    <Link
      to="/w/$ws/tasks/$task"
      params={{ ws: task.workspace_id, task: task.id }}
      className="group flex min-h-14 items-center gap-3 px-1 py-2 transition-colors duration-150 hover:bg-accent sm:px-2"
    >
      <Dot tone={taskTone[task.status]} />
      <span className="min-w-0 flex-1">
        <span className="block truncate text-[13px] font-medium text-foreground">
          {task.title}
        </span>
        <span className="flex flex-wrap gap-x-2 text-[11px] text-faint">
          <span>{nameOf(task.requester_identity_id)}</span>
          <span>{copy.revision(task.current_goal_revision)}</span>
          {task.duty_event_id && <span>{copy.duty}</span>}
          {isOpen(task) && decisions > 0 && (
            <span className="text-warning">{pending(decisions)}</span>
          )}
          <time
            dateTime={task.updated_at}
            title={formatDateTime(task.updated_at, locale)}
          >
            {formatRelative(task.updated_at, now, locale)}
          </time>
        </span>
      </span>
      <StateBadge tone={taskTone[task.status]}>
        {words.status[task.status]}
      </StateBadge>
      <ChevronRight
        aria-hidden
        className="size-3.5 shrink-0 text-faint transition-transform duration-150 group-hover:translate-x-0.5 max-sm:hidden"
      />
    </Link>
  );
}
