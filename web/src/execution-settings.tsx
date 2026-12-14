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
import type { TenantExecutionSettings } from "./generated/models";
import { Alert, Hint, Loading } from "./components/patterns";
import { ApiError } from "./transport";
import { Field, Panel, useI18n } from "./ui";
import {
  DEFAULT_FLOOR_STORAGE_BYTES,
  DEFAULT_START_STORAGE_BYTES,
  TASK_POD_RESOURCE_FIELDS,
  effectiveTaskPodField,
  parseTaskPodForm,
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
  const path = encodeURIComponent(tenant);
  const settings = useQuery({
    queryKey: ["goal-judge-model", tenant],
    queryFn: () => tenantGoalJudgeModel(path),
    retry: false,
  });
  const model = settings.data?.model;
  if (settings.isPending) return <Loading />;
  if (settings.isError)
    return (
      <Alert retry={() => void settings.refetch()}>
        {settings.error.message}
      </Alert>
    );
  return (
    <form
      key={model ? `${model.id}@${model.version}` : "default"}
      className="mt-4 grid gap-3 border-t border-border pt-4"
      onSubmit={(event) => {
        event.preventDefault();
        if (!canUpdate || busy) return;
        const values = new FormData(event.currentTarget);
        const id = String(values.get("model") ?? "").trim();
        const version = String(values.get("version") ?? "").trim();
        if (Boolean(id) !== Boolean(version)) {
          setError(
            ja
              ? "モデル ID とバージョンを両方入力してください。"
              : "Enter both a model ID and a version.",
          );
          return;
        }
        setBusy(true);
        setError("");
        void tenantGoalJudgeModelUpdate(path, {
          model: id && version ? { id, version } : null,
        })
          .then(() => settings.refetch())
          .catch((reason: unknown) =>
            setError(reason instanceof Error ? reason.message : String(reason)),
          )
          .finally(() => setBusy(false));
      }}
    >
      <Hint>
        {ja
          ? "未設定の場合、タスクを実行する Agent と同じモデルで判定します。"
          : "Leaving both fields empty uses the working Agent’s model for Goal judgments."}
      </Hint>
      <div className="grid gap-3 sm:grid-cols-2">
        <Field label={ja ? "ゴール判定モデル ID" : "Goal judge model ID"}>
          <Input
            name="model"
            defaultValue={model?.id ?? ""}
            readOnly={!canUpdate}
            disabled={busy}
          />
        </Field>
        <Field label={ja ? "モデルのバージョン" : "Model version"}>
          <Input
            name="version"
            defaultValue={model?.version ?? ""}
            readOnly={!canUpdate}
            disabled={busy}
          />
        </Field>
      </div>
      {error && <Alert>{error}</Alert>}
      {canUpdate && (
        <Button className="justify-self-end" disabled={busy}>
          {t("save")}
        </Button>
      )}
    </form>
  );
}
