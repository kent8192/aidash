import { DefaultConductorModel } from "./topology/default-model";
import { useState } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Button } from "./components/ui/button";
import { Input } from "./components/ui/input";
import { NativeSelect } from "./components/ui/native-select";
import {
  tenantExecutionSettings,
  tenantExecutionSettingsUpdate,
  tenantGoalJudgeModel,
  tenantGoalJudgeModelUpdate,
} from "./generated/aidash";
import type {
  JudgmentLimits,
  JudgmentSettings,
  TenantExecutionSettings,
} from "./generated/models";
import { Alert, Check, Hint, Loading } from "./components/patterns";
import { ApiError } from "./transport";
import { Field, Panel, useI18n } from "./ui";
import {
  DEFAULT_FLOOR_STORAGE_BYTES,
  DEFAULT_START_STORAGE_BYTES,
  MAX_GOAL_JUDGE_MODELS,
  TASK_POD_RESOURCE_FIELDS,
  effectiveTaskPodField,
  normalizeGoalJudgeResponse,
  parseGoalJudgeForm,
  parseTaskPodForm,
  judgmentSettings,
  type GoalJudgeModelEntry,
  type TaskPodRawInput,
  type TaskPodStateSnapshot,
} from "./execution-settings-model";

type NormalizedExecutionSettings = TenantExecutionSettings &
  TaskPodStateSnapshot;

function normalizeExecutionSettings(
  data: TenantExecutionSettings,
): NormalizedExecutionSettings {
  const storageCeiling = data.task_pod.capacity.storage_bytes;
  const fallbackStart = Math.min(DEFAULT_START_STORAGE_BYTES, storageCeiling);
  const fallbackFloor = Math.min(DEFAULT_FLOOR_STORAGE_BYTES, fallbackStart);
  return {
    ...data,
    disabled_preinstalled_tools: data.disabled_preinstalled_tools ?? [],
    preinstalled_tools: data.preinstalled_tools ?? [],
    task_pod: {
      ...data.task_pod,
      start_storage_bytes: data.task_pod.start_storage_bytes ?? fallbackStart,
      floor_storage_bytes: data.task_pod.floor_storage_bytes ?? fallbackFloor,
      adaptive_storage: data.task_pod.adaptive_storage ?? true,
      start_storage_source: data.task_pod.start_storage_source ?? "built_in",
      floor_storage_source: data.task_pod.floor_storage_source ?? "built_in",
      adaptive_storage_source:
        data.task_pod.adaptive_storage_source ?? "built_in",
    },
    task_pod_override: data.task_pod_override ?? {},
    task_pod_minimum: data.task_pod_minimum ?? {},
    task_pod_maximum: data.task_pod_maximum ?? {},
  };
}

/** The Tenant's Lease Recovery limit (#1009), Task Pod capacity/storage
 *  settings (#1578), and Preinstalled tools switch (#1359).
 *  Every member reads them; `canUpdate` comes from `tenant.update`. */
