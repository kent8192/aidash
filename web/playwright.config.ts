import { defineConfig } from "@playwright/test";
import { chromiumOptions } from "./playwright-browser.mjs";
export default defineConfig({
  // These need a running Aidash with Workers behind AIDASH_E2E_URL.
  testDir: "./tests/live",
  fullyParallel: false,
  workers: 1,
  retries: 0,
  timeout: 45000,
  // The server, its database, the Workers and the browser share one CI runner.
  expect: { timeout: 15000 },
  use: {
    ...chromiumOptions,
    baseURL: process.env.AIDASH_E2E_URL ?? "http://127.0.0.1:18080",
    viewport: { width: 1440, height: 1000 },
    trace: "retain-on-failure",
  },
  reporter: "list",
});
