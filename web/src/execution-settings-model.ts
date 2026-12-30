export const MIB = 1 << 20;
export const DEFAULT_START_STORAGE_BYTES = 2 * 1024 ** 3;
export const DEFAULT_FLOOR_STORAGE_BYTES = 1 * 1024 ** 3;

export type PodCapacitySource = "built_in" | "deployment" | "tenant";

export type TaskPodNumericField =
  | "cpu_millis"
  | "memory_bytes"
  | "storage_bytes"
  | "start_storage_bytes"
  | "floor_storage_bytes";

export interface TaskPodOverrideValues {
  cpu_millis?: number | null;
  memory_bytes?: number | null;
  storage_bytes?: number | null;
  start_storage_bytes?: number | null;
  floor_storage_bytes?: number | null;
  adaptive_storage?: boolean | null;
}

export interface TaskPodStateSnapshot {
  task_pod: {
    capacity: {
      cpu_millis: number;
      memory_bytes: number;
      storage_bytes: number;
    };
    start_storage_bytes: number;
    floor_storage_bytes: number;
    adaptive_storage: boolean;
    cpu_source: PodCapacitySource;
    memory_source: PodCapacitySource;
    storage_source: PodCapacitySource;
    start_storage_source: PodCapacitySource;
    floor_storage_source: PodCapacitySource;
    adaptive_storage_source: PodCapacitySource;
  };
  task_pod_minimum?: TaskPodOverrideValues | null;
  task_pod_maximum?: TaskPodOverrideValues | null;
}

export type TaskPodProblem =
  | "taskPodInvalidSize"
  | "taskPodOutOfDeploymentBounds"
  | "taskPodInvalidStorageHierarchy"
  | "taskPodAdaptiveDisabledByDeployment"
  | "taskPodAdaptiveRequiredByDeployment";

export const TASK_POD_RESOURCE_FIELDS: readonly {
  field: TaskPodNumericField;
  source:
    | "cpu_source"
    | "memory_source"
    | "storage_source"
    | "start_storage_source"
    | "floor_storage_source";
  unit: number;
  label: string;
}[] = [
  { field: "cpu_millis", source: "cpu_source", unit: 1, label: "taskPodCpu" },
  {
    field: "memory_bytes",
    source: "memory_source",
    unit: MIB,
    label: "taskPodMemory",
  },
  {
    field: "storage_bytes",
    source: "storage_source",
    unit: MIB,
    label: "taskPodStorage",
  },
  {
    field: "start_storage_bytes",
    source: "start_storage_source",
    unit: MIB,
    label: "taskPodStartStorage",
  },
  {
    field: "floor_storage_bytes",
    source: "floor_storage_source",
    unit: MIB,
    label: "taskPodFloorStorage",
  },
];

export type TaskPodRawInput = Record<TaskPodNumericField, string> & {
  adaptive_storage: string;
};

export type TaskPodParseResult =
  | { ok: true; taskPod: TaskPodOverrideValues }
  | { ok: false; error: TaskPodProblem };

export function effectiveTaskPodField(
  taskPod: TaskPodStateSnapshot["task_pod"],
  field: TaskPodNumericField,
): number {
  switch (field) {
    case "cpu_millis":
      return taskPod.capacity.cpu_millis;
    case "memory_bytes":
      return taskPod.capacity.memory_bytes;
    case "storage_bytes":
      return taskPod.capacity.storage_bytes;
    case "start_storage_bytes":
      return taskPod.start_storage_bytes;
    case "floor_storage_bytes":
      return taskPod.floor_storage_bytes;
  }
}

export function parseTaskPodForm(
  raw: TaskPodRawInput,
  current: TaskPodStateSnapshot,
): TaskPodParseResult {
  const minimum = current.task_pod_minimum ?? {};
  const maximum = current.task_pod_maximum ?? {};
  const taskPod: TaskPodOverrideValues = {};

  for (const { field, unit } of TASK_POD_RESOURCE_FIELDS) {
    const trimmed = (raw[field] ?? "").trim();
    if (!trimmed) continue;
    const numeric = Number(trimmed);
    const scaled = Math.round(numeric * unit);
    if (
      !Number.isFinite(numeric) ||
      numeric <= 0 ||
      !Number.isSafeInteger(scaled) ||
      scaled <= 0
    ) {
      return { ok: false, error: "taskPodInvalidSize" };
    }
    const min = minimum[field];
    const max = maximum[field];
    if ((min != null && scaled < min) || (max != null && scaled > max)) {
      return { ok: false, error: "taskPodOutOfDeploymentBounds" };
    }
    taskPod[field] = scaled;
  }

  const adaptive = (raw.adaptive_storage ?? "").trim();
  if (adaptive === "true") {
    if (maximum.adaptive_storage === false) {
      return { ok: false, error: "taskPodAdaptiveDisabledByDeployment" };
    }
    taskPod.adaptive_storage = true;
  } else if (adaptive === "false") {
    if (minimum.adaptive_storage === true) {
      return { ok: false, error: "taskPodAdaptiveRequiredByDeployment" };
    }
    taskPod.adaptive_storage = false;
  } else if (adaptive !== "") {
    return { ok: false, error: "taskPodInvalidSize" };
  }

  const ceiling =
    taskPod.storage_bytes ?? current.task_pod.capacity.storage_bytes;
  const start =
    taskPod.start_storage_bytes ??
    (current.task_pod.start_storage_source === "deployment"
      ? current.task_pod.start_storage_bytes
      : Math.min(DEFAULT_START_STORAGE_BYTES, ceiling));
  const floor =
    taskPod.floor_storage_bytes ??
    (current.task_pod.floor_storage_source === "deployment"
      ? current.task_pod.floor_storage_bytes
      : Math.min(DEFAULT_FLOOR_STORAGE_BYTES, start));

  if (floor <= 0 || floor > start || start > ceiling) {
    return { ok: false, error: "taskPodInvalidStorageHierarchy" };
  }

  return { ok: true, taskPod };
}

