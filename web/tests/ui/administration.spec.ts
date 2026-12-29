import type { Page } from "@playwright/test";
import {
  allowance,
  attempt,
  connection,
  connectionId,
  member,
  minutes,
  model,
  personalId,
  plugin,
  sharedId,
  skill,
  taskId,
  uuid,
} from "../workspace-data.ts";
import { expect, test } from "../workspace-fixture.ts";

const at = (screen: string, workspace: string = sharedId) =>
  `/w/${workspace}/${screen}`;
const section = (page: Page, title: string) =>
  page.locator("section").filter({
    has: page.getByRole("heading", { name: title, exact: true, level: 2 }),
  });
const plan = model({
  id: uuid(31),
  label: "GPT on my Plan",
  source: { kind: "chatgpt_plan" },
});

test("a Connection names what it may reach and what it may do", async ({
  page,
  world,
}) => {
  await page.goto(at("connections"));
  await page.getByRole("button", { name: "Add a Connection" }).click();
  const form = page.getByRole("dialog", { name: "Add a Connection" });
  const name = form.getByLabel("Name");
  await name.fill("Paper index");
  await form.getByLabel("Service").fill("papers");
  const hosts = form.getByLabel("Hosts it may reach");
  const add = form.getByRole("button", { name: "Add Connection" });
  await form.getByLabel("Operations it may do").fill("papers.search");
  await hosts.fill("*.papers.example");
  await expect(add).toBeDisabled();
  await hosts.fill("api.papers.example\nfiles.papers.example");
  const credential = form.getByLabel("Credential");
  await expect(credential).toHaveAttribute("type", "password");
  await credential.fill("key-1");
  // Scripts call it by its name, as one part of an address.
  await add.click();
  expect(
    await name.evaluate(
      (input: HTMLInputElement) => input.validity.patternMismatch,
    ),
  ).toBe(true);
  expect(world.requests).toEqual([]);
  await name.fill("paper-index");
  await add.click();
  await expect(form).toBeHidden();
  expect(world.requests).toEqual([
    {
      route: "POST /api/workspaces/:ws/connections",
      body: {
        name: "paper-index",
        provider: "papers",
        destinations: ["api.papers.example", "files.papers.example"],
        operations: ["papers.search"],
        credential: "key-1",
      },
    },
  ]);
  const connections = section(page, "Connections");
  await expect(connections).toContainText("paper-index");
  // The credential went to the server and shows up nowhere.
  await expect(page.locator("body")).not.toContainText("key-1");

  await connections.getByRole("button", { name: "Remove paper-index" }).click();
  await page
    .getByRole("dialog", { name: "Remove paper-index" })
    .getByRole("button", { name: "Remove Connection" })
    .click();
  await expect(connections).not.toContainText("paper-index");
  await expect(connections).toContainText("GitHub");
  expect(world.shelves[sharedId].connections).toHaveLength(1);
});

test("a Connection without a credential signs in at the service", async ({
  page,
}) => {
  await page.goto(at("connections"));
  await page.getByRole("button", { name: "Add a Connection" }).click();
  const form = page.getByRole("dialog", { name: "Add a Connection" });
  await form.getByLabel("Name").fill("Tracker");
  await form.getByLabel("Service").fill("tracker");
  await form.getByLabel("Hosts it may reach").fill("api.tracker.example");
  await form.getByLabel("Operations it may do").fill("tickets.create");
  await form.getByRole("button", { name: "Add Connection" }).click();
  const link = page.getByRole("link", { name: "Sign in at the service" });
  await expect(link).toHaveAttribute(
    "href",
    "https://service.example.test/authorize",
  );
  await page.getByRole("button", { name: "Done" }).click();
  const connections = section(page, "Connections");
  await expect(connections).toContainText("Sign-in needed");
  await expect(connections).toContainText(
    "To sign in, remove this Connection and add it again.",
  );
});

test("a Shared Workspace never falls back to a person's own Plan", async ({
  page,
  world,
}) => {
  const shelf = world.shelves[sharedId];
  shelf.connections = [connection({ state: "revoked" })];
  // Not even when the server lists such a model by mistake.
  shelf.models.push(plan);
  await page.goto(at("connections"));
  await expect(page.locator("#main")).toContainText(
    "A Member's ChatGPT Plan is never used here, not even when no Connection works.",
  );
  await expect(section(page, "Connections")).toContainText("Revoked");
  await expect(section(page, "ChatGPT Plan")).toHaveCount(0);
  await page.getByRole("button", { name: "Add a model" }).click();
  await expect(
    page.getByRole("dialog").getByLabel("Paid through").getByRole("option"),
  ).toHaveText(["Choose…"]);
  await page.goto(at("agents"));
  await page.getByRole("button", { name: "New Agent" }).click();
  await expect(
    page.getByRole("dialog").getByLabel("Model").getByRole("option"),
  ).toHaveText(["Choose…", "GPT-6.3"]);
});

