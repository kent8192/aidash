import { defaultExecutionSettings } from "./registry-fixture";
import { expect, test, type Page } from "@playwright/test";
import { installBearerDashboard } from "./auth-fixture";
import {
  builtInApprovalDecider,
  emptyOrgChart,
  routeRegistryVersions,
  routeTenantActions,
} from "./registry-fixture";

const access = { kind: "subject", tenant: "alpha", subject: "alice" };
const own = {
  id: "own",
  resource: "https://mcp.example/mcp",
  scopes: ["read"],
  state: "needs_reconnection",
};
const panel = (page: Page, title: string) =>
  page
    .locator("section.panel")
    .filter({ has: page.getByRole("heading", { name: title, exact: true }) });
async function setup(page: Page, actions: string[]) {
  await installBearerDashboard(page, "fixture", {
    tenant: "alpha",
    name: "alice",
  });
  await page.addInitScript(() =>
    localStorage.setItem("aidash-locale", "en-US"),
  );
  await page.route("**/api/**", async (route) => {
    const request = route.request();
    const url = new URL(request.url());
    const path = url.pathname;
    if (path === "/api/events/stream") return route.abort();
    if (path === "/api/session")
      return route.fulfill({ json: { access, node_id: "aidash://test" } });
    if (path === "/api/state")
      return route.fulfill({
        json: {
          access,
          deployment: {
            id: "aidash://test",
            endpoint: "http://localhost",
            protocol_version: "0.4",
            key: null,
          },
          registry: [],
          threads: [],
          tasks: [],
          artifacts: [],
          events: [],
          runs: [],
          conversations: [],
          next_cursors: {
            threads: null,
            tasks: null,
            runs: null,
            artifacts: null,
            human_requests: null,
            conversations: null,
          },
          human_requests: [],
          installations: [],
        },
      });
    if (path === "/api/tenants/alpha/approval-decider")
      return route.fulfill({ json: builtInApprovalDecider });
    if (path === "/api/tenants/alpha/connections")
      return route.fulfill({ json: [own] });
    if (path === "/api/tenants/alpha/connections/probe")
      return route.fulfill({
        json: {
          oauth: true,
          scopes_supported: ["read", "write", "admin"],
          scope_ceiling: ["read", "write"],
        },
      });
    if (path === "/api/tenants/alpha/secrets")
      return route.fulfill({
        json: ["tenant", "me"].map((owner) => ({
          name: "key",
          owner,
          hosts: ["mcp.example"],
          fingerprint: "fingerprint",
          last4: "1234",
          revision: 1,
        })),
      });
    if (path === "/api/tenants/alpha/oauth-clients")
      return route.fulfill({ json: [] });
    if (path === "/api/tenants/alpha/org-chart")
      return route.fulfill({ json: emptyOrgChart });
    if (path === "/api/tenants/alpha/execution-settings")
      return route.fulfill({ json: defaultExecutionSettings });
    if (path === "/api/tenants/alpha/embedding-settings")
      return route.fulfill({
        json: {
          settings: {
            active: { id: "openrouter/text-embedding-3-small", version: "1" },
            pending: null,
            revision: 0,
          },
          embeddings: [
            { id: "openrouter/text-embedding-3-small", version: "1" },
          ],
          estimate: null,
        },
      });
    return route.fulfill({ json: [] });
  });
  await routeTenantActions(page, actions, {
    tenant: "alpha",
    deployment: "aidash://test",
  });
  await routeRegistryVersions(page, () => []);
}

