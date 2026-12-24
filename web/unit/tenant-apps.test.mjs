import test from "node:test";
import assert from "node:assert/strict";
import {
  APP_IFRAME_SANDBOX,
  BRIDGE_COOKIE_DROPPED_REASONS,
  BRIDGE_OPEN_TARGETS,
  POD_READY_TIMEOUT_SECONDS,
  WITHDRAW_UNAVAILABLE_SECONDS,
  agentsToChoose,
  allUnifiedEffects,
  appTicketErrorKey,
  buildAppPath,
  withAppQuery,
  buildBridgeContext,
  buildOpenTargetRoute,
  groupDeclaredEffects,
  hasWriteEffect,
  isPlacementAccessibleInNode,
  isSafeAppOrigin,
  isValidExpectedOrigin,
  normalizeAppSubPath,
  opensPage,
  parseAppPath,
  parseSettingsValidationErrors,
  sortRecentPlacements,
  validateBridgeMessage,
} from "../src/tenant-apps/model.ts";
import { draftRequest, whenLines } from "../src/tenant-apps/duty-draft.ts";

const APP_ORIGIN = "https://plc-abc123.aidashusercontent.app";
const DASHBOARD_ORIGIN = "https://dashboard.aidash.example";

function makePlacement(overrides = {}) {
  return {
    id: "plc-1",
    app_id: "acme/collection-view",
    app_name: { en: "Collection view", ja: "コレクションビュー" },
    source: "builtin",
    scope: "node",
    node: "main",
    allowed_nodes: [],
    name: "Invoices",
    origin: APP_ORIGIN,
    settings: {},
    viewer_restriction: null,
    pinned: false,
    serving_version: "1.0.0",
    pod_status: "running",
    last_opened_at: null,
    updated_at: "2026-12-19T00:00:00Z",
    revision: 1,
    ...overrides,
  };
}

test("iframe sandbox constant allows required capabilities and forbids top-level navigation", () => {
  assert.equal(
    APP_IFRAME_SANDBOX,
    "allow-scripts allow-same-origin allow-forms allow-popups allow-downloads",
  );
  const tokens = APP_IFRAME_SANDBOX.split(" ");
  assert.equal(tokens.includes("allow-top-navigation"), false);
  assert.equal(
    tokens.includes("allow-top-navigation-by-user-activation"),
    false,
  );
  assert.equal(WITHDRAW_UNAVAILABLE_SECONDS, 60);
  assert.equal(POD_READY_TIMEOUT_SECONDS, 120);
});

test("buildAppPath and parseAppPath round-trip root, nested paths, and encoded identifiers", () => {
  const root = buildAppPath("main", "plc-1", "/");
  assert.equal(root, "/nodes/main/apps/plc-1");
  assert.deepEqual(parseAppPath(root), {
    node: "main",
    placementId: "plc-1",
    subPath: "/",
  });

  const nested = buildAppPath("main", "plc-1", "/board/q4");
  assert.equal(nested, "/nodes/main/apps/plc-1/board/q4");
  assert.deepEqual(parseAppPath(nested), {
    node: "main",
    placementId: "plc-1",
    subPath: "/board/q4",
  });

  const withSpaces = buildAppPath("team node", "plc/1", "items/42");
  assert.deepEqual(parseAppPath(withSpaces), {
    node: "team node",
    placementId: "plc/1",
    subPath: "/items/42",
  });

  const withQuery = buildAppPath("main", "plc-1", "/items/42?tab=edit#top");
  assert.equal(
    withQuery,
    "/nodes/main/apps/plc-1/items/42?app_query=%3Ftab%3Dedit",
  );
  assert.equal(
    withAppQuery("/items/42", "?app_query=%3Ftab%3Dedit"),
    "/items/42?tab=edit",
  );
  assert.equal(withAppQuery("/items/42", "?tab=edit"), "/items/42");

  // An app cannot set the dashboard's own parameters.
  const hostile = new URL(
    buildAppPath("main", "plc-1", "/?setting_flow=x&tenant=other&app_query=y"),
    "https://dashboard.test",
  );
  assert.deepEqual([...hostile.searchParams.keys()], ["app_query"]);
  assert.equal(
    withAppQuery("/", hostile.search),
    "/?setting_flow=x&tenant=other&app_query=y",
  );

  assert.throws(() => buildAppPath("", "plc-1", "/"));
  assert.throws(() => buildAppPath("main", "", "/"));
  assert.throws(() => buildAppPath("main", "plc-1", "/../../secret"));
  assert.throws(() => buildAppPath("main", "plc-1", "https://evil.example"));
  assert.throws(() => buildAppPath("main", "plc-1", "//evil.example"));
});

