import { useEffect, useMemo, useRef, useState } from "react";
import {
  foldVerification,
  bytesFromGiB,
  isScratchUnavailable,
  millisFromCores,
  loadScratchSpaces,
} from "./scratch-settings";
import { systemChangeRows } from "./system-changes";
import {
  discardKeys,
  preservationBlockedText,
  readableVersionText,
  showUnsavedNotice,
  volumeStatusNotice,
} from "./scratch-layers";
import {
  useInfiniteQuery,
  useQuery,
  useQueryClient,
} from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { ApiError, dashboardContext, transportGeneration } from "./transport";
import {
  scratchList,
  scratchCreate,
  scratchLimits,
  scratchRead,
  scratchSystemChanges,
  scratchAllocation,
  scratchSettings,
  scratchMemberAdd,
  scratchMemberRemove,
  scratchClear,
  scratchLayers,
  scratchLayerClear,
  scratchTaskLayerDiscard,
  scratchTaskLayerSaveAgain,
  scratchLayerSystemChanges,
  scratchDelete,
  threadScratchClear,
} from "./generated/aidash";
import type {
  ScratchSettings as Settings,
  ScratchView as Space,
  ScratchLimits as Limits,
} from "./generated/models";
import { useI18n } from "./ui";
import { useNodes } from "./nodes";
import { Button } from "./components/ui/button";
import { Input } from "./components/ui/input";
import { NativeSelect } from "./components/ui/native-select";
import { Textarea } from "./components/ui/textarea";
import { Field } from "./ui";
import { Hint, Notice } from "./components/patterns";
import {
  DefaultSpaceThreads,
  SpaceThreads,
  affectedLines,
  readScratchDuties,
  readScratchThreads,
  useScratchThreads,
} from "./scratch-threads";

const gib = 1024 ** 3;
const split = (value: string) =>
  value
    .split("\n")
    .map((s) => s.trim())
    .filter(Boolean);

function serviceReasonKey(reason: string | null | undefined) {
  switch (reason) {
    case "approval_limited":
      return "scratchServiceApprovalLimited";
    case "not_found":
      return "scratchServiceNotFound";
    case "limits_exceeded":
      return "scratchServiceLimitsExceeded";
    default:
      return "scratchServiceNotApproved";
  }
}

