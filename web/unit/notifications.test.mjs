import { test } from "node:test";
import assert from "node:assert/strict";
import {
  NoticeStore,
  NOTICE_INTERVAL,
  NOTICE_HISTORY_LIMIT,
  storedWatermarks,
  taskEventScope,
} from "../src/notifications/model.ts";

function entry(id, kind = null, scope = "home:one", signature = String(kind)) {
  return {
    key: `${scope}:${id}`,
    scope,
    signature,
    kind,
    detail: id,
    threadTitle: scope,
    target: {
      kind: ["input", "approval"].includes(kind) ? "human" : "task",
      node: scope.split(":")[0],
      id,
      thread: scope.split(":")[1],
    },
  };
}
function frame(entries, scopes = ["home:one"]) {
  return { entries, scopes };
}

test("initial pending requests remain reachable without announcing history", () => {
  const store = new NoticeStore();
  store.observe(frame([entry("old", "input"), entry("done", "completed")]));
  assert.equal(store.getSnapshot().pending.length, 1);
  assert.deepEqual(store.takeBatch(100), []);
  assert.equal(store.getSnapshot().recent.length, 0);
});
test("a newly observed completion event for an older task announces only once", () => {
  const store = new NoticeStore();
  const completed = { ...entry("old-task", "completed"), eventId: "event-1" };
  store.observe(frame([]));
  store.observe(frame([completed]));
  assert.equal(store.takeBatch(0).length, 1);
  store.observe(frame([completed]));
  assert.equal(store.takeBatch(NOTICE_INTERVAL).length, 0);
  const initial = new NoticeStore();
  initial.observe(frame([completed]));
  assert.equal(initial.takeBatch(0).length, 0);
});
test("a recovered task can fail again without reannouncing replayed failures", () => {
  const store = new NoticeStore();
  const failed = (revision, eventId) => ({
    ...entry("task", "failed", "home:one", `${revision}:FAILED`),
    eventId,
  });
  store.observe(frame([entry("task", null, "home:one", "1:OPEN")]));
  store.observe(frame([failed(2, "failure-2")]));
  assert.equal(store.takeBatch(0).length, 1);
  store.observe(frame([entry("task", null, "home:one", "3:OPEN")]));
  store.observe(frame([failed(4, "failure-4")]));
  assert.equal(store.takeBatch(NOTICE_INTERVAL).length, 1);
  store.observe(frame([failed(4, "failure-4")]));
  assert.equal(store.takeBatch(2 * NOTICE_INTERVAL).length, 0);
  store.observe(frame([entry("task", null, "home:one", "3:OPEN")]));
  store.observe(frame([failed(4, "duplicate-event-4")]));
  assert.equal(store.takeBatch(2 * NOTICE_INTERVAL).length, 0);
  store.observe(frame([entry("task", null, "home:one", "3:OPEN")]));
  store.observe(frame([failed(2, "failure-2")]));
  assert.equal(store.takeBatch(3 * NOTICE_INTERVAL).length, 0);
});
test("new inputs deduplicate across polls, missing rows and reconnects", () => {
  const store = new NoticeStore();
  store.observe(frame([]));
  store.observe(frame([entry("new", "approval")]));
  assert.equal(store.takeBatch(100).length, 1);
  store.observe(frame([]));
  store.observe(null);
  store.observe(frame([entry("new", "approval")]));
  assert.deepEqual(store.takeBatch(100 + NOTICE_INTERVAL), []);
});
test("only observed terminal transitions announce, including failure recovery", () => {
  const store = new NoticeStore();
  store.observe(frame([entry("task", null, "home:one", "RUNNING")]));
  store.observe(
    frame([
      entry("task", null, "home:one", "THINKING"),
      entry("loaded-history", "completed"),
    ]),
  );
  assert.deepEqual(store.takeBatch(0), []);
  store.observe(frame([entry("task", "failed")]));
  assert.equal(store.takeBatch(0)[0].kind, "failed");
  store.observe(
    frame([entry("task", "failed", "home:one", "revision-changed")]),
  );
  assert.deepEqual(store.takeBatch(NOTICE_INTERVAL), []);
  store.observe(frame([entry("task", "completed")]));
  assert.equal(store.takeBatch(NOTICE_INTERVAL)[0].kind, "completed");
});
for (const kind of ["completed", "failed"]) {
  test(`${kind} revisions retain history, queued toast and unread identity`, () => {
    const store = new NoticeStore();
    const request = entry("request", "input");
    store.observe(frame([entry("task")]));
    store.observe(frame([entry("task"), request]));
    store.takeBatch(0);
    store.markRead();
    store.observe(frame([entry("task", kind, "home:one", "1"), request]));
    const id = store.getSnapshot().recent[0].id;
    const updated = {
      ...entry("task", kind, "home:one", "2"),
      detail: "Updated task title",
    };
    store.observe(frame([updated, request]));
    assert.equal(store.getSnapshot().recent[0].id, id);
    assert.equal(store.getSnapshot().recent[0].detail, updated.detail);
    assert.equal(store.getSnapshot().unread, true);
    assert.equal(store.getCurrent(id).signature, "2");
    assert.deepEqual(store.takeBatch(1), []);
    assert.deepEqual(store.takeBatch(NOTICE_INTERVAL), [store.getCurrent(id)]);
    store.markRead(id);
    store.observe(frame([entry("task", kind, "home:one", "3"), request]));
    assert.equal(store.getSnapshot().unread, false);
    assert.deepEqual(store.takeBatch(2 * NOTICE_INTERVAL), []);
    store.observe(frame([request]));
    assert.equal(store.getSnapshot().recent.length, 0);
    assert.equal(store.getCurrent(id), undefined);
  });
  test(`${kind} history and throttled requests survive temporary snapshot outages`, () => {
    const store = new NoticeStore();
    const first = entry("first", "approval");
    store.observe(frame([entry("task")]));
    store.observe(frame([entry("task"), first]));
    store.takeBatch(0);
    store.markRead();
    const restored = frame([
      entry("task", kind),
      first,
      entry("queued", "input"),
    ]);
    store.observe(restored);
    const snapshot = store.getSnapshot();
    const completed = snapshot.recent[0];
    const queued = snapshot.pending.find((item) => item.target.id === "queued");
    const delay = store.delay(100);
    store.observe(null);
    store.observe(null);
    assert.equal(store.getSnapshot(), snapshot);
    assert.equal(store.getSnapshot().unread, true);
    assert.equal(store.getCurrent(completed.id), completed);
    assert.equal(store.getCurrent(queued.id), queued);
    assert.equal(store.delay(100), delay);
    store.observe(restored);
    assert.deepEqual(store.getSnapshot(), snapshot);
    assert.deepEqual(store.takeBatch(100), []);
    assert.deepEqual(
      store.takeBatch(NOTICE_INTERVAL).map((item) => item.id),
      [completed.id, queued.id],
    );
    store.observe(frame([], []));
    assert.deepEqual(store.getSnapshot(), {
      pending: [],
      recent: [],
      unread: false,
    });
    assert.equal(store.getCurrent(completed.id), undefined);
    assert.equal(store.getCurrent(queued.id), undefined);
  });
}
test("bursts are grouped and a second announcement waits for the global interval", () => {
  const store = new NoticeStore();
  store.observe(frame([]));
  store.observe(frame([entry("one", "input"), entry("two", "approval")]));
  assert.equal(store.takeBatch(10).length, 2);
  store.observe(
    frame([
      entry("one", "input"),
      entry("two", "approval"),
      entry("three", "input"),
    ]),
  );
  assert.deepEqual(store.takeBatch(100), []);
  assert.equal(store.delay(100), NOTICE_INTERVAL - 90);
  assert.equal(store.takeBatch(10 + NOTICE_INTERVAL).length, 1);
});
test("resolved and revoked resources are removed before a queued toast can open them", () => {
  const store = new NoticeStore();
  store.observe(frame([]));
  store.observe(frame([entry("new", "input")]));
  const id = store.getSnapshot().pending[0].id;
  store.observe(frame([entry("new", null)]));
  assert.equal(store.getCurrent(id), undefined);
  assert.deepEqual(store.takeBatch(100), []);
  assert.equal(store.getSnapshot().pending.length, 0);
  store.observe(frame([entry("later", "approval")]));
  store.observe(frame([], []));
  assert.deepEqual(store.takeBatch(100), []);
  assert.deepEqual(store.getSnapshot(), {
    pending: [],
    recent: [],
    unread: false,
  });
});
test("newly granted and re-granted scopes seed quietly", () => {
  const store = new NoticeStore();
  store.observe(frame([]));
  const extra = entry("old", "input", "remote:two");
  store.observe(frame([extra], ["home:one", "remote:two"]));
  assert.deepEqual(store.takeBatch(100), []);
  assert.equal(store.getSnapshot().pending.length, 1);
  store.observe(frame([]));
  store.observe(frame([extra], ["home:one", "remote:two"]));
  assert.deepEqual(store.takeBatch(100), []);
});
test("opening the center clears unread state and cancels redundant queued announcements", () => {
  const store = new NoticeStore();
  store.observe(frame([]));
  store.observe(frame([entry("new", "input")]));
  assert.equal(store.getSnapshot().unread, true);
  store.markRead();
  assert.equal(store.getSnapshot().unread, false);
  assert.equal(store.getSnapshot().pending.length, 1);
  assert.deepEqual(store.takeBatch(100), []);
});
test("visiting one notice acknowledges it while retaining other queued updates", () => {
  const store = new NoticeStore();
  store.observe(frame([entry("task", null)]));
  store.observe(
    frame([entry("task", "completed"), entry("question", "input")]),
  );
  const completed = store
    .getSnapshot()
    .recent.find((item) => item.kind === "completed");
  store.markRead(completed.id);
  assert.equal(store.getSnapshot().unread, true);
  assert.deepEqual(
    store.takeBatch(100).map((item) => item.key),
    ["home:one:question"],
  );
  store.markRead(store.getSnapshot().pending[0].id);
  assert.equal(store.getSnapshot().unread, false);
  assert.equal(store.getSnapshot().pending.length, 1);
});
test("node identity keeps colliding request IDs distinct", () => {
  const store = new NoticeStore();
  const scopes = ["home:one", "remote:one"];
  store.observe(frame([], scopes));
  store.observe(
    frame(
      [entry("same", "input"), entry("same", "input", "remote:one")],
      scopes,
    ),
  );
  const batch = store.takeBatch(100);
  assert.equal(batch.length, 2);
  assert.notEqual(batch[0].id, batch[1].id);
  assert.deepEqual(batch.map((item) => item.target.node).sort(), [
    "home",
    "remote",
  ]);
});
test("history is bounded while every pending request remains reachable", () => {
  const store = new NoticeStore();
  const tasks = Array.from({ length: 75 }, (_, index) =>
    entry(`task-${index}`),
  );
  store.observe(frame(tasks));
  const completed = tasks.map((task) => ({ ...task, kind: "completed" }));
  store.observe(frame(completed));
  const history = store.getSnapshot().recent;
  assert.equal(history.length, NOTICE_HISTORY_LIMIT);
  const requests = Array.from({ length: 75 }, (_, index) =>
    entry(`request-${index}`, "input"),
  );
  store.observe(frame([...completed, ...requests]));
  assert.deepEqual(store.getSnapshot().recent, history);
  assert.equal(store.getSnapshot().pending.length, 75);
  assert.equal(store.takeBatch(100).length, 150);
});

