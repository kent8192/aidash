import assert from "node:assert/strict";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { call } from "../../tests/workspace-data.ts";
import { bundleForTest } from "../bundle-for-test.mjs";

/** The API and its queries on a transport that only writes down requests. */
const {
  api,
  keepOnly,
  path,
  queries,
  QueryClient,
  QueryObserver,
  refreshRegistry,
  registry,
  requests,
  respond,
  retryRead,
} = await bundleForTest(import.meta.url, {
  alias: {
    "@slots/plan-connections": fileURLToPath(
      new URL("../../src/slots/plan-connections.ts", import.meta.url),
    ),
  },
  stdin: {
    resolveDir: fileURLToPath(new URL("../../src", import.meta.url)),
    contents: `
      export {api, path} from "./api/client";
      export {
        keepOnly, queries, refreshRegistry, registry, retryRead
      } from "./api/queries";
      export {QueryClient, QueryObserver} from "@tanstack/react-query";
      export {requests, respond} from "./transport";
    `,
  },
  plugins: [
    {
      name: "transport",
      setup(build) {
        build.onResolve({ filter: /^\.\.?\/transport$/ }, () => ({
          path: "transport",
          namespace: "fixture",
        }));
        build.onLoad({ filter: /.*/, namespace: "fixture" }, () => ({
          contents: `
            export const requests = [];
            const nothing = Object.assign([], { models: [] });
            let answer = async () => nothing;
            export const respond = (next) => { answer = next; };
            export const apiFetch = (url, options = {}) => {
              requests.push({ url, ...options });
              return answer(url, options);
            };
            export const authenticatedFetch = apiFetch;`,
        }));
      },
    },
  ],
});

const accepted = { history_disclosure_accepted: true };
const goal = { text: "Compare four papers.", expected_revision: 1 };
const claim = {
  resource_kind: "paper",
  resource_key: "paper-2.pdf",
  input_version: "sha256:1",
};
const renewal = { claim_generation: 1, progress_fingerprint: "page-12" };
const submission = {
  goal_revision: 1,
  answer_text: "The second paper.",
  artifact_versions: [{ artifact_id: "a1", version: 2 }],
  replaces_candidate_id: "c1",
};
const consent = { kind: "consent", decision: "approve", call: call() };
const note = { title: "Style", body: "Numbers", tags: [] };
const trial = { components: [{ skill: "read-a-book" }], calls: [] };
const promoted = {
  source: { kind: "artifact", artifact_id: "a1", version: 2 },
  workspace_id: "w",
};
const data = { files: [], expected_version: 3 };
const record = { data: { title: "Paper" }, idempotency_key: "k" };
const edit = {
  patch: { title: "Paper 1" },
  expected_version: 4,
  idempotency_key: "k",
};
const invocation = { version: "1", input: null, idempotency_key: "k" };
const prompt = { prompt: "/agent a critic" };
const callback = { callback_url: "http://localhost:1455/callback?code=x" };
const t = "/api/tenants/t";
const w = "/api/workspaces/w";
const plan = `${t}/plan-connections/chatgpt`;
const profile = `${t}/external-agent-profiles/claude_code`;
const sessions = `${t}/configurator/sessions`;
const task = `${w}/tasks/x`;
const records = `${w}/collections/papers/records`;