export function ExecutionSettings({
  tenant,
  canUpdate,
}: {
  tenant: string;
  canUpdate: boolean;
}) {
  const { locale, t } = useI18n();
  const number = new Intl.NumberFormat(locale);
  const client = useQueryClient();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [saved, setSaved] = useState(false);
  const key = ["execution-settings", tenant];
  const query = useQuery({
    queryKey: key,
    queryFn: () => tenantExecutionSettings(encodeURIComponent(tenant)),
    retry: false,
  });
  // An older server may answer without the Preinstalled tool lists (#1359) or
  // adaptive storage fields (#1578); default them so the rest of the panel still works.
  const current = !query.isError
    ? query.data && normalizeExecutionSettings(query.data)
    : undefined;
  return (
    <Panel title={t("executionSettings")}>
      <Hint>{t("leaseRecoveryLimitHelp")}</Hint>
      {query.isPending && <Loading />}
      {query.isError && (
        <Alert retry={() => void query.refetch()}>{query.error.message}</Alert>
      )}
      {error && <Alert>{error}</Alert>}
      {saved && !error && <Hint role="status">{t("saved")}</Hint>}
      {current && (
        <ExecutionSettingsForm
          key={`${current.revision}:${current.disabled_preinstalled_tools.join(",")}`}
          current={current}
          canUpdate={canUpdate}
          busy={busy}
          onSave={(limit, maxRounds, rawTaskPod, disabled) => {
            if (busy || !canUpdate) return;
            const parsed = parseTaskPodForm(rawTaskPod, current);
            if (!parsed.ok) {
              setError(t(parsed.error));
              return;
            }
            setBusy(true);
            setError("");
            setSaved(false);
            void tenantExecutionSettingsUpdate(encodeURIComponent(tenant), {
              lease_recovery_limit: limit,
              topology_max_rounds: maxRounds,
              task_pod: parsed.taskPod,
              disabled_preinstalled_tools: disabled,
              expected_revision: current.revision,
            })
              .then(() => setSaved(true))
              .catch((reason) => {
                setError(
                  reason instanceof ApiError && reason.status === 409
                    ? t("instructionsConflict")
                    : reason instanceof Error
                      ? reason.message
                      : String(reason),
                );
              })
              .finally(() => {
                setBusy(false);
                void client.invalidateQueries({ queryKey: key });
              });
          }}
        />
      )}
      <Hint>{t("topologyMaxRoundsHelp")}</Hint>
      <DefaultConductorModel tenant={tenant} canUpdate={canUpdate} />
      {current && (
        <dl className="grid gap-1 text-sm sm:grid-cols-2">
          <div>
            <dt className="text-muted-foreground">
              {t("completionAttachmentFileLimit")}
            </dt>
            <dd>{number.format(current.completion_attachment_files)}</dd>
          </div>
          <div>
            <dt className="text-muted-foreground">
              {t("completionAttachmentByteLimit")}
            </dt>
            <dd>{number.format(current.completion_attachment_bytes)}</dd>
          </div>
        </dl>
      )}
      <GoalJudgeSettings tenant={tenant} canUpdate={canUpdate} />
    </Panel>
  );
}