test("a capability approval stays in the pending view after its toast", () => {
  const store = new NoticeStore();
  store.observe(frame([]));
  const approval = {
    ...entry("grant", "capability"),
    target: { kind: "approval", node: "home", id: "grant", thread: "one" },
  };
  store.observe(frame([approval]));
  assert.deepEqual(
    store.view.pending.map((item) => item.target.kind),
    ["approval"],
  );
});

test("connection notifications carry the complete resource and consent scopes into Connect", async () => {
  const { connectionAction } = await import(
    "../src/notifications/connection.ts"
  );
  const resource = `https://mcp.example/${"long/".repeat(60)}mcp`;
  const request = {
    kind: "MCP_CONNECTION",
    response: null,
    prompt: JSON.stringify({
      resource,
      scopes: ["read", "write"],
      reason: "scope",
      tool: "crm",
    }),
  };
  assert.deepEqual(connectionAction(request, "acme"), {
    tenant: "acme",
    resource,
    scopes: ["read", "write"],
  });
  assert.deepEqual(
    connectionAction(
      {
        ...request,
        id: "req-1",
        prompt: JSON.stringify({
          resource: "https://api.githubcopilot.com/mcp/",
          scopes: [],
          key: "github_mcp_token",
          secret_owner: "personal",
        }),
      },
      "acme",
    ),
    {
      tenant: "acme",
      resource: "https://api.githubcopilot.com/mcp/",
      scopes: [],
      key: {
        name: "github_mcp_token",
        requestId: "req-1",
        personalOnly: true,
      },
    },
  );
  assert.equal(
    connectionAction({ ...request, response: { connected: true } }, "acme"),
    null,
  );
  assert.equal(
    connectionAction({ ...request, kind: "QUESTION" }, "acme"),
    null,
  );
  assert.equal(connectionAction(request, undefined), null);
  assert.equal(connectionAction({ ...request, prompt: "{" }, "acme"), null);
  assert.equal(
    connectionAction(
      { ...request, prompt: JSON.stringify({ resource, scopes: [42] }) },
      "acme",
    ),
    null,
  );
});

