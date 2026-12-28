import { test } from "node:test";
import assert from "node:assert/strict";
import {
  agentPlugins,
  describeServer,
  httpsLink,
  readImport,
  readListing,
  editSecret,
  isDeclaredReadOnly,
  toggleReadOnly,
  withPlugin,
  withoutPlugin,
} from "../src/agent-plugins.ts";

const stdio = {
  stdio: {
    command: { plugin_relative: "bin/serve" },
    args: ["--root", "${PLUGIN_DATA}"],
    env: { LEVEL: "debug", MODE: "fast" },
    cwd: { data: "cache" },
  },
};
const remote = {
  remote: {
    url: "https://mcp.example.com/sse",
    headers: [
      { name: "Authorization", value: "Bearer sk-live-secret" },
      { name: "X-Team", value: "blue" },
    ],
  },
};
const plugin = (name, patch = {}) => ({
  digest: `sha256:${"a".repeat(64)}`,
  name,
  source: `https://github.com/acme/${name}/tree/0123abc`,
  version: "1.2.0",
  license: "MIT",
  skills: ["review"],
  servers: { files: stdio, search: remote },
  findings: [
    {
      component: { server: "legacy" },
      outcome: "skipped",
      reason: "unsupported_transport",
      detail: "sse",
    },
    {
      component: "manifest",
      outcome: "ignored",
      reason: "unknown_field",
      detail: "homepage",
    },
  ],
  ...patch,
});
const agent = (config) => ({ kind: "agent", config });

test("other kinds and definitions without usable plugins show none", () => {
  assert.equal(
    agentPlugins({ kind: "tool", config: { agent_plugins: [plugin("a")] } }),
    null,
  );
  assert.equal(agentPlugins(agent({})), null);
  assert.equal(agentPlugins(agent(null)), null);
  assert.equal(agentPlugins(agent({ agent_plugins: [] })), null);
  assert.equal(agentPlugins(agent({ agent_plugins: "alpha" })), null);
  assert.equal(
    agentPlugins(agent({ agent_plugins: [plugin("a"), { name: "b" }] })),
    null,
  );
  assert.equal(
    agentPlugins(agent({ agent_plugins: [plugin("a", { skills: "review" })] })),
    null,
  );
  assert.equal(
    agentPlugins(
      agent({
        agent_plugins: [
          plugin("a", {
            servers: { x: { stdio: { command: { bare: "bash" } } } },
          }),
        ],
      }),
    ),
    null,
  );
  assert.equal(
    agentPlugins(
      agent({
        agent_plugins: [
          plugin("a", {
            findings: [
              {
                component: "manifest",
                outcome: "fatal",
                reason: "x",
                detail: "y",
              },
            ],
          }),
        ],
      }),
    ),
    null,
  );
});

test("a remote server shows its URL and header names but never header values", () => {
  const description = describeServer(remote);
  assert.deepEqual(description, {
    transport: "remote",
    url: "https://mcp.example.com/sse",
    headers: ["Authorization", "X-Team"],
  });
  const text = JSON.stringify(description);
  assert.ok(!text.includes("sk-live-secret"));
  assert.ok(!text.includes("blue"));
});

test("only an https source becomes a link", () => {
  assert.equal(
    httpsLink("https://github.com/acme/a"),
    "https://github.com/acme/a",
  );
  assert.equal(httpsLink("javascript:alert(1)"), null);
  assert.equal(httpsLink("http://github.com/acme/a"), null);
  assert.equal(httpsLink("not a url"), null);
});

test("attaching a plugin of the same name replaces it in place", () => {
  const config = {
    agent_plugins: [plugin("alpha"), plugin("beta"), plugin("gamma")],
  };
  const newer = plugin("beta", {
    digest: `sha256:${"b".repeat(64)}`,
    version: "2.0.0",
  });
  assert.deepEqual(withPlugin(config, newer).agent_plugins, [
    plugin("alpha"),
    newer,
    plugin("gamma"),
  ]);
});

