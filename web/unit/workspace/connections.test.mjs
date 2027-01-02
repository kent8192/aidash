import assert from "node:assert/strict";
import { test } from "node:test";
import {
  connectionLimits,
  isDestination,
  isServiceName,
  newConnection,
  newModel,
  parseList,
  providerLimitNote,
  scopeOf,
  workingConnections,
} from "../../src/connections/model.ts";
import { connection, uuid } from "../../tests/workspace-data.ts";

test("a key's field says where a spending limit is set, in both languages", () => {
  assert.deepEqual(providerLimitNote, {
    "en-US": "Set any spending limit in your provider account.",
    "ja-JP": "利用上限はプロバイダ側で設定してください。",
  });
});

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

test("a name that Scripts can call is one part of an address", () => {
  for (const name of ["GitHub", "paper-index", "論文検索", "slack.v2"])
    assert.equal(isServiceName(name), true, name);
  for (const name of ["", "Paper index", "papers/v2", "papers?", "a\tb"])
    assert.equal(isServiceName(name), false, name);
});

test("a Connection is asked for with lists, and a credential only if given", () => {
  const form = new FormData();
  form.set("name", " GitHub ");
  form.set("provider", "github");
  form.set("destinations", "api.github.com\napi.github.com\n\n");
  form.set("operations", "issues.create, issues.comment");
  form.set("credential", "");
  const limits = {
    name: "GitHub",
    destinations: ["api.github.com"],
    operations: ["issues.create", "issues.comment"],
    workspace_scope: { kind: "all" },
  };
  const request = { ...limits, provider: "github" };
  assert.deepEqual(newConnection(form, { kind: "all" }), request);
  form.set("credential", "example-value");
  assert.deepEqual(newConnection(form, { kind: "all" }), {
    ...request,
    credential: "example-value",
  });
  // A later edit changes what it is for, and never carries a credential.
  assert.deepEqual(connectionLimits(form, { kind: "all" }), limits);
  assert.deepEqual(parseList("a、b\nc"), ["a", "b", "c"]);
});

test("a Connection is for all Workspaces, or for those that are picked", () => {
  const form = new FormData();
  assert.deepEqual(scopeOf(form), { kind: "all" });
  form.set("scope", "selected");
  // An empty selection would lock everybody out, so it is no scope yet.
  assert.equal(scopeOf(form), null);
  form.append("workspace", uuid(11));
  form.append("workspace", uuid(12));
  assert.deepEqual(scopeOf(form), {
    kind: "selected",
    workspace_ids: [uuid(11), uuid(12)],
  });
  form.set("scope", "all");
  assert.deepEqual(scopeOf(form), { kind: "all" });
});

test("a call goes only through a Connection that works", () => {
  const states = ["pending", "active", "needs_reconnection", "revoked"];
  const all = states.map((state) => connection({ state }));
  assert.deepEqual(workingConnections(all), [all[1]]);
});

test("a Model names what pays for it", () => {
  const form = new FormData();
  form.set("label", " GPT-6.3 ");
  form.set("slug", " openai/gpt-6.3 ");
  const source = { kind: "connection", connection_id: uuid(41) };
  assert.deepEqual(newModel(form, source), {
    label: "GPT-6.3",
    slug: "openai/gpt-6.3",
    source,
  });
});