test("a stopped Schedule waits in the pending section and announces once", () => {
  const store = new NoticeStore();
  const stopped = {
    ...entry("weekly", "duty_stopped", "home:duties", "failures:t1"),
    target: { kind: "duty", node: "home", id: "weekly", thread: "one" },
  };
  store.observe(frame([], ["home:duties"]));
  store.observe(frame([stopped], ["home:duties"]));
  assert.equal(store.getSnapshot().pending.length, 1);
  assert.equal(store.getSnapshot().pending[0].kind, "duty_stopped");
  assert.equal(store.takeBatch(0).length, 1);
  store.observe(frame([stopped], ["home:duties"]));
  assert.deepEqual(store.takeBatch(NOTICE_INTERVAL), []);
  assert.equal(store.getSnapshot().recent.length, 0);
});
test("a scheduled Run's completion reaches the bell without a toast, its failure toasts", () => {
  const store = new NoticeStore();
  store.observe(
    frame([
      entry("quiet", null, "home:one", "RUNNING"),
      entry("loud", null, "home:one", "RUNNING"),
    ]),
  );
  store.observe(
    frame([
      { ...entry("quiet", "completed"), quiet: true },
      { ...entry("loud", "failed"), quiet: false },
    ]),
  );
  const batch = store.takeBatch(0);
  assert.deepEqual(
    batch.map((item) => item.target.id),
    ["loud"],
  );
  const view = store.getSnapshot();
  assert.equal(view.unread, true);
  assert.deepEqual(view.recent.map((item) => item.target.id).sort(), [
    "loud",
    "quiet",
  ]);
});

