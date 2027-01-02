import { useQuery } from "@tanstack/react-query";
import {
  Link,
  useNavigate,
  useRouterState,
  useSearch,
} from "@tanstack/react-router";
import { Menu, MessageSquareCode, Plus, Search } from "lucide-react";
import {
  Fragment,
  lazy,
  Suspense,
  useEffect,
  useEffectEvent,
  useRef,
  useState,
  type ReactElement,
  type ReactNode,
} from "react";
import { statusOf } from "../api/errors";
import { queries } from "../api/queries";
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
import { useInboxNotices } from "../inbox/use-notices";
import { cn } from "../lib/utils";
import { useTenant } from "../tenants/context";
import { useCopy } from "../ui";
import { AccountAvatar, AccountPanel, usePersonName } from "./account-menu";
import { shellCopy } from "./copy";
import { Finder } from "./finder";
import { PlaceList, PlaceSwitcher } from "./place-switcher";
import { screenOf, type Screen } from "./screens";
import { menuItem, railCurrent, railItem } from "./styles";
import { TitleContext } from "./title";
import { useScreens } from "./use-screens";

const ConfiguratorPanel = lazy(() =>
  import("../configurator/panel").then((module) => ({
    default: module.ConfiguratorPanel,
  })),
);

const WaitingCount = ({ count }: { count: number }) => {
  return (
    <span
      aria-hidden
      className="grid h-4 min-w-4 place-items-center rounded-full bg-warning-soft px-1 font-mono text-[10px] font-medium leading-none text-warning"
    >
      {count > 99 ? "99+" : count}
    </span>
  );
};
/** Says a label that has no room beside its icon. */
const RailTip = ({
  label,
  hint,
  children,
}: {
  label: string;
  hint?: string;
  children: ReactElement;
}) => {
  return (
    <Tooltip>
      <TooltipTrigger asChild>{children}</TooltipTrigger>
      <TooltipContent side="right" className="xl:hidden">
        {label}
        {hint && <Kbd>{hint}</Kbd>}
      </TooltipContent>
    </Tooltip>
  );
};
/** Keeps focus inside a flyout without ringing its first control. */
const focusPanel = (event: Event) => {
  event.preventDefault();
  (event.currentTarget as HTMLElement).focus();
};

