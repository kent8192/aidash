import assert from "node:assert/strict";
import { test } from "node:test";
import {
  engineKindOf,
  engineObstacle,
  engineOf,
  harnesses,
  payingConnections,
  resolveHarnesses,
  resolveSubscriptionHarnesses,
  workingEngine,
} from "../../src/agents/engine.ts";
import {
  findEntries,
  kindOf,
  nameOf,
  needsAttention,
  personalEntries,
  registrySearch,
} from "../../src/registry/model.ts";
import { matcher } from "../../src/search.ts";
import { bestModelOf } from "../../src/connections/model.ts";
import {
  freeName,
  inferenceConnection,
  providers,
  renewable,
  repairOf,
  takesReturns,
} from "../../src/setup/model.ts";
import { startOf } from "../../src/tasks/start-model.ts";
import {
  agent,
  connection,
  model,
  modelConnection,
  plugin,
  profile,
  script,
  skill,
  uuid,
} from "../../tests/workspace-data.ts";

const anthropic = connection({
  id: uuid(42),
  name: "anthropic",
  provider: "Anthropic",
});
const claude = (connection_id = null) => ({
  kind: "external_acp",
  harness: "claude_code",
  model: null,
  connection_id,
});
const codex = (connection_id = null) => ({
  kind: "external_acp",
  harness: "codex",
  model: null,
  connection_id,
});
const antigravity = (connection_id = null) => ({
  kind: "external_acp",
  harness: "antigravity",
  model: null,
  connection_id,
});
const internal = { kind: "internal_model", model_id: model().id };
const subscriptionHarnesses = ["claude_code", "codex"];
const supply = (kind, given = {}) => ({
  kind,
  models: [],
  connections: [],
  profiles: [],
  harnesses,
  subscriptionHarnesses,
  ...given,
});

test("an External Agent is ready with a sign-in or a paying Connection", () => {
  const signedIn = supply("personal", { profiles: [profile()] });
  assert.equal(engineObstacle(claude(), signedIn), null);
  assert.equal(engineObstacle(claude(), supply("personal")), "sign_in");
  for (const state of ["pending", "needs_reconnection", "revoked"])
    assert.equal(
      engineObstacle(
        claude(),
        supply("personal", { profiles: [profile({ state })] }),
      ),
      "sign_in",
      state,
    );
  // Somebody's own subscription never pays for a Shared Tenant.
  assert.equal(
    engineObstacle(claude(), { ...signedIn, kind: "shared" }),
    "no_connection",
  );
  for (const kind of ["personal", "shared"]) {
    const paid = (state) =>
      engineObstacle(
        claude(anthropic.id),
        supply(kind, { connections: [{ ...anthropic, state }] }),
      );
    assert.equal(paid("active"), null);
    assert.equal(paid("needs_reconnection"), "connection_inactive");
    assert.equal(paid("pending"), "connection_inactive");
    assert.equal(paid("revoked"), "no_connection");
    assert.equal(
      engineObstacle(claude(uuid(99)), supply(kind)),
      "no_connection",
    );
  }
});

test("an External Agent that the server cannot run is never ready", () => {
  const none = { profiles: [profile()], connections: [anthropic] };
  const here = supply("personal", { ...none, harnesses: ["codex"] });
  assert.equal(engineObstacle(claude(), here), "unsupported");
  assert.equal(engineObstacle(claude(anthropic.id), here), "unsupported");
  assert.equal(workingEngine(here), null);
  // Signing in again would not help either.
  assert.equal(repairOf([agent({ engine: claude() })], here), null);
});