test("parseAppPath and normalizeAppSubPath reject traversal, schemes, backslashes, and malformed encoding", () => {
  assert.equal(parseAppPath("/collaboration"), null);
  assert.equal(parseAppPath("/nodes/main/apps"), null);
  assert.equal(parseAppPath("/nodes/../apps/plc-1"), null);
  assert.equal(parseAppPath("/nodes/main/apps/plc-1/../other"), null);
  assert.equal(parseAppPath("/nodes/main/apps/%E0%A4%A"), null);
  assert.equal(parseAppPath("/nodes/main/apps/plc-1/a\\b"), null);
  assert.equal(parseAppPath("/nodes/main/apps/plc-1/\n"), null);

  assert.equal(normalizeAppSubPath(""), "/");
  assert.equal(normalizeAppSubPath("."), "/");
  assert.equal(normalizeAppSubPath("/./items/./1"), "/items/1");
  assert.equal(normalizeAppSubPath("/items/%2e%2e/secret"), null);
  assert.equal(normalizeAppSubPath("javascript:alert(1)"), null);
  assert.equal(normalizeAppSubPath("//evil.example/path"), null);
});

test("origin helpers enforce canonical isolated origins", () => {
  assert.equal(isValidExpectedOrigin(APP_ORIGIN), true);
  assert.equal(isValidExpectedOrigin("http://127.0.0.1:8080"), true);
  assert.equal(isValidExpectedOrigin("*"), false);
  assert.equal(isValidExpectedOrigin("null"), false);
  assert.equal(isValidExpectedOrigin(`${APP_ORIGIN}/`), false);
  assert.equal(isValidExpectedOrigin("javascript:alert(1)"), false);

  assert.equal(isSafeAppOrigin(APP_ORIGIN, DASHBOARD_ORIGIN), true);
  assert.equal(isSafeAppOrigin(DASHBOARD_ORIGIN, DASHBOARD_ORIGIN), false);
  assert.equal(isSafeAppOrigin("null", DASHBOARD_ORIGIN), false);
});

test("buildBridgeContext sends only theme, locale, node, and placementId (never settings)", () => {
  const input = {
    theme: "dark",
    locale: "ja-JP",
    node: "main",
    placementId: "plc-1",
    settings: { collection: "invoices", adminOverride: true },
  };
  const message = buildBridgeContext(input);
  assert.deepEqual(message, {
    type: "aidash:context",
    theme: "dark",
    locale: "ja-JP",
    node: "main",
    placementId: "plc-1",
  });
  assert.equal("settings" in message, false);
});

test("validateBridgeMessage enforces strict origin equality and source matching", () => {
  const fakeWindow = { id: "iframe-window" };
  const otherWindow = { id: "other-window" };

  const validNav = validateBridgeMessage(
    {
      origin: APP_ORIGIN,
      source: fakeWindow,
      data: { type: "aidash:navigate", path: "/board/q4?filter=open" },
    },
    APP_ORIGIN,
    fakeWindow,
  );
  assert.deepEqual(validNav, {
    ok: true,
    message: { type: "aidash:navigate", path: "/board/q4?filter=open" },
  });

  const wrongOrigin = validateBridgeMessage(
    {
      origin: "https://other.aidashusercontent.app",
      source: fakeWindow,
      data: { type: "aidash:navigate", path: "/" },
    },
    APP_ORIGIN,
    fakeWindow,
  );
  assert.deepEqual(wrongOrigin, { ok: false, reason: "origin_mismatch" });

  const nullOrigin = validateBridgeMessage(
    {
      origin: "null",
      data: { type: "aidash:navigate", path: "/" },
    },
    "null",
  );
  assert.deepEqual(nullOrigin, {
    ok: false,
    reason: "invalid_expected_origin",
  });

  const wrongSource = validateBridgeMessage(
    {
      origin: APP_ORIGIN,
      source: otherWindow,
      data: { type: "aidash:navigate", path: "/" },
    },
    APP_ORIGIN,
    fakeWindow,
  );
  assert.deepEqual(wrongSource, { ok: false, reason: "source_mismatch" });
});

