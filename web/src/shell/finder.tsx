import { useQueries, useQueryClient } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { MessageSquareCode, Plus } from "lucide-react";
import {
  useEffect,
  useId,
  useRef,
  useState,
  type KeyboardEvent,
  type ReactNode,
} from "react";
import { selfHostedPlanConnections } from "@slots/plan-connections";
import { useSubscriptionHarnesses } from "../agents/use-harnesses";
import { keepOnly, queries } from "../api/queries";
import type { Task, TenantSummary, Workspace } from "../api/types";
import { Alert, Dot, Loading } from "../components/patterns";
import { SearchInput } from "../components/search-input";
import { Dialog, DialogContent, DialogTitle } from "../components/ui/dialog";
import { libraryCopy } from "../library/copy";
import { libraryKinds } from "../library/model";
import { registryCopy } from "../registry/copy";
import {
  findEntries,
  kindOf,
  nameOf,
  personalEntries,
  registryKinds,
} from "../registry/model";
import { entriesOf } from "../registry/use-registry";
import { matcher } from "../search";
import { isOpen, taskTone } from "../tasks/model";
import { useTenant } from "../tenants/context";
import { orderTenants, usesPersonalSignIn } from "../tenants/model";
import { useCopy, useI18n } from "../ui";
import { orderWorkspaces } from "../workspaces/model";
import { shellCopy } from "./copy";
import { WorkspaceIcon } from "./place-switcher";
import { usePlaces } from "./places";
import { menuItem } from "./styles";
import { useScreens } from "./use-screens";

/** Rows that one part of the results shows at the most. */
const SHOWN = 10;

/** Finds Tasks, screens and Registry items in every place of this person. */
export const Finder = ({
  open,
  onOpenChange,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) => {
  const client = useQueryClient();
  const { tenant, workspace, workspaces } = useTenant();
  const place = workspace?.id ?? null;
  // What the search read in other Tenants goes away with it.
  useEffect(() => {
    if (!open)
      keepOnly(client, {
        tenant: tenant.id,
        workspace: place,
        tenantWorkspaces: new Set(workspaces.map(({ id }) => id)),
      });
  }, [client, open, tenant.id, place, workspaces]);
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <Search close={() => onOpenChange(false)} />
    </Dialog>
  );
};

/** Up and Down move between the search box and the results under it. */
const moveFocus = (event: KeyboardEvent<HTMLElement>) => {
  if (event.key !== "ArrowDown" && event.key !== "ArrowUp") return;
  const stops = [
    ...event.currentTarget.querySelectorAll<HTMLElement>("input, a"),
  ];
  const at = stops.indexOf(document.activeElement as HTMLElement);
  const next = stops[at + (event.key === "ArrowDown" ? 1 : -1)];
  if (!next) return;
  event.preventDefault();
  next.focus();
};

const Search = ({ close }: { close: () => void }) => {
  const copy = useCopy(shellCopy);
  const { t } = useI18n();
  const [text, setText] = useState("");
  const results = useRef<HTMLDivElement>(null);
  return (
    <DialogContent
      aria-describedby={undefined}
      closeLabel={t("close")}
      className="top-[12vh] flex max-h-[min(76vh,560px)] max-w-xl translate-y-0 flex-col gap-1.5 overflow-hidden p-2"
    >
      <DialogTitle className="sr-only">{copy.find}</DialogTitle>
      {/* The arrow keys only move focus between controls that work without. */}
      {/* eslint-disable-next-line jsx-a11y/no-static-element-interactions */}
      <div className="flex min-h-0 flex-col gap-1.5" onKeyDown={moveFocus}>
        <SearchInput
          label={copy.find}
          value={text}
          className="mr-10 mt-px"
          onChange={(event) => setText(event.target.value)}
          onKeyDown={({ key, nativeEvent }) => {
            // Enter also ends the conversion of a word.
            if (key === "Enter" && !nativeEvent.isComposing)
              results.current?.querySelector("a")?.click();
          }}
        />
        <div ref={results} className="min-h-0 overflow-y-auto">
          <Results text={text} close={close} />
        </div>
      </div>
    </DialogContent>
  );
};

