import { test, expect, type Page } from "@playwright/test";
import { installBearerDashboard } from "./auth-fixture";
import {
  routeRegistryVersions,
  routeTenantActions,
  tenantSubject,
} from "./registry-fixture";

test.beforeEach(async ({ page }) => {
  const errors: string[] = [];
  page.on("pageerror", (error) => errors.push(error.message));
  await installBearerDashboard(page, "fixture-token", {
    tenant: tenantSubject.tenant,
    name: tenantSubject.subject,
  });
  await page.addInitScript(() => {
    localStorage.setItem("aidash-locale", "ja-JP");
  });
  await page.route("**/api/**", async (route) => {
    const path = new URL(route.request().url()).pathname;
    if (path === "/api/events/stream") {
      await route.abort();
    } else if (path === "/api/providers/openrouter/models") {
      await route.fulfill({
        json: {
          stale: false,
          fetched_at: "2026-10-18T00:00:00Z",
          models: [
            {
              id: "vendor/fixture-model",
              name: "Fixture Chat",
              context_length: 65536,
              top_provider: { max_completion_tokens: 65536 },
              pricing: { prompt: "0.000001", completion: "0.000003" },
              architecture: {
                input_modalities: ["text"],
                output_modalities: ["text"],
              },
              supported_parameters: ["tools", "reasoning"],
              reasoning: {
                supported_efforts: ["high", "low", "none"],
                mandatory: true,
                default_effort: "low",
              },
            },
            {
              id: "other/model",
              name: "Other Model",
              context_length: 8192,
              top_provider: { max_completion_tokens: 4096 },
              pricing: { prompt: "0", completion: "0" },
              architecture: {
                input_modalities: ["text"],
                output_modalities: ["text"],
              },
              supported_parameters: ["tools"],
            },
          ],
        },
      });
    } else if (path === "/api/tenants/acme/data-protection") {
      // The model picker reads the level to mark models it refuses (#963).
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
            refresh_expires_at: "2026-11-23T00:00:00Z",
          },
        },
      });
    } else if (path === "/api/tenants/acme/plan-connections/chatgpt/models") {
      await route.fulfill({
        json: {
          models: [
            {
              slug: "gpt-plan-fixture",
              display_name: "Plan Fixture",
              context_window: 128000,
              max_output_tokens: 16384,
              defaulted: true,
            },
          ],
        },
      });
    } else if (path === "/api/session") {
      await route.fulfill({
        json: {
          access: tenantSubject,
          node_id: "aidash://test",
        },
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
      await route.fulfill({ json: route.request().postDataJSON() });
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
    .getByRole("button", { name: "エンティティを登録", exact: true })
    .click();
  await page
    .getByRole("dialog")
    .getByLabel("エンティティの種類")
    .selectOption("model");
  expect(errors).toEqual([]);
});

/** Opens the model picker from the registration form. */
async function openPicker(page: Page) {
  await page
    .getByRole("dialog")
    .getByRole("button", { name: "プロバイダーのモデルID", exact: true })
    .click();
  return page.getByRole("combobox", { name: "モデル名・IDで検索" });
}

/** Searches the picker and clicks a row; the picker stays open. */

const effortGroup = (page: Page) =>
  page.getByRole("radiogroup", { name: "推論強度" });

test("searches and selects a model without credential input", async ({
  page,
}) => {
  await page.setViewportSize({ width: 390, height: 844 });
  const dialog = page.getByRole("dialog");
  await expect(dialog.getByLabel("プロバイダー", { exact: true })).toHaveValue(
    "openrouter",
  );
  await expect(dialog.getByLabel("資格情報の参照名")).toHaveCount(0);
  await expect(dialog.getByLabel("エンティティID")).toHaveCount(0);
  await dialog.getByLabel("名前").fill("OpenRouter test model");
  await dialog.getByLabel("説明").fill("A model for agent execution");
  const search = await openPicker(page);
  await search.fill("not-found");
  await expect(page.getByText("一致するモデルがありません。")).toBeVisible();
  await search.fill("FIXTURE");
  await expect(page.getByRole("option", { name: /Other Model/ })).toHaveCount(
    0,
  );
  await page.getByRole("option", { name: /Fixture Chat/ }).click();
  // Reasoning is mandatory, so None is not offered.
  await expect(effortGroup(page).getByRole("radio")).toHaveText([
    "既定",
    "Low",
    "High",
  ]);
  await expect(page.getByText("既定値: Low")).toBeVisible();
  await effortGroup(page).getByRole("radio", { name: "High" }).click();
  await search.press("Escape");
  await expect(search).toBeHidden();
  await expect(
    dialog.getByRole("button", { name: "プロバイダーのモデルID", exact: true }),
  ).toContainText("Fixture Chat· High");
  await expect(dialog.getByLabel("コンテキスト上限")).toHaveValue("65536");
  await expect(dialog.getByLabel("最大出力トークン数")).toHaveValue("65536");
  await expect(dialog.getByText(/1 \/ 3$/)).toBeVisible();
  await expect(
    dialog.getByText(/Tenant のデータ保護レベルで決まります/),
  ).toBeVisible();
  const submitted = page.waitForRequest(
    (r) =>
      new URL(r.url()).pathname === "/api/registry" && r.method() === "POST",
  );
  await dialog
    .getByRole("button", { name: "エンティティを登録", exact: true })
    .click();
  const config = (await submitted).postDataJSON().config;
  // Omitted, so registration chooses by route.
  expect(config).not.toHaveProperty("cache_mode");
  expect(config).not.toHaveProperty("wire_api");
  expect(config).not.toHaveProperty("projection_versions");
  expect(config).toMatchObject({
    provider: "openrouter",
    model_id: "vendor/fixture-model",
    endpoint: "https://openrouter.ai/api/v1",
    provider_credential: "openrouter",
    reasoning_effort: "high",
    context_window: 65536,
    provider_max_output_tokens: 65536,
    cost: { input_per_million: 1, output_per_million: 3, currency: "USD" },
  });
  await expect(dialog).not.toBeVisible();
});

test("the favorite toggle of the active row is one Tab stop from the search box", async ({
  page,
}) => {
  const search = await openPicker(page);
  // Opens on "other" (the tie goes by slug); its only row is active.
  await search.press("Tab");
  const otherStar = page.getByRole("button", {
    name: "お気に入りに追加: Other Model",
  });
  await expect(otherStar).toBeFocused();
  await page.keyboard.press("Space");
  await expect(
    page.getByRole("button", { name: "お気に入りから外す: Other Model" }),
  ).toHaveAttribute("aria-pressed", "true");
  await page.keyboard.press("Shift+Tab");
  await expect(search).toBeFocused();
  await search.press("ArrowRight");
  await search.press("Tab");
  await expect(
    page.getByRole("button", { name: "お気に入りに追加: Fixture Chat" }),
  ).toBeFocused();
  await page.keyboard.press("Enter");
  expect(
    await page.evaluate(() =>
      localStorage.getItem("aidash-model-favorites:acme:alice"),
    ),
  ).toBe('["vendor/fixture-model","other/model"]');
  await page.keyboard.press("Shift+Tab");
  await search.press("Escape");
  // Reopens on ★; unstarring the active row keeps focus in the picker.
  await openPicker(page);
  // The tab stop follows the active row.
  await search.press("ArrowDown");
  await search.press("Tab");
  await expect(
    page.getByRole("button", { name: "お気に入りから外す: Other Model" }),
  ).toBeFocused();
  await page.keyboard.press("Space");
  await expect(search).toBeFocused();
  await expect(page.getByRole("option", { name: /Other Model/ })).toHaveCount(
    0,
  );
  expect(
    await page.evaluate(() =>
      localStorage.getItem("aidash-model-favorites:acme:alice"),
    ),
  ).toBe('["vendor/fixture-model"]');
});

test("manual model names survive model and effort changes", async ({
  page,
}) => {
  const dialog = page.getByRole("dialog");
  const name = dialog.getByLabel("名前", { exact: true });
  await name.fill("My research model");
  const search = await pickModel(page, "fixture", /Fixture Chat/);
  await effortGroup(page).getByRole("radio", { name: "High" }).click();
  await search.press("Escape");
  await expect(name).toHaveValue("My research model");
  await name.fill("");
  await expect(name).toHaveValue("vendor-fixture-model-high");
  await openPicker(page);
  await effortGroup(page).getByRole("radio", { name: "既定" }).click();
  await expect(name).toHaveValue("vendor-fixture-model-low");
});

test("provider-first selection discovers personal plan models and submits an explicit Plan source", async ({
  page,
}) => {
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("説明").fill("Personal plan model");
  await dialog
    .getByLabel("プロバイダー", { exact: true })
    .selectOption("chatgpt");
  await dialog
    .getByLabel("プロバイダーのモデルID", { exact: true })
    .selectOption("gpt-plan-fixture");
  await expect(
    dialog.getByText(
      "プロバイダがコンテキスト上限を返さなかったため、暫定値を表示しています。登録前に確認してください。",
    ),
  ).toBeVisible();
  await expect(dialog.getByLabel("コンテキスト上限")).toHaveValue("128000");
  await expect(dialog.getByLabel("最大出力トークン数")).toHaveValue("16384");
  const submitted = page.waitForRequest(
    (request) =>
      new URL(request.url()).pathname === "/api/registry" &&
      request.method() === "POST",
  );
  await dialog
    .getByRole("button", { name: "エンティティを登録", exact: true })
    .click();
  const config = (await submitted).postDataJSON().config;
  expect(config).toMatchObject({
    provider: "chatgpt",
    plan_connection: "chatgpt",
    streaming: true,
    endpoint: "https://api.openai.com/v1",
    model_id: "gpt-plan-fixture",
    context_window: 128000,
    provider_max_output_tokens: 16384,
    cost: {},
  });
  expect(config).not.toHaveProperty("provider_credential");
  expect(config).not.toHaveProperty("projection_versions");
});

test("Plan configuration disablement blocks model registration until enabled", async ({
  page,
}) => {
  let enabled = true;
  await page.route("**/api/tenants/acme/plan-connections/chatgpt", (route) =>
    route.fulfill({
      json: {
        enabled,
        connection: {
          id: "personal-plan",
          revision: 1,
          state: "active",
          refresh_expires_at: "2026-11-23T00:00:00Z",
        },
      },
    }),
  );
  const dialog = page.getByRole("dialog");
  await dialog
    .getByLabel("プロバイダー", { exact: true })
    .selectOption("chatgpt");
  const model = dialog.getByLabel("プロバイダーのモデルID", { exact: true });
  await model.selectOption("gpt-plan-fixture");
  enabled = false;
  await expect
    .poll(async () => {
      await page.evaluate(() =>
        window.dispatchEvent(new Event("visibilitychange")),
      );
      return model.isDisabled();
    })
    .toBe(true);
  await expect(model).toHaveValue("");
  await expect(
    dialog.getByText(
      "この Deployment では Plan モデルを登録できません。Plan 使用を有効にしてから登録してください。",
    ),
  ).toBeVisible();
  let submitted = false;
  page.on("request", (request) => {
    if (
      new URL(request.url()).pathname === "/api/registry" &&
      request.method() === "POST"
    )
      submitted = true;
  });
  await dialog.getByLabel("名前").fill("Disabled Plan");
  await dialog.getByLabel("説明").fill("Registration must remain blocked");
  await dialog.getByLabel("コンテキスト上限").fill("128000");
  // The selected Plan model's provider maximum stays imported while Plan
  // disablement clears the model selection and blocks registration (#1210).
  await expect(dialog.getByLabel("最大出力トークン数")).toHaveValue("16384");
  await dialog
    .getByRole("button", { name: "エンティティを登録", exact: true })
    .click();
  await expect(dialog.getByRole("alert")).toContainText(
    "一覧からモデルを選択してください。",
  );
  expect(submitted).toBe(false);
});