/** Every call with what it must send, in the order of the API contract. */
const calls = [
  ["session.get", [], "GET /api/session"],
  ["mcpClients.list", [], "GET /api/mcp-clients"],
  [
    "mcpClients.update",
    ["c", { selected_tenant_ids: ["t"] }],
    "PATCH /api/mcp-clients/c",
  ],
  ["mcpClients.remove", ["c"], "DELETE /api/mcp-clients/c"],
  [
    "inbox.revision",
    [{ workspace_id: "w", task_id: "x", id: "i" }],
    `GET ${task}/improvements/i`,
  ],
  [
    "inbox.resolve",
    [{ tenant_id: "t", id: "i" }, { decline: true }],
    `POST ${t}/improvements/i`,
  ],
  ["inbox.proposal", ["w", "x", "p"], `GET ${task}/proposals/p`],
  [
    "inbox.decide",
    ["w", "x", "p", { decline: true }],
    `POST ${task}/proposals/p`,
  ],
  ["inbox.get", [], "GET /api/inbox"],
  ["tenants.list", [], "GET /api/tenants"],
  ["tenants.create", [{ label: "Lab" }], "POST /api/tenants"],
  ["tenants.get", ["t"], `GET ${t}`],
  ["tenants.update", ["t", { label: "Lab" }], `PATCH ${t}`],
  ["tenants.remove", ["t"], `DELETE ${t}`],
  ["dependencyPolicy.get", ["t"], `GET ${t}/dependency-policy`],
  [
    "dependencyPolicy.update",
    [
      "t",
      {
        expected_revision: 0,
        policy: {
          inspect_before_install: false,
          require_known_licenses: false,
          banned_licenses: [],
          banned_packages: [],
          blocked_advisories: [],
        },
      },
    ],
    `PUT ${t}/dependency-policy`,
  ],
  ["dependencyPolicy.exportToml", ["t"], `GET ${t}/dependency-policy/toml`],
  [
    "dependencyPolicy.importToml",
    ["t", { expected_revision: 0, toml: "" }],
    `POST ${t}/dependency-policy/toml`,
  ],
  [
    "dependencyPolicy.grantException",
    [
      "t",
      {
        rule: { kind: "sources" },
        scope: {
          subject: "agent_plugin",
          target: { kind: "source", url: "https://pypi.org" },
        },
        reason: "ok",
        expires_at: "2026-06-01T00:00:00Z",
      },
    ],
    `POST ${t}/dependency-policy/exceptions`,
  ],
  [
    "dependencyPolicy.revokeException",
    ["t", "e"],
    `DELETE ${t}/dependency-policy/exceptions/e`,
  ],
  ["audit.page", ["t"], `GET ${t}/audit`],
  ["images.list", ["t"], `GET ${t}/images`],
  ["images.get", ["t", "i"], `GET ${t}/images/i`],
  [
    "images.register",
    ["t", { name: "py", reference: "ghcr.io/org/py:1" }],
    `POST ${t}/images`,
  ],
  ["images.remove", ["t", "i"], `DELETE ${t}/images/i`],
  ["images.retry", ["t", "i"], `POST ${t}/images/i/retry`],
  ["images.inspection", ["t", "i"], `GET ${t}/images/i/inspection`],
  ["images.sbom", ["t", "i"], `GET ${t}/images/i/sbom`],
  ["images.recheck", ["t", "i"], `POST ${t}/images/i/recheck`],
  [
    "workspaceImages.approve",
    ["w", "i", { digest: "sha256:a", acknowledge: [] }],
    `PUT ${w}/images/i/approval`,
  ],
  ["workspaceImages.withdraw", ["w", "i"], `DELETE ${w}/images/i/approval`],
  ["tenantMembers.list", ["t"], `GET ${t}/members`],
  [
    "tenantMembers.setRole",
    ["t", "i", { role: "admin" }],
    `PATCH ${t}/members/i`,
  ],
  ["tenantMembers.remove", ["t", "i"], `DELETE ${t}/members/i`],
  [
    "invitations.create",
    ["t", { role: "member", workspace_ids: ["w"], ...accepted }],
    `POST ${t}/invitations`,
  ],
  ["invitations.get", ["token"], "GET /api/invitations/token"],
  [
    "invitations.accept",
    ["token", accepted],
    "POST /api/invitations/token/accept",
  ],
  ["connections.list", ["t"], `GET ${t}/connections`],
  ["connections.create", ["t", { name: "GitHub" }], `POST ${t}/connections`],
  [
    "connections.update",
    ["t", "c", { name: "GitHub" }],
    `PATCH ${t}/connections/c`,
  ],
  ["connections.remove", ["t", "c"], `DELETE ${t}/connections/c`],
  [
    "connections.setSecret",
    ["t", "c", { credential: "example-value", destinations: ["a.test"] }],
    `POST ${t}/connections/c/secret`,
  ],
  ["plan.status", ["t"], `GET ${plan}`],
  [
    "plan.authorize",
    ["t", { port: 1455 }],
    `PUT ${plan}`,
    { step: "authorize", port: 1455 },
  ],
  [
    "plan.complete",
    ["t", callback],
    `PUT ${plan}`,
    { step: "complete", ...callback },
  ],
  [
    "plan.receive",
    ["t", { attempt_id: "a" }],
    `PUT ${plan}`,
    { step: "receive", attempt_id: "a" },
  ],
  ["plan.disconnect", ["t", { expected_revision: 2 }], `DELETE ${plan}`],
  ["profiles.list", ["t"], `GET ${t}/external-agent-profiles`],
  ["profiles.signIn", ["t", "claude_code"], `POST ${profile}/sign-in`],
  [
    "profiles.callback",
    ["t", "claude_code", callback],
    `POST ${profile}/callback`,
  ],
  ["profiles.remove", ["t", "claude_code"], `DELETE ${profile}`],
  ["models.list", ["t"], `GET ${t}/models`],
  ["models.create", ["t", { slug: "m" }], `POST ${t}/models`],
  ["models.remove", ["t", "m"], `DELETE ${t}/models/m`],
  ["skills.list", ["t"], `GET ${t}/skills`],
  ["skills.create", ["t", { name: "s" }], `POST ${t}/skills`],
  ["skills.update", ["t", "s", { name: "s" }], `PATCH ${t}/skills/s`],
  ["skills.remove", ["t", "s"], `DELETE ${t}/skills/s`],
  ["agents.list", ["t"], `GET ${t}/agents`],
  ["agents.create", ["t", { name: "A" }], `POST ${t}/agents`],
  ["agents.update", ["t", "a", { name: "A" }], `PATCH ${t}/agents/a`],
  ["agents.remove", ["t", "a"], `DELETE ${t}/agents/a`],
  ["plugins.list", ["t"], `GET ${t}/plugins`],
  ["plugins.create", ["t", promoted], `POST ${t}/plugins`],
  ["plugins.test", ["t", "p", trial], `POST ${t}/plugins/p/test`],
  [
    "plugins.enable",
    ["t", "p", { keeps_data: false }],
    `POST ${t}/plugins/p/enable`,
  ],
  ["plugins.disable", ["t", "p"], `POST ${t}/plugins/p/disable`],
  ["plugins.data", ["w", "a", "p"], `GET ${w}/plugin-data/a/p`],
  ["plugins.saveData", ["w", "a", "p", data], `PUT ${w}/plugin-data/a/p`],
  ["scripts.list", ["t"], `GET ${t}/scripts`],
  ["scripts.create", ["t", { name: "s" }], `POST ${t}/scripts`],
  ["scripts.update", ["t", "s", { name: "s" }], `PATCH ${t}/scripts/s`],
  ["scripts.remove", ["t", "s"], `DELETE ${t}/scripts/s`],
  ["scripts.invoke", ["w", "s", invocation], `POST ${w}/scripts/s/invoke`],
  ["configurator.status", ["t"], `GET ${t}/configurator/status`],
  [
    "configurator.chooseModel",
    ["t", { model_id: "m" }],
    `PUT ${t}/configurator/model`,
  ],
  ["configurator.sessions", ["t"], `GET ${sessions}`],
  ["configurator.start", ["t", { title: "Lab" }], `POST ${sessions}`],
  ["configurator.session", ["t", "s"], `GET ${sessions}/s`],
  [
    "configurator.say",
    ["t", "s", prompt],
    `POST ${sessions}/s/messages`,
    prompt,
    { Accept: "text/event-stream" },
  ],
  ["workspaces.list", [], "GET /api/workspaces"],
  ["workspaces.ofTenant", ["t"], `GET ${t}/workspaces`],
  ["workspaces.create", ["t", { label: "R" }], `POST ${t}/workspaces`],
  ["workspaces.get", ["w"], `GET ${w}`],
  ["workspaces.update", ["w", { dreaming_enabled: true }], `PATCH ${w}`],
  ["workspaces.remove", ["w"], `DELETE ${w}`],
  ["workspaces.join", ["w", accepted], `POST ${w}/join`],
  ["members.list", ["w"], `GET ${w}/members`],
  [
    "members.add",
    ["w", { identity_id: "i", ...accepted }],
    `POST ${w}/members`,
  ],
  ["members.remove", ["w", "i"], `DELETE ${w}/members/i`],
  ["available.connections", ["w"], `GET ${w}/connections`],
  ["available.models", ["w"], `GET ${w}/models`],
  ["available.skills", ["w"], `GET ${w}/skills`],
  ["available.agents", ["w"], `GET ${w}/agents`],
  ["available.plugins", ["w"], `GET ${w}/plugins`],
  ["available.scripts", ["w"], `GET ${w}/scripts`],
  ["available.images", ["w"], `GET ${w}/images`],
  ["files.list", ["w"], `GET ${w}/files`],
  ["files.create", ["w", { upload_id: "u", path: "a.md" }], `POST ${w}/files`],
  ["files.content", ["w", "f", 2], `GET ${w}/files/f/versions/2/content`],
  ["artifacts.list", ["w", "x"], `GET ${task}/artifacts`],
  [
    "artifacts.publish",
    ["w", "x", { upload_id: "u", name: "a.md" }],
    `POST ${task}/artifacts`,
  ],
  [
    "artifacts.content",
    ["w", "a", 2],
    `GET ${w}/artifacts/a/versions/2/content`,
  ],
  ["tasks.list", ["w"], `GET ${w}/tasks`],
  [
    "tasks.create",
    ["w", { request: "Compare.", initial_participants: 3 }],
    `POST ${w}/tasks`,
  ],
  ["tasks.get", ["w", "x"], `GET ${task}`],
  ["tasks.reviseGoal", ["w", "x", goal], `POST ${task}/goal`],
  ["tasks.stop", ["w", "x"], `POST ${task}/stop`],
  ["tasks.stopRun", ["w", "x", "r"], `POST ${task}/runs/r/stop`, {}],
  ["tasks.pauseRun", ["w", "x", "r"], `POST ${task}/runs/r/pause`, {}],
  ["tasks.resumeRun", ["w", "x", "r"], `POST ${task}/runs/r/resume`, {}],
  ["tasks.redoRun", ["w", "x", "r"], `POST ${task}/runs/r/redo`, {}],
  [
    "tasks.acknowledgeRunAlert",
    ["w", "x", "r", { kind: "run_stalled" }],
    `POST ${task}/runs/r/alerts/acknowledge`,
  ],
  ["tasks.activityDetail", ["w", "x", "a"], `GET ${task}/activities/a`],
  ["tasks.timeline", ["w", "x"], `GET ${task}/timeline`],
  [
    "tasks.events",
    ["w", "x", "4/9/ab"],
    `GET ${task}/events`,
    undefined,
    { Accept: "text/event-stream", "Last-Event-ID": "4/9/ab" },
  ],
  ["monitoring.read", ["w", 360], `GET ${w}/monitoring?window_minutes=360`],
  ["messages.list", ["w", "x"], `GET ${task}/messages`],
  ["messages.board", ["w", "x"], `GET ${task}/messages?view=board`],
  ["messages.create", ["w", "x", { body: "Hi" }], `POST ${task}/messages`],
  ["claims.list", ["w", "x"], `GET ${task}/claims`],
  ["claims.acquire", ["w", "x", claim], `POST ${task}/claims`],
  ["claims.renew", ["w", "x", "c", renewal], `POST ${task}/claims/c/renew`],
  [
    "claims.release",
    ["w", "x", "c", { claim_generation: 1 }],
    `POST ${task}/claims/c/release`,
  ],
  ["candidates.list", ["w", "x"], `GET ${task}/candidates`],
  ["candidates.submit", ["w", "x", submission], `POST ${task}/candidates`],
  ["candidates.judgments", ["w", "x"], `GET ${task}/judgments`],
  ["approvals.list", ["w"], `GET ${w}/approvals`],
  ["approvals.respond", ["w", "y", consent], `POST ${w}/approvals/y/respond`],
  ["memory.policy", ["w"], `GET ${w}/memory/policy`],
  [
    "memory.updatePolicy",
    ["w", { max_hops: 4, equivalents: [], rejected: [] }],
    `PATCH ${w}/memory/policy`,
  ],
  [
    "memory.search",
    ["w", "cats & dogs"],
    `GET ${w}/memory/search?q=cats%20%26%20dogs`,
  ],
  ["memory.list", ["w"], `GET ${w}/memory/notes`],
  ["memory.create", ["w", note], `POST ${w}/memory/notes`],
  [
    "memory.update",
    ["w", "n", { ...note, expected_revision: 2 }],
    `PATCH ${w}/memory/notes/n`,
  ],
  ["memory.remove", ["w", "n"], `DELETE ${w}/memory/notes/n`],
  ["collections.list", ["w"], `GET ${w}/collections`],
  ["collections.create", ["w", { slug: "papers" }], `POST ${w}/collections`],
  ["collections.records", ["w", "papers"], `GET ${records}`],
  [
    "collections.allRecords",
    ["w", "papers"],
    `GET ${records}?limit=500&offset=0`,
  ],
  [
    "collections.createRecord",
    ["w", "papers", record],
    `POST ${records}`,
    { ...record, expected_version: 0 },
  ],
  [
    "collections.updateRecord",
    ["w", "papers", "r", edit],
    `PATCH ${records}/r`,
  ],
  ["duties.list", ["w"], `GET ${w}/duties`],
  ["duties.create", ["w", { title: "D" }], `POST ${w}/duties`],
  ["duties.enable", ["w", "d", { title: "D" }], `POST ${w}/duties/d/enable`],
  ["duties.stop", ["w", "d"], `POST ${w}/duties/d/stop`],
  ["duties.takeOver", ["w", "d"], `POST ${w}/duties/d/takeover`],
  [
    "duties.consentInAdvance",
    ["w", "d", { target: "example/papers#1" }],
    `POST ${w}/duties/d/advance-consents`,
  ],
  ["usage.get", ["w"], `GET ${w}/usage`],
  // The Preview gateway serves these; the Workspace contract names none.
  ["livePreview.availability", [], "GET /api/previews/availability"],
  ["livePreview.status", ["r"], "GET /api/executions/r/live-preview"],
  ["livePreview.stop", ["r"], "POST /api/executions/r/live-preview/stop"],
  [
    "livePreview.ticket",
    ["l"],
    "POST /api/previews/live-tickets",
    { live_preview_id: "l" },
  ],
];

