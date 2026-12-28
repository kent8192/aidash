import { mkdirSync, mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test, expect } from "@playwright/test";
import { installBearerDashboard } from "./auth-fixture";
import {
  routeRegistryVersions,
  routeTenantActions,
  tenantSubject,
} from "./registry-fixture";

test.beforeEach(async ({ page }) => {
  await installBearerDashboard(page, "fixture-token", {
    tenant: tenantSubject.tenant,
    name: tenantSubject.subject,
  });
  await page.addInitScript(() => {
    localStorage.setItem("aidash-locale", "en-US");
  });
  await page.route("**/api/**", async (route) => {
    const path = new URL(route.request().url()).pathname;
    if (path === "/api/events/stream") return route.abort();
    if (path === "/api/session")
      return route.fulfill({
        json: {
          access: tenantSubject,
          node_id: "aidash://test",
        },
      });
    if (path === "/api/state")
      return route.fulfill({
        json: {
          access: tenantSubject,
          deployment: {
            id: "aidash://test",
            endpoint: "http://localhost",
            protocol_version: "0.1",
            key: null,
          },
          registry: [
            {
              id: "coordinator",
              version: "2.0.0",
              kind: "agent",
              name: { en: "Coordinator" },
              description: { en: "Coordinator" },
              config: {},
              schema: {},
              capabilities: [],
              languages: [],
              tags: [],
              skills: [],
            },
            {
              id: "fixture-model",
              version: "1.0.0",
              kind: "model",
              name: { en: "Fixture model" },
              description: { en: "Model" },
              config: {},
              schema: {},
              capabilities: [],
              languages: [],
              tags: [],
              skills: [],
            },
            {
              id: "source-selector",
              version: "2.0.0",
              kind: "decider",
              name: { en: "Source selector" },
              description: { en: "Scored context" },
              config: { hook: "context_selection" },
              schema: {},
              capabilities: [],
              languages: [],
              tags: [],
              skills: [],
            },
            ...["1.0.0", "2.0.0"].map((version) => ({
              id: "shared-tool",
              version,
              kind: "tool",
              name: { en: "Shared tool" },
              description: { en: "Fixture" },
              config: {},
              schema: {},
              capabilities: [],
              languages: [],
              tags: [],
              skills: [],
            })),
          ],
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
    if (path === "/api/registry" && route.request().method() === "POST")
      return route.fulfill({ json: route.request().postDataJSON() });
    return route.fulfill({ json: [] });
  });
  await routeTenantActions(page, ["registry.create"], {
    deployment: "aidash://test",
  });
  await routeRegistryVersions(page, () => []);
  await page.goto("/registry");
  await page
    .getByRole("button", { name: "Register entity", exact: true })
    .click();
  await page
    .getByRole("dialog")
    .getByLabel("Description", { exact: true })
    .fill("Fixture configuration");
});

test("delegates ID generation to the server on registration and retry", async ({
  page,
}) => {
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("Entity type").selectOption("skill");
  await dialog.getByLabel("Instructions").fill("Retry safely.");
  let fail = true;
  await page.route("**/api/registry", async (route) => {
    if (route.request().method() !== "POST") return route.fallback();
    if (fail) {
      fail = false;
      return route.fulfill({
        status: 503,
        contentType: "application/json",
        body: JSON.stringify({ error: "temporary failure" }),
      });
    }
    return route.fallback();
  });
  const first = page.waitForRequest(
    (request) =>
      request.url().endsWith("/api/registry") && request.method() === "POST",
  );
  await dialog
    .getByRole("button", { name: "Register entity", exact: true })
    .click();
  const firstRequest = await first;
  const firstBody = firstRequest.postDataJSON();
  const key = firstRequest.headers()["idempotency-key"];
  expect(key).toMatch(/^[0-9a-f-]{36}$/);
  expect(firstBody.id).toBe("");
  await expect(dialog.getByLabel("Entity ID")).toHaveCount(0);
  await expect(dialog.getByText(/UUID/i)).toHaveCount(0);
  await expect(page.getByRole("alert")).toContainText("temporary failure");
  const second = page.waitForRequest(
    (request) =>
      request.url().endsWith("/api/registry") && request.method() === "POST",
  );
  await dialog
    .getByRole("button", { name: "Register entity", exact: true })
    .click();
  const secondRequest = await second;
  expect(secondRequest.postDataJSON().id).toBe(firstBody.id);
  expect(secondRequest.headers()["idempotency-key"]).toBe(key);
});

test("MCP settings and nested arguments serialize without JSON input", async ({
  page,
}, testInfo) => {
  await page.setViewportSize({ width: 390, height: 844 });
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("Entity type").selectOption("tool");
  await dialog.getByLabel("Connection type").selectOption("mcp");
  await dialog
    .getByLabel("Endpoint", { exact: true })
    .fill("https://example.com/mcp");
  await dialog.getByLabel("MCP tool name").fill("search");
  await dialog.getByLabel("What a call does").selectOption("unsafe");
  await expect(dialog.getByLabel("Request key argument")).toHaveCount(0);
  await expect(
    dialog.getByLabel("What a call does").locator("option"),
  ).toHaveText([
    "Reads only (needs no approval)",
    "May change things (asks for approval)",
  ]);
  // Tool transports never name a Deployment secret (#296).
  await expect(dialog.getByLabel("Use configured credentials")).toHaveCount(0);
  await dialog
    .getByRole("button", { name: "Add argument", exact: true })
    .click();
  await dialog.getByLabel("Argument name", { exact: true }).fill("filters");
  await dialog.getByLabel("Value type").selectOption("object");
  await dialog
    .getByRole("button", { name: "Add argument", exact: true })
    .first()
    .click();
  await dialog
    .getByLabel("Argument name", { exact: true })
    .nth(1)
    .fill("limit");
  await dialog.getByLabel("Value type").nth(1).selectOption("integer");
  expect(
    await page.evaluate(
      () => document.documentElement.scrollWidth <= window.innerWidth,
    ),
  ).toBe(true);
  await page.screenshot({
    path: testInfo.outputPath("configuration-mobile.png"),
    fullPage: true,
  });
  const posted = page.waitForRequest(
    (request) =>
      request.url().endsWith("/api/registry") && request.method() === "POST",
  );
  await dialog
    .getByRole("button", { name: "Register entity", exact: true })
    .click();
  expect((await posted).postDataJSON()).toMatchObject({
    config: {
      registry_deployment: "aidash://test",
      provider: "integration.mcp@1",
      operation: "invoke",
      default_alias: "integration_invoke",
      tier: "integration",
      narrow: {},
      transport: {
        transport: "mcp",
        endpoint: "https://example.com/mcp",
        tool_name: "search",
        replay: "unsafe",
        idempotency_argument: null,
      },
    },
    schema: {
      properties: {
        filters: {
          type: "object",
          properties: { limit: { type: "integer" } },
          required: ["limit"],
        },
      },
      required: ["filters"],
    },
  });
});

test("a replay choice made while an MCP hint is pending wins over a late answer", async ({
  page,
}) => {
  let release!: () => void;
  const answered = new Promise<void>((resolve) => {
    release = resolve;
  });
  await page.route("**/api/registry/mcp-tool-hint", async (route) => {
    await answered;
    return route.fulfill({ json: { read_only_hint: true } });
  });
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("Entity type").selectOption("tool");
  await dialog.getByLabel("Connection type").selectOption("mcp");
  await dialog
    .getByLabel("Endpoint", { exact: true })
    .fill("https://example.com/mcp");
  await dialog.getByLabel("MCP tool name").fill("search");
  const replay = dialog.getByLabel("What a call does");
  await replay.selectOption("read_only");
  await dialog
    .getByRole("button", { name: "Check the server's hint", exact: true })
    .click();
  // The person's explicit unsafe choice arrives while the request is pending.
  await replay.selectOption("unsafe");
  release();
  await expect(replay).toHaveValue("unsafe");
  await expect(
    dialog.getByText(/The server hints that this tool only reads/),
  ).toHaveCount(0);
});

test("a folder of documents fills a Reference Source after a person reviews its files", async ({
  page,
}) => {
  const folder = mkdtempSync(join(tmpdir(), "reference-folder-"));
  mkdirSync(join(folder, "backend"));
  mkdirSync(join(folder, ".git"));
  writeFileSync(join(folder, "backend", "api.md"), "# API\n");
  writeFileSync(join(folder, "secrets.md"), "token\n");
  writeFileSync(join(folder, "scan.pdf"), "%PDF-1.7\n");
  writeFileSync(join(folder, ".git", "config"), "hidden\n");
  writeFileSync(join(folder, "empty.md"), "");
  // Each file goes as a resumable upload (tus 1.0, ADR 0168), then becomes
  // a Reference file at its path in the folder.
  const parts = new Map<string, string>();
  await page.route("**/api/uploads**", (route) => {
    const request = route.request();
    if (request.method() === "POST") {
      const id = `00000000-0000-4000-8000-${String(parts.size + 1).padStart(12, "0")}`;
      parts.set(id, "");
      return route.fulfill({
        status: 201,
        headers: { "Tus-Resumable": "1.0.0", Location: `/api/uploads/${id}` },
      });
    }
    const id = new URL(request.url()).pathname.split("/")[3];
    parts.set(id, parts.get(id) + (request.postDataBuffer()?.toString() ?? ""));
    return route.fulfill({
      status: 204,
      headers: {
        "Tus-Resumable": "1.0.0",
        "Upload-Offset": String(parts.get(id)!.length),
      },
    });
  });
  const sent: { path: string; data: string }[] = [];
  await page.route("**/api/references", (route) => {
    const { upload_id, path } = route.request().postDataJSON();
    const index = sent.length;
    sent.push({ path, data: parts.get(upload_id)! });
    const reference = {
      reference_id: `reference-${index}`,
      state: "ready",
      page_count: path.endsWith(".pdf") ? 2 : null,
      pages_without_text: path.endsWith(".pdf") ? [1, 2] : [],
    };
    return route.fulfill({
      json: {
        reference,
        reused: false,
        attachment: {
          reference_id: reference.reference_id,
          digest: "a".repeat(64),
          path,
        },
      },
    });
  });
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("Entity type").selectOption("source");
  await dialog
    .getByLabel("Context source")
    .selectOption("reference_attachments");

  await dialog.getByLabel("Add folder", { exact: true }).setInputFiles(folder);

  await expect(dialog.getByText("Secrets are not detected")).toBeVisible();
  await expect(dialog.getByRole("checkbox", { name: "empty.md" })).toHaveCount(
    0,
  );
  await expect(dialog.getByText(".git/config")).toHaveCount(0);
  await dialog.getByRole("checkbox", { name: "secrets.md" }).uncheck();
  await dialog
    .getByRole("button", { name: "Add 2 documents", exact: true })
    .click();

  await expect(dialog.getByText("None of the 2 pages has text")).toBeVisible();
  expect(sent.map(({ path }) => path)).toEqual(["backend/api.md", "scan.pdf"]);
  expect(sent[0].data).toBe("# API\n");
  const settings = JSON.parse(
    await dialog.getByLabel("Source settings (JSON)").inputValue(),
  );
  expect(settings.references.map((r: { path: string }) => r.path)).toEqual([
    "backend/api.md",
    "scan.pdf",
  ]);
});

test("an External service form submits its destination, methods and Secret attachment", async ({
  page,
}) => {
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("Entity type").selectOption("external_service");
  await dialog
    .getByLabel("Destination HTTPS URL")
    .fill("https://images.example.test/v1/");
  await dialog.getByRole("checkbox", { name: "POST", exact: true }).check();
  await dialog
    .getByLabel("Tenant Secret (optional)", { exact: true })
    .fill("image-key");
  await dialog
    .getByLabel("Authentication", { exact: true })
    .selectOption("header");
  await dialog.getByLabel("Header name", { exact: true }).fill("X-API-Key");
  await expect(dialog.locator('textarea[name="config"]')).toHaveCount(0);
  const posted = page.waitForRequest(
    (request) =>
      request.url().endsWith("/api/registry") && request.method() === "POST",
  );
  await dialog
    .getByRole("button", { name: "Register entity", exact: true })
    .click();
  expect((await posted).postDataJSON()).toMatchObject({
    kind: "external_service",
    config: {
      base_url: "https://images.example.test/v1/",
      methods: ["GET", "POST"],
      secret: "image-key",
      authentication: { type: "header", name: "X-API-Key" },
    },
  });
});

test("source declarations preserve exact tools and prevent mandatory Home filtering", async ({
  page,
}) => {
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("Entity type").selectOption("source");
  await dialog
    .getByLabel("Context source", { exact: true })
    .selectOption("workspace_retrieval");
  await dialog.getByLabel("Configure an explicit source declaration").check();
  await dialog
    .getByLabel("Provider operation: provider", { exact: true })
    .fill("thread");
  await dialog
    .getByLabel("Provider operation", { exact: true })
    .fill("retrieve");
  await dialog.getByLabel("Pin policy").selectOption("on_demand");
  await dialog.getByLabel("Required-Home contribution").check();
  await expect(dialog.getByLabel("Pin policy")).toHaveValue("always");
  await expect(
    dialog.getByLabel("Pin policy").locator('option[value="on_demand"]'),
  ).toBeDisabled();
  await expect(dialog.getByLabel("Query policy")).toHaveValue("");
  await dialog
    .getByLabel("Query policy")
    .selectOption("accepted-inputs-first@1");
  const read = dialog.getByLabel("Exact read tools");
  const version = JSON.stringify({
    registry_deployment: "aidash://test",
    id: "shared-tool",
    version: "2.0.0",
  });
  await read.selectOption(version);
  const posted = page.waitForRequest(
    (request) =>
      request.url().endsWith("/api/registry") && request.method() === "POST",
  );
  await dialog
    .getByRole("button", { name: "Register entity", exact: true })
    .click();
  expect((await posted).postDataJSON().config.context_source).toMatchObject({
    provider: "thread",
    operation: "retrieve",
    pin: { policy: "always" },
    tools: {
      read: [
        {
          registry_deployment: "aidash://test",
          id: "shared-tool",
          version: "2.0.0",
        },
      ],
    },
    query: "accepted-inputs-first@1",
    volatility: "step",
    required_home: true,
  });
});
