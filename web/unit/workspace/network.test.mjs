import assert from "node:assert/strict";
import { test } from "node:test";
import {
  isHost,
  modeOf,
  networkOf,
  packageRegistries,
} from "../../src/workspaces/network.ts";

test("a listed host is a name or a wildcard below one, as the server takes it", () => {
  for (const host of [
    "api.example.com",
    "*.example.com",
    "localhost",
    "xn--eckwd4c7c.test",
    ...packageRegistries,
  ])
    assert.equal(isHost(host), true, host);
  for (const host of [
    "*",
    "*.",
    "a.*.com",
    "https://example.com",
    "example.com/path",
    "example.com:443",
    "example..com",
    "example.com.",
    "-a.example",
    "a b.example",
    "例え.jp",
    "a".repeat(64),
  ])
    assert.equal(isHost(host), false, host);
});

test("each policy is sent and read back as the same one", () => {
  const typed = " API.example.com \n\n*.example.com\napi.example.com";
  assert.deepEqual(networkOf("allowlist", typed), {
    allow_all: false,
    hosts: ["api.example.com", "*.example.com"],
  });
  assert.deepEqual(networkOf("all", typed), { allow_all: true, hosts: [] });
  assert.deepEqual(networkOf("none", typed), { allow_all: false, hosts: [] });
  for (const mode of ["all", "allowlist", "none"])
    assert.equal(modeOf(networkOf(mode, typed)), mode);
});