function TaskLayers({ space }: { space: string }) {
  const { t } = useI18n();
  const [task, setTask] = useState("");
  const [clearing, setClearing] = useState(false);
  const [failed, setFailed] = useState(false);
  const key = [space, dashboardContext(), transportGeneration()];
  const layers = useQuery({
    queryKey: ["scratch-layers", ...key],
    queryFn: ({ signal }) => scratchLayers(space, { signal }),
  });
  const changes = useQuery({
    queryKey: ["scratch-layer-system", ...key, task],
    queryFn: ({ signal }) => scratchLayerSystemChanges(space, task, { signal }),
    enabled: !!task,
  });
  async function clear(id: string) {
    if (!window.confirm(t("scratchLayerClearConfirm").replace("{task}", id)))
      return;
    setClearing(true);
    setFailed(false);
    try {
      await scratchLayerClear(space, id);
      if (id === task) setTask("");
      await layers.refetch();
    } catch {
      setFailed(true);
    } finally {
      setClearing(false);
    }
  }
  async function discard(layer: string, id: string, confirm: string) {
    if (!window.confirm(t(confirm).replace("{task}", id))) return;
    setClearing(true);
    setFailed(false);
    try {
      await scratchTaskLayerDiscard(space, layer);
      await layers.refetch();
    } catch {
      setFailed(true);
    } finally {
      setClearing(false);
    }
  }
  async function saveAgain(layer: string) {
    setClearing(true);
    setFailed(false);
    try {
      await scratchTaskLayerSaveAgain(space, layer);
      await layers.refetch();
    } catch {
      setFailed(true);
    } finally {
      setClearing(false);
    }
  }
  return (
    <section className="grid gap-2">
      <strong>{t("scratchLayers")}</strong>
      {layers.isSuccess && !layers.data.length && (
        <Hint>{t("scratchLayersEmpty")}</Hint>
      )}
      {layers.data?.map((layer) => {
        const volumeStatus = volumeStatusNotice(t, layer);
        const readableText = readableVersionText(t, layer);
        const blockedText = preservationBlockedText(t, layer);
        const keys = discardKeys(layer);
        return (
          <div key={layer.task_id}>
            <code>{layer.task_id}</code>
            {" · "}
            {layer.used_bytes == null
              ? t("scratchLayerSizeUnknown")
              : t("scratchLayerBytes").replace(
                  "{bytes}",
                  layer.used_bytes.toLocaleString(),
                )}
            <Button
              onClick={() =>
                setTask(task === layer.task_id ? "" : layer.task_id)
              }
            >
              {t("scratchLayerChanges")}
            </Button>
            {layer.offloaded ? (
              <Hint>{t("scratchLayerOffloaded")}</Hint>
            ) : (
              layer.storage_ceiling_bytes != null &&
              layer.allocated_bytes != null && (
                <Hint>
                  {t("scratchLayerAllocated")
                    .replace(
                      "{allocated}",
                      layer.allocated_bytes.toLocaleString(),
                    )
                    .replace(
                      "{ceiling}",
                      layer.storage_ceiling_bytes.toLocaleString(),
                    )}
                </Hint>
              )
            )}
            {layer.storage_notice && <Notice>{layer.storage_notice}</Notice>}
            {volumeStatus &&
              (volumeStatus.tone === "notice" ? (
                <Notice>{volumeStatus.text}</Notice>
              ) : (
                <Hint>{volumeStatus.text}</Hint>
              ))}
            {blockedText && <Notice>{blockedText}</Notice>}
            {readableText && <Hint>{readableText}</Hint>}
            {showUnsavedNotice(layer) && (
              <Notice>{t("scratchLayerUnsaved")}</Notice>
            )}
            {layer.discarded_at && (
              <Hint>
                {t(keys.discarded)
                  .replace("{by}", layer.discarded_by ?? "")
                  .replace(
                    "{at}",
                    new Date(layer.discarded_at).toLocaleString(),
                  )}
              </Hint>
            )}
            {layer.may_save_again && (
              <Button
                disabled={clearing}
                onClick={() => void saveAgain(layer.layer_id)}
              >
                {t("scratchLayerSaveAgain")}
              </Button>
            )}
            {layer.may_discard && (
              <Button
                disabled={clearing}
                onClick={() =>
                  void discard(layer.layer_id, layer.task_id, keys.confirm)
                }
              >
                {t("scratchLayerDiscard")}
              </Button>
            )}
            {layer.may_clear && (
              <Button
                disabled={clearing}
                onClick={() => void clear(layer.task_id)}
              >
                {t("scratchLayerClear")}
              </Button>
            )}
            {layer.task_id === task && changes.isLoading && (
              <Hint>{t("scratchLayerLoading")}</Hint>
            )}
            {layer.task_id === task &&
              changes.data &&
              (changes.data.length ? (
                <ul>
                  {changes.data.map((change) => (
                    <li key={change.path}>
                      {change.removed ? "− " : ""}
                      <code>{change.path}</code>
                    </li>
                  ))}
                </ul>
              ) : (
                <Hint>{t("scratchLayerNoChanges")}</Hint>
              ))}
          </div>
        );
      })}
      {(layers.isError || (task && changes.isError) || failed) && (
        <Notice role="alert">{t("scratchLayerError")}</Notice>
      )}
    </section>
  );
}

