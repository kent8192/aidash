import { test } from "node:test";
import assert from "node:assert/strict";
import {
  resolveLocation,
  parseQuery,
  stringifyQuery,
  chooseChannel,
  senderLabel,
} from "../src/collaboration/model.ts";
const threads = [
  { id: "one", title: "First" },
  { id: "two", title: "Second" },
];
test("router query round trip keeps JSON shaped agent keys as plain strings", () => {
  const focus = JSON.stringify([
    "entity",
    "aidash://home",
    "agent",
    'review/"[special]:/agent',
    "1.0.0",
  ]);
  const search = stringifyQuery({ channel: "one", focus });
  assert.equal(new URLSearchParams(search).get("focus"), focus);
  assert.deepEqual(parseQuery(search), { channel: "one", focus });
  const resolved = resolveLocation("/creator", search);
  assert.equal(resolved.focus, focus);
  assert.equal(resolved.channel, "one");
});
test("unrecognized settings section cannot become an arbitrary route", () =>
  assert.equal(
    resolveLocation("/settings", "?view=not-real").settings,
    "node",
  ));
test("explicit inaccessible channel does not silently fall back", () =>
  assert.equal(chooseChannel(threads, "private"), undefined));
test("versioned agent IDs and scoped humans get distinct sender labels", () => {
  assert.deepEqual(senderLabel("aidash://home/agents/a@1"), {
    kind: "agent",
    name: "a@1",
  });
  assert.deepEqual(senderLabel("alice"), { kind: "human", name: "alice" });
});
