import assert from "node:assert/strict";
import test from "node:test";
import {
  DEFAULT_FLOOR_STORAGE_BYTES,
  DEFAULT_START_STORAGE_BYTES,
  MIB,
  normalizeGoalJudgeResponse,
  parseGoalJudgeForm,
  parseTaskPodForm,
} from "../src/execution-settings-model.ts";

const defaultSnapshot = {
  task_pod: {
    capacity: {
      cpu_millis: 1000,
      memory_bytes: 2 * 1024 ** 3,
      storage_bytes: 20 * 1024 ** 3,
    },
    start_storage_bytes: DEFAULT_START_STORAGE_BYTES,
    floor_storage_bytes: DEFAULT_FLOOR_STORAGE_BYTES,
    adaptive_storage: true,
    cpu_source: "built_in",
    memory_source: "built_in",
    storage_source: "built_in",
    start_storage_source: "built_in",
    floor_storage_source: "built_in",
    adaptive_storage_source: "built_in",
  },
  task_pod_minimum: {},
  task_pod_maximum: {},
};

const emptyRaw = {
  cpu_millis: "",
  memory_bytes: "",
  storage_bytes: "",
  start_storage_bytes: "",
  floor_storage_bytes: "",
  adaptive_storage: "",
};

test("blank overrides preserve inheritance and small ceilings remain valid", () => {
  assert.deepEqual(parseTaskPodForm(emptyRaw, defaultSnapshot), {
    ok: true,
    taskPod: {},
  });

  // Lowering ceiling to 512 MiB without specifying start/floor clamps built-in values on the server.
  assert.deepEqual(
    parseTaskPodForm({ ...emptyRaw, storage_bytes: "512" }, defaultSnapshot),
    {
      ok: true,
      taskPod: { storage_bytes: 512 * MIB },
    },
  );
});

test("storage hierarchy and invalid numbers are rejected before submission", () => {
  assert.deepEqual(
    parseTaskPodForm(
      { ...emptyRaw, start_storage_bytes: "0" },
      defaultSnapshot,
    ),
    { ok: false, error: "taskPodInvalidSize" },
  );

  assert.deepEqual(
    parseTaskPodForm(
      {
        ...emptyRaw,
        storage_bytes: "4096",
        start_storage_bytes: "5120",
      },
      defaultSnapshot,
    ),
    { ok: false, error: "taskPodInvalidStorageHierarchy" },
  );

  assert.deepEqual(
    parseTaskPodForm(
      {
        ...emptyRaw,
        start_storage_bytes: "1024",
        floor_storage_bytes: "2048",
      },
      defaultSnapshot,
    ),
    { ok: false, error: "taskPodInvalidStorageHierarchy" },
  );

  // Deployment-fixed start_storage_bytes blocks lowering storage_bytes below it unless overridden.
  const deploymentStart = {
    ...defaultSnapshot,
    task_pod: {
      ...defaultSnapshot.task_pod,
      start_storage_bytes: 4 * 1024 ** 3,
      start_storage_source: "deployment",
    },
  };
  assert.deepEqual(
    parseTaskPodForm({ ...emptyRaw, storage_bytes: "2048" }, deploymentStart),
    { ok: false, error: "taskPodInvalidStorageHierarchy" },
  );
  assert.deepEqual(
    parseTaskPodForm(
      {
        ...emptyRaw,
        storage_bytes: "2048",
        start_storage_bytes: "2048",
      },
      deploymentStart,
    ),
    {
      ok: true,
      taskPod: {
        storage_bytes: 2048 * MIB,
        start_storage_bytes: 2048 * MIB,
      },
    },
  );
});