test("validateBridgeMessage rejects settings in bridge payloads and inbound-only context type", () => {
  const topLevelSettings = validateBridgeMessage(
    {
      origin: APP_ORIGIN,
      data: {
        type: "aidash:navigate",
        path: "/",
        settings: { collection: "evil" },
      },
    },
    APP_ORIGIN,
  );
  assert.deepEqual(topLevelSettings, {
    ok: false,
    reason: "settings_forbidden_in_bridge",
  });

  const nestedSettings = validateBridgeMessage(
    {
      origin: APP_ORIGIN,
      data: {
        type: "aidash:open",
        target: "card",
        id: "card-1",
        params: { settings: "{}" },
      },
    },
    APP_ORIGIN,
  );
  assert.deepEqual(nestedSettings, {
    ok: false,
    reason: "settings_forbidden_in_bridge",
  });

  const inboundContext = validateBridgeMessage(
    {
      origin: APP_ORIGIN,
      data: {
        type: "aidash:context",
        theme: "light",
        locale: "en-US",
        node: "main",
        placementId: "plc-1",
      },
    },
    APP_ORIGIN,
  );
  assert.deepEqual(inboundContext, {
    ok: false,
    reason: "unsupported_message_type",
  });
});

test("validateBridgeMessage checks all allowed aidash:open targets and rejects unsafe inputs", () => {
  assert.deepEqual(BRIDGE_OPEN_TARGETS, [
    "card",
    "run",
    "drive_version",
    "duty_template",
    "duty",
    "catalog_request",
  ]);

  for (const target of BRIDGE_OPEN_TARGETS) {
    const result = validateBridgeMessage(
      {
        origin: APP_ORIGIN,
        data: {
          type: "aidash:open",
          target,
          id: `${target}-42`,
          params: { tab: "details" },
          extraIgnored: "should-not-pass-through",
        },
      },
      APP_ORIGIN,
    );
    assert.deepEqual(result, {
      ok: true,
      message: {
        type: "aidash:open",
        target,
        id: `${target}-42`,
        params: { tab: "details" },
      },
    });
  }

  assert.deepEqual(
    validateBridgeMessage(
      {
        origin: APP_ORIGIN,
        data: { type: "aidash:open", target: "settings", id: "abc" },
      },
      APP_ORIGIN,
    ),
    { ok: false, reason: "invalid_open_target" },
  );

  assert.deepEqual(
    validateBridgeMessage(
      {
        origin: APP_ORIGIN,
        data: {
          type: "aidash:open",
          target: "card",
          id: "javascript:alert(1)",
        },
      },
      APP_ORIGIN,
    ),
    { ok: false, reason: "invalid_open_id" },
  );

  assert.deepEqual(
    validateBridgeMessage(
      {
        origin: APP_ORIGIN,
        data: {
          type: "aidash:open",
          target: "card",
          id: "card-1",
          params: { constructor: "bad" },
        },
      },
      APP_ORIGIN,
    ),
    { ok: false, reason: "forbidden_param_key" },
  );

  assert.deepEqual(
    validateBridgeMessage(
      {
        origin: APP_ORIGIN,
        data: { type: "aidash:navigate", path: "../escape" },
      },
      APP_ORIGIN,
    ),
    { ok: false, reason: "unsafe_path" },
  );
});