test("only the Personal Workspace uses its Owner's own Plan", async ({
  page,
  context,
  world,
}) => {
  await context.route("https://chatgpt.example.test/**", (route) =>
    route.fulfill({ contentType: "text/html", body: "<title>Consent</title>" }),
  );
  await page.goto(at("connections", personalId));
  const mine = section(page, "ChatGPT Plan");
  await expect(mine).toContainText("Not connected");
  await expect(mine).toContainText("They do not switch to other credentials.");
  await mine.getByRole("button", { name: "Connect ChatGPT" }).click();
  const consent = context.waitForEvent("page");
  await mine.getByRole("link", { name: "Continue in the browser" }).click();
  await (await consent).close();
  await mine.getByText("It does not finish by itself").click();
  const address = mine.getByLabel("Address of that page");
  await expect(address).toHaveAttribute("type", "password");
  await address.fill("http://127.0.0.1:1455/auth/callback?code=c&state=s");
  await mine.getByRole("button", { name: "Complete connection" }).click();
  await expect(mine).toContainText("ChatGPT Plan connected.");
  await expect(mine.getByText("Connected", { exact: true })).toBeVisible();
  await mine.getByRole("button", { name: "Disconnect" }).click();
  await expect(mine).toContainText("Disconnected.");
  await expect(mine).toContainText("Not connected");
  expect(world.requests.at(-1)).toEqual({
    route: "DELETE /api/workspaces/:ws/plan-connections/chatgpt",
    body: { expected_revision: 1 },
  });
});

test("Members see Connections and models, and change neither", async ({
  page,
  world,
}) => {
  world.session = world.people[member];
  await page.goto(at("connections"));
  await expect(page.locator("#main")).toContainText(
    "Only the Owner of this Workspace changes Connections and models.",
  );
  await expect(section(page, "Connections")).toContainText("GitHub");
  await expect(section(page, "Models")).toContainText("GPT-6.3");
  await expect(
    page.locator("#main").getByRole("button", { name: /Add|Remove/ }),
  ).toHaveCount(0);
});

test("the Owner adds a model that a Connection pays for", async ({
  page,
  world,
}) => {
  await page.goto(at("connections"));
  await page.getByRole("button", { name: "Add a model" }).click();
  const form = page.getByRole("dialog", { name: "Add a model" });
  await form.getByLabel("Paid through").selectOption("GitHub");
  await form.getByLabel("Model ID").fill("openai/gpt-7");
  await form.getByLabel("Name", { exact: true }).fill("GPT-7");
  await form.getByRole("button", { name: "Add model" }).click();
  await expect(form).toBeHidden();
  expect(world.requests).toEqual([
    {
      route: "POST /api/workspaces/:ws/models",
      body: {
        source: { kind: "connection", connection_id: connectionId },
        slug: "openai/gpt-7",
        label: "GPT-7",
      },
    },
  ]);
  await expect(section(page, "Models")).toContainText("GPT-7");
});

test("Usage keeps apart what is reserved, settled and held for the judge", async ({
  page,
  world,
}) => {
  const { usage } = world.shelves[sharedId];
  world.workspaces[1].monthly_budget_nanocredits = 40_000_000_000;
  usage.workspace = allowance({
    spent_nanocredits: 11_000_000_000,
    reserved_nanocredits: 2_000_000_000,
    judge_headroom_nanocredits: 4_000_000_000,
  });
  usage.tasks = [
    {
      ...allowance({
        limit_nanocredits: 5_000_000_000,
        spent_nanocredits: 1_000_000_000,
        reserved_nanocredits: 500_000_000,
        judge_headroom_nanocredits: 500_000_000,
      }),
      task_id: taskId,
      title: "Compare three papers",
    },
  ];
  usage.attempts = [
    attempt(),
    attempt({
      attempt_id: uuid(1301),
      purpose: "dreaming",
      state: "rejected",
      actual_nanocredits: 0,
      created_at: minutes(-14),
    }),
    attempt({
      attempt_id: uuid(1302),
      purpose: "judgment",
      state: "dispatched",
      actual_nanocredits: null,
      settled_at: null,
      created_at: minutes(-16),
    }),
    attempt({
      attempt_id: uuid(1303),
      state: "unknown",
      actual_nanocredits: null,
      settled_at: null,
      created_at: minutes(-90),
    }),
  ];
  await page.goto(at("usage"));
  const month = section(page, "This month");
  // 40 less the 11 that are settled, 2 on their way and 4 for the judge.
  for (const fact of [
    /Left for work\s*23.00 credits/,
    /Limit\s*40.00 credits/,
    /Settled\s*11.00 credits/,
    /Reserved\s*2.00 credits/,
    /Kept for the Goal judge\s*4.00 credits/,
  ])
    await expect(month).toContainText(fact);
  const spending = section(page, "By Task");
  await expect(spending).toContainText("1.00 of 5.00 credits");
  await spending.getByText("Reservations and headroom").click();
  await expect(spending).toContainText(/Left for work\s*3.00 credits/);
  // What is still open comes first, although it is the oldest.
  const calls = section(page, "Model calls").getByRole("row");
  await expect(calls.nth(1)).toContainText(/Goal judgment.*Reserved/);
  await expect(calls.nth(2)).toContainText(/Work.*—.*Outcome unknown/);
  await expect(calls.nth(3)).toContainText(/Dreaming.*Not sent/);
  await expect(calls.nth(4)).toContainText(/Work.*Settled/);
});

