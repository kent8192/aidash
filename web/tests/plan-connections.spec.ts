import { expect, test, type Page, type BrowserContext } from "@playwright/test";
import { setup as collaborationSetup } from "./collaboration-fixture";
import { installBearerDashboard } from "./auth-fixture";
import { emptyOrgChart } from "./registry-fixture";

const callback =
  "http://127.0.0.1:1457/auth/callback?code=private-code&state=private-state";
const attempt_id = "a".repeat(64);
const receipt = "b".repeat(64);
const redirect = "http://127.0.0.1:52011/auth/callback";
const consent =
  "https://auth.openai.com/api/accounts/authorize?state=private-state";

async function provider(context: BrowserContext, target: string) {
  await context.route(consent, (route) =>
    route.fulfill({
      contentType: "text/html",
      body: `<script>location.replace("${redirect}")</script>`,
    }),
  );
  await context.route(redirect, (route) =>
    route.fulfill({
      contentType: "text/html",
      body: `<script>window.opener?.postMessage(${JSON.stringify({ type: "aidash.plan", attempt_id, receipt })}, ${JSON.stringify(target)})</script>Returned`,
    }),
  );
}

const metadata = {
  id: "connection",
  tenant: "alpha",
  subject: "alice",
  provider: "chatgpt",
  state: "active",
  revision: 4,
  connected_at: "2026-10-23T00:00:00Z",
  refreshed_at: null,
  refresh_expires_at: "2026-11-23T00:00:00Z",
};
async function setup(
  page: Page,
  options: {
    unavailable?: "forbidden_by_deployment" | "needs_postgres_secret_store";
    state?: string;
    connected?: boolean;
    admin?: boolean;
    holdComplete?: Promise<void>;
    reject?: boolean;
    switchable?: boolean;
    desktop?: boolean;
    sameSubject?: boolean;
    listening?: boolean;
    transient?: boolean;
    conflict?: boolean;
  } = {},
) {
  await installBearerDashboard(
    page,
    "fixture",
    options.admin ? undefined : { tenant: "alpha", name: "alice" },
  );
  await page.addInitScript(() =>
    localStorage.setItem("aidash-locale", "en-US"),
  );
  if (options.desktop)
    await page.addInitScript(() => {
      const state = window as unknown as {
        __TAURI_INTERNALS__: {
          invoke: (
            command: string,
            args?: Record<string, unknown>,
          ) => Promise<unknown>;
        };
        nativeCalls: { command: string; args?: Record<string, unknown> }[];
        nativeCallback: (value: string) => void;
      };
      state.nativeCalls = [];
      state.__TAURI_INTERNALS__ = {
        invoke: async (command, args) => {
          state.nativeCalls.push({ command, args });
          if (command === "connection_settings")
            return {
              profiles: [
                { id: "local", name: "Local", origin: location.origin },
              ],
              selected: "local",
            };
          if (command === "desktop_access")
            return { access_token: "native-fixture", expires_in: 300 };
          if (command === "plan_listen")
            return { id: "native-listener", port: 49123 };
          if (command === "plan_wait")
            return new Promise<string>((resolve) => {
              state.nativeCallback = resolve;
            });
          if (command === "plan_cancel") return;
          throw new Error("Unexpected native command");
        },
      };
    });
  if (options.switchable)
    await page.route("**/auth/session", (route) =>
      route.fulfill({
        json: {
          id: "fixture-browser-session",
          deployment_administrator: false,
          mappings: [
            { id: "fixture-mapping", tenant: "alpha", subject: "alice" },
            {
              id: "beta-mapping",
              tenant: options.sameSubject ? "alpha" : "beta",
              subject: options.sameSubject ? "alice" : "bob",
            },
          ],
        },
      }),
    );
  const initialAccess = options.admin
    ? { kind: "deployment_administrator" }
    : { kind: "subject", tenant: "alpha", subject: "alice" };
  let connection: Record<string, unknown> | null = options.connected
    ? { ...metadata, state: options.state ?? "active" }
    : null;
  const requests: { path: string; body: unknown }[] = [];
  let polls = 0;
  await page.route("**/api/**", async (route) => {
    const req = route.request(),
      path = new URL(req.url()).pathname;
    if (
      options.sameSubject &&
      req.headers()["x-aidash-context"] === "mapping:alpha:beta-mapping" &&
      path.endsWith("/plan-connections/chatgpt")
    )
      return route.fulfill({ json: { enabled: true, connection: null } });
    const beta =
      req.headers()["x-aidash-context"] === "mapping:beta:beta-mapping";
    const access = beta
      ? { kind: "subject", tenant: "beta", subject: "bob" }
      : initialAccess;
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
    if (path.startsWith("/api/tenants/beta/plan-connections/chatgpt"))
      return route.fulfill({ json: { enabled: true, connection: null } });
    if (path.startsWith("/api/tenants/alpha/plan-connections/chatgpt")) {
      requests.push({ path, body: req.postData() ? req.postDataJSON() : null });
      if (path.endsWith("/authorizations/complete")) {
        await options.holdComplete;
        if (options.reject)
          return route.fulfill({ status: 400, json: { error: callback } });
        connection = metadata;
        return route.fulfill({ json: { outcome: "connected", connection } });
      }
      if (path.endsWith("/authorizations/received")) {
        if (options.conflict)
          return route.fulfill({
            status: 409,
            json: { error: "attempt ended" },
          });
        polls += 1;
        if (options.transient && polls === 1)
          return route.fulfill({ status: 503, json: { error: "busy" } });
        const input = req.postDataJSON();
        if (input.attempt_id !== attempt_id || input.receipt !== receipt)
          return route.fulfill({ json: { completed: null } });
        await options.holdComplete;
        connection = metadata;
        return route.fulfill({
          json: { completed: { outcome: "connected", connection } },
        });
      }
      if (path.endsWith("/authorizations"))
        return route.fulfill({
          json: {
            attempt_id,
            expires_at: new Date(
              (await page.evaluate(() => Date.now())) + 900_000,
            ).toISOString(),
            authorization_url: consent,
            redirect_uri: options.listening
              ? redirect
              : "http://127.0.0.1:1457/auth/callback",
            listening: options.listening ?? false,
          },
        });
      if (req.method() === "DELETE") {
        connection = null;
        return route.fulfill({ json: { revoked: false } });
      }
      return route.fulfill({
        json: {
          enabled: !options.unavailable,
          unavailable: options.unavailable,
          connection,
        },
      });
    }
    if (path.endsWith("/org-chart"))
      return route.fulfill({ json: emptyOrgChart });
    return route.fulfill({ json: [] });
  });
  await page.goto("/settings?view=planConnections");
  if (options.desktop)
    await page
      .getByRole("button", { name: "alpha / alice", exact: true })
      .click();
  return requests;
}

