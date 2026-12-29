import assert from "node:assert/strict";
import { test } from "node:test";
import {
  isDestination,
  newConnection,
  parseList,
} from "../../src/connections/model.ts";

test("a destination is one host, never a wildcard, scheme or path", () => {
  for (const host of [
    "api.github.com",
    "localhost:8080",
    "xn--eckwd4c7c.test",
    "10.0.0.1",
  ])
    assert.equal(isDestination(host), true, host);
  for (const host of [
    "",
    "*",
    "*.github.com",
    "https://api.github.com",
    "api.github.com/repos",
    "api github.com",
    "-api.github.com",
    "api..github.com",
    "a".repeat(254),
  ])
    assert.equal(isDestination(host), false, host);
});

test("a Connection is asked for with lists, and a credential only if given", () => {
  const form = new FormData();
  form.set("label", " GitHub ");
  form.set("provider", "github");
  form.set("destinations", "api.github.com\napi.github.com\n\n");
  form.set("operations", "issues.create, issues.comment");
  form.set("credential", "");
  const request = {
    label: "GitHub",
    provider: "github",
    destinations: ["api.github.com"],
    operations: ["issues.create", "issues.comment"],
  };
  assert.deepEqual(newConnection(form), request);
  form.set("credential", "example-value");
  assert.deepEqual(newConnection(form), {
    ...request,
    credential: "example-value",
  });
  assert.deepEqual(parseList("a、b\nc"), ["a", "b", "c"]);
});
