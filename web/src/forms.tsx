import type { Duty } from "./duties-model";
import { ReviewOverride } from "./completion-settings";
import { PlaybookAuthoringField } from "./topology/playbook-editor";
import { PlaybookReading } from "./topology/playbook-view";
import { startThread } from "./topology/api";
import {
  editablePlaybook,
  openDuties,
  openSeats,
  playbookViolations,
  violationsFromError,
  type Playbook,
  type Violation,
} from "./topology/playbook";
import {
  useTaskModel,
  useRemoteTaskModel,
  taskModelError,
} from "./task-model-fields";
import {
  needsTaskModel,
  modelDefinitionConfig,
  parsePositiveInt,
  contextWindowValidation,
  compactionThresholdValidation,
  type CompactionThresholdMode,
  type CompactionThreshold,
} from "./task-model";
import {
  CompactionThresholdField,
  formatThresholdError,
} from "./compaction-threshold-field";
import { useTaskPickerPages } from "./task-picker-pages";
import { contextSourceConfiguration } from "./context-source-model";
import { selfHostedPlanConnections } from "@slots/plan-connections";
import { coordinatorDefaults, hasInstructionalBinding } from "./agent-bindings";
import { registryDeployment } from "./node-selection";
import { Button } from "./components/ui/button";
import { Input } from "./components/ui/input";
import { NativeSelect } from "./components/ui/native-select";
import { Textarea } from "./components/ui/textarea";
import {
  Alert,
  Check,
  Group,
  Hint,
  Notice,
  formClass,
  multiSelectClass,
  pairClass,
} from "./components/patterns";
import {
  ApiError,
  apiFetch,
  dashboardContext,
  transportGeneration,
} from "./transport";
import {
  HomeNativeMemoryFields,
  nativeMemoryRequest,
} from "./remote-native-memory";
import {
  CapabilityConfiguration,
  emptyCore,
} from "./capabilities/configuration";
import { ReferenceName } from "./record-view";
import { AgentDocuments, type DocumentInput } from "./agent-documents";
import { AgentPluginImport } from "./agent-plugin-import";

import type { ReferenceDocument } from "./generated/models";
import { useEffect, useRef, useState, type ReactNode } from "react";
import { useQuery } from "@tanstack/react-query";
import { EntityConfiguration } from "./entity-configuration";
import { useNodes } from "./nodes";
import { RegistryModelPicker } from "./registry-model-picker";
import { PlanModelPicker } from "./plan-model-picker";
import { OpenRouterModelPicker } from "./openrouter-model-picker";
import { EmbeddingModelFields } from "./embedding-model-fields";
import { Field, useAgentLabel, useEntityLabel, useI18n } from "./ui";
import type { State, EntityRef, Discovery, Task } from "./types";
import {
  scratchList,
  threadCreate,
  taskCreate,
  registryCreate,
  personalAgentCreate,
  taskDelegate,
} from "./generated/aidash";
export type Submit = (
  request: () => Promise<unknown>,
  onSuccess?: "close" | "keepOpen",
) => Promise<boolean>;
/**
 * Where a new Thread goes: the Node the person works in, unless the Tenant
 * has others to choose from. `field` is that choice (absent while there is
 * nothing to choose) and `follow` moves the dashboard to the Node chosen.
 */
function useNodeChoice(): {
  node: string | undefined;
  field: ReactNode;
  follow: () => void;
} {
  const { t } = useI18n();
  const { nodes, selected, select } = useNodes();
  const [chosen, setChosen] = useState<string>();
  const node = chosen ?? selected?.name;
  return {
    node,
    follow: () => {
      if (node) select(node);
    },
    field: nodes.length > 1 && (
      <Field label={t("node")}>
        <NativeSelect
          name="node"
          value={node ?? ""}
          onChange={(event) => setChosen(event.target.value)}
        >
          {nodes.map((value) => (
            <option key={value.name} value={value.name}>
              {value.label}
            </option>
          ))}
        </NativeSelect>
      </Field>
    ),
  };
}
const split = (s: string) =>
  s
    .split(",")
    .map((s) => s.trim())
    .filter(Boolean);
