import { Link, useNavigate, useSearch } from "@tanstack/react-router";
import { Boxes, MessageSquareCode, Plus } from "lucide-react";
import { useState, type ReactNode } from "react";
import { AgentDialog } from "../agents/agent-dialog";
import { harnessNames } from "../agents/engine";
import { useHarnesses } from "../agents/use-harnesses";
import { SkillDialog } from "../agents/skill-dialog";
import type { RegistryKind } from "../api/queries";
import type { Plugin } from "../api/types";
import { FilterTabs } from "../components/filter-tabs";
import { Loaded } from "../components/form";
import {
  EmptyState,
  Hint,
  Loading,
  MainColumn,
  Notice,
  RowList,
  ScreenHeader,
} from "../components/patterns";
import { SearchInput } from "../components/search-input";
import { Button } from "../components/ui/button";
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from "../components/ui/popover";
import { useChangedItems } from "../configurator/use-changed-items";
import { ConnectionDialog } from "../connections/connection-dialog";
import { ModelDialog } from "../connections/model-dialog";
import { formatBytes } from "../format";
import { imageCopy } from "../images/copy";
import { ImageDialog } from "../images/image-dialog";
import { AddPluginDialog } from "../plugins/add-dialog";
import { TestDialog } from "../plugins/test-dialog";
import { ScriptDialog } from "../scripts/script-dialog";
import { shellCopy } from "../shell/copy";
import { menuItem } from "../shell/styles";
import { useTenant } from "../tenants/context";
import { hasOtherPlaces } from "../tenants/model";
import { useCopy, useI18n } from "../ui";
import { registryCopy } from "./copy";
import { EntryRow } from "./entry-row";
import {
  findEntries,
  kindOf,
  needsAttention,
  registryKinds,
  type RegistryEntry,
  type RegistrySearch,
} from "./model";
import { useRegistry } from "./use-registry";

/** Everything that the Tenant keeps for its Agents, in one list. */
export const RegistryPage = () => {
  const copy = useCopy(registryCopy);
  const imagesText = useCopy(imageCopy);
  const shell = useCopy(shellCopy);
  const { locale } = useI18n();
  const { tenant, tenants, workspaces, administers } = useTenant();
  const search = useSearch({ from: "/signed-in/t/$tenant/registry" });
  const navigate = useNavigate({ from: "/t/$tenant/registry" });
  const { kind, item } = search;
  const { entries, imagesView, supply, lists } = useRegistry();
  const [query, setQuery] = useState("");
  const [adding, setAdding] = useState<RegistryKind>();
  const harnesses = useHarnesses();
  const show = (next: Partial<RegistrySearch>) =>
    void navigate({
      search: (known) => ({ ...known, ...next }),
      replace: true,
    });
  const waiting = lists.some(
    ({ query: { data, errorUpdateCount } }) =>
      data === undefined && errorUpdateCount === 0,
  );
  const read = lists.every(({ query: { data } }) => data !== undefined);
  const add = administers && <AddButton kind={kind} start={setAdding} />;
  return (
    <>
      <ScreenHeader
        title={shell.registry}
        section={hasOtherPlaces(tenants, workspaces) && tenant.label}
        actions={add}
      />
      <MainColumn>
        <div className="grid gap-3">
          <SearchInput
            label={copy.search}
            value={query}
            onChange={(event) => setQuery(event.target.value)}
          />
          <FilterTabs
            label={copy.show}
            value={kind ?? "all"}
            options={[
              { value: "all" as const, label: copy.all, count: entries.length },
              ...registryKinds.map((value) => ({
                value,
                label: copy.kinds[value],
                count: entries.filter((entry) => kindOf(entry) === value)
                  .length,
              })),
            ]}
            onChange={(chosen) =>
              show({
                kind: chosen === "all" ? undefined : chosen,
                item: undefined,
              })
            }
          />
          {kind && <Hint>{copy.about[kind]}</Hint>}
          {kind === "images" && imagesView && (
            <>
              {!imagesView.enabled && imagesView.disabled_reason && (
                <Notice>
                  {imagesText.disabledBanner(imagesView.disabled_reason)}
                </Notice>
              )}
              <Hint>
                {imagesText.quotaSummary(
                  formatBytes(imagesView.storage_used_bytes, locale),
                  imagesView.storage_quota_bytes > 0
                    ? formatBytes(imagesView.storage_quota_bytes, locale)
                    : "",
                  imagesView.monthly_usage.registrations,
                  imagesView.limits.registrations_per_month,
                )}
              </Hint>
            </>
          )}
        </div>
        {tenant.kind === "shared" &&
          (kind === "connections" || kind === "models") && (
            <Notice>
              <p className="font-medium text-foreground">{copy.shared}</p>
              <p>
                {copy.sharedBody(
                  harnesses
                    .map((harness) => harnessNames[harness])
                    .join(copy.separator),
                )}
              </p>
            </Notice>
          )}
        {!administers && <Notice>{copy.membersOnly}</Notice>}
        {item !== undefined &&
          read &&
          entries.every((entry) => entry.id !== item) && (
            <Notice role="status">{copy.gone}</Notice>
          )}
        {lists.map(({ name, query: list }) => (
          <Loaded
            key={name}
            query={list}
            waiting={null}
            describe={(reason) => copy.unread(name, reason)}
          >
            {() => null}
          </Loaded>
        ))}
        {waiting && <Loading />}
        <EntryList
          entries={findEntries(entries, query, kind)}
          supply={supply}
          kind={kind}
          item={item}
          open={(id) => show({ item: id })}
        />
        {read &&
          (entries.length === 0 ? (
            <EmptyState icon={<Boxes />} title={copy.empty} action={add}>
              {copy.emptyBody}
            </EmptyState>
          ) : (
            <NothingShown
              kind={kind}
              query={query}
              entries={entries}
              action={add}
            />
          ))}
      </MainColumn>
      {administers && (
        <Adding kind={adding} close={() => setAdding(undefined)} />
      )}
    </>
  );
};