test("an invitation approval is announced to an administrator once", () => {
  const store = new NoticeStore();
  const scope = "tenant:team";
  store.observe(frame([], [scope]));
  const approval = {
    ...entry("invitation-1", "completed", scope),
    target: {
      kind: "administration",
      node: "home",
      id: "invitation-1",
      thread: "",
    },
  };
  store.observe(frame([approval], [scope]));
  assert.equal(store.takeBatch(0).length, 1);
  assert.equal(store.getSnapshot().recent.length, 1);
  store.observe(frame([approval], [scope]));
  assert.deepEqual(store.takeBatch(NOTICE_INTERVAL), []);
});

test("an existing invitation approval remains visible after a notification center loads", () => {
  const store = new NoticeStore();
  const scope = "tenant:team";
  const approval = {
    ...entry("old-invitation", "joined", scope),
    target: {
      kind: "administration",
      node: "home",
      id: "old-invitation",
      thread: "",
    },
  };
  store.observe(frame([approval], [scope]));
  assert.equal(store.getSnapshot().recent.length, 1);
  assert.equal(store.getSnapshot().unread, true);
  assert.deepEqual(store.takeBatch(0), []);
});

function join(id, occurredAt, scope = "tenant:team") {
  return {
    ...entry(id, "joined", scope),
    occurredAt,
    target: { kind: "administration", node: "home", id, thread: "" },
  };
}