const names = (groups) =>
  Object.entries(groups).flatMap(([group, entries]) =>
    Object.keys(entries).map((name) => `${group}.${name}`),
  );

test("each call sends one request, exactly as the contract lists it", async () => {
  assert.deepEqual(
    calls.map(([name]) => name),
    names(api),
  );
  for (const [name, args, route, body = args.at(-1), headers] of calls) {
    const [group, method] = name.split(".");
    const [verb] = route.split(" ");
    const { signal } = new AbortController();
    const read = verb === "GET";
    requests.length = 0;
    await api[group][method](...args, ...(read ? [{ signal }] : []));
    assert.equal(requests.length, 1, name);
    const [sent] = requests;
    assert.equal(`${sent.method ?? "GET"} ${sent.url}`, route, name);
    // A read ends with the screen that asked for it.
    assert.equal(sent.signal, read ? signal : undefined, name);
    const expected = !read && typeof body === "object" ? body : undefined;
    assert.deepEqual(sent.body && JSON.parse(sent.body), expected, name);
    assert.deepEqual(
      sent.headers ?? {},
      { ...headers, ...(expected && { "Content-Type": "application/json" }) },
      name,
    );
  }
});

test("a stream starts from the beginning when nothing of it was seen", async () => {
  requests.length = 0;
  await api.tasks.events("w", "x", null);
  assert.deepEqual(requests[0].headers, { Accept: "text/event-stream" });
});

