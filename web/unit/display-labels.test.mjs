import { test } from "node:test";
import assert from "node:assert/strict";
import { disambiguateLabels } from "../src/display-labels.ts";
import { presentRecord } from "../src/record-presentation.ts";

test("equal names get distinct, order-independent labels without exposing IDs", () => {
  const entries = [
    { id: "entry-b", name: "Research model · 1.0.0" },
    { id: "entry-a", name: "Research model · 1.0.0" },
    { id: "entry-c", name: "Other model · 1.0.0" },
  ];
  const labels = (items) =>
    disambiguateLabels(
      items,
      (item) => item.id,
      (item) => item.name,
    );
  const sorted = (items) =>
    [...labels(items)].sort(([a], [b]) => a.localeCompare(b));
  assert.deepEqual(sorted(entries), sorted([...entries].reverse()));
  assert.equal(labels(entries).get("entry-a"), "Research model · 1.0.0 (#1)");
  assert.equal(labels(entries).get("entry-b"), "Research model · 1.0.0 (#2)");
  assert.equal(labels(entries).get("entry-c"), "Other model · 1.0.0");
  assert.ok(
    [...labels(entries).values()].every((label) => !label.includes("entry-")),
  );
});

test("typed registry references are named while unrelated configuration stays intact", () => {
  const model = { id: "model-id", version: "1.0.0" };
  const tool = { id: "tool-id", version: "2.0.0" };
  const example = { id: "business-record", version: "customer-version" };
  const labels = new Map([
    ["model-id@1.0.0", "Research model · 1.0.0"],
    ["tool-id@2.0.0", "Search tool · 2.0.0"],
    ["aidash://home/tool-id@2.0.0", "Search tool · 2.0.0"],
  ]);
  const value = {
    kind: "agent",
    config: {
      model,
      bindings: [
        {
          kind: "tool",
          target: { registry_deployment: "aidash://home", ...tool },
          narrow: {},
        },
        {
          kind: "tool",
          target: { registry_deployment: "aidash://peer", ...tool },
          narrow: {},
        },
      ],
      instructions: "Keep the example",
      knowledge_digest: "opaque",
      example,
    },
    schema: { example },
  };
  assert.deepEqual(presentRecord(value, labels, "Unavailable"), {
    kind: "agent",
    config: {
      model: "Research model · 1.0.0",
      bindings: [
        { kind: "tool", target: "Search tool · 2.0.0", narrow: {} },
        { kind: "tool", target: "Unavailable · 2.0.0", narrow: {} },
      ],
      instructions: "Keep the example",
      example,
    },
    schema: { example },
  });
  assert.deepEqual(
    presentRecord(
      { kind: "model", config: { model, example } },
      labels,
      "Unavailable",
    ),
    {
      kind: "model",
      config: { model, example },
    },
  );
});