test("a read join stays read across a failed invitation-approvals poll", () => {
  const store = new NoticeStore();
  const scope = "tenant:team";
  const old = join("join-1", "2026-11-01T00:00:00Z");
  store.observe(frame([old], [scope]));
  assert.equal(store.getSnapshot().unread, true);
  store.markRead();
  // The failed poll leaves the join scope out of the frame.
  store.observe(frame([], []));
  store.observe(frame([old], [scope]));
  assert.equal(store.getSnapshot().unread, false);
  assert.equal(store.getSnapshot().recent.length, 1);
  const later = join("join-2", "2026-11-02T00:00:00Z");
  store.observe(frame([old, later], []));
  store.observe(frame([old, later], [scope]));
  assert.equal(store.getSnapshot().unread, true);
});

test("read joins stay read after a reload, newer ones are unread", () => {
  const saved = new Map();
  const storage = {
    getItem: (key) => saved.get(key) ?? null,
    setItem: (key, value) => void saved.set(key, value),
  };
  const key = "notice-watermarks";
  const scope = "tenant:team";
  const old = join("join-1", "2026-11-01T00:00:00Z");
  const first = new NoticeStore(storedWatermarks(storage, key));
  first.observe(frame([old], [scope]));
  first.markRead();
  const reloaded = new NoticeStore(storedWatermarks(storage, key));
  reloaded.observe(frame([old], [scope]));
  assert.equal(reloaded.getSnapshot().unread, false);
  assert.equal(reloaded.getSnapshot().recent.length, 1);
  const later = join("join-2", "2026-11-02T00:00:00Z");
  const again = new NoticeStore(storedWatermarks(storage, key));
  again.observe(frame([later, old], [scope]));
  assert.equal(again.getSnapshot().unread, true);
  again.markRead(`${later.key}:joined`);
  assert.equal(again.getSnapshot().unread, false);
});

test("reading one join does not acknowledge an older unread one", () => {
  const saved = new Map();
  const storage = {
    getItem: (key) => saved.get(key) ?? null,
    setItem: (key, value) => void saved.set(key, value),
  };
  const scope = "tenant:team";
  const older = join("join-1", "2026-11-01T00:00:00Z");
  const newer = join("join-2", "2026-11-02T00:00:00Z");
  const store = new NoticeStore(storedWatermarks(storage, "marks"));
  store.observe(frame([newer, older], [scope]));
  store.markRead(`${newer.key}:joined`);
  assert.equal(saved.has("marks"), false);
  const reloaded = new NoticeStore(storedWatermarks(storage, "marks"));
  reloaded.observe(frame([newer, older], [scope]));
  assert.equal(reloaded.getSnapshot().unread, true);
});