function ExecutionSettingsForm({
  current,
  canUpdate,
  busy,
  onSave,
}: {
  current: NormalizedExecutionSettings;
  canUpdate: boolean;
  busy: boolean;
  onSave: (
    leaseRecoveryLimit: number,
    topologyMaxRounds: number,
    taskPod: TaskPodRawInput,
    disabledTools: string[],
  ) => void;
}) {
  const { locale, t } = useI18n();
  const number = new Intl.NumberFormat(locale);
  const [disabled, setDisabled] = useState<string[]>(
    current.disabled_preinstalled_tools,
  );
  const toggleTool = (id: string, enabled: boolean) => {
    setDisabled((previous) => {
      const next = new Set(previous);
      if (enabled) next.delete(id);
      else next.add(id);
      return Array.from(next).sort();
    });
  };
  const minimum = current.task_pod_minimum ?? {};
  const maximum = current.task_pod_maximum ?? {};
  const adaptiveDisabledByDeployment = maximum.adaptive_storage === false;
  const adaptiveRequiredByDeployment = minimum.adaptive_storage === true;
  const adaptiveOverride = current.task_pod_override.adaptive_storage;
  return (
    <form
      className="grid min-w-0 gap-4"
      onSubmit={(event) => {
        event.preventDefault();
        const data = new FormData(event.currentTarget);
        const limit = Number(data.get("lease_recovery_limit"));
        const maxRounds = Number(data.get("topology_max_rounds"));
        const taskPod: TaskPodRawInput = {
          cpu_millis: String(data.get("cpu_millis") ?? ""),
          memory_bytes: String(data.get("memory_bytes") ?? ""),
          storage_bytes: String(data.get("storage_bytes") ?? ""),
          start_storage_bytes: String(data.get("start_storage_bytes") ?? ""),
          floor_storage_bytes: String(data.get("floor_storage_bytes") ?? ""),
          adaptive_storage: String(data.get("adaptive_storage") ?? ""),
        };
        onSave(limit, maxRounds, taskPod, disabled);
      }}
    >
      <div className="grid min-w-0 gap-3 sm:grid-cols-[minmax(0,12rem)_minmax(0,12rem)] sm:items-end">
        <Field label={t("leaseRecoveryLimit")}>
          <Input
            type="number"
            name="lease_recovery_limit"
            required
            min={1}
            max={20}
            className="font-mono tabular"
            defaultValue={current.lease_recovery_limit}
            readOnly={!canUpdate}
            disabled={busy}
          />
        </Field>
        <Field label={t("topologyMaxRounds")}>
          <Input
            type="number"
            name="topology_max_rounds"
            required
            min={1}
            max={1000}
            className="font-mono tabular"
            defaultValue={current.topology_max_rounds}
            readOnly={!canUpdate}
            disabled={busy}
          />
        </Field>
      </div>
      <fieldset className="grid min-w-0 gap-3 sm:grid-cols-3">
        <legend className="mb-2 text-sm font-medium">{t("taskPodSize")}</legend>
        {TASK_POD_RESOURCE_FIELDS.map(({ field, source, unit, label }) => {
          const configured = current.task_pod_override[field];
          const effective =
            effectiveTaskPodField(current.task_pod, field) / unit;
          const minBound = minimum[field];
          const maxBound = maximum[field];
          return (
            <div key={field} className="space-y-1">
              {canUpdate ? (
                <Field label={t(label)}>
                  <Input
                    type="number"
                    name={field}
                    min={unit === 1 ? 1 : 0.001}
                    step={unit === 1 ? 1 : "any"}
                    defaultValue={configured == null ? "" : configured / unit}
                    placeholder={number.format(effective)}
                    disabled={busy}
                  />
                </Field>
              ) : (
                <p className="text-sm font-medium">{t(label)}</p>
              )}
              <Hint>
                {number.format(effective)} ·{" "}
                {t("taskPodSource_" + current.task_pod[source])}
              </Hint>
              {(minBound != null || maxBound != null) && (
                <Hint>
                  {t("taskPodDeploymentBounds")}:{" "}
                  {minBound != null ? number.format(minBound / unit) : "—"} –{" "}
                  {maxBound != null ? number.format(maxBound / unit) : "—"}
                </Hint>
              )}
            </div>
          );
        })}
        <div className="space-y-1">
          {canUpdate ? (
            <Field label={t("taskPodAdaptiveStorage")}>
              <NativeSelect
                name="adaptive_storage"
                defaultValue={
                  adaptiveOverride == null ? "" : String(adaptiveOverride)
                }
                disabled={busy}
              >
                <option value="">{t("taskPodAdaptiveInherit")}</option>
                <option value="true" disabled={adaptiveDisabledByDeployment}>
                  {t("taskPodAdaptiveEnabled")}
                </option>
                <option value="false" disabled={adaptiveRequiredByDeployment}>
                  {t("taskPodAdaptiveDisabled")}
                </option>
              </NativeSelect>
            </Field>
          ) : (
            <p className="text-sm font-medium">{t("taskPodAdaptiveStorage")}</p>
          )}
          <Hint>
            {current.task_pod.adaptive_storage
              ? t("taskPodAdaptiveEnabled")
              : t("taskPodAdaptiveDisabled")}{" "}
            · {t("taskPodSource_" + current.task_pod.adaptive_storage_source)}
          </Hint>
          {adaptiveDisabledByDeployment && (
            <Hint>{t("taskPodAdaptiveDisabledByDeployment")}</Hint>
          )}
          {adaptiveRequiredByDeployment && (
            <Hint>{t("taskPodAdaptiveRequiredByDeployment")}</Hint>
          )}
        </div>
      </fieldset>
      {current.preinstalled_tools.length > 0 && (
        <fieldset
          disabled={!canUpdate || busy}
          className="grid gap-2 border-t border-border pt-4"
        >
          <legend className="text-sm font-medium">
            {t("preinstalledTools")}
          </legend>
          <Hint>{t("preinstalledToolsHelp")}</Hint>
          <div className="grid gap-2">
            {current.preinstalled_tools.map((tool) => {
              const enabled = !disabled.includes(tool.id);
              return (
                <label key={tool.id} className="flex items-start gap-2 text-sm">
                  <input
                    type="checkbox"
                    checked={enabled}
                    onChange={(event) =>
                      toggleTool(tool.id, event.target.checked)
                    }
                  />
                  <span className="grid min-w-0 gap-0.5">
                    <span className="flex flex-wrap items-baseline gap-2">
                      <strong>{tool.name}</strong>
                      <code className="text-xs text-muted-foreground">
                        {tool.id}
                      </code>
                    </span>
                    {tool.description && (
                      <span className="text-xs text-muted-foreground">
                        {tool.description}
                      </span>
                    )}
                  </span>
                </label>
              );
            })}
          </div>
        </fieldset>
      )}
      {canUpdate && (
        <div className="flex justify-end">
          <Button disabled={busy}>{t("save")}</Button>
        </div>
      )}
    </form>
  );
}

