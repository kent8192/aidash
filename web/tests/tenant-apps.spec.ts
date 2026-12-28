import { expect, test, type Page } from "@playwright/test";
import { installBearerDashboard } from "./auth-fixture";
import {
  defaultNode,
  emptyOrgChart,
  tenantSubject,
  routeTenantActions,
} from "./registry-fixture";

/**
 * Mocked Playwright UI tests for Tenant Apps (#1658).
 *
 * Stage 3 integration note: register `"tenant-apps.spec.ts"` in
 * `web/playwright.ui.config.ts` once `main.tsx`, `app-shell.tsx`,
 * `collaboration/model.ts`, and `approval-review.tsx` wire up the components
 * under `web/src/tenant-apps/`.
 */

const APP_ORIGIN = "https://plc-invoice.aidashusercontent.app";
const NODE_ADDRESS = `aidash://node/${defaultNode.name}`;
const NODE_FIXTURE = { ...defaultNode, address: NODE_ADDRESS };
const SANDBOX_VALUE =
  "allow-scripts allow-same-origin allow-forms allow-popups allow-downloads";

const sampleApps = [
  {
    id: "acme/invoice-board",
    source: "marketplace",
    name: { en: "Invoice Board", ja: "請求書ボード" },
    description: { en: "Review and track tenant invoices." },
    versions: [
      {
        id: "acme/invoice-board",
        version: "1.0.0",
        source: "marketplace",
        name: { en: "Invoice Board", ja: "請求書ボード" },
        description: { en: "Initial release." },
        declared_effects: ["records:read", "aidash:tasks"],
        bundled_tools: [],
        settings_schema: {
          type: "object",
          required: ["collection"],
          properties: { collection: { type: "string" } },
        },
        approved: true,
        withdrawn: false,
        created_at: "2026-12-18T00:00:00Z",
      },
      {
        id: "acme/invoice-board",
        version: "2.0.0",
        source: "marketplace",
        name: { en: "Invoice Board", ja: "請求書ボード" },
        description: { en: "Adds write actions and bundled tool." },
        declared_effects: [
          "records:read",
          "records:write",
          "aidash:tasks",
          "notify",
          "events:emit",
        ],
        bundled_tools: [
          {
            name: "export_csv",
            runtime: "python",
            declared_effects: ["records:read", "aidash:drive"],
          },
        ],
        settings_schema: {
          type: "object",
          required: ["collection"],
          properties: { collection: { type: "string" } },
        },
        approved: true,
        withdrawn: false,
        created_at: "2026-12-19T00:00:00Z",
      },
    ],
    serving: {
      app_id: "acme/invoice-board",
      version: "1.0.0",
      pod_status: "running",
      always_on: false,
    },
    placements: [
      {
        id: "plc-invoice",
        app_id: "acme/invoice-board",
        app_name: { en: "Invoice Board", ja: "請求書ボード" },
        source: "marketplace",
        scope: "node",
        node: defaultNode.name,
        allowed_nodes: [],
        name: "Invoices Queue",
        origin: APP_ORIGIN,
        settings: { collection: "invoices" },
        viewer_restriction: null,
        pinned: false,
        serving_version: "1.0.0",
        pod_status: "running",
        last_opened_at: "2026-12-19T08:00:00Z",
        updated_at: "2026-12-19T08:00:00Z",
        revision: 1,
      },
      {
        id: "plc-directory",
        app_id: "aidash/collection-view",
        app_name: { en: "Collection view", ja: "コレクションビュー" },
        source: "builtin",
        scope: "tenant",
        node: null,
        allowed_nodes: [],
        name: "Shared Directory",
        origin: "https://plc-directory.aidashusercontent.app",
        settings: { collection: "directory" },
        viewer_restriction: null,
        pinned: true,
        serving_version: "1.0.0",
        pod_status: "running",
        last_opened_at: "2026-12-19T07:00:00Z",
        updated_at: "2026-12-19T07:00:00Z",
        revision: 1,
      },
    ],
  },
];