test("each Node's task events have their own baseline, seeded silently", () => {
  // Mirrors the frames notifications.tsx builds from Node-scoped State.
  const nodeFrame = (node, events) => {
    const eventScope = taskEventScope("home", node);
    const thread = `home:${node}-thread`;
    return {
      scopes: [thread, eventScope],
      entries: events.map(([id, sequence]) => ({
        ...entry(id, "completed", thread),
        eventId: `${node}-${id}`,
        eventScope,
        eventSequence: sequence,
      })),
      eventWatermark: {
        scope: eventScope,
        sequence: Math.max(0, ...events.map(([, sequence]) => sequence)),
      },
    };
  };
  const store = new NoticeStore();
  store.observe(nodeFrame("a", [["a1", 10]]));
  store.observe(
    nodeFrame("a", [
      ["a1", 10],
      ["a2", 11],
    ]),
  );
  assert.equal(store.takeBatch(0).length, 1);
  // Switching to Node b: its earlier completions are history, even those
  // with a sequence above Node a's watermark.
  store.observe(
    nodeFrame("b", [
      ["b1", 5],
      ["b2", 12],
    ]),
  );
  assert.equal(store.takeBatch(NOTICE_INTERVAL).length, 0);
  store.observe(
    nodeFrame("b", [
      ["b1", 5],
      ["b2", 12],
      ["b3", 13],
    ]),
  );
  assert.deepEqual(
    store.takeBatch(2 * NOTICE_INTERVAL).map((item) => item.detail),
    ["b3"],
  );
});

function appNotice(id, quiet, scope = "home:acme:app-notifications") {
  return {
    ...entry(id, "app", scope, quiet ? `${id}:read` : `${id}:unread`),
    quiet,
    occurredAt: "2026-12-19T00:00:00Z",
    target: {
      kind: "app",
      node: "home",
      id,
      thread: "",
      link: "/collaboration?channel=thread-two",
    },
  };
}

test("an app notice marks unread only when not quiet on initial load and polls", () => {
  const scope = "home:acme:app-notifications";

  const initialRead = new NoticeStore();
  initialRead.observe(frame([appNotice("read-initial", true, scope)], [scope]));
  assert.equal(initialRead.getSnapshot().unread, false);
  assert.equal(initialRead.getSnapshot().recent.length, 1);
  assert.deepEqual(initialRead.takeBatch(0), []);

  const initialUnread = new NoticeStore();
  initialUnread.observe(
    frame([appNotice("unread-initial", false, scope)], [scope]),
  );
  assert.equal(initialUnread.getSnapshot().unread, true);
  assert.equal(initialUnread.getSnapshot().recent.length, 1);
  assert.deepEqual(initialUnread.takeBatch(0), []);

  const polled = new NoticeStore();
  polled.observe(frame([], [scope]));
  polled.observe(frame([appNotice("read-poll", true, scope)], [scope]));
  assert.equal(polled.getSnapshot().unread, false);
  assert.equal(polled.getSnapshot().recent.length, 1);
  assert.deepEqual(polled.takeBatch(0), []);

  polled.observe(
    frame(
      [
        appNotice("read-poll", true, scope),
        appNotice("unread-poll", false, scope),
      ],
      [scope],
    ),
  );
  assert.equal(polled.getSnapshot().unread, true);
  assert.equal(polled.getSnapshot().recent.length, 2);
  assert.deepEqual(
    polled.takeBatch(0).map((item) => item.target.id),
    ["unread-poll"],
  );
});

test("a quiet task completion marks the bell unread without toasting", () => {
  const store = new NoticeStore();
  store.observe(frame([entry("duty-task", null, "home:one", "RUNNING")]));
  store.observe(frame([{ ...entry("duty-task", "completed"), quiet: true }]));
  assert.deepEqual(store.takeBatch(0), []);
  assert.equal(store.getSnapshot().unread, true);
  assert.deepEqual(
    store.getSnapshot().recent.map((item) => item.target.id),
    ["duty-task"],
  );
});

test("another tab reading an App notice clears its unread badge and queued toast", () => {
  const store = new NoticeStore();
  const scope = "home:acme:app-notifications";
  store.observe(frame([], [scope]));
  store.observe(frame([appNotice("shared", false)], [scope]));
  assert.equal(store.getSnapshot().unread, true);
  assert.notEqual(store.delay(0), undefined);
  store.observe(frame([appNotice("shared", true)], [scope]));
  assert.equal(store.getSnapshot().unread, false);
  assert.deepEqual(store.takeBatch(0), []);
  assert.equal(store.getSnapshot().recent.length, 1);
});
