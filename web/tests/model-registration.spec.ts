import { expect, test, type Page } from "@playwright/test";
import { installBearerDashboard } from "./auth-fixture";
import { setup as collaborationSetup } from "./collaboration-fixture";
import {
  routeRegistryVersions,
  routeTenantActions,
  tenantSubject,
} from "./registry-fixture";

const openRouterCatalog = [
  {
    id: "vendor/large-model",
    name: "Large Chat",
    context_length: 872000,
    top_provider: { max_completion_tokens: 128000 },
    pricing: { prompt: "0.000001", completion: "0.000003" },
    architecture: {
      input_modalities: ["text"],
      output_modalities: ["text"],
    },
    supported_parameters: ["tools"],
  },
  {
    id: "vendor/small-model",
    name: "Small Chat",
    context_length: 8192,
    top_provider: { max_completion_tokens: 4096 },
    pricing: { prompt: "0", completion: "0" },
    architecture: {
      input_modalities: ["text"],
      output_modalities: ["text"],
    },
    supported_parameters: ["tools"],
  },
];

const chatGptModels = [
  {
    slug: "gpt-bounded",
    display_name: "GPT Bounded",
    context_window: 272000,
    max_context_window: 872000,
    max_output_tokens: 128000,
    defaulted: false,
  },
  {
    slug: "gpt-unknown-max",
    display_name: "GPT Unknown Max",
    context_window: 272000,
    max_output_tokens: 64000,
    defaulted: false,
  },
];

async function setupModelRegistration(page: Page) {
  const errors: string[] = [];
  const submittedConfigs: Record<string, unknown>[] = [];
  page.on("pageerror", (error) => errors.push(error.message));
  await installBearerDashboard(page, "fixture-token", {
    tenant: tenantSubject.tenant,
    name: tenantSubject.subject,
  });
  await page.addInitScript(() => {
    localStorage.setItem("aidash-locale", "en-US");
  });
  await page.route("**/api/**", async (route) => {
    const path = new URL(route.request().url()).pathname;
    if (path === "/api/events/stream") {
      await route.abort();
    } else if (path === "/api/providers/openrouter/models") {
      await route.fulfill({
        json: {
          stale: false,
          fetched_at: "2026-12-13T00:00:00Z",
          models: openRouterCatalog,
        },
      });
    } else if (path === "/api/tenants/acme/data-protection") {
      const policy = {
        level: "no_training",
        forbid_plan_connections: false,
        forbid_keyless_endpoints: false,
      };
      await route.fulfill({
        json: {
          policy,
          effective: policy,
          deployment_floor: "no_restriction",
        },
      });
    } else if (path === "/api/tenants/acme/plan-connections/chatgpt") {
      await route.fulfill({
        json: {
          enabled: true,
          connection: {
            id: "personal-plan",
            revision: 1,
            state: "active",
            refresh_expires_at: "2027-01-01T00:00:00Z",
          },
        },
      });
    } else if (path === "/api/tenants/acme/plan-connections/chatgpt/models") {
      await route.fulfill({ json: { models: chatGptModels } });
    } else if (path === "/api/session") {
      await route.fulfill({
        json: { access: tenantSubject, node_id: "aidash://test" },
      });
    } else if (path === "/api/state") {
      await route.fulfill({
        json: {
          access: tenantSubject,
          deployment: {
            id: "aidash://test",
            endpoint: "http://localhost",
            protocol_version: "0.1",
            key: null,
          },
          registry: [],
          threads: [],
          tasks: [],
          artifacts: [],
          events: [],
          runs: [],
          conversations: [],
          next_cursors: {
            threads: null,
            tasks: null,
            runs: null,
            artifacts: null,
            human_requests: null,
            conversations: null,
          },
          human_requests: [],
          installations: [],
        },
      });
    } else if (path === "/api/discover") {
      await route.fulfill({ json: { agents: [], errors: [] } });
    } else if (
      path === "/api/registry" &&
      route.request().method() === "POST"
    ) {
      const body = route.request().postDataJSON();
      submittedConfigs.push(body.config as Record<string, unknown>);
      await route.fulfill({ json: body });
    } else {
      await route.fulfill({ json: [] });
    }
  });
  await routeTenantActions(page, ["registry.create"], {
    deployment: "aidash://test",
  });
  await routeRegistryVersions(page, () => []);
  await page.goto("/registry");
  await page
    .getByRole("button", { name: "Register entity", exact: true })
    .click();
  // The model ID picker is a popover with the dialog role; name the modal itself.
  const dialog = page
    .getByRole("dialog")
    .filter({ has: page.getByLabel("Entity type", { exact: true }) });
  await dialog.getByLabel("Entity type", { exact: true }).selectOption("model");
  return { dialog, errors, submittedConfigs };
}

