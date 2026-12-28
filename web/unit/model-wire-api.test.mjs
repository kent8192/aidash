import { test } from "node:test";
import assert from "node:assert/strict";
import { fileURLToPath } from "node:url";
import { bundleForTest } from "./bundle-for-test.mjs";

const { modelDefinitionConfig } = await bundleForTest(import.meta.url, {
  entryPoints: [
    fileURLToPath(new URL("../src/task-model.ts", import.meta.url)),
  ],
});

const model = {
  model_id: "vendor/model",
  endpoint: "https://openrouter.ai/api/v1",
  reasoning_effort: null,
  context_window: 65536,
  modalities: ["text"],
  media_routes: [],
  cost: {},
};

test("only an OpenRouter definition declares a wire API", () => {
  for (const source of ["chatgpt", "keyless"])
    assert.ok(
      !("wire_api" in modelDefinitionConfig(source, model, "responses")),
    );
});
