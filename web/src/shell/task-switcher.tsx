import { useQuery } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { ChevronDown } from "lucide-react";
import { useRef, useState, type KeyboardEvent, type RefObject } from "react";
import { queries } from "../api/queries";
import type { Task } from "../api/types";
import { Loaded } from "../components/form";
import { Dot } from "../components/patterns";
import { SearchInput } from "../components/search-input";
import { Kbd } from "../components/ui/kbd";
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from "../components/ui/popover";
import { filterTasks, taskTone } from "../tasks/model";
import { useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { shellCopy } from "./copy";
import { menuItem } from "./styles";

/** Up and Down move between the search box and the Tasks under it. */
function moveFocus(event: KeyboardEvent<HTMLElement>) {
  if (event.key !== "ArrowDown" && event.key !== "ArrowUp") return;
  const stops = [
    ...event.currentTarget.querySelectorAll<HTMLElement>("input, a"),
  ];
  const at = stops.indexOf(document.activeElement as HTMLElement);
  const next = stops[at + (event.key === "ArrowDown" ? 1 : -1)];
  if (!next) return;
  event.preventDefault();
  next.focus();
}

/** Searchable Tasks, open ones first. */
export function TaskList({
  current,
  searchInput,
  onNavigate,
}: {
  current?: string;
  searchInput?: RefObject<HTMLInputElement | null>;
  onNavigate: () => void;
}) {
  const copy = useCopy(shellCopy);
  const { workspace } = useWorkspace();
  const [query, setQuery] = useState("");
  const tasks = useQuery(queries.tasks(workspace.id));
  const groupsOf = (all: Task[]) =>
    [
      { label: copy.openTasks, tasks: filterTasks(all, "open", query) },
      { label: copy.finishedTasks, tasks: filterTasks(all, "closed", query) },
    ].filter((group) => group.tasks.length > 0);
  return (
    // The arrow keys only move focus between controls that work without them.
    // eslint-disable-next-line jsx-a11y/no-static-element-interactions
    <div className="flex min-h-0 flex-col gap-1.5" onKeyDown={moveFocus}>
      <SearchInput
        ref={searchInput}
        label={copy.findTask}
        value={query}
        onChange={(event) => setQuery(event.target.value)}
      />
      <div className="min-h-0 overflow-y-auto">
        <Loaded query={tasks}>
          {(all) => {
            const groups = groupsOf(all);
            if (groups.length === 0)
              return (
                <p className="px-2 py-3 text-xs text-muted-foreground">
                  {copy.noTasks}
                </p>
              );
            return groups.map((group) => (
              <div key={group.label} className="grid gap-px pb-1">
                <p className="px-2 pb-1 pt-1.5 text-[11px] text-faint">
                  {group.label}
                </p>
                {group.tasks.map((task) => (
                  <Link
                    key={task.id}
                    to="/w/$ws/tasks/$task"
                    params={{ ws: workspace.id, task: task.id }}
                    onClick={onNavigate}
                    aria-current={task.id === current ? "page" : undefined}
                    className={menuItem}
                  >
                    <Dot tone={taskTone[task.status]} />
                    <span className="min-w-0 flex-1 truncate">
                      {task.title}
                    </span>
                  </Link>
                ))}
              </div>
            ));
          }}
        </Loaded>
      </div>
    </div>
  );
}

export function TaskSwitcher({
  task,
  open,
  setOpen,
}: {
  task?: Task;
  open: boolean;
  setOpen: (open: boolean) => void;
}) {
  const copy = useCopy(shellCopy);
  const searchInput = useRef<HTMLInputElement>(null);
  return (
    <Popover open={open} onOpenChange={setOpen}>
      <PopoverTrigger
        aria-label={task ? `${copy.findTask}: ${task.title}` : copy.findTask}
        aria-keyshortcuts="Meta+K Control+K"
        className="inline-flex h-7 min-w-0 items-center gap-1.5 rounded-md border border-border px-2 text-foreground transition-colors duration-150 hover:bg-surface aria-expanded:bg-surface"
      >
        {task && <Dot tone={taskTone[task.status]} />}
        <span
          className={
            task
              ? "min-w-0 max-w-[40vw] truncate md:max-w-80"
              : "truncate text-muted-foreground"
          }
        >
          {task?.title ?? copy.findTask}
        </span>
        {task ? (
          <ChevronDown aria-hidden className="size-3.5 shrink-0 text-faint" />
        ) : (
          <Kbd className="max-md:hidden">⌘K</Kbd>
        )}
      </PopoverTrigger>
      <PopoverContent
        className="flex max-h-[min(70vh,520px)] w-[min(400px,calc(100vw-1.5rem))] flex-col p-1.5"
        onOpenAutoFocus={(event) => {
          event.preventDefault();
          searchInput.current?.focus();
        }}
      >
        <TaskList
          current={task?.id}
          searchInput={searchInput}
          onNavigate={() => setOpen(false)}
        />
      </PopoverContent>
    </Popover>
  );
}
