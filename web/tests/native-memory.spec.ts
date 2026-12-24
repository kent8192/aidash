import { test, expect, type Page } from "@playwright/test";
import { installBearerDashboard } from "./auth-fixture";
import { tenantSubject } from "./registry-fixture";

const thread = "019c0000-0000-7000-8000-000000000001";
const participant = "019c0000-0000-7000-8000-000000000002";
const task = "019c0000-0000-7000-8000-000000000003";
const ref = (id: string) => ({ id, version: "1.0.0" });

async function fixture(
  page: Page,
  locale: "en-US" | "ja-JP",
  // Tenant content belongs to a Tenant's Mapping, not to a Deployment Administrator (ADR 0102).
  access: typeof tenantSubject = tenantSubject,
) {
  await installBearerDashboard(page, "fixture-token", {
    tenant: access.tenant,
    name: access.subject,
  });
  await page.addInitScript(
    (locale) => localStorage.setItem("aidash-locale", locale),
    locale,
  );
  const entry = (kind: string, id: string, config = {}) => ({
    ...ref(id),
    kind,
    name: { en: id, ja: id },
    description: { en: "fixture", ja: "fixture" },
    config,
    schema: {},
    capabilities: [],
    languages: ["en", "ja"],
    tags: [],
    skills: [],
  });
  const bank = {
    home: "aidash://test",
    tenant: "acme",
    thread,
    participant,
  };
  const state = {
    access,
    deployment: {
      id: bank.home,
      endpoint: "http://localhost",
      protocol_version: "0.1",
      key: null,
    },
    threads: [
      {
        id: thread,
        title: "Memory fixture",
        goal: "Current evidence",
        state: {},
        revision: 1,
        created_at: "2026-10-06T00:00:00Z",
      },
    ],
    tasks: [
      {
        id: task,
        thread_id: thread,
        title: "Assigned task",
        description: "Use current memory",
        status: "OPEN",
        owner: null,
        created_by: "deployment_administrator",
        requirements: {},
        dependencies: [],
        parent_id: null,
        revision: 7,
        created_at: "2026-10-06T00:00:00Z",
      },
    ],
    registry: [
      entry("agent", "agent", {
        schema_version: 1,
        bindings: [],
        model: ref("model"),
      }),
      entry("model", "model"),
      entry("embedding", "embedding"),
    ],
    events: [],
    runs: [],
    artifacts: [],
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
  };
  const writes: { url: string; body: unknown }[] = [];
  await page.route("**/api/**", async (route) => {
    const path = new URL(route.request().url()).pathname;
    const body =
      route.request().method() === "POST"
        ? route.request().postDataJSON()
        : null;
    if (path === "/api/events/stream") return route.abort();
    if (path === "/api/state") return route.fulfill({ json: state });
    if (path === "/api/discover")
      return route.fulfill({ json: { agents: [], errors: [] } });
    if (path === "/api/session")
      return route.fulfill({
        json: { access: state.access, node_id: bank.home },
      });
    if (path.endsWith("/memory/participants"))
      return route.fulfill({
        json: {
          items: [{ id: participant, bank, agent: ref("agent"), revision: 3 }],
          next: null,
        },
      });
    if (path.endsWith("/memory-participant")) {
      if (!body)
        return route.fulfill({
          json: {
            task_revision: 7,
            participant: {
              participant_id: participant,
              participant_revision: 2,
            },
          },
        });
      writes.push({ url: path, body });
      return route.fulfill({ json: body.target });
    }
    if (
      path.includes("/api/threads/") &&
      path.includes("/memory/") &&
      !path.endsWith("/memory/learning") &&
      !path.includes("/memory/promotions")
    )
      return route.fulfill({ status: 404, json: { error: "Not found" } });
    if (path.endsWith("/semantic/entries"))
      return route.fulfill({ json: { entries: [], unconfirmed: [] } });
    return route.fulfill({ json: [] });
  });
  await page.goto("/semantic");
  await page
    .getByLabel(locale === "ja-JP" ? "記憶の所有者" : "Memory bank")
    .selectOption(participant);
  return { writes };
}

test("Built-in Memory opt-in displays a missing approval and requests it for the selected Agent", async ({
  page,
}) => {
  await fixture(page, "en-US");
  const luna = ref("memory-learning-luna");
  const terra = ref("memory-learning-terra");
  const initial = {
    node: "acme",
    revision: 0,
    selection: null,
    duty_id: null,
    awaiting: [],
  };
  await page.route(
    `**/api/threads/${thread}/memory/learning`,
    async (route) => {
      if (route.request().method() === "GET")
        return route.fulfill({ json: initial });
      const update = route.request().postDataJSON();
      expect(update).toEqual({
        expected_revision: 0,
        selection: {
          extraction_agent: luna,
          consolidation_agent: terra,
          route: { kind: "open_router" },
          external_scopes: [],
          historical_drive_versions: [2, 5],
        },
      });
      return route.fulfill({
        json: {
          ...initial,
          revision: 1,
          selection: update.selection,
          awaiting: [{ kind: "catalog_approval", root: luna }],
        },
      });
    },
  );
  await page.route(
    "**/api/authorization/acme/catalog/requests",
    async (route) => {
      expect(route.request().method()).toBe("POST");
      expect(route.request().postDataJSON()).toMatchObject({
        node: "acme",
        root: luna,
      });
      return route.fulfill({ json: { state: "pending" } });
    },
  );

  await page.reload();
  await page.getByText("Background learning", { exact: true }).click();
  await page.getByLabel("Earlier Drive versions").fill("2, 5");
  await page.getByRole("button", { name: "Enable learning" }).click();
  await expect(page.getByText("Catalog Approval required")).toBeVisible();
  await page.getByRole("button", { name: "Request approval" }).click();
  await expect(page.getByText("Approval requested.")).toBeVisible();
  await expect(page.getByText("Catalog Approval required")).toBeVisible();
});

for (const locale of ["en-US", "ja-JP"] as const) {
  test(`task assignment compares the currently recorded binding (${locale})`, async ({
    page,
  }) => {
    const f = await fixture(page, locale);
    const ja = locale === "ja-JP";
    await page
      .getByLabel(ja ? "タスク" : "Task", { exact: true })
      .selectOption(task);
    await page
      .getByRole("button", {
        name: ja
          ? "このAgentをTaskに割り当て"
          : "Assign this Agent to the Task",
        exact: true,
      })
      .click();
    await expect
      .poll(
        () =>
          f.writes.filter((write) => write.url.endsWith("/memory-participant"))
            .length,
      )
      .toBe(1);
    expect(
      f.writes.find((write) => write.url.endsWith("/memory-participant"))!.body,
    ).toEqual({
      task_revision: 7,
      expected: { participant_id: participant, participant_revision: 2 },
      target: { participant_id: participant, participant_revision: 3 },
    });
  });
}
