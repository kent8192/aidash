import { defineConfig } from "@playwright/test";
import { chromiumOptions } from "./playwright-browser.mjs";
const port = Number(process.env.AIDASH_UI_PORT ?? 18082);
if (!Number.isInteger(port) || port < 1 || port > 65535)
  throw new Error("AIDASH_UI_PORT must be a TCP port");
const baseURL = `http://127.0.0.1:${port}`;
const dist = process.env.AIDASH_UI_DIST ?? "dist";
export default defineConfig({
  // Every test answers its own page from memory (tests/workspace-fixture.ts),
  // so nothing keeps them from running side by side.
  testDir: "./tests/ui",
  fullyParallel: true,
  workers: 4,
  retries: 0,
  timeout: 30000,
  use: {
    baseURL,
    viewport: { width: 1440, height: 1000 },
    ...(process.env.AIDASH_CHROMIUM_EXECUTABLE
      ? {
          launchOptions: {
            executablePath: process.env.AIDASH_CHROMIUM_EXECUTABLE,
          },
        }
      : chromiumOptions),
    trace: "retain-on-failure",
  },
  webServer: {
    command: `node node_modules/vite/bin/vite.js preview --host 127.0.0.1 --port ${port} --strictPort --outDir ${dist}`,
    url: baseURL,
    reuseExistingServer: false,
  },
  reporter: "list",
});