test("personal subscriptions check isolation before sign-in and Codex uses ChatGPT Plan", () => {
  // Antigravity subscription works when delegated sandbox is isolated (`subscriptionHarnesses`
  // includes `antigravity`) and requires sign-in until an active Antigravity profile exists.
  const google = connection({
    id: uuid(43),
    name: "google",
    provider: "Google",
  });
  const base = supply("personal", {
    connections: [google],
    profiles: [profile({ harness: "antigravity", state: "active" })],
  });
  assert.equal(engineObstacle(antigravity(), base), "not_isolated");
  assert.equal(engineObstacle(antigravity(google.id), base), null);
  assert.deepEqual(workingEngine(base), antigravity(google.id));
  assert.equal(repairOf([agent({ engine: antigravity() })], base), null);

  const withAgySub = supply("personal", {
    subscriptionHarnesses: ["claude_code", "codex", "antigravity"],
    profiles: [],
  });
  assert.equal(engineObstacle(antigravity(), withAgySub), "sign_in");
  assert.deepEqual(repairOf([agent({ engine: antigravity() })], withAgySub), {
    kind: "sign_in",
    harness: "antigravity",
  });
  const withAgyActive = supply("personal", {
    subscriptionHarnesses: ["claude_code", "codex", "antigravity"],
    profiles: [profile({ harness: "antigravity", state: "active" })],
  });
  assert.equal(engineObstacle(antigravity(), withAgyActive), null);
  assert.deepEqual(workingEngine(withAgyActive), antigravity());

  // Codex subscription checks ChatGPT Plan status rather than external_agent_profiles.
  assert.equal(
    engineObstacle(
      codex(),
      supply("personal", { plan: { enabled: true, connection: null } }),
    ),
    "sign_in",
  );
  assert.equal(
    engineObstacle(
      codex(),
      supply("personal", {
        plan: { enabled: true, connection: { state: "active" } },
      }),
    ),
    null,
  );
  assert.equal(
    engineObstacle(
      codex(),
      supply("personal", {
        plan: {
          enabled: false,
          unavailable: "needs_postgres_secret_store",
          connection: null,
        },
      }),
    ),
    "unsupported",
  );
  // When subscriptionHarnesses excludes a harness, not_isolated precedes sign_in.
  assert.equal(
    engineObstacle(claude(), supply("personal", { subscriptionHarnesses: [] })),
    "not_isolated",
  );
});

test("an internal Agent needs its Model and what pays for it", () => {
  const all = { models: [model()], connections: [modelConnection()] };
  assert.equal(engineObstacle(internal, supply("shared", all)), null);
  assert.equal(engineObstacle(internal, supply("shared")), "no_model");
  assert.equal(
    engineObstacle(internal, supply("shared", { models: [model()] })),
    "no_connection",
  );
  const plan = [model({ source: { kind: "chatgpt_plan" } })];
  assert.equal(
    engineObstacle(internal, supply("personal", { models: plan })),
    null,
  );
  assert.equal(
    engineObstacle(internal, supply("shared", { models: plan })),
    "no_model",
  );
});

test("something that can work is found, own sign-ins first", () => {
  const all = {
    models: [model()],
    connections: [modelConnection(), anthropic],
  };
  assert.deepEqual(workingEngine(supply("shared", all)), claude(anthropic.id));
  assert.deepEqual(
    workingEngine(supply("personal", { ...all, profiles: [profile()] })),
    claude(),
  );
  // A gateway can be set up for a harness, but nobody said that it is.
  const gateway = { models: [model()], connections: [modelConnection()] };
  assert.deepEqual(workingEngine(supply("shared", gateway)), internal);
  assert.equal(workingEngine(supply("shared")), null);

  const { fitting, others } = payingConnections("claude_code", [
    modelConnection(),
    anthropic,
    connection({ state: "pending" }),
  ]);
  assert.deepEqual(fitting, [anthropic]);
  assert.deepEqual(others, [modelConnection()]);
});

test("the Agent form makes one engine or the other", () => {
  const chosen = { model_id: uuid(45), model: " opus ", connection_id: "" };
  assert.deepEqual(engineOf("internal_model", chosen), internal);
  assert.equal(engineOf("internal_model", { ...chosen, model_id: "" }), null);
  assert.deepEqual(engineOf("codex", chosen), {
    kind: "external_acp",
    harness: "codex",
    model: "opus",
    connection_id: null,
  });
  assert.equal(engineKindOf(claude()), "claude_code");
  assert.equal(engineKindOf(internal), "internal_model");
});

const reader = agent();
const critic = agent({
  id: uuid(51),
  name: "Critic",
  engine: claude(uuid(42)),
});
const full = supply("shared", {
  models: [model()],
  connections: [modelConnection(), anthropic],
});
const start = (given) =>
  startOf({
    agents: [reader, critic],
    picked: [],
    supply: full,
    ...given,
  });

test("a Task starts with every Agent unless somebody picks some", () => {
  assert.deepEqual(start({}), {
    kind: "start",
    agents: [reader, critic],
    named: false,
  });
  assert.deepEqual(start({ picked: [reader.id] }), {
    kind: "start",
    agents: [reader],
    named: true,
  });
});

test("an Agent that cannot start does not hold a Task up", () => {
  const broken = {
    ...full,
    connections: [
      modelConnection(),
      { ...anthropic, state: "needs_reconnection" },
    ],
  };
  // It is named, because the server would take both.
  assert.deepEqual(start({ supply: broken }), {
    kind: "start",
    agents: [reader],
    named: true,
  });
  // Who picks it by hand is told what is in its way instead.
  assert.deepEqual(start({ supply: broken, picked: [critic.id] }), {
    kind: "set_up",
    repair: { kind: "credential", connection: broken.connections[1] },
  });
});