test("ChatGPT Plan registration offers default, provider maximum and custom windows and pins only the selected window", async ({
  page,
}) => {
  const { dialog, errors, submittedConfigs } =
    await setupModelRegistration(page);
  await dialog.getByLabel("Provider", { exact: true }).selectOption("chatgpt");
  await dialog
    .getByLabel("Provider model ID", { exact: true })
    .selectOption("gpt-bounded");

  await expect(dialog.getByText(/maximum.*unknown/i)).toHaveCount(0);
  const windowPreset = dialog.getByLabel("Window preset", { exact: true });
  await expect(windowPreset).toHaveValue("default");
  await expect(
    await windowPreset
      .locator("option")
      .evaluateAll((opts) => opts.map((o) => (o as HTMLOptionElement).value)),
  ).toEqual(["default", "maximum", "custom"]);

  const resolvedThreshold = dialog
    .getByRole("status")
    .filter({ hasText: "Resolved compaction threshold:" });
  const contextWindow = dialog.getByLabel("Context window", { exact: true });
  const maxOutput = dialog.getByLabel("Maximum output tokens", { exact: true });
  await expect(contextWindow).toHaveValue("272000");
  await expect(contextWindow).toHaveAttribute("readonly", "");
  await expect(maxOutput).toHaveValue("128000");
  await expect(maxOutput).toHaveAttribute("readonly", "");
  await expect(resolvedThreshold).toContainText("272,000");

  // Switch to Provider maximum (872,000): Auto resolves to 400,000 and omits compaction_threshold.
  await windowPreset.selectOption("maximum");
  await expect(contextWindow).toHaveValue("872000");
  await expect(contextWindow).toHaveAttribute("readonly", "");
  await expect(resolvedThreshold).toContainText("400,000");

  await dialog.getByLabel("Description", { exact: true }).fill("Bounded plan");
  await dialog
    .getByRole("button", { name: "Register entity", exact: true })
    .click();

  await expect(dialog).not.toBeVisible();
  expect(submittedConfigs).toHaveLength(1);
  expect(submittedConfigs[0]).toMatchObject({
    provider: "chatgpt",
    plan_connection: "chatgpt",
    model_id: "gpt-bounded",
    context_window: 872000,
    provider_max_output_tokens: 128000,
  });
  expect(submittedConfigs[0]).not.toHaveProperty("compaction_threshold");
  expect(submittedConfigs[0]).not.toHaveProperty("max_context_window");
  expect(errors).toEqual([]);
});

test("ChatGPT Plan custom window rejects values above reported max_context_window and accepts valid custom values", async ({
  page,
}) => {
  const { dialog, errors, submittedConfigs } =
    await setupModelRegistration(page);
  await dialog.getByLabel("Provider", { exact: true }).selectOption("chatgpt");
  await dialog
    .getByLabel("Provider model ID", { exact: true })
    .selectOption("gpt-bounded");
  await dialog.getByLabel("Description", { exact: true }).fill("Custom window");

  await dialog
    .getByLabel("Window preset", { exact: true })
    .selectOption("custom");
  const contextWindow = dialog.getByLabel("Context window", { exact: true });
  await expect(contextWindow).not.toHaveAttribute("readonly", "");
  await contextWindow.fill("872001");
  await expect(dialog.getByRole("alert")).toContainText("872,000");

  await dialog
    .getByRole("button", { name: "Register entity", exact: true })
    .click();
  expect(submittedConfigs).toHaveLength(0);

  await contextWindow.fill("400000");
  await expect(dialog.getByRole("alert")).toHaveCount(0);
  await dialog
    .getByRole("button", { name: "Register entity", exact: true })
    .click();

  await expect(dialog).not.toBeVisible();
  expect(submittedConfigs).toHaveLength(1);
  expect(submittedConfigs[0]).toMatchObject({
    model_id: "gpt-bounded",
    context_window: 400000,
  });
  expect(errors).toEqual([]);
});