test("a member reconnects their own server, sees both secret owners, and can write only personal secrets", async ({
  page,
}) => {
  await setup(page, ["secret.use"]);
  await page.route("**/connections/authorizations", (route) =>
    route.fulfill({
      json: {
        authorization_url: `${new URL(route.request().url()).origin}/oauth-fixture`,
      },
    }),
  );
  await page.context().route("**/oauth-fixture", (route) =>
    route.fulfill({
      contentType: "text/html",
      body: '<script>window.opener.postMessage({type:"aidash.connection",outcome:"reconnected"},location.origin);window.close();</script>',
    }),
  );
  await page.goto("/trust?view=authorization&connection=connected");
  await expect(
    page.getByRole("status").filter({ hasText: "Connected" }),
  ).toBeVisible();
  expect(new URL(page.url()).searchParams.has("connection")).toBe(false);
  const connections = panel(page, "Connections");
  await expect(
    connections.getByText("Needs reconnection", { exact: true }),
  ).toBeVisible();
  await expect(connections.getByLabel("Member subject")).toHaveCount(0);
  await connections
    .getByRole("button", { name: "Reconnect", exact: true })
    .click();
  await expect(
    connections.getByText("Reconnected", { exact: true }),
  ).toBeVisible();
  const secrets = panel(page, "Tenant Secrets");
  await expect(secrets.getByRole("listitem")).toHaveCount(2);
  await expect(
    secrets.getByRole("listitem").getByText("Personal", { exact: true }),
  ).toBeVisible();
  await expect(
    secrets.getByRole("listitem").getByText("Shared", { exact: true }),
  ).toBeVisible();
  await expect(secrets.getByLabel("Owner").locator("option")).toHaveText([
    "Personal",
  ]);
  await expect(
    secrets.getByRole("button", { name: "Edit", exact: true }),
  ).toHaveCount(1);
  await expect(
    panel(page, "OAuth Clients").getByLabel("Owner").locator("option"),
  ).toHaveText(["Mine"]);
  await expect(
    page.getByRole("heading", { name: "MCP server scope ceilings" }),
  ).toHaveCount(0);
});

test("administrators force disconnect metadata and edit immutable-issuer clients and scope ceilings", async ({
  page,
}) => {
  await setup(page, [
    "secret.use",
    "secret.manage",
    "connection.administer",
    "connection.scopes.update",
  ]);
  const writes: { path: string; method: string; body: unknown }[] = [];
  let memberConnected = true;
  await page.route("**/members/bob/connections**", (route) => {
    if (route.request().method() === "DELETE") {
      memberConnected = false;
      writes.push({
        path: new URL(route.request().url()).pathname,
        method: "DELETE",
        body: null,
      });
    }
    return route.fulfill({
      json:
        route.request().method() === "GET"
          ? memberConnected
            ? [{ ...own, id: "bob-connection", subject: "bob" }]
            : []
          : { revoked: true },
    });
  });
  const client = {
    id: "client",
    owner: "tenant",
    issuer: "https://issuer.example",
    client_id: "registered-client",
    has_secret: true,
    revision: 4,
  };
  await page.route("**/oauth-clients**", (route) => {
    if (route.request().method() === "PUT")
      writes.push({
        path: new URL(route.request().url()).pathname,
        method: "PUT",
        body: route.request().postDataJSON(),
      });
    return route.fulfill({
      json: route.request().method() === "GET" ? [client] : client,
    });
  });
  await page.route("**/connection-scope-ceilings/*", (route) => {
    if (route.request().method() === "PUT")
      writes.push({
        path: new URL(route.request().url()).pathname,
        method: "PUT",
        body: route.request().postDataJSON(),
      });
    return route.fulfill({
      json: { resource: own.resource, scopes: ["read"], revision: 2 },
    });
  });
  await page.goto("/trust?view=authorization");
  const connections = panel(page, "Connections");
  await connections.getByLabel("Member subject").fill("bob");
  await connections.getByRole("button", { name: "View connections" }).click();
  await connections.getByRole("button", { name: "Force disconnect" }).click();
  await expect
    .poll(() => writes[0]?.path)
    .toBe("/api/tenants/alpha/members/bob/connections/bob-connection");
  await expect(
    connections.getByRole("button", { name: "Force disconnect" }),
  ).toHaveCount(0);
  const clients = panel(page, "OAuth Clients");
  await clients.getByRole("button", { name: "Edit", exact: true }).click();
  await expect(clients.getByLabel("Issuer", { exact: true })).toHaveAttribute(
    "readonly",
    "",
  );
  await clients
    .getByLabel("Client secret", { exact: false })
    .fill("write-only-canary");
  await clients.getByRole("button", { name: "Save", exact: true }).click();
  await expect(clients.locator('input[type="password"]')).toHaveValue("");
  await expect.poll(() => writes.length).toBe(2);
  expect(writes[1].body).toEqual({
    owner: "tenant",
    issuer: "https://issuer.example",
    client_id: "registered-client",
    client_secret: "write-only-canary",
    expected_revision: 4,
  });
  const ceiling = panel(page, "MCP server scope ceilings");
  await ceiling
    .getByLabel("MCP server", { exact: true })
    .fill("https://MCP.example:443/mcp/");
  await ceiling.getByRole("button", { name: "Edit ceiling" }).click();
  await ceiling.getByLabel("Allowed scopes (space separated)").fill("");
  await ceiling.getByRole("button", { name: "Save", exact: true }).click();
  await expect.poll(() => writes.length).toBe(3);
  expect(writes[2].body).toEqual({ scopes: [], expected_revision: 2 });
  expect(
    Buffer.from(writes[2].path.split("/").at(-1)!, "base64url").toString(),
  ).toBe(own.resource);
  expect(
    await page.evaluate(() =>
      JSON.stringify([
        Object.entries(localStorage),
        Object.entries(sessionStorage),
      ]),
    ),
  ).not.toContain("write-only-canary");
});