const Results = ({ text, close }: { text: string; close: () => void }) => {
  const copy = useCopy(shellCopy);
  const registryWords = useCopy(registryCopy);
  const libraryWords = useCopy(libraryCopy);
  const { tenant, tenants, workspace, administers } = useTenant();
  const { places } = usePlaces();
  const { screens, several } = useScreens();
  const subscriptionHarnesses = useSubscriptionHarnesses();
  const typed = text.trim() !== "";
  const finds = matcher(text);

  // The open Workspace comes first, then the others in the order of the menu.
  const joined = orderWorkspaces(places?.workspaces ?? []).filter(
    ({ is_member }) => is_member,
  );
  const ordered = [
    ...joined.filter(({ id }) => id === workspace?.id),
    ...joined.filter(({ id }) => id !== workspace?.id),
  ];
  const taskLists = useQueries({
    queries: ordered.map(({ id }) => ({
      ...queries.tasks(id),
      enabled: typed || id === workspace?.id,
      refetchInterval: false as const,
    })),
  });
  const places_ = orderTenants(tenants);
  const itemLists = useQueries({
    queries: places_.flatMap(({ id }) =>
      registryKinds.map((kind) => ({
        ...entriesOf(kind, id),
        enabled: typed,
        refetchInterval: false as const,
      })),
    ),
  });

  const tasks = ordered.flatMap((place, at) =>
    (taskLists[at].data ?? [])
      .filter(({ title }) => finds(title, place.label))
      .map((task) => ({ task, place })),
  );
  const items = places_.flatMap((place, at) => {
    const size = registryKinds.length;
    const entries = itemLists
      .slice(at * size, (at + 1) * size)
      .flatMap(({ data }) => data ?? []);
    if (usesPersonalSignIn(place.kind))
      entries.push(
        ...personalEntries(
          [],
          subscriptionHarnesses,
          selfHostedPlanConnections ? null : undefined,
        ),
      );
    return typed
      ? findEntries(entries, text).map((entry) => ({ entry, place }))
      : [];
  });

  const row = { className: menuItem, onClick: close };
  const shownScreens: { name: string; link: ReactNode }[] = [
    ...(workspace
      ? [
          {
            name: copy.newTask,
            link: (
              <Link
                to="/w/$ws/tasks"
                params={{ ws: workspace.id }}
                search={{ new: true }}
                {...row}
              >
                <Plus aria-hidden />
                {copy.newTask}
              </Link>
            ),
          },
        ]
      : []),
    ...screens.map((screen) => {
      const { name, icon: Icon, ...link } = screen;
      return {
        name: copy[name],
        link: (
          <Link {...link} {...row}>
            <Icon aria-hidden />
            {copy[name]}
          </Link>
        ),
      };
    }),
    ...(administers
      ? [
          {
            name: copy.configurator,
            link: (
              <Link
                to="/t/$tenant/registry"
                params={{ tenant: tenant.id }}
                search={{ configurator: "latest" }}
                {...row}
              >
                <MessageSquareCode aria-hidden />
                {copy.configurator}
              </Link>
            ),
          },
        ]
      : []),
    ...(typed && workspace
      ? libraryKinds.map((kind) => ({
          name: `${copy.library} ${libraryWords.kinds[kind]}`,
          link: (
            <Link
              to="/w/$ws/library"
              params={{ ws: workspace.id }}
              search={{ kind }}
              {...row}
            >
              <Where of={copy.library}>{libraryWords.kinds[kind]}</Where>
            </Link>
          ),
        }))
      : []),
    ...(typed
      ? registryKinds.map((kind) => ({
          name: `${copy.registry} ${registryWords.kinds[kind]}`,
          link: (
            <Link
              to="/t/$tenant/registry"
              params={{ tenant: tenant.id }}
              search={{ kind }}
              {...row}
            >
              <Where of={copy.registry}>{registryWords.kinds[kind]}</Where>
            </Link>
          ),
        }))
      : []),
  ].filter(({ name }) => finds(name));
  const found = {
    open: tasks.filter(({ task }) => isOpen(task)),
    finished: typed ? tasks.filter(({ task }) => !isOpen(task)) : [],
    places:
      typed && several
        ? orderWorkspaces(places?.workspaces ?? []).filter(({ label }) =>
            finds(label),
          )
        : [],
  };

  const reads = [...taskLists, ...itemLists];
  const failed = reads.filter(({ isError }) => isError);
  const reading = reads.some(({ isLoading }) => isLoading);
  const nothing =
    found.open.length +
      found.finished.length +
      found.places.length +
      shownScreens.length +
      items.length ===
    0;
  const taskRow = ({ task, place }: { task: Task; place: Workspace }) => (
    <Link
      key={task.id}
      to="/w/$ws/tasks/$task"
      params={{ ws: place.id, task: task.id }}
      {...row}
    >
      <Dot tone={taskTone[task.status]} />
      <span className="min-w-0 flex-1 truncate">{task.title}</span>
      {place.id !== workspace?.id && <Aside>{place.label}</Aside>}
    </Link>
  );
  const tenantOf = (id: string): TenantSummary | undefined =>
    tenants.length > 1 ? tenants.find((entry) => entry.id === id) : undefined;
  return (
    <>
      <Found name={copy.openTasks} items={found.open}>
        {taskRow}
      </Found>
      <Found name={copy.screens} items={shownScreens}>
        {({ name, link }) => (
          <div key={name} className="contents">
            {link}
          </div>
        )}
      </Found>
      <Found name={copy.registryItems} items={items}>
        {({ entry, place }) => (
          <Link
            key={`${place.id}:${entry.kind}:${entry.id}`}
            to="/t/$tenant/registry"
            params={{ tenant: place.id }}
            search={{ kind: kindOf(entry), item: entry.id }}
            {...row}
          >
            <span className="min-w-0 flex-1 truncate">{nameOf(entry)}</span>
            <Aside>
              {registryWords.kinds[kindOf(entry)]}
              <span className="ml-2">{tenantOf(place.id)?.label}</span>
            </Aside>
          </Link>
        )}
      </Found>
      <Found name={copy.places} items={found.places}>
        {(place) => (
          <Link
            key={place.id}
            to="/w/$ws/tasks"
            params={{ ws: place.id }}
            {...row}
          >
            <WorkspaceIcon workspace={place} />
            <span className="min-w-0 flex-1 truncate">{place.label}</span>
            <Aside>{tenantOf(place.tenant_id)?.label}</Aside>
          </Link>
        )}
      </Found>
      <Found name={copy.finishedTasks} items={found.finished}>
        {taskRow}
      </Found>
      {reading && <Loading className="px-2" />}
      {failed.length > 0 && (
        <Alert
          className="m-1"
          retry={() => failed.forEach(({ refetch }) => void refetch())}
        >
          {copy.someFailed}
        </Alert>
      )}
      {nothing && !reading && (
        <p role="status" className="px-2 py-3 text-xs text-muted-foreground">
          {copy.nothingFound}
        </p>
      )}
    </>
  );
};

const Aside = ({ children }: { children: ReactNode }) => {
  return (
    <span className="max-w-[45%] shrink-0 truncate text-[11px] text-faint">
      {children}
    </span>
  );
};
/** A part of a screen, with the screen it is on. */
const Where = ({ of, children }: { of: string; children: ReactNode }) => {
  return (
    <>
      <span className="min-w-0 flex-1 truncate">{children}</span>
      <Aside>{of}</Aside>
    </>
  );
};

/** One kind of result, as far as there is room for it. */
const Found = <T,>({
  name,
  items,
  children,
}: {
  name: string;
  items: T[];
  children: (item: T) => ReactNode;
}) => {
  const copy = useCopy(shellCopy);
  const id = useId();
  if (items.length === 0) return null;
  const rest = items.length - SHOWN;
  return (
    <div role="group" aria-labelledby={id} className="grid gap-px pb-1.5">
      <p id={id} className="px-2 pb-1 pt-1.5 text-[11px] text-faint">
        {name}
      </p>
      {items.slice(0, SHOWN).map(children)}
      {rest > 0 && (
        <p className="px-2 py-1 text-[11px] text-faint">{copy.more(rest)}</p>
      )}
    </div>
  );
};
