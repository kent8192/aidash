import { useQuery } from "@tanstack/react-query";
import {
  Link,
  useNavigate,
  useParams,
  useRouterState,
} from "@tanstack/react-router";
import {
  Bot,
  Brain,
  CalendarClock,
  ChevronRight,
  Coins,
  Database,
  FileText,
  ListChecks,
  Menu,
  Moon,
  Plug,
  Plus,
  Puzzle,
  Settings2,
  ShieldCheck,
  SquareTerminal,
  Sun,
  Users,
} from "lucide-react";
import { useEffect, useEffectEvent, useState, type ReactNode } from "react";
import { queries } from "../api/queries";
import { openApprovals } from "../approvals/model";
import aidashIcon from "../assets/brand/aidash-app-icon.svg?no-inline";
import { Button } from "../components/ui/button";
import { Kbd } from "../components/ui/kbd";
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from "../components/ui/popover";
import {
  Sheet,
  SheetContent,
  SheetHeader,
  SheetTitle,
} from "../components/ui/sheet";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "../components/ui/tooltip";
import { cn } from "../lib/utils";
import { usePreferences } from "../preferences";
import { useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { AccountAvatar, AccountPanel, usePersonName } from "./account-menu";
import { shellCopy } from "./copy";
import { menuItem, railButton, railCurrent } from "./styles";
import { TaskList, TaskSwitcher } from "./task-switcher";
import { WorkspaceList, WorkspaceSwitcher } from "./workspace-switcher";

/** The screens of the rail; the number keys 1 to 7 open them in this order. */
const destinations = [
  { to: "/w/$ws/tasks", label: "tasks", icon: ListChecks },
  { to: "/w/$ws/approvals", label: "approvals", icon: ShieldCheck },
  { to: "/w/$ws/memory", label: "memory", icon: Brain },
  { to: "/w/$ws/files", label: "files", icon: FileText },
  { to: "/w/$ws/duties", label: "duties", icon: CalendarClock },
  { to: "/w/$ws/collections", label: "collections", icon: Database },
  { to: "/w/$ws/scripts", label: "scripts", icon: SquareTerminal },
] as const;
const settings = [
  { to: "/w/$ws/agents", label: "agents", icon: Bot },
  { to: "/w/$ws/plugins", label: "plugins", icon: Puzzle },
  { to: "/w/$ws/connections", label: "connections", icon: Plug },
  { to: "/w/$ws/usage", label: "usage", icon: Coins },
  { to: "/w/$ws/settings", label: "workspace", icon: Users },
] as const;

function DecisionCount({ count }: { count: number }) {
  return (
    <span
      aria-hidden
      className="grid h-4 min-w-4 place-items-center rounded-full bg-warning-soft px-1 font-mono text-[10px] font-medium leading-none text-warning"
    >
      {count > 99 ? "99+" : count}
    </span>
  );
}
function RailTip({ label, hint }: { label: string; hint?: string }) {
  return (
    <TooltipContent side="right">
      {label}
      {hint && <Kbd>{hint}</Kbd>}
    </TooltipContent>
  );
}
/** Keeps focus inside a flyout without ringing its first control. */
function focusPanel(event: Event) {
  event.preventDefault();
  (event.currentTarget as HTMLElement).focus();
}

/** Application frame: icon rail, context bar, phone menu and main landmark. */
export function AppShell({ children }: { children: ReactNode }) {
  const copy = useCopy(shellCopy);
  const { workspace } = useWorkspace();
  const { theme, setPreference } = usePreferences();
  const name = usePersonName();
  const navigate = useNavigate();
  const ws = workspace.id;
  const params = { ws };
  const openTask = useParams({ strict: false }).task;
  const section = useRouterState({
    select: ({ location }) => location.pathname.split("/")[3] ?? "tasks",
  });
  const [menu, setMenu] = useState<
    "tasks" | "settings" | "account" | "phone"
  >();
  const close = () => setMenu(undefined);
  const flyout = (value: NonNullable<typeof menu>) => ({
    open: menu === value,
    onOpenChange: (open: boolean) => setMenu(open ? value : undefined),
  });
  const tasks = useQuery(queries.tasks(ws));
  const approvals = useQuery(queries.approvals(ws));
  const waiting = approvals.data ? openApprovals(approvals.data).length : 0;
  const task = tasks.data?.find((entry) => entry.id === openTask);
  const screen = [...destinations, ...settings].find((entry) =>
    entry.to.endsWith(`/${section}`),
  );

  const place = task?.title ?? (screen && copy[screen.label]);
  useEffect(() => {
    document.title = [place, workspace.label, "Aidash"]
      .filter(Boolean)
      .join(" · ");
  }, [place, workspace.label]);

  const onKey = useEffectEvent((event: KeyboardEvent) => {
    if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "k") {
      event.preventDefault();
      setMenu(
        window.matchMedia("(min-width: 768px)").matches ? "tasks" : "phone",
      );
      return;
    }
    if (event.metaKey || event.ctrlKey || event.altKey || event.repeat) return;
    const target = event.target as HTMLElement | null;
    if (
      target?.closest("input, textarea, select, [contenteditable]") ||
      document.querySelector("[role=dialog]")
    )
      return;
    const destination = destinations[Number(event.key) - 1];
    if (destination) void navigate({ to: destination.to, params });
  });
  useEffect(() => {
    const listener = (event: KeyboardEvent) => onKey(event);
    window.addEventListener("keydown", listener);
    return () => window.removeEventListener("keydown", listener);
  }, []);

  const menuLinks = (
    entries: readonly (typeof destinations | typeof settings)[number][],
  ) =>
    entries.map(({ to, label, icon: Icon }) => (
      <Link
        key={to}
        to={to}
        params={params}
        onClick={close}
        className={menuItem}
      >
        <Icon aria-hidden />
        <span className="flex-1">{copy[label]}</span>
        {label === "approvals" && waiting > 0 && (
          <DecisionCount count={waiting} />
        )}
      </Link>
    ));
  return (
    <div className="flex min-h-0 w-full flex-1 overflow-hidden bg-background text-foreground">
      <a
        href="#main"
        className="sr-only z-[60] rounded-md bg-primary px-3 py-2 text-primary-foreground focus:not-sr-only focus:fixed focus:left-3 focus:top-3"
      >
        {copy.skip}
      </a>
      <div className="relative z-40 hidden w-14 shrink-0 flex-col items-center gap-1 overflow-y-auto border-r border-border bg-rail pb-3.5 pt-2.5 md:flex">
        <Link
          to="/w/$ws/tasks"
          params={params}
          activeProps={{ "aria-current": undefined }}
          className="mb-2 grid size-8 shrink-0 place-items-center rounded-md"
        >
          <img
            src={aidashIcon}
            alt="Aidash"
            width={32}
            height={32}
            className="size-8 rounded-md"
          />
        </Link>
        <Tooltip>
          <TooltipTrigger asChild>
            <Link
              to="/w/$ws/tasks"
              params={params}
              search={{ new: true }}
              aria-label={copy.newTask}
              activeProps={{ "aria-current": undefined }}
              className={cn(
                railButton,
                "border border-border-strong text-foreground",
              )}
            >
              <Plus aria-hidden strokeWidth={1.75} />
            </Link>
          </TooltipTrigger>
          <RailTip label={copy.newTask} />
        </Tooltip>
        <span aria-hidden className="my-1.5 h-px w-5 shrink-0 bg-border" />
        <nav aria-label={copy.primaryNavigation} className="contents">
          {destinations.map(({ to, label, icon: Icon }, index) => (
            <Tooltip key={to}>
              <TooltipTrigger asChild>
                <Link
                  to={to}
                  params={params}
                  aria-label={
                    label === "approvals" && waiting > 0
                      ? `${copy[label]}: ${copy.pending(waiting)}`
                      : copy[label]
                  }
                  className={railButton}
                  activeProps={{ className: railCurrent }}
                >
                  <Icon aria-hidden strokeWidth={1.75} />
                  {label === "approvals" && waiting > 0 && (
                    <span className="absolute right-0.5 top-0.5">
                      <DecisionCount count={waiting} />
                    </span>
                  )}
                </Link>
              </TooltipTrigger>
              <RailTip label={copy[label]} hint={String(index + 1)} />
            </Tooltip>
          ))}
        </nav>
        <div className="mt-auto flex flex-col items-center gap-1">
          <Popover {...flyout("settings")}>
            <Tooltip>
              <TooltipTrigger asChild>
                <PopoverTrigger
                  aria-label={copy.settings}
                  className={cn(
                    railButton,
                    settings.some((entry) => entry === screen) && railCurrent,
                  )}
                >
                  <Settings2 aria-hidden strokeWidth={1.75} />
                </PopoverTrigger>
              </TooltipTrigger>
              <RailTip label={copy.settings} />
            </Tooltip>
            <PopoverContent
              side="right"
              align="end"
              sideOffset={14}
              onOpenAutoFocus={focusPanel}
              className="w-64 p-1.5"
            >
              <p className="truncate px-2 pb-2 pt-1.5 text-[13px] font-semibold">
                {workspace.label}
              </p>
              <nav aria-label={copy.settings} className="grid gap-px">
                {menuLinks(settings)}
              </nav>
            </PopoverContent>
          </Popover>
          <Popover {...flyout("account")}>
            <PopoverTrigger
              aria-label={copy.account}
              className="mt-2 rounded-md transition-opacity duration-150 hover:opacity-85"
            >
              <AccountAvatar name={name} />
            </PopoverTrigger>
            <PopoverContent
              side="right"
              align="end"
              sideOffset={14}
              onOpenAutoFocus={focusPanel}
              className="w-[300px] p-1.5"
            >
              <AccountPanel />
            </PopoverContent>
          </Popover>
        </div>
      </div>
      <div className="flex min-h-0 min-w-0 flex-1 flex-col">
        <header className="relative z-30 flex h-11 shrink-0 items-center gap-2 border-b border-border bg-background pl-1.5 pr-2 md:gap-4 md:pl-2 md:pr-3">
          <Button
            variant="ghost"
            size="icon"
            className="md:hidden"
            aria-label={copy.menu}
            aria-expanded={menu === "phone"}
            onClick={() => setMenu("phone")}
          >
            <Menu aria-hidden className="size-4" />
          </Button>
          <nav
            aria-label={copy.location}
            className="flex min-w-0 items-center gap-1 text-xs"
          >
            <WorkspaceSwitcher />
            <ChevronRight
              aria-hidden
              className="hidden size-3.5 shrink-0 text-faint md:block"
            />
            {screen && (
              <span className="hidden whitespace-nowrap px-1.5 font-medium md:inline">
                {copy[screen.label]}
              </span>
            )}
            <span className="hidden min-w-0 md:inline-flex">
              <TaskSwitcher
                task={task}
                open={menu === "tasks"}
                setOpen={(open) => setMenu(open ? "tasks" : undefined)}
              />
            </span>
          </nav>
          <div className="ml-auto flex shrink-0 items-center gap-1.5 md:gap-3">
            <span
              role="status"
              className={cn(
                "inline-flex items-center gap-1.5 whitespace-nowrap px-1 text-xs",
                tasks.isError ? "text-warning" : "text-brand",
              )}
            >
              <span
                aria-hidden
                className={cn(
                  "size-1.5 rounded-full",
                  tasks.isError
                    ? "bg-warning"
                    : "animate-pulse bg-brand-mark motion-reduce:animate-none",
                )}
              />
              <span className="max-md:sr-only">
                {tasks.isError ? copy.reconnecting : copy.live}
              </span>
            </span>
            {waiting > 0 && (
              <Button asChild variant="outline" size="sm">
                <Link
                  to="/w/$ws/approvals"
                  params={params}
                  aria-label={copy.pending(waiting)}
                >
                  <ShieldCheck aria-hidden className="text-warning" />
                  <span className="font-mono tabular">{waiting}</span>
                </Link>
              </Button>
            )}
            <Button
              variant="ghost"
              size="icon"
              className="size-7"
              aria-label={theme === "dark" ? copy.toLight : copy.toDark}
              onClick={() => setPreference(theme === "dark" ? "light" : "dark")}
            >
              {theme === "dark" ? (
                <Sun aria-hidden className="size-[15px]" />
              ) : (
                <Moon aria-hidden className="size-[15px]" />
              )}
            </Button>
          </div>
        </header>
        <main
          id="main"
          tabIndex={-1}
          className="relative flex min-h-0 min-w-0 flex-1 flex-col overflow-y-auto outline-none"
        >
          {children}
        </main>
      </div>
      <Sheet {...flyout("phone")}>
        <SheetContent
          side="left"
          closeLabel={copy.closeMenu}
          aria-describedby={undefined}
          className="w-[min(340px,88vw)] gap-3 overflow-y-auto bg-rail p-3 [&>*]:shrink-0"
        >
          <SheetHeader className="flex-row items-center gap-2.5">
            <img
              src={aidashIcon}
              alt=""
              width={28}
              height={28}
              className="size-7 rounded-md"
            />
            <SheetTitle>{copy.menu}</SheetTitle>
          </SheetHeader>
          <Button asChild className="justify-start">
            <Link
              to="/w/$ws/tasks"
              params={params}
              search={{ new: true }}
              onClick={close}
            >
              <Plus aria-hidden />
              {copy.newTask}
            </Link>
          </Button>
          <nav aria-label={copy.primaryNavigation} className="grid gap-px">
            {menuLinks(destinations)}
          </nav>
          <div className="border-t border-border pt-2">
            <TaskList current={openTask} onNavigate={close} />
          </div>
          <div className="grid gap-1 border-t border-border pt-2">
            <p className="px-2 text-[11px] text-faint">{copy.settings}</p>
            <nav aria-label={copy.settings} className="grid gap-px">
              {menuLinks(settings)}
            </nav>
          </div>
          <div className="grid gap-1 border-t border-border pt-2">
            <p className="px-2 text-[11px] text-faint">{copy.workspace}</p>
            <WorkspaceList onNavigate={close} />
          </div>
          <div className="border-t border-border pt-1">
            <AccountPanel />
          </div>
        </SheetContent>
      </Sheet>
    </div>
  );
}