test("Registry MCP registration bounds scope choices and remains available when Connect is skipped", async ({
  page,
}) => {
  await setup(page, ["registry.create", "secret.use"]);
  let registered: Record<string, unknown> | null = null;
  await page.route("**/api/registry", (route) => {
    registered = route.request().postDataJSON();
    return route.fulfill({ json: registered });
  });
  await page.goto("/registry");
  await page
    .getByRole("button", { name: "Register entity", exact: true })
    .click();
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("Entity type").selectOption("tool");
  await dialog.getByLabel("Description", { exact: true }).fill("MCP tool");
  await dialog
    .getByLabel("Connection type", { exact: true })
    .selectOption("mcp");
  await dialog
    .getByLabel("Endpoint", { exact: true })
    .fill("https://mcp.example/mcp");
  await dialog.getByLabel("MCP tool name", { exact: true }).fill("search");
  await dialog
    .getByLabel("Declared OAuth scopes (space separated)")
    .fill("read admin");
  await expect(
    dialog.getByRole("checkbox", { name: "read", exact: true }),
  ).toBeChecked();
  await expect(
    dialog.getByRole("checkbox", { name: "admin", exact: true }),
  ).toHaveCount(0);
  await expect(
    dialog.getByRole("checkbox", { name: "write", exact: true }),
  ).toHaveCount(0);
  await dialog.getByRole("button", { name: "Skip", exact: true }).click();
  await dialog
    .getByRole("button", { name: "Register entity", exact: true })
    .click();
  await expect.poll(() => registered).not.toBeNull();
  expect(registered).toMatchObject({
    config: { transport: { transport: "mcp", scopes: ["read", "admin"] } },
  });
});

test("Tenant Administrator can disable and re-enable Preinstalled tools in Execution settings", async ({
  page,
}) => {
  let settings = {
    ...defaultExecutionSettings,
    disabled_preinstalled_tools: [] as string[],
    preinstalled_tools: [
      {
        id: "aidash.web_request",
        name: "web_request",
        description: "Send an HTTP request",
      },
      {
        id: "aidash.preinstalled.exa_search",
        name: "exa_search",
        description: "Search the web with Exa",
      },
    ],
  };
  await setup(page, ["tenant.update"]);
  await page.route("**/api/tenants/alpha/execution-settings", async (route) => {
    const request = route.request();
    if (request.method() === "GET") {
      return route.fulfill({ json: settings });
    }
    if (request.method() === "PUT") {
      const body = request.postDataJSON() as {
        lease_recovery_limit: number;
        disabled_preinstalled_tools?: string[];
        expected_revision: number;
      };
      expect(body.expected_revision).toBe(settings.revision);
      settings = {
        ...settings,
        lease_recovery_limit: body.lease_recovery_limit,
        disabled_preinstalled_tools: body.disabled_preinstalled_tools ?? [],
        revision: settings.revision + 1,
      };
      return route.fulfill({ json: settings });
    }
    return route.fallback();
  });

  await page.goto("/trust?view=authorization");
  const executionPanel = panel(page, "Execution settings");
  const webRequest = executionPanel.getByRole("checkbox", {
    name: /web_request/,
  });
  const exaSearch = executionPanel.getByRole("checkbox", {
    name: /exa_search/,
  });
  await expect(webRequest).toBeChecked();
  await expect(exaSearch).toBeChecked();

  await webRequest.uncheck();
  await executionPanel
    .getByRole("button", { name: "Save", exact: true })
    .first()
    .click();
  await expect(executionPanel.getByRole("status")).toHaveText("Saved.");
  await expect(webRequest).not.toBeChecked();
  expect(settings.disabled_preinstalled_tools).toEqual(["aidash.web_request"]);

  await webRequest.check();
  await executionPanel
    .getByRole("button", { name: "Save", exact: true })
    .first()
    .click();
  await expect(executionPanel.getByRole("status")).toHaveText("Saved.");
  await expect(webRequest).toBeChecked();
  expect(settings.disabled_preinstalled_tools).toEqual([]);
});

