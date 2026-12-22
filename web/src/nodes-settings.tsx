import {
  ReceivingKeyControl,
  DeletedNodeKeyControls,
  KnownRegistrationKeyControls,
} from "./receiving-key-controls";
import { useState } from "react";
import { StandingInstructionsSettings } from "./standing-instructions";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Check as Tick } from "lucide-react";
import { Button } from "./components/ui/button";
import { Input } from "./components/ui/input";
import { Textarea } from "./components/ui/textarea";
import {
  Alert,
  Check,
  Hint,
  HistoryRow,
  Loading,
  Pager,
  RowList,
} from "./components/patterns";
import {
  tenantNodeRegistrationHistory,
  tenantNodeRegistrationSet,
  tenantNodeRegistrationToolLists,
  tenantNodeRegistrations,
  tenantNodeUpdate,
  tenantNodesCreate,
} from "./generated/aidash";
import { useNodes } from "./nodes";
import { NodeDrive } from "./drive";
import { NodeData } from "./node-data";
import { NodeLifecycleSettings } from "./node-lifecycle-settings";
import {
  changedRegistration,
  changedToolLists,
  inOtherDeployment,
  newRegistration,
  type RegistrationDraft,
  toolAskAnswer,
  toolAskChoices,
  toolAsksPath,
  type ToolAsk,
  type ToolAskChoice,
  type ToolAsks,
  toolListsDraft,
  type ToolListsDraft,
} from "./node-registrations";
import { registryDeployment } from "./node-selection";
import { RecordView } from "./record-view";
import { ApiError, apiFetch } from "./transport";
import { useTenantActions } from "./tenant-administration";
import { Badge, Field, Modal, Panel, useI18n } from "./ui";
import type { State } from "./types";

const PAGE_SIZE = 25;

const rowClass =
  "grid min-w-0 grid-cols-[minmax(0,1fr)_auto] items-center gap-x-4 gap-y-2 py-2 md:grid-cols-[minmax(0,1fr)_auto_auto]";

/** What a refused change tells the person: a stale revision, a missing
 *  permission, or the server's own reason (a limit, an unreachable Deployment,
 *  a key ID that does not match). */
function failure(reason: unknown): string {
  if (reason instanceof ApiError && reason.status === 409)
    return "nodeConflict";
  if (reason instanceof ApiError && reason.status === 403) return "nodeDenied";
  return reason instanceof Error ? reason.message : String(reason);
}