async function mockTenantAppsDashboard(
  page: Page,
  options: {
    cookieDropped?: boolean;
    iframeCookieDropHtml?: boolean;
    /** The template version each draft answers with, in turn. */
    draftDigests?: string[];
    publishRefused?: boolean;
    /** The first app was customized from one that has a newer version. */
    customized?: boolean;
  } = {},
) {
  const apps = structuredClone(sampleApps);
  if (options.customized) {
    Object.assign(apps[0], {
      upstream_update: {
        app_id: "acme/original",
        from: "1.0.0",
        latest: "1.1.0",
        listing: "k",
        mergeable: true,
      },
    });
    for (const version of apps[0].versions)
      Object.assign(version, { customized_from: "acme/original@1.0.0" });
  }
  const access = tenantSubject;
  await installBearerDashboard(page, "fixture", {
    tenant: "acme",
    name: "alice",
  });
  await page.addInitScript(() => {
    localStorage.setItem("aidash-locale", "en-US");
  });

  const mutations: Array<{ method: string; path: string; body: unknown }> = [];
  const ticketRequests: Array<{ path: string }> = [];

  await page.context().route(`${APP_ORIGIN}/**`, async (route) => {
    if (options.iframeCookieDropHtml) {
      await route.fulfill({
        status: 403,
        contentType: "text/html; charset=utf-8",
        body: `<!doctype html><html><body>
          <main data-path="/board/q4">
            <button id="aidash-open-new-tab" type="button">Open in new tab</button>
          </main>
          <script>
            if (window.parent && window.parent !== window) {
              window.parent.postMessage({ type: "aidash:cookie-dropped", reason: "detected" }, "*");
              document.getElementById("aidash-open-new-tab").addEventListener("click", () => {
                window.parent.postMessage({ type: "aidash:cookie-dropped", reason: "open_new_tab" }, "*");
              });
            }
          </script>
        </body></html>`,
      });
      return;
    }
    await route.fulfill({
      status: 200,
      contentType: "text/html",
      body: `<!doctype html><html><body>
        <main id="app">Embedded Tenant App</main>
        <script>
          window.__receivedContext = [];
          window.addEventListener("message", (event) => {
            if (event.data && event.data.type === "aidash:context") {
              window.__receivedContext.push(event.data);
            }
          });
        </script>
      </body></html>`,
    });
  });

  await page.route("**/api/**", async (route) => {
    const request = route.request();
    const url = new URL(request.url());
    const path = url.pathname;
    const method = request.method();

    if (path === "/api/events/stream") return route.abort();
    if (path === "/api/session") {
      return route.fulfill({ json: { access, node_id: NODE_ADDRESS } });
    }
    if (path === "/api/tenants/acme/nodes") {
      return route.fulfill({ json: [NODE_FIXTURE] });
    }
    if (path === "/api/state") {
      return route.fulfill({
        json: {
          access,
          node: { id: NODE_ADDRESS },
          deployment: {
            id: NODE_ADDRESS,
            endpoint: "http://localhost",
            protocol_version: "0.1",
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
    }
    if (path.endsWith("/org-chart")) {
      return route.fulfill({ json: emptyOrgChart });
    }
    if (path === "/api/tenant-apps" && method === "GET") {
      return route.fulfill({ json: apps });
    }
    if (path === "/api/app-placements" && method === "GET") {
      return route.fulfill({ json: apps.flatMap((app) => app.placements) });
    }
    if (path === "/api/app-placements/warm" && method === "POST") {
      return route.fulfill({ status: 204 });
    }
    if (
      path === "/api/app-placements/plc-invoice/ticket" &&
      method === "POST"
    ) {
      const body = request.postDataJSON() as { path?: string } | null;
      ticketRequests.push({ path: body?.path ?? "/" });
      if (options.cookieDropped) {
        return route.fulfill({
          status: 403,
          json: { code: "COOKIE_REQUIRED", error: "Embedded cookie dropped" },
        });
      }
      return route.fulfill({
        json: {
          url: `${APP_ORIGIN}/_aidash/ticket?t=one-time&to=${encodeURIComponent(body?.path ?? "/")}`,
          origin: APP_ORIGIN,
          expires_at: "2026-12-19T09:00:00Z",
          pod_status: "running",
        },
      });
    }
    if (path === "/api/app-placements/plc-invoice/duty-drafts") {
      const body = request.postDataJSON();
      mutations.push({ method, path, body });
      return route.fulfill({
        json: {
          template_id: "follow",
          template_version: "1.0.0",
          digest: options.draftDigests?.shift() ?? "sha256:shown",
          name: "Follow late invoices",
          description: "Tells you when an invoice is late.",
          node: defaultNode.name,
          definition: {
            title: "Late invoices",
            mission: "Watch the invoices board.",
            procedure: "Compare every due date with today.",
            router_tool: "acme/invoice-board.sort@1.0.0",
            watcher: {
              every_seconds: 900,
              script: { language: "python", source: "print([])" },
              cron: { expression: "0 9 * * 1", time_zone: "Asia/Tokyo" },
            },
          },
          triggers: [
            { kind: "duty_completed", source_duty_id: "duty-1" },
            { kind: "node_event", allow_own_events: true },
          ],
        },
      });
    }
    if (path === "/api/app-placements/plc-invoice/duties") {
      const body = request.postDataJSON();
      mutations.push({ method, path, body });
      if (body.digest === "sha256:stale")
        return route.fulfill({
          status: 409,
          json: { code: "DUTY_TEMPLATE_CHANGED", error: "read it again" },
        });
      return route.fulfill({
        status: 201,
        json: { duty_id: "duty-9", thread_id: "th-9" },
      });
    }
    if (path === "/api/app-placements/plc-invoice/pin" && method === "POST") {
      apps[0].placements[0].pinned = true;
      mutations.push({ method, path, body: null });
      return route.fulfill({ json: apps[0].placements[0] });
    }
    if (
      path === "/api/tenant-apps/acme%2Finvoice-board/serving-version" &&
      method === "POST"
    ) {
      const body = request.postDataJSON() as { version: string };
      apps[0].serving.version = body.version;
      mutations.push({ method, path, body });
      return route.fulfill({ json: apps[0].serving });
    }
    if (
      path === "/api/tenant-apps/acme%2Finvoice-board/always-on" &&
      method === "PATCH"
    ) {
      const body = request.postDataJSON() as { always_on: boolean };
      apps[0].serving.always_on = body.always_on;
      mutations.push({ method, path, body });
      return route.fulfill({ json: apps[0].serving });
    }
    if (path.endsWith("/publish") && method === "POST") {
      const body = request.postDataJSON();
      mutations.push({ method, path, body });
      return options.publishRefused
        ? route.fulfill({
            status: 403,
            json: { error: "marketplace.publish is not allowed" },
          })
        : route.fulfill({ json: { key: "k", digest: "sha256:k" } });
    }
    if (path.endsWith("/trial") && method === "POST") {
      const body = request.postDataJSON() as {
        settings: Record<string, unknown>;
      };
      mutations.push({ method, path, body });
      if (!("collection" in body.settings))
        return route.fulfill({
          status: 400,
          json: {
            code: "INVALID_SETTINGS",
            error: "placement settings failed schema validation",
            errors: [{ path: "/collection", message: "is required" }],
          },
        });
      return route.fulfill({
        json: {
          ...apps[0].placements[0],
          id: "trial-1",
          settings: body.settings,
          serving_version: "2.0.0",
          pod_status: "starting",
        },
      });
    }
    if (path === "/api/app-placements/trial-1/ticket") {
      mutations.push({ method, path, body: request.postDataJSON() });
      return route.fulfill({
        json: {
          url: `${APP_ORIGIN}/_aidash/ticket?t=one-time`,
          origin: APP_ORIGIN,
          expires_at: "2026-12-19T09:00:00Z",
          pod_status: "running",
        },
      });
    }
    if (path.endsWith("/withdraw") && method === "POST") {
      const body = request.postDataJSON();
      mutations.push({ method, path, body });
      return route.fulfill({ status: 204 });
    }

    return route.fulfill({ json: [] });
  });

  return { mutations, apps, ticketRequests };
}

test("Apps rail menu lists Node and Tenant placements and toggles pin", async ({
  page,
}) => {
  const { mutations } = await mockTenantAppsDashboard(page);
  await page.goto("/collaboration");

  await page.getByRole("button", { name: "Apps" }).click();
  const menu = page.getByRole("dialog", { name: "Apps menu" });
  await expect(menu.getByText("Node apps")).toBeVisible();
  await expect(menu.getByText("Tenant apps")).toBeVisible();
  await expect(menu.getByText("Invoices Queue").first()).toBeVisible();
  await expect(menu.getByText("Shared Directory").first()).toBeVisible();

  await menu
    .getByRole("button", { name: "Pin: Invoices Queue" })
    .first()
    .click();
  await expect
    .poll(() =>
      mutations.some(
        (entry) => entry.path === "/api/app-placements/plc-invoice/pin",
      ),
    )
    .toBe(true);
});

test("embedded Tenant App enforces iframe sandbox and syncs theme and locale without settings", async ({
  page,
}) => {
  await mockTenantAppsDashboard(page);
  await page.goto(`/nodes/${defaultNode.name}/apps/plc-invoice`);

  const iframe = page.locator('iframe[title="Invoices Queue"]');
  await expect(iframe).toBeVisible();
  await expect(iframe).toHaveAttribute("sandbox", SANDBOX_VALUE);
  const sandbox = (await iframe.getAttribute("sandbox")) ?? "";
  expect(sandbox).not.toContain("allow-top-navigation");

  const frame = page.frameLocator('iframe[title="Invoices Queue"]');
  await expect(frame.locator("#app")).toHaveText("Embedded Tenant App");

  const received = await frame.locator("body").evaluate(() => {
    return (
      window as unknown as {
        __receivedContext?: Array<Record<string, unknown>>;
      }
    ).__receivedContext;
  });
  expect(received?.length).toBeGreaterThan(0);
  const latest = received![received!.length - 1];
  expect(latest).toMatchObject({
    type: "aidash:context",
    locale: "en-US",
    node: defaultNode.name,
    placementId: "plc-invoice",
  });
  expect("settings" in latest).toBe(false);

  // A page the frame loads later, such as the app after its waiting page, gets
  // the context too.
  await frame.locator("body").evaluate(() => {
    document.title = "first";
    window.location.reload();
  });
  await expect
    .poll(async () =>
      frame
        .locator("body")
        .evaluate(
          () =>
            document.title !== "first" &&
            (
              (window as unknown as { __receivedContext?: unknown[] })
                .__receivedContext ?? []
            ).length > 0,
        ),
    )
    .toBe(true);

  // Toggle dashboard theme and verify bridge re-syncs without settings.
  await page
    .getByRole("button", { name: /Switch to (light|dark) theme/ })
    .click();
  await expect
    .poll(async () =>
      frame.locator("body").evaluate(() => {
        const list =
          (
            window as unknown as {
              __receivedContext?: Array<Record<string, unknown>>;
            }
          ).__receivedContext ?? [];
        return list.length;
      }),
    )
    .toBeGreaterThan(received!.length);
});

test("deep-link reload restores the same app placement and sub-path", async ({
  page,
}) => {
  await mockTenantAppsDashboard(page);
  const deepLink = `/nodes/${defaultNode.name}/apps/plc-invoice/board/q4`;
  await page.goto(deepLink);
  await expect(page.locator('iframe[title="Invoices Queue"]')).toBeVisible();

  await page.reload();
  await expect(page).toHaveURL(new RegExp(deepLink));
  await expect(page.locator('iframe[title="Invoices Queue"]')).toBeVisible();
});

test("an in-app navigation keeps its query in the dashboard address", async ({
  page,
}) => {
  const { ticketRequests } = await mockTenantAppsDashboard(page);
  await page.goto(`/nodes/${defaultNode.name}/apps/plc-invoice`);
  const frame = page.frameLocator('iframe[title="Invoices Queue"]');
  await expect(frame.locator("body")).toBeVisible();

  await frame
    .locator("body")
    .evaluate(() =>
      window.parent.postMessage(
        { type: "aidash:navigate", path: "/board/q4?tenant=open&offset=50" },
        "*",
      ),
    );

  await expect(page).toHaveURL(/\/apps\/plc-invoice\/board\/q4\?/);
  expect([...new URL(page.url()).searchParams]).toEqual([
    ["app_query", "?tenant=open&offset=50"],
  ]);

  ticketRequests.length = 0;
  await page.reload();
  await expect.poll(() => ticketRequests.length).toBeGreaterThan(0);
  expect(ticketRequests[0]).toEqual({
    path: "/board/q4?tenant=open&offset=50",
  });
});

test("Back and Forward show the app at the path in the dashboard address", async ({
  page,
}) => {
  const { ticketRequests } = await mockTenantAppsDashboard(page);
  const base = `/nodes/${defaultNode.name}/apps/plc-invoice`;
  await page.goto(`${base}/a`);
  const frame = page.frameLocator('iframe[title="Invoices Queue"]');
  /** Where the app is: it moves in its own page, or a ticket opened it there. */
  const shown = () =>
    frame
      .locator("body")
      .evaluate(() => new URLSearchParams(location.search).get("to"));
  await expect.poll(shown).toBe("/a");

  const step = "/b?tenant=open";
  await frame.locator("body").evaluate((_body, to) => {
    history.replaceState(null, "", `?to=${encodeURIComponent(to)}`);
    // An app that tells the same step twice makes one step.
    for (let time = 0; time < 2; time += 1)
      window.parent.postMessage({ type: "aidash:navigate", path: to }, "*");
  }, step);
  await expect(page).toHaveURL(/\/apps\/plc-invoice\/b\?/);
  // The app is there already, so nothing opens it again.
  expect(ticketRequests).toEqual([{ path: "/a" }]);

  await page.goBack();
  await expect(page).toHaveURL(new RegExp(`${base}/a$`));
  await expect.poll(shown).toBe("/a");
  await page.goForward();
  await expect(page).toHaveURL(/\/apps\/plc-invoice\/b\?/);
  await expect.poll(shown).toBe(step);
  expect(ticketRequests).toEqual(["/a", "/a", step].map((path) => ({ path })));
});

test("cookie-drop fallback displays warning and offers Open in new tab", async ({
  page,
}) => {
  await mockTenantAppsDashboard(page, { cookieDropped: true });
  await page.goto(`/nodes/${defaultNode.name}/apps/plc-invoice`);

  await expect(
    page.getByText("Browser dropped the app cookie in the frame"),
  ).toBeVisible();
  await expect(
    page.getByRole("button", { name: "Open in new tab" }).first(),
  ).toBeVisible();
});

test("iframe aidash:cookie-dropped message surfaces fallback and re-issues ticket on open_new_tab while rejecting spoofed messages", async ({
  page,
}) => {
  const mockOptions = { iframeCookieDropHtml: false };
  const { ticketRequests } = await mockTenantAppsDashboard(page, mockOptions);
  await page.goto(`/nodes/${defaultNode.name}/apps/plc-invoice`);
  await expect(page.locator('iframe[title="Invoices Queue"]')).toBeVisible();

  await page.evaluate(() => {
    window.postMessage(
      { type: "aidash:cookie-dropped", reason: "detected" },
      window.location.origin,
    );
  });
  await expect(
    page.getByText("Browser dropped the app cookie in the frame"),
  ).toHaveCount(0);

  mockOptions.iframeCookieDropHtml = true;
  ticketRequests.length = 0;
  const openedPages: Page[] = [];
  page.context().on("page", (opened) => {
    openedPages.push(opened);
  });
  await page.goto(`/nodes/${defaultNode.name}/apps/plc-invoice/board/q4`);

  await expect(
    page.getByText("Browser dropped the app cookie in the frame"),
  ).toBeVisible();
  await expect(page.getByRole("button", { name: "Reload" })).toBeVisible();
  expect(ticketRequests).toEqual([{ path: "/board/q4" }]);

  const frame = page.frameLocator('iframe[title="Invoices Queue"]');
  await frame.locator("#aidash-open-new-tab").click();
  await expect.poll(() => ticketRequests.length).toBe(2);
  expect(ticketRequests[1]).toEqual({ path: "/board/q4" });
  for (const opened of openedPages) {
    await opened.close();
  }
});

test("an app opens a Duty and a Catalog Approval Request in the dashboard", async ({
  page,
}) => {
  await mockTenantAppsDashboard(page);
  for (const { target, id, search } of [
    {
      target: "duty",
      id: "duty-5",
      search: { view: "schedules", duty: "duty-5" },
    },
    {
      target: "catalog_request",
      id: "req-7",
      search: { view: "registry", request: "req-7", tenant: "acme" },
    },
  ]) {
    await page.goto(`/nodes/${defaultNode.name}/apps/plc-invoice`);
    const app = page.frameLocator('iframe[title="Invoices Queue"]');
    await expect(app.locator("#app")).toBeVisible();
    await app
      .locator("#app")
      .evaluate(
        (_element, message) => window.parent.postMessage(message, "*"),
        { type: "aidash:open", target, id, params: { node: defaultNode.name } },
      );
    await expect
      .poll(() => {
        const url = new URL(page.url());
        return {
          path: url.pathname,
          ...Object.fromEntries(url.searchParams),
        };
      })
      .toEqual({ path: "/settings", node: defaultNode.name, ...search });
  }
});

test("an app sets up a Duty only after the person read it and chose an Agent", async ({
  page,
}) => {
  const { mutations } = await mockTenantAppsDashboard(page, {
    draftDigests: ["sha256:stale", "sha256:shown"],
  });
  await page.goto(`/nodes/${defaultNode.name}/apps/plc-invoice`);
  const app = page.frameLocator('iframe[title="Invoices Queue"]');
  await expect(app.locator("#app")).toBeVisible();
  const ask = (id: string) =>
    app
      .locator("#app")
      .evaluate(
        (_element, message) => window.parent.postMessage(message, "*"),
        {
          type: "aidash:open",
          target: "duty_template",
          id,
          params: { node: defaultNode.name, topic: "invoices" },
        },
      );
  await ask("follow");
  const dialog = page.getByRole("dialog", { name: "Follow late invoices" });
  await expect(
    dialog.getByText("Late invoices", { exact: true }),
  ).toBeVisible();
  await expect(
    dialog.getByText("checks every Monday at 09:00 (Asia/Tokyo)"),
  ).toBeVisible();
  await expect(
    dialog.getByText("when a Task of another Duty ends"),
  ).toBeVisible();
  // Everything the Duty will do is on the screen before it can be created.
  await expect(
    dialog.getByText("Watch the invoices board.", { exact: true }),
  ).toBeVisible();
  await expect(
    dialog.getByText("acme/invoice-board.sort@1.0.0", { exact: true }),
  ).toBeVisible();
  await dialog.getByText("Code that checks on a schedule").click();
  await expect(dialog.getByText("print([])").first()).toBeVisible();
  await expect(
    dialog.getByText("when any Node sends it an event"),
  ).toBeVisible();
  await dialog.getByText("Every setting").click();
  await expect(dialog.getByText('"allow_own_events": true')).toBeVisible();
  const create = dialog.getByRole("button", { name: "Create" });
  await expect(create).toBeDisabled();
  await dialog.getByLabel("Agent ID").fill("clerk");
  await dialog.getByLabel("Agent version").fill("1.0.0");

  // The app cannot swap the Duty under the person's eyes.
  await ask("another");
  await create.click();
  await expect(
    dialog.getByText("The app was updated and this Duty changed."),
  ).toBeVisible();
  await create.click();
  await expect(page).toHaveURL(new RegExp(`/settings\\?.*duty=duty-9`));
  const draft = {
    template_id: "follow",
    node: defaultNode.name,
    params: { topic: "invoices" },
  };
  const agent = { id: "clerk", version: "1.0.0" };
  expect(mutations.map((entry) => entry.body)).toEqual([
    draft,
    {
      draft,
      digest: "sha256:stale",
      agent,
      idempotency_key: expect.any(String),
    },
    draft,
    {
      draft,
      digest: "sha256:shown",
      agent,
      idempotency_key: expect.any(String),
    },
  ]);
});

test("Settings Apps switches Serving Version, toggles always_on, and warns on withdraw", async ({
  page,
}) => {
  const { mutations } = await mockTenantAppsDashboard(page);
  await page.goto("/settings?view=apps");

  await expect(
    page.getByText("Serving Version", { exact: true }),
  ).toBeVisible();
  await page.locator("#tenant-app-serving-version").selectOption("2.0.0");
  await page.getByRole("button", { name: "Switch Serving Version" }).click();
  await expect
    .poll(() =>
      mutations.some((entry) => entry.path.endsWith("/serving-version")),
    )
    .toBe(true);

  await page.getByRole("checkbox", { name: "Always on" }).click();
  await expect
    .poll(() => mutations.some((entry) => entry.path.endsWith("/always-on")))
    .toBe(true);

  await page.getByRole("button", { name: "Withdraw" }).first().click();
  await expect(
    page.getByText("unavailable within 60s, data retained"),
  ).toBeVisible();
  await page.getByRole("button", { name: "Withdraw version" }).click();
  await expect
    .poll(() => mutations.some((entry) => entry.path.endsWith("/withdraw")))
    .toBe(true);
});

test("Approval Review displays unified Declared Effects and bundled Script tools", async ({
  page,
}) => {
  await mockTenantAppsDashboard(page);
  await page.goto("/settings?view=apps");

  await expect(page.getByText("Declared Effects").first()).toBeVisible();
  await expect(page.getByText("records:write").first()).toBeVisible();
  await expect(page.getByText("aidash:tasks").first()).toBeVisible();
  await expect(page.getByText("events:emit").first()).toBeVisible();
  await expect(page.getByText("acme/invoice-board.export_csv")).toBeVisible();
});

test("a version that is not in service is tried read-only and put into service from the trial", async ({
  page,
}) => {
  const { mutations } = await mockTenantAppsDashboard(page);
  await page.goto("/settings?view=apps");

  await expect(page.getByRole("button", { name: "Try: v1.0.0" })).toHaveCount(
    0,
  );
  await page.getByRole("button", { name: "Try: v2.0.0" }).click();
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("Where to try it").selectOption("");
  await dialog.getByRole("button", { name: "Try it" }).click();
  await expect(dialog.getByRole("alert")).toContainText("/collection");

  await dialog.getByLabel("Where to try it").selectOption("plc-invoice");
  await dialog.getByRole("button", { name: "Try it" }).click();
  await expect(page.getByText("Trial (only you see this)")).toBeVisible();
  await expect(page.locator("iframe")).toHaveAttribute(
    "src",
    `${APP_ORIGIN}/_aidash/ticket?t=one-time`,
  );
  expect(mutations.map((entry) => entry.body)).toEqual([
    { node: defaultNode.name, settings: {} },
    { placement_id: "plc-invoice", settings: { collection: "invoices" } },
    { path: "/" },
  ]);

  await page.getByRole("button", { name: "Put into service" }).click();
  await expect(page.getByText("Trial (only you see this)")).toHaveCount(0);
  expect(mutations.at(-1)).toMatchObject({
    path: "/api/tenant-apps/acme%2Finvoice-board/serving-version",
    body: { version: "2.0.0" },
  });
});

test("the Tenant's own version is published with what a person chose", async ({
  page,
}) => {
  const { mutations } = await mockTenantAppsDashboard(page);
  await page.goto("/settings?view=apps");

  await page.getByRole("button", { name: "Publish: v2.0.0" }).click();
  const dialog = page.getByRole("dialog");
  await expect(
    dialog.getByRole("button", { name: "Publish", exact: true }),
  ).toBeDisabled();
  await dialog.getByLabel("Display author").fill("Acme");
  await dialog.getByLabel("Let Tenants that install it customize it").check();
  await dialog.getByRole("button", { name: "Publish", exact: true }).click();
  await expect(page.getByText("Published to the Marketplace.")).toBeVisible();
  expect(mutations.at(-1)).toMatchObject({
    path: "/api/tenant-apps/acme%2Finvoice-board/versions/2.0.0/publish",
    body: { author: "Acme", customizable: true },
  });
});

test("a refused publication stays in its dialog", async ({ page }) => {
  await mockTenantAppsDashboard(page, { publishRefused: true });
  await page.goto("/settings?view=apps");
  await page.getByRole("button", { name: "Publish: v2.0.0" }).click();
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("Display author").fill("Acme");
  await dialog.getByRole("button", { name: "Publish", exact: true }).click();
  await expect(dialog.getByRole("alert")).toContainText(
    "Your current permissions do not allow this operation.",
  );
});

test("a customized app shows its original's new version and is not published", async ({
  page,
}) => {
  await mockTenantAppsDashboard(page, { customized: true });
  await page.goto("/settings?view=apps");

  await expect(
    page.getByText(/acme\/original.* has a new version 1\.1\.0/).first(),
  ).toBeVisible();
  await expect(
    page.getByText("Ask the Tenant Configurator to make a new version"),
  ).toBeVisible();
  await expect(page.getByText("acme/original@1.0.0").first()).toBeVisible();
  await expect(page.getByRole("button", { name: /^Publish/ })).toHaveCount(0);
});

test("a Tenant Administrator is told once that an original has a new version", async ({
  page,
}) => {
  await mockTenantAppsDashboard(page, { customized: true });
  await routeTenantActions(page, ["policy.update"], { tenant: "acme" });
  await page.goto("/settings?view=marketplace");

  const bell = page.getByRole("button", { name: "Notifications" }).first();
  await bell.click();
  await page
    .getByRole("button", { name: /New version of an app's original/ })
    .click();
  await expect(page).toHaveURL(/\/settings\?view=apps/);
  await expect(
    page.getByText("Ask the Tenant Configurator to make a new version"),
  ).toBeVisible();
  // What was read stays read after the page loads again.
  await expect(bell.locator("span")).toHaveCount(0);
});

/** The data flows of the sample's bundled tool, kept in memory. */
async function mockDataFlows(page: Page, mayApprove = true) {
  const { apps, mutations } = await mockTenantAppsDashboard(page);
  const read = ["aidash:tasks"];
  Object.assign(apps[0].versions[1].bundled_tools[0], {
    data_flows: [
      { read, to: "collection:measurement", coverage: "complete" },
      { read, to: "bell", coverage: "visible" },
    ],
  });
  const source = (name: string, label: string) => ({
    source: name,
    label,
    approved: false,
    approved_by: null as string | null,
    approved_at: null as string | null,
  });
  const state = {
    id: "acme/invoice-board.export_csv",
    version: "2.0.0",
    node: defaultNode.name,
    nodes: [{ name: defaultNode.name, label: "Main" }],
    may_approve: mayApprove,
    flows: [
      {
        to: "collection:measurement",
        coverage: "complete",
        read,
        readers: {
          kind: "people",
          people: [
            { subject: "alice", display_name: "Alice" },
            { subject: "bob", display_name: null },
          ],
        },
        destination_exists: true,
        sources: [source("sales", "Sales"), source("legal", "Legal")],
      },
      {
        to: "bell",
        coverage: "visible",
        read,
        readers: { kind: "requester" },
        destination_exists: true,
        sources: [source("sales", "Sales")],
      },
    ],
  };
  await page.route("**/script/data-flows*", async (route) => {
    const request = route.request();
    if (request.method() === "PUT") {
      const body = request.postDataJSON() as {
        to: string;
        source: string;
        approved: boolean;
      };
      mutations.push({
        method: "PUT",
        path: new URL(request.url()).pathname,
        body,
      });
      const decided = state.flows
        .find((flow) => flow.to === body.to)
        ?.sources.find((candidate) => candidate.source === body.source);
      Object.assign(decided ?? {}, {
        approved: body.approved,
        approved_by: body.approved ? "alice" : null,
        approved_at: body.approved ? "2026-12-25T00:00:00Z" : null,
      });
      await route.fulfill({ status: 204 });
      return;
    }
    await route.fulfill({ json: state });
  });
  return { mutations };
}

test("each source of a bundled tool is approved for one destination after its readers were shown", async ({
  page,
}) => {
  const { mutations } = await mockDataFlows(page);
  await page.goto("/settings?view=apps");

  const flows = page.getByRole("region", {
    name: "Data from outside the Node: acme/invoice-board.export_csv",
  });
  await expect(flows.getByText("Needs the whole Tenant")).toHaveCount(1);
  await flows
    .getByRole("button", {
      name: "Approve data from Sales to the Collection “measurement”",
    })
    .click();
  const dialog = page.getByRole("dialog");
  await expect(dialog).toContainText("Read by: 2 people: Alice, bob");
  await expect(dialog).toContainText(
    "Whoever can read the destination can read the result",
  );
  expect(mutations).toEqual([]);
  await dialog.getByRole("button", { name: "Approve", exact: true }).click();
  await expect(dialog).toHaveCount(0);
  await expect(flows.getByText("Approved", { exact: true })).toHaveCount(1);

  await flows
    .getByRole("button", {
      name: "Withdraw the approval from Sales to the Collection “measurement”",
    })
    .click();
  await expect(flows.getByText("Approved", { exact: true })).toHaveCount(0);
  const decision = {
    node: defaultNode.name,
    to: "collection:measurement",
    source: "sales",
  };
  expect(mutations).toEqual(
    [true, false].map((approved) => ({
      method: "PUT",
      path: "/api/registry/acme%2Finvoice-board.export_csv/2.0.0/script/data-flows",
      body: { ...decision, approved },
    })),
  );
});

test("a person who may not approve data flows sees them without buttons", async ({
  page,
}) => {
  await mockDataFlows(page, false);
  await page.goto("/settings?view=apps");

  const flows = page.getByRole("region", {
    name: "Data from outside the Node: acme/invoice-board.export_csv",
  });
  await expect(
    flows.getByText("Only a Tenant Administrator can approve."),
  ).toBeVisible();
  await expect(flows.getByText("Not approved")).toHaveCount(3);
  await expect(flows.getByRole("button", { name: /Approve/ })).toHaveCount(0);
});