test("removing a plugin keeps the others and drops the key with the last one", () => {
  const config = {
    model: { id: "m" },
    agent_plugins: [plugin("alpha"), plugin("beta")],
    agent_plugin_settings: {
      alpha: { servers: { search: { read_only: true } } },
      beta: { servers: { docs: { read_only: false } } },
    },
  };
  assert.deepEqual(withoutPlugin(config, "alpha"), {
    model: { id: "m" },
    agent_plugins: [plugin("beta")],
    agent_plugin_settings: {
      beta: { servers: { docs: { read_only: false } } },
    },
  });
  const emptied = withoutPlugin(withoutPlugin(config, "alpha"), "beta");
  assert.deepEqual(emptied, { model: { id: "m" } });
  assert.ok(!("agent_plugins" in emptied));
  assert.deepEqual(withoutPlugin({ model: 1 }, "alpha"), { model: 1 });
  assert.equal(config.agent_plugins.length, 2);
  assert.deepEqual(Object.keys(config.agent_plugin_settings), [
    "alpha",
    "beta",
  ]);
});

test("an import answer that is not the documented shape is refused", () => {
  assert.equal(readImport(null), null);
  assert.equal(readImport({ selected: null }), null);
  assert.equal(readImport({ plugins: [1], selected: null }), null);
  assert.equal(
    readImport({ plugins: ["a"], selected: { reference: plugin("a") } }),
    null,
  );
  assert.equal(
    readImport({
      plugins: ["a"],
      selected: { reference: { name: "a" }, denied: [] },
    }),
    null,
  );
});

test("an edited secret keeps a raw form only in Authorization", () => {
  // Authorization defaults to Bearer; raw is kept, Bearer is the default and left out.
  assert.deepEqual(editSecret({ name: "k" }, { form: "raw" }), {
    name: "k",
    form: "raw",
  });
  assert.deepEqual(
    editSecret({ name: "k", form: "raw" }, { form: undefined }),
    {
      name: "k",
    },
  );
  assert.deepEqual(editSecret({ name: "k" }, { form: "bearer" }), {
    name: "k",
  });
  // Any other header always carries the raw value, so no form is written.
  assert.deepEqual(
    editSecret({ name: "k", form: "raw" }, { header: "X-Api-Key" }),
    { name: "k", header: "X-Api-Key" },
  );
  assert.deepEqual(
    editSecret({ name: "k", header: "X-Api-Key" }, { form: "bearer" }),
    { name: "k", header: "X-Api-Key" },
  );
  // Defaults are left out, and a secret without a name is removed.
  assert.deepEqual(
    editSecret(
      { name: "k", header: "X-Api-Key" },
      { header: "", owner: "any" },
    ),
    { name: "k" },
  );
  assert.deepEqual(
    editSecret({ name: "k", owner: "personal" }, { name: "" }),
    undefined,
  );
});

test("a listing is read with names and digests only, or a typed reason", () => {
  const digest = `sha256:${"b".repeat(64)}`;
  assert.deepEqual(
    readListing({
      outcome: "listed",
      tools: [{ name: "search", schema_digest: digest, extra: 1 }],
    }),
    { outcome: "listed", tools: [{ name: "search", schema_digest: digest }] },
  );
  assert.deepEqual(
    readListing({ outcome: "unavailable", reason: "connection_required" }),
    { outcome: "unavailable", reason: "connection_required" },
  );
  assert.equal(readListing({ outcome: "listed", tools: [{ name: 1 }] }), null);
  assert.equal(readListing({ tools: [] }), null);
});

test("Read-only follows the digest the listing returned", () => {
  const search = { name: "search", schema_digest: `sha256:${"a".repeat(64)}` };
  const fetch = { name: "fetch", schema_digest: `sha256:${"c".repeat(64)}` };
  const declared = toggleReadOnly(
    toggleReadOnly([], search, true),
    fetch,
    true,
  );
  assert.deepEqual(
    declared.map((tool) => tool.name),
    ["fetch", "search"],
  );
  assert.ok(isDeclaredReadOnly(declared, search));
  // A changed schema is no longer declared until the person checks it again.
  const changed = { ...search, schema_digest: `sha256:${"d".repeat(64)}` };
  assert.ok(!isDeclaredReadOnly(declared, changed));
  assert.deepEqual(toggleReadOnly(declared, changed, true).at(-1), changed);
  assert.deepEqual(toggleReadOnly(declared, search, false), [fetch]);
});
