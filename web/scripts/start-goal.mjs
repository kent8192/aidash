// Starts the golden path's Task in the dashboard and prints the Task as the
// server answered. scripts/golden_path.py runs this from the repository root.
import { chromium } from "@playwright/test";
import { chromiumOptions } from "../playwright-browser.mjs";
import { installBearerDashboard } from "../tests/auth-fixture.ts";
import { goal, home } from "../tests/live/goal.ts";

const token = process.env.AIDASH_E2E_TOKEN;
if (!token) throw new Error("AIDASH_E2E_TOKEN is required");
const browser = await chromium.launch(chromiumOptions);
try {
  const page = await browser.newPage({
    baseURL: process.env.AIDASH_E2E_URL ?? "http://127.0.0.1:18080",
    viewport: { width: 1440, height: 1000 },
  });
  await page.addInitScript(() =>
    localStorage.setItem("aidash-locale", "ja-JP"),
  );
  await installBearerDashboard(page, token);
  let started;
  await page.route("**/api/workspaces/*/tasks", async (route) => {
    if (route.request().method() !== "POST") return route.fallback();
    // Read the answer here: the page moves on at once and Chromium drops it.
    const response = await route.fetch({
      headers: {
        ...route.request().headers(),
        authorization: `Bearer ${token}`,
      },
    });
    started = { status: response.status(), body: await response.text() };
    await route.fulfill({ response });
  });
  await page.goto(home);
  // A Workspace without a Task shows the form itself, others in a dialog.
  await page.getByRole("link", { name: "新規タスク" }).click();
  const form = page.getByRole("form", { name: "新規タスク" });
  await form.getByLabel("達成したいゴールを入力").fill(goal.request);
  await form.getByRole("button", { name: "設定を変更" }).click();
  await form.getByText("タイトルと判定回数").click();
  await form.getByLabel("タスクタイトル", { exact: true }).fill(goal.title);
  await form.getByRole("button", { name: "タスクを開始" }).click();
  await page
    .getByRole("heading", { name: goal.title, level: 1 })
    .waitFor()
    .catch((error) => {
      throw started ? new Error(`${started.status}: ${started.body}`) : error;
    });
  await page.screenshot({
    path: "private/acceptance/dashboard-goal.png",
    fullPage: true,
  });
  process.stdout.write(started.body);
} finally {
  await browser.close();
}