function SystemChanges({ space }: { space: Space }) {
  const { t } = useI18n();
  const [open, setOpen] = useState(false);
  const [run, setRun] = useState("");
  const log = useInfiniteQuery({
    queryKey: [
      "system-changes",
      dashboardContext(),
      transportGeneration(),
      space.id,
      space.wipe_generation,
      run.trim(),
    ],
    enabled: open,
    initialPageParam: 0,
    queryFn: ({ pageParam, signal }) =>
      scratchSystemChanges(
        space.id,
        {
          generation: space.wipe_generation,
          offset: pageParam,
          run: run.trim() || undefined,
          limit: 25,
        },
        { signal },
      ),
    getNextPageParam: (last) => (last.eof ? undefined : last.next_offset),
    retry: false,
  });
  const rows = useMemo(
    () => systemChangeRows(log.data?.pages ?? []),
    [log.data],
  );
  return (
    <details onToggle={(event) => setOpen(event.currentTarget.open)}>
      <summary>{t("systemChanges")}</summary>
      {open && (
        <div className="grid gap-2 py-2">
          <Field label={t("systemChangesRunFilter")}>
            <Input
              value={run}
              placeholder={t("systemChangesRunFilterPlaceholder")}
              onChange={(event) => setRun(event.target.value)}
            />
          </Field>
          {log.isFetching && <Hint>{t("loading")}</Hint>}
          {log.isError && (
            <Notice role="alert">{t("systemChangesUnavailable")}</Notice>
          )}
          {log.isSuccess && !rows.length && (
            <Hint>{t("systemChangesEmpty")}</Hint>
          )}
          {rows.map((row) => (
            <details key={row.key}>
              <summary className="break-words">
                {row.time > 0 && new Date(row.time * 1000).toLocaleString()}
                {" · "}
                {row.gap
                  ? t("systemChangesGap")
                  : row.runs.length
                    ? (row.ambiguous
                        ? t("systemChangesCandidates") + " "
                        : "") +
                      row.runs.map((item) => item.name || item.id).join(", ")
                    : t("systemChangesUnknown")}
                {!row.gap &&
                  ` · +${row.added.size} ~${row.modified.size} −${row.removed.size}`}
              </summary>
              <div className="break-all font-mono text-xs">
                {row.operations.join(", ")}
              </div>
              {(["added", "modified", "removed"] as const).map((kind) =>
                [...row[kind]].map((path) => (
                  <div
                    key={kind + path}
                    className="break-all font-mono text-xs"
                  >
                    {{ added: "+", modified: "~", removed: "−" }[kind]} {path}
                  </div>
                )),
              )}
            </details>
          ))}
          <div className="flex flex-wrap gap-2">
            {log.hasNextPage && (
              <Button
                type="button"
                disabled={log.isFetching}
                onClick={() => void log.fetchNextPage()}
              >
                {t("systemChangesLoad")}
              </Button>
            )}
            <Button
              type="button"
              disabled={log.isFetching}
              onClick={() => void log.refetch()}
            >
              {t("refresh")}
            </Button>
          </div>
        </div>
      )}
    </details>
  );
}