/** Why the list under the search box has no rows. */
const NothingShown = ({
  kind,
  query,
  entries,
  action,
}: {
  kind: RegistryKind | undefined;
  query: string;
  entries: RegistryEntry[];
  action: ReactNode;
}) => {
  const copy = useCopy(registryCopy);
  if (findEntries(entries, query, kind).length > 0) return null;
  return kind && findEntries(entries, "", kind).length === 0 ? (
    <EmptyState title={copy.noneOf(copy.kinds[kind])} action={action} />
  ) : (
    <Hint role="status">{copy.nothingFound}</Hint>
  );
};

const headingClass =
  "px-1.5 py-2 text-xs font-semibold text-muted-foreground bg-background";

/** The rows, with what keeps something from working before all others. */
const EntryList = ({
  entries,
  supply,
  kind,
  item,
  open,
}: {
  entries: RegistryEntry[];
  supply: ReturnType<typeof useRegistry>["supply"];
  kind: RegistryKind | undefined;
  item: string | undefined;
  open: (id: string | undefined) => void;
}) => {
  const copy = useCopy(registryCopy);
  const changed = useChangedItems();
  if (entries.length === 0) return null;
  const urgent = entries.filter((entry) => needsAttention(entry, supply));
  const row = (entry: RegistryEntry) => (
    <EntryRow
      key={`${entry.kind}:${entry.id}`}
      entry={entry}
      supply={supply}
      named={!kind}
      changed={changed.has(entry.id)}
      open={entry.id === item}
      toggle={() => open(entry.id === item ? undefined : entry.id)}
    />
  );
  // One flat list: a row that starts to work, or stops, moves to the other
  // part without losing the form that is open in it.
  const rows = [
    urgent.length > 0 && (
      <h2 key="attention" className={`${headingClass} text-warning`}>
        {copy.attention}
      </h2>
    ),
    ...urgent.map(row),
    urgent.length < entries.length && (
      <h2
        key="rest"
        className={urgent.length > 0 ? headingClass : "sr-only border-0"}
      >
        {urgent.length > 0 ? copy.rest : kind ? copy.kinds[kind] : copy.all}
      </h2>
    ),
    ...entries.filter((entry) => !urgent.includes(entry)).map(row),
  ];
  return <RowList>{rows}</RowList>;
};

/** Adds something: by asking the Configurator, or with a form. */
const AddButton = ({
  kind,
  start,
}: {
  kind: RegistryKind | undefined;
  start: (chosen: RegistryKind) => void;
}) => {
  const copy = useCopy(registryCopy);
  const [menu, setMenu] = useState(false);
  if (kind)
    return (
      <Button type="button" size="sm" onClick={() => start(kind)}>
        <Plus aria-hidden />
        {copy.adds[kind]}
      </Button>
    );
  return (
    <Popover open={menu} onOpenChange={setMenu}>
      <PopoverTrigger asChild>
        <Button type="button" size="sm">
          <Plus aria-hidden />
          {copy.add}
        </Button>
      </PopoverTrigger>
      <PopoverContent align="end" className="w-64 p-1.5">
        <Link
          to="."
          search={(known) => ({ ...known, configurator: "latest" })}
          replace
          className={menuItem}
          onClick={() => setMenu(false)}
        >
          <MessageSquareCode aria-hidden className="text-brand" />
          {copy.ask}
        </Link>
        <div className="mt-1 grid gap-px border-t border-border pt-1">
          {registryKinds.map((value) => (
            <button
              key={value}
              type="button"
              className={menuItem}
              onClick={() => {
                setMenu(false);
                start(value);
              }}
            >
              {copy.adds[value]}
            </button>
          ))}
        </div>
      </PopoverContent>
    </Popover>
  );
};

/**
 * The form for whatever is being added. There is one for the whole screen,
 * because the button in an empty list goes away with the first item.
 */
const Adding = ({
  kind,
  close,
}: {
  kind: RegistryKind | undefined;
  close: () => void;
}) => {
  const search = useSearch({ from: "/signed-in/t/$tenant/registry" });
  const navigate = useNavigate({ from: "/t/$tenant/registry" });
  const [added, setAdded] = useState<Plugin>();
  const closePlugin = (plugin?: Plugin) => {
    close();
    void navigate({
      // Neither the way back nor a reload opens the form again.
      search: { kind: "plugins", ...(plugin && { item: plugin.id }) },
      replace: true,
    });
  };
  return (
    <>
      {kind === "agents" && <AgentDialog close={close} />}
      {kind === "skills" && <SkillDialog close={close} />}
      {kind === "scripts" && <ScriptDialog close={close} />}
      {kind === "images" && <ImageDialog close={close} />}
      {kind === "connections" && <ConnectionDialog close={close} />}
      {kind === "models" && <ModelDialog close={close} />}
      {(kind === "plugins" || search.artifact) && (
        <AddPluginDialog
          from={search}
          added={(plugin) => {
            closePlugin(plugin);
            setAdded(plugin);
          }}
          close={closePlugin}
        />
      )}
      {added && <TestDialog plugin={added} close={() => setAdded(undefined)} />}
    </>
  );
};