test("the server's loopback listener completes the connection without a paste", async ({
  page,
}) => {
  const requests = await setup(page, { listening: true });
  await page
    .getByRole("button", { name: "Connect ChatGPT", exact: true })
    .click();
  await expect(
    page.getByRole("link", { name: "Continue in browser" }),
  ).toHaveAttribute("href", /^https:\/\/auth.openai.com\//);
  await expect(
    page.getByText("Aidash completes the connection automatically", {
      exact: false,
    }),
  ).toBeVisible();
  // The paste stays available only as a collapsed fallback.
  await expect(page.getByLabel("Callback URL", { exact: true })).toBeHidden();
  await provider(page.context(), new URL(page.url()).origin);
  await page.getByRole("link", { name: "Continue in browser" }).click();
  await expect(page.getByText("ChatGPT plan connected.")).toBeVisible({
    timeout: 15_000,
  });
  await expect(page.getByText("Connected", { exact: true })).toBeVisible();
  expect(
    requests.filter((r) => r.path.endsWith("/authorizations/received")).at(-1)
      ?.body,
  ).toEqual({ attempt_id, receipt });
  expect(
    requests.some((r) => r.path.endsWith("/authorizations/complete")),
  ).toBe(false);
  expect(
    requests.find((r) => r.path.endsWith("/authorizations"))?.body,
  ).toEqual({});
});

test("consent in another browser context cannot give the polling tab a grant", async ({
  page,
  browser,
}) => {
  const requests = await setup(page, { listening: true });
  await page
    .getByRole("button", { name: "Connect ChatGPT", exact: true })
    .click();
  const approvingBrowser = await browser.browserType().launch();
  try {
    const other = await approvingBrowser.newContext();
    await provider(other, new URL(page.url()).origin);
    const approving = await other.newPage();
    await approving.goto(consent);
    await expect(approving.getByText("Returned")).toBeVisible();
    await page.waitForResponse((r) => r.url().endsWith("/received"));
    const polls = requests.filter((r) => r.path.endsWith("/received"));
    expect(polls.length).toBeGreaterThan(0);
    for (const poll of polls) expect(poll.body).toEqual({ attempt_id });
    expect(requests.some((r) => r.path.endsWith("/complete"))).toBe(false);
    await expect(
      page.getByText("Not connected", { exact: true }),
    ).toBeVisible();
  } finally {
    await approvingBrowser.close();
  }
});

test("an attempt conflict leaves the dashboard session intact", async ({
  page,
}) => {
  await setup(page, { listening: true, conflict: true });
  await page.evaluate(() =>
    window.addEventListener("aidash:unauthorized", () =>
      sessionStorage.setItem("reset", "yes"),
    ),
  );
  await page
    .getByRole("button", { name: "Connect ChatGPT", exact: true })
    .click();
  await expect(page.getByRole("alert")).toContainText(
    "This authorization has ended",
    { timeout: 10000 },
  );
  await expect(
    page.getByRole("button", { name: "Connect ChatGPT", exact: true }),
  ).toBeEnabled();
  expect(await page.evaluate(() => sessionStorage.getItem("reset"))).toBeNull();
});

for (const first of ["paste", "receipt"]) {
  test(`a slow ${first} completes once without signing the owner out`, async ({
    page,
  }) => {
    let release = () => {};
    const holdComplete = new Promise<void>((resolve) => {
      release = resolve;
    });
    if (first === "paste") await page.clock.install();
    const requests = await setup(page, { listening: true, holdComplete });
    await provider(page.context(), new URL(page.url()).origin);
    await page.evaluate(() =>
      window.addEventListener("aidash:unauthorized", () =>
        sessionStorage.setItem("reset", "yes"),
      ),
    );
    await page
      .getByRole("button", { name: "Connect ChatGPT", exact: true })
      .click();
    await page
      .getByText("Not completing automatically?", { exact: false })
      .click();
    const submit = page.getByRole("button", {
      name: "Complete connection",
      exact: true,
    });
    await page
      .getByLabel("Callback URL", { exact: true })
      .fill(callback.replace(":1457", ":52011"));
    if (first === "paste") await submit.click();
    const popup = page.waitForEvent("popup");
    await page.getByRole("link", { name: "Continue in browser" }).click();
    await expect((await popup).getByText("Returned")).toBeVisible();
    await expect(submit).toBeDisabled({ timeout: 10000 });
    if (first === "paste") await page.clock.fastForward(2500);
    release();
    await expect(page.getByText("ChatGPT plan connected.")).toBeVisible();
    const submissions = requests.filter(
      (r) =>
        r.path.endsWith("/complete") ||
        (r.body as { receipt?: string } | null)?.receipt,
    );
    expect(submissions).toHaveLength(1);
    expect(
      submissions[0].path.endsWith(
        first === "paste" ? "/complete" : "/received",
      ),
    ).toBe(true);
    expect(
      await page.evaluate(() => sessionStorage.getItem("reset")),
    ).toBeNull();
  });
}

test("a temporary poll failure keeps the form usable for paste", async ({
  page,
}) => {
  const requests = await setup(page, { listening: true, transient: true });
  const failure = page.waitForResponse(
    (r) => r.url().endsWith("/received") && r.status() === 503,
  );
  await page
    .getByRole("button", { name: "Connect ChatGPT", exact: true })
    .click();
  await page
    .getByText("Not completing automatically?", { exact: false })
    .click();
  const input = page.getByLabel("Callback URL", { exact: true });
  await input.fill(callback.replace(":1457", ":52011"));
  await failure;
  await expect(input).toBeEnabled();
  await page
    .getByRole("button", { name: "Complete connection", exact: true })
    .click({ timeout: 3000 });
  await expect(page.getByText("Connected", { exact: true })).toBeVisible();
  expect(requests.filter((r) => r.path.endsWith("/complete"))).toHaveLength(1);
});

test("expired consent waits for an explicit retry and clears the error on success", async ({
  page,
}) => {
  await page.clock.install();
  const requests = await setup(page);
  const connect = page.getByRole("button", {
    name: "Connect ChatGPT",
    exact: true,
  });
  const input = page.getByLabel("Callback URL", { exact: true });
  const expired = page.getByText("The authorization expired. Connect again.");
  await connect.click();
  await expect(input).toBeVisible();
  await page.clock.fastForward(900_000);
  await expect(expired).toBeVisible();
  await expect(input).toBeHidden();
  const starts = () =>
    requests.filter((r) => r.path.endsWith("/authorizations"));
  expect(starts()).toHaveLength(1);

  await connect.click();
  await input.fill(callback);
  expect(starts()).toHaveLength(2);
  await page
    .getByRole("button", { name: "Complete connection", exact: true })
    .click();
  await expect(page.getByText("Connected", { exact: true })).toBeVisible();
  await expect(input).toBeHidden();
  await expect(expired).toBeHidden();
});

test("a blocked popup exposes the manual callback without losing the attempt", async ({
  page,
}) => {
  const requests = await setup(page, { listening: true });
  await page
    .getByRole("button", { name: "Connect ChatGPT", exact: true })
    .click();
  await page.evaluate(() => {
    window.open = () => null;
  });
  await page
    .context()
    .route("https://auth.openai.com/**", (route) =>
      route.fulfill({ body: "Consent" }),
    );
  await page.getByRole("link", { name: "Continue in browser" }).click();
  const input = page.getByLabel("Callback URL", { exact: true });
  await expect(input).toBeVisible();
  await input.fill(callback.replace(":1457", ":52011"));
  await page
    .getByRole("button", { name: "Complete connection", exact: true })
    .click();
  await expect(page.getByText("Connected", { exact: true })).toBeVisible();
  await expect(input).toBeHidden();
  expect(
    requests.filter((r) => r.path.endsWith("/authorizations/complete")),
  ).toHaveLength(1);
});

test("a listening authorization still accepts a pasted callback from another machine", async ({
  page,
}) => {
  const requests = await setup(page, { listening: true });
  await page
    .getByRole("button", { name: "Connect ChatGPT", exact: true })
    .click();
  await page
    .getByText("Not completing automatically?", { exact: false })
    .click();
  await page
    .getByLabel("Callback URL", { exact: true })
    .fill(callback.replace(":1457", ":52011"));
  await page
    .getByRole("button", { name: "Complete connection", exact: true })
    .click();
  await expect(page.getByText("Connected", { exact: true })).toBeVisible();
  expect(
    requests.find((r) => r.path.endsWith("/authorizations/complete"))?.body,
  ).toEqual({ attempt_id, callback_url: callback.replace(":1457", ":52011") });
});

test("personal connect pastes a single-use callback, clears it and disconnects by revision", async ({
  page,
}) => {
  const requests = await setup(page);
  await expect(
    page.getByText("Whoever operates this host can read the Plan Tokens", {
      exact: false,
    }),
  ).toBeVisible();
  await page
    .getByRole("button", { name: "Connect ChatGPT", exact: true })
    .click();
  await expect(
    page.getByRole("link", { name: "Continue in browser" }),
  ).toHaveAttribute("href", /^https:\/\/auth.openai.com\//);
  await page.getByLabel("Callback URL", { exact: true }).fill(callback);
  await page
    .getByRole("button", { name: "Complete connection", exact: true })
    .click();
  await expect(page.getByText("Connected", { exact: true })).toBeVisible();
  expect(
    requests.find((r) => r.path.endsWith("/authorizations/complete"))?.body,
  ).toEqual({ attempt_id, callback_url: callback });
  expect(
    await page.evaluate(() =>
      JSON.stringify({
        local: { ...localStorage },
        session: { ...sessionStorage },
        html: document.body.innerText,
        url: location.href,
      }),
    ),
  ).not.toContain("private-code");
  await page.getByRole("button", { name: "Disconnect", exact: true }).click();
  await expect(
    page.getByText(
      "Local connection deleted. Provider revocation could not be confirmed.",
    ),
  ).toBeVisible();
  await expect(
    page.getByText("Remove the connection in ChatGPT settings as well.", {
      exact: false,
    }),
  ).toBeVisible();
  expect(
    requests.find((r) => r.path.endsWith("/chatgpt") && r.body)?.body,
  ).toEqual({ expected_revision: 4 });
});

test("a Self-hosted subject sees why a PostgreSQL Store is needed", async ({
  page,
}) => {
  await setup(page, { unavailable: "needs_postgres_secret_store" });
  await expect(
    page
      .getByText("Plan Connections need the PostgreSQL Secret Store.")
      .first(),
  ).toBeVisible();
  await expect(
    page.getByRole("button", { name: "Connect ChatGPT" }),
  ).toHaveCount(0);
});

test("configuration disablement keeps personal status and disconnect without connect", async ({
  page,
}) => {
  await setup(page, {
    connected: true,
    unavailable: "forbidden_by_deployment",
  });
  await expect(
    page.getByText("This Deployment forbids Plan Connections").first(),
  ).toBeVisible();
  await expect(page.getByText("Connected", { exact: true })).toBeVisible();
  await expect(
    page.getByRole("button", { name: "Reconnect", exact: true }),
  ).toHaveCount(0);
  await expect(
    page.getByRole("button", { name: "Disconnect", exact: true }),
  ).toBeEnabled();
});

test("reconnection and ineligibility have distinct persistent guidance", async ({
  page,
}) => {
  await setup(page, { connected: true, state: "ineligible" });
  await expect(
    page
      .getByText(
        "Your ChatGPT plan, workspace, or current Aidash identity/Mapping is not eligible. Check your plan and current identity/Mapping.",
      )
      .first(),
  ).toBeVisible();
  await expect(
    page.getByRole("button", { name: "Reconnect", exact: true }),
  ).toHaveCount(0);
  await expect(
    page.getByRole("link", { name: "Manage usage" }).first(),
  ).toHaveAttribute("href", "https://chatgpt.com/settings/usage");
  await page.goto("/collaboration");
  await expect(
    page.getByText(
      "Your ChatGPT plan, workspace, or current Aidash identity/Mapping is not eligible. Check your plan and current identity/Mapping.",
    ),
  ).toBeVisible();
  await expect(
    page.getByRole("link", { name: "Open Plan Connections", exact: true }),
  ).toBeVisible();
});

test("expired grants ask for reconnection without hiding disconnect", async ({
  page,
}) => {
  await setup(page, { connected: true, state: "needs_reconnection" });
  await expect(
    page
      .getByText(
        "Your ChatGPT plan needs reconnection. Reconnect in personal settings.",
      )
      .first(),
  ).toBeVisible();
  await expect(
    page.getByRole("button", { name: "Reconnect", exact: true }),
  ).toBeEnabled();
  await expect(
    page.getByRole("button", { name: "Disconnect", exact: true }),
  ).toBeEnabled();
});

test("cancelled completion cannot publish its late result", async ({
  page,
}) => {
  let release = () => {};
  const holdComplete = new Promise<void>((resolve) => {
    release = resolve;
  });
  await setup(page, { holdComplete });
  await page
    .getByRole("button", { name: "Connect ChatGPT", exact: true })
    .click();
  await page.getByLabel("Callback URL", { exact: true }).fill(callback);
  await page
    .getByRole("button", { name: "Complete connection", exact: true })
    .click();
  await page
    .getByRole("button", { name: "Cancel connection", exact: true })
    .click();
  release();
  await expect(
    page.getByRole("button", { name: "Connect ChatGPT", exact: true }),
  ).toBeVisible();
  await expect(page.getByText("Connected", { exact: true })).toHaveCount(0);
});

test("errors never reflect a callback URL into the presentation", async ({
  page,
}) => {
  await setup(page, { reject: true });
  await page
    .getByRole("button", { name: "Connect ChatGPT", exact: true })
    .click();
  await page.getByLabel("Callback URL", { exact: true }).fill(callback);
  await page
    .getByRole("button", { name: "Complete connection", exact: true })
    .click();
  await expect(page.getByRole("alert")).toContainText(
    "Could not complete the connection",
  );
  await expect(page.getByLabel("Callback URL", { exact: true })).toHaveValue(
    "",
  );
  await expect(page.locator("body")).not.toContainText("private-code");
});

test("Deployment Administrators have no personal Plan execution settings", async ({
  page,
}) => {
  const requests = await setup(page, { admin: true });
  await expect(
    page.getByText("Plan Connections belong to a signed-in subject."),
  ).toBeVisible();
  await expect(
    page.getByRole("button", { name: "Connect ChatGPT", exact: true }),
  ).toHaveCount(0);
  expect(requests).toEqual([]);
});

for (const sameSubject of [false, true])
  test(`switching ${sameSubject ? "Mapping for the same subject" : "Tenant and subject"} discards a pending authorization and late completion`, async ({
    page,
  }) => {
    let release = () => {};
    const holdComplete = new Promise<void>((resolve) => {
      release = resolve;
    });
    const requests = await setup(page, {
      switchable: true,
      holdComplete,
      sameSubject,
    });
    await page
      .getByRole("button", { name: "Connect ChatGPT", exact: true })
      .click();
    await page.getByLabel("Callback URL", { exact: true }).fill(callback);
    await page
      .getByRole("button", { name: "Complete connection", exact: true })
      .click();
    await page
      .getByRole("button", { name: "Account settings", exact: true })
      .click();
    await page
      .getByRole("combobox", { name: "Choose the authority for this tab" })
      .selectOption(`mapping:${sameSubject ? "alpha" : "beta"}:beta-mapping`);
    release();
    await expect(
      page.getByRole("button", { name: "Connect ChatGPT", exact: true }),
    ).toBeVisible();
    await expect(page.getByLabel("Callback URL", { exact: true })).toHaveCount(
      0,
    );
    await expect(page.getByText("Connected", { exact: true })).toHaveCount(0);
    expect(
      requests.filter((request) =>
        request.path.endsWith("/authorizations/complete"),
      ),
    ).toHaveLength(1);
  });

test("Desktop relays through its authenticated session and drops a callback after cancellation", async ({
  page,
}) => {
  const requests = await setup(page, { desktop: true });
  await page
    .getByRole("button", { name: "Connect ChatGPT", exact: true })
    .click();
  await expect(
    page.getByText("Waiting for browser authorization…"),
  ).toBeVisible();
  await expect
    .poll(() =>
      page.evaluate(
        () =>
          (
            window as unknown as { nativeCalls: { command: string }[] }
          ).nativeCalls.filter((call) => call.command === "plan_wait").length,
      ),
    )
    .toBe(1);
  expect(
    requests.find((request) => request.path.endsWith("/authorizations"))?.body,
  ).toEqual({ port: 49123 });
  await page
    .getByRole("button", { name: "Cancel connection", exact: true })
    .click();
  await page.evaluate(
    (value) =>
      (
        window as unknown as { nativeCallback: (value: string) => void }
      ).nativeCallback(value),
    callback.replace(":1457", ":49123"),
  );
  await expect(
    page.getByRole("button", { name: "Connect ChatGPT", exact: true }),
  ).toBeEnabled();
  expect(
    requests.filter((request) =>
      request.path.endsWith("/authorizations/complete"),
    ),
  ).toEqual([]);
  await expect
    .poll(() =>
      page.evaluate(
        () =>
          (
            window as unknown as {
              nativeCalls: {
                command: string;
                args?: Record<string, unknown>;
              }[];
            }
          ).nativeCalls,
      ),
    )
    .toContainEqual({
      command: "plan_cancel",
      args: { id: "native-listener" },
    });
  await page
    .getByRole("button", { name: "Connect ChatGPT", exact: true })
    .click();
  await expect(
    page.getByText("Waiting for browser authorization…"),
  ).toBeVisible();
  await expect
    .poll(() =>
      page.evaluate(
        () =>
          (
            window as unknown as { nativeCalls: { command: string }[] }
          ).nativeCalls.filter((call) => call.command === "plan_wait").length,
      ),
    )
    .toBe(2);
  await page.evaluate(
    (value) =>
      (
        window as unknown as { nativeCallback: (value: string) => void }
      ).nativeCallback(value),
    callback.replace(":1457", ":49123"),
  );
  await expect(page.getByText("Connected", { exact: true })).toBeVisible();
  expect(
    requests.filter((request) =>
      request.path.endsWith("/authorizations/complete"),
    ),
  ).toHaveLength(1);
  await expect(page.getByLabel("Callback URL", { exact: true })).toHaveCount(0);
});

test("a Plan Run explains its source and links to personal usage management", async ({
  page,
}) => {
  const { errors } = await collaborationSetup(page, {
    subject: true,
    planModel: true,
  });
  await page.goto("/collaboration?channel=thread-one");
  await page
    .getByRole("button", { name: "Execution history", exact: true })
    .click();
  await page
    .getByRole("dialog")
    .getByRole("button")
    .filter({ hasText: "Researcher" })
    .click();
  const dialog = page.getByRole("dialog");
  await expect(
    dialog.getByText("Using ChatGPT plan", { exact: true }),
  ).toBeVisible();
  await expect(
    dialog.getByRole("link", { name: "Manage usage", exact: true }),
  ).toHaveAttribute("href", "https://chatgpt.com/settings/usage");
  await expect(dialog).toContainText(
    "When the usage limit is reached, the Run waits and retries hourly with the same Plan Connection.",
  );
  expect(errors).toEqual([]);
});