test("the first Task needs an engine, and an Agent is made for it", () => {
  assert.deepEqual(start({ agents: [] }), {
    kind: "make_agent",
    engine: claude(anthropic.id),
  });
  assert.deepEqual(start({ agents: [], supply: supply("personal") }), {
    kind: "set_up",
    repair: null,
  });
  // A sign-in that ran out only has to be renewed.
  const own = agent({ engine: claude() });
  const expired = supply("personal", {
    profiles: [profile({ state: "needs_reconnection" })],
  });
  assert.deepEqual(start({ agents: [own], supply: expired }), {
    kind: "set_up",
    repair: { kind: "sign_in", harness: "claude_code" },
  });
  assert.equal(repairOf([reader], supply("shared")), null);
});

test("what the setup makes gets a name that is still free", () => {
  assert.equal(freeName("anthropic", []), "anthropic");
  const taken = [{ name: "Anthropic" }, { name: "anthropic-2" }];
  assert.equal(freeName("anthropic", taken), "anthropic-3");
  assert.equal(freeName("Agent", [{ name: "Agent" }], " "), "Agent 2");
  for (const { host } of providers) assert.match(host, /^[a-z.]+$/);
});

test("a key is asked for in the order in which Aidash uses them", () => {
  assert.deepEqual(
    providers.map(({ id }) => id),
    ["anthropic", "google", "openai", "openrouter"],
  );
  assert.deepEqual(
    providers.map(({ id }) => bestModelOf(id)?.slug),
    [
      "claude-opus-5-6",
      "gemini-4-neon",
      "gpt-6.3-astra",
      "anthropic/claude-opus-5.6",
    ],
  );
  assert.equal(bestModelOf("github"), undefined);
});

test("a key goes into the Connection that lacks one, if it is the same", () => {
  const [provider] = providers;
  const made = inferenceConnection(provider, [{ name: "anthropic" }]);
  assert.equal(made.name, "Anthropic-2");
  const lacking = connection({ ...made, state: "needs_reconnection" });
  assert.equal(renewable(provider, [connection(), lacking]), lacking);
  for (const other of [
    { state: "active" },
    { state: "revoked" },
    { destinations: ["proxy.example.test"] },
    { workspace_scope: { kind: "selected", workspace_ids: [uuid(10)] } },
    { provider: "openai" },
  ])
    assert.equal(renewable(provider, [{ ...lacking, ...other }]), undefined);
});

test("a provider sends the browser back to a safe address or to this computer", () => {
  const at = (address) => takesReturns(new URL(address));
  assert.equal(at("https://aidash.example.test/t/x"), true);
  assert.equal(at("http://localhost:19461/"), true);
  assert.equal(at("http://127.0.0.1:19461/"), false);
  assert.equal(at("http://aidash.lan/"), false);
});

const entry = (kind, item) => ({ kind, id: item.id, item });
const entries = [
  entry("models", model()),
  entry("scripts", script()),
  entry("connections", connection()),
  entry("agents", critic),
  entry("agents", reader),
  entry("skills", skill()),
  entry("plugins", plugin()),
  ...personalEntries([profile()], subscriptionHarnesses, null),
];

test("the Registry is one list that finds things by what they are", () => {
  const names = (query, kind) => findEntries(entries, query, kind).map(nameOf);
  assert.deepEqual(names("", undefined), [
    "Critic",
    "Reader",
    "cite-sources",
    "book-skills",
    "count-papers v1",
    "Claude Code",
    "ChatGPT Plan",
    "GitHub",
    "GPT-6.3",
  ]);
  // By name, by engine, by what is inside, by language, by account.
  assert.deepEqual(names("claude"), ["Critic", "Claude Code"]);
  assert.deepEqual(names("read-a-book"), ["book-skills"]);
  assert.deepEqual(names("python"), ["count-papers v1"]);
  assert.deepEqual(names("openai plan"), ["ChatGPT Plan"]);
  // Own sign-ins stand with the Connections: both pay for Runs.
  assert.deepEqual(names("", "connections"), [
    "Claude Code",
    "ChatGPT Plan",
    "GitHub",
  ]);
  assert.equal(kindOf(entries.at(-1)), "connections");
  // Claude Code and Antigravity have personal OAuth profile entries when offered; Codex uses ChatGPT Plan.
  assert.equal(personalEntries([], subscriptionHarnesses, undefined).length, 1);
  assert.deepEqual(
    personalEntries([], ["claude_code", "codex", "antigravity"], undefined).map(
      nameOf,
    ),
    ["Claude Code", "Antigravity"],
  );
  // One that cannot run is offered to nobody, but a stored Claude Code sign-in stays.
  const shown = personalEntries([profile()], ["codex"], undefined);
  assert.deepEqual(shown.map(nameOf), ["Claude Code"]);
  assert.deepEqual(personalEntries([], [], undefined), []);
});