test("one page of a Collection can be asked for by itself", async () => {
  requests.length = 0;
  await api.collections.records("w", "papers", { limit: 20, offset: 140 });
  await api.collections.records("w", "papers", { offset: 0 });
  assert.deepEqual(
    requests.map(({ url }) => url),
    [`${records}?limit=20&offset=140`, `${records}?offset=0`],
  );
});

test("a value stays inside its own part of the address", () => {
  assert.equal(
    path`/api/workspaces/${"a/../b"}/x?q=${"1&y=2#z"}`,
    "/api/workspaces/a%2F..%2Fb/x?q=1%26y%3D2%23z",
  );
});

const refused = (status) =>
  Object.assign(new Error("refused"), {
    status,
    responseReceived: true,
    detail: {},
  });

test("only a 401 means that nobody is signed in", async () => {
  const signedIn = () => queries.session().queryFn({});
  respond(() => Promise.reject(refused(401)));
  assert.equal(await signedIn(), null);
  respond(() => Promise.reject(refused(503)));
  await assert.rejects(signedIn(), /refused/);
  respond(() => Promise.reject(new TypeError("offline")));
  await assert.rejects(signedIn(), /offline/);
});

test("a read is tried again after a failure, not after a refusal", () => {
  assert.equal(retryRead(0, refused(503)), true);
  assert.equal(retryRead(0, new TypeError("offline")), true);
  assert.equal(retryRead(1, refused(503)), false);
  for (const status of [401, 403, 404, 409])
    assert.equal(retryRead(0, refused(status)), false, String(status));
});

