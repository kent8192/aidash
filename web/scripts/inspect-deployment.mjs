// Checks what a deployed dashboard shows to somebody who has not signed in.
// scripts/cluster_acceptance.py runs this from the repository root.
import assert from "node:assert/strict";
import { chromium } from "@playwright/test";
import { chromiumOptions } from "../playwright-browser.mjs";

const baseURL = process.env.AIDASH_E2E_URL;
assert(baseURL, "AIDASH_E2E_URL is required");
const browser = await chromium.launch(chromiumOptions);
try {
  const context = await browser.newContext({ baseURL });
  const status = async (path) => (await context.request.get(path)).status();
  assert.equal(await status("/health"), 200);
  assert.equal(await status("/api/session"), 401);
  // Only the cluster itself may ask how many Workers are needed.
  assert.notEqual(await status("/api/scaling/worker-demand"), 200);

  const page = await context.newPage();
  const errors = [];
  page.on("pageerror", (error) => errors.push(error.message));
  await page.goto("/");
  for (const [locale, title, other] of [
    ["ja-JP", "Aidash にサインイン", "English"],
    ["en-US", "Sign in to Aidash", "日本語"],
  ]) {
    await page.getByRole("heading", { name: title }).waitFor();
    for (const [name, width] of [
      ["desktop", 1440],
      ["mobile", 390],
    ]) {
      await page.setViewportSize({ width, height: 844 });
      assert(
        await page.evaluate(
          () =>
            globalThis.document.documentElement.scrollWidth <=
            globalThis.innerWidth,
        ),
        `${locale} is wider than ${width}px`,
      );
      await page.screenshot({
        path: `private/dashboard-deployment-${locale}-${name}.png`,
      });
    }
    await page.getByRole("button", { name: other }).click();
  }
  assert.deepEqual(errors, []);
  console.log(
    JSON.stringify({ locales: ["ja-JP", "en-US"], browser: "passed" }),
  );
} finally {
  await browser.close();
}