const ref = (s: string): EntityRef => {
  const index = s.lastIndexOf("@");
  return { id: s.slice(0, index), version: s.slice(index + 1) };
};
export function RequestForm({
  data,
  submit,
  configurator = false,
}: {
  data: State;
  submit: Submit;
  configurator?: boolean;
}) {
  const { t } = useI18n();
  const where = useNodeChoice();
  const taskModel = useTaskModel(
    data,
    undefined,
    where.node,
    undefined,
    true,
    true,
  );
  const [request, setRequest] = useState("");
  const [missing, setMissing] = useState(false);
  const [saving, setSaving] = useState(false);
  const [chosen, setChosen] = useState<string[]>([]);
  const [playbookUse, setPlaybookUse] = useState<"adapted" | "as_written">(
    "adapted",
  );
  const label = useEntityLabel(data.registry);
  const playbooks = data.registry.filter((e) => String(e.kind) === "playbook");
  const chosenEntries = playbooks.filter((e) =>
    chosen.includes(e.id + "@" + e.version),
  );
  const chosenDoc: Playbook | null =
    chosenEntries.length === 1
      ? editablePlaybook(chosenEntries[0].config)
      : null;
  const openSeatList = chosenDoc ? openSeats(chosenDoc) : [];
  // A Playbook may leave a standing Duty for its user to choose (#1659).
  const dutyChoices = chosenEntries.flatMap((entry) => {
    const doc = editablePlaybook(entry.config);
    return doc
      ? openDuties(doc).map(({ key, duty }) => ({
          playbook: entry.id,
          key,
          duty,
        }))
      : [];
  });
  const [standing, setStanding] = useState<Record<string, string>>({});
  const standingKey = (playbook: string, key: string) =>
    JSON.stringify([playbook, key]);
  const standingDuties: Record<string, Record<string, string>> = {};
  for (const { playbook, key } of dutyChoices) {
    const duty = standing[standingKey(playbook, key)];
    if (duty) (standingDuties[playbook] ??= {})[key] = duty;
  }
  const ownDuties = useQuery({
    queryKey: ["duties", { kind: "mine" }, "choose", transportGeneration()],
    enabled: !configurator && dutyChoices.length > 0,
    queryFn: () => apiFetch<Duty[]>("/api/duties?scope=mine"),
  });
  const unchosenDuties = dutyChoices.filter(
    ({ playbook, key }) => !standing[standingKey(playbook, key)],
  );
  // "As written" is a person's choice, and only for one Playbook the host can
  // run without filling a seat (contract §3).
  const asWrittenBlocked =
    chosenEntries.length === 0
      ? t("playbookAsWrittenNone")
      : chosenEntries.length > 1
        ? t("playbookAsWrittenMany")
        : !chosenDoc
          ? t("playbookAsWrittenUnreadable")
          : openSeatList.length
            ? t("playbookAsWrittenOpenSeat") +
              ": " +
              openSeatList.map(([task, seat]) => task + "/" + seat).join(", ")
            : unchosenDuties.length
              ? t("playbookAsWrittenOpenDuty") +
                ": " +
                unchosenDuties.map(({ key }) => key).join(", ")
              : "";
  const useMode =
    playbookUse === "as_written" && !asWrittenBlocked
      ? "as_written"
      : "adapted";
  // A named Scratch Space keeps this request's files apart from the Node's
  // shared space; the Conductor cannot change it later (#1271 decision 44).
  const [review, setReview] = useState<boolean | null>(null);
  const [scratchChoice, setScratchChoice] = useState<{
    node: string | undefined;
    id: string;
  }>({ node: undefined, id: "" });
  const scratchId = scratchChoice.node === where.node ? scratchChoice.id : "";
  const spaces = useQuery({
    queryKey: [
      "scratch-spaces",
      where.node,
      dashboardContext(),
      transportGeneration(),
    ],
    enabled: !configurator && Boolean(where.node),
    queryFn: () => scratchList({ node: where.node ?? "" }),
  });
  return (
    <form
      className={formClass}
      onSubmit={async (event) => {
        event.preventDefault();
        if (saving || !request.trim()) return;
        setSaving(true);
        setMissing(false);
        try {
          if (
            await submit(() =>
              taskModel.run(async (fields) => {
                try {
                  return await startThread(
                    configurator && data.access.kind === "subject"
                      ? data.access.tenant
                      : null,
                    {
                      ...fields,
                      request: request.trim(),
                      node: where.node,
                      ...(chosen.length
                        ? {
                            playbooks: chosen.map(ref),
                            playbook_use: useMode,
                            ...(Object.keys(standingDuties).length
                              ? { standing_duties: standingDuties }
                              : {}),
                          }
                        : {}),
                      completion_review: configurator
                        ? undefined
                        : (review ?? undefined),
                      scratch_space_id:
                        !configurator && scratchId ? scratchId : undefined,
                    },
                  );
                } catch (e) {
                  if (
                    e instanceof ApiError &&
                    e.detail?.code === "task_model_required"
                  )
                    setMissing(true);
                  throw e;
                }
              }),
            )
          )
            where.follow();
        } finally {
          setSaving(false);
        }
      }}
    >
      <Field label={t("request")}>
        <Textarea
          required
          rows={5}
          value={request}
          placeholder={t("requestPlaceholder")}
          onChange={(e) => setRequest(e.target.value)}
        />
      </Field>
      {where.field}
      {!configurator && playbooks.length > 0 && (
        <fieldset className="grid gap-1">
          <legend>{t("playbookChoose")}</legend>
          {playbooks.map((e) => {
            const key = e.id + "@" + e.version;
            const checkbox = chosen.includes(key);
            const doc = editablePlaybook(e.config);
            const openCount = doc ? openSeats(doc).length : 0;
            return (
              <label key={key} className="flex items-center gap-2 text-sm">
                <input
                  type="checkbox"
                  checked={checkbox}
                  disabled={!checkbox && chosen.length >= 3}
                  onChange={(event) => {
                    const next = event.target.checked
                      ? [...chosen, key]
                      : chosen.filter((value) => value !== key);
                    setChosen(next);
                    if (next.length !== 1) setPlaybookUse("adapted");
                  }}
                />
                {label(e)}
                {openCount > 0 &&
                  ` · ${t("playbookOpenSeatCount")} ${openCount}`}
              </label>
            );
          })}
        </fieldset>
      )}
      {!configurator &&
        dutyChoices.map(({ playbook, key, duty }) => (
          <div key={standingKey(playbook, key)} className="grid gap-1">
            <Field label={t("playbookChooseDuty") + " · " + key}>
              <NativeSelect
                value={standing[standingKey(playbook, key)] ?? ""}
                onChange={(event) =>
                  setStanding({
                    ...standing,
                    [standingKey(playbook, key)]: event.target.value,
                  })
                }
              >
                <option value="">{t("playbookDutyLater")}</option>
                {(ownDuties.data ?? [])
                  .filter(
                    (own) => own.status === "active" && !own.document_seat,
                  )
                  .map((own) => (
                    <option key={own.id} value={own.id}>
                      {own.title}
                    </option>
                  ))}
              </NativeSelect>
            </Field>
            <Hint>{duty.description || duty.why}</Hint>
          </div>
        ))}
      {chosen.length > 0 && (
        <fieldset className="grid gap-1">
          <legend>{t("playbookUse")}</legend>
          <label className="flex items-center gap-2 text-sm">
            <input
              type="radio"
              name="playbook_use"
              value="adapted"
              checked={useMode === "adapted"}
              onChange={() => setPlaybookUse("adapted")}
            />
            {t("playbookUseAdapted")}
          </label>
          <label className="flex items-center gap-2 text-sm">
            <input
              type="radio"
              name="playbook_use"
              value="as_written"
              checked={useMode === "as_written"}
              disabled={Boolean(asWrittenBlocked)}
              onChange={() => setPlaybookUse("as_written")}
            />
            {t("playbookUseAsWritten")}
          </label>
          {asWrittenBlocked && <Hint>{asWrittenBlocked}</Hint>}
        </fieldset>
      )}
      {chosenDoc && (
        <details>
          <summary>{t("playbookRead")}</summary>
          <PlaybookReading playbook={chosenDoc} />
        </details>
      )}
      {!configurator && (
        <>
          <Field label={t("scratchSpace")}>
            <NativeSelect
              aria-label={t("scratchSpace")}
              value={scratchId}
              onChange={(event) =>
                setScratchChoice({ node: where.node, id: event.target.value })
              }
            >
              <option value="">{t("scratchNodeDefault")}</option>
              {spaces.data
                ?.filter((space) => !space.is_default)
                .map((space) => (
                  <option key={space.id} value={space.id}>
                    {space.name} · {space.id.slice(0, 8)}
                  </option>
                ))}
            </NativeSelect>
          </Field>
          <ReviewOverride value={review} change={setReview} />
          {!scratchId && <Hint>{t("scratchNodeVisibility")}</Hint>}
          {spaces.isLoading && <Hint>{t("scratchLoading")}</Hint>}
          {spaces.isError && (
            <Notice role="alert">{t("scratchLoadError")}</Notice>
          )}
        </>
      )}
      <details open={missing || undefined}>
        <summary>{t("topModel")}</summary>
        {taskModel.fields}
      </details>
      {taskModel.dialog}
      {missing && (
        <a
          className="underline"
          href="/trust?view=authorization#conductor-model"
        >
          {t("topDefaultModel")}
        </a>
      )}
      <Button type="submit" disabled={saving || !request.trim()}>
        {t("newRequest")}
      </Button>
    </form>
  );
}
export function ThreadForm({ submit }: { submit: Submit }) {
  const { t } = useI18n();
  const where = useNodeChoice();
  return (
    <form
      className={formClass}
      onSubmit={(e) => {
        e.preventDefault();
        const node = where.node;
        if (!node) return;
        const d = new FormData(e.currentTarget);
        void submit(() =>
          threadCreate({
            title: String(d.get("title")),
            request: String(d.get("request")).trim(),
            target_kind: "node",
            target: { id: node, version: "1" },
          }),
        ).then((created) => {
          if (created) where.follow();
        });
      }}
    >
      <Field label={t("title")}>
        <Input name="title" required />
      </Field>
      <Field label={t("request")}>
        <Textarea name="request" required rows={3} />
      </Field>
      {where.field}
      <Button className="justify-self-end" disabled={!where.node}>
        {t("create")}
      </Button>
    </form>
  );
}
export function TaskForm({
  data,
  submit,
  thread,
}: {
  data: State;
  submit: Submit;
  thread?: string;
}) {
  const { t, locale } = useI18n();
  const [selectedThread, setSelectedThread] = useState(thread ?? "");
  const [parent, setParent] = useState("");
  const pages = useTaskPickerPages(data, selectedThread);
  const tasks = pages.tasks;
  const ancestors = new Set<string>();
  let ancestor: string | null | undefined = parent;
  while (ancestor && !ancestors.has(ancestor)) {
    ancestors.add(ancestor);
    ancestor = tasks.find((task) => task.id === ancestor)?.parent_id;
  }
  return (
    <form
      className={formClass}
      onSubmit={(e) => {
        e.preventDefault();
        if (!parent) return;
        const d = new FormData(e.currentTarget);
        let requirements;
        try {
          requirements = JSON.parse(String(d.get("requirements")));
        } catch {
          e.currentTarget
            .querySelector<HTMLTextAreaElement>('textarea[name="requirements"]')
            ?.setCustomValidity(t("jsonHint"));
          return;
        }
        void submit(() =>
          taskCreate(String(d.get("thread")), {
            title: String(d.get("title")),
            description: String(d.get("description")),
            goal: String(d.get("goal") ?? "").trim() || undefined,
            requirements,
            dependencies: d.getAll("dependencies").map(String),
            parent_id: parent,
          }),
        );
      }}
    >
      <Field label={t("thread")}>
        <NativeSelect
          name="thread"
          required
          value={selectedThread}
          onChange={(event) => {
            setSelectedThread(event.target.value);
            setParent("");
          }}
        >
          <option value="">{t("choose")}</option>
          {data.threads.map((w) => (
            <option key={w.id} value={w.id}>
              {w.title}
            </option>
          ))}
        </NativeSelect>
      </Field>
      <Field label={t("title")}>
        <Input name="title" required />
      </Field>
      <Field label={t("description")}>
        <Textarea name="description" required rows={3} />
      </Field>
      <Field label={t("parentTask")}>
        <NativeSelect
          name="parent_id"
          required
          value={parent}
          onChange={(event) => setParent(event.target.value)}
        >
          <option value="">{t("choose")}</option>
          {tasks.map((task) => (
            <option key={task.id} value={task.id}>
              {task.title}
            </option>
          ))}
        </NativeSelect>
      </Field>
      <Field label={t("dependencies")}>
        <select
          className={multiSelectClass}
          name="dependencies"
          multiple
          key={`${selectedThread}:${parent}`}
        >
          {tasks
            .filter((task) => !ancestors.has(task.id))
            .map((task) => (
              <option key={task.id} value={task.id}>
                {task.title}
              </option>
            ))}
        </select>
      </Field>
      {selectedThread && pages.more && (
        <Button
          type="button"
          variant="outline"
          disabled={pages.loading}
          onClick={pages.load}
        >
          {locale === "ja-JP" ? "タスクをさらに表示" : "Show more tasks"}
        </Button>
      )}
      {pages.error && (
        <p role="alert">
          {locale === "ja-JP"
            ? "タスクを読み込めませんでした。"
            : "Unable to load tasks."}
        </p>
      )}
      <Hint>{t("taskGoalCommands")}</Hint>
      <Field label={t("taskGoal")}>
        <Textarea name="goal" rows={3} />
      </Field>
      <Field label={t("requirements")}>
        <Textarea
          name="requirements"
          defaultValue={'{"capability":"web.search","language":"ja"}'}
          onChange={(e) => e.currentTarget.setCustomValidity("")}
        />
      </Field>
      <Button className="justify-self-end">{t("create")}</Button>
    </form>
  );
}
export function EntityForm({
  data,
  submit,
  initial = "agent",
}: {
  data: State;
  submit: Submit;
  initial?: string;
}) {
  const { t, locale } = useI18n();
  const ja = locale === "ja-JP";
  const [kind, setKind] = useState(initial);
  const registration = useRef<{ body: string; key: string } | null>(null);
  const [modelSource, setModelSource] = useState("openrouter");
  const [embeddingImage, setEmbeddingImage] = useState(true);
  const [modelName, setModelName] = useState("");
  const [customModelName, setCustomModelName] = useState<string | null>(null);
  const [openRouterWindow, setOpenRouterWindow] = useState<number | null>(null);
  const [planWindow, setPlanWindow] = useState<number | null>(null);
  const [keylessWindowRaw, setKeylessWindowRaw] = useState("128000");
  const [keylessWindowAttempted, setKeylessWindowAttempted] = useState(false);
  const keylessWindowRef = useRef<HTMLInputElement>(null);
  const keylessWindow = parsePositiveInt(keylessWindowRaw);
  const keylessWindowError =
    keylessWindow === null ? t("modelContextWindowInvalid") : null;
  const showKeylessWindowError =
    keylessWindowError !== null &&
    (keylessWindowRaw.trim() !== "" || keylessWindowAttempted);
  const isPlanModelSource =
    selfHostedPlanConnections &&
    modelSource === "chatgpt" &&
    data.access.kind === "subject";
  const isKeylessModelSource =
    modelSource !== "openrouter" && !isPlanModelSource;
  useEffect(() => {
    if (kind === "model" && isKeylessModelSource) {
      keylessWindowRef.current?.setCustomValidity(keylessWindowError ?? "");
    }
  }, [kind, isKeylessModelSource, keylessWindowError]);
  const [defaultName] = useState(() => {
    const adjectives = [
      "calm",
      "bright",
      "clever",
      "gentle",
      "swift",
      "curious",
      "nimble",
      "brave",
    ];
    const animals = [
      "otter",
      "fox",
      "owl",
      "panda",
      "dolphin",
      "falcon",
      "lynx",
      "badger",
    ];
    const values = crypto.getRandomValues(new Uint32Array(2));
    return `${adjectives[values[0] % adjectives.length]}-${animals[values[1] % animals.length]}`;
  });
  const [error, setError] = useState("");
  const models = data.registry.filter((e) => e.kind === "model");
  const [documents, setDocuments] = useState<ReferenceDocument[]>([]);
  const [core, setCore] = useState(emptyCore);
  const [pluginConfig, setPluginConfig] = useState<Record<string, unknown>>({});
  const [coordinator, setCoordinator] = useState(false);
  const [readingDocuments, setReadingDocuments] = useState(false);
  const [violations, setViolations] = useState<Violation[]>([]);
  return (
    <form
      className={formClass}
      onSubmit={(e) => {
        e.preventDefault();
        setError("");
        const d = new FormData(e.currentTarget);
        const s = (k: string) => String(d.get(k) ?? "");
        let config: Record<string, unknown>;
        try {
          if (kind === "model") {
            if (!s("model_id")) throw new Error(t("modelChoose"));
            const maxWindow =
              modelSource === "chatgpt" && s("max_context_window")
                ? parsePositiveInt(s("max_context_window"))
                : null;
            const windowCheck = contextWindowValidation(
              s("context_window"),
              maxWindow,
            );
            if (windowCheck.error === "invalid" || windowCheck.value === null) {
              throw new Error(t("modelContextWindowInvalid"));
            }
            if (windowCheck.error === "exceeds_max" && maxWindow !== null) {
              throw new Error(
                t("modelContextWindowExceedsMax").replace(
                  "{max}",
                  maxWindow.toLocaleString(locale),
                ),
              );
            }
            const modeRaw = s("compaction_threshold_mode");
            const thresholdMode: CompactionThresholdMode =
              modeRaw === "maximum" || modeRaw === "custom" ? modeRaw : "auto";
            const thresholdCheck = compactionThresholdValidation(
              thresholdMode,
              s("compaction_threshold_custom"),
              windowCheck.value,
            );
            const thresholdError = formatThresholdError(
              thresholdCheck.error,
              windowCheck.value,
              t,
              locale,
            );
            if (thresholdError) throw new Error(thresholdError);
            const modelConfigInput: {
              model_id: string;
              model_family?: string;
              endpoint: string;
              reasoning_effort: string | null;
              context_window: number;
              compaction_threshold?: CompactionThreshold;
              provider_max_output_tokens?: number;
              modalities: unknown;
              media_routes: unknown;
              cost: unknown;
            } = {
              model_id: s("model_id"),
              ...(modelSource === "keyless" && s("model_family")
                ? { model_family: s("model_family") }
                : {}),
              endpoint: s("endpoint"),
              reasoning_effort: s("reasoning_effort") || null,
              context_window: windowCheck.value,
              ...(thresholdCheck.value !== undefined
                ? { compaction_threshold: thresholdCheck.value }
                : {}),
              ...(s("provider_max_output_tokens")
                ? {
                    provider_max_output_tokens: Number(
                      s("provider_max_output_tokens"),
                    ),
                  }
                : {}),
              modalities: JSON.parse(s("modalities")),
              media_routes: JSON.parse(s("media_routes") || "[]"),
              cost: JSON.parse(s("cost")),
            };
            config = modelDefinitionConfig(
              modelSource,
              modelConfigInput,
              s("wire_api"),
              s("cache_mode"),
            );
          } else {
            config =
              kind === "agent"
                ? {
                    model: s("model") ? ref(s("model")) : null,
                    instructions: s("instructions"),
                    ...(s("reference_embedding")
                      ? { reference_embedding: ref(s("reference_embedding")) }
                      : {}),
                    // Omitted follows the Run's model; only "off" is written.
                    ...(s("prompt_cache")
                      ? { prompt_cache: s("prompt_cache") }
                      : {}),
                    ...(s("prompt_cache") !== "off" && s("prompt_cache_ttl")
                      ? { prompt_cache_ttl: s("prompt_cache_ttl") }
                      : {}),
                    ...core,
                    ...pluginConfig,
                  }
                : kind === "embedding"
                  ? {
                      provider: s("embedding_provider"),
                      endpoint: s("endpoint"),
                      // OpenRouter uses the Tenant's Provider Credential; an
                      // OpenAI-compatible endpoint is called without a key.
                      ...(s("embedding_provider") === "openrouter"
                        ? { provider_credential: "openrouter" }
                        : {}),
                      model: s("model_id"),
                      model_version: s("model_version"),
                      dimensions: Number(s("dimensions")),
                      inputs: d.has("embedding_image")
                        ? ["text", "image"]
                        : ["text"],
                    }
                  : JSON.parse(s("config"));
          }
          const declaration =
            kind === "source" ? contextSourceConfiguration(d) : undefined;
          if (declaration) config.context_source = declaration;
          const entry = {
            id: "",
            version: s("version"),
            kind,
            name: { en: s("name_en") },
            description: {
              en: s("description_en"),
            },
            capabilities: split(s("capabilities")),
            languages: split(s("languages")),
            tags: split(s("tags")),
            schema: kind === "tool" ? JSON.parse(s("schema")) : {},
            config,
          };
          if (
            kind === "agent" &&
            !s("instructions").trim() &&
            !hasInstructionalBinding(
              core.bindings,
              data.registry,
              registryDeployment(data),
            )
          )
            throw new Error(t("agentNeedsSkill"));
          if (kind === "playbook") {
            const doc = editablePlaybook(config);
            const found = doc ? playbookViolations(doc) : [];
            if (!doc || found.length) {
              setViolations(
                doc
                  ? found
                  : [{ path: "", message: t("playbookInvalidDocument") }],
              );
              throw new Error(t("playbookFixViolations"));
            }
            setViolations([]);
          }
          if (readingDocuments) return;
          const personal = kind === "agent" && documents.length > 0;
          const body = JSON.stringify(personal ? { entry, documents } : entry);
          if (registration.current?.body !== body) {
            registration.current = { body, key: crypto.randomUUID() };
          }
          const key = registration.current.key;
          const uploaded = documents.some(
            (document) => (document as DocumentInput).upload_id,
          );
          void submit(async () => {
            if (!personal) {
              try {
                return await registryCreate(entry, {
                  headers: { "Idempotency-Key": key },
                });
              } catch (error) {
                if (kind === "playbook")
                  setViolations(violationsFromError(error));
                throw error;
              }
            }
            const created = await personalAgentCreate(
              { entry, documents },
              { headers: { "Idempotency-Key": key } },
            );
            // Uploaded documents are extracted after registration (#1168);
            // the dashboard follows them once the form closes.
            return { ...created, extracting_documents: uploaded };
          });
        } catch (err) {
          const server = violationsFromError(err);
          if (server.length) setViolations(server);
          setError(String(err));
        }
      }}
    >
      <div className={pairClass}>
        <Field label={t("entityKind")}>
          <NativeSelect
            value={kind}
            onChange={(e) => {
              setKind(e.target.value);
              setModelName("");
              setCustomModelName(null);
              setOpenRouterWindow(null);
              setPlanWindow(null);
              setKeylessWindowRaw("128000");
              setKeylessWindowAttempted(false);
            }}
          >
            {[
              "agent",
              "model",
              "tool",
              "external_service",
              "skill",
              "source",
              "bundle",
              "embedding",
              "playbook",
            ].map((k) => (
              <option key={k}>{k}</option>
            ))}
          </NativeSelect>
        </Field>
        <Field label={t("version")}>
          <Input
            name="version"
            required
            defaultValue="1.0.0"
            className="font-mono text-xs"
          />
        </Field>
      </div>
      <Field label={t("name")}>
        {kind === "model" ? (
          <Input
            key="model-name"
            name="name_en"
            required
            value={customModelName ?? modelName}
            onChange={(event) => setCustomModelName(event.target.value || null)}
          />
        ) : (
          <Input
            key="entity-name"
            name="name_en"
            required
            defaultValue={defaultName}
          />
        )}
      </Field>
      <Field label={t("description")}>
        <Textarea name="description_en" required className="min-h-16" />
      </Field>
      <div className={pairClass}>
        <Field label={t("capabilities")}>
          <Input name="capabilities" placeholder="web.search, coding" />
        </Field>
        <Field label={t("languages")}>
          <Input
            name="languages"
            placeholder={t("commaSeparated")}
            defaultValue="ja, en"
          />
        </Field>
      </div>
      <Field label={t("tags")}>
        <Input name="tags" placeholder={t("commaSeparated")} />
      </Field>
      <div
        key={kind}
        className="grid min-w-0 gap-4 border-t border-border pt-4"
      >
        {kind === "agent" ? (
          <>
            <Hint>{t("agentHelp")}</Hint>
            <RegistryModelPicker entries={models} access={data.access} />

            <Field label={t("additionalInstructions")}>
              <Textarea
                name="instructions"
                rows={3}
                placeholder={t("additionalInstructionsHelp")}
              />
            </Field>
            <Field label={t("agentPromptCache")}>
              <NativeSelect name="prompt_cache" defaultValue="">
                <option value="">{t("agentPromptCacheDefault")}</option>
                <option value="off">{t("agentPromptCacheOff")}</option>
              </NativeSelect>
            </Field>
            <Hint>{t("agentPromptCacheHelp")}</Hint>
            <Field label={t("agentPromptCacheTtl")}>
              <NativeSelect name="prompt_cache_ttl" defaultValue="">
                <option value="">{t("agentPromptCacheTtlAuto")}</option>
                <option value="5m">{t("agentPromptCacheTtl5m")}</option>
                <option value="1h">{t("agentPromptCacheTtl1h")}</option>
              </NativeSelect>
            </Field>
            <Hint>{t("agentPromptCacheTtlHelp")}</Hint>
            <CapabilityConfiguration
              value={core}
              change={setCore}
              coordinator={coordinator}
              node={registryDeployment(data)}
              entries={data.registry}
            />
            <AgentPluginImport
              config={pluginConfig}
              change={setPluginConfig}
              tenant={
                data.access.kind === "subject" ? data.access.tenant : undefined
              }
            />
            <AgentDocuments
              documents={documents}
              change={setDocuments}
              busyChange={setReadingDocuments}
            />

            {documents.some((document) =>
              document.media_type.startsWith("image/"),
            ) && (
              <Field
                label={
                  ja ? "参照画像の埋め込みモデル" : "Reference image embedding"
                }
              >
                <NativeSelect
                  name="reference_embedding"
                  required
                  defaultValue=""
                >
                  <option value="">{t("choose")}</option>
                  {data.registry
                    .filter(
                      (entry) =>
                        entry.kind === "embedding" &&
                        Array.isArray(entry.config.inputs) &&
                        entry.config.inputs.includes("image"),
                    )
                    .map((entry) => (
                      <option
                        key={`${entry.id}@${entry.version}`}
                        value={`${entry.id}@${entry.version}`}
                      >
                        {entry.id}@{entry.version}
                      </option>
                    ))}
                </NativeSelect>
              </Field>
            )}
            <Check
              checked={coordinator}
              onChange={(e) => {
                const selected = e.target.checked;
                setCoordinator(selected);
                if (selected)
                  setCore((previous) => ({
                    ...previous,
                    remove_default: previous.remove_default.filter(
                      (name) => !coordinatorDefaults.includes(name),
                    ),
                  }));
              }}
            >
              {t("useAsCoordinator")}
            </Check>
          </>
        ) : kind === "model" ? (
          <>
            <Hint>{t("modelHelp")}</Hint>
            <Field label={t("provider")}>
              <NativeSelect
                name="model_source"
                value={modelSource}
                onChange={(event) => {
                  setModelSource(event.target.value);
                  setModelName("");
                  setCustomModelName(null);
                  setOpenRouterWindow(null);
                  setPlanWindow(null);
                  setKeylessWindowRaw("128000");
                  setKeylessWindowAttempted(false);
                }}
              >
                <option value="openrouter">
                  OpenRouter · {t("providerCredentials")}
                </option>
                {selfHostedPlanConnections &&
                  data.access.kind === "subject" && (
                    <option value="chatgpt">
                      ChatGPT · {t("planConnections")}
                    </option>
                  )}
                <option value="keyless">
                  {t("openaiCompatible")} · Keyless
                </option>
              </NativeSelect>
            </Field>
            <div key={modelSource} className="grid min-w-0 gap-4">
              {modelSource === "openrouter" ? (
                <OpenRouterModelPicker
                  onNameChange={setModelName}
                  onContextWindowChange={setOpenRouterWindow}
                  tenant={
                    data.access.kind === "subject"
                      ? data.access.tenant
                      : undefined
                  }
                  subject={
                    data.access.kind === "subject"
                      ? data.access.subject
                      : undefined
                  }
                />
              ) : isPlanModelSource && data.access.kind === "subject" ? (
                <PlanModelPicker
                  tenant={data.access.tenant}
                  subject={data.access.subject}
                  onNameChange={setModelName}
                  onContextWindowChange={setPlanWindow}
                />
              ) : (
                <>
                  <Notice tone="warning">{t("keylessEndpointHelp")}</Notice>
                  <Field label={t("endpoint")}>
                    <Input
                      name="endpoint"
                      type="url"
                      required
                      placeholder="http://127.0.0.1:11434/v1"
                    />
                  </Field>
                  <Field label={t("modelId")}>
                    <Input
                      name="model_id"
                      required
                      onChange={(event) => setModelName(event.target.value)}
                    />
                  </Field>
                  <Field label={t("modelFamily")}>
                    <Input name="model_family" placeholder="qwen" />
                  </Field>
                  <Hint>{t("modelFamilyHelp")}</Hint>
                  <div className={pairClass}>
                    <Field label={t("contextWindow")}>
                      <Input
                        ref={keylessWindowRef}
                        name="context_window"
                        type="number"
                        min={1}
                        step={1}
                        required
                        aria-invalid={showKeylessWindowError || undefined}
                        value={keylessWindowRaw}
                        onChange={(event) =>
                          setKeylessWindowRaw(event.target.value)
                        }
                        onInvalid={() => setKeylessWindowAttempted(true)}
                      />
                    </Field>
                    <Field label={t("modelMaxOutputTokens")}>
                      <Input
                        name="provider_max_output_tokens"
                        type="number"
                        min={1}
                      />
                    </Field>
                  </div>
                  <Hint>{t("modelKeylessOutputHelp")}</Hint>
                  {showKeylessWindowError && (
                    <Alert>{keylessWindowError}</Alert>
                  )}
                  <input type="hidden" name="modalities" value='["text"]' />
                  <input type="hidden" name="cost" value="{}" />
                </>
              )}
              <CompactionThresholdField
                contextWindow={
                  modelSource === "openrouter"
                    ? openRouterWindow
                    : isPlanModelSource
                      ? planWindow
                      : keylessWindow
                }
              />
            </div>
          </>
        ) : kind === "embedding" ? (
          <>
            <Hint>{t("embeddingRegistryHelp")}</Hint>
            <Field label={t("provider")}>
              <NativeSelect
                name="embedding_provider"
                defaultValue="openrouter"
                onChange={(event) => {
                  if (event.target.value === "openai_compatible")
                    setEmbeddingImage(false);
                }}
              >
                <option value="openrouter">OpenRouter</option>
                <option value="openai_compatible">
                  {t("openaiCompatible")}
                </option>
              </NativeSelect>
            </Field>
            <Field label={t("endpoint")}>
              <Input
                name="endpoint"
                type="url"
                required
                defaultValue="https://openrouter.ai/api/v1"
              />
            </Field>
            <EmbeddingModelFields
              tenant={
                data.access.kind === "subject" ? data.access.tenant : undefined
              }
              modelLabel={t("modelId")}
              modelName="model_id"
              dimensionsName="dimensions"
              versionField={
                <Field label={t("embeddingModelVersion")}>
                  <Input name="model_version" required defaultValue="1.0.0" />
                </Field>
              }
              dimensionsLabel={t("embeddingDimensions")}
            />
            <Check
              name="embedding_image"
              checked={embeddingImage}
              onChange={(event) => setEmbeddingImage(event.target.checked)}
            >
              {ja ? "画像入力に対応" : "Accept image input"}
            </Check>
          </>
        ) : kind === "playbook" ? (
          <PlaybookAuthoringField violations={violations} />
        ) : (
          <EntityConfiguration kind={kind} data={data} />
        )}
      </div>
      {error && <Alert>{error}</Alert>}
      <Button className="justify-self-end" disabled={readingDocuments}>
        {t("register")}
      </Button>
    </form>
  );
}
export function AssignForm({
  task,
  discovery,
  data,
  submit,
}: {
  task: Task;
  discovery: Discovery;
  data: State;
  submit: Submit;
}) {
  const { t, locale } = useI18n();
  const ja = locale === "ja-JP";
  const [selected, setSelected] = useState("");
  const [memory, setMemory] = useState(false);
  const [grantPending, setGrantPending] = useState(false);
  const [grantBusy, setGrantBusy] = useState(false);
  const request = useRef<{ binding: string; id: string } | null>(null);
  const agentLabel = useAgentLabel(data, discovery);
  const agents = discovery.agents;
  const chosen = agents.find(
    (a) =>
      JSON.stringify([a.node_id, a.entity.id, a.entity.version]) === selected,
  );
  const scopedRemote =
    data.access.kind === "subject" && chosen && chosen.node_id !== data.node.id;
  const taskModel = useTaskModel(
    data,
    scopedRemote ? undefined : chosen?.entity,
  );
  const remoteModel = useRemoteTaskModel(
    task.id,
    chosen?.node_id,
    chosen?.entity,
    !!scopedRemote && needsTaskModel(chosen?.entity),
  );
  // A model-less receiving agent is inspected with the chosen Task Model, or
  // the receiver refuses it as task_model_required.
  const inspectionModel = JSON.stringify(remoteModel.payload);
  const inspection = useQuery({
    queryKey: ["remote-agent-inspection", task.id, selected, inspectionModel],
    enabled: !!scopedRemote && remoteModel.ready,
    staleTime: 0,
    retry: false,
    queryFn: () =>
      apiFetch<{ native_required: boolean; memory_available: boolean }>(
        `/api/tasks/${task.id}/remote-grants/inspect`,
        {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({
            node_id: chosen!.node_id,
            agent: { id: chosen!.entity.id, version: chosen!.entity.version },
            ...remoteModel.payload,
          }),
        },
      ),
  });
  const nativeRequired =
    !!scopedRemote && inspection.data?.native_required === true;
  const memoryAvailable =
    !!scopedRemote && inspection.data?.memory_available === true;
  const useMemory = nativeRequired || (memoryAvailable && memory);
  const inspectionBlocked =
    !!scopedRemote && (inspection.isPending || inspection.isError);
  return (
    <form
      className={formClass}
      onSubmit={(e) => {
        e.preventDefault();
        const d = new FormData(e.currentTarget);
        const a = agents.find(
          (agent) =>
            JSON.stringify([
              agent.node_id,
              agent.entity.id,
              agent.entity.version,
            ]) === (d.get("agent") ?? selected),
        );
        if (
          !a ||
          (!request.current &&
            (inspectionBlocked || !remoteModel.ready || !taskModel.ready))
        )
          return;
        setGrantBusy(true);
        void submit(async () => {
          if (data.access.kind !== "subject" || a.node_id === data.node.id) {
            return taskModel.run((fields) =>
              taskDelegate(task.id, {
                ...fields,
                node_id: a.node_id,
                agent: { id: a.entity.id, version: a.entity.version },
              }),
            );
          }
          const input = request.current
            ? JSON.parse(request.current.binding)
            : {
                node_id: a.node_id,
                agent: { id: a.entity.id, version: a.entity.version },
                ...remoteModel.payload,
                ttl_seconds: 3600,
                semantic: useMemory
                  ? {
                      mode: "required_home",
                      embedding: ref(String(d.get("embedding"))),
                      ...(nativeMemoryRequest(d)
                        ? { native: nativeMemoryRequest(d) }
                        : {}),
                    }
                  : { mode: "disabled" },
              };
          const binding = JSON.stringify(input);
          if (request.current?.binding !== binding)
            request.current = { binding, id: crypto.randomUUID() };
          const id = request.current.id;
          setGrantPending(true);
          try {
            await apiFetch(`/api/tasks/${task.id}/remote-grants`, {
              method: "POST",
              headers: { "content-type": "application/json" },
              body: JSON.stringify({ id, ...input }),
            });
            const result = await apiFetch(
              `/api/tasks/${task.id}/remote-grants/${id}/activate`,
              {
                method: "POST",
                headers: { "content-type": "application/json" },
                body: "{}",
              },
            );
            request.current = null;
            setGrantPending(false);
            return result;
          } catch (cause) {
            if (cause instanceof ApiError && cause.responseReceived) {
              request.current = null;
              setGrantPending(false);
            }
            throw taskModelError(cause, ja);
          }
        }).finally(() => setGrantBusy(false));
      }}
    >
      <fieldset
        disabled={grantPending || grantBusy}
        className="grid min-w-0 gap-4"
      >
        <Field label={t("agent")}>
          <NativeSelect
            name="agent"
            required
            value={selected}
            onChange={(e) => {
              setSelected(e.target.value);
              setMemory(false);
            }}
          >
            <option value="">{t("choose")}</option>
            {agents.map((a) => (
              <option
                value={JSON.stringify([
                  a.node_id,
                  a.entity.id,
                  a.entity.version,
                ])}
                key={`${a.node_id}/${a.entity.id}@${a.entity.version}`}
              >
                {agentLabel(a.node_id, a.entity)} ·{" "}
                <ReferenceName id={a.node_id} />
              </option>
            ))}
          </NativeSelect>
        </Field>
        {taskModel.fields}
        {remoteModel.fields}
        {taskModel.dialog}
        {scopedRemote && (
          <Group
            nested
            legend={
              ja ? "遠隔実行で参照する記憶" : "Memory for remote execution"
            }
          >
            <Check
              checked={useMemory}
              disabled={nativeRequired || !memoryAvailable || inspectionBlocked}
              onChange={(e) => setMemory(e.target.checked)}
            >
              {ja
                ? "各推論の前に Home の記憶を検索する"
                : "Require Home memory before each inference"}
            </Check>
            {inspection.isPending && (
              <Hint role="status">
                {ja
                  ? "実行先のメモリ要件を確認しています"
                  : "Checking memory requirements at the execution node"}
              </Hint>
            )}
            {inspection.isError && (
              <Alert>
                {ja
                  ? "実行先のメモリ要件を確認できませんでした"
                  : "Could not inspect memory requirements at the execution node"}
              </Alert>
            )}
            {useMemory && (
              <>
                <label className="grid gap-1.5 text-xs font-medium text-muted-foreground">
                  {ja ? "Home の embedding 定義" : "Home embedding definition"}
                  <NativeSelect name="embedding" required defaultValue="">
                    <option value="">{t("choose")}</option>
                    {data.registry
                      .filter((entry) => entry.kind === "embedding")
                      .map((entry) => (
                        <option
                          key={`${entry.id}@${entry.version}`}
                          value={`${entry.id}@${entry.version}`}
                        >
                          {entry.id}@{entry.version}
                        </option>
                      ))}
                  </NativeSelect>
                </label>
                <Hint>
                  {ja
                    ? "検索結果を選択した Agent のモデルへ開示します。予算や権限が不足すると実行は一時停止します。"
                    : "Retrieval results are disclosed to the selected agent's model. Execution pauses when authority or budget is insufficient."}
                </Hint>
                <HomeNativeMemoryFields
                  key={selected}
                  thread={task.thread_id}
                  entries={data.registry}
                  required={nativeRequired}
                />
              </>
            )}
          </Group>
        )}
      </fieldset>
      {grantPending && (
        <Notice role="status">
          {ja
            ? "同じ実行許可を再確認します。結果が確定するまで設定を変更できません。"
            : "Recheck the same execution grant. Its settings stay fixed until the outcome is confirmed."}
        </Notice>
      )}
      <Button
        className="justify-self-end"
        disabled={
          grantBusy ||
          (!grantPending &&
            (inspectionBlocked || !remoteModel.ready || !taskModel.ready))
        }
      >
        {grantPending
          ? ja
            ? "同じ実行許可を再試行"
            : "Retry the same execution grant"
          : t("delegate")}
      </Button>
    </form>
  );
}
export { ref as entityRef };