test("the Owner sets the monthly Budget, and Members only see it", async ({
  page,
  world,
}) => {
  await page.goto(at("usage"));
  const budget = section(page, "Monthly Budget");
  await budget.getByLabel("Credits each month").fill("60");
  await budget.getByRole("button", { name: "Save Budget" }).click();
  await expect(section(page, "This month")).toContainText(
    /Limit\s*60.00 credits/,
  );
  expect(world.requests).toEqual([
    {
      route: "PATCH /api/workspaces/:ws",
      body: { monthly_budget_nanocredits: 60_000_000_000 },
    },
  ]);
  world.session = world.people[member];
  await page.reload();
  await expect(budget).toContainText("Only the Owner can change the Budget.");
  await expect(budget.getByRole("button")).toHaveCount(0);
});

test("an Agent is a peer with a model, Skills, Plugins and tools", async ({
  page,
  world,
}) => {
  const shelf = world.shelves[sharedId];
  shelf.skills.push(skill());
  shelf.plugins.push(plugin({ enabled: true }));
  shelf.plugins.push(
    plugin({ id: uuid(61), package: { name: "not-enabled-yet" } }),
  );
  await page.goto(at("agents"));
  await expect(page.locator("#main")).toContainText("Every Agent is a peer.");
  await page.getByRole("button", { name: "New Agent" }).click();
  const form = page.getByRole("dialog", { name: "New Agent" });
  await expect(form).not.toContainText("not-enabled-yet");
  await form.getByLabel("Name").fill("Critic");
  await form.getByLabel("Model").selectOption("GPT-6.3");
  await form.getByLabel("What it is good at").fill("Finds weak arguments.");
  await form.getByLabel("Instructions").fill("Read what peers publish first.");
  await form.getByLabel("cite-sources").check();
  await form.getByLabel(/^book-skills/).check();
  await form.getByText("Default tools").first().click();
  await form.getByRole("checkbox", { name: /plugin_check/ }).uncheck();
  await form.getByRole("button", { name: "Create Agent" }).click();
  await expect(form).toBeHidden();
  await expect(section(page, "Agents")).toContainText("Critic");
  expect(world.requests).toEqual([
    {
      route: "POST /api/workspaces/:ws/agents",
      body: {
        name: "Critic",
        description: "Finds weak arguments.",
        instructions: "Read what peers publish first.",
        model_id: uuid(45),
        skill_ids: [uuid(55)],
        plugin_ids: [shelf.plugins[0].id],
        removed_default_tools: ["plugin_check"],
      },
    },
  ]);
});

test("a Skill says when to use it", async ({ page, world }) => {
  await page.goto(at("agents"));
  await page.getByRole("button", { name: "New Skill" }).click();
  const form = page.getByRole("dialog", { name: "New Skill" });
  await form.getByLabel("Name").fill("read-a-table");
  await form.getByLabel("When to use it").fill("A page holds a table.");
  await form.getByLabel("Instructions").fill("Read it row by row.");
  await form.getByRole("button", { name: "Create Skill" }).click();
  await expect(form).toBeHidden();
  await expect(section(page, "Skills")).toContainText("read-a-table");
  expect(world.requests).toEqual([
    {
      route: "POST /api/workspaces/:ws/skills",
      body: {
        name: "read-a-table",
        description: "A page holds a table.",
        instructions: "Read it row by row.",
      },
    },
  ]);
});