/** Application frame: rail, header, phone menu and the main landmark. */
export const AppShell = ({ children }: { children: ReactNode }) => {
  const copy = useCopy(shellCopy);
  const { tenant, workspace, administers } = useTenant();
  const { groups, screens, several } = useScreens();
  const name = usePersonName();
  const navigate = useNavigate();
  const registry = useSearch({
    from: "/signed-in/t/$tenant/registry",
    shouldThrow: false,
  });
  const pathname = useRouterState({
    select: ({ location }) => location.pathname,
  });
  const prompt = useRef<HTMLTextAreaElement>(null);
  const [menu, setMenu] = useState<"find" | "account" | "phone">();
  const close = () => setMenu(undefined);
  const flyout = (value: NonNullable<typeof menu>) => ({
    open: menu === value,
    onOpenChange: (open: boolean) => setMenu(open ? value : undefined),
  });
  const inbox = useQuery(queries.inbox());
  const waiting = inbox.data?.total ?? 0;
  useInboxNotices(inbox.data);
  // A refusal is an answer. Only a server that gives none is out of reach.
  const offline =
    inbox.fetchStatus === "paused" ||
    (inbox.isError && (statusOf(inbox.error) ?? 500) >= 500);

  const screen = screenOf(pathname);
  // The address changes before the next screen has loaded, so both must agree.
  const configurable =
    administers && screen === "registry" && registry !== undefined;
  const configurator = configurable ? registry.configurator : undefined;
  const [title, setTitle] = useState<string | null>(null);
  const place = title ?? (screen && copy[screen]);
  const owner = several
    ? pathname.startsWith("/w/")
      ? workspace?.label
      : pathname.startsWith("/t/") && tenant.label
    : null;
  useEffect(() => {
    document.title = [place, owner, "Aidash"].filter(Boolean).join(" · ");
  }, [place, owner]);

  const configure = (session: string | undefined) =>
    navigate({
      from: "/t/$tenant/registry",
      to: ".",
      search: (known) => ({ ...known, configurator: session }),
      replace: true,
    });
  const onKey = useEffectEvent((event: KeyboardEvent) => {
    if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "k") {
      event.preventDefault();
      setMenu("find");
      return;
    }
    if (event.metaKey || event.ctrlKey || event.altKey || event.repeat) return;
    const target = event.target as HTMLElement | null;
    if (
      target?.closest("input, textarea, select, [contenteditable]") ||
      document.querySelector("[role=dialog]")
    )
      return;
    if (event.key === "c" && configurable) {
      event.preventDefault();
      if (configurator === undefined) void configure("latest");
      else prompt.current?.focus();
      return;
    }
    const opened = screens[Number(event.key) - 1];
    if (opened) void navigate({ ...opened });
  });
  useEffect(() => {
    const listener = (event: KeyboardEvent) => onKey(event);
    window.addEventListener("keydown", listener);
    return () => window.removeEventListener("keydown", listener);
  }, []);

  const labelOf = ({ name }: Screen) =>
    name === "inbox" && waiting > 0
      ? `${copy.inbox}: ${copy.waiting(waiting)}`
      : undefined;
  return (
    <div className="flex min-h-0 w-full flex-1 overflow-hidden bg-background text-foreground">
      <a
        href="#main"
        className="sr-only z-[60] rounded-md bg-primary px-3 py-2 text-primary-foreground focus:not-sr-only focus:fixed focus:left-3 focus:top-3"
      >
        {copy.skip}
      </a>
      <div className="relative z-40 hidden w-14 shrink-0 flex-col items-center gap-1 overflow-y-auto overflow-x-hidden border-r border-border bg-rail px-2 pb-3 pt-2.5 md:flex xl:w-[200px] xl:items-stretch">
        <Link
          to="/"
          activeProps={{ "aria-current": undefined }}
          className="mb-2 flex h-8 shrink-0 items-center gap-2 rounded-md xl:px-1"
        >
          <img
            src={aidashIcon}
            alt="Aidash"
            width={28}
            height={28}
            className="size-7 rounded-md"
          />
          <span
            aria-hidden
            className="text-[13px] font-semibold tracking-tight max-xl:hidden"
          >
            Aidash
          </span>
        </Link>
        {workspace && (
          <RailTip label={copy.newTask}>
            <Link
              to="/w/$ws/tasks"
              params={{ ws: workspace.id }}
              search={{ new: true }}
              activeProps={{ "aria-current": undefined }}
              className={cn(
                railItem,
                "mb-1 border border-border-strong text-foreground",
              )}
            >
              <Plus aria-hidden strokeWidth={1.75} />
              <span className="max-xl:sr-only">{copy.newTask}</span>
            </Link>
          </RailTip>
        )}
        <nav
          aria-label={copy.primaryNavigation}
          className="flex flex-col items-center gap-1 xl:items-stretch xl:gap-0.5"
        >
          {groups.map((group, at) => (
            <Fragment key={at}>
              {group.name !== null && (
                <>
                  <span
                    aria-hidden
                    className="my-1.5 h-px w-5 shrink-0 bg-border xl:hidden"
                  />
                  <p
                    title={group.name}
                    className="truncate px-2 pb-1 pt-4 text-[11px] text-faint max-xl:hidden"
                  >
                    {group.name}
                  </p>
                </>
              )}
              {group.screens.map((entry) => {
                const { name, icon: Icon, ...link } = entry;
                return (
                  <RailTip
                    key={name}
                    label={
                      several && group.name
                        ? `${copy[name]} · ${group.name}`
                        : copy[name]
                    }
                    hint={String(screens.indexOf(entry) + 1)}
                  >
                    <Link
                      {...link}
                      aria-label={labelOf(entry)}
                      className={railItem}
                      activeProps={{ className: railCurrent }}
                    >
                      <Icon aria-hidden strokeWidth={1.75} />
                      <span className="max-xl:sr-only xl:flex-1">
                        {copy[name]}
                      </span>
                      {name === "inbox" && waiting > 0 && (
                        <span className="max-xl:absolute max-xl:right-0.5 max-xl:top-0.5">
                          <WaitingCount count={waiting} />
                        </span>
                      )}
                    </Link>
                  </RailTip>
                );
              })}
            </Fragment>
          ))}
        </nav>
        <Popover {...flyout("account")}>
          <PopoverTrigger
            aria-label={copy.account}
            className="mt-auto flex shrink-0 items-center gap-2 rounded-md text-left text-xs transition-colors duration-150 hover:bg-surface aria-expanded:bg-surface xl:p-1"
          >
            <AccountAvatar name={name} />
            <span className="min-w-0 truncate max-xl:hidden">{name}</span>
          </PopoverTrigger>
          <PopoverContent
            side="right"
            align="end"
            sideOffset={14}
            onOpenAutoFocus={focusPanel}
            className="max-h-[calc(100dvh-2rem)] w-[300px] overflow-y-auto p-1.5"
          >
            <AccountPanel onNavigate={close} />
          </PopoverContent>
        </Popover>
      </div>
      <div className="flex min-h-0 min-w-0 flex-1 flex-col">
        <header className="relative z-30 flex h-11 shrink-0 items-center gap-2 border-b border-border bg-background pl-1.5 pr-2 md:gap-3 md:pl-3 md:pr-3">
          <Button
            variant="ghost"
            size="icon"
            className="relative md:hidden"
            aria-label={
              waiting > 0 ? `${copy.menu}: ${copy.waiting(waiting)}` : copy.menu
            }
            aria-expanded={menu === "phone"}
            onClick={() => setMenu("phone")}
          >
            <Menu aria-hidden className="size-4" />
            {waiting > 0 && (
              <span className="absolute -right-0.5 -top-0.5">
                <WaitingCount count={waiting} />
              </span>
            )}
          </Button>
          {several && <PlaceSwitcher />}
          <Button
            variant="outline"
            size="sm"
            aria-label={copy.find}
            aria-keyshortcuts="Meta+K Control+K"
            aria-expanded={menu === "find"}
            className="min-w-0 font-normal text-muted-foreground md:w-64 md:justify-start"
            onClick={() => setMenu("find")}
          >
            <Search aria-hidden />
            <span className="min-w-0 flex-1 truncate text-left max-md:hidden">
              {copy.find}
            </span>
            <Kbd className="max-md:hidden">⌘K</Kbd>
          </Button>
          <div className="ml-auto flex shrink-0 items-center gap-2 md:gap-3">
            <span role="status" className="text-xs text-warning">
              {offline && (
                <span className="inline-flex items-center gap-1.5 whitespace-nowrap">
                  <span
                    aria-hidden
                    className="size-1.5 rounded-full bg-warning"
                  />
                  {copy.reconnecting}
                </span>
              )}
            </span>
            {configurable && (
              <Tooltip>
                <TooltipTrigger asChild>
                  <Button
                    variant="outline"
                    size="sm"
                    aria-label={copy.configurator}
                    aria-keyshortcuts="C"
                    aria-expanded={configurator !== undefined}
                    className="aria-expanded:bg-raised"
                    onClick={() =>
                      void configure(
                        configurator === undefined ? "latest" : undefined,
                      )
                    }
                  >
                    <MessageSquareCode aria-hidden className="text-brand" />
                    <span className="max-lg:hidden">Configurator</span>
                  </Button>
                </TooltipTrigger>
                <TooltipContent side="bottom">
                  {copy.configurator}
                  <Kbd>C</Kbd>
                </TooltipContent>
              </Tooltip>
            )}
          </div>
        </header>
        <div className="flex min-h-0 min-w-0 flex-1">
          <TitleContext value={setTitle}>
            <main
              id="main"
              tabIndex={-1}
              // Screens lay themselves out by the room they have here, which a
              // panel beside them takes away.
              className="@container/main relative flex min-h-0 min-w-0 flex-1 flex-col overflow-y-auto outline-none"
            >
              {children}
            </main>
          </TitleContext>
          {configurator !== undefined && (
            <Suspense>
              <ConfiguratorPanel
                key={tenant.id}
                input={prompt}
                wanted={configurator}
                open={(session) => void configure(session)}
                close={() => void configure(undefined)}
              />
            </Suspense>
          )}
        </div>
      </div>
      <Finder {...flyout("find")} />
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
          {workspace && (
            <Button asChild className="justify-start">
              <Link
                to="/w/$ws/tasks"
                params={{ ws: workspace.id }}
                search={{ new: true }}
                onClick={close}
              >
                <Plus aria-hidden />
                {copy.newTask}
              </Link>
            </Button>
          )}
          <nav aria-label={copy.primaryNavigation} className="grid gap-px">
            {groups.map((group, at) => (
              <Fragment key={at}>
                {group.name !== null && (
                  <p className="truncate px-2 pb-1 pt-3 text-[11px] text-faint">
                    {group.name}
                  </p>
                )}
                {group.screens.map((entry) => {
                  const { name, icon: Icon, ...link } = entry;
                  return (
                    <Link
                      key={name}
                      {...link}
                      aria-label={labelOf(entry)}
                      onClick={close}
                      className={menuItem}
                    >
                      <Icon aria-hidden />
                      <span className="flex-1">{copy[name]}</span>
                      {name === "inbox" && waiting > 0 && (
                        <WaitingCount count={waiting} />
                      )}
                    </Link>
                  );
                })}
              </Fragment>
            ))}
          </nav>
          {several && (
            <div className="grid gap-1 border-t border-border pt-2">
              <p className="px-2 text-[11px] text-faint">{copy.place}</p>
              <PlaceList onNavigate={close} />
            </div>
          )}
          <div className="border-t border-border pt-1">
            <AccountPanel onNavigate={close} />
          </div>
        </SheetContent>
      </Sheet>
    </div>
  );
};