/** The Tenant's Nodes and the Node Registrations of the selected one (#241). */
export function NodesPage({ data }: { data: State }) {
  const { t } = useI18n();
  const { tenant, can } = useTenantActions(data.access);
  const { nodes, selected, select } = useNodes();
  const client = useQueryClient();
  const [labelling, setLabelling] = useState<
    { name: string; label: string } | "new" | null
  >(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  if (tenant === null) return <Hint>{t("nodesTenantOnly")}</Hint>;
  const path = encodeURIComponent(tenant);
  const labelNode = async (label: string) => {
    if (busy || labelling === null) return;
    setBusy(true);
    setError("");
    try {
      if (labelling === "new") {
        const created = await tenantNodesCreate(path, { label });
        select(created.name);
      } else await tenantNodeUpdate(path, labelling.name, { label });
      setLabelling(null);
      await Promise.all([
        client.invalidateQueries({ queryKey: ["nodes", tenant] }),
        client.invalidateQueries({ queryKey: ["node-lifecycle", tenant] }),
      ]);
    } catch (reason) {
      setError(failure(reason));
    } finally {
      setBusy(false);
    }
  };
  return (
    <div className="grid max-w-4xl min-w-0 gap-6">
      <Panel
        title={t("nodes")}
        action={
          can("node.create") && (
            <Button
              variant="outline"
              size="sm"
              onClick={() => {
                setError("");
                setLabelling("new");
              }}
            >
              {t("nodeAdd")}
            </Button>
          )
        }
      >
        <Hint>{t("nodesHelp")}</Hint>
        {nodes.length === 0 && <Loading />}
        {nodes.length > 0 && (
          <RowList>
            {nodes.map((node) => (
              <div className={rowClass} key={node.name} data-node={node.name}>
                <div className="grid min-w-0 gap-0.5">
                  <span className="flex min-w-0 items-center gap-2">
                    <span className="truncate font-medium text-foreground">
                      {node.label}
                    </span>
                    {node.default && <Badge value="nodeDefault" tone="brand" />}
                    {node.name === selected?.name && (
                      <Tick
                        aria-label={t("nodeSelected")}
                        className="size-3.5 text-brand"
                      />
                    )}
                  </span>
                  <span className="truncate font-mono text-[11px] text-muted-foreground">
                    {node.address}
                  </span>
                </div>
                <span className="hidden md:block" />
                <div className="col-span-2 flex flex-wrap gap-1.5 md:col-span-1">
                  {node.name !== selected?.name && (
                    <Button
                      variant="outline"
                      size="sm"
                      onClick={() => select(node.name)}
                    >
                      {t("nodeSelect")}
                    </Button>
                  )}
                  {can("node.update") && (
                    <Button
                      variant="ghost"
                      size="sm"
                      onClick={() => {
                        setError("");
                        setLabelling({ name: node.name, label: node.label });
                      }}
                    >
                      {t("nodeChangeLabel")}
                    </Button>
                  )}
                </div>
              </div>
            ))}
          </RowList>
        )}
      </Panel>
      {(can("node.delete") || can("node.update")) && (
        <NodeLifecycleSettings
          tenant={tenant}
          canUpdate={can("node.update")}
          canDelete={can("node.delete")}
          offering={data.offering}
        />
      )}
      {selected && (
        <NodeDrive
          key={`drive-${tenant}-${selected.name}`}
          node={selected.name}
        />
      )}
      {selected && (
        <NodeData
          key={`data-${tenant}-${selected.name}`}
          node={selected.name}
          canAdminister={can("node.administer")}
        />
      )}
      {selected && (
        <StandingInstructionsSettings
          key={`instructions-${selected.name}`}
          tenant={tenant}
          node={selected.name}
          canUpdate={can("node.administer")}
        />
      )}
      {selected && can("node_registration.read") && (
        <Registrations
          key={selected.name}
          tenant={tenant}
          node={selected.name}
          label={selected.label}
          own={registryDeployment(data)}
          editable={can("node_registration.update")}
          toolsEditable={can("node.federation_tools.manage")}
        />
      )}
      {can("node_registration.read") && can("node_registration.update") && (
        <>
          <DeletedNodeKeyControls tenant={tenant} />
          <KnownRegistrationKeyControls key={tenant} tenant={tenant} />
        </>
      )}
      {labelling && (
        <Modal
          title={t(labelling === "new" ? "nodeAdd" : "nodeChangeLabel")}
          close={() => {
            if (!busy) setLabelling(null);
          }}
        >
          <form
            className="grid min-w-0 gap-3"
            onSubmit={(event) => {
              event.preventDefault();
              void labelNode(
                String(new FormData(event.currentTarget).get("label")).trim(),
              );
            }}
          >
            <Field label={t("nodeLabel")}>
              <Input
                name="label"
                required
                maxLength={64}
                defaultValue={labelling === "new" ? "" : labelling.label}
              />
            </Field>
            <Hint>{t("nodeLabelHelp")}</Hint>
            {error && <Alert>{t(error)}</Alert>}
            <div className="flex justify-end border-t border-border pt-4">
              <Button disabled={busy}>{t("save")}</Button>
            </div>
          </form>
        </Modal>
      )}
    </div>
  );
}

const ASK_LABELS: Record<ToolAskChoice, string> = {
  run_only: "toolAsksRunOnly",
  add: "toolAsksAdd",
  decline: "toolAsksDecline",
  block: "toolAsksBlock",
};

/** The remote Runs that stopped on a tool a list of this registration lacks (ADR 0139), for
 *  the people who hold `node.federation_tools.manage`. Each answer is one of this Run only, add
 *  to the list (optionally as a pattern), decline, or, for the receiving Node, block. */
function WaitingForAnswer({
  tenant,
  node,
  sourceNode,
}: {
  tenant: string;
  node: string;
  sourceNode: string;
}) {
  const { t, locale } = useI18n();
  const client = useQueryClient();
  const path = toolAsksPath(tenant, node, sourceNode);
  const [patterns, setPatterns] = useState<Record<string, string>>({});
  const [busy, setBusy] = useState("");
  const [error, setError] = useState("");
  const [done, setDone] = useState(false);
  const [cursors, setCursors] = useState<string[]>([""]);
  const cursor = cursors.at(-1);
  const asks = useQuery({
    queryKey: ["tool-asks", tenant, node, sourceNode, cursor],
    queryFn: ({ signal }) =>
      apiFetch<ToolAsks>(
        cursor ? `${path}?cursor=${encodeURIComponent(cursor)}` : path,
        { signal },
      ),
    refetchInterval: 10000,
  });
  const answer = async (ask: ToolAsk, choice: ToolAskChoice) => {
    if (busy) return;
    setBusy(`${ask.side}:${ask.id}`);
    setError("");
    setDone(false);
    try {
      await apiFetch(`${path}/${ask.id}/answer`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(
          toolAskAnswer(ask, choice, patterns[ask.id] ?? ""),
        ),
      });
      setDone(true);
      await client.invalidateQueries({ queryKey: ["tool-asks"] });
      // An answer that adds to a list is a new revision of the registration.
      await client.invalidateQueries({ queryKey: ["node-registrations"] });
      await client.invalidateQueries({
        queryKey: ["node-registration-history"],
      });
    } catch (reason) {
      setError(failure(reason));
      await client.invalidateQueries({ queryKey: ["tool-asks"] });
    } finally {
      setBusy("");
    }
  };
  const rows = asks.isError ? undefined : asks.data?.asks;
  const next = asks.data?.next_cursor;
  return (
    <div className="col-span-full grid gap-2" data-tool-asks={sourceNode}>
      <span className="text-xs font-medium text-foreground">
        {t("toolAsksTitle")}
      </span>
      <Hint>{t("toolAsksHelp")}</Hint>
      {asks.isError && <Alert>{asks.error.message}</Alert>}
      {error && <Alert>{t(error)}</Alert>}
      {done && !error && (
        <p className="text-xs text-muted-foreground">{t("toolAsksAnswered")}</p>
      )}
      {asks.isPending && <Loading />}
      {rows?.length === 0 && (
        <p className="text-xs text-muted-foreground">
          {t(next || cursor ? "toolAsksPageNone" : "toolAsksNone")}
        </p>
      )}
      {rows?.map((ask) => (
        <div
          key={`${ask.side}:${ask.id}`}
          className="grid gap-2 rounded-md border border-border p-3"
          data-tool-ask={ask.id}
        >
          <div className="flex flex-wrap items-center gap-2 text-xs">
            <Badge
              value={ask.side === "home" ? "toolAsksHome" : "toolAsksReceiver"}
              tone="brand"
            />
            <span className="font-mono font-medium text-foreground">
              {ask.tool}
            </span>
            {ask.key !== ask.tool && (
              <span className="font-mono text-muted-foreground">{ask.key}</span>
            )}
          </div>
          <div className="grid gap-0.5 text-xs text-muted-foreground">
            {ask.task_title && (
              <span>
                {t("toolAsksTask")}: {ask.task_title}
              </span>
            )}
            {ask.paused_since && (
              <span>
                {t("toolAsksSince")}:{" "}
                {new Date(ask.paused_since).toLocaleString(locale)}
              </span>
            )}
          </div>
          <Field label={t("toolAsksPattern")}>
            <Input
              className="font-mono text-xs"
              value={patterns[ask.id] ?? ""}
              disabled={!!busy}
              placeholder={ask.key}
              onChange={(event) =>
                setPatterns({ ...patterns, [ask.id]: event.target.value })
              }
            />
          </Field>
          <div className="flex flex-wrap gap-2">
            {toolAskChoices(ask.side).map((choice) => (
              <Button
                key={choice}
                size="sm"
                variant={choice === "run_only" ? "default" : "outline"}
                disabled={!!busy}
                onClick={() => void answer(ask, choice)}
              >
                {t(ASK_LABELS[choice])}
              </Button>
            ))}
          </div>
        </div>
      ))}
      {(next || cursor) && (
        <Pager
          page={cursors.length}
          previous={{
            disabled: !cursor || !!busy,
            go: () => setCursors(cursors.slice(0, -1)),
          }}
          next={{
            disabled: !next || !!busy || asks.isError,
            go: () => {
              if (next) setCursors([...cursors, next]);
            },
          }}
        />
      )}
    </div>
  );
}