test("validateBridgeMessage accepts valid aidash:cookie-dropped payloads and rejects spoofed or malformed ones", () => {
  assert.deepEqual(BRIDGE_COOKIE_DROPPED_REASONS, ["detected", "open_new_tab"]);

  const fakeWindow = { id: "iframe-window" };
  const otherWindow = { id: "other-window" };

  for (const reason of BRIDGE_COOKIE_DROPPED_REASONS) {
    assert.deepEqual(
      validateBridgeMessage(
        {
          origin: APP_ORIGIN,
          source: fakeWindow,
          data: { type: "aidash:cookie-dropped", reason },
        },
        APP_ORIGIN,
        fakeWindow,
      ),
      {
        ok: true,
        message: { type: "aidash:cookie-dropped", reason },
      },
    );
  }

  assert.deepEqual(
    validateBridgeMessage(
      {
        origin: APP_ORIGIN,
        source: fakeWindow,
        data: {
          type: "aidash:cookie-dropped",
          reason: "open_new_tab",
          path: "/items/./42?tab=info#top",
          extraIgnored: "should-not-pass-through",
        },
      },
      APP_ORIGIN,
      fakeWindow,
    ),
    {
      ok: true,
      message: {
        type: "aidash:cookie-dropped",
        reason: "open_new_tab",
        path: "/items/42?tab=info",
      },
    },
  );

  // Spoofed origin or source.
  assert.deepEqual(
    validateBridgeMessage(
      {
        origin: "https://other.aidashusercontent.app",
        source: fakeWindow,
        data: { type: "aidash:cookie-dropped", reason: "detected" },
      },
      APP_ORIGIN,
      fakeWindow,
    ),
    { ok: false, reason: "origin_mismatch" },
  );
  assert.deepEqual(
    validateBridgeMessage(
      {
        origin: "null",
        source: fakeWindow,
        data: { type: "aidash:cookie-dropped", reason: "detected" },
      },
      APP_ORIGIN,
      fakeWindow,
    ),
    { ok: false, reason: "origin_mismatch" },
  );
  assert.deepEqual(
    validateBridgeMessage(
      {
        origin: APP_ORIGIN,
        source: fakeWindow,
        data: { type: "aidash:cookie-dropped", reason: "detected" },
      },
      "*",
      fakeWindow,
    ),
    { ok: false, reason: "invalid_expected_origin" },
  );
  assert.deepEqual(
    validateBridgeMessage(
      {
        origin: APP_ORIGIN,
        source: otherWindow,
        data: { type: "aidash:cookie-dropped", reason: "open_new_tab" },
      },
      APP_ORIGIN,
      fakeWindow,
    ),
    { ok: false, reason: "source_mismatch" },
  );

  // Malformed payloads.
  assert.deepEqual(
    validateBridgeMessage(
      {
        origin: APP_ORIGIN,
        source: fakeWindow,
        data: { type: "aidash:cookie-dropped" },
      },
      APP_ORIGIN,
      fakeWindow,
    ),
    { ok: false, reason: "invalid_cookie_dropped_reason" },
  );
  assert.deepEqual(
    validateBridgeMessage(
      {
        origin: APP_ORIGIN,
        source: fakeWindow,
        data: { type: "aidash:cookie-dropped", reason: "reload" },
      },
      APP_ORIGIN,
      fakeWindow,
    ),
    { ok: false, reason: "invalid_cookie_dropped_reason" },
  );
  assert.deepEqual(
    validateBridgeMessage(
      {
        origin: APP_ORIGIN,
        source: fakeWindow,
        data: { type: "aidash:cookie-dropped", reason: 123 },
      },
      APP_ORIGIN,
      fakeWindow,
    ),
    { ok: false, reason: "invalid_cookie_dropped_reason" },
  );
  for (const badPath of [null, 123, {}]) {
    assert.deepEqual(
      validateBridgeMessage(
        {
          origin: APP_ORIGIN,
          source: fakeWindow,
          data: {
            type: "aidash:cookie-dropped",
            reason: "detected",
            path: badPath,
          },
        },
        APP_ORIGIN,
        fakeWindow,
      ),
      { ok: false, reason: "invalid_path" },
    );
  }
  for (const unsafePath of [
    "../escape",
    "//evil.example",
    "https://evil.example",
    "/a\\b",
    "/\n",
    "javascript:alert(1)",
  ]) {
    assert.deepEqual(
      validateBridgeMessage(
        {
          origin: APP_ORIGIN,
          source: fakeWindow,
          data: {
            type: "aidash:cookie-dropped",
            reason: "detected",
            path: unsafePath,
          },
        },
        APP_ORIGIN,
        fakeWindow,
      ),
      { ok: false, reason: "unsafe_path" },
    );
  }
  assert.deepEqual(
    validateBridgeMessage(
      {
        origin: APP_ORIGIN,
        source: fakeWindow,
        data: {
          type: "aidash:cookie-dropped",
          reason: "detected",
          settings: {},
        },
      },
      APP_ORIGIN,
      fakeWindow,
    ),
    { ok: false, reason: "settings_forbidden_in_bridge" },
  );
  for (const badData of [null, "aidash:cookie-dropped", []]) {
    assert.deepEqual(
      validateBridgeMessage(
        {
          origin: APP_ORIGIN,
          source: fakeWindow,
          data: badData,
        },
        APP_ORIGIN,
        fakeWindow,
      ),
      { ok: false, reason: "invalid_payload" },
    );
  }
});