import type { JudgmentLimits, JudgmentSettings } from "./generated/models";

export function judgmentSettings(form: FormData): JudgmentSettings | null {
  const limits = (prefix: string, index = 0): JudgmentLimits => ({
    dispatches: Number(form.getAll(prefix + "_dispatches")[index]),
    active_seconds: Number(form.getAll(prefix + "_active_seconds")[index]),
  });
  const defaults = limits("defaults");
  const ceilings = limits("ceilings");
  const valid = (value: JudgmentLimits) =>
    [value.dispatches, value.active_seconds].every(
      (n) => Number.isSafeInteger(n) && n > 0 && n <= 4294967295,
    ) &&
    value.dispatches <= ceilings.dispatches &&
    value.active_seconds <= ceilings.active_seconds;
  if (!valid(defaults) || !valid(ceilings)) return null;
  const tasks: Record<string, JudgmentLimits> = {};
  const queues: Record<string, Record<string, JudgmentLimits>> = {};
  const names = form.getAll("scope_queue");
  for (const [index, task] of form.getAll("scope_task").entries()) {
    const id = String(task).trim().toLowerCase();
    const name = String(names[index] ?? "").trim();
    const value = limits("scope", index);
    if (!/^[\da-f]{8}-(?:[\da-f]{4}-){3}[\da-f]{12}$/.test(id) || !valid(value))
      return null;
    if (name) {
      if (Object.hasOwn(queues[id] ?? {}, name)) return null;
      queues[id] = { ...queues[id], [name]: value };
    } else {
      if (tasks[id]) return null;
      tasks[id] = value;
    }
  }
  return { defaults, ceilings, tasks, queues };
}

export const MAX_GOAL_JUDGE_MODELS = 3;

export interface GoalJudgeModelEntry {
  id: string;
  version: string;
}

export interface GoalJudgeSettingsValue {
  model: GoalJudgeModelEntry | null;
  goal_judge_models: GoalJudgeModelEntry[];
  require_distinct_judge_family: boolean;
}

export type GoalJudgeProblem =
  | "goalJudgeIncompleteEntry"
  | "goalJudgeTooManyModels"
  | "goalJudgeDuplicateModel";

export type GoalJudgeParseResult =
  | { ok: true; payload: GoalJudgeSettingsValue }
  | { ok: false; error: GoalJudgeProblem };

export function normalizeGoalJudgeResponse(
  data?: {
    model?: GoalJudgeModelEntry | null;
    goal_judge_models?: GoalJudgeModelEntry[];
    require_distinct_judge_family?: boolean;
  } | null,
): {
  models: GoalJudgeModelEntry[];
  require_distinct_judge_family: boolean;
} {
  const rawModels =
    data?.goal_judge_models && data.goal_judge_models.length > 0
      ? data.goal_judge_models
      : data?.model
        ? [data.model]
        : [];
  return {
    models: rawModels.map((entry) => ({
      id: entry.id,
      version: entry.version,
    })),
    require_distinct_judge_family: Boolean(data?.require_distinct_judge_family),
  };
}

export function parseGoalJudgeForm(
  entries: readonly GoalJudgeModelEntry[],
  requireDistinctJudgeFamily: boolean,
): GoalJudgeParseResult {
  const models: GoalJudgeModelEntry[] = [];
  const seen = new Set<string>();
  for (const entry of entries) {
    const id = entry.id.trim();
    const version = entry.version.trim();
    if (!id && !version) continue;
    if (!id || !version) {
      return { ok: false, error: "goalJudgeIncompleteEntry" };
    }
    const key = `${id}\0${version}`;
    if (seen.has(key)) {
      return { ok: false, error: "goalJudgeDuplicateModel" };
    }
    seen.add(key);
    models.push({ id, version });
  }
  if (models.length > MAX_GOAL_JUDGE_MODELS) {
    return { ok: false, error: "goalJudgeTooManyModels" };
  }
  return {
    ok: true,
    payload: {
      model: models[0] ?? null,
      goal_judge_models: models,
      require_distinct_judge_family: requireDistinctJudgeFamily,
    },
  };
}