function GoalJudgeSettings({
  tenant,
  canUpdate,
}: {
  tenant: string;
  canUpdate: boolean;
}) {
  const { locale, t } = useI18n();
  const ja = locale === "ja-JP";
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [saved, setSaved] = useState(false);
  const path = encodeURIComponent(tenant);
  const settings = useQuery({
    queryKey: ["goal-judge-model", tenant],
    queryFn: () => tenantGoalJudgeModel(path),
    retry: false,
  });
  if (settings.isPending) return <Loading />;
  if (settings.isError)
    return (
      <Alert retry={() => void settings.refetch()}>
        {settings.error.message}
      </Alert>
    );
  const normalized = normalizeGoalJudgeResponse(settings.data);
  const formKey = JSON.stringify({
    normalized,
    investigation: settings.data.investigation,
  });
  return (
    <GoalJudgeSettingsForm
      key={formKey}
      initialModels={normalized.models}
      initialRequireDistinct={normalized.require_distinct_judge_family}
      initialInvestigation={settings.data.investigation}
      canUpdate={canUpdate}
      busy={busy}
      error={error}
      saved={saved}
      onSave={(entries, requireDistinct, values) => {
        if (!canUpdate || busy) return;
        const parsed = parseGoalJudgeForm(entries, requireDistinct);
        if (!parsed.ok) {
          setError(t(parsed.error));
          return;
        }
        const investigation = judgmentSettings(values);
        if (!investigation) {
          setError(
            ja
              ? "タスク ID、対象の重複、正の整数とテナント上限を確認してください。"
              : "Check Task IDs, duplicate overrides and positive integer allowances within the Tenant ceilings.",
          );
          return;
        }
        setBusy(true);
        setError("");
        setSaved(false);
        void tenantGoalJudgeModelUpdate(path, {
          ...parsed.payload,
          investigation,
        })
          .then(() => {
            setSaved(true);
            return settings.refetch();
          })
          .catch((reason: unknown) =>
            setError(reason instanceof Error ? reason.message : String(reason)),
          )
          .finally(() => setBusy(false));
      }}
    />
  );
}