test("Tenant Administrator controls adaptive storage settings within Deployment bounds", async ({
  page,
}) => {
  const mib = 1 << 20;
  let settings = structuredClone(defaultExecutionSettings);
  await setup(page, ["tenant.update"]);
  await page.route("**/api/tenants/alpha/execution-settings", async (route) => {
    const request = route.request();
    if (request.method() === "GET") {
      return route.fulfill({ json: settings });
    }
    if (request.method() === "PUT") {
      const body = request.postDataJSON() as {
        lease_recovery_limit: number;
        topology_max_rounds?: number;
        task_pod?: {
          storage_bytes?: number;
          start_storage_bytes?: number;
          floor_storage_bytes?: number;
          adaptive_storage?: boolean;
        };
        expected_revision: number;
      };
      expect(body.expected_revision).toBe(settings.revision);
      const override = body.task_pod ?? {};
      settings = {
        ...settings,
        lease_recovery_limit: body.lease_recovery_limit,
        topology_max_rounds:
          body.topology_max_rounds ?? settings.topology_max_rounds,
        task_pod: {
          ...settings.task_pod,
          capacity: {
            ...settings.task_pod.capacity,
            storage_bytes: override.storage_bytes ?? 20 * 1024 ** 3,
          },
          start_storage_bytes: override.start_storage_bytes ?? 2 * 1024 ** 3,
          floor_storage_bytes: override.floor_storage_bytes ?? 1 * 1024 ** 3,
          adaptive_storage:
            override.adaptive_storage ??
            (settings.task_pod_maximum.adaptive_storage === false
              ? false
              : true),
          storage_source:
            override.storage_bytes != null ? "tenant" : "built_in",
          start_storage_source:
            override.start_storage_bytes != null ? "tenant" : "built_in",
          floor_storage_source:
            override.floor_storage_bytes != null ? "tenant" : "built_in",
          adaptive_storage_source:
            override.adaptive_storage != null
              ? "tenant"
              : settings.task_pod_maximum.adaptive_storage === false
                ? "deployment"
                : "built_in",
        },
        task_pod_override: override,
        revision: settings.revision + 1,
      };
      return route.fulfill({ json: settings });
    }
    return route.fallback();
  });

  await page.goto("/trust?view=authorization");
  const executionPanel = panel(page, "Execution settings");
  await expect(
    executionPanel.getByLabel("Storage ceiling (MiB)"),
  ).toBeVisible();
  await expect(
    executionPanel.getByLabel("Initial storage (MiB)"),
  ).toBeVisible();
  await expect(
    executionPanel.getByLabel("Minimum storage (MiB)"),
  ).toBeVisible();
  const adaptiveSelect = executionPanel.getByLabel("Adaptive storage");
  await expect(adaptiveSelect).toHaveValue("");

  // Reject inverted floor > start before calling PUT.
  await executionPanel.getByLabel("Initial storage (MiB)").fill("1024");
  await executionPanel.getByLabel("Minimum storage (MiB)").fill("2048");
  await executionPanel
    .getByRole("button", { name: "Save", exact: true })
    .first()
    .click();
  await expect(executionPanel.getByRole("alert")).toContainText(
    "0 < minimum <= initial <= ceiling",
  );

  // Valid Tenant overrides save cleanly.
  await executionPanel.getByLabel("Storage ceiling (MiB)").fill("8192");
  await executionPanel.getByLabel("Initial storage (MiB)").fill("3072");
  await executionPanel.getByLabel("Minimum storage (MiB)").fill("1024");
  await adaptiveSelect.selectOption("false");
  await executionPanel
    .getByRole("button", { name: "Save", exact: true })
    .first()
    .click();
  await expect(executionPanel.getByRole("status")).toHaveText("Saved.");
  expect(settings.task_pod_override).toMatchObject({
    storage_bytes: 8192 * mib,
    start_storage_bytes: 3072 * mib,
    floor_storage_bytes: 1024 * mib,
    adaptive_storage: false,
  });

  // Deployment disabling adaptive storage prevents enabling it and enforces bounds.
  settings = {
    ...settings,
    task_pod: {
      ...settings.task_pod,
      adaptive_storage: false,
      adaptive_storage_source: "deployment",
    },
    task_pod_override: {},
    task_pod_minimum: { floor_storage_bytes: 512 * mib },
    task_pod_maximum: {
      adaptive_storage: false,
      start_storage_bytes: 4096 * mib,
    },
    revision: settings.revision + 1,
  };
  await page.reload();
  const reloadedPanel = panel(page, "Execution settings");
  await expect(
    reloadedPanel.getByText("Disabled by Deployment bounds."),
  ).toBeVisible();
  await expect(
    reloadedPanel
      .getByLabel("Adaptive storage")
      .locator('option[value="true"]'),
  ).toBeDisabled();

  await reloadedPanel.getByLabel("Initial storage (MiB)").fill("5120");
  await reloadedPanel
    .getByRole("button", { name: "Save", exact: true })
    .first()
    .click();
  await expect(reloadedPanel.getByRole("alert")).toContainText(
    "outside the Deployment bounds",
  );

  await reloadedPanel.getByLabel("Initial storage (MiB)").fill("3072");
  await reloadedPanel.getByLabel("Minimum storage (MiB)").fill("512");
  await reloadedPanel
    .getByRole("button", { name: "Save", exact: true })
    .first()
    .click();
  await expect(reloadedPanel.getByRole("status")).toHaveText("Saved.");
});

