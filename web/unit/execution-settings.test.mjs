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

test("Judgment limits preserve distinct Task and queue scopes within the Tenant ceiling", async () => {
  const { judgmentSettings } = await import(
    "../src/execution-settings-model.ts"
  );
  const id = "12345678-1234-4321-abcd-123456789012";
  const form = new FormData();
  for (const [key, value] of Object.entries({
    defaults_dispatches: 40,
    defaults_active_seconds: 900,
    ceilings_dispatches: 45,
    ceilings_active_seconds: 900,
  }))
    form.set(key, String(value));
  for (const queue of ["", "review"]) {
    form.append("scope_task", id);
    form.append("scope_queue", queue);
    form.append("scope_dispatches", queue ? "45" : "24");
    form.append("scope_active_seconds", "600");
  }
  const result = judgmentSettings(form);
  assert.equal(result.tasks[id].dispatches, 24);
  assert.equal(result.queues[id].review.dispatches, 45);
  form.set("ceilings_dispatches", "44");
  assert.equal(judgmentSettings(form), null);
  form.set("ceilings_dispatches", "45");
  form.set("defaults_active_seconds", "0");
  assert.equal(judgmentSettings(form), null);
});

test("judgment details distinguish incomplete verification and display only approved fields", async () => {
  const { bundleForTest } = await import("./bundle-for-test.mjs");
  const { fileURLToPath } = await import("node:url");
  const { render } = await bundleForTest(import.meta.url, {
    jsx: "automatic",
    stdin: {
      loader: "tsx",
      resolveDir: fileURLToPath(new URL(".", import.meta.url)),
      contents: `
        import { renderToStaticMarkup } from "react-dom/server";
        import { LocaleContext } from "../src/ui";
        import { JudgmentDetails } from "../src/judgment-activity";
        export function render(activity) {
          return renderToStaticMarkup(
            <LocaleContext.Provider value="en-US">
              <JudgmentDetails activity={activity}/>
            </LocaleContext.Provider>
          );
        }
      `,
    },
  });
  const activity = {
    dispatches: 2,
    active_ms: 1250,
    costs: [17, null],
    tools: [
      {
        turn: 0,
        operation: "journal_read",
        source_run: "visible-run",
        result: "fixture-body",
      },
      { turn: 1, operation: "refused", denied: true },
    ],
  };
  assert.equal(render(undefined), "");
  const held = render({ ...activity, incomplete: true });
  assert.match(held, /Verification incomplete/);
  assert.doesNotMatch(held, /fixture-body|not_yet/);
  const judged = render({
    ...activity,
    judgment: {
      verdict: "not_yet",
      reason: "Repeat the referenced test suite.",
    },
  });
  assert.match(judged, /17 \/ —/);
  assert.match(judged, /journal_read visible-run/);
  assert.match(judged, /Denied/);
  assert.match(judged, /not_yet/);
  assert.match(judged, /Repeat the referenced test suite/);
  assert.doesNotMatch(judged, /fixture-body|Verification incomplete/);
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
