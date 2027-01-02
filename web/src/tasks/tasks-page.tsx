import { useQuery } from "@tanstack/react-query";
import { Link, useNavigate, useSearch } from "@tanstack/react-router";
import { ChevronRight, Plus } from "lucide-react";
import { useState } from "react";
import { queries } from "../api/queries";
import type { Task } from "../api/types";
import { decisionsByTask } from "../approvals/model";
import { FilterTabs } from "../components/filter-tabs";
import { Loaded } from "../components/form";
import {
  Dot,
  MainColumn,
  RowList,
  ScreenHeader,
  StateBadge,
} from "../components/patterns";
import { SearchInput } from "../components/search-input";
import { Button } from "../components/ui/button";
import { formatDateTime, formatRelative } from "../format";
import { describeProvenance } from "../mcp/provenance-model";
import { usePeople } from "../people";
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
import { NewTaskDialog, NewTaskForm } from "./new-task";

const text = localized<{
  title: string;
  add: string;
  show: string;
  filters: Record<TaskFilter, string>;
  search: string;
  none: string;
  first: string;
  firstBody: string;
  revision: (revision: number) => string;
  duty: string;
  decisions: (count: number) => string;
}>(
  {
    title: "Tasks",
    add: "New Task",
    show: "Status filter",
    filters: {
      open: "Active",
      waiting: "Needs input",
      closed: "Completed",
      all: "All",
    },
    search: "Filter Tasks by title",
    none: "No Tasks match your filter.",
    first: "Launch your first Task",
    firstBody:
      "State the Goal you want achieved. Peer Agents collaborate autonomously while you track progress in one unified thread.",
    revision: (revision) => `Goal rev ${revision}`,
    duty: "Triggered by Duty",
    decisions: (count) =>
      count === 1 ? "1 approval pending" : `${count} approvals pending`,
  },
  {
    title: "タスク",
    add: "新規タスク",
    show: "ステータス絞り込み",
    filters: {
      open: "進行中",
      waiting: "対応待ち",
      closed: "完了済み",
      all: "すべて",
    },
    search: "タスクタイトルで検索",
    none: "条件に一致するタスクがありません。",
    first: "最初のタスクを始めましょう",
    firstBody:
      "達成したいゴールを入力してください。複数のエージェントが協調して作業を進め、1 つのスレッドで進捗を確認できます。",
    revision: (revision) => `ゴール v${revision}`,
    duty: "定期タスク起動",
    decisions: (count) => `承認待ちの外部操作 ${count} 件`,
  },
);

export const TasksPage = () => {
  const copy = useCopy(text);
  const { workspace } = useWorkspace();
  const { new: creating } = useSearch({ from: "/signed-in/w/$ws/tasks" });
  const navigate = useNavigate({ from: "/w/$ws/tasks" });
  const tasks = useQuery(queries.tasks(workspace.id));
  const approvals = useQuery(queries.approvals(workspace.id));
  const decisions = decisionsByTask(approvals.data ?? []);
  const [filter, setFilter] = useState<TaskFilter>("open");
  const [query, setQuery] = useState("");
  const some = tasks.data !== undefined && tasks.data.length > 0;
  return (
    <>
      <ScreenHeader
        title={copy.title}
        actions={
          some && (
            <Button
              type="button"
              size="sm"
              onClick={() => void navigate({ search: { new: true } })}
            >
              <Plus aria-hidden />
              {copy.add}
            </Button>
          )
        }
      />
      <MainColumn wide>
        <Loaded query={tasks}>
          {(all) => {
            if (all.length === 0)
              return (
                <section className="grid min-w-0 max-w-3xl gap-6 pt-2 md:pt-6">
                  <div className="grid gap-1.5">
                    <h2 className="text-lg font-semibold tracking-tight">
                      {copy.first}
                    </h2>
                    <p className="max-w-[68ch] text-[13px] leading-relaxed text-muted-foreground">
                      {copy.firstBody}
                    </p>
                  </div>
                  <NewTaskForm />
                </section>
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
      {/* Without any Task the form is on the screen itself. */}
      {creating && some && (
        <NewTaskDialog
          close={() => void navigate({ search: {}, replace: true })}
        />
      )}
    </>
  );
};

const TaskRow = ({ task, decisions }: { task: Task; decisions: number }) => {
  const copy = useCopy(text);
  const words = useCopy(taskWords);
  const { locale } = useI18n();
  const { workspace } = useWorkspace();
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
          {workspace.tenant_kind === "shared" && (
            <span>{nameOf(task.requester_identity_id)}</span>
          )}
          {task.mcp_client && (
            <span>{describeProvenance(task.mcp_client, locale)?.viaLabel}</span>
          )}
          <span>{copy.revision(task.current_goal_revision)}</span>
          {task.duty_event_id && <span>{copy.duty}</span>}
          {isOpen(task) && decisions > 0 && (
            <span className="text-warning">{copy.decisions(decisions)}</span>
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
};
