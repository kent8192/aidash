import { chromiumOptions } from "../playwright-browser.mjs";
import { chromium, expect } from "@playwright/test";
// Only a Tenant subject sends requests (#371); golden_path.py passes its credential.
// A Node request opens the Thread and its Root Task for manual assignment.
const token = process.env.AIDASH_E2E_TOKEN;
const tenant = process.env.AIDASH_E2E_TENANT;
const subject = process.env.AIDASH_E2E_SUBJECT;
if (!token || !tenant || !subject)
  throw new Error(
    "AIDASH_E2E_TOKEN, AIDASH_E2E_TENANT and AIDASH_E2E_SUBJECT are required",
  );
const mapping = "acceptance-mapping";
const browser = await chromium.launch(chromiumOptions);
try {
  const page = await browser.newPage({
    viewport: { width: 1440, height: 1000 },
  });
  await page.addInitScript((context) => {
    sessionStorage.setItem("aidash-session-id", "acceptance-browser-session");
    sessionStorage.setItem("aidash-context", context);
    localStorage.setItem("aidash-locale", "ja-JP");
  }, `mapping:${tenant}:${mapping}`);
  await page.route("**/auth/config", (route) =>
    route.fulfill({ json: { enabled: true } }),
  );
  await page.route("**/auth/session", (route) =>
    route.fulfill({
      json: {
        id: "acceptance-browser-session",
        deployment_administrator: false,
        mappings: [{ id: mapping, tenant, subject }],
      },
    }),
  );
  await page.route("**/auth/activity", (route) =>
    route.fulfill({ status: 204 }),
  );
  let payload;
  await page.route("**/api/**", async (route) => {
    const request = route.request();
    const headers = {
      ...request.headers(),
      authorization: `Bearer ${token}`,
    };
    if (request.url().endsWith("/api/threads") && request.method() === "POST") {
      // Capture the real response before the UI can navigate away and Chromium
      // discards its body. Forward the same response to the submitting UI.
      const response = await route.fetch({ headers });
      payload = await response.json();
      await route.fulfill({ response });
    } else {
      await route.continue({ headers });
    }
  });
  await page.goto(process.env.AIDASH_E2E_URL ?? "http://127.0.0.1:18080");
  const title = "Rustフレームワークの競合調査";
  await page.getByRole("button", { name: "設定", exact: true }).click();
  await page
    .getByRole("button", { name: "準備用チャンネル", exact: true })
    .click();
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("タイトル", { exact: true }).fill(title);
  await dialog
    .getByLabel("依頼", { exact: true })
    .fill("Rust製Webフレームワークについて競合調査して");
  const created = page.waitForResponse(
    (response) =>
      response.url().endsWith("/api/threads") &&
      response.request().method() === "POST",
  );
  await dialog.getByRole("button", { name: "作成", exact: true }).click();
  const response = await created;
  expect(response.status()).toBe(200);
  await expect(dialog).not.toBeVisible({ timeout: 30000 });
  await page
    .getByRole("button", { name: "タスクと成果物", exact: true })
    .click();
  await dialog.getByRole("button").filter({ hasText: title }).click();
  await page
    .getByRole("button", { name: "担当を割り当て", exact: true })
    .click();
  const agent = dialog.getByLabel("エージェント", { exact: true });
  const coordinator = agent.getByRole("option", {
    name: /調査コーディネーター/,
  });
  await expect(coordinator).toHaveCount(1);
  await agent.selectOption(await coordinator.getAttribute("value"));
  const assigning = page.waitForResponse(
    (response) =>
      response.url().endsWith(`/api/tasks/${payload.task.id}/delegate`) &&
      response.request().method() === "POST",
  );
  await dialog
    .getByRole("button", { name: "担当を割り当て", exact: true })
    .click();
  expect((await assigning).status()).toBe(200);
  await expect(dialog).not.toBeVisible({ timeout: 30000 });

  await page.screenshot({
    path: "private/acceptance/dashboard-goal.png",
    fullPage: true,
  });
  process.stdout.write(JSON.stringify(payload));
} finally {
  await browser.close();
}