function Edit({
  space,
  limits,
  refresh,
}: {
  space: Space;
  limits: Limits;
  refresh: () => void;
}) {
  const { t } = useI18n();
  const allocation = useQuery({
    queryKey: [
      "scratch-allocation",
      dashboardContext(),
      transportGeneration(),
      space.id,
      space.wipe_generation,
    ],
    queryFn: ({ signal }) =>
      scratchAllocation(
        space.id,
        { generation: space.wipe_generation },
        { signal },
      ),
    refetchInterval: 15000,
    retry: false,
  });
  const health = allocation.data;
  const fields: Record<string, string> = {
    image_missing: "scratchImage",
    oom: "scratchMemory",
    unschedulable: "scratchCpu",
    disk_full: "scratchCapacity",
  };
  const fixField =
    health?.asked === "manager" ? fields[health.cause ?? ""] : undefined;
  const [settings, setSettings] = useState(space.settings);
  const [command, setCommand] = useState(
    settings.fold_verification?.command ?? "",
  );
  const [criteria, setCriteria] = useState(
    settings.fold_verification?.integration_criteria ?? "",
  );
  const [revision, setRevision] = useState(space.revision);
  const [hosts, setHosts] = useState(
    settings.allowed_hosts.kind === "hosts"
      ? settings.allowed_hosts.hosts.join("\n")
      : "",
  );
  const [services, setServices] = useState(
    settings.external_services.join("\n"),
  );
  const [member, setMember] = useState("");
  const threads = useScratchThreads(space.id, !space.is_default);
  // A confirmation reads its lists when it opens, not from the list as last
  // rendered; a failed read is said in the confirmation (#1377).
  const firstThreads = () => readScratchThreads(space.id).catch(() => null);
  const firstDuties = () => readScratchDuties(space.id).catch(() => null);
  const [error, setError] = useState<"save" | "conflict" | null>(null);
  const [saving, setSaving] = useState(false);
  const change = <K extends keyof Settings>(key: K, value: Settings[K]) =>
    setSettings((old) => ({ ...old, [key]: value }));
  const act = async (operation: () => Promise<unknown>) => {
    setSaving(true);
    setError(null);
    try {
      await operation();
      refresh();
    } catch (reason) {
      setError(
        reason instanceof ApiError && reason.status === 409
          ? "conflict"
          : "save",
      );
    } finally {
      setSaving(false);
    }
  };
  return (
    <div className="grid gap-3">
      {health?.cause && (
        <Notice role="status">
          {[health.cause, health.detail, health.asked]
            .filter(Boolean)
            .join(" · ")}
          {health.cause === "broken_system" && health.asked === "manager" && (
            <p>{t("scratchTaskLayerResetRequired")}</p>
          )}
          {fixField && (
            <Button
              type="button"
              onClick={() =>
                document.getElementById(space.id + fixField)?.focus()
              }
            >
              {t(fixField)}
            </Button>
          )}
        </Notice>
      )}
      <SystemChanges key={space.wipe_generation} space={space} />
      <Field label={t("scratchCapacity")}>
        <Input
          id={space.id + "scratchCapacity"}
          type="number"
          min={1}
          // No ceiling is unset (#1168): the cluster's storage bounds a volume.
          max={
            limits.ceilings.capacity_bytes == null
              ? undefined
              : limits.ceilings.capacity_bytes / gib
          }
          value={settings.capacity_bytes / gib}
          onChange={(e) =>
            change("capacity_bytes", bytesFromGiB(e.target.value))
          }
        />
      </Field>
      {limits.cluster_free_bytes != null && (
        // The cluster's storage bounds what the capacity can hold, so the
        // Space can use the smaller of the two (#1384 decision 9).
        <p className="text-xs text-muted-foreground">
          {t("scratchEffectiveCapacity")}{" "}
          {Math.floor(
            (Math.min(settings.capacity_bytes, limits.cluster_free_bytes) /
              gib) *
              10,
          ) / 10}{" "}
          GiB · {t("scratchClusterFree")}{" "}
          {Math.floor((limits.cluster_free_bytes / gib) * 10) / 10} GiB
        </p>
      )}
      <Field label={t("scratchHosts")}>
        <Textarea
          value={hosts}
          disabled={settings.allowed_hosts.kind === "all"}
          onChange={(e) => setHosts(e.target.value)}
        />
      </Field>
      <Hint>{t("scratchHostsWithinTenant")}</Hint>
      {(settings.allowed_hosts.kind === "all" ||
        (limits.ceilings.all_hosts_allowed &&
          limits.tenant_hosts.kind === "all")) && (
        <label>
          <input
            type="checkbox"
            checked={settings.allowed_hosts.kind === "all"}
            onChange={(e) =>
              change(
                "allowed_hosts",
                e.target.checked
                  ? { kind: "all" }
                  : { kind: "hosts", hosts: split(hosts) },
              )
            }
          />{" "}
          {t("scratchAllHosts")}
        </label>
      )}
      <Field label={t("scratchImage")}>
        <Input
          id={space.id + "scratchImage"}
          value={settings.execution_image ?? ""}
          placeholder={t("scratchImageDefault")}
          onChange={(e) => change("execution_image", e.target.value || null)}
        />
      </Field>
      <Hint>{t("scratchImageChange")}</Hint>
      <Field label={t("scratchServices")}>
        <Textarea
          value={services}
          onChange={(e) => setServices(e.target.value)}
        />
      </Field>
      <Hint>{t("scratchServicesShared")}</Hint>
      {(space.external_service_status ?? [])
        .filter((service) => !service.usable)
        .map((service) => (
          <Notice key={service.id}>
            {t("scratchServiceUnusable")
              .replace("{id}", service.id)
              .replace("{reason}", t(serviceReasonKey(service.reason)))}
          </Notice>
        ))}
      <Field label={t("scratchCpu")}>
        <Input
          id={space.id + "scratchCpu"}
          type="number"
          min={0.001}
          max={limits.ceilings.cpu_millis / 1000}
          step={0.001}
          value={settings.cpu_millis / 1000}
          onChange={(e) =>
            change("cpu_millis", millisFromCores(e.target.value))
          }
        />
      </Field>
      <Field label={t("scratchMemory")}>
        <Input
          id={space.id + "scratchMemory"}
          type="number"
          min={1}
          max={limits.ceilings.memory_bytes / gib}
          value={settings.memory_bytes / gib}
          onChange={(e) => change("memory_bytes", bytesFromGiB(e.target.value))}
        />
      </Field>
      <Field label={t("scratchSent")}>
        <Input
          type="number"
          min={1 / gib}
          step="any"
          max={limits.ceilings.daily_sent_bytes / gib}
          value={
            settings.daily_sent_bytes == null
              ? ""
              : settings.daily_sent_bytes / gib
          }
          onChange={(e) =>
            change(
              "daily_sent_bytes",
              e.target.value ? bytesFromGiB(e.target.value) : null,
            )
          }
        />
      </Field>
      <Field label={t("scratchReceived")}>
        <Input
          type="number"
          min={1 / gib}
          step="any"
          max={limits.ceilings.daily_received_bytes / gib}
          value={
            settings.daily_received_bytes == null
              ? ""
              : settings.daily_received_bytes / gib
          }
          onChange={(e) =>
            change(
              "daily_received_bytes",
              e.target.value ? bytesFromGiB(e.target.value) : null,
            )
          }
        />
      </Field>
      <label>
        <input
          type="checkbox"
          disabled={!limits.ceilings.docker_allowed}
          checked={settings.docker_enabled && limits.ceilings.docker_allowed}
          onChange={(e) => change("docker_enabled", e.target.checked)}
        />{" "}
        {t("scratchDocker")}
      </label>
      <label>
        <input type="checkbox" disabled checked={false} />{" "}
        {t("scratchSharedPod")}
      </label>
      <Hint>
        {t(
          settings.docker_enabled
            ? "scratchSharedPodDocker"
            : limits.ceilings.shared_pod_refusal === "isolation_unverified"
              ? "scratchSharedPodUnverified"
              : "scratchSharedPodDisabled",
        )}{" "}
        {t("scratchSharedPodMemory")}
      </Hint>
      {!limits.ceilings.docker_allowed && (
        <Hint>{t("scratchDockerUnavailable")}</Hint>
      )}
      <label>
        <input
          type="checkbox"
          checked={settings.completion_review ?? false}
          onChange={(e) => change("completion_review", e.target.checked)}
        />{" "}
        {t("reviewDefault")}
      </label>
      <Hint>{t("reviewExplanation")}</Hint>
      {!space.is_default && (
        <fieldset className="grid gap-2">
          <legend className="font-medium">{t("foldVerification")}</legend>
          <Hint>{t("foldExplanation")}</Hint>
          <Field label={t("foldCommand")}>
            <Textarea
              rows={2}
              maxLength={2000}
              value={command}
              onChange={(e) => setCommand(e.target.value)}
            />
          </Field>
          <Field label={t("foldCriteria")}>
            <Textarea
              rows={3}
              maxLength={4000}
              value={criteria}
              onChange={(e) => setCriteria(e.target.value)}
            />
          </Field>
        </fieldset>
      )}
      <Button
        disabled={saving}
        onClick={() =>
          void act(() =>
            scratchSettings(space.id, {
              revision,
              settings: {
                ...settings,
                fold_verification: foldVerification(
                  space.is_default,
                  command,
                  criteria,
                ),
                docker_enabled:
                  settings.docker_enabled && limits.ceilings.docker_allowed,
                allowed_hosts:
                  settings.allowed_hosts.kind === "all"
                    ? { kind: "all" }
                    : { kind: "hosts", hosts: split(hosts) },
                external_services: split(services),
              },
            }).then((result) => {
              setRevision((current) => current + 1);
              return result;
            }),
          )
        }
      >
        {t("scratchSave")}
      </Button>
      {space.is_default ? (
        <>
          <Hint>{t("scratchNodeVisibility")}</Hint>
          <DefaultSpaceThreads />
        </>
      ) : (
        <>
          <div>
            {t("scratchCreator")}: {space.creator}
          </div>
          <div>
            <strong>{t("scratchMembers")}</strong>
            {space.members.map((subject) => (
              <div key={subject}>
                {subject}{" "}
                <Button
                  disabled={saving}
                  onClick={() =>
                    void act(() => scratchMemberRemove(space.id, { subject }))
                  }
                >
                  {t("scratchRemove")}
                </Button>
              </div>
            ))}
          </div>
          <Field label={t("scratchMember")}>
            <Input value={member} onChange={(e) => setMember(e.target.value)} />
          </Field>
          <Button
            disabled={saving || !member.trim()}
            onClick={() =>
              void act(() =>
                scratchMemberAdd(space.id, { subject: member.trim() }),
              )
            }
          >
            {t("scratchAdd")}
          </Button>
          <SpaceThreads threads={threads} />
        </>
      )}
      <TaskLayers key={space.id} space={space.id} />
      <Hint>{t("scratchClearExplanation")}</Hint>
      <Button
        disabled={saving}
        onClick={() =>
          void act(async () => {
            const { running_tasks } = await scratchClear(space.id, {});
            // A named space names the Threads it holds (#724); the Node's
            // space lists only the running Tasks, as before.
            const tasks = space.is_default
              ? running_tasks.length
                ? `

${t("scratchRunningTasks")}
${running_tasks.join("\n")}`
                : ""
              : affectedLines(t, await firstThreads(), running_tasks);
            if (
              window.confirm(
                `${space.name} · ${t(space.is_default ? "scratchClearConfirm" : "scratchClearNamedConfirm")}${tasks}`,
              )
            )
              return scratchClear(space.id, { confirmed_tasks: running_tasks });
          })
        }
      >
        {t("scratchClear")}
      </Button>
      {!space.is_default && (
        <Button
          disabled={saving}
          onClick={() =>
            void act(async () => {
              // The server refuses a delete that does not name the running
              // Tasks it sees, so read them now rather than from the list.
              const [page, duties] = await Promise.all([
                firstThreads(),
                firstDuties(),
              ]);
              const running = page?.running_tasks ?? [];
              if (
                window.confirm(
                  `${space.name}: ${t("scratchDeleteConfirm")}${affectedLines(t, page, running, duties)}`,
                )
              )
                return scratchDelete(space.id, {
                  confirmed_tasks: running.join(","),
                });
            })
          }
        >
          {t("scratchDelete")}
        </Button>
      )}
      {error && (
        <Notice role="alert">
          {t(error === "conflict" ? "scratchConflict" : "scratchSaveError")}
          {error === "conflict" && (
            <Button onClick={() => window.location.reload()}>
              {t("scratchReload")}
            </Button>
          )}
        </Notice>
      )}
    </div>
  );
}
/** Names the Scratch Space of an open Thread. Reading a Thread does not
 *  grant the space, so only people who may use it learn its name; the server
 *  refuses everyone else, and refuses a deleted space the same way. */