function GoalJudgeSettingsForm({
  initialModels,
  initialRequireDistinct,
  initialInvestigation,
  canUpdate,
  busy,
  error,
  saved,
  onSave,
}: {
  initialModels: GoalJudgeModelEntry[];
  initialRequireDistinct: boolean;
  initialInvestigation?: JudgmentSettings | null;
  canUpdate: boolean;
  busy: boolean;
  error: string;
  saved: boolean;
  onSave: (
    entries: GoalJudgeModelEntry[],
    requireDistinct: boolean,
    values: FormData,
  ) => void;
}) {
  const { locale, t } = useI18n();
  const ja = locale === "ja-JP";
  const [entries, setEntries] = useState<GoalJudgeModelEntry[]>(() =>
    initialModels.length > 0 ? initialModels : [{ id: "", version: "" }],
  );
  const [requireDistinct, setRequireDistinct] = useState(
    initialRequireDistinct,
  );
  const updateEntry = (index: number, patch: Partial<GoalJudgeModelEntry>) => {
    setEntries((prev) =>
      prev.map((item, i) => (i === index ? { ...item, ...patch } : item)),
    );
  };
  const moveEntry = (index: number, delta: -1 | 1) => {
    const target = index + delta;
    if (target < 0 || target >= entries.length) return;
    setEntries((prev) => {
      const next = [...prev];
      const [moved] = next.splice(index, 1);
      next.splice(target, 0, moved);
      return next;
    });
  };
  const removeEntry = (index: number) => {
    setEntries((prev) => {
      if (prev.length <= 1) return [{ id: "", version: "" }];
      return prev.filter((_, i) => i !== index);
    });
  };
  return (
    <form
      className="mt-4 grid gap-3 border-t border-border pt-4"
      onSubmit={(event) => {
        event.preventDefault();
        onSave(entries, requireDistinct, new FormData(event.currentTarget));
      }}
    >
      <div className="flex flex-wrap items-center justify-between gap-2">
        <span className="text-sm font-medium">{t("goalJudgeModels")}</span>
        {canUpdate && entries.length < MAX_GOAL_JUDGE_MODELS && (
          <Button
            type="button"
            variant="outline"
            size="sm"
            disabled={busy}
            onClick={() =>
              setEntries((prev) =>
                prev.length < MAX_GOAL_JUDGE_MODELS
                  ? [...prev, { id: "", version: "" }]
                  : prev,
              )
            }
          >
            {ja ? "判定モデルを追加" : "Add judge model"}
          </Button>
        )}
      </div>
      <Hint>{t("goalJudgeModelsHelp")}</Hint>
      <div className="grid gap-3">
        {entries.map((entry, index) => (
          <div
            key={index}
            className="grid gap-2 rounded-md border border-border p-3"
          >
            <div className="flex flex-wrap items-center justify-between gap-2">
              <span className="text-xs font-medium text-muted-foreground">
                {ja ? `優先順位 ${index + 1}` : `Priority ${index + 1}`}
              </span>
              {canUpdate && (
                <div className="flex items-center gap-1">
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    disabled={busy || index === 0}
                    onClick={() => moveEntry(index, -1)}
                    aria-label={ja ? "上へ移動" : "Move up"}
                  >
                    ↑
                  </Button>
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    disabled={busy || index === entries.length - 1}
                    onClick={() => moveEntry(index, 1)}
                    aria-label={ja ? "下へ移動" : "Move down"}
                  >
                    ↓
                  </Button>
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    disabled={busy}
                    onClick={() => removeEntry(index)}
                  >
                    {entries.length > 1
                      ? ja
                        ? "削除"
                        : "Remove"
                      : ja
                        ? "クリア"
                        : "Clear"}
                  </Button>
                </div>
              )}
            </div>
            <div className="grid gap-3 sm:grid-cols-2">
              <Field label={ja ? "ゴール判定モデル ID" : "Goal judge model ID"}>
                <Input
                  name={`goal_judge_model_id_${index}`}
                  value={entry.id}
                  onChange={(event) =>
                    updateEntry(index, { id: event.target.value })
                  }
                  readOnly={!canUpdate}
                  disabled={busy}
                />
              </Field>
              <Field label={ja ? "モデルのバージョン" : "Model version"}>
                <Input
                  name={`goal_judge_model_version_${index}`}
                  value={entry.version}
                  onChange={(event) =>
                    updateEntry(index, { version: event.target.value })
                  }
                  readOnly={!canUpdate}
                  disabled={busy}
                />
              </Field>
            </div>
          </div>
        ))}
      </div>
      <div className="grid gap-1">
        <Check
          name="require_distinct_judge_family"
          checked={requireDistinct}
          onChange={(event) => setRequireDistinct(event.target.checked)}
          disabled={!canUpdate || busy}
        >
          {t("goalJudgeRequireDistinctFamily")}
        </Check>
        <Hint>{t("goalJudgeRequireDistinctFamilyHelp")}</Hint>
      </div>
      <AllowanceFields
        policy={initialInvestigation}
        readOnly={!canUpdate}
        ja={ja}
      />
      {error && <Alert>{error}</Alert>}
      {saved && !error && <Hint role="status">{t("saved")}</Hint>}
      {canUpdate && (
        <Button className="justify-self-end" disabled={busy}>
          {t("save")}
        </Button>
      )}
    </form>
  );
}

