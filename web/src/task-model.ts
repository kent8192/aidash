import { registryCreate } from "./generated/aidash";
import type { CatalogModel, EntityRef, Entry } from "./generated/models";
import { apiFetch } from "./transport";

export const efforts = ["low", "medium", "high", "xhigh", "max"] as const;
export type Effort = (typeof efforts)[number];
export type TaskModel = { model: EntityRef; reasoning_effort?: Effort };
export type TaskModelFields = { task_model?: TaskModel };
export type ModelChoice = {
  catalog?: CatalogModel;
  entry?: EntityRef;
  effort?: Effort;
  registrationKey: string;
};

export function allowedEfforts(
  model?: Partial<Pick<CatalogModel, "supported_parameters" | "reasoning">>,
) {
  if (!model?.supported_parameters?.includes("reasoning_effort")) return [];
  // Without a supported-effort list there is no selector: admission refuses
  // any explicit effort the catalog does not list. A catalog that allows
  // every level already arrives as the full list.
  const supported = model.reasoning?.supported_efforts;
  if (!supported) return [];
  return efforts.filter((e) => supported.includes(e));
}

export function defaultEffort(levels: Effort[], preferred: unknown) {
  return (
    levels.find((e) => e === preferred) ??
    levels.find((e) => e === "medium") ??
    levels[0]
  );
}

export function perMillion(price?: string) {
  if (!price?.trim()) return null;
  const value = Number(price);
  return Number.isFinite(value) && value >= 0 ? value * 1_000_000 : null;
}

export const AUTOMATIC_COMPACTION_LIMIT = 400_000;

export type CompactionThresholdMode = "auto" | "maximum" | "custom";
export type CompactionThreshold = "maximum" | number;

/** Parse a strictly positive safe integer string (no decimals, signs or trailing junk). */
export function parsePositiveInt(raw: string): number | null {
  const trimmed = raw.trim();
  if (!/^\d+$/.test(trimmed)) return null;
  const value = Number(trimmed);
  return Number.isSafeInteger(value) && value >= 1 ? value : null;
}

export function contextWindowValidation(
  raw: string,
  maxContextWindow: number | null,
): { value: number | null; error: "invalid" | "exceeds_max" | null } {
  const value = parsePositiveInt(raw);
  if (value === null) return { value: null, error: "invalid" };
  if (maxContextWindow !== null && value > maxContextWindow) {
    return { value, error: "exceeds_max" };
  }
  return { value, error: null };
}

export function compactionThresholdValidation(
  mode: CompactionThresholdMode,
  customRaw: string,
  contextWindow: number | null,
): {
  value?: CompactionThreshold;
  error: "invalid" | "exceeds_window" | null;
} {
  if (mode === "auto") return { value: undefined, error: null };
  if (mode === "maximum") return { value: "maximum", error: null };
  const value = parsePositiveInt(customRaw);
  if (value === null) return { error: "invalid" };
  if (contextWindow !== null && value > contextWindow) {
    return { error: "exceeds_window" };
  }
  return { value, error: null };
}

export function resolvedCompactionThreshold(
  mode: CompactionThresholdMode,
  customRaw: string,
  contextWindow: number | null,
): number | null {
  if (mode === "auto") {
    return contextWindow === null
      ? null
      : Math.min(AUTOMATIC_COMPACTION_LIMIT, contextWindow);
  }
  if (mode === "maximum") return contextWindow;
  const validation = compactionThresholdValidation(
    mode,
    customRaw,
    contextWindow,
  );
  return typeof validation.value === "number" ? validation.value : null;
}

export function modelDefinitionConfig(
  source: string,
  model: {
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
  },
  wireApi = "",
  cacheMode = "",
) {
  const { model_family, ...rest } = model;
  const trimmedFamily = model_family?.trim();
  return {
    ...rest,
    ...(source === "keyless" && trimmedFamily
      ? { model_family: trimmedFamily }
      : {}),
    // A Keyless endpoint gets only Chat Completions fields.
    provider: source === "keyless" ? "openai_compatible" : source,
    ...(source === "chatgpt"
      ? {
          plan_connection: "chatgpt",
          streaming: true,
        }
      : {}),
    ...(source === "openrouter"
      ? {
          provider_credential: "openrouter",
          // Empty is the server default. An explicit choice is stored even
          // when it equals today's default, so a new default cannot change it.
          ...(wireApi ? { wire_api: wireApi } : {}),
          ...(cacheMode ? { cache_mode: cacheMode } : {}),
        }
      : {}),
  };
}
export async function resolveChoice(choice: ModelChoice): Promise<TaskModel> {
  let ref = choice.entry;
  if (!ref) {
    const m = choice.catalog!;
    const created = await registryCreate(
      {
        kind: "model",
        id: "",
        version: "1.0.0",
        name: { en: m.name },
        description: { en: m.id },
        config: modelDefinitionConfig("openrouter", {
          model_id: m.id,
          endpoint: "https://openrouter.ai/api/v1",
          reasoning_effort: choice.effort ?? null,
          context_window: m.context_length,
          provider_max_output_tokens:
            m.top_provider?.max_completion_tokens ?? 0,
          modalities: m.architecture.input_modalities,
          media_routes: [],
          cost: {
            input_per_million: perMillion(m.pricing.prompt),
            output_per_million: perMillion(m.pricing.completion),
            currency: "USD",
          },
        }),
        tags: [],
        languages: [],
        capabilities: [],
        schema: {},
      },
      { headers: { "Idempotency-Key": choice.registrationKey } },
    );
    ref = { id: created.id, version: created.version };
  }
  return {
    model: { id: ref.id, version: ref.version },
    reasoning_effort: choice.effort,
  };
}

export function needsTaskModel(agent?: Pick<Entry, "kind" | "config">) {
  return agent?.kind === "agent" && agent.config?.model == null;
}

// Adapter for the receiver's discovery-scoped model list. Replace with the generated client.
type RemoteModel = {
  model: EntityRef;
  name: Entry["name"];
  openrouter_model_id: string;
  pricing?: CatalogModel["pricing"] | null;
  reasoning_effort?: Effort;
};
export function receivingModels(
  task: string,
  node_id: string,
  agent: EntityRef,
) {
  return apiFetch<RemoteModel[]>(
    `/api/tasks/${encodeURIComponent(task)}/remote-grants/models`,
    {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        node_id,
        agent: { id: agent.id, version: agent.version },
      }),
    },
  );
}