test("what needs a person stands out, and what was never set up does not", () => {
  const needs = (one, given = full) => needsAttention(one, given);
  assert.equal(needs(entry("agents", reader)), false);
  assert.equal(needs(entry("agents", reader), supply("shared")), true);
  assert.equal(needs(entry("agents", reader), undefined), false);
  assert.equal(needs(entry("models", model()), supply("shared")), true);
  for (const [state, wanted] of [
    ["active", false],
    ["pending", true],
    ["needs_reconnection", true],
    ["revoked", false],
  ])
    assert.equal(
      needs(entry("connections", connection({ state }))),
      wanted,
      state,
    );
  const signIn = (item) => ({ kind: "sign_in", id: "codex", item });
  assert.equal(needs(signIn(null)), false);
  assert.equal(needs(signIn(profile({ state: "needs_reconnection" }))), true);
  const plan = (state) => ({
    kind: "plan",
    id: "chatgpt_plan",
    item: { connection: state && { state } },
  });
  assert.equal(needs(plan(null)), false);
  assert.equal(needs(plan("active")), false);
  assert.equal(needs(plan("needs_reconnection")), true);
  assert.equal(needs(entry("plugins", plugin())), false);
});

test("the address of the Registry names a kind, a row or an Artifact", () => {
  assert.deepEqual(registrySearch({ kind: "agents", item: uuid(50) }), {
    kind: "agents",
    item: uuid(50),
  });
  assert.deepEqual(registrySearch({ kind: "people", item: 3 }), {});
  const promoted = {
    kind: "plugins",
    workspace: uuid(11),
    task: uuid(20),
    artifact: uuid(501),
    version: 1,
  };
  assert.deepEqual(registrySearch(promoted), promoted);
});

test("a search takes its words in any order", () => {
  const finds = (query, ...texts) => matcher(query)(...texts);
  assert.equal(finds("", "anything"), true);
  assert.equal(finds("  PAPER  compare ", "Compare three papers"), true);
  assert.equal(finds("compare lab", "Compare papers", "Kestrel Lab"), true);
  assert.equal(finds("compare four", "Compare three papers"), false);
  // Two texts side by side never make a word together.
  assert.equal(finds("ab", "a", "b"), false);
  assert.equal(finds("x", null, undefined), false);
});

test("M-R3-03: Tenant Registry uses Tenant capability even when a gateway-less Workspace is remembered", () => {
  const session = {
    harnesses: ["claude_code", "codex", "antigravity"],
    subscription_harnesses: [],
  };
  // Personal Tenant owns Workspace A (has gateway) and Workspace B (no gateway).
  const tenant = {
    harnesses: ["claude_code", "codex", "antigravity"],
    subscription_harnesses: ["claude_code", "codex"],
  };
  const wsWithGateway = {
    harnesses: ["claude_code", "codex", "antigravity"],
    subscription_harnesses: ["claude_code", "codex"],
  };
  const wsWithoutGateway = {
    harnesses: [],
    subscription_harnesses: [],
  };

  // Tenant scope (Registry / sign-in / Setup) MUST ignore remembered wsWithoutGateway.
  const tenantHarnesses = resolveHarnesses(
    session,
    tenant,
    wsWithoutGateway,
    "tenant",
  );
  const tenantSubs = resolveSubscriptionHarnesses(
    session,
    tenant,
    wsWithoutGateway,
    "tenant",
  );
  assert.deepEqual(tenantHarnesses, ["claude_code", "codex", "antigravity"]);
  assert.deepEqual(tenantSubs, ["claude_code", "codex"]);

  const entries = personalEntries([], tenantSubs, null);
  assert.equal(
    entries.some((e) => e.kind === "sign_in" && e.id === "claude_code"),
    true,
    "first-time Claude Code sign-in must stay visible in Tenant Registry despite remembered gateway-less Workspace",
  );

  // Workspace scope (Task workforce execution) MUST enforce the selected Workspace's isolation.
  assert.deepEqual(
    resolveHarnesses(session, tenant, wsWithoutGateway, "workspace"),
    [],
  );
  assert.deepEqual(
    resolveSubscriptionHarnesses(
      session,
      tenant,
      wsWithoutGateway,
      "workspace",
    ),
    [],
  );
  assert.deepEqual(
    resolveHarnesses(session, tenant, wsWithGateway, "workspace"),
    ["claude_code", "codex", "antigravity"],
  );
  assert.deepEqual(
    resolveSubscriptionHarnesses(session, tenant, wsWithGateway, "workspace"),
    ["claude_code", "codex"],
  );
});