test("Deployment bounds disallow Tenant enable when disabled and enforce numeric bounds", () => {
  const deploymentDisabled = {
    ...defaultSnapshot,
    task_pod: {
      ...defaultSnapshot.task_pod,
      adaptive_storage: false,
      adaptive_storage_source: "deployment",
    },
    task_pod_minimum: { floor_storage_bytes: 512 * MIB },
    task_pod_maximum: {
      adaptive_storage: false,
      start_storage_bytes: 4 * 1024 ** 3,
    },
  };

  assert.deepEqual(
    parseTaskPodForm(
      { ...emptyRaw, adaptive_storage: "true" },
      deploymentDisabled,
    ),
    { ok: false, error: "taskPodAdaptiveDisabledByDeployment" },
  );

  assert.deepEqual(
    parseTaskPodForm(
      { ...emptyRaw, floor_storage_bytes: "256" },
      deploymentDisabled,
    ),
    { ok: false, error: "taskPodOutOfDeploymentBounds" },
  );

  assert.deepEqual(
    parseTaskPodForm(
      { ...emptyRaw, start_storage_bytes: "5120" },
      deploymentDisabled,
    ),
    { ok: false, error: "taskPodOutOfDeploymentBounds" },
  );

  assert.deepEqual(
    parseTaskPodForm(
      {
        ...emptyRaw,
        storage_bytes: "8192",
        start_storage_bytes: "3072",
        floor_storage_bytes: "1024",
      },
      deploymentDisabled,
    ),
    {
      ok: true,
      taskPod: {
        storage_bytes: 8192 * MIB,
        start_storage_bytes: 3072 * MIB,
        floor_storage_bytes: 1024 * MIB,
      },
    },
  );

  const deploymentRequired = {
    ...defaultSnapshot,
    task_pod_minimum: { adaptive_storage: true },
  };
  assert.deepEqual(
    parseTaskPodForm(
      { ...emptyRaw, adaptive_storage: "false" },
      deploymentRequired,
    ),
    { ok: false, error: "taskPodAdaptiveRequiredByDeployment" },
  );
});

test("normalizeGoalJudgeResponse reads both legacy single model and ordered models", () => {
  assert.deepEqual(normalizeGoalJudgeResponse(undefined), {
    models: [],
    require_distinct_judge_family: false,
  });

  assert.deepEqual(
    normalizeGoalJudgeResponse({
      model: { id: "judge-a", version: "1.0.0" },
    }),
    {
      models: [{ id: "judge-a", version: "1.0.0" }],
      require_distinct_judge_family: false,
    },
  );

  assert.deepEqual(
    normalizeGoalJudgeResponse({
      model: { id: "judge-a", version: "1.0.0" },
      goal_judge_models: [
        { id: "judge-a", version: "1.0.0" },
        { id: "judge-b", version: "2.0.0" },
      ],
      require_distinct_judge_family: true,
    }),
    {
      models: [
        { id: "judge-a", version: "1.0.0" },
        { id: "judge-b", version: "2.0.0" },
      ],
      require_distinct_judge_family: true,
    },
  );
});

test("parseGoalJudgeForm trims, validates up to 3 unique models, and handles clearing", () => {
  assert.deepEqual(parseGoalJudgeForm([{ id: " ", version: "" }], true), {
    ok: true,
    payload: {
      model: null,
      goal_judge_models: [],
      require_distinct_judge_family: true,
    },
  });

  assert.deepEqual(
    parseGoalJudgeForm([{ id: "judge-a", version: "" }], false),
    { ok: false, error: "goalJudgeIncompleteEntry" },
  );

  assert.deepEqual(
    parseGoalJudgeForm(
      [
        { id: "judge-a", version: "1.0.0" },
        { id: " judge-a ", version: " 1.0.0 " },
      ],
      false,
    ),
    { ok: false, error: "goalJudgeDuplicateModel" },
  );

  assert.deepEqual(
    parseGoalJudgeForm(
      [
        { id: "judge-1", version: "1" },
        { id: "judge-2", version: "1" },
        { id: "judge-3", version: "1" },
        { id: "judge-4", version: "1" },
      ],
      true,
    ),
    { ok: false, error: "goalJudgeTooManyModels" },
  );

  assert.deepEqual(
    parseGoalJudgeForm(
      [
        { id: " judge-1 ", version: " 1.0.0 " },
        { id: "", version: "" },
        { id: "judge-2", version: "2.0.0" },
      ],
      true,
    ),
    {
      ok: true,
      payload: {
        model: { id: "judge-1", version: "1.0.0" },
        goal_judge_models: [
          { id: "judge-1", version: "1.0.0" },
          { id: "judge-2", version: "2.0.0" },
        ],
        require_distinct_judge_family: true,
      },
    },
  );
});
