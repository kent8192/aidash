import assert from "node:assert/strict";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { call } from "../../tests/workspace-data.ts";
import { bundleForTest } from "../bundle-for-test.mjs";

/** The API and its queries on a transport that only writes down requests. */
const {
  api,
  forgetWorkspace,
  path,
  queries,
  QueryClient,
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
      export {forgetWorkspace, queries, retryRead} from "./api/queries";
      export {QueryClient} from "@tanstack/react-query";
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
            let answer = async () => ({ models: [] });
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
const source = { kind: "artifact", artifact_id: "a1", version: 2 };
const data = { files: [], expected_version: 3 };
const record = { data: { title: "Paper" }, idempotency_key: "k" };
const edit = {
  patch: { title: "Paper 1" },
  expected_version: 4,
  idempotency_key: "k",
};
const invocation = { version: "1", input: null, idempotency_key: "k" };
const plan = "/api/workspaces/w/plan-connections/chatgpt";
const task = "/api/workspaces/w/tasks/t";

/** Every call with what it must send, in the order of the API contract. */
const calls = [
  ["session.get", [], "GET /api/session"],
  ["workspaces.list", [], "GET /api/workspaces"],
  ["workspaces.create", [{ label: "R" }], "POST /api/workspaces"],
  ["workspaces.get", ["w"], "GET /api/workspaces/w"],
  [
    "workspaces.update",
    ["w", { dreaming_enabled: true }],
    "PATCH /api/workspaces/w",
  ],
  ["workspaces.remove", ["w"], "DELETE /api/workspaces/w"],
  [
    "workspaces.transferOwnership",
    ["w", { new_owner_identity_id: "i" }],
    "POST /api/workspaces/w/transfer-ownership",
  ],
  ["members.list", ["w"], "GET /api/workspaces/w/members"],
  [
    "members.invite",
    ["w", { email: "ito@example.test", ...accepted }],
    "POST /api/workspaces/w/invitations",
  ],
  ["members.accept", ["token", accepted], "POST /api/invitations/token/accept"],
  ["members.remove", ["w", "i"], "DELETE /api/workspaces/w/members/i"],
  ["connections.list", ["w"], "GET /api/workspaces/w/connections"],
  [
    "connections.create",
    ["w", { name: "GitHub" }],
    "POST /api/workspaces/w/connections",
  ],
  ["connections.remove", ["w", "c"], "DELETE /api/workspaces/w/connections/c"],
  ["plan.status", ["w"], `GET ${plan}`],
  [
    "plan.authorize",
    ["w", { port: 1455 }],
    `PUT ${plan}`,
    { step: "authorize", port: 1455 },
  ],
  [
    "plan.complete",
    ["w", { callback_url: "http://localhost:1455/auth/callback" }],
    `PUT ${plan}`,
    { step: "complete", callback_url: "http://localhost:1455/auth/callback" },
  ],
  [
    "plan.receive",
    ["w", { attempt_id: "a" }],
    `PUT ${plan}`,
    { step: "receive", attempt_id: "a" },
  ],
  ["plan.disconnect", ["w", { expected_revision: 2 }], `DELETE ${plan}`],
  ["models.list", ["w"], "GET /api/workspaces/w/models"],
  ["models.create", ["w", { slug: "m" }], "POST /api/workspaces/w/models"],
  ["agents.list", ["w"], "GET /api/workspaces/w/agents"],
  ["agents.create", ["w", { name: "A" }], "POST /api/workspaces/w/agents"],
  ["skills.list", ["w"], "GET /api/workspaces/w/skills"],
  ["skills.create", ["w", { name: "s" }], "POST /api/workspaces/w/skills"],
  ["plugins.list", ["w"], "GET /api/workspaces/w/plugins"],
  ["plugins.create", ["w", { source }], "POST /api/workspaces/w/plugins"],
  ["plugins.test", ["w", "p", trial], "POST /api/workspaces/w/plugins/p/test"],
  [
    "plugins.enable",
    ["w", "p", { keeps_data: false }],
    "POST /api/workspaces/w/plugins/p/enable",
  ],
  ["plugins.data", ["w", "a", "p"], "GET /api/workspaces/w/plugin-data/a/p"],
  [
    "plugins.saveData",
    ["w", "a", "p", data],
    "PUT /api/workspaces/w/plugin-data/a/p",
  ],
  ["files.list", ["w"], "GET /api/workspaces/w/files"],
  [
    "files.create",
    ["w", { upload_id: "u", path: "a.md" }],
    "POST /api/workspaces/w/files",
  ],
  ["artifacts.list", ["w", "t"], `GET ${task}/artifacts`],
  [
    "artifacts.publish",
    ["w", "t", { upload_id: "u", name: "a.md" }],
    `POST ${task}/artifacts`,
  ],
  [
    "artifacts.content",
    ["w", "a", 2],
    "GET /api/workspaces/w/artifacts/a/versions/2/content",
  ],
  ["tasks.list", ["w"], "GET /api/workspaces/w/tasks"],
  [
    "tasks.create",
    ["w", { request: "Compare.", initial_participants: 3 }],
    "POST /api/workspaces/w/tasks",
  ],
  ["tasks.get", ["w", "t"], `GET ${task}`],
  ["tasks.reviseGoal", ["w", "t", goal], `POST ${task}/goal`],
  ["tasks.stop", ["w", "t"], `POST ${task}/stop`],
  ["messages.list", ["w", "t"], `GET ${task}/messages`],
  ["messages.board", ["w", "t"], `GET ${task}/messages?view=board`],
  ["messages.create", ["w", "t", { body: "Hi" }], `POST ${task}/messages`],
  ["claims.list", ["w", "t"], `GET ${task}/claims`],
  ["claims.acquire", ["w", "t", claim], `POST ${task}/claims`],
  ["claims.renew", ["w", "t", "c", renewal], `POST ${task}/claims/c/renew`],
  [
    "claims.release",
    ["w", "t", "c", { claim_generation: 1 }],
    `POST ${task}/claims/c/release`,
  ],
  ["candidates.list", ["w", "t"], `GET ${task}/candidates`],
  ["candidates.submit", ["w", "t", submission], `POST ${task}/candidates`],
  ["candidates.judgments", ["w", "t"], `GET ${task}/judgments`],
  ["approvals.list", ["w"], "GET /api/workspaces/w/approvals"],
  [
    "approvals.respond",
    ["w", "x", consent],
    "POST /api/workspaces/w/approvals/x/respond",
  ],
  [
    "memory.search",
    ["w", "cats & dogs"],
    "GET /api/workspaces/w/memory/search?q=cats%20%26%20dogs",
  ],
  ["memory.list", ["w"], "GET /api/workspaces/w/memory/notes"],
  ["memory.create", ["w", note], "POST /api/workspaces/w/memory/notes"],
  [
    "memory.update",
    ["w", "n", { ...note, expected_revision: 2 }],
    "PATCH /api/workspaces/w/memory/notes/n",
  ],
  ["memory.remove", ["w", "n"], "DELETE /api/workspaces/w/memory/notes/n"],
  ["collections.list", ["w"], "GET /api/workspaces/w/collections"],
  [
    "collections.create",
    ["w", { slug: "papers" }],
    "POST /api/workspaces/w/collections",
  ],
  [
    "collections.records",
    ["w", "papers"],
    "GET /api/workspaces/w/collections/papers/records",
  ],
  [
    "collections.createRecord",
    ["w", "papers", record],
    "POST /api/workspaces/w/collections/papers/records",
    { ...record, expected_version: 0 },
  ],
  [
    "collections.updateRecord",
    ["w", "papers", "r", edit],
    "PATCH /api/workspaces/w/collections/papers/records/r",
  ],
  ["scripts.list", ["w"], "GET /api/workspaces/w/scripts"],
  ["scripts.create", ["w", { name: "s" }], "POST /api/workspaces/w/scripts"],
  [
    "scripts.invoke",
    ["w", "s", invocation],
    "POST /api/workspaces/w/scripts/s/invoke",
  ],
  ["duties.list", ["w"], "GET /api/workspaces/w/duties"],
  ["duties.create", ["w", { title: "D" }], "POST /api/workspaces/w/duties"],
  [
    "duties.enable",
    ["w", "d", { title: "D" }],
    "POST /api/workspaces/w/duties/d/enable",
  ],
  ["duties.stop", ["w", "d"], "POST /api/workspaces/w/duties/d/stop"],
  ["duties.takeOver", ["w", "d"], "POST /api/workspaces/w/duties/d/takeover"],
  [
    "duties.consentInAdvance",
    ["w", "d", { target: "example/papers#1" }],
    "POST /api/workspaces/w/duties/d/advance-consents",
  ],
  ["usage.get", ["w"], "GET /api/workspaces/w/usage"],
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
  for (const [name, args, route, body = args.at(-1)] of calls) {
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
      sent.headers,
      expected && { "Content-Type": "application/json" },
      name,
    );
  }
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

test("leaving a Workspace drops what was read there, and only that", async () => {
  const client = new QueryClient();
  const [left, kept] = ["left", "kept"].map((ws) => queries.tasks(ws).queryKey);
  client.setQueryData(left, ["private"]);
  client.setQueryData(kept, ["mine"]);
  let finish;
  respond(() => new Promise((resolve) => (finish = resolve)));
  requests.length = 0;
  const files = queries.files("left");
  const late = client.fetchQuery(files);
  const ended = assert.rejects(late);
  forgetWorkspace(client, "left");
  await ended;
  assert.equal(requests[0].signal.aborted, true);
  finish(["too late"]);
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(client.getQueryData(left), undefined);
  assert.equal(client.getQueryData(files.queryKey), undefined);
  assert.deepEqual(client.getQueryData(kept), ["mine"]);
  client.clear();
});