test("ChatGPT Plan model without max_context_window warns, omits maximum preset, allows manual entry and omits max_context_window on submit", async ({
  page,
}) => {
  const { dialog, errors, submittedConfigs } =
    await setupModelRegistration(page);
  await dialog.getByLabel("Provider", { exact: true }).selectOption("chatgpt");
  await dialog
    .getByLabel("Provider model ID", { exact: true })
    .selectOption("gpt-unknown-max");

  await expect(
    dialog.getByText(/maximum context window is unknown/i),
  ).toBeVisible();
  const windowPreset = dialog.getByLabel("Window preset", { exact: true });
  await expect(
    await windowPreset
      .locator("option")
      .evaluateAll((opts) => opts.map((o) => (o as HTMLOptionElement).value)),
  ).toEqual(["default", "custom"]);

  await windowPreset.selectOption("custom");
  await dialog.getByLabel("Context window", { exact: true }).fill("512000");
  await dialog
    .getByLabel("Compaction threshold", { exact: true })
    .selectOption("maximum");
  await expect(
    dialog
      .getByRole("status")
      .filter({ hasText: "Resolved compaction threshold:" }),
  ).toContainText("512,000");

  await dialog
    .getByLabel("Description", { exact: true })
    .fill("Unknown max plan");
  await dialog
    .getByRole("button", { name: "Register entity", exact: true })
    .click();

  await expect(dialog).not.toBeVisible();
  expect(submittedConfigs).toHaveLength(1);
  expect(submittedConfigs[0]).toMatchObject({
    provider: "chatgpt",
    plan_connection: "chatgpt",
    model_id: "gpt-unknown-max",
    context_window: 512000,
    compaction_threshold: "maximum",
    provider_max_output_tokens: 64000,
  });
  expect(submittedConfigs[0]).not.toHaveProperty("max_context_window");
  expect(errors).toEqual([]);
});

test("ChatGPT Plan compaction threshold validates against selected window and rejects stale values when window shrinks", async ({
  page,
}) => {
  const { dialog, errors, submittedConfigs } =
    await setupModelRegistration(page);
  await dialog.getByLabel("Provider", { exact: true }).selectOption("chatgpt");
  await dialog
    .getByLabel("Provider model ID", { exact: true })
    .selectOption("gpt-bounded");
  await dialog
    .getByLabel("Description", { exact: true })
    .fill("Threshold bounds");

  const resolvedThreshold = dialog
    .getByRole("status")
    .filter({ hasText: "Resolved compaction threshold:" });
  const windowPreset = dialog.getByLabel("Window preset", { exact: true });
  await windowPreset.selectOption("maximum");
  await dialog
    .getByLabel("Compaction threshold", { exact: true })
    .selectOption("custom");
  const customThreshold = dialog.getByLabel("Custom threshold tokens", {
    exact: true,
  });
  await customThreshold.fill("500000");
  await expect(resolvedThreshold).toContainText("500,000");
  await expect(dialog.getByRole("alert")).toHaveCount(0);

  // Shrink window back to Default (272,000): 500,000 is now stale and must be rejected.
  await windowPreset.selectOption("default");
  await expect(dialog.getByRole("alert")).toContainText("272,000");
  await dialog
    .getByRole("button", { name: "Register entity", exact: true })
    .click();
  expect(submittedConfigs).toHaveLength(0);

  // 272,001 is rejected even though provider max_context_window is 872,000.
  await customThreshold.fill("272001");
  await expect(dialog.getByRole("alert")).toContainText("272,000");
  await dialog
    .getByRole("button", { name: "Register entity", exact: true })
    .click();
  expect(submittedConfigs).toHaveLength(0);

  // Exact boundary 272,000 is permitted.
  await customThreshold.fill("272000");
  await expect(dialog.getByRole("alert")).toHaveCount(0);
  await dialog
    .getByRole("button", { name: "Register entity", exact: true })
    .click();

  await expect(dialog).not.toBeVisible();
  expect(submittedConfigs).toHaveLength(1);
  expect(submittedConfigs[0]).toMatchObject({
    context_window: 272000,
    compaction_threshold: 272000,
  });
  expect(errors).toEqual([]);
});