test("another place drops what was read in the last one, and only that", async () => {
  const client = new QueryClient();
  const keep = [
    queries.tenants(),
    queries.workspaces(),
    queries.tenant("t"),
    queries.tasks("w"),
  ];
  const drop = [
    queries.tenant("left"),
    registry.agents("left"),
    queries.tasks("left"),
    queries.artifactContent("left", "a", 1),
  ];
  for (const { queryKey } of [...keep, ...drop])
    client.setQueryData(queryKey, ["private"]);
  let finish;
  respond(() => new Promise((resolve) => (finish = resolve)));
  requests.length = 0;
  const files = queries.files("left");
  const ended = assert.rejects(client.fetchQuery(files));

  keepOnly(client, { tenant: "t", workspace: "w" });
  await ended;
  assert.equal(requests[0].signal.aborted, true);
  finish(["too late"]);
  await new Promise((resolve) => setImmediate(resolve));
  for (const { queryKey } of [...drop, files])
    assert.equal(client.getQueryData(queryKey), undefined, String(queryKey));
  for (const { queryKey } of keep)
    assert.deepEqual(
      client.getQueryData(queryKey),
      ["private"],
      String(queryKey),
    );
  client.clear();
});

test("moving within a Tenant keeps what its Workspaces read", () => {
  const client = new QueryClient();
  const keep = [
    queries.tenant("t"),
    queries.tasks("w"),
    queries.tasks("beside"),
    queries.tenants(),
  ];
  const drop = [
    queries.tenant("left"),
    registry.agents("left"),
    queries.tasks("elsewhere"),
  ];
  for (const { queryKey } of [...keep, ...drop])
    client.setQueryData(queryKey, ["read"]);
  const kept = (all) =>
    all.map(({ queryKey }) => client.getQueryData(queryKey) !== undefined);
  const tenantWorkspaces = new Set(["w", "beside"]);
  // The inbox and the Registry have no Workspace of their own.
  for (const workspace of ["w", null, "beside"]) {
    keepOnly(client, { tenant: "t", workspace, tenantWorkspaces });
    assert.deepEqual(kept(keep), [true, true, true, true], String(workspace));
    assert.deepEqual(kept(drop), [false, false, false], String(workspace));
  }
  keepOnly(client, {
    tenant: "other",
    workspace: "x",
    tenantWorkspaces: new Set(["x"]),
  });
  assert.deepEqual(kept(keep), [false, false, false, true]);
  client.clear();
});

