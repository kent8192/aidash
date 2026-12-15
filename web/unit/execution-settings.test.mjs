import assert from "node:assert/strict";
import test from "node:test";
import {
  DEFAULT_FLOOR_STORAGE_BYTES,
  DEFAULT_START_STORAGE_BYTES,
  MIB,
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