function AllowanceFields({
  policy,
  readOnly,
  ja,
}: {
  policy?: JudgmentSettings | null;
  readOnly: boolean;
  ja: boolean;
}) {
  const defaults = policy?.defaults ?? { dispatches: 40, active_seconds: 900 };
  const [rows, setRows] = useState(() => [
    ...Object.entries(policy?.tasks ?? {}).map(([task, value]) => ({
      task,
      queue: "",
      value,
      key: task,
    })),
    ...Object.entries(policy?.queues ?? {}).flatMap(([task, queues]) =>
      Object.entries(queues).map(([queue, value]) => ({
        task,
        queue,
        value,
        key: task + "/" + queue,
      })),
    ),
  ]);
  function fields(name: string, limits: JudgmentLimits) {
    return (
      <div className="grid gap-2 sm:grid-cols-2">
        <Field label={ja ? "モデル呼び出し回数" : "Model dispatches"}>
          <Input
            type="number"
            min={1}
            required
            readOnly={readOnly}
            name={name + "_dispatches"}
            defaultValue={limits.dispatches}
          />
        </Field>
        <Field label={ja ? "稼働時間（秒）" : "Active time (seconds)"}>
          <Input
            type="number"
            min={1}
            required
            readOnly={readOnly}
            name={name + "_active_seconds"}
            defaultValue={limits.active_seconds}
          />
        </Field>
      </div>
    );
  }
  return (
    <fieldset className="grid gap-3">
      <legend>
        {ja ? "判定ごとの既定値" : "Default allowance per judgment"}
      </legend>
      {fields("defaults", defaults)}
      <p>
        {ja
          ? "人による延長を含むテナント上限"
          : "Tenant ceilings including human extensions"}
      </p>
      {fields("ceilings", policy?.ceilings ?? defaults)}
      {rows.map((row) => (
        <fieldset key={row.key} className="grid gap-2 rounded border p-2">
          <Field
            label={
              ja
                ? "タスク ID（キューの場合はルートタスク）"
                : "Task ID (root Task for a queue)"
            }
          >
            <Input
              required
              name="scope_task"
              readOnly={readOnly}
              defaultValue={row.task}
            />
          </Field>
          <Field
            label={
              ja
                ? "キュー名（タスク単位の場合は空欄）"
                : "Queue name (leave blank for a Task)"
            }
          >
            <Input
              name="scope_queue"
              readOnly={readOnly}
              defaultValue={row.queue}
            />
          </Field>
          {fields("scope", row.value)}
          {!readOnly && (
            <Button
              type="button"
              variant="outline"
              onClick={() => setRows(rows.filter((r) => r.key !== row.key))}
            >
              {ja ? "削除" : "Remove"}
            </Button>
          )}
        </fieldset>
      ))}
      {!readOnly && (
        <Button
          type="button"
          variant="outline"
          onClick={() =>
            setRows([
              ...rows,
              {
                task: "",
                queue: "",
                value: defaults,
                key: crypto.randomUUID(),
              },
            ])
          }
        >
          {ja ? "タスクまたはキューの設定を追加" : "Add Task or queue override"}
        </Button>
      )}
    </fieldset>
  );
}
