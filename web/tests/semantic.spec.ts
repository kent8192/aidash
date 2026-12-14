import { test, expect } from "@playwright/test";
import {
  deploymentAdministratorToken,
  installBearerDashboard,
  selectDashboardLanguage,
} from "./auth-fixture";
import { createServer } from "node:http";
import { KeylessFixture, serveKeyless } from "./keyless-ports";
import { randomUUID } from "node:crypto";
import {
  createTenant,
  defaultNode,
  issueSubjectCredential,
  setTenantEmbedding,
} from "./tenant-fixture";

test("semantic dashboard configures, searches, reconfigures and deletes persistent sources in both languages", async ({
  page,
  request,
}) => {
  test.setTimeout(90000);
  // A Thread index uses the Tenant embedding (#1020). A fresh Tenant has no
  // index, so choosing the fixture embedding takes effect at once and no other
  // spec's indexes are re-embedded.
  const id = `semantic-${randomUUID()}`;
  const tenant = await createTenant(
    request,
    deploymentAdministratorToken(),
    `tenant-${id}`,
  );
  const policy = await request.post(`/api/authorization/${tenant}`, {
    headers: { authorization: `Bearer ${deploymentAdministratorToken()}` },
    data: {
      expected_revision: 1,
      bundle: {
        tenant,
        subjects: { alice: { kind: "user" } },
        policies: [
          {
            id: "semantic-work",
            effect: "allow",
            subjects: { any: true },
            actions: ["*"],
            resources: { kinds: ["*"] },
          },
        ],
      },
    },
  });
  expect(policy.status(), await policy.text()).toBe(200);
  const subject = {
    tenant,
    name: "alice",
    token: issueSubjectCredential(tenant, "alice").token,
  };
  const headers = { authorization: `Bearer ${subject.token}` };
  const api = async (path: string, data?: unknown) => {
    const response =
      data === undefined
        ? await request.get(path, { headers })
        : await request.post(path, { headers, data });
    expect(response.status(), await response.text()).toBe(200);
    return response.json();
  };
  const server = createServer(async (req, res) => {
    const chunks: Buffer[] = [];
    for await (const chunk of req) chunks.push(Buffer.from(chunk));
    const input = JSON.parse(Buffer.concat(chunks).toString());
    const vector = /car|vehicle/i.test(input.input) ? [1, 0, 0] : [0, 1, 0];
    res.writeHead(200, { "content-type": "application/json" });
    res.end(
      JSON.stringify({
        model: input.model,
        data: [{ index: 0, embedding: vector }],
      }),
    );
  });
  const serverOrigin = await serveKeyless(server, KeylessFixture.semantic);
  const endpoint = `${serverOrigin}/v1`;
  const embedding = { id: `${id}-embedding`, version: "1.0.0" };
  await api("/api/registry", {
    ...embedding,
    kind: "embedding",
    name: { en: "Semantic fixture embedding", ja: "意味検索の確認用埋め込み" },
    description: { en: "Local semantic provider" },
    config: {
      // A Keyless embedding names openai_compatible (#1169).
      provider: "openai_compatible",
      endpoint,
      model: "semantic-fixture",
      model_version: "v1",
      dimensions: 3,
    },
  });
  const node = await defaultNode(request, subject.token, tenant);
  await api(`/api/authorization/${tenant}/catalog`, {
    entry: embedding,
    expected_revision: 0,
    enabled: true,
    node: node.name,
  });
  expect(setTenantEmbedding(tenant, embedding).active).toEqual(embedding);
  const thread = await api("/api/threads", {
    title: "Semantic dashboard",
    request: "Prepare the semantic index",
    target_kind: "node",
    target: { id: node.name, version: "1" },
  });
  const root = `/api/threads/${thread.id}/semantic`;
  const errors: string[] = [];
  page.on("pageerror", (error) => errors.push(error.message));
  let releaseRefresh = () => {};
  let releaseConfigure = () => {};
  try {
    await installBearerDashboard(page, subject.token, {
      tenant: subject.tenant,
      name: subject.name,
    });
    await page.addInitScript(() => {
      localStorage.setItem("aidash-locale", "en-US");
    });
    await page.goto("/semantic");
    await page.getByLabel("Thread", { exact: true }).selectOption(thread.id);
    // The index dialog sets only search limits; the embedding is the Tenant's.
    await page
      .getByRole("button", { name: "Configure index", exact: true })
      .click();
    await page.getByRole("button", { name: "Save", exact: true }).click();
    await expect(page.getByRole("dialog")).toHaveCount(0);
    await page
      .getByRole("button", { name: "Add or edit source", exact: true })
      .click();
    await page.getByLabel("Source key", { exact: true }).fill("transport");
    await page
      .getByLabel("Memory content", { exact: true })
      .fill("A car carries passengers.");
    await page.getByRole("button", { name: "Save", exact: true }).click();
    await expect(page.getByRole("dialog")).toHaveCount(0);
    await expect(page.locator(".semantic-entry .badge")).toHaveText("Ready", {
      timeout: 15000,
    });
    // Hold the search's query refresh so the next dialog opens while it is busy.
    const refreshGate = new Promise<void>((resolve) => {
      releaseRefresh = resolve;
    });
    await page.route(
      `**${root}/search`,
      async (searchRoute) => {
        const response = await searchRoute.fetch({
          headers: { ...searchRoute.request().headers(), ...headers },
        });
        await page.route(`**${root}/history`, async (route) => {
          const history = await route.fetch({
            headers: { ...route.request().headers(), ...headers },
          });
          await refreshGate;
          await route.fulfill({ response: history });
        });
        await searchRoute.fulfill({ response });
      },
      { times: 1 },
    );
    await page.getByLabel("Search by meaning", { exact: true }).fill("vehicle");
    await page
      .getByRole("button", { name: "Semantic search", exact: true })
      .click();
    await expect(page.locator(".semantic-result")).toContainText(
      "A car carries passengers.",
    );
    await expect(page.locator(".semantic-result")).toContainText("memory");
    await page
      .getByRole("button", { name: "Configure index", exact: true })
      .click();
    await page.getByLabel("Maximum images", { exact: true }).fill("2");
    const saveIndex = page.getByRole("dialog").getByRole("button", {
      name: "Save",
      exact: true,
    });
    await expect(saveIndex).toBeDisabled();
    releaseRefresh();
    await expect(saveIndex).toBeEnabled();
    await expect(
      page.getByLabel("Maximum images", { exact: true }),
    ).toHaveValue("2");
    let configureStarted = false;
    let holdConfigure = true;
    const configureGate = new Promise<void>((resolve) => {
      releaseConfigure = resolve;
    });
    await page.route(`**${root}/index`, async (route) => {
      if (route.request().method() !== "POST" || !holdConfigure) {
        await route.continue({
          headers: { ...route.request().headers(), ...headers },
        });
        return;
      }
      configureStarted = true;
      const response = await route.fetch({
        headers: { ...route.request().headers(), ...headers },
      });
      await configureGate;
      holdConfigure = false;
      await route.fulfill({ response });
    });
    await saveIndex.click();
    await expect.poll(() => configureStarted).toBe(true);
    await expect(saveIndex).toBeDisabled();
    await page
      .getByRole("dialog")
      .getByRole("button", { name: "Close" })
      .click();
    await page
      .getByRole("button", { name: "Configure index", exact: true })
      .click();
    await page.getByLabel("Maximum images", { exact: true }).fill("3");
    releaseConfigure();
    await expect(page.locator(".semantic-summary").first()).toContainText(
      "Revision 2",
    );
    await expect(page.getByRole("dialog")).toBeVisible();
    await expect(
      page.getByLabel("Maximum images", { exact: true }),
    ).toHaveValue("3");
    await page
      .getByRole("dialog")
      .getByRole("button", { name: "Close" })
      .click();
    await expect(page.getByRole("dialog")).toHaveCount(0);
    await expect
      .poll(async () => (await api(`${root}/entries`)).entries[0]?.state)
      .toBe("READY");
    await page
      .getByRole("button", { name: "Semantic search", exact: true })
      .click();
    await expect(page.locator(".semantic-result")).toContainText(
      "A car carries passengers.",
    );
    await page.screenshot({
      path: "../private/dashboard-semantic-desktop.png",
      fullPage: true,
    });
    await page.reload();
    await page.getByLabel("Thread", { exact: true }).selectOption(thread.id);
    await expect(page.locator(".semantic-entry")).toContainText("transport");
    await page.getByRole("button", { name: "Delete", exact: true }).click();
    await page
      .getByRole("dialog")
      .getByRole("button", { name: "Delete", exact: true })
      .click();
    await expect(page.getByRole("dialog")).toHaveCount(0);
    await expect(page.locator(".semantic-entry")).toHaveCount(0);
    await page.getByLabel("Search by meaning", { exact: true }).fill("vehicle");
    await page
      .getByRole("button", { name: "Semantic search", exact: true })
      .click();
    await expect(
      page.getByText("No authorized matches.", { exact: true }),
    ).toBeVisible();
    await expect
      .poll(async () => {
        const cleanup = await api(`${root}/cleanup`);
        return cleanup.points.pending + cleanup.collections.pending;
      })
      .toBe(0);
    await selectDashboardLanguage(page, "ja-JP");
    await page.setViewportSize({ width: 390, height: 844 });
    await expect(
      page.getByRole("heading", { name: "埋め込み索引", exact: true }),
    ).toBeVisible();
    await page.screenshot({
      path: "../private/dashboard-semantic-mobile.png",
      fullPage: true,
    });
    expect(
      await page.evaluate(
        () => document.documentElement.scrollWidth <= window.innerWidth,
      ),
    ).toBe(true);
    expect(errors).toEqual([]);
  } finally {
    releaseRefresh();
    releaseConfigure();
    await new Promise<void>((resolve, reject) =>
      server.close((error) => (error ? reject(error) : resolve())),
    );
    // The Thread index owns its PostgreSQL vectors. Disable its generation
    // through the authorized API so the durable janitor retires those rows.
    const indexResponse = await request.get(`${root}/index`, { headers });
    if (indexResponse.ok()) {
      const index = await indexResponse.json();
      await request.post(`${root}/index`, {
        headers,
        data: {
          expected_revision: index.revision,
          spec: { ...index.spec, enabled: false },
        },
      });
    }
  }
});
