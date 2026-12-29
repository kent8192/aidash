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

test("an explicit wire API is stored and the server default is omitted", () => {
  for (const wireApi of ["chat", "responses"])
    assert.equal(
      modelDefinitionConfig("openrouter", model, wireApi).wire_api,
      wireApi,
    );
  assert.ok(!("wire_api" in modelDefinitionConfig("openrouter", model, "")));
  assert.ok(!("wire_api" in modelDefinitionConfig("openrouter", model)));
});

test("only an OpenRouter definition declares a wire API", () => {
  for (const source of ["chatgpt", "keyless"])
    assert.ok(
      !("wire_api" in modelDefinitionConfig(source, model, "responses")),
    );
});

test("only a Keyless definition carries an optional model_family when non-empty", () => {
  assert.equal(
    modelDefinitionConfig("keyless", { ...model, model_family: " qwen " })
      .model_family,
    "qwen",
  );
  assert.ok(!("model_family" in modelDefinitionConfig("keyless", model)));
  assert.ok(
    !(
      "model_family" in
      modelDefinitionConfig("keyless", { ...model, model_family: "   " })
    ),
  );
  for (const source of ["openrouter", "chatgpt"])
    assert.ok(
      !(
        "model_family" in
        modelDefinitionConfig(source, { ...model, model_family: "qwen" })
      ),
    );
});
