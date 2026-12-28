import { expect, test, type Page } from "@playwright/test";
import { installBearerDashboard } from "./auth-fixture";
const id = "019c1234-5678-7123-8123-123456789abc";
const metadata = {
  id,
  tenant: "alpha",
  provider: "openrouter",
  base_url: "https://openrouter.ai/api/v1",
  fingerprint: "aabbccdd11223344",
  last4: "9876",
  state: "active",
  created_at: "2026-10-08T12:00:00Z",
  rotated_at: null,
  revoked_at: null,
  revision: 2,
};
async function setup(
  page: Page,
  options: {
    subject?: boolean;
    locale?: string;
    rejectRevoke?: boolean;
    disabled?: boolean;
    boundOutsidePage?: boolean;
    bound?: boolean;
    keySettingsUrl?: string;
    authorizations?: unknown[];
    path?: string;
    /** The Tenant the callback's authorization was started for. */
    startedTenant?: string;
    /** Holds the credential list until this settles. */
    holdRows?: Promise<void>;
  } = {},
) {
  // Provider Credentials belong to a Tenant: a Mapping by default, since a
  // Deployment Administrator has no Tenant content authority (ADR 0102).
  const subject = options.subject ?? true;
  await installBearerDashboard(
    page,
    "fixture",
    subject ? { tenant: "alpha", name: "alice" } : undefined,
  );
  await page.addInitScript(
    (locale) => localStorage.setItem("aidash-locale", locale),
    options.locale ?? "en-US",
  );
  // The dashboard records the Tenant before it leaves for the consent page.
  if (options.path?.includes("provider_authorization="))
    await page.addInitScript(
      (tenant) =>
        sessionStorage.setItem("aidash-provider-authorization-tenant", tenant),
      options.startedTenant ?? "alpha",
    );
  const access = subject
    ? { kind: "subject", tenant: "alpha", subject: "alice" }
    : { kind: "deployment_administrator" };
  let records: (typeof metadata & { key_settings_url?: string | null })[] = [
    { ...metadata, key_settings_url: options.keySettingsUrl ?? null },
  ];
  let binding: {
    tenant: string;
    provider: string;
    provider_credential_id: string | null;
    revision: number;
  } | null = null;
  if (options.bound)
    binding = {
      tenant: "alpha",
      provider: "openrouter",
      provider_credential_id: id,
      revision: 1,
    };
  if (options.boundOutsidePage) {
    records = [{ ...metadata, id: "019c1234-5678-7123-8123-123456789def" }];
    binding = {
      tenant: "alpha",
      provider: "openrouter",
      provider_credential_id: id,
      revision: 1,
    };
  }
  await page.route("**/api/**", async (route) => {
    const request = route.request(),
      path = new URL(request.url()).pathname;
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
    if (path === "/api/tenants/alpha/provider-credentials") {
      expect(request.method()).toBe("GET");
      if (options.disabled)
        return route.fulfill({
          status: 404,
          json: { error: "Secret Store is not configured" },
        });
      await options.holdRows;
      return route.fulfill({ json: records });
    }
    if (path === "/api/tenants/alpha/provider-authorizations/openrouter") {
      expect(request.method()).toBe("POST");
      options.authorizations?.push(request.postDataJSON());
      return route.fulfill({
        json: {
          authorization_url:
            "https://openrouter.ai/auth?callback_url=fixture&state=fixture",
        },
      });
    }
    if (path.endsWith("/rotate"))
      throw new Error("Public rotation must not be called");
    if (path === `/api/tenants/alpha/provider-credentials/${id}/revoke`) {
      expect(request.method()).toBe("POST");
      expect(request.postDataJSON()).toEqual({
        expected_revision: records[0].revision,
      });
      if (options.rejectRevoke)
        return route.fulfill({
          status: 409,
          json: { error: "stale Provider Credential revision" },
        });
      records = [
        { ...records[0], state: "revoked", revision: records[0].revision + 1 },
      ];
      return route.fulfill({ json: records[0] });
    }
    if (path === "/api/tenants/alpha/provider-credential-bindings")
      return route.fulfill({ json: binding ? [binding] : [] });
    if (path === `/api/tenants/alpha/provider-credentials/${id}`) {
      if (request.method() === "DELETE") {
        expect(request.postDataJSON()).toEqual({
          expected_revision: records[0].revision,
        });
        records = [
          {
            ...records[0],
            state: "deleted",
            revision: records[0].revision + 1,
          },
        ];
        return route.fulfill({ json: records[0] });
      }
      expect(request.method()).toBe("GET");
      return route.fulfill({ json: metadata });
    }
    if (
      path === "/api/tenants/alpha/provider-credential-bindings/openrouter" &&
      request.method() === "PUT"
    ) {
      const body = request.postDataJSON();
      expect(body.expected_revision).toBe(binding?.revision ?? 0);
      binding = {
        tenant: "alpha",
        provider: "openrouter",
        provider_credential_id: body.provider_credential_id,
        revision: (binding?.revision ?? 0) + 1,
      };
      return route.fulfill({ json: binding });
    }
    return route.fulfill({ json: [] });
  });
  // The provider's consent page is outside the dashboard; never contact it.
  await page.route("https://openrouter.ai/**", (route) =>
    route.fulfill({
      contentType: "text/html",
      body: "OpenRouter consent fixture",
    }),
  );
  await page.goto(options.path ?? "/settings?view=providerCredentials");
}
async function cachedBrowserData(page: Page) {
  return page.evaluate(() => {
    const root = document.querySelector("#root") as HTMLElement &
      Record<string, unknown>;
    const container = Object.keys(root).find((key) =>
      key.startsWith("__reactContainer$"),
    );
    if (!container) throw new Error("React root is unavailable");
    const start = root[container] as { stateNode?: { current?: unknown } };
    type Fiber = {
      child?: Fiber;
      sibling?: Fiber;
      memoizedProps?: {
        client?: {
          getQueryCache?: () => { getAll: () => { state: unknown }[] };
          getMutationCache?: () => { getAll: () => { state: unknown }[] };
        };
      };
    };
    const queue = [(start.stateNode?.current ?? start) as Fiber];
    while (queue.length) {
      const fiber = queue.pop()!;
      const client = fiber.memoizedProps?.client;
      if (client?.getQueryCache && client?.getMutationCache)
        return JSON.stringify({
          queries: client
            .getQueryCache()
            .getAll()
            .map((query) => query.state),
          mutations: client
            .getMutationCache()
            .getAll()
            .map((mutation) => mutation.state),
          local: { ...localStorage },
          session: { ...sessionStorage },
        });
      if (fiber.child) queue.push(fiber.child);
      if (fiber.sibling) queue.push(fiber.sibling);
    }
    throw new Error("Query client is unavailable");
  });
}
test("metadata management supports binding and unbinding without key-entry controls", async ({
  page,
}) => {
  await setup(page);
  await expect(
    page.getByText(metadata.fingerprint, { exact: true }),
  ).toBeVisible();
  await expect(page.getByText(metadata.last4, { exact: true })).toBeVisible();
  await expect(
    page.locator('input[type="password"], input[name="key_material"]'),
  ).toHaveCount(0);
  await expect(
    page.getByRole("button", {
      name: /Add Provider Credential|Rotate Provider Credential/,
    }),
  ).toHaveCount(0);
  const selector = page.getByRole("combobox", {
    name: "Provider Credential bindings",
    exact: true,
  });
  await selector.selectOption(id);
  await expect(selector).toHaveValue(id);
  await expect(
    page.getByRole("button", { name: "Delete", exact: true }),
  ).toBeDisabled();
  await selector.selectOption("");
  await expect(selector).toHaveValue("");
  const cache = await cachedBrowserData(page);
  expect(cache).toContain(metadata.fingerprint);
  expect(cache).not.toContain("key_material");
  expect(cache).not.toContain("secret_resource");
  if (process.env.AIDASH_PROVIDER_SCREENSHOT)
    await page.screenshot({
      path: process.env.AIDASH_PROVIDER_SCREENSHOT,
      fullPage: true,
    });
});
test("reconnect rotates the bound Provider Credential and links to its key settings", async ({
  page,
}) => {
  const authorizations: unknown[] = [];
  const keySettingsUrl = "https://openrouter.ai/keys/" + "ab".repeat(32);
  await setup(page, {
    subject: true,
    bound: true,
    keySettingsUrl,
    authorizations,
  });
  await expect(page.getByText("Connected", { exact: true })).toBeVisible();
  await expect(
    page.getByRole("link", { name: "Manage key at OpenRouter" }).first(),
  ).toHaveAttribute("href", keySettingsUrl);
  await page
    .getByRole("button", { name: "Reconnect", exact: true })
    .first()
    .click();
  await page.waitForURL(/^https:\/\/openrouter\.ai\/auth/);
  expect(authorizations).toEqual([
    {
      provider_credential_id: id,
      expected_revision: metadata.revision,
      return_to: "/settings?view=providerCredentials",
    },
  ]);
});
test("an outcome is never shown for another Tenant", async ({ page }) => {
  await setup(page, {
    subject: true,
    startedTenant: "beta",
    path: "/settings?view=providerCredentials&provider_authorization=failed",
  });
  await expect(
    page.getByRole("button", { name: "Connect OpenRouter" }),
  ).toBeVisible();
  await expect(
    page.getByRole("status").filter({ hasText: "authorization failed" }),
  ).toHaveCount(0);
});
test("a failure after OpenRouter issued a key links to that key", async ({
  page,
}) => {
  const keySettingsUrl = "https://openrouter.ai/keys/" + "01".repeat(32);
  await setup(page, {
    subject: true,
    path:
      "/settings?view=providerCredentials&provider_authorization=failed&provider_key_settings_url=" +
      encodeURIComponent(keySettingsUrl),
  });
  const notice = page
    .getByRole("status")
    .filter({ hasText: "OpenRouter issued a key" });
  await expect(
    notice.getByRole("link", { name: "Manage key at OpenRouter" }),
  ).toHaveAttribute("href", keySettingsUrl);
  const search = new URL(page.url()).searchParams;
  expect(search.get("provider_authorization")).toBe(null);
  expect(search.get("provider_key_settings_url")).toBe(null);
});
test("a failure never links outside OpenRouter's key settings", async ({
  page,
}) => {
  await setup(page, {
    subject: true,
    path:
      "/settings?view=providerCredentials&provider_authorization=failed&provider_key_settings_url=" +
      encodeURIComponent("https://attacker.example/keys/" + "01".repeat(32)),
  });
  const notice = page
    .getByRole("status")
    .filter({ hasText: "OpenRouter authorization failed" });
  await expect(notice).toBeVisible();
  await expect(notice.getByRole("link")).toHaveCount(0);
});