test("an app's Duty draft keeps its blanks and names when it runs", () => {
  assert.deepEqual(
    draftRequest(
      {
        type: "aidash:open",
        target: "duty_template",
        id: "follow",
        params: { node: "sales", topic: "a" },
      },
      "main",
    ),
    { template_id: "follow", node: "sales", params: { topic: "a" } },
  );
  const draft = {
    definition: {
      watcher: {
        every_seconds: 900,
        cron: { expression: "0 9 * * 1", time_zone: "Asia/Tokyo" },
      },
    },
    triggers: [
      { kind: "duty_completed", source_duty_id: "1" },
      { kind: "duty_completed", source_duty_id: "2" },
      { kind: "topic", node: "sales", topic: "a" },
    ],
  };
  assert.deepEqual(whenLines(draft, true), [
    "毎週月曜 09:00 (Asia/Tokyo)に確認",
    "ほかの職務（2件）のタスクが終わったとき",
    "sales のアプリやスクリプトから「a」の知らせが届いたとき",
  ]);
  assert.equal(
    whenLines(draft, false)[0],
    "checks every Monday at 09:00 (Asia/Tokyo)",
  );
});

test("buildOpenTargetRoute returns same-origin relative routes for every target", () => {
  assert.equal(
    buildOpenTargetRoute(
      { type: "aidash:open", target: "card", id: "th-1" },
      "main",
    ),
    "/collaboration?node=main&channel=th-1",
  );
  assert.equal(
    buildOpenTargetRoute(
      { type: "aidash:open", target: "run", id: "run-9" },
      "main",
    ),
    "/collaboration?node=main&focus=run-9",
  );
  assert.equal(
    buildOpenTargetRoute(
      { type: "aidash:open", target: "drive_version", id: "dv-3" },
      "main",
    ),
    "/collaboration?node=main&view=files&focus=dv-3",
  );
  assert.equal(
    opensPage({ type: "aidash:open", target: "duty_template", id: "tpl-2" }),
    false,
  );
  assert.equal(
    buildOpenTargetRoute(
      { type: "aidash:open", target: "duty", id: "duty-5" },
      "main",
      "acme",
    ),
    "/settings?node=main&view=schedules&duty=duty-5",
  );
  assert.equal(
    buildOpenTargetRoute(
      { type: "aidash:open", target: "catalog_request", id: "req-7" },
      "main",
      "acme",
    ),
    "/settings?node=main&view=registry&tenant=acme&request=req-7",
  );
});

test("an opened item keeps its own Node when the app names it", () => {
  for (const target of BRIDGE_OPEN_TARGETS.filter(
    (target) => target !== "duty_template",
  )) {
    const route = buildOpenTargetRoute(
      { type: "aidash:open", target, id: "x-1", params: { node: "eng" } },
      "main",
      "acme",
    );
    assert.equal(
      new URL(route, "https://dashboard.example").searchParams.get("node"),
      "eng",
      target,
    );
  }
});

test("groupDeclaredEffects, allUnifiedEffects, and hasWriteEffect handle unified effects and bundled tools", () => {
  const bundledTools = [
    {
      name: "export_csv",
      runtime: "python",
      declared_effects: ["records:read", "aidash:drive", "external:s3"],
    },
    {
      name: "sync_status",
      runtime: "typescript",
      declared_effects: ["records:write", "notify"],
    },
  ];
  const grouped = groupDeclaredEffects(
    [
      "records:read",
      "aidash:tasks",
      "aidash:runs",
      "notify",
      "model:gpt-5",
      "agent:triage",
      "custom:flag",
      "aidash:tasks",
    ],
    bundledTools,
    "acme/ops-app",
  );

  assert.deepEqual(grouped.records, ["records:read"]);
  assert.deepEqual(grouped.aidashData, ["aidash:runs", "aidash:tasks"]);
  assert.equal(grouped.notify, true);
  assert.deepEqual(grouped.external, []);
  assert.deepEqual(grouped.models, ["model:gpt-5"]);
  assert.deepEqual(grouped.agents, ["agent:triage"]);
  assert.deepEqual(grouped.other, ["custom:flag"]);

  const sender = groupDeclaredEffects(["records:read", "events:emit"]);
  assert.deepEqual(sender.events, ["events:emit"]);
  assert.deepEqual(sender.other, []);
  assert.equal(hasWriteEffect(sender), true);
  assert.equal(grouped.bundledTools.length, 2);
  assert.equal(
    grouped.bundledTools[0].qualifiedName,
    "acme/ops-app.export_csv",
  );
  assert.equal(grouped.bundledTools[0].runtime, "python");
  assert.deepEqual(grouped.bundledTools[0].effects.external, ["external:s3"]);
  assert.equal(
    grouped.bundledTools[1].qualifiedName,
    "acme/ops-app.sync_status",
  );
  assert.equal(hasWriteEffect(grouped), true);

  const readOnly = groupDeclaredEffects(["records:read", "aidash:people"]);
  assert.equal(hasWriteEffect(readOnly), false);

  assert.deepEqual(
    allUnifiedEffects(["records:read", "notify"], bundledTools),
    ["aidash:drive", "external:s3", "notify", "records:read", "records:write"],
  );
});