test("a repeat charge decision names the pending switch and attempt", async ({
  page,
}) => {
  await setup(page, ["tenant.update"]);
  const active = { id: "original", version: "1.0.0" };
  const pending = { id: "replacement", version: "1.0.0" };
  const attempt = "298fd6b8-8e63-40b4-8c8b-c631ad6dc241";
  const writes: unknown[] = [];
  await page.route("**/api/tenants/alpha/embedding-settings", (route) => {
    if (route.request().method() === "PUT")
      writes.push(route.request().postDataJSON());
    return route.fulfill({
      json: {
        settings: {
          active,
          pending: writes.length ? null : pending,
          revision: writes.length ? 8 : 7,
        },
        embeddings: [active, pending],
        estimate: null,
        retry: writes.length
          ? null
          : {
              attempt,
              source: "thread",
              ordinal: 0,
              target: "replacement@1.0.0",
              cost_micros: null,
            },
      },
    });
  });
  await page.goto("/trust?view=authorization");
  const notice = page.getByRole("region", {
    name: "Model switch paused at revision 7",
  });
  await expect(notice).toContainText("replacement@1.0.0");
  await expect(notice).toContainText("cost is unknown");
  expect(writes).toEqual([]);
  await notice.getByRole("button", { name: "Cancel this switch" }).click();
  await expect(notice).toHaveCount(0);
  expect(writes).toEqual([
    {
      embedding: pending,
      expected_revision: 7,
      retry: { attempt, decision: "decline" },
    },
  ]);
  await expect(panel(page, "Embedding model")).toContainText("original@1.0.0");
});