test("switching ChatGPT Plan models resets window to default and rejects stale custom threshold", async ({
  page,
}) => {
  const { dialog, errors, submittedConfigs } =
    await setupModelRegistration(page);
  await dialog.getByLabel("Provider", { exact: true }).selectOption("chatgpt");
  const modelSelect = dialog.getByLabel("Provider model ID", { exact: true });
  await modelSelect.selectOption("gpt-bounded");
  await dialog
    .getByLabel("Window preset", { exact: true })
    .selectOption("maximum");
  await dialog
    .getByLabel("Compaction threshold", { exact: true })
    .selectOption("custom");
  const customThreshold = dialog.getByLabel("Custom threshold tokens", {
    exact: true,
  });
  await customThreshold.fill("500000");
  await expect(dialog.getByRole("alert")).toHaveCount(0);

  // Switch to another model whose default window is 272,000 and has no max_context_window.
  await modelSelect.selectOption("gpt-unknown-max");
  await expect(dialog.getByLabel("Window preset", { exact: true })).toHaveValue(
    "default",
  );
  await expect(
    dialog.getByLabel("Context window", { exact: true }),
  ).toHaveValue("272000");
  await expect(
    dialog.getByText(/maximum context window is unknown/i),
  ).toBeVisible();
  await expect(dialog.getByRole("alert")).toContainText("272,000");
  await dialog
    .getByLabel("Description", { exact: true })
    .fill("Switched model");
  await dialog
    .getByRole("button", { name: "Register entity", exact: true })
    .click();
  expect(submittedConfigs).toHaveLength(0);
  expect(errors).toEqual([]);
});

test("OpenRouter preserves read-only context window and rejects invalid or stale compaction thresholds", async ({
  page,
}) => {
  const { dialog, errors, submittedConfigs } =
    await setupModelRegistration(page);
  await dialog
    .getByLabel("Description", { exact: true })
    .fill("OpenRouter threshold");

  await dialog
    .getByRole("button", { name: "Provider model ID", exact: true })
    .click();
  const search = page.getByRole("combobox", {
    name: "Search by model name or ID",
  });
  await search.fill("large");
  await page.getByRole("option", { name: /Large Chat/ }).click();
  await search.press("Escape");

  const contextWindow = dialog.getByLabel("Context window", { exact: true });
  const maxOutput = dialog.getByLabel("Maximum output tokens", { exact: true });
  await expect(contextWindow).toHaveValue("872000");
  await expect(contextWindow).toHaveAttribute("readonly", "");
  await expect(maxOutput).toHaveValue("128000");
  await expect(maxOutput).toHaveAttribute("readonly", "");

  const resolvedThreshold = dialog
    .getByRole("status")
    .filter({ hasText: "Resolved compaction threshold:" });
  // Default Automatic resolves to 400,000 for 872,000 window.
  await expect(resolvedThreshold).toContainText("400,000");

  await dialog
    .getByLabel("Compaction threshold", { exact: true })
    .selectOption("custom");
  const customThreshold = dialog.getByLabel("Custom threshold tokens", {
    exact: true,
  });

  // Non-positive or fractional values are rejected.
  await customThreshold.fill("0");
  await expect(dialog.getByRole("alert")).toBeVisible();
  await dialog
    .getByRole("button", { name: "Register entity", exact: true })
    .click();
  expect(submittedConfigs).toHaveLength(0);

  await customThreshold.fill("50000");
  await expect(dialog.getByRole("alert")).toHaveCount(0);

  // Switching to a smaller OpenRouter model (8,192) makes 50,000 stale and rejected.
  await dialog
    .getByRole("button", { name: "Provider model ID", exact: true })
    .click();
  await page
    .getByRole("combobox", { name: "Search by model name or ID" })
    .fill("small");
  await page.getByRole("option", { name: /Small Chat/ }).click();
  await page.keyboard.press("Escape");

  await expect(contextWindow).toHaveValue("8192");
  await expect(dialog.getByRole("alert")).toContainText("8,192");
  await dialog
    .getByRole("button", { name: "Register entity", exact: true })
    .click();
  expect(submittedConfigs).toHaveLength(0);

  await dialog
    .getByLabel("Compaction threshold", { exact: true })
    .selectOption("maximum");
  await expect(dialog.getByRole("alert")).toHaveCount(0);
  await expect(resolvedThreshold).toContainText("8,192");

  await dialog
    .getByRole("button", { name: "Register entity", exact: true })
    .click();
  await expect(dialog).not.toBeVisible();
  expect(submittedConfigs).toHaveLength(1);
  expect(submittedConfigs[0]).toMatchObject({
    provider: "openrouter",
    provider_credential: "openrouter",
    model_id: "vendor/small-model",
    context_window: 8192,
    compaction_threshold: "maximum",
    provider_max_output_tokens: 4096,
  });
  expect(errors).toEqual([]);
});