/** The Federation tool lists of one registration (ADR 0139): what this Node asks
 *  the registered Node for, and what it allows and blocks for that Node. */
function FederationTools({
  row,
  tenant,
  node,
  editable,
  busy,
  save,
}: {
  row: Parameters<typeof toolListsDraft>[0];
  tenant: string;
  node: string;
  editable: boolean;
  busy: boolean;
  save: (lists: ToolListsDraft) => Promise<void>;
}) {
  const { t } = useI18n();
  // Keyed by revision by the caller, so a refetch of the same revision keeps
  // what is being typed and a new revision starts from the stored lists.
  const [lists, setLists] = useState<ToolListsDraft>(() => toolListsDraft(row));
  // The waiting calls are asked of the other Node only while the section is open.
  const [open, setOpen] = useState(false);
  const field = (key: keyof ToolListsDraft, label: string) => (
    <Field label={label}>
      <Textarea
        className="font-mono text-xs"
        rows={4}
        value={lists[key]}
        disabled={!editable || busy}
        onChange={(event) => setLists({ ...lists, [key]: event.target.value })}
      />
    </Field>
  );
  return (
    <details
      className="col-span-full"
      data-federation-tools={row.source_node}
      onToggle={(event) => setOpen(event.currentTarget.open)}
    >
      <summary className="cursor-pointer text-xs font-medium text-muted-foreground">
        {t("federationTools")}
      </summary>
      <div className="mt-2 grid gap-2 md:grid-cols-2">
        <Hint>{t("federationToolsHelp")}</Hint>
        {field("request_tools", t("federationToolsRequest"))}
        {field("request_hosts", t("federationToolsRequestHosts"))}
        {field("allowance", t("federationToolsAllowance"))}
        {field("block", t("federationToolsBlock"))}
        {editable && (
          <div>
            <Button size="sm" disabled={busy} onClick={() => void save(lists)}>
              {t("federationToolsSave")}
            </Button>
          </div>
        )}
        {editable && open && (
          <WaitingForAnswer
            key={tenant}
            tenant={tenant}
            node={node}
            sourceNode={row.source_node}
          />
        )}
      </div>
    </details>
  );
}

