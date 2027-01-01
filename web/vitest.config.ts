import { defineConfig, mergeConfig } from "vitest/config";
import { dashboardConfig } from "./vite.config";

export default mergeConfig(
  dashboardConfig(),
  defineConfig({
    test: {
      include: ["src/**/*.test.{ts,tsx}"],
      environment: "jsdom",
    },
  }),
);