test("Keyless registration supports Auto, Maximum and Custom compaction threshold and rejects stale values", async ({
  page,
}) => {
  const { dialog, errors, submittedConfigs } =
    await setupModelRegistration(page);
  await dialog.getByLabel("Provider", { exact: true }).selectOption("keyless");
  await dialog
    .getByLabel("Endpoint", { exact: true })
    .fill("http://127.0.0.1:11434/v1");
  await dialog
    .getByLabel("Provider model ID", { exact: true })
    .fill("local-qwen");
  await dialog
    .getByLabel("Description", { exact: true })
    .fill("Keyless threshold");
  await dialog
    .getByLabel("Maximum output tokens", { exact: true })
    .fill("16384");

  const resolvedThreshold = dialog
    .getByRole("status")
    .filter({ hasText: "Resolved compaction threshold:" });
  const contextWindow = dialog.getByLabel("Context window", { exact: true });
  await contextWindow.fill("500000");
  await expect(resolvedThreshold).toContainText("400,000");

  await dialog
    .getByLabel("Compaction threshold", { exact: true })
    .selectOption("custom");
  const customThreshold = dialog.getByLabel("Custom threshold tokens", {
    exact: true,
  });
  await customThreshold.fill("450000");
  await expect(dialog.getByRole("alert")).toHaveCount(0);

  // Lowering the Keyless window makes 450,000 stale and rejected.
  await contextWindow.fill("128000");
  await expect(dialog.getByRole("alert")).toContainText("128,000");
  await dialog
    .getByRole("button", { name: "Register entity", exact: true })
    .click();
  expect(submittedConfigs).toHaveLength(0);

  await customThreshold.fill("128000");
  await expect(dialog.getByRole("alert")).toHaveCount(0);
  await dialog
    .getByRole("button", { name: "Register entity", exact: true })
    .click();

  await expect(dialog).not.toBeVisible();
  expect(submittedConfigs).toHaveLength(1);
  expect(submittedConfigs[0]).toMatchObject({
    provider: "openai_compatible",
    model_id: "local-qwen",
    context_window: 128000,
    compaction_threshold: 128000,
    provider_max_output_tokens: 16384,
  });
  expect(submittedConfigs[0]).not.toHaveProperty("max_context_window");
  expect(errors).toEqual([]);
});

test("Task-start auto-registration preserves default compaction and window behavior", async ({
  page,
}) => {
  const { errors } = await collaborationSetup(page, {
    subject: true,
    locale: "en-US",
    taskModelAgent: true,
  });
  const registeredConfigs: Record<string, unknown>[] = [];
  await page.route("**/api/providers/openrouter/models", (route) =>
    route.fulfill({ json: { models: openRouterCatalog } }),
  );
  await page.route("**/api/registry", (route) => {
    if (route.request().method() !== "POST") return route.fallback();
    const body = route.request().postDataJSON();
    registeredConfigs.push(body.config as Record<string, unknown>);
    return route.fulfill({
      json: { ...body, id: "auto-large-model", version: "1.0.0" },
    });
  });
  await page.route("**/api/threads", (route) => {
    if (route.request().method() !== "POST") return route.fallback();
    return route.fulfill({
      json: { id: "thread-new", title: "Auto model", tasks: [] },
    });
  });

  await page.goto("/");
  await page.getByRole("button", { name: "New request", exact: true }).click();
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("Title", { exact: true }).fill("Auto model");
  await dialog.getByLabel("Request", { exact: true }).fill("Check defaults");
  await dialog
    .getByLabel("Coordinator", { exact: true })
    .selectOption("researcher@1.0.0");
  await dialog
    .getByRole("combobox", { name: "Provider model ID" })
    .fill("Large");
  await dialog.getByRole("option", { name: /Large Chat/ }).click();
  await dialog
    .getByRole("button", { name: "Send request", exact: true })
    .click();

  await expect(dialog).not.toBeVisible();
  expect(registeredConfigs).toHaveLength(1);
  expect(registeredConfigs[0]).toMatchObject({
    provider: "openrouter",
    provider_credential: "openrouter",
    model_id: "vendor/large-model",
    context_window: 872000,
    provider_max_output_tokens: 128000,
  });
  expect(registeredConfigs[0]).not.toHaveProperty("compaction_threshold");
  expect(registeredConfigs[0]).not.toHaveProperty("max_context_window");
  expect(errors).toEqual([]);
});