function Registrations({
  tenant,
  node,
  label,
  own,
  editable,
  toolsEditable,
}: {
  tenant: string;
  node: string;
  label: string;
  /** `aidash://<name>` of this Deployment. */
  own: string;
  editable: boolean;
  /** Whether the person holds `node.federation_tools.manage`. */
  toolsEditable: boolean;
}) {
  const { t, locale } = useI18n();
  const client = useQueryClient();
  const [offset, setOffset] = useState(0);
  const [cursors, setCursors] = useState([0]);
  const [adding, setAdding] = useState(false);
  const [draft, setDraft] = useState<RegistrationDraft>({
    source_node: "",
    endpoint: "",
    dashboard_origin: "",
    key_id: "",
    atomic_transactions: false,
  });
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const after = cursors[cursors.length - 1];
  const registrations = useQuery({
    queryKey: ["node-registrations", tenant, node, offset],
    queryFn: () =>
      tenantNodeRegistrations(tenant, node, { offset, limit: PAGE_SIZE }),
    refetchInterval: 5000,
  });
  const history = useQuery({
    queryKey: ["node-registration-history", tenant, node, after],
    queryFn: () =>
      tenantNodeRegistrationHistory(tenant, node, { after, limit: PAGE_SIZE }),
    refetchInterval: 5000,
  });
  const rows = registrations.isError ? undefined : registrations.data;
  const revisions = history.isError ? undefined : history.data;
  const save = async (
    input: Parameters<typeof tenantNodeRegistrationSet>[2],
  ) => {
    if (busy) return;
    setBusy(true);
    setError("");
    try {
      await tenantNodeRegistrationSet(
        encodeURIComponent(tenant),
        encodeURIComponent(node),
        input,
      );
      setAdding(false);
      await client.invalidateQueries({ queryKey: ["node-registrations"] });
      await client.invalidateQueries({
        queryKey: ["node-registration-history"],
      });
    } catch (reason) {
      setError(failure(reason));
      await client.invalidateQueries({ queryKey: ["node-registrations"] });
    } finally {
      setBusy(false);
    }
  };
  const saveToolLists = async (
    row: Parameters<typeof toolListsDraft>[0],
    lists: ToolListsDraft,
  ) => {
    if (busy) return;
    setBusy(true);
    setError("");
    try {
      await tenantNodeRegistrationToolLists(
        encodeURIComponent(tenant),
        encodeURIComponent(node),
        encodeURIComponent(row.source_node),
        changedToolLists(row, lists),
      );
      await client.invalidateQueries({ queryKey: ["node-registrations"] });
      await client.invalidateQueries({
        queryKey: ["node-registration-history"],
      });
    } catch (reason) {
      setError(failure(reason));
      await client.invalidateQueries({ queryKey: ["node-registrations"] });
    } finally {
      setBusy(false);
    }
  };
  const remote = inOtherDeployment(draft.source_node.trim(), own);
  return (
    <>
      <Panel
        title={`${t("nodeRegistrations")} · ${label}`}
        action={
          editable && (
            <Button
              variant="outline"
              size="sm"
              onClick={() => {
                setError("");
                setDraft({
                  source_node: "",
                  endpoint: "",
                  dashboard_origin: "",
                  key_id: "",
                  atomic_transactions: false,
                });
                setAdding(true);
              }}
            >
              {t("nodeRegistrationAdd")}
            </Button>
          )
        }
      >
        <Hint>{t("nodeRegistrationsHelp")}</Hint>
        {error && !adding && <Alert>{t(error)}</Alert>}
        {registrations.isError && <Alert>{registrations.error.message}</Alert>}
        {registrations.isPending && <Loading />}
        {rows?.length === 0 && (
          <p className="text-xs text-muted-foreground">
            {t("nodeRegistrationNone")}
          </p>
        )}
        {!!rows?.length && (
          <RowList>
            {rows.map((row) => (
              <div
                className={rowClass}
                key={row.source_node}
                data-registration={row.source_node}
              >
                <div className="grid min-w-0 gap-0.5">
                  <span className="truncate font-mono font-medium text-foreground">
                    {row.source_node}
                  </span>
                  {row.endpoint && (
                    <span className="truncate font-mono text-[11px] text-muted-foreground">
                      {row.endpoint}
                    </span>
                  )}
                  {row.key_id && (
                    <span className="truncate text-[11px] text-faint">
                      {t("nodeRegistrationDashboardOrigin")}:{" "}
                      {row.dashboard_origin ?? "—"}
                    </span>
                  )}
                  {row.key_id && (
                    <span className="truncate text-[11px] text-faint">
                      {t("nodeKeyId")}{" "}
                      <span className="font-mono text-muted-foreground">
                        {row.key_id}
                      </span>
                    </span>
                  )}
                  <span className="truncate text-[11px] text-faint">
                    {t("revision")}{" "}
                    <span className="font-mono tabular">{row.revision}</span>
                  </span>
                </div>
                <div className="flex flex-wrap gap-1.5">
                  <Badge
                    value={
                      row.enabled
                        ? "nodeRegistrationEnabled"
                        : "nodeRegistrationDisabled"
                    }
                    tone={row.enabled ? "success" : "neutral"}
                  />
                  {row.atomic_transactions && (
                    <Badge value="nodeRegistrationAtomic" tone="brand" />
                  )}
                </div>
                {editable && (
                  <div className="col-span-2 flex flex-wrap gap-1.5 md:col-span-1">
                    {row.key_id && (
                      <ReceivingKeyControl
                        endpoint={`/api/tenants/${encodeURIComponent(tenant)}/nodes/${encodeURIComponent(node)}/registration-keys`}
                        selector={{ source_node: row.source_node }}
                      />
                    )}
                    <Button
                      variant="outline"
                      size="sm"
                      disabled={busy}
                      onClick={() =>
                        void save(
                          changedRegistration(row, { enabled: !row.enabled }),
                        )
                      }
                    >
                      {t(
                        row.enabled
                          ? "nodeRegistrationDisable"
                          : "nodeRegistrationEnable",
                      )}
                    </Button>
                    <Button
                      variant="ghost"
                      size="sm"
                      disabled={busy}
                      onClick={() =>
                        void save(
                          changedRegistration(row, {
                            atomic_transactions: !row.atomic_transactions,
                          }),
                        )
                      }
                    >
                      {t(
                        row.atomic_transactions
                          ? "nodeRegistrationAtomicOff"
                          : "nodeRegistrationAtomicOn",
                      )}
                    </Button>
                  </div>
                )}
                <FederationTools
                  key={`${row.source_node}:${row.revision}`}
                  row={row}
                  tenant={tenant}
                  node={node}
                  editable={toolsEditable}
                  busy={busy}
                  save={(lists) => saveToolLists(row, lists)}
                />
              </div>
            ))}
          </RowList>
        )}
        <Pager
          page={offset / PAGE_SIZE + 1}
          previous={{
            disabled: offset === 0 || registrations.isFetching,
            go: () => setOffset(Math.max(0, offset - PAGE_SIZE)),
          }}
          next={{
            disabled:
              !rows || rows.length < PAGE_SIZE || registrations.isFetching,
            go: () => setOffset(offset + PAGE_SIZE),
          }}
        />
      </Panel>
      <Panel title={t("nodeRegistrationHistory")}>
        {history.isError && <Alert>{history.error.message}</Alert>}
        {history.isPending && <Loading />}
        {revisions?.length === 0 && (
          <p className="text-xs text-muted-foreground">{t("authNoHistory")}</p>
        )}
        {!!revisions?.length && (
          <RowList>
            {revisions.map((revision) => (
              <HistoryRow
                key={revision.sequence}
                time={new Date(revision.updated_at).toLocaleString(locale)}
                summary={
                  <>
                    <span className="font-mono">{revision.source_node}</span>
                    <span className="text-muted-foreground">
                      {" · "}
                      {t(
                        revision.enabled
                          ? "nodeRegistrationEnabled"
                          : "nodeRegistrationDisabled",
                      )}
                    </span>
                  </>
                }
              >
                <RecordView value={revision} />
              </HistoryRow>
            ))}
          </RowList>
        )}
        <Pager
          page={cursors.length}
          previous={{
            disabled: cursors.length === 1 || history.isFetching,
            go: () => setCursors(cursors.slice(0, -1)),
          }}
          next={{
            disabled:
              !revisions || revisions.length < PAGE_SIZE || history.isFetching,
            go: () => {
              const next = revisions?.at(-1)?.sequence;
              if (next !== undefined) setCursors([...cursors, next]);
            },
          }}
        />
      </Panel>
      {adding && (
        <Modal
          title={t("nodeRegistrationAdd")}
          close={() => {
            if (!busy) setAdding(false);
          }}
        >
          <form
            className="grid min-w-0 gap-3"
            onSubmit={(event) => {
              event.preventDefault();
              void save(newRegistration(draft, own));
            }}
          >
            <Field label={t("nodeRegistrationSource")}>
              <Input
                required
                className="font-mono"
                placeholder="aidash://<deployment>/<node>"
                value={draft.source_node}
                onChange={(event) =>
                  setDraft({ ...draft, source_node: event.target.value })
                }
              />
            </Field>
            {remote && (
              <>
                <Field label={t("endpoint")}>
                  <Input
                    required
                    type="url"
                    className="font-mono"
                    placeholder="https://aidash.example.com"
                    value={draft.endpoint}
                    onChange={(event) =>
                      setDraft({ ...draft, endpoint: event.target.value })
                    }
                  />
                </Field>
                <Field label={t("nodeKeyId")}>
                  <Input
                    required
                    className="font-mono"
                    maxLength={64}
                    value={draft.key_id}
                    onChange={(event) =>
                      setDraft({ ...draft, key_id: event.target.value })
                    }
                  />
                </Field>
                <Field label={t("nodeRegistrationDashboardOrigin")}>
                  <Input
                    type="url"
                    className="font-mono"
                    placeholder="https://dashboard.example.com"
                    value={draft.dashboard_origin}
                    onChange={(event) =>
                      setDraft({
                        ...draft,
                        dashboard_origin: event.target.value,
                      })
                    }
                  />
                </Field>
                <Hint>{t("nodeRegistrationDashboardOriginHelp")}</Hint>
                <Hint>{t("nodeKeyIdHelp")}</Hint>
              </>
            )}
            <Check
              checked={draft.atomic_transactions}
              onChange={(event) =>
                setDraft({
                  ...draft,
                  atomic_transactions: event.target.checked,
                })
              }
            >
              {t("nodeRegistrationAtomicHelp")}
            </Check>
            {error && <Alert>{t(error)}</Alert>}
            <div className="flex justify-end border-t border-border pt-4">
              <Button disabled={busy}>{t("nodeRegistrationSave")}</Button>
            </div>
          </form>
        </Modal>
      )}
    </>
  );
}