export function ThreadScratchSpace({
  id,
  channel,
}: {
  id: string;
  channel: string;
}) {
  const { t } = useI18n();
  const [wipe, setWipe] = useState<"idle" | "sending" | "queued" | "failed">(
    "idle",
  );
  const space = useQuery({
    queryKey: ["scratch-space", id, dashboardContext(), transportGeneration()],
    queryFn: ({ signal }) => scratchRead(id, { signal }),
    retry: false,
  });
  if (space.isError) {
    return (
      <p className="text-xs text-muted-foreground">
        {t(
          isScratchUnavailable(space.error)
            ? "scratchUnavailable"
            : "scratchReadError",
        )}
      </p>
    );
  }
  return (
    <p className="text-xs break-words text-muted-foreground">
      {t("scratchSpace")}:{" "}
      {space.data && (
        <Link
          to="/$section"
          params={{ section: "settings" }}
          // The channel keeps the Thread's Node selected in settings.
          search={{ view: "node", channel, focus: space.data.id }}
          className="text-brand underline-offset-4 hover:underline focus-visible:outline-2 focus-visible:outline-ring"
        >
          {space.data.name}
        </Link>
      )}
      {space.data && (
        <>
          {" · "}
          <button
            type="button"
            className="underline hover:text-foreground"
            disabled={wipe === "sending"}
            onClick={() => {
              if (!window.confirm(t("scratchThreadClearConfirm"))) return;
              setWipe("sending");
              void threadScratchClear(channel)
                .then(() => setWipe("queued"))
                .catch(() => setWipe("failed"));
            }}
          >
            {t("scratchThreadClear")}
          </button>
        </>
      )}
      {wipe === "queued" && (
        <span role="status"> · {t("scratchClearQueued")}</span>
      )}
      {wipe === "failed" && (
        <span role="alert"> · {t("scratchSaveError")}</span>
      )}
    </p>
  );
}
export function ScratchSpacesSettings({ focus }: { focus?: string }) {
  const { t } = useI18n();
  const { selected } = useNodes();
  const node = selected?.name;
  const [id, setId] = useState(focus ?? "");
  const [name, setName] = useState("");
  const [creating, setCreating] = useState(false);
  const [createError, setCreateError] = useState(false);
  const client = useQueryClient();
  const list = useQuery({
    queryKey: [
      "scratch-spaces",
      node,
      focus,
      dashboardContext(),
      transportGeneration(),
    ],
    enabled: !!node,
    queryFn: () =>
      loadScratchSpaces(
        node ?? "",
        focus,
        () => scratchList({ node: node ?? "" }),
        scratchRead,
      ),
  });
  const limits = useQuery({
    queryKey: [
      "scratch-limits",
      node,
      dashboardContext(),
      transportGeneration(),
    ],
    enabled: !!node,
    queryFn: () => scratchLimits({ node: node ?? "" }),
  });
  const space = list.data?.spaces.find((value) => value.id === id);
  const section = useRef<HTMLElement>(null);
  // Scroll only once the settings form is rendered, or the page is still too
  // short to bring the section to the top.
  const focused =
    !!focus &&
    !!limits.data &&
    !!list.data?.spaces.some((value) => value.id === focus);
  useEffect(() => {
    if (focused) section.current?.scrollIntoView({ block: "start" });
  }, [focused]);
  return (
    <section ref={section} className="grid gap-3">
      <h2>{t("scratchSpace")}</h2>
      <Notice>{t("scratchOutsideGuarantees")}</Notice>
      <Field label={t("scratchNewName")}>
        <Input value={name} onChange={(e) => setName(e.target.value)} />
      </Field>
      <Button
        disabled={!node || !name.trim() || creating}
        onClick={() => {
          if (!node) return;
          setCreating(true);
          setCreateError(false);
          void scratchCreate({ node, name: name.trim() })
            .then((created) => {
              setName("");
              setId(created.id);
              return client.invalidateQueries({
                queryKey: ["scratch-spaces", node],
              });
            })
            .catch(() => setCreateError(true))
            .finally(() => setCreating(false));
        }}
      >
        {t("scratchCreate")}
      </Button>
      {createError && <Notice role="alert">{t("scratchCreateError")}</Notice>}
      <Field label={t("scratchChoose")}>
        <NativeSelect value={id} onChange={(e) => setId(e.target.value)}>
          <option value="">{t("scratchChoose")}</option>
          {list.data?.spaces.map((s) => (
            <option key={s.id} value={s.id}>
              {s.name} · {s.id.slice(0, 8)}
            </option>
          ))}
        </NativeSelect>
      </Field>
      {(list.isError || limits.isError) && (
        <Notice role="alert">{t("scratchLoadError")}</Notice>
      )}
      {list.isSuccess && list.data.unavailable && id === focus && (
        <Notice role="alert">{t("scratchUnavailable")}</Notice>
      )}
      {space && limits.data && (
        <Edit
          key={`${node}:${space.id}`}
          space={space}
          limits={limits.data}
          refresh={() =>
            void client.invalidateQueries({
              queryKey: ["scratch-spaces", node],
            })
          }
        />
      )}
    </section>
  );
}