test("what a part of the screen still shows stays until it goes", () => {
  const client = new QueryClient();
  const usage = queries.usage("other");
  client.setQueryData(usage.queryKey, ["shown"]);
  const close = new QueryObserver(client, {
    ...usage,
    staleTime: Infinity,
    refetchInterval: false,
  }).subscribe(() => {});
  const place = { tenant: "t", workspace: null };
  keepOnly(client, place);
  assert.deepEqual(client.getQueryData(usage.queryKey), ["shown"]);
  close();
  keepOnly(client, place);
  assert.equal(client.getQueryData(usage.queryKey), undefined);
  client.clear();
});

test("a change to the Registry is read again wherever it is used", async () => {
  const client = new QueryClient();
  const changed = [registry.agents("t"), queries.agents("w")];
  const same = [
    registry.agents("other"),
    registry.models("t"),
    queries.models("w"),
    queries.tasks("w"),
  ];
  for (const { queryKey } of [...changed, ...same])
    client.setQueryData(queryKey, []);
  await refreshRegistry(client, "t", "agents");
  const stale = ({ queryKey }) => client.getQueryState(queryKey).isInvalidated;
  assert.deepEqual(changed.map(stale), [true, true]);
  assert.deepEqual(same.map(stale), [false, false, false, false]);
  client.clear();
});