test("placement filtering, recent sorting, validation error parsing, and ticket error classification", () => {
  const nodeMain = makePlacement({
    id: "p-main",
    scope: "node",
    node: "main",
    last_opened_at: "2026-12-18T10:00:00Z",
  });
  const nodeOther = makePlacement({
    id: "p-other",
    scope: "node",
    node: "ops",
    last_opened_at: "2026-12-19T12:00:00Z",
  });
  const tenantAll = makePlacement({
    id: "p-tenant-all",
    scope: "tenant",
    node: null,
    allowed_nodes: [],
    last_opened_at: "2026-12-19T08:00:00Z",
  });
  const tenantRestricted = makePlacement({
    id: "p-tenant-ops",
    scope: "tenant",
    node: null,
    allowed_nodes: ["ops"],
    last_opened_at: null,
  });

  assert.equal(isPlacementAccessibleInNode(nodeMain, "main"), true);
  assert.equal(isPlacementAccessibleInNode(nodeOther, "main"), false);
  assert.equal(isPlacementAccessibleInNode(tenantAll, "main"), true);
  assert.equal(isPlacementAccessibleInNode(tenantRestricted, "main"), false);
  assert.equal(isPlacementAccessibleInNode(tenantRestricted, "ops"), true);

  const sorted = sortRecentPlacements([
    nodeMain,
    nodeOther,
    tenantAll,
    tenantRestricted,
  ]);
  assert.deepEqual(
    sorted.map((item) => item.id),
    ["p-other", "p-tenant-all", "p-main"],
  );

  assert.deepEqual(
    parseSettingsValidationErrors({
      errors: [
        { path: "/collection", message: "is required" },
        "additional property not allowed",
      ],
    }),
    [
      { path: "/collection", message: "is required" },
      { path: "/", message: "additional property not allowed" },
    ],
  );
  assert.deepEqual(parseSettingsValidationErrors(null), []);

  assert.equal(
    appTicketErrorKey({ status: 403, detail: { code: "COOKIE_REQUIRED" } }),
    "cookie_dropped",
  );
  assert.equal(
    appTicketErrorKey({ status: 410, detail: { code: "APP_WITHDRAWN" } }),
    "withdrawn",
  );
  assert.equal(appTicketErrorKey({ status: 403 }), "access_denied");
  assert.equal(appTicketErrorKey({ status: 404 }), "not_found");
  assert.equal(appTicketErrorKey({ status: 503 }), "unavailable");
  assert.equal(appTicketErrorKey(new Error("network")), "generic");
});

test("only the Tenant's own uncustomized version is publishable", async () => {
  const { isPublishable } = await import("../src/tenant-apps/model.ts");
  const app = { source: "marketplace" };
  const own = { withdrawn: false, listing: null, customized_from: null };
  assert.equal(isPublishable(app, own), true);
  assert.equal(isPublishable({ source: "builtin" }, own), false);
  assert.equal(isPublishable(app, { ...own, withdrawn: true }), false);
  assert.equal(isPublishable(app, { ...own, listing: { key: "k" } }), false);
  assert.equal(
    isPublishable(app, { ...own, customized_from: "acme/a@1.0.0" }),
    false,
  );
});

test("agentsToChoose offers approved Agents and the built-in ones once each", () => {
  const agent = (id, version = "1.0.0") => ({ id, version });
  const approval = (entry_id, enabled = true) => ({
    entry_id,
    entry_version: "1.0.0",
    enabled,
  });
  const readable = [
    agent("checker"),
    agent("checker", "2.0.0"),
    agent("withdrawn"),
    agent("aidash.general-assistant"),
    agent("aidash.conductor"),
  ];
  const approvals = [
    approval("checker"),
    approval("withdrawn", false),
    approval("aidash.general-assistant"),
  ];
  assert.deepEqual(
    agentsToChoose(readable, approvals, [
      "aidash.general-assistant",
      "aidash.unreadable",
    ]),
    ["aidash.general-assistant", "checker"],
  );
  assert.deepEqual(agentsToChoose(readable, [approval("checker")]), [
    "checker",
  ]);
});
